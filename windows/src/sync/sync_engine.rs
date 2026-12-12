use chrono::Utc;
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::core::doc_merger::{self, PatchKind};
use crate::core::spell_resolver::CachedSpellRecord;
use crate::storage::{current_time_ms, CharacterRecord, Storage, SyncState};
use crate::sync::api_client::{ApiClientError, LssApiClient};
use crate::sync::snapshot::SnapshotManager;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictResolution {
    UseLocal,
    UseServer,
    KeepBoth,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncResult {
    Success {
        synced_characters: usize,
        conflicts: usize,
        spells_count: usize,
    },
    AuthRequired,
    Error(String),
}

#[derive(Clone)]
pub struct SyncEngine {
    pub storage: Storage,
    pub api: LssApiClient,
    pub snapshot: SnapshotManager,
    sync_mutex: Arc<Mutex<()>>,
    pub session: Arc<RwLock<()>>,
    is_syncing: Arc<AtomicBool>,
}

impl SyncEngine {
    pub fn new(storage: Storage, api: LssApiClient, snapshot: SnapshotManager) -> Self {
        Self {
            storage,
            api,
            snapshot,
            sync_mutex: Arc::new(Mutex::new(())),
            session: Arc::new(RwLock::new(())),
            is_syncing: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_syncing(&self) -> bool {
        self.is_syncing.load(Ordering::SeqCst)
    }

    pub fn apply_local_patch(
        &self,
        char_id: &str,
        patch_body_json: &str,
    ) -> Result<String, String> {
        let mut response = None;
        self.storage.update_character(char_id, |existing| {
            if let Some(ref ex) = existing {
                if ex.sync_state == SyncState::Synced
                    && doc_merger::is_no_op_patch(Some(&ex.raw_json), patch_body_json)
                {
                    let updated_at = ex
                        .base_updated_at
                        .clone()
                        .unwrap_or_else(|| Utc::now().to_rfc3339());
                    response = Some(
                        serde_json::json!({
                            "_id": char_id,
                            "updatedAt": updated_at
                        })
                        .to_string(),
                    );
                    return Ok(None);
                }
            }

            let now_iso = Utc::now().to_rfc3339();
            let merged = doc_merger::apply_local_patch(
                existing.as_ref().map(|c| c.raw_json.as_str()),
                char_id,
                patch_body_json,
                &now_iso,
            )?;

            let updated_meta = if !merged.metadata_keys.is_empty() {
                Some(doc_merger::merge_pending_metadata(
                    existing
                        .as_ref()
                        .and_then(|c| c.pending_metadata_json.as_deref()),
                    &merged.metadata_keys,
                ))
            } else {
                existing
                    .as_ref()
                    .and_then(|c| c.pending_metadata_json.clone())
            };

            let new_entity = CharacterRecord {
                id: char_id.to_string(),
                raw_json: merged.merged_character_json,
                base_server_json: existing.as_ref().and_then(|c| {
                    c.base_server_json
                        .clone()
                        .or_else(|| Some(c.raw_json.clone()))
                }),
                base_updated_at: existing.as_ref().and_then(|c| c.base_updated_at.clone()),
                local_updated_at: Some(now_iso),
                has_pending_sheet_patch: existing
                    .as_ref()
                    .map(|c| c.has_pending_sheet_patch)
                    .unwrap_or(false)
                    || merged.patch_kind == PatchKind::Sheet,
                pending_metadata_json: updated_meta,
                sync_state: if existing
                    .as_ref()
                    .map(|c| c.sync_state == SyncState::Conflict)
                    .unwrap_or(false)
                {
                    SyncState::Conflict
                } else {
                    SyncState::Dirty
                },
                conflict_server_json: existing
                    .as_ref()
                    .and_then(|c| c.conflict_server_json.clone()),
                conflict_server_updated_at: existing
                    .as_ref()
                    .and_then(|c| c.conflict_server_updated_at.clone()),
                sort_order: existing.as_ref().map(|c| c.sort_order).unwrap_or(0),
            };
            response = Some(merged.synthetic_response_json);
            Ok(Some(new_entity))
        })?;
        response.ok_or_else(|| "Нет ответа на локальную правку".into())
    }

    pub fn change_session(
        &self,
        expected: Option<&str>,
        session: Option<(&str, &str)>,
    ) -> Result<(), String> {
        let _sync = self.sync_mutex.lock().unwrap();
        let _session = self.session.write().unwrap();
        let current = self.storage.get_prefs().jwt;
        if current.as_deref() != expected && current.as_deref() != session.map(|s| s.0) {
            return Err("Сессия изменена".into());
        }
        self.storage.select_account(session)
    }

    fn synced(id: &str, raw: &str, order: i64) -> Result<CharacterRecord, String> {
        if doc_merger::extract_id(raw).as_deref() != Some(id) {
            return Err("Некорректный ID персонажа".into());
        }
        let ts = doc_merger::extract_updated_at(raw);
        Ok(CharacterRecord {
            id: id.into(),
            raw_json: raw.into(),
            base_server_json: Some(raw.into()),
            base_updated_at: ts.clone(),
            local_updated_at: ts,
            has_pending_sheet_patch: false,
            pending_metadata_json: None,
            sync_state: SyncState::Synced,
            conflict_server_json: None,
            conflict_server_updated_at: None,
            sort_order: order,
        })
    }

    #[cfg(test)]
    pub fn record_live_server_character(&self, id: &str, raw: &str) {
        self.record_if_unchanged(id, raw, self.storage.get_character(id), None)
            .unwrap();
    }

    pub fn record_if_unchanged(
        &self,
        id: &str,
        raw: &str,
        expected: Option<CharacterRecord>,
        order: Option<i64>,
    ) -> Result<String, String> {
        let mut result = raw.to_string();
        self.storage.update_character(id, |current| {
            if current != expected
                || current
                    .as_ref()
                    .is_some_and(|c| c.sync_state != SyncState::Synced)
            {
                result = current.ok_or("Запись удалена")?.raw_json;
                return Ok(None);
            }
            let order = order
                .or_else(|| current.map(|c| c.sort_order))
                .unwrap_or_default();
            Self::synced(id, raw, order).map(Some)
        })?;
        Ok(result)
    }

    pub fn try_immediate_live_patch(&self, id: &str, jwt: Option<&str>) -> Option<String> {
        let jwt = jwt?;
        // Never block a local save behind a running full sync.
        let _sync = self.sync_mutex.try_lock().ok()?;
        let prefs = self.storage.get_prefs();
        if prefs.force_offline_mode || prefs.jwt.as_deref() != Some(jwt) {
            return None;
        }
        let row = self.storage.get_character(id)?;
        if row.sync_state == SyncState::Dirty {
            if let Err(e) = self.flush_one(row, jwt) {
                if e.status_code() == Some(401) {
                    self.storage.set_auth_required(true);
                }
                return None;
            }
        }
        let current = self.storage.get_character(id)?;
        (current.sync_state == SyncState::Synced).then(|| {
            serde_json::json!({
                "_id": id, "updatedAt": current.base_updated_at.or(current.local_updated_at)
            })
            .to_string()
        })
    }

    pub fn sync_all(&self, include_snapshot: bool) -> SyncResult {
        let _lock = self.sync_mutex.lock().unwrap();
        self.is_syncing.store(true, Ordering::SeqCst);
        let result = self.sync_all_inner(include_snapshot);
        self.is_syncing.store(false, Ordering::SeqCst);
        result
    }

    fn sync_all_inner(&self, include_snapshot: bool) -> SyncResult {
        if let Err(e) = self.require_online() {
            return SyncResult::Error(e.to_string());
        }
        self.storage.set_last_sync_error(None);
        let Some(jwt) = self.storage.get_prefs().jwt else {
            self.storage.set_auth_required(true);
            return SyncResult::AuthRequired;
        };

        let user_json = match self.api.get_api("/auth/user/", Some(&jwt)) {
            Ok(u) => u,
            Err(ApiClientError::Http { status: 401, .. }) => {
                self.storage.set_auth_required(true);
                self.storage
                    .set_last_sync_error(Some("Сессия LSS истекла — войдите повторно"));
                return SyncResult::AuthRequired;
            }
            Err(e) => {
                let msg = format_sync_error(&e);
                self.storage.set_last_sync_error(Some(&msg));
                return SyncResult::Error(msg);
            }
        };
        {
            let _session = self.session.write().unwrap();
            if let Err(e) = self.storage.select_account(Some((&jwt, &user_json))) {
                return SyncResult::Error(e);
            }
        }

        if let Err(e) = self.flush_dirty_internal(&jwt) {
            if e.status_code() == Some(401) {
                self.storage.set_auth_required(true);
                self.storage
                    .set_last_sync_error(Some("Сессия LSS истекла — войдите повторно"));
                return SyncResult::AuthRequired;
            }
            let msg = format_sync_error(&e);
            self.storage.set_last_sync_error(Some(&msg));
            return SyncResult::Error(msg);
        }

        for aux in [
            "/auth/limits/",
            "/auth/tier/",
            "/tag/list/",
            "/messenger/list/",
            "/character-dataset/list/",
        ] {
            if let Err(e) = self.fetch_and_cache_kv(aux, &jwt, false) {
                if e.status_code() == Some(401) {
                    self.storage.set_auth_required(true);
                    return SyncResult::AuthRequired;
                }
            }
        }

        let list_json = match self.api.get_api("/character/list/", Some(&jwt)) {
            Ok(s) => s,
            Err(e) => {
                if e.status_code() == Some(401) {
                    self.storage.set_auth_required(true);
                    return SyncResult::AuthRequired;
                }
                let msg = format_sync_error(&e);
                self.storage.set_last_sync_error(Some(&msg));
                return SyncResult::Error(msg);
            }
        };

        let Ok(Value::Array(list)) = serde_json::from_str::<Value>(&list_json) else {
            return SyncResult::Error("Некорректный список персонажей".into());
        };
        let mut server_ids = Vec::new();
        for row in list {
            let Some(id) = row
                .get("_id")
                .and_then(Value::as_str)
                .filter(|s| valid_id(s))
            else {
                return SyncResult::Error("Некорректный ID в списке персонажей".into());
            };
            if server_ids.iter().any(|key| key == id) {
                return SyncResult::Error("Повтор ID в списке персонажей".into());
            }
            server_ids.push(id.to_string());
        }
        for (index, id) in server_ids.iter().enumerate() {
            let before = self.storage.get_character(id);
            if before
                .as_ref()
                .is_some_and(|c| c.sync_state != SyncState::Synced)
            {
                continue;
            }
            let full_json = match self.api.get_api(&format!("/character/{id}/"), Some(&jwt)) {
                Ok(s) => s,
                Err(e) => {
                    if e.status_code() == Some(401) {
                        self.storage.set_auth_required(true);
                        return SyncResult::AuthRequired;
                    }
                    let msg = format_sync_error(&e);
                    self.storage.set_last_sync_error(Some(&msg));
                    return SyncResult::Error(msg);
                }
            };
            let _ = self.fetch_and_cache_kv(&format!("/character/{id}/permissions/"), &jwt, false);
            let _ = self.fetch_and_cache_kv(&format!("/vortex/character/{id}/groups"), &jwt, false);

            if let Err(e) = self.record_if_unchanged(id, &full_json, before, Some(index as i64)) {
                return SyncResult::Error(e);
            }
        }

        if server_ids.is_empty() {
            self.storage.delete_all_synced_characters();
        } else {
            self.storage.delete_synced_not_in(&server_ids);
        }

        if let Err(e) = self.prefetch_spells_and_avatars(&jwt, &user_json) {
            let msg = format_sync_error(&e);
            self.storage.set_last_sync_error(Some(&msg));
            return SyncResult::Error(msg);
        }

        if include_snapshot {
            if let Err(err) = self.snapshot.ensure_latest_snapshot(false) {
                self.storage.set_last_sync_error(Some(&err));
                return SyncResult::Error(err);
            }
        }

        self.storage.set_last_full_sync_at_ms(current_time_ms());
        self.storage.set_last_sync_error(None);

        SyncResult::Success {
            synced_characters: self.storage.get_all_characters().len(),
            conflicts: self.storage.get_conflict_characters().len(),
            spells_count: self.storage.count_spells(),
        }
    }

    pub fn flush_dirty_only(&self) -> SyncResult {
        let _lock = self.sync_mutex.lock().unwrap();
        self.is_syncing.store(true, Ordering::SeqCst);
        let res = (|| {
            let Some(jwt) = self.storage.get_prefs().jwt else {
                self.storage.set_auth_required(true);
                return SyncResult::AuthRequired;
            };
            match self
                .require_online()
                .and_then(|_| self.flush_dirty_internal(&jwt))
            {
                Ok(()) => {
                    self.storage.set_last_sync_error(None);
                    SyncResult::Success {
                        synced_characters: self.storage.get_all_characters().len(),
                        conflicts: self.storage.get_conflict_characters().len(),
                        spells_count: self.storage.count_spells(),
                    }
                }
                Err(ApiClientError::Http { status: 401, .. }) => {
                    self.storage.set_auth_required(true);
                    SyncResult::AuthRequired
                }
                Err(ApiClientError::Http { status, .. }) => {
                    let msg = format!("Ошибка выгрузки ({status})");
                    self.storage.set_last_sync_error(Some(&msg));
                    SyncResult::Error(msg)
                }
                Err(e) => {
                    let msg = e.to_string();
                    self.storage.set_last_sync_error(Some(&msg));
                    SyncResult::Error(msg)
                }
            }
        })();
        self.is_syncing.store(false, Ordering::SeqCst);
        res
    }

    pub fn resolve_conflict(&self, char_id: &str, resolution: ConflictResolution) -> SyncResult {
        let _lock = self.sync_mutex.lock().unwrap();
        self.is_syncing.store(true, Ordering::SeqCst);
        let res = self.resolve_conflict_inner(char_id, resolution);
        self.is_syncing.store(false, Ordering::SeqCst);
        res
    }

    fn resolve_conflict_inner(&self, char_id: &str, resolution: ConflictResolution) -> SyncResult {
        let Some(jwt) = self.storage.get_prefs().jwt else {
            return SyncResult::AuthRequired;
        };
        let Some(entity) = self.storage.get_character(char_id) else {
            return SyncResult::Error("Персонаж не найден".to_string());
        };

        let result: Result<(), ApiClientError> = (|| {
            self.require_online()?;
            if entity.sync_state != SyncState::Conflict {
                return Err("Конфликт уже разрешён".to_string().into());
            }
            let owner = self
                .storage
                .get_kv("/auth/user/")
                .and_then(|s| doc_merger::extract_id(&s));
            let key = format!("copy:{owner:?}:{char_id}");
            let path = format!("/character/{char_id}/");
            if resolution == ConflictResolution::UseLocal {
                let server = self.api.get_api(&path, Some(&jwt))?;
                self.push_character_patches(
                    &entity,
                    doc_merger::extract_updated_at(&server),
                    &jwt,
                )?;
                self.storage.set_pref(&key, None);
            } else {
                let copy = if resolution == ConflictResolution::KeepBoth {
                    Some(self.create_copy(&entity, &jwt, &key)?)
                } else {
                    None
                };
                self.require_online()?;
                let orig = match self.api.get_api(&path, Some(&jwt)) {
                    Ok(raw) => Some(Self::synced(char_id, &raw, entity.sort_order)?),
                    Err(ApiClientError::Http { status: 404, .. }) if copy.is_some() => None,
                    Err(e) => return Err(e),
                };
                self.storage
                    .finish_conflict(&entity, orig.as_ref(), copy.as_ref(), &key)?;
            }
            Ok(())
        })();

        match result {
            Ok(()) => SyncResult::Success {
                synced_characters: self.storage.get_all_characters().len(),
                conflicts: self.storage.get_conflict_characters().len(),
                spells_count: self.storage.count_spells(),
            },
            Err(ApiClientError::Http { status: 401, .. }) => SyncResult::AuthRequired,
            Err(e) => SyncResult::Error(format_sync_error(&e)),
        }
    }

    fn require_online(&self) -> Result<(), ApiClientError> {
        if self.storage.get_prefs().force_offline_mode {
            return Err("Отключите автономный режим для синхронизации"
                .to_string()
                .into());
        }
        Ok(())
    }

    fn create_copy(
        &self,
        row: &CharacterRecord,
        jwt: &str,
        key: &str,
    ) -> Result<CharacterRecord, ApiClientError> {
        let doc = serde_json::from_str::<Value>(&row.raw_json).map_err(|e| e.to_string())?;
        if doc.get("data").is_none() {
            return Err("Нет данных для копирования".to_string().into());
        }
        let sheet = doc_merger::build_sheet_patch_body(&row.raw_json, None);
        let mut metadata = serde_json::Map::new();
        for field in ["tags", "spells", "edition", "sheetEdition"] {
            if let Some(value) = doc.get(field) {
                metadata.insert(field.into(), value.clone());
            }
        }
        if let Some(raw) = &row.pending_metadata_json {
            metadata.extend(
                serde_json::from_str::<serde_json::Map<String, Value>>(raw)
                    .map_err(|e| e.to_string())?,
            );
        }
        let mut parts = vec![sheet];
        if !metadata.is_empty() {
            parts.push(Value::Object(metadata).to_string());
        }
        let previous = self.storage.copy_id(key)?;
        let created = match &previous {
            Some(id) => self.api.get_api(&format!("/character/{id}/"), Some(jwt))?,
            None => self
                .api
                .post_api("/character/create/", "{}", jwt)
                .map_err(|e| match e {
                    ApiClientError::Transport(_) => ApiClientError::Transport(
                        "Ответ на создание копии потерян. Перед повтором проверьте список LSS"
                            .into(),
                    ),
                    other => other,
                })?,
        };
        let id = doc_merger::extract_id(&created)
            .filter(|id| {
                valid_id(id) && id != &row.id && previous.as_ref().is_none_or(|old| old == id)
            })
            .ok_or_else(|| "Не удалось подтвердить ID копии".to_string())?;
        if previous.is_none() {
            self.storage.save_copy_id(key, &id)?;
        }
        let mut ts = doc_merger::extract_updated_at(&created);
        for fields in &parts {
            ts = Some(self.patch_version(&id, fields, ts.as_deref(), jwt)?);
        }
        self.require_online()?;
        let actual = self.api.get_api(&format!("/character/{id}/"), Some(jwt))?;
        if !parts
            .iter()
            .all(|fields| doc_merger::is_no_op_patch(Some(&actual), fields))
        {
            return Err("Копия не совпадает с локальной версией. Конфликт сохранён"
                .to_string()
                .into());
        }
        Ok(Self::synced(&id, &actual, row.sort_order)?)
    }

    fn flush_dirty_internal(&self, jwt: &str) -> Result<(), ApiClientError> {
        for row in self.storage.get_dirty_characters() {
            self.flush_one(row, jwt)?;
        }
        Ok(())
    }

    fn flush_one(&self, row: CharacterRecord, jwt: &str) -> Result<(), ApiClientError> {
        self.require_online()?;
        let path = format!("/character/{}/", row.id);
        let push = self.api.get_api(&path, Some(jwt)).and_then(|raw| {
            if doc_merger::extract_id(&raw).as_ref() != Some(&row.id) {
                return Err("Некорректный ответ LSS".to_string().into());
            }
            let ts = doc_merger::extract_updated_at(&raw);
            if row.base_updated_at.is_some() && row.base_updated_at != ts {
                return Ok(Some(raw));
            }
            self.push_character_patches(&row, ts, jwt)?;
            Ok(None)
        });
        let server = match push {
            Ok(None) => return Ok(()),
            Ok(doc) => doc,
            Err(ApiClientError::Http { status: 404, .. }) => None,
            Err(ApiClientError::Http {
                status: 409 | 412, ..
            }) => self.api.get_api(&path, Some(jwt)).ok(),
            Err(e) => return Err(e),
        };
        self.storage.update_character(&row.id, |current| {
            let Some(mut item) = current else {
                return Ok(None);
            };
            item.sync_state = SyncState::Conflict;
            item.conflict_server_updated_at =
                server.as_deref().and_then(doc_merger::extract_updated_at);
            item.conflict_server_json = server;
            Ok(Some(item))
        })?;
        Ok(())
    }

    fn patch_version(
        &self,
        id: &str,
        fields: &str,
        ts: Option<&str>,
        jwt: &str,
    ) -> Result<String, ApiClientError> {
        self.require_online()?;
        let path = format!("/character/{id}/");
        let body = doc_merger::build_metadata_patch_body(fields, ts);
        let resp = self.api.patch_api(&path, &body, jwt)?;
        if doc_merger::extract_id(&resp).is_some_and(|echo| echo != id) {
            return Err("Сервер подтвердил другой лист".to_string().into());
        }
        if let Some(ts) = doc_merger::extract_updated_at(&resp) {
            return Ok(ts);
        }
        self.require_online()?;
        let server = self.api.get_api(&path, Some(jwt))?;
        doc_merger::extract_updated_at(&server)
            .filter(|_| {
                doc_merger::extract_id(&server).as_deref() == Some(id)
                    && doc_merger::is_no_op_patch(Some(&server), fields)
            })
            .ok_or_else(|| ApiClientError::Transport("Сервер не подтвердил правку".into()))
    }

    fn push_character_patches(
        &self,
        row: &CharacterRecord,
        mut ts: Option<String>,
        jwt: &str,
    ) -> Result<(), ApiClientError> {
        let sheet = row
            .has_pending_sheet_patch
            .then(|| doc_merger::build_sheet_patch_body(&row.raw_json, None));
        for (is_sheet, fields) in [
            (true, sheet.as_ref()),
            (false, row.pending_metadata_json.as_ref()),
        ] {
            let Some(fields) = fields else { continue };
            let confirmed = self.patch_version(&row.id, fields, ts.as_deref(), jwt)?;
            ts = Some(confirmed.clone());
            // Only acknowledge values that still match this particular request.
            self.storage.update_character(&row.id, |current| {
                let mut c = current.ok_or("Запись удалена")?;
                if is_sheet {
                    if doc_merger::is_no_op_patch(Some(&c.raw_json), fields) {
                        c.has_pending_sheet_patch = false;
                    }
                } else if let Some(ref raw) = c.pending_metadata_json {
                    let mut pending = serde_json::from_str::<serde_json::Map<String, Value>>(raw)
                        .map_err(|e| e.to_string())?;
                    let sent = serde_json::from_str::<Value>(fields).map_err(|e| e.to_string())?;
                    pending.retain(|k, v| sent.get(k) != Some(v));
                    c.pending_metadata_json =
                        (!pending.is_empty()).then(|| Value::Object(pending).to_string());
                }
                let base = doc_merger::apply_local_patch(
                    c.base_server_json.as_deref(),
                    &row.id,
                    fields,
                    &confirmed,
                )?;
                c.base_server_json = Some(base.merged_character_json);
                c.base_updated_at = Some(confirmed.clone());
                if !c.has_pending_sheet_patch && c.pending_metadata_json.is_none() {
                    c.raw_json = doc_merger::apply_local_patch(
                        Some(&c.raw_json),
                        &row.id,
                        "{}",
                        &confirmed,
                    )?
                    .merged_character_json;
                    c.local_updated_at = Some(confirmed);
                    c.sync_state = SyncState::Synced;
                } else {
                    c.sync_state = SyncState::Dirty;
                }
                c.conflict_server_json = None;
                c.conflict_server_updated_at = None;
                Ok(Some(c))
            })?;
        }
        Ok(())
    }

    fn prefetch_spells_and_avatars(&self, jwt: &str, user_json: &str) -> Result<(), ApiClientError> {
        let mut spell_entities = Vec::new();
        let all_classes = "artificer,bard,cleric,druid,paladin,ranger,sorcerer,warlock,wizard";

        for edition in ["2014", "2024"] {
            self.require_online()?;
            let avail_path =
                format!("/spells/available/?classes={all_classes}&characterId=&edition={edition}");
            if let Ok(raw) = self.api.get_api(&avail_path, Some(jwt)) {
                self.storage
                    .upsert_kv(&format!("/spells/available/all/{edition}"), &raw);
                collect_spells_from_nested_array(&raw, edition, &mut spell_entities);
            }
        }
        self.require_online()?;
        if let Ok(raw) = self.api.get_api("/spells/custom/", Some(jwt)) {
            self.storage.upsert_kv("/spells/custom/", &raw);
            collect_spells_from_flat_array(&raw, "custom", &mut spell_entities);
        }
        for cls_path in [
            "/spells/classes/",
            "/spells/classes/?characterId=&edition=2014",
            "/spells/classes/?characterId=&edition=2024",
        ] {
            self.require_online()?;
            let _ = self.fetch_and_cache_kv(cls_path, jwt, false);
        }

        let mut avatar_urls = BTreeSet::new();
        if let Ok(re) = Regex::new(r#"https://[^"\s\\]+"#) {
            for m in re.find_iter(user_json) {
                let c = m.as_str();
                if c.to_ascii_lowercase().contains("avatar")
                    || c.to_ascii_lowercase().contains("yandex.net")
                {
                    avatar_urls.insert(c.to_string());
                }
            }
        }

        let mut ids_by_ed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut slugs_by_ed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for ch in self.storage.get_all_characters() {
            let reqs = doc_merger::extract_asset_requirements(&ch.raw_json);
            avatar_urls.extend(reqs.avatar_urls);
            if !reqs.spell_ids.is_empty() {
                ids_by_ed
                    .entry(reqs.edition.clone())
                    .or_default()
                    .extend(reqs.spell_ids);
            }
            if !reqs.spell_slugs.is_empty() {
                slugs_by_ed
                    .entry(reqs.edition)
                    .or_default()
                    .extend(reqs.spell_slugs);
            }
        }

        // Slug lookups can add IDs that aren't in the standard catalog.
        for (edition, slugs) in slugs_by_ed {
            let slugs: Vec<_> = slugs.into_iter().map(|slug| {
                url::form_urlencoded::byte_serialize(slug.as_bytes()).collect::<String>()
            }).collect();
            for batch in slugs.chunks(60) {
                self.require_online()?;
                let joined = batch.join(",");
                let path = format!("/spells/by-slug/?slugs={joined}&edition={edition}");
                if let Ok(raw) = self.api.get_api_fast(&path, Some(jwt)) {
                    let start = spell_entities.len();
                    collect_spells_from_flat_array(&raw, &edition, &mut spell_entities);
                    ids_by_ed.entry(edition.clone()).or_default().extend(
                        spell_entities[start..].iter().map(|s| s.spell_id.clone()),
                    );
                }
            }
        }

        // Load both projections so newly prepared spells work without a network.
        let mut catalog = ids_by_ed.clone();
        for row in &spell_entities {
            if row.edition != "custom" {
                catalog.entry(row.edition.clone()).or_default().insert(row.spell_id.clone());
            }
        }
        for (edition, ids) in catalog {
            let ids: Vec<_> = ids.into_iter().filter(|id| valid_id(id)).collect();
            for batch in ids.chunks(60) {
                let joined = batch.join(",");
                for projection in ["", "&full=true&description=true"] {
                    self.require_online()?;
                    let path = format!("/spells/list/?ids={joined}&edition={edition}{projection}");
                    if let Ok(raw) = self.api.get_api_fast(&path, Some(jwt)) {
                        collect_spells_from_nested_array(&raw, &edition, &mut spell_entities);
                    }
                }
            }
        }
        self.storage.upsert_spells(&spell_entities)?;

        // The list can omit casting stats. Query the actual card only for sheet spells.
        let mut pending = Vec::new();
        for (edition, ids) in ids_by_ed {
            for id in ids.into_iter().filter(|id| valid_id(id)) {
                let cached = self.storage.get_spell(&edition, &id)
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
                let srd = cached.as_ref().and_then(|v| v.pointer("/system/source/book"))
                    .and_then(Value::as_str) == Some("SRD");
                pending.push((edition.clone(), id, srd));
            }
        }
        let queue = Mutex::new(pending);
        let details = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| loop {
                    let Some((edition, id, srd)) = queue.lock().unwrap().pop() else {
                        break;
                    };
                    if self.require_online().is_err() {
                        break;
                    }
                    let flag = if srd { "srd=true&" } else { "" };
                    let path = format!("/spells/{id}?{flag}edition={edition}");
                    if let Ok(raw) = self.api.get_api_fast(&path, Some(jwt)) {
                        if let Some(row) = CachedSpellRecord::detail(&raw, &id, &edition) {
                            details.lock().unwrap().push(row);
                        }
                    }
                });
            }
        });
        self.storage.upsert_spells(&details.into_inner().unwrap())?;
        self.require_online()?;
        self.snapshot.ensure_avatars_cached(&avatar_urls);
        Ok(())
    }

    fn fetch_and_cache_kv(
        &self,
        path: &str,
        jwt: &str,
        required: bool,
    ) -> Result<(), ApiClientError> {
        match self.api.get_api(path, Some(jwt)) {
            Ok(raw) => {
                self.storage.upsert_kv(path, &raw);
                Ok(())
            }
            Err(e @ ApiClientError::Http { status: 401, .. }) => Err(e),
            Err(e) if required => Err(e),
            Err(_) => Ok(()),
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn collect_spells_from_flat_array(raw_json: &str, edition: &str, out: &mut Vec<CachedSpellRecord>) {
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(raw_json) else {
        return;
    };
    for elem in arr {
        if let Some(rec) = CachedSpellRecord::from_value(&elem, edition) {
            out.push(rec);
        }
    }
}

fn collect_spells_from_nested_array(
    raw_json: &str,
    edition: &str,
    out: &mut Vec<CachedSpellRecord>,
) {
    let Ok(Value::Array(outer)) = serde_json::from_str::<Value>(raw_json) else {
        return;
    };
    for bucket in outer {
        if let Value::Array(inner) = bucket {
            for elem in inner {
                if let Some(rec) = CachedSpellRecord::from_value(&elem, edition) {
                    out.push(rec);
                }
            }
        }
    }
}

fn format_sync_error(err: &ApiClientError) -> String {
    match err {
        ApiClientError::Http { status, .. } => format!("Ошибка сервера ({status})"),
        ApiClientError::Transport(msg) => msg.clone(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;

    pub(crate) fn spawn_mock_http<F>(handler: F) -> (String, std::thread::JoinHandle<()>)
    where
        F: Fn(&str, &str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let handler = Arc::new(handler);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut r = std::io::BufReader::new(&stream);
                let mut header = String::new();
                if r.read_line(&mut header).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = header.split_whitespace();
                let method = parts.next().unwrap();
                let path = parts.next().unwrap();
                let mut len = 0;
                for line in r.by_ref().lines().map_while(Result::ok) {
                    if line.is_empty() {
                        break;
                    }
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                        len = n.trim().parse::<usize>().unwrap()
                    }
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                if path == "/__stop" {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    break;
                }
                let (status, resp_body) = handler(method, path, &String::from_utf8_lossy(&body));
                if status == 0 {
                    continue;
                }
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (base, handle)
    }

    #[test]
    fn offline_patch_then_sync_detects_conflict_and_resolves() {
        let server_updated = Arc::new(Mutex::new("2026-01-01T10:00:00Z".to_string()));
        let created_called = Arc::new(Mutex::new(false));
        let su_clone = server_updated.clone();
        let cc_clone = created_called.clone();

        let copied = Arc::new(Mutex::new(serde_json::json!({"_id":"c2","updatedAt":"t3"})));
        let copy = copied.clone();
        let (base, _srv) = spawn_mock_http(move |method, path, body| match (method, path) {
            ("GET", "/auth/user/") => (200, r#"{"_id":"u1","username":"tester"}"#.to_string()),
            ("GET", "/character/list/") => (200, r#"[{"_id":"c1"}]"#.to_string()),
            ("GET", "/character/c1/") => {
                let ts = su_clone.lock().unwrap().clone();
                (
                    200,
                    format!(
                        r#"{{"_id":"c1","updatedAt":"{ts}","data":"{{\"name\":{{\"value\":\"Hero\"}}}}","wizard":{{}}}}"#
                    ),
                )
            }
            ("POST", "/character/create/") => {
                *cc_clone.lock().unwrap() = true;
                (
                    200,
                    r#"{"_id":"c2","updatedAt":"2026-01-02T12:00:00Z"}"#.to_string(),
                )
            }
            ("PATCH", "/character/c2/") => {
                let sent: Value = serde_json::from_str(body).unwrap();
                copy.lock()
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .extend(sent.as_object().unwrap().clone());
                (
                    200,
                    r#"{"_id":"c2","updatedAt":"2026-01-02T12:00:05Z"}"#.to_string(),
                )
            }
            ("GET", "/character/c2/") => (200, copy.lock().unwrap().to_string()),
            _ if path.starts_with("/spells/available/") => (200, "[]".to_string()),
            _ if path.starts_with("/spells/custom/") => (200, "[]".to_string()),
            _ => (200, "{}".to_string()),
        });

        let tmp = std::env::temp_dir().join(format!("lss_win_test_{}", current_time_ms()));
        let storage = Storage::open_in_memory(&tmp).unwrap();
        storage.set_jwt(Some("tok"));
        let api = LssApiClient::with_bases(base.clone(), base.clone());
        let snap = SnapshotManager::new(storage.clone(), api.clone());
        let engine = SyncEngine::new(storage.clone(), api.clone(), snap);

        let r1 = engine.sync_all(false);
        assert!(matches!(
            r1,
            SyncResult::Success {
                synced_characters: 1,
                conflicts: 0,
                ..
            }
        ));

        // Offline local edit
        engine
            .apply_local_patch(
                "c1",
                r#"{"data":"{\"name\":{\"value\":\"Offline Hero\"}}"}"#,
            )
            .unwrap();
        assert_eq!(storage.get_dirty_characters().len(), 1);

        // Server advances independently -> conflict
        *server_updated.lock().unwrap() = "2026-01-02T09:00:00Z".to_string();
        let r2 = engine.flush_dirty_only();
        assert!(matches!(r2, SyncResult::Success { conflicts: 1, .. }));

        // Resolve via KEEP_BOTH
        let r3 = engine.resolve_conflict("c1", ConflictResolution::KeepBoth);
        assert!(matches!(r3, SyncResult::Success { conflicts: 0, .. }));
        assert!(*created_called.lock().unwrap());
        assert!(storage
            .get_character("c2")
            .unwrap()
            .raw_json
            .contains("Offline Hero"));

        let _ = ureq::get(&format!("{base}/__stop")).call();
        let _ = std::fs::remove_dir_all(PathBuf::from(tmp));
    }
}

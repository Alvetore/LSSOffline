use chrono::Utc;
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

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
    is_syncing: Arc<AtomicBool>,
}

impl SyncEngine {
    pub fn new(storage: Storage, api: LssApiClient, snapshot: SnapshotManager) -> Self {
        Self {
            storage,
            api,
            snapshot,
            sync_mutex: Arc::new(Mutex::new(())),
            is_syncing: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_syncing(&self) -> bool {
        self.is_syncing.load(Ordering::SeqCst)
    }

    pub fn apply_local_patch(&self, char_id: &str, patch_body_json: &str) -> Result<String, String> {
        let existing = self.storage.get_character(char_id);
        if let Some(ref ex) = existing {
            if ex.sync_state == SyncState::Synced
                && doc_merger::is_no_op_patch(Some(&ex.raw_json), patch_body_json)
            {
                let updated_at = ex
                    .base_updated_at
                    .clone()
                    .unwrap_or_else(|| Utc::now().to_rfc3339());
                return Ok(serde_json::json!({
                    "_id": char_id,
                    "updatedAt": updated_at
                })
                .to_string());
            }
        }

        let now_iso = Utc::now().to_rfc3339();
        let merged = doc_merger::apply_local_patch(
            existing.as_ref().map(|c| c.raw_json.as_str()),
            char_id,
            patch_body_json,
            &now_iso,
        )?;

        let updated_meta = if merged.patch_kind == PatchKind::Metadata {
            Some(doc_merger::merge_pending_metadata(
                existing
                    .as_ref()
                    .and_then(|c| c.pending_metadata_json.as_deref()),
                &merged.metadata_keys,
            ))
        } else {
            existing.as_ref().and_then(|c| c.pending_metadata_json.clone())
        };

        let new_entity = CharacterRecord {
            id: char_id.to_string(),
            raw_json: merged.merged_character_json,
            base_server_json: existing
                .as_ref()
                .and_then(|c| c.base_server_json.clone().or_else(|| Some(c.raw_json.clone()))),
            base_updated_at: existing.as_ref().and_then(|c| {
                c.base_updated_at
                    .clone()
                    .or_else(|| doc_merger::extract_updated_at(&c.raw_json))
            }),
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
            conflict_server_json: existing.as_ref().and_then(|c| c.conflict_server_json.clone()),
            conflict_server_updated_at: existing
                .as_ref()
                .and_then(|c| c.conflict_server_updated_at.clone()),
            sort_order: existing.as_ref().map(|c| c.sort_order).unwrap_or(0),
        };
        self.storage.upsert_character(&new_entity)?;
        Ok(merged.synthetic_response_json)
    }

    pub fn record_live_server_character(&self, char_id: &str, raw_char_json: &str) {
        let existing = self.storage.get_character(char_id);
        if let Some(ref ex) = existing {
            if ex.sync_state != SyncState::Synced {
                return;
            }
        }
        let updated_at = doc_merger::extract_updated_at(raw_char_json);
        let _ = self.storage.upsert_character(&CharacterRecord {
            id: char_id.to_string(),
            raw_json: raw_char_json.to_string(),
            base_server_json: Some(raw_char_json.to_string()),
            base_updated_at: updated_at.clone(),
            local_updated_at: updated_at,
            has_pending_sheet_patch: false,
            pending_metadata_json: None,
            sync_state: SyncState::Synced,
            conflict_server_json: None,
            conflict_server_updated_at: None,
            sort_order: existing.map(|c| c.sort_order).unwrap_or(0),
        });
    }

    pub fn try_immediate_live_patch(
        &self,
        char_id: &str,
        patch_body_json: &str,
        jwt: Option<&str>,
    ) -> Option<String> {
        let jwt = jwt.filter(|s| !s.trim().is_empty())?;
        if self.storage.get_prefs().force_offline_mode {
            return None;
        }
        if let Some(existing) = self.storage.get_character(char_id) {
            if existing.sync_state == SyncState::Conflict {
                return None;
            }
        }
        match self
            .api
            .patch_api(&format!("/character/{char_id}/"), patch_body_json, jwt)
        {
            Ok(server_resp) => {
                if let Some(new_updated_at) = doc_merger::extract_updated_at(&server_resp) {
                    if let Some(mut updated) = self.storage.get_character(char_id) {
                        updated.base_updated_at = Some(new_updated_at);
                        updated.base_server_json = Some(updated.raw_json.clone());
                        updated.has_pending_sheet_patch = false;
                        updated.pending_metadata_json = None;
                        updated.sync_state = SyncState::Synced;
                        let _ = self.storage.upsert_character(&updated);
                    }
                }
                Some(server_resp)
            }
            Err(ApiClientError::Http { status: 401, .. }) => {
                self.storage.set_auth_required(true);
                None
            }
            Err(_) => None,
        }
    }

    pub fn sync_all(&self, include_snapshot: bool) -> SyncResult {
        let _lock = self.sync_mutex.lock().unwrap();
        self.is_syncing.store(true, Ordering::SeqCst);
        let result = self.sync_all_inner(include_snapshot);
        self.is_syncing.store(false, Ordering::SeqCst);
        result
    }

    fn sync_all_inner(&self, include_snapshot: bool) -> SyncResult {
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
        self.storage.set_auth_required(false);
        self.storage.upsert_kv("/auth/user/", &user_json);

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

        let list_arr = serde_json::from_str::<Value>(&list_json)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();

        let mut server_ids = Vec::new();
        for (index, elem) in list_arr.iter().enumerate() {
            let Some(id) = elem.get("_id").and_then(|v| v.as_str()) else {
                continue;
            };
            server_ids.push(id.to_string());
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

            let existing = self.storage.get_character(id);
            if let Some(mut ex) = existing {
                if ex.sync_state != SyncState::Synced {
                    ex.sort_order = index as i64;
                    let _ = self.storage.upsert_character(&ex);
                    continue;
                }
            }

            let updated_at = doc_merger::extract_updated_at(&full_json);
            let _ = self.storage.upsert_character(&CharacterRecord {
                id: id.to_string(),
                raw_json: full_json.clone(),
                base_server_json: Some(full_json),
                base_updated_at: updated_at.clone(),
                local_updated_at: updated_at,
                has_pending_sheet_patch: false,
                pending_metadata_json: None,
                sync_state: SyncState::Synced,
                conflict_server_json: None,
                conflict_server_updated_at: None,
                sort_order: index as i64,
            });
        }

        if server_ids.is_empty() {
            self.storage.delete_all_synced_characters();
        } else {
            self.storage.delete_synced_not_in(&server_ids);
        }

        self.prefetch_spells_and_avatars(&jwt, &user_json);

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
            match self.flush_dirty_internal(&jwt) {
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
            match resolution {
                ConflictResolution::UseServer => {
                    let server_json = match entity.conflict_server_json.clone() {
                        Some(s) => s,
                        None => self.api.get_api(&format!("/character/{char_id}/"), Some(&jwt))?,
                    };
                    let updated_at = doc_merger::extract_updated_at(&server_json);
                    let mut next = entity.clone();
                    next.raw_json = server_json.clone();
                    next.base_server_json = Some(server_json);
                    next.base_updated_at = updated_at.clone();
                    next.local_updated_at = updated_at;
                    next.has_pending_sheet_patch = false;
                    next.pending_metadata_json = None;
                    next.sync_state = SyncState::Synced;
                    next.conflict_server_json = None;
                    next.conflict_server_updated_at = None;
                    let _ = self.storage.upsert_character(&next);
                }
                ConflictResolution::UseLocal => {
                    let server_updated_at = match entity.conflict_server_updated_at.clone() {
                        Some(s) => Some(s),
                        None => {
                            let s = self.api.get_api(&format!("/character/{char_id}/"), Some(&jwt))?;
                            doc_merger::extract_updated_at(&s)
                        }
                    };
                    self.push_character_patches(&entity, server_updated_at.as_deref(), &jwt)?;
                }
                ConflictResolution::KeepBoth => {
                    let created_json = self.api.post_api("/character/create/", "{}", &jwt)?;
                    let new_id = doc_merger::extract_id(&created_json).ok_or_else(|| {
                        ApiClientError::Transport(
                            "Server did not return _id for /character/create/".to_string(),
                        )
                    })?;
                    let created_updated_at = doc_merger::extract_updated_at(&created_json);
                    let mut copy_entity = entity.clone();
                    copy_entity.id = new_id;
                    copy_entity.base_updated_at = created_updated_at.clone();
                    self.push_character_patches(&copy_entity, created_updated_at.as_deref(), &jwt)?;

                    let server_json = match entity.conflict_server_json.clone() {
                        Some(s) => s,
                        None => self.api.get_api(&format!("/character/{char_id}/"), Some(&jwt))?,
                    };
                    let updated_at = doc_merger::extract_updated_at(&server_json);
                    let mut orig = entity.clone();
                    orig.raw_json = server_json.clone();
                    orig.base_server_json = Some(server_json);
                    orig.base_updated_at = updated_at.clone();
                    orig.local_updated_at = updated_at;
                    orig.has_pending_sheet_patch = false;
                    orig.pending_metadata_json = None;
                    orig.sync_state = SyncState::Synced;
                    orig.conflict_server_json = None;
                    orig.conflict_server_updated_at = None;
                    let _ = self.storage.upsert_character(&orig);
                }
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

    fn flush_dirty_internal(&self, jwt: &str) -> Result<(), ApiClientError> {
        for entity in self.storage.get_dirty_characters() {
            let server_json = self
                .api
                .get_api(&format!("/character/{}/", entity.id), Some(jwt))?;
            let server_updated_at = doc_merger::extract_updated_at(&server_json);

            if let (Some(base), Some(srv)) = (
                entity.base_updated_at.as_deref().filter(|s| !s.is_empty()),
                server_updated_at.as_deref().filter(|s| !s.is_empty()),
            ) {
                if base != srv {
                    let mut conflict = entity;
                    conflict.sync_state = SyncState::Conflict;
                    conflict.conflict_server_json = Some(server_json);
                    conflict.conflict_server_updated_at = Some(srv.to_string());
                    let _ = self.storage.upsert_character(&conflict);
                    continue;
                }
            }

            let target_ts = server_updated_at
                .as_deref()
                .or(entity.base_updated_at.as_deref());
            match self.push_character_patches(&entity, target_ts, jwt) {
                Ok(()) => {}
                Err(ApiClientError::Http { status, .. }) if status == 409 || status == 412 => {
                    let latest = self
                        .api
                        .get_api(&format!("/character/{}/", entity.id), Some(jwt))
                        .ok();
                    let latest_ts = latest
                        .as_deref()
                        .and_then(doc_merger::extract_updated_at);
                    let mut conflict = entity;
                    conflict.sync_state = SyncState::Conflict;
                    conflict.conflict_server_json = latest;
                    conflict.conflict_server_updated_at = latest_ts;
                    let _ = self.storage.upsert_character(&conflict);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn push_character_patches(
        &self,
        entity: &CharacterRecord,
        initial_server_updated_at: Option<&str>,
        jwt: &str,
    ) -> Result<(), ApiClientError> {
        let mut current_updated_at = initial_server_updated_at.map(str::to_string);
        if entity.has_pending_sheet_patch {
            let sheet_body = doc_merger::build_sheet_patch_body(
                &entity.raw_json,
                current_updated_at.as_deref(),
            );
            let resp = self.api.patch_api(
                &format!("/character/{}/", entity.id),
                &sheet_body,
                jwt,
            )?;
            if let Some(ts) = doc_merger::extract_updated_at(&resp) {
                current_updated_at = Some(ts);
            }
        }
        if let Some(ref pending_meta) = entity.pending_metadata_json {
            if !pending_meta.trim().is_empty() {
                let meta_body = doc_merger::build_metadata_patch_body(
                    pending_meta,
                    current_updated_at.as_deref(),
                );
                let resp = self.api.patch_api(
                    &format!("/character/{}/", entity.id),
                    &meta_body,
                    jwt,
                )?;
                if let Some(ts) = doc_merger::extract_updated_at(&resp) {
                    current_updated_at = Some(ts);
                }
            }
        }
        let fresh_json = self
            .api
            .get_api(&format!("/character/{}/", entity.id), Some(jwt))
            .unwrap_or_else(|_| entity.raw_json.clone());
        let final_updated_at = doc_merger::extract_updated_at(&fresh_json).or(current_updated_at);
        let mut synced = entity.clone();
        synced.raw_json = fresh_json.clone();
        synced.base_server_json = Some(fresh_json);
        synced.base_updated_at = final_updated_at.clone();
        synced.local_updated_at = final_updated_at;
        synced.has_pending_sheet_patch = false;
        synced.pending_metadata_json = None;
        synced.sync_state = SyncState::Synced;
        synced.conflict_server_json = None;
        synced.conflict_server_updated_at = None;
        let _ = self.storage.upsert_character(&synced);
        Ok(())
    }

    fn prefetch_spells_and_avatars(&self, jwt: &str, user_json: &str) {
        let mut spell_entities = Vec::new();
        let all_classes = "artificer,bard,cleric,druid,paladin,ranger,sorcerer,warlock,wizard";

        for edition in ["2014", "2024"] {
            let avail_path =
                format!("/spells/available/?classes={all_classes}&characterId=&edition={edition}");
            if let Ok(raw) = self.api.get_api(&avail_path, Some(jwt)) {
                self.storage
                    .upsert_kv(&format!("/spells/available/all/{edition}"), &raw);
                collect_spells_from_nested_array(&raw, edition, &mut spell_entities);
            }
        }
        if let Ok(raw) = self.api.get_api("/spells/custom/", Some(jwt)) {
            self.storage.upsert_kv("/spells/custom/", &raw);
            collect_spells_from_flat_array(&raw, "custom", &mut spell_entities);
        }
        for cls_path in [
            "/spells/classes/",
            "/spells/classes/?characterId=&edition=2014",
            "/spells/classes/?characterId=&edition=2024",
        ] {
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

        for (edition, ids) in ids_by_ed {
            let vec_ids: Vec<String> = ids.into_iter().collect();
            for batch in vec_ids.chunks(60) {
                let joined = batch.join(",");
                let path =
                    format!("/spells/list/?ids={joined}&full=true&description=true&edition={edition}");
                if let Ok(raw) = self.api.get_api(&path, Some(jwt)) {
                    collect_spells_from_nested_array(&raw, &edition, &mut spell_entities);
                }
            }
        }
        for (edition, slugs) in slugs_by_ed {
            let vec_slugs: Vec<String> = slugs.into_iter().collect();
            for batch in vec_slugs.chunks(60) {
                let joined = batch.join(",");
                let path = format!("/spells/by-slug/?slugs={joined}&edition={edition}");
                if let Ok(raw) = self.api.get_api(&path, Some(jwt)) {
                    collect_spells_from_flat_array(&raw, &edition, &mut spell_entities);
                }
            }
        }

        let _ = self.storage.upsert_spells(&spell_entities);
        self.snapshot.ensure_avatars_cached(&avatar_urls);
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

fn collect_spells_from_flat_array(raw_json: &str, edition: &str, out: &mut Vec<CachedSpellRecord>) {
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(raw_json) else {
        return;
    };
    for elem in arr {
        if let Some(rec) = to_spell_record(&elem, edition) {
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
                if let Some(rec) = to_spell_record(&elem, edition) {
                    out.push(rec);
                }
            }
        }
    }
}

fn to_spell_record(val: &Value, edition: &str) -> Option<CachedSpellRecord> {
    let obj = val.as_object()?;
    let id = obj
        .get("_id")
        .or_else(|| obj.get("id"))
        .and_then(|v| v.as_str())?
        .to_string();
    let slug = obj
        .get("slug")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let raw_json = serde_json::to_string(val).ok()?;
    Some(CachedSpellRecord {
        spell_id: id,
        slug,
        edition: edition.to_string(),
        raw_json,
    })
}

fn format_sync_error(err: &ApiClientError) -> String {
    match err {
        ApiClientError::Http { status, .. } => format!("Ошибка сервера ({status})"),
        ApiClientError::Transport(msg) => msg.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;

    fn spawn_mock_http<F>(handler: F) -> (String, std::thread::JoinHandle<()>)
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
                let mut buf = [0u8; 8192];
                let Ok(n) = stream.read(&mut buf) else { continue };
                if n == 0 {
                    continue;
                }
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = raw.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let body = raw.split("\r\n\r\n").nth(1).unwrap_or("");
                if path == "/__stop" {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    break;
                }
                let (status, resp_body) = handler(method, path, body);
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

        let (base, _srv) = spawn_mock_http(move |method, path, _body| match (method, path) {
            ("GET", "/auth/user/") => (200, r#"{"_id":"u1","username":"tester"}"#.to_string()),
            ("GET", "/character/list/") => (200, r#"[{"_id":"c1"}]"#.to_string()),
            ("GET", "/character/c1/") => {
                let ts = su_clone.lock().unwrap().clone();
                (200, format!(r#"{{"_id":"c1","updatedAt":"{ts}","data":"{{\"name\":{{\"value\":\"Hero\"}}}}","wizard":{{}}}}"#))
            }
            ("POST", "/character/create/") => {
                *cc_clone.lock().unwrap() = true;
                (200, r#"{"_id":"c2","updatedAt":"2026-01-02T12:00:00Z"}"#.to_string())
            }
            ("PATCH", "/character/c2/") => {
                (200, r#"{"_id":"c2","updatedAt":"2026-01-02T12:00:05Z"}"#.to_string())
            }
            ("GET", "/character/c2/") => {
                (200, r#"{"_id":"c2","updatedAt":"2026-01-02T12:00:05Z","data":"{}"}"#.to_string())
            }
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
        assert!(matches!(r1, SyncResult::Success { synced_characters: 1, conflicts: 0, .. }));

        // Offline local edit
        engine
            .apply_local_patch("c1", r#"{"data":"{\"name\":{\"value\":\"Offline Hero\"}}"}"#)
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

        let _ = ureq::get(&format!("{base}/__stop")).call();
        let _ = std::fs::remove_dir_all(PathBuf::from(tmp));
    }
}

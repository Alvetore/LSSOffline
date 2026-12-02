use rusqlite::{params, Connection, OptionalExtension};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::spell_resolver::CachedSpellRecord;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncState {
    Synced,
    Dirty,
    Conflict,
}

impl SyncState {
    pub fn as_str(&self) -> &'static str {
        match self {
            SyncState::Synced => "SYNCED",
            SyncState::Dirty => "DIRTY",
            SyncState::Conflict => "CONFLICT",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "DIRTY" => SyncState::Dirty,
            "CONFLICT" => SyncState::Conflict,
            _ => SyncState::Synced,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CharacterRecord {
    pub id: String,
    pub raw_json: String,
    pub base_server_json: Option<String>,
    pub base_updated_at: Option<String>,
    pub local_updated_at: Option<String>,
    pub has_pending_sheet_patch: bool,
    pub pending_metadata_json: Option<String>,
    pub sync_state: SyncState,
    pub conflict_server_json: Option<String>,
    pub conflict_server_updated_at: Option<String>,
    pub sort_order: i64,
}

#[derive(Debug, Clone, Default)]
pub struct PrefsState {
    pub jwt: Option<String>,
    pub active_snapshot_hash: Option<String>,
    pub last_full_sync_at_ms: i64,
    pub force_offline_mode: bool,
    pub auth_required: bool,
    pub last_sync_error: Option<String>,
}

#[derive(Clone)]
pub struct Storage {
    conn: Arc<Mutex<Connection>>,
    pub data_root: PathBuf,
    pub snapshots_root: PathBuf,
    pub avatars_root: PathBuf,
    pub webview_profile_dir: PathBuf,
    #[allow(dead_code)]
    pub exports_dir: PathBuf,
}

impl Storage {
    pub fn open_portable() -> Result<Self, String> {
        let data_root = resolve_portable_data_root()?;
        Self::open_at_dir(&data_root)
    }

    pub fn open_at_dir(data_root: &Path) -> Result<Self, String> {
        fs::create_dir_all(data_root).map_err(|e| format!("create data dir: {e}"))?;
        let snapshots_root = data_root.join("snapshots");
        let avatars_root = data_root.join("avatars");
        let webview_profile_dir = data_root.join("WebView2Profile");
        let exports_dir = data_root.join("exports");

        for dir in [&snapshots_root, &avatars_root, &webview_profile_dir, &exports_dir] {
            fs::create_dir_all(dir).map_err(|e| format!("create dir {dir:?}: {e}"))?;
        }

        let db_path = data_root.join("lss_offline.db");
        let conn = Connection::open(&db_path).map_err(|e| format!("open sqlite: {e}"))?;
        Self::init_conn(
            conn,
            data_root.to_path_buf(),
            snapshots_root,
            avatars_root,
            webview_profile_dir,
            exports_dir,
        )
    }

    #[cfg(test)]
    pub fn open_in_memory(temp_root: &Path) -> Result<Self, String> {
        let snapshots_root = temp_root.join("snapshots");
        let avatars_root = temp_root.join("avatars");
        let webview_profile_dir = temp_root.join("WebView2Profile");
        let exports_dir = temp_root.join("exports");
        for dir in [&snapshots_root, &avatars_root, &webview_profile_dir, &exports_dir] {
            fs::create_dir_all(dir).map_err(|e| format!("create dir {dir:?}: {e}"))?;
        }
        let conn = Connection::open_in_memory().map_err(|e| format!("sqlite mem: {e}"))?;
        Self::init_conn(
            conn,
            temp_root.to_path_buf(),
            snapshots_root,
            avatars_root,
            webview_profile_dir,
            exports_dir,
        )
    }

    fn init_conn(
        conn: Connection,
        data_root: PathBuf,
        snapshots_root: PathBuf,
        avatars_root: PathBuf,
        webview_profile_dir: PathBuf,
        exports_dir: PathBuf,
    ) -> Result<Self, String> {
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|e| format!("sqlite busy_timeout: {e}"))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;

            CREATE TABLE IF NOT EXISTS characters (
                id TEXT PRIMARY KEY NOT NULL,
                raw_json TEXT NOT NULL,
                base_server_json TEXT,
                base_updated_at TEXT,
                local_updated_at TEXT,
                has_pending_sheet_patch INTEGER NOT NULL DEFAULT 0,
                pending_metadata_json TEXT,
                sync_state TEXT NOT NULL DEFAULT 'SYNCED',
                conflict_server_json TEXT,
                conflict_server_updated_at TEXT,
                sort_order INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS spells (
                cache_key TEXT PRIMARY KEY NOT NULL,
                spell_id TEXT NOT NULL,
                slug TEXT NOT NULL,
                edition TEXT NOT NULL,
                raw_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_spells_edition ON spells(edition);
            CREATE INDEX IF NOT EXISTS idx_spells_slug ON spells(slug);
            CREATE INDEX IF NOT EXISTS idx_spells_id ON spells(spell_id);

            CREATE TABLE IF NOT EXISTS kv_cache (
                cache_key TEXT PRIMARY KEY NOT NULL,
                raw_json TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS prefs (
                k TEXT PRIMARY KEY NOT NULL,
                v TEXT NOT NULL
            );
            ",
        )
        .map_err(|e| format!("init sqlite schema: {e}"))?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            data_root,
            snapshots_root,
            avatars_root,
            webview_profile_dir,
            exports_dir,
        })
    }

    pub fn get_all_characters(&self) -> Vec<CharacterRecord> {
        let guard = self.conn.lock().unwrap();
        let Ok(mut stmt) = guard.prepare(
            "SELECT id, raw_json, base_server_json, base_updated_at, local_updated_at,
                    has_pending_sheet_patch, pending_metadata_json, sync_state,
                    conflict_server_json, conflict_server_updated_at, sort_order
             FROM characters ORDER BY sort_order ASC, id ASC",
        ) else {
            return Vec::new();
        };
        let rows = stmt
            .query_map([], map_character_row)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .collect();
        rows
    }

    pub fn get_character(&self, id: &str) -> Option<CharacterRecord> {
        let guard = self.conn.lock().unwrap();
        guard
            .query_row(
                "SELECT id, raw_json, base_server_json, base_updated_at, local_updated_at,
                        has_pending_sheet_patch, pending_metadata_json, sync_state,
                        conflict_server_json, conflict_server_updated_at, sort_order
                 FROM characters WHERE id = ?1",
                params![id],
                map_character_row,
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn upsert_character(&self, c: &CharacterRecord) -> Result<(), String> {
        let guard = self.conn.lock().unwrap();
        guard
            .execute(
                "INSERT INTO characters (
                    id, raw_json, base_server_json, base_updated_at, local_updated_at,
                    has_pending_sheet_patch, pending_metadata_json, sync_state,
                    conflict_server_json, conflict_server_updated_at, sort_order
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                ON CONFLICT(id) DO UPDATE SET
                    raw_json = excluded.raw_json,
                    base_server_json = excluded.base_server_json,
                    base_updated_at = excluded.base_updated_at,
                    local_updated_at = excluded.local_updated_at,
                    has_pending_sheet_patch = excluded.has_pending_sheet_patch,
                    pending_metadata_json = excluded.pending_metadata_json,
                    sync_state = excluded.sync_state,
                    conflict_server_json = excluded.conflict_server_json,
                    conflict_server_updated_at = excluded.conflict_server_updated_at,
                    sort_order = excluded.sort_order",
                params![
                    c.id,
                    c.raw_json,
                    c.base_server_json,
                    c.base_updated_at,
                    c.local_updated_at,
                    if c.has_pending_sheet_patch { 1i64 } else { 0i64 },
                    c.pending_metadata_json,
                    c.sync_state.as_str(),
                    c.conflict_server_json,
                    c.conflict_server_updated_at,
                    c.sort_order,
                ],
            )
            .map_err(|e| format!("upsert character: {e}"))?;
        Ok(())
    }

    pub fn get_dirty_characters(&self) -> Vec<CharacterRecord> {
        self.get_all_characters()
            .into_iter()
            .filter(|c| c.sync_state == SyncState::Dirty)
            .collect()
    }

    pub fn get_conflict_characters(&self) -> Vec<CharacterRecord> {
        self.get_all_characters()
            .into_iter()
            .filter(|c| c.sync_state == SyncState::Conflict)
            .collect()
    }

    pub fn delete_all_synced_characters(&self) {
        let guard = self.conn.lock().unwrap();
        let _ = guard.execute("DELETE FROM characters WHERE sync_state = 'SYNCED'", []);
    }

    pub fn delete_synced_not_in(&self, keep_ids: &[String]) {
        if keep_ids.is_empty() {
            self.delete_all_synced_characters();
            return;
        }
        let guard = self.conn.lock().unwrap();
        let placeholders: String = (1..=keep_ids.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("DELETE FROM characters WHERE sync_state = 'SYNCED' AND id NOT IN ({placeholders})");
        if let Ok(mut stmt) = guard.prepare(&sql) {
            let refs: Vec<&dyn rusqlite::ToSql> =
                keep_ids.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            let _ = stmt.execute(refs.as_slice());
        };
    }

    pub fn upsert_spells(&self, items: &[CachedSpellRecord]) -> Result<(), String> {
        if items.is_empty() {
            return Ok(());
        }
        let mut guard = self.conn.lock().unwrap();
        let tx = guard.transaction().map_err(|e| format!("tx: {e}"))?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO spells (cache_key, spell_id, slug, edition, raw_json)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(cache_key) DO UPDATE SET
                        spell_id = excluded.spell_id,
                        slug = excluded.slug,
                        edition = excluded.edition,
                        raw_json = excluded.raw_json",
                )
                .map_err(|e| format!("prepare spell: {e}"))?;
            for item in items {
                let cache_key = format!("{}:{}", item.edition, item.spell_id);
                stmt.execute(params![
                    cache_key,
                    item.spell_id,
                    item.slug,
                    item.edition,
                    item.raw_json
                ])
                .map_err(|e| format!("insert spell: {e}"))?;
            }
        }
        tx.commit().map_err(|e| format!("commit spells: {e}"))?;
        Ok(())
    }

    pub fn get_all_spells(&self) -> Vec<CachedSpellRecord> {
        let guard = self.conn.lock().unwrap();
        let Ok(mut stmt) = guard.prepare("SELECT spell_id, slug, edition, raw_json FROM spells") else {
            return Vec::new();
        };
        stmt.query_map([], |row| {
            Ok(CachedSpellRecord {
                spell_id: row.get(0)?,
                slug: row.get(1)?,
                edition: row.get(2)?,
                raw_json: row.get(3)?,
            })
        })
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .collect()
    }

    pub fn count_spells(&self) -> usize {
        let guard = self.conn.lock().unwrap();
        guard
            .query_row("SELECT COUNT(*) FROM spells", [], |row| row.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize
    }

    pub fn get_kv(&self, key: &str) -> Option<String> {
        let guard = self.conn.lock().unwrap();
        guard
            .query_row(
                "SELECT raw_json FROM kv_cache WHERE cache_key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn upsert_kv(&self, key: &str, raw_json: &str) {
        let guard = self.conn.lock().unwrap();
        let now_ms = current_time_ms();
        let _ = guard.execute(
            "INSERT INTO kv_cache (cache_key, raw_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(cache_key) DO UPDATE SET
                raw_json = excluded.raw_json,
                updated_at_ms = excluded.updated_at_ms",
            params![key, raw_json, now_ms],
        );
    }

    pub fn get_prefs(&self) -> PrefsState {
        let guard = self.conn.lock().unwrap();
        let mut state = PrefsState::default();
        if let Ok(mut stmt) = guard.prepare("SELECT k, v FROM prefs") {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            }) {
                for (k, v) in rows.flatten() {
                    match k.as_str() {
                        "jwt" if !v.trim().is_empty() => state.jwt = Some(v),
                        "active_snapshot_hash" if !v.trim().is_empty() => {
                            state.active_snapshot_hash = Some(v)
                        }
                        "last_full_sync_ms" => {
                            state.last_full_sync_at_ms = v.parse::<i64>().unwrap_or(0);
                        }
                        "force_offline_mode" => state.force_offline_mode = v == "1",
                        "auth_required" => state.auth_required = v == "1",
                        "last_sync_error" if !v.trim().is_empty() => {
                            state.last_sync_error = Some(v)
                        }
                        _ => {}
                    }
                }
            }
        }
        state
    }

    pub fn set_pref(&self, key: &str, value: Option<&str>) {
        let guard = self.conn.lock().unwrap();
        match value {
            Some(v) => {
                let _ = guard.execute(
                    "INSERT INTO prefs (k, v) VALUES (?1, ?2)
                     ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                    params![key, v],
                );
            }
            None => {
                let _ = guard.execute("DELETE FROM prefs WHERE k = ?1", params![key]);
            }
        }
    }

    pub fn set_jwt(&self, jwt: Option<&str>) {
        self.set_pref("jwt", jwt.filter(|s| !s.trim().is_empty()));
    }

    pub fn set_active_snapshot_hash(&self, hash: Option<&str>) {
        self.set_pref("active_snapshot_hash", hash.filter(|s| !s.trim().is_empty()));
    }

    pub fn set_last_full_sync_at_ms(&self, ms: i64) {
        let s = ms.to_string();
        self.set_pref("last_full_sync_ms", Some(&s));
    }

    pub fn set_force_offline_mode(&self, enabled: bool) {
        self.set_pref("force_offline_mode", Some(if enabled { "1" } else { "0" }));
    }

    pub fn set_auth_required(&self, required: bool) {
        self.set_pref("auth_required", Some(if required { "1" } else { "0" }));
    }

    pub fn set_last_sync_error(&self, err: Option<&str>) {
        self.set_pref("last_sync_error", err);
    }
}

fn map_character_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CharacterRecord> {
    let has_sheet: i64 = row.get(5)?;
    let sync_str: String = row.get(7)?;
    Ok(CharacterRecord {
        id: row.get(0)?,
        raw_json: row.get(1)?,
        base_server_json: row.get(2)?,
        base_updated_at: row.get(3)?,
        local_updated_at: row.get(4)?,
        has_pending_sheet_patch: has_sheet != 0,
        pending_metadata_json: row.get(6)?,
        sync_state: SyncState::from_str(&sync_str),
        conflict_server_json: row.get(8)?,
        conflict_server_updated_at: row.get(9)?,
        sort_order: row.get(10)?,
    })
}

pub fn current_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn resolve_portable_data_root() -> Result<PathBuf, String> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("LSSOfflineData");
            if is_dir_writable(&candidate) {
                return Ok(candidate);
            }
        }
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let fallback = PathBuf::from(local_app).join("LSSOffline");
        if is_dir_writable(&fallback) {
            return Ok(fallback);
        }
    }
    Ok(std::env::temp_dir().join("LSSOfflineData"))
}

fn is_dir_writable(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".write_probe");
    if fs::write(&probe, b"1").is_ok() {
        let _ = fs::remove_file(&probe);
        true
    } else {
        false
    }
}

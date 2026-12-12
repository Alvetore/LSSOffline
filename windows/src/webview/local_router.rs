use regex::Regex;
use std::sync::OnceLock;
use url::Url;

use crate::core::{doc_merger, spell_resolver};
use crate::storage::{Storage, SyncState};
use crate::sync::api_client::{ApiClientError, LssApiClient};
use crate::sync::sync_engine::SyncEngine;

#[derive(Debug, Clone)]
pub struct BridgeHttpResponse {
    pub status: u16,
    pub status_text: String,
    pub body: String,
    pub passthrough: bool,
    pub content_type: String,
}

impl BridgeHttpResponse {
    pub fn ok(body: String) -> Self {
        Self {
            status: 200,
            status_text: "OK".to_string(),
            body,
            passthrough: false,
            content_type: "application/json; charset=utf-8".to_string(),
        }
    }

    pub fn passthrough() -> Self {
        Self {
            status: 200,
            status_text: "OK".to_string(),
            body: String::new(),
            passthrough: true,
            content_type: "application/json; charset=utf-8".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum RouterSideEffect {
    Authenticated,
    SignedOut,
    OfflinePdfRequested(String),
    DirtyPatchQueued,
}

pub struct LocalApiRouter {
    pub storage: Storage,
    pub api: LssApiClient,
    pub sync_engine: SyncEngine,
}

fn char_detail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/character/([^/]+)/?$").unwrap())
}

fn char_perm_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/character/([^/]+)/permissions/?$").unwrap())
}

fn char_link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/character/([^/]+)/link-access/?$").unwrap())
}

fn vortex_groups_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/vortex/character/([^/]+)/groups/?$").unwrap())
}

fn sheet_events_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/character-api/v1/sheets/([^/]+)/events/?$").unwrap())
}

fn pdf_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/v2/character/([^/]+)/pdf/?$").unwrap())
}

fn spell_detail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/spells/([^/]+)/?$").unwrap())
}

impl LocalApiRouter {
    pub fn handle_api_call(
        &self,
        method: &str,
        raw_url: &str,
        authorization_header: Option<&str>,
        body: Option<&str>,
        system_online: bool,
    ) -> (BridgeHttpResponse, Vec<RouterSideEffect>) {
        let mut effects = Vec::new();
        let jwt_from_header = authorization_header
            .and_then(|h| {
                if h.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("bearer ")) {
                    Some(h[7..].trim())
                } else {
                    None
                }
            })
            .filter(|s| !s.is_empty() && *s != "null" && *s != "undefined")
            .map(|s| s.to_string());

        let prefs = self.storage.get_prefs();
        let active_jwt = jwt_from_header.or_else(|| prefs.jwt.clone());

        let sanitized = raw_url.replace('[', "%5B").replace(']', "%5D");
        let Ok(uri) = Url::parse(&sanitized) else {
            return (BridgeHttpResponse::passthrough(), effects);
        };
        if uri.origin().ascii_serialization() != "https://api.longstoryshort.app" || !uri.username().is_empty() {
            return (unauthorized_response(), effects);
        }
        let path = uri.path().to_string();
        let query = uri.query().map(|q| q.to_string());
        let path_with_query = match query {
            Some(ref q) if !q.is_empty() => format!("{path}?{q}"),
            _ => path.clone(),
        };
        let is_online = !prefs.force_offline_mode && system_online;

        if path.starts_with("/auth/logout") {
            if !is_online || self.sync_engine.change_session(prefs.jwt.as_deref(), None).is_err() {
                return (offline_unavailable("Выход недоступен"), effects);
            }
            effects.push(RouterSideEffect::SignedOut);
            return (BridgeHttpResponse::passthrough(), effects);
        }
        let auth = path.trim_end_matches('/') == "/auth/user";
        if auth {
            let result = self.handle_auth_user(active_jwt.as_deref(), prefs.jwt.as_deref(), is_online);
            if active_jwt != self.storage.get_prefs().jwt {
                return (unauthorized_response(), effects);
            }
            return result;
        }
        let _session = self.sync_engine.session.read().unwrap();
        if self.storage.get_prefs().jwt != active_jwt { return (unauthorized_response(), effects); }
        if active_jwt.is_none() && !path.starts_with("/auth/") && !path.starts_with("/v2/auth/") {
            return (if is_online { BridgeHttpResponse::passthrough() } else { unauthorized_response() }, effects);
        }

        if path.starts_with("/auth/login")
            || path.starts_with("/v2/auth/login")
            || path.starts_with("/auth/register")
            || path.starts_with("/auth/password")
            || path.starts_with("/auth/verify-email")
            || path.starts_with("/auth/email")
            || path.starts_with("/auth/bind")
            || path.starts_with("/files/avatar")
        {
            return (
                if is_online {
                    BridgeHttpResponse::passthrough()
                } else {
                    offline_unavailable("Операция авторизации недоступна без интернета")
                },
                effects,
            );
        }

        if let Some(caps) = pdf_re().captures(&path) {
            return if is_online {
                (BridgeHttpResponse::passthrough(), effects)
            } else {
                effects.push(RouterSideEffect::OfflinePdfRequested(caps[1].to_string()));
                (BridgeHttpResponse::ok(String::new()), effects)
            };
        }

        if path == "/character/list/" || path == "/character/list" {
            return (self.handle_character_list(active_jwt.as_deref(), is_online), effects);
        }

        if let Some(caps) = char_detail_re().captures(&path) {
            let char_id = &caps[1];
            if !matches!(char_id, "list" | "create" | "party" | "multi") {
                return match method {
                    "GET" => (
                        self.handle_character_get(char_id, active_jwt.as_deref(), is_online),
                        effects,
                    ),
                    "PATCH" => {
                        let (resp, queued) = self.handle_character_patch(
                            char_id,
                            body.unwrap_or("{}"),
                            active_jwt.as_deref(),
                            is_online,
                        );
                        if queued {
                            effects.push(RouterSideEffect::DirtyPatchQueued);
                        }
                        (resp, effects)
                    }
                    _ => (
                        if is_online {
                            BridgeHttpResponse::passthrough()
                        } else {
                            offline_unavailable("Недоступно без интернета")
                        },
                        effects,
                    ),
                };
            }
        }

        if char_link_re().is_match(&path)
            || path == "/character/create/"
            || path == "/v2/character/create/"
            || path == "/character/party/"
            || path.starts_with("/character/multi")
            || method == "POST"
            || method == "DELETE"
        {
            return (
                if is_online {
                    BridgeHttpResponse::passthrough()
                } else {
                    offline_unavailable("Создание и удаление недоступны без интернета")
                },
                effects,
            );
        }

        if path.starts_with("/spells/") {
            return (
                self.handle_spells(
                    &path,
                    &path_with_query,
                    query.as_deref(),
                    active_jwt.as_deref(),
                    is_online,
                ),
                effects,
            );
        }

        let trimmed = path.trim_end_matches('/');
        if sheet_events_re().is_match(&path)
            || trimmed.ends_with("/events")
            || trimmed == "/messenger/connect"
        {
            return (
                if is_online {
                    BridgeHttpResponse::passthrough()
                } else {
                    BridgeHttpResponse {
                        status: 200,
                        status_text: "OK".to_string(),
                        body: ": ok\n\n".to_string(),
                        passthrough: false,
                        content_type: "text/event-stream; charset=utf-8".to_string(),
                    }
                },
                effects,
            );
        }

        if method == "GET" {
            let default_fallback = if path == "/auth/limits/" {
                Some(r#"{"characters":30,"spells":120,"datasets":5}"#)
            } else if path == "/auth/tier/" {
                Some(r#"{"tier":"free"}"#)
            } else if path == "/tag/list/"
                || path == "/character-dataset/list/"
                || path == "/messenger/list/"
                || vortex_groups_re().is_match(&path)
            {
                Some("[]")
            } else if char_perm_re().is_match(&path) {
                Some(r#"{"access":"owner","users":[]}"#)
            } else {
                None
            };

            if let Some(fallback) = default_fallback {
                return (
                    self.handle_cached_get(
                        &path_with_query,
                        active_jwt.as_deref(),
                        is_online,
                        fallback,
                    ),
                    effects,
                );
            }
        }

        if is_online {
            (BridgeHttpResponse::passthrough(), effects)
        } else if let Some(cached) = self.storage.get_kv(&path_with_query) {
            (BridgeHttpResponse::ok(cached), effects)
        } else {
            (offline_unavailable("Недоступно без интернета"), effects)
        }
    }

    fn handle_auth_user(
        &self, active_jwt: Option<&str>, expected: Option<&str>, is_online: bool,
    ) -> (BridgeHttpResponse, Vec<RouterSideEffect>) {
        let mut effects = Vec::new();
        if active_jwt != expected {
            if let Some(jwt) = active_jwt.filter(|_| is_online) {
                if let Ok(profile) = self.api.get_api("/auth/user/", Some(jwt)) {
                    if self.sync_engine.change_session(expected, Some((jwt, &profile))).is_ok() {
                        effects.push(RouterSideEffect::Authenticated);
                        return (BridgeHttpResponse::ok(profile), effects);
                    }
                }
            }
            return (unauthorized_response(), effects);
        }
        if expected.is_none() { return (unauthorized_response(), effects); }
        let cached_user = self.storage.get_kv("/auth/user/");
        let has_dirty = !self.storage.get_dirty_characters().is_empty()
            || !self.storage.get_conflict_characters().is_empty();

        if expected != self.storage.get_prefs().jwt.as_deref() { return (unauthorized_response(), effects); }
        if !is_online {
            return (
                match cached_user {
                    Some(u) => BridgeHttpResponse::ok(u),
                    None => unauthorized_response(),
                },
                effects,
            );
        }

        let Some(jwt) = active_jwt else {return (unauthorized_response(), effects);};

        let res = if cached_user.is_some() {
            self.api.get_api_fast("/auth/user/", Some(jwt))
        } else {
            self.api.get_api("/auth/user/", Some(jwt))
        };

        match res {
            Ok(live) => {
                if self.sync_engine.change_session(expected, Some((jwt, &live))).is_err() {
                    return (unauthorized_response(), effects);
                }
                effects.push(RouterSideEffect::Authenticated);
                (BridgeHttpResponse::ok(live), effects)
            }
            Err(ApiClientError::Http { status: 401, body }) => {
                self.storage.set_auth_required(true);
                if let Some(u) = cached_user.filter(|_| has_dirty) {
                    (BridgeHttpResponse::ok(u), effects)
                } else {
                    (
                        BridgeHttpResponse {
                            status: 401,
                            status_text: "Error".to_string(),
                            body,
                            passthrough: false,
                            content_type: "application/json; charset=utf-8".to_string(),
                        },
                        effects,
                    )
                }
            }
            Err(ApiClientError::Http { status, body }) => (
                BridgeHttpResponse {
                    status,
                    status_text: "Error".to_string(),
                    body,
                    passthrough: false,
                    content_type: "application/json; charset=utf-8".to_string(),
                },
                effects,
            ),
            Err(_) => (
                match cached_user {
                    Some(u) => BridgeHttpResponse::ok(u),
                    None => offline_unavailable("Недоступно без интернета"),
                },
                effects,
            ),
        }
    }

    fn handle_character_list(&self, active_jwt: Option<&str>, is_online: bool) -> BridgeHttpResponse {
        let local_chars = self.storage.get_all_characters();
        let has_local_mods = local_chars.iter().any(|c| c.sync_state != SyncState::Synced);

        if !is_online || has_local_mods {
            if !local_chars.is_empty() {
                let raw_list: Vec<String> = local_chars.into_iter().map(|c| c.raw_json).collect();
                return BridgeHttpResponse::ok(doc_merger::rebuild_character_list_json(&raw_list));
            }
            if !is_online {
                return BridgeHttpResponse::ok("[]".to_string());
            }
        }

        let Some(jwt) = active_jwt.filter(|s| !s.trim().is_empty()) else {
            return unauthorized_response();
        };

        let res = if !local_chars.is_empty() {
            self.api.get_api_fast("/character/list/", Some(jwt))
        } else {
            self.api.get_api("/character/list/", Some(jwt))
        };

        match res {
            Ok(live) => BridgeHttpResponse::ok(live),
            Err(ApiClientError::Http { status: 401, body }) => {
                if !local_chars.is_empty() {
                    self.storage.set_auth_required(true);
                    let raw_list: Vec<String> =
                        local_chars.into_iter().map(|c| c.raw_json).collect();
                    BridgeHttpResponse::ok(doc_merger::rebuild_character_list_json(&raw_list))
                } else {
                    BridgeHttpResponse {
                        status: 401,
                        status_text: "Error".to_string(),
                        body,
                        passthrough: false,
                        content_type: "application/json; charset=utf-8".to_string(),
                    }
                }
            }
            Err(ApiClientError::Http { status, body }) => BridgeHttpResponse {
                status,
                status_text: "Error".to_string(),
                body,
                passthrough: false,
                content_type: "application/json; charset=utf-8".to_string(),
            },
            Err(_) => {
                let raw_list: Vec<String> = local_chars.into_iter().map(|c| c.raw_json).collect();
                BridgeHttpResponse::ok(doc_merger::rebuild_character_list_json(&raw_list))
            }
        }
    }

    fn handle_character_get(
        &self,
        char_id: &str,
        active_jwt: Option<&str>,
        is_online: bool,
    ) -> BridgeHttpResponse {
        let existing = self.storage.get_character(char_id);
        if let Some(ref ex) = existing {
            if ex.sync_state != SyncState::Synced {
                return BridgeHttpResponse::ok(ex.raw_json.clone());
            }
        }

        if !is_online {
            return match existing {
                Some(ex) => BridgeHttpResponse::ok(ex.raw_json),
                None => BridgeHttpResponse {
                    status: 404,
                    status_text: "Not Found".to_string(),
                    body: r#"{"statusCode":404,"message":"Персонаж не закэширован оффлайн"}"#
                        .to_string(),
                    passthrough: false,
                    content_type: "application/json; charset=utf-8".to_string(),
                },
            };
        }

        let Some(jwt) = active_jwt.filter(|s| !s.trim().is_empty()) else {
            return match existing {
                Some(ex) => BridgeHttpResponse::ok(ex.raw_json),
                None => unauthorized_response(),
            };
        };

        let path = format!("/character/{char_id}/");
        let res = if existing.is_some() {
            self.api.get_api_fast(&path, Some(jwt))
        } else {
            self.api.get_api(&path, Some(jwt))
        };

        match res {
            Ok(live) => {
                match self.sync_engine.record_if_unchanged(char_id, &live, existing, None) {
                    Ok(raw) => BridgeHttpResponse::ok(raw),
                    Err(_) => offline_unavailable("Не удалось сохранить персонажа"),
                }
            }
            Err(ApiClientError::Http { status: 401, body }) => {
                if let Some(ex) = existing {
                    self.storage.set_auth_required(true);
                    BridgeHttpResponse::ok(ex.raw_json)
                } else {
                    BridgeHttpResponse {
                        status: 401,
                        status_text: "Error".to_string(),
                        body,
                        passthrough: false,
                        content_type: "application/json; charset=utf-8".to_string(),
                    }
                }
            }
            Err(ApiClientError::Http { status, body }) => BridgeHttpResponse {
                status,
                status_text: "Error".to_string(),
                body,
                passthrough: false,
                content_type: "application/json; charset=utf-8".to_string(),
            },
            Err(_) => match existing {
                Some(ex) => BridgeHttpResponse::ok(ex.raw_json),
                None => offline_unavailable("Недоступно без интернета"),
            },
        }
    }

    fn handle_character_patch(
        &self,
        char_id: &str,
        body: &str,
        active_jwt: Option<&str>,
        is_online: bool,
    ) -> (BridgeHttpResponse, bool) {
        let Ok(synthetic_resp) = self.sync_engine.apply_local_patch(char_id, body) else {
            return (BridgeHttpResponse {
                status: 500, status_text: "Save failed".into(),
                ..BridgeHttpResponse::ok(r#"{"message":"Не удалось сохранить правку"}"#.into())
            }, false);
        };

        if is_online {
            if let Some(jwt) = active_jwt.filter(|s| !s.trim().is_empty()) {
                if let Some(live_resp) =
                    self.sync_engine
                        .try_immediate_live_patch(char_id, Some(jwt))
                {
                    return (BridgeHttpResponse::ok(live_resp), false);
                }
            }
        }

        (BridgeHttpResponse::ok(synthetic_resp), true)
    }

    fn handle_spells(
        &self,
        path: &str,
        path_with_query: &str,
        query: Option<&str>,
        active_jwt: Option<&str>,
        is_online: bool,
    ) -> BridgeHttpResponse {
        let params = spell_resolver::parse_query_params(query);
        let edition = params.get("edition").map(String::as_str)
            .filter(|e| matches!(*e, "2014" | "2024"))
            .unwrap_or("2024");
        let detail_id = spell_detail_re().captures(path)
            .and_then(|caps| caps.get(1)).map(|m| m.as_str())
            .filter(|id| !matches!(*id, "list" | "by-slug" | "available" | "custom" | "classes"));
        if is_online {
            if let Some(jwt) = active_jwt.filter(|s| !s.trim().is_empty()) {
                if let Ok(live) = self.api.get_api(path_with_query, Some(jwt)) {
                    if let Some(id) = detail_id {
                        if let Some(row) = spell_resolver::CachedSpellRecord::detail(&live, id, edition) {
                            let _ = self.storage.upsert_spells(&[row]);
                        }
                    } else if path == "/spells/custom/" || path == "/spells/classes/" {
                        self.storage.upsert_kv(path_with_query, &live);
                    }
                    return BridgeHttpResponse::ok(live);
                }
            }
        }

        if let Some(id) = detail_id {
            return BridgeHttpResponse::ok(self.storage.get_spell(edition, id)
                .unwrap_or_else(|| "[]".into()));
        }
        let spells = self.storage.get_all_spells();

        if path == "/spells/list/" || path == "/spells/list" {
            let body = spell_resolver::build_spell_list_response(
                params.get("ids").map(String::as_str),
                edition,
                &spells,
            );
            BridgeHttpResponse::ok(body)
        } else if path == "/spells/by-slug/" || path == "/spells/by-slug" {
            let body = spell_resolver::build_spells_by_slug_response(
                params.get("slugs").map(String::as_str),
                edition,
                &spells,
            );
            BridgeHttpResponse::ok(body)
        } else if path == "/spells/available/" || path == "/spells/available" {
            let body = spell_resolver::build_available_spells_response(
                params.get("classes").map(String::as_str),
                edition,
                &spells,
            );
            BridgeHttpResponse::ok(body)
        } else if path == "/spells/custom/" || path == "/spells/custom" {
            let cached = self
                .storage
                .get_kv("/spells/custom/")
                .unwrap_or_else(|| "[]".to_string());
            BridgeHttpResponse::ok(cached)
        } else if path == "/spells/classes/" || path == "/spells/classes" {
            let cached = self
                .storage
                .get_kv(path_with_query)
                .or_else(|| self.storage.get_kv("/spells/classes/"))
                .unwrap_or_else(|| "[]".to_string());
            BridgeHttpResponse::ok(cached)
        } else {
            BridgeHttpResponse::ok("[]".to_string())
        }
    }

    fn handle_cached_get(
        &self,
        path_with_query: &str,
        active_jwt: Option<&str>,
        is_online: bool,
        fallback_json: &str,
    ) -> BridgeHttpResponse {
        let cached = self.storage.get_kv(path_with_query);
        let Some(jwt) = active_jwt.filter(|s| !s.trim().is_empty()) else {
            return BridgeHttpResponse::ok(cached.unwrap_or_else(|| fallback_json.to_string()));
        };
        if !is_online {
            return BridgeHttpResponse::ok(cached.unwrap_or_else(|| fallback_json.to_string()));
        }

        let res = if cached.is_some() {
            self.api.get_api_fast(path_with_query, Some(jwt))
        } else {
            self.api.get_api(path_with_query, Some(jwt))
        };

        match res {
            Ok(live) => {
                self.storage.upsert_kv(path_with_query, &live);
                BridgeHttpResponse::ok(live)
            }
            Err(_) => BridgeHttpResponse::ok(cached.unwrap_or_else(|| fallback_json.to_string())),
        }
    }
}

fn unauthorized_response() -> BridgeHttpResponse {
    BridgeHttpResponse {
        status: 401,
        status_text: "Unauthorized".to_string(),
        body: r#"{"statusCode":401,"message":"Unauthorized"}"#.to_string(),
        passthrough: false,
        content_type: "application/json; charset=utf-8".to_string(),
    }
}

fn offline_unavailable(message: &str) -> BridgeHttpResponse {
    let encoded = serde_json::to_string(message).unwrap_or_else(|_| "\"Offline\"".to_string());
    BridgeHttpResponse {
        status: 503,
        status_text: "Service Unavailable".to_string(),
        body: format!(r#"{{"statusCode":503,"message":{encoded}}}"#),
        passthrough: false,
        content_type: "application/json; charset=utf-8".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::spell_resolver::CachedSpellRecord;
    use crate::storage::current_time_ms;
    use crate::sync::snapshot::SnapshotManager;
    use std::path::PathBuf;

    #[test]
    fn offline_router_serves_cached_character_list_patches_and_spells() {
        let tmp = std::env::temp_dir().join(format!("lss_router_test_{}", current_time_ms()));
        let storage = Storage::open_in_memory(&tmp).unwrap();
        storage.set_jwt(Some("jwt-tok"));
        storage.upsert_kv("/auth/user/", r#"{"_id":"u1","username":"dm"}"#);
        storage
            .upsert_spells(&[CachedSpellRecord {
                spell_id: "sp1".to_string(),
                slug: "shield".to_string(),
                edition: "2024".to_string(),
                raw_json: r#"{"_id":"sp1","slug":"shield","level":1,"classes":["wizard"]}"#
                    .to_string(),
            }])
            .unwrap();

        let api = LssApiClient::new_default();
        let snap = SnapshotManager::new(storage.clone(), api.clone());
        let engine = SyncEngine::new(storage.clone(), api.clone(), snap);
        engine.record_live_server_character(
            "c1",
            r#"{"_id":"c1","updatedAt":"2026-01-01T00:00:00Z","data":"{\"name\":{\"value\":\"Арагорн\"}}","wizard":{}}"#,
        );

        let router = LocalApiRouter {
            storage: storage.clone(),
            api,
            sync_engine: engine,
        };

        // 1. Offline auth/user serves cached user
        let (r_user, _) = router.handle_api_call("GET", "https://api.longstoryshort.app/auth/user/", None, None, false);
        assert_eq!(r_user.status, 200);
        assert!(r_user.body.contains("dm"));

        // 2. Offline PATCH marks character dirty & queues sync
        let (r_patch, eff_patch) = router.handle_api_call(
            "PATCH",
            "https://api.longstoryshort.app/character/c1/",
            None,
            Some(r#"{"data":"{\"name\":{\"value\":\"Странник\"}}"}"#),
            false,
        );
        assert_eq!(r_patch.status, 200);
        assert_eq!(eff_patch.len(), 1);
        assert_eq!(storage.get_dirty_characters().len(), 1);

        // 3. Offline character list returns modified local doc
        let (r_list, _) = router.handle_api_call("GET", "https://api.longstoryshort.app/character/list/", None, None, false);
        assert_eq!(r_list.status, 200);
        assert!(r_list.body.contains("Странник"));

        // 4. Offline spells list
        let (r_sp, _) = router.handle_api_call(
            "GET",
            "https://api.longstoryshort.app/spells/list/?ids=sp1&edition=2024",
            None,
            None,
            false,
        );
        assert_eq!(r_sp.status, 200);
        assert!(r_sp.body.contains("shield"));

        // 5. Offline PDF triggers side effect
        let (r_pdf, eff_pdf) = router.handle_api_call(
            "GET",
            "https://api.longstoryshort.app/v2/character/c1/pdf",
            None,
            None,
            false,
        );
        assert_eq!(r_pdf.status, 200);
        assert!(matches!(eff_pdf.first(), Some(RouterSideEffect::OfflinePdfRequested(id)) if id == "c1"));

        let _ = std::fs::remove_dir_all(PathBuf::from(tmp));
    }
}

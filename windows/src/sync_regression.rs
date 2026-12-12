use crate::storage::{Storage, SyncState};
use crate::sync::{
    api_client::LssApiClient,
    snapshot::SnapshotManager,
    sync_engine::{ConflictResolution, SyncEngine},
};
use crate::webview::local_router::LocalApiRouter;
use std::{
    sync::{Arc, Mutex},
    thread,
};

const C1: &str = r#"{"_id":"c1","updatedAt":"t1","data":"{\"hp\":25}","edition":"2014"}"#;
const SHEET: &str = r#"{"data":"{\"hp\":10}"}"#;
const META: &str = r#"{"tags":["a"]}"#;
const URL: &str = "https://api.longstoryshort.app/character/c1/";
struct Fixture {
    router: Option<LocalApiRouter>,
    server: Option<thread::JoinHandle<()>>,
}

impl std::ops::Deref for Fixture {
    type Target = LocalApiRouter;
    fn deref(&self) -> &Self::Target {
        self.router.as_ref().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let router = self.router.take().unwrap();
        let root = router.storage.data_root.clone();
        let _ = ureq::get(&format!("{}/__stop", router.api.api_base_url)).call();
        let _ = self.server.take().unwrap().join();
        drop(router);
        let _ = std::fs::remove_dir_all(root);
    }
}

fn setup(handler: impl Fn(&str, &str, &str) -> (u16, String) + Send + Sync + 'static) -> Fixture {
    let (base, server) = crate::sync::sync_engine::tests::spawn_mock_http(handler);
    let dir = std::env::temp_dir().join(format!(
        "lss_regression_{}_{}",
        std::process::id(),
        base.rsplit(':').next().unwrap()
    ));
    std::fs::create_dir(&dir).unwrap();
    let storage = Storage::open_at_dir(&dir).unwrap();
    storage.set_jwt(Some("test"));
    let api = LssApiClient::with_bases(base.clone(), base);
    let snap = SnapshotManager::new(storage.clone(), api.clone());
    let sync_engine = SyncEngine::new(storage.clone(), api.clone(), snap);
    sync_engine.record_live_server_character("c1", C1);
    Fixture {
        router: Some(LocalApiRouter {
            storage,
            api,
            sync_engine,
        }),
        server: Some(server),
    }
}

fn server(m: &str, p: &str, _: &str) -> (u16, String) {
    (
        200,
        match (m, p) {
            ("GET", "/auth/user/") => r#"{"_id":"user"}"#,
            ("GET", "/character/c1/") => C1,
            ("GET", "/character/c2/") => r#"{"_id":"c2","data":"{}","updatedAt":"t3"}"#,
            ("POST", "/character/create/") => r#"{"_id":"c2","updatedAt":"t1"}"#,
            ("PATCH", "/character/c1/") => r#"{"_id":"c1","updatedAt":"t2"}"#,
            ("PATCH", "/character/c2/") => r#"{"_id":"c2","updatedAt":"t3"}"#,
            _ => "{}",
        }
        .into(),
    )
}
fn conflict(r: &LocalApiRouter) {
    r.sync_engine.apply_local_patch("c1", META).unwrap();
    let mut c = r.storage.get_character("c1").unwrap();
    c.sync_state = SyncState::Conflict;
    c.conflict_server_json = Some(C1.replace("t1", "t2"));
    c.conflict_server_updated_at = Some("t2".into());
    r.storage.update_character("c1", |_| Ok(Some(c))).unwrap();
}
#[test]
fn earlier_offline_sheet_survives_live_metadata() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    let r = setup(move |m, p, b| {
        if m == "PATCH" {
            log.lock().unwrap().push(b.to_string())
        }
        server(m, p, b)
    });
    assert_eq!(
        r.handle_api_call("PATCH", URL, None, Some(SHEET), false)
            .0
            .status,
        200
    );
    assert!(
        r.storage
            .get_character("c1")
            .unwrap()
            .has_pending_sheet_patch
    );
    assert_eq!(
        r.handle_api_call("PATCH", URL, None, Some(META), true)
            .0
            .status,
        200
    );
    let c = r.storage.get_character("c1").unwrap();
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(c.base_updated_at.as_deref(), Some("t2"));
    assert_eq!(c.sync_state, SyncState::Synced);
    assert!(
        sent[0].contains("data") && sent[1].contains("tags"),
        "sent={sent:?}, state={:?}, pending={}",
        c.sync_state,
        c.has_pending_sheet_patch
    );
}
#[test]
fn edit_during_flush() {
    let (tx, rx) = std::sync::mpsc::channel();
    let (go, wait) = std::sync::mpsc::channel();
    let wait = Mutex::new(wait);
    let r = setup(move |m, p, b| {
        if m == "PATCH" {
            tx.send(()).unwrap();
            wait.lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(8))
                .unwrap();
        }
        server(m, p, b)
    });
    r.sync_engine.apply_local_patch("c1", SHEET).unwrap();
    let e = r.sync_engine.clone();
    let t = thread::spawn(move || e.flush_dirty_only());
    rx.recv_timeout(std::time::Duration::from_secs(8)).unwrap();
    assert_eq!(
        r.handle_api_call("PATCH", URL, None, Some(META), false)
            .0
            .status,
        200
    );
    assert!(r
        .storage
        .get_character("c1")
        .unwrap()
        .pending_metadata_json
        .is_some());
    go.send(()).unwrap();
    let result = t.join().unwrap();
    let c = r.storage.get_character("c1").unwrap();
    assert!(
        c.pending_metadata_json.is_some(),
        "flush={result:?}, state={:?}, tags present={}",
        c.sync_state,
        c.raw_json.contains("tags")
    );
}
#[test]
fn copy_contains_sheet() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    let r = setup(move |m, p, b| {
        if m == "PATCH" {
            log.lock().unwrap().push(b.to_string())
        }
        server(m, p, b)
    });
    conflict(&r);
    let result = r
        .sync_engine
        .resolve_conflict("c1", ConflictResolution::KeepBoth);
    assert!(matches!(
        result,
        crate::sync::sync_engine::SyncResult::Error(_)
    ));
    assert_eq!(r.storage.get_conflict_characters().len(), 1);
    let sent = sent.lock().unwrap();
    assert!(
        sent.iter().any(|b| b.contains("data")),
        "resolve={result:?}, patches={sent:?}"
    );
}
#[test]
fn invalid_list_preserves_cache() {
    let r = setup(server);
    assert_eq!(r.storage.get_all_characters().len(), 1);
    let result = r.sync_engine.sync_all(false);
    assert!(
        r.storage.get_character("c1").is_some(),
        "server list={{}}, sync={result:?}, cached c1 gone"
    );
}

#[test]
fn offline_cards_merge_catalog_and_sheet_details_across_refreshes() {
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail_card = fail.clone();
    let r = setup(move |m, p, b| {
        let body = match p {
            "/character/list/" => r#"[{"_id":"c1"}]"#,
            "/character/c1/" => {
                r#"{"_id":"c1","edition":"2024","spells":{"prepared":["zeta"],"granted":[{"id":"s2"}]},"data":"{\"spellsInfo\":{\"available\":{\"spells\":[\"0123456789abcdef01234567\"]}}}"}"#
            }
            p if p.starts_with("/spells/available/") && p.ends_with("edition=2024") => {
                r#"[[{"_id":"s3","name":"Заговор","system":{"components":{"vocal":true}}}]]"#
            }
            "/spells/by-slug/?slugs=zeta&edition=2024" => {
                r#"[{"_id":"s1","slug":"zeta","name":"Ясность","system":{"level":1,"source":{"book":"SRD"},"components":{"somatic":true}}}]"#
            }
            p if p.starts_with("/spells/list/")
                && p.contains("s3")
                && p.contains("description=true") =>
            {
                r#"[[{"_id":"s3","system":{"description":{"value":"Текст"}}}],[{"_id":"s1","system":{"description":{"value":"Описание"}}}]]"#
            }
            p if p.starts_with("/spells/list/") && p.contains("s3") => {
                r#"[[{"_id":"s3","system":{"activation":{"type":"minute"},"range":{"units":"touch"},"duration":{"units":"inst"}}}]]"#
            }
            "/spells/s1?srd=true&edition=2024" => {
                if fail_card.load(std::sync::atomic::Ordering::SeqCst) {
                    return (503, "{}".into());
                }
                r#"{"_id":"s1","system":{"activation":{"type":"reaction"},"range":{"units":"ft","value":60},"duration":{"units":"round"}}}"#
            }
            "/spells/s2?edition=2024" => r#"{"_id":"s2","name":"Аура","system":{"level":1}}"#,
            "/spells/0123456789abcdef01234567?edition=2024" => {
                r#"{"_id":"0123456789abcdef01234567","system":{"level":2}}"#
            }
            _ => return server(m, p, b),
        };
        (200, body.into())
    });
    for unavailable in [false, true] {
        fail.store(unavailable, std::sync::atomic::Ordering::SeqCst);
        let result = r.sync_engine.sync_all(false);
        assert!(
            matches!(
                result,
                crate::sync::sync_engine::SyncResult::Success {
                    spells_count: 4,
                    ..
                }
            ),
            "{result:?}"
        );
        let offline = |path: &str| {
            let url = format!("https://api.longstoryshort.app/spells/{path}");
            let response = r.handle_api_call("GET", &url, None, None, false).0;
            serde_json::from_str::<serde_json::Value>(&response.body).unwrap()
        };
        let card = offline("s1?edition=2024");
        let system = &card["system"];
        assert_eq!(system["activation"]["type"], "reaction");
        assert_eq!(system["range"]["value"], 60);
        assert_eq!(system["duration"]["units"], "round");
        assert_eq!(system["components"]["somatic"], true);
        assert_eq!(system["description"]["value"], "Описание");
        assert_eq!(offline("s1?edition=2014"), serde_json::json!([]));
        let ready = offline("s3?edition=2024");
        assert_eq!(ready["system"]["description"]["value"], "Текст");
        assert_eq!(ready["system"]["range"]["units"], "touch");
        assert_eq!(ready["system"]["components"]["vocal"], true);
        let list = offline("list/?ids=s1,s2,s2,s3&edition=2024");
        assert_eq!(list[0][0]["_id"], "s3");
        assert_eq!(list[1].as_array().unwrap().len(), 2);
        assert_eq!(list[1][0]["_id"], "s2");
        assert_eq!(list[1][1], card);
    }
}

#[test]
fn live_spell_is_cached_only_for_the_requested_id_and_edition() {
    let r = setup(|_, _, _| (200, r#"{"_id":"sp1","system":{"level":1}}"#.into()));
    let get = |id: &str, online| {
        let url = format!("https://api.longstoryshort.app/spells/{id}/?edition=2014");
        r.handle_api_call("GET", &url, None, None, online).0.body
    };
    get("sp2", true);
    assert_eq!(r.storage.count_spells(), 0);
    let live = get("sp1", true);
    assert_eq!(get("sp1", false), live);
    assert!(r.storage.get_spell("2024", "sp1").is_none());
}
#[test]
fn list_without_required_id() {
    let r = setup(|m, p, b| {
        if p == "/character/list/" {
            (200, r#"[{"id":"c1"}]"#.into())
        } else {
            server(m, p, b)
        }
    });
    assert_eq!(r.storage.get_all_characters().len(), 1);
    let result = r.sync_engine.sync_all(false);
    assert!(
        r.storage.get_character("c1").is_some(),
        "server list missing _id, sync={result:?}, cached c1 gone"
    );
}
#[test]
fn failed_write_is_reported() {
    let r = setup(server);
    let c = rusqlite::Connection::open(r.storage.data_root.join("lss_offline.db")).unwrap();
    c.execute_batch("CREATE TRIGGER reject_update BEFORE UPDATE ON characters BEGIN SELECT RAISE(FAIL,'simulate write failure'); END;").unwrap();
    assert!(r.sync_engine.apply_local_patch("c1", SHEET).is_err());
    let reply = r.handle_api_call("PATCH", URL, None, Some(SHEET), false);
    assert!(
        reply.0.status >= 400,
        "reply={reply:?}, dirty={}",
        r.storage.get_dirty_characters().len()
    );
}
#[test]
fn missing_script_prevents_promotion() {
    let hits = Arc::new(Mutex::new(0));
    let count = hits.clone();
    let r = setup(move |_, p, _| match p {
        "/page-data/app-data.json" => (200, r#"{"webpackCompilationHash":"h1"}"#.into()),
        "/chunk-map.json" => (200, r#"{"app":["/app-1.js"]}"#.into()),
        "/app-1.js" => {
            *count.lock().unwrap() += 1;
            (503, "error".into())
        }
        p if p.starts_with("/characters/") => (
            200,
            r#"<html><script src="/app-1.js"></script></html>"#.into(),
        ),
        _ => (200, "{}".into()),
    });
    let snap = &r.sync_engine.snapshot;
    let result = snap.ensure_latest_snapshot(false);
    let retry = snap.ensure_latest_snapshot(false);
    assert!(*hits.lock().unwrap() > 0);
    assert!(
        !snap.get_status().is_ready || snap.resolve_frontend_file("assets/app-1.js").is_some(),
        "503 hits={hits:?}, initial={result:?}, retry={retry:?}, app-1.js missing"
    );
}
#[test]
fn user_change_isolates_cache() {
    let r = setup(server);
    r.storage.upsert_kv("/auth/user/", r#"{"_id":"previous"}"#);
    r.sync_engine.apply_local_patch("c1", SHEET).unwrap();
    let (resp, _) = r.handle_api_call(
        "GET",
        "https://api.longstoryshort.app/auth/user/",
        Some("Bearer new-session"),
        None,
        true,
    );
    assert!(resp.body.contains("user"));
    let (list, _) = r.handle_api_call(
        "GET",
        "https://api.longstoryshort.app/character/list/",
        Some("Bearer new-session"),
        None,
        true,
    );
    assert!(r.storage.get_all_characters().is_empty());
    r.sync_engine
        .change_session(
            Some("new-session"),
            Some(("rotated", r#"{"_id":"previous"}"#)),
        )
        .unwrap();
    assert_eq!(r.storage.get_dirty_characters().len(), 1);
    r.sync_engine.change_session(Some("rotated"), None).unwrap();
    assert!(r.storage.get_all_characters().is_empty());
    assert!(r.storage.get_prefs().jwt.is_none());
    assert!(
        !list.body.contains("c1"),
        "auth={}, list={}",
        resp.body,
        list.body
    );
}
#[test]
fn offline_blocks_conflict_post() {
    let n = Arc::new(Mutex::new(0));
    let count = n.clone();
    let r = setup(move |m, p, b| {
        if m == "POST" {
            *count.lock().unwrap() += 1
        }
        server(m, p, b)
    });
    conflict(&r);
    r.storage.set_force_offline_mode(true);
    let result = r
        .sync_engine
        .resolve_conflict("c1", ConflictResolution::KeepBoth);
    assert_eq!(
        *n.lock().unwrap(),
        0,
        "force_offline=true, result={result:?}"
    );
}
#[test]
fn creation_not_replayed_after_lost_reply() {
    let n = Arc::new(Mutex::new(0));
    let count = n.clone();
    let r = setup(move |m, p, b| {
        if m == "POST" {
            let mut num = count.lock().unwrap();
            *num += 1;
            if *num == 1 {
                return (0, String::new());
            }
        }
        server(m, p, b)
    });
    conflict(&r);
    let result = r
        .sync_engine
        .resolve_conflict("c1", ConflictResolution::KeepBoth);
    assert_eq!(*n.lock().unwrap(), 1, "result={result:?}");
}

#[test]
fn deleted_character_does_not_block_other_edits() {
    let r = setup(|m, p, b| {
        if p == "/character/absent/" {
            (404, String::new())
        } else {
            server(m, p, b)
        }
    });
    r.sync_engine.apply_local_patch("absent", SHEET).unwrap();
    r.sync_engine.apply_local_patch("c1", META).unwrap();
    let _ = r.sync_engine.flush_dirty_only();
    assert_eq!(
        r.storage.get_character("absent").unwrap().sync_state,
        SyncState::Conflict
    );
    assert_eq!(
        r.storage.get_character("c1").unwrap().sync_state,
        SyncState::Synced
    );
}

#[test]
fn webview_origin_is_exact() {
    assert!(crate::trusted_document(
        "https://longstoryshort.app/characters/"
    ));
    for origin in [
        "https://example.org/",
        "http://longstoryshort.app/",
        "https://longstoryshort.app:444/",
    ] {
        assert!(!crate::trusted_document(origin));
    }
}

#[test]
fn partial_failure_keeps_only_unconfirmed_metadata() {
    let r = setup(|m, p, b| {
        if m == "PATCH" && b.contains("tags") {
            (503, String::new())
        } else {
            server(m, p, b)
        }
    });
    r.sync_engine.apply_local_patch("c1", SHEET).unwrap();
    r.sync_engine.apply_local_patch("c1", META).unwrap();
    let result = r.sync_engine.flush_dirty_only();
    assert!(matches!(
        result,
        crate::sync::sync_engine::SyncResult::Error(_)
    ));
    let row = r.storage.get_character("c1").unwrap();
    assert_eq!(row.sync_state, SyncState::Dirty);
    assert!(!row.has_pending_sheet_patch);
    assert_eq!(row.pending_metadata_json.as_deref(), Some(META));
    assert_eq!(row.base_updated_at.as_deref(), Some("t2"));
}

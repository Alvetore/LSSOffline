use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::core::{gatsby_parser, url_router};
use crate::storage::Storage;
use crate::sync::api_client::LssApiClient;

const SNAPSHOT_MARKER: &str = ".snapshot_v3";

#[derive(Debug, Clone, Default)]
pub struct SnapshotStatus {
    pub hash: Option<String>,
    pub asset_count: usize,
    pub is_ready: bool,
}

#[derive(Clone)]
pub struct SnapshotManager {
    storage: Storage,
    api: LssApiClient,
}

impl SnapshotManager {
    pub fn new(storage: Storage, api: LssApiClient) -> Self {
        Self { storage, api }
    }

    pub fn get_status(&self) -> SnapshotStatus {
        let prefs = self.storage.get_prefs();
        let Some(hash) = prefs.active_snapshot_hash else {
            return SnapshotStatus::default();
        };
        let dir = self.snapshot_dir(&hash);
        if !Self::is_snapshot_valid(&dir) {
            return SnapshotStatus {
                hash: Some(hash),
                asset_count: 0,
                is_ready: false,
            };
        }
        let assets_count = count_files_recursive(&dir.join("assets"));
        let routes_count = count_files_recursive(&dir.join("routes"));
        SnapshotStatus {
            hash: Some(hash),
            asset_count: assets_count + routes_count,
            is_ready: true,
        }
    }

    pub fn resolve_frontend_file(&self, relative_key: &str) -> Option<PathBuf> {
        let hash = self.storage.get_prefs().active_snapshot_hash?;
        let mut file = self.snapshot_dir(&hash);
        for part in relative_key.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                continue;
            }
            file.push(part);
        }
        if file.exists() && file.is_file() {
            if let Ok(meta) = fs::metadata(&file) {
                if meta.len() > 0 {
                    return Some(file);
                }
            }
        }
        None
    }

    pub fn resolve_avatar_file(&self, cache_key: &str) -> Option<PathBuf> {
        let file = self.storage.avatars_root.join(cache_key);
        if file.exists() && file.is_file() {
            if let Ok(meta) = fs::metadata(&file) {
                if meta.len() > 0 {
                    return Some(file);
                }
            }
        }
        None
    }

    pub fn ensure_avatars_cached(&self, urls: &BTreeSet<String>) {
        if urls.is_empty() {
            return;
        }
        let pending: Vec<String> = urls
            .iter()
            .filter(|raw| {
                let norm = url_router::normalize_avatar_url(raw);
                let key = url_router::avatar_cache_key(&norm);
                let target = self.storage.avatars_root.join(key);
                !target.exists() || fs::metadata(&target).map(|m| m.len() == 0).unwrap_or(true)
            })
            .cloned()
            .collect();

        if pending.is_empty() {
            return;
        }

        let queue = Mutex::new(pending);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| loop {
                    let next = queue.lock().unwrap().pop();
                    let Some(raw_url) = next else { break };
                    let norm = url_router::normalize_avatar_url(&raw_url);
                    let key = url_router::avatar_cache_key(&norm);
                    let target = self.storage.avatars_root.join(&key);
                    if target.exists() {
                        continue;
                    }
                    if let Ok(bytes) = self.api.download_bytes(&norm) {
                        if !bytes.is_empty() {
                            let tmp = self.storage.avatars_root.join(format!("{key}.tmp"));
                            if fs::write(&tmp, &bytes).is_ok() {
                                let _ = fs::rename(&tmp, &target);
                            }
                        }
                    }
                });
            }
        });
    }

    pub fn ensure_latest_snapshot(&self, force: bool) -> Result<SnapshotStatus, String> {
        let app_data_raw = self
            .api
            .get_web_text("/page-data/app-data.json")
            .map_err(|e| format!("app-data.json: {e}"))?;
        let app_data_val: Value =
            serde_json::from_str(&app_data_raw).map_err(|e| format!("parse app-data.json: {e}"))?;
        let hash = app_data_val
            .get("webpackCompilationHash")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Missing webpackCompilationHash in app-data.json".to_string())?
            .to_string();

        let active_hash = self.storage.get_prefs().active_snapshot_hash;
        let active_dir = self.snapshot_dir(&hash);
        if !force
            && active_hash.as_deref() == Some(hash.as_str())
            && active_dir.join(SNAPSHOT_MARKER).exists()
            && Self::is_snapshot_valid(&active_dir)
        {
            return Ok(self.get_status());
        }

        let staging_dir = self.storage.snapshots_root.join(format!("staging_{hash}"));
        if staging_dir.exists() {
            let _ = fs::remove_dir_all(&staging_dir);
        }
        fs::create_dir_all(staging_dir.join("routes")).map_err(|e| e.to_string())?;
        fs::create_dir_all(staging_dir.join("assets")).map_err(|e| e.to_string())?;

        // 1. Download core HTML shells
        let route_files = [
            ("/characters/list/", "routes/characters_list.html"),
            ("/characters/digital/0/", "routes/characters_digital.html"),
            ("/characters/builder/0/", "routes/characters_builder.html"),
            (
                "/offline-plugin-app-shell-fallback/index.html",
                "routes/offline_shell.html",
            ),
        ];
        let mut html_contents = Vec::with_capacity(route_files.len());
        for (web_path, local_key) in route_files {
            let bytes = self
                .api
                .get_web_bytes(web_path)
                .map_err(|e| format!("fetch {web_path}: {e}"))?;
            let target = staging_dir.join(local_key);
            fs::write(&target, &bytes).map_err(|e| format!("write {local_key}: {e}"))?;
            html_contents.push(String::from_utf8_lossy(&bytes).into_owned());
        }

        write_asset(&staging_dir, "/page-data/app-data.json", app_data_raw.as_bytes())?;
        let chunk_map_raw = self
            .api
            .get_web_text("/chunk-map.json")
            .map_err(|e| format!("fetch chunk-map.json: {e}"))?;
        write_asset(&staging_dir, "/chunk-map.json", chunk_map_raw.as_bytes())?;

        if let Ok(manifest_bytes) = self.api.get_web_bytes("/manifest.webmanifest") {
            let _ = write_asset(&staging_dir, "/manifest.webmanifest", &manifest_bytes);
        }

        let page_data_paths = [
            "/page-data/characters/list/page-data.json",
            "/page-data/characters/digital/[id]/page-data.json",
            "/page-data/characters/builder/[id]/page-data.json",
            "/page-data/offline-plugin-app-shell-fallback/page-data.json",
        ];
        let mut discovered_paths = BTreeSet::new();
        for pd_path in page_data_paths {
            let pd_raw = self
                .api
                .get_web_text(pd_path)
                .map_err(|e| format!("fetch {pd_path}: {e}"))?;
            write_asset(&staging_dir, pd_path, pd_raw.as_bytes())?;
            discovered_paths.extend(gatsby_parser::extract_page_data_assets(&pd_raw));
        }

        for html in &html_contents {
            discovered_paths.extend(gatsby_parser::extract_html_asset_paths(html));
            discovered_paths.extend(gatsby_parser::extract_static_asset_paths(html));
        }
        discovered_paths.extend(gatsby_parser::extract_chunk_map_paths(&chunk_map_raw));
        for size in [48, 72, 96, 144, 192, 256, 384, 512] {
            discovered_paths.insert(format!("/icons/icon-{size}x{size}.png"));
        }

        // 2. Parse webpack-runtime first
        let runtime_path = discovered_paths
            .iter()
            .find(|p| {
                let name = p.rsplit('/').next().unwrap_or(p);
                name.starts_with("webpack-runtime-") && name.ends_with(".js")
            })
            .cloned();
        let mut chunk_maps = gatsby_parser::parse_webpack_runtime("");
        if let Some(ref rt_path) = runtime_path {
            let rt_bytes = self
                .api
                .get_web_bytes(rt_path)
                .map_err(|e| format!("fetch {rt_path}: {e}"))?;
            write_asset(&staging_dir, rt_path, &rt_bytes)?;
            let rt_text = String::from_utf8_lossy(&rt_bytes);
            chunk_maps = gatsby_parser::parse_webpack_runtime(&rt_text);
        }

        // 3. Breadth-first closure (4 passes)
        let mut downloaded = HashSet::new();
        if let Some(rt_path) = runtime_path {
            downloaded.insert(rt_path);
        }
        let mut frontier: Vec<String> = discovered_paths
            .into_iter()
            .filter(|p| !downloaded.contains(p))
            .collect();

        for _pass in 0..4 {
            if frontier.is_empty() {
                break;
            }
            let queue = Mutex::new(frontier.clone());
            let fetched: Mutex<Vec<(String, Vec<u8>)>> = Mutex::new(Vec::new());

            std::thread::scope(|s| {
                for _ in 0..6 {
                    s.spawn(|| loop {
                        let next = queue.lock().unwrap().pop();
                        let Some(asset_path) = next else { break };
                        if let Ok(bytes) = self.api.get_web_bytes(&asset_path) {
                            if write_asset(&staging_dir, &asset_path, &bytes).is_ok() {
                                fetched.lock().unwrap().push((asset_path, bytes));
                            }
                        }
                    });
                }
            });

            downloaded.extend(frontier);
            let batch = fetched.into_inner().unwrap();
            let mut next_frontier = BTreeSet::new();

            for (asset_path, bytes) in batch {
                if asset_path.ends_with(".js")
                    && gatsby_parser::is_character_relevant_script(&asset_path)
                {
                    let text = String::from_utf8_lossy(&bytes);
                    for chunk_id in gatsby_parser::extract_dynamic_chunk_ids(&text) {
                        if let Some(js) = chunk_maps.resolve_js_chunk(&chunk_id) {
                            next_frontier.insert(js);
                        }
                        if let Some(css) = chunk_maps.resolve_css_chunk(&chunk_id) {
                            next_frontier.insert(css);
                        }
                    }
                    next_frontier.extend(gatsby_parser::extract_static_asset_paths(&text));
                } else if asset_path.ends_with(".css") {
                    let text = String::from_utf8_lossy(&bytes);
                    next_frontier.extend(gatsby_parser::extract_static_asset_paths(&text));
                } else if asset_path.ends_with(".json") && asset_path.starts_with("/page-data/") {
                    let text = String::from_utf8_lossy(&bytes);
                    next_frontier.extend(gatsby_parser::extract_page_data_assets(&text));
                }
            }

            frontier = next_frontier
                .into_iter()
                .filter(|p| !downloaded.contains(p))
                .collect();
        }

        let required_assets: Vec<_> = downloaded.iter()
            .filter(|p| p.ends_with(".js") || p.ends_with(".css"))
            .map(String::as_str).collect();
        fs::write(staging_dir.join(SNAPSHOT_MARKER), required_assets.join("\n"))
            .map_err(|e| e.to_string())?;
        if !Self::is_snapshot_complete(&staging_dir) {
            return Err(format!("Downloaded Gatsby snapshot is incomplete for hash {hash}"));
        }

        let final_dir = self.snapshot_dir(&hash);
        if final_dir.exists() {
            let _ = fs::remove_dir_all(&final_dir);
        }
        fs::rename(&staging_dir, &final_dir)
            .map_err(|e| format!("Failed to promote snapshot {hash}: {e}"))?;

        self.storage.set_active_snapshot_hash(Some(&hash));

        if let Ok(entries) = fs::read_dir(&self.storage.snapshots_root) {
            let keep_name = final_dir.file_name().map(|n| n.to_os_string());
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() && p.file_name().map(|n| n.to_os_string()) != keep_name {
                    let _ = fs::remove_dir_all(p);
                }
            }
        }

        Ok(self.get_status())
    }

    fn snapshot_dir(&self, hash: &str) -> PathBuf {
        self.storage.snapshots_root.join(format!("snapshot_{hash}"))
    }

    fn is_snapshot_valid(dir: &Path) -> bool {
        Self::is_snapshot_complete(dir)
    }

    fn is_snapshot_complete(dir: &Path) -> bool {
        if !dir.exists() || !dir.is_dir() {
            return false;
        }
        let required = [
            "routes/characters_list.html",
            "routes/characters_digital.html",
            "routes/characters_builder.html",
            "assets/page-data/app-data.json",
            "assets/page-data/characters/list/page-data.json",
            "assets/page-data/characters/digital/[id]/page-data.json",
            "assets/page-data/characters/builder/[id]/page-data.json",
        ];
        let Ok(manifest) = fs::read_to_string(dir.join(SNAPSHOT_MARKER)) else { return false };
        if !manifest.lines().any(|name| name.ends_with(".js")) ||
            !manifest.lines().all(|name| {
                let file = dir.join("assets").join(name.trim_start_matches('/'));
                fs::metadata(file).is_ok_and(|m| m.is_file() && m.len() > 0)
            }) { return false; }
        required.iter().all(|rel| {
            let mut p = dir.to_path_buf();
            for part in rel.split('/') {
                p.push(part);
            }
            p.exists() && fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false)
        })
    }
}

fn write_asset(root_dir: &Path, web_path: &str, bytes: &[u8]) -> Result<(), String> {
    let mut target = root_dir.join("assets");
    for part in web_path.trim_start_matches('/').split('/') {
        if part.is_empty() || part == "." || part == ".." {
            continue;
        }
        target.push(part);
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {parent:?}: {e}"))?;
    }
    fs::write(&target, bytes).map_err(|e| format!("write {target:?}: {e}"))
}

fn count_files_recursive(dir: &Path) -> usize {
    if !dir.exists() {
        return 0;
    }
    let mut count = 0usize;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                count += count_files_recursive(&p);
            } else if p.is_file() {
                count += 1;
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::current_time_ms;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn downloads_snapshot_with_brackets_and_fonts_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let srv = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf) else { continue };
                if n == 0 {
                    continue;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let path = raw
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/__stop" {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    break;
                }
                let (status, ctype, body): (u16, &str, &str) = match path {
                    "/page-data/app-data.json" => {
                        (200, "application/json", r#"{"webpackCompilationHash":"h123"}"#)
                    }
                    "/chunk-map.json" => {
                        (200, "application/json", r#"{"app":["/app-1.js","/styles-1.css"]}"#)
                    }
                    "/app-1.js" => (200, "application/javascript", "console.log('app');"),
                    "/styles-1.css" => (
                        200,
                        "text/css",
                        "@font-face{src:url(/fonts/sofia/s.woff2)}",
                    ),
                    "/fonts/sofia/s.woff2" => (200, "font/woff2", "WOFF2DATA"),
                    p if p.ends_with(".html") || p == "/characters/list/" || p == "/characters/digital/0/" || p == "/characters/builder/0/" => {
                        (200, "text/html", "<html><script src='/webpack-runtime-1.js'></script></html>")
                    }
                    "/webpack-runtime-1.js" => (200, "application/javascript", "r.u=function(e){return ''};"),
                    p if p.ends_with("page-data.json") => (200, "application/json", r#"{"staticQueryHashes":[]}"#),
                    _ => (200, "application/octet-stream", "ok"),
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let tmp = std::env::temp_dir().join(format!("lss_snap_test_{}", current_time_ms()));
        let storage = Storage::open_in_memory(&tmp).unwrap();
        let api = LssApiClient::with_bases(base.clone(), base.clone());
        let snap = SnapshotManager::new(storage, api);

        let st = snap.ensure_latest_snapshot(true).unwrap();
        assert!(st.is_ready);
        assert_eq!(st.hash.as_deref(), Some("h123"));
        assert!(snap
            .resolve_frontend_file("assets/page-data/characters/digital/[id]/page-data.json")
            .is_some());
        assert!(snap
            .resolve_frontend_file("assets/fonts/sofia/s.woff2")
            .is_some());

        let _ = ureq::get(&format!("{base}/__stop")).call();
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(tmp);
    }
}

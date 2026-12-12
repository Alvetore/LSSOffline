#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod core;
mod storage;
#[cfg(test)]
mod sync_regression;
mod sync;
mod ui;
mod webview;

use serde::Deserialize;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::*;
use windows::core::{w, BOOL, Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, E_POINTER, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::core::url_router::{self, RouteTarget};
use crate::storage::{Storage, SyncState};
use crate::sync::api_client::LssApiClient;
use crate::sync::net_monitor;
use crate::sync::snapshot::SnapshotManager;
use crate::sync::sync_engine::{SyncEngine, SyncResult};
use crate::ui::{ConflictUi, HitTarget, ToolbarLayout, UiAction, UiViewState, INITIAL_URL};
use crate::webview::bridge_js;
use crate::webview::local_router::{LocalApiRouter, RouterSideEffect};

const WM_APP_BRIDGE_REPLY: u32 = WM_APP + 1;
const WM_APP_SYNC_DONE: u32 = WM_APP + 2;
const WM_APP_NETWORK_CHANGED: u32 = WM_APP + 3;
const WM_APP_REFRESH_UI: u32 = WM_APP + 4;
const WM_APP_COOKIE_JWT: u32 = WM_APP + 5;

#[derive(Deserialize)]
struct BridgeRequestMsg {
    id: String,
    method: Option<String>,
    url: Option<String>,
    authorization: Option<String>,
    body: Option<Value>,
}

fn trusted_document(raw: &str) -> bool {
    url::Url::parse(raw).is_ok_and(|url| {
        url.scheme() == "https" && url.host_str() == Some("longstoryshort.app")
            && url.port().is_none() && url.username().is_empty() && url.password().is_none()
    })
}

fn trusted_webview(webview: &ICoreWebView2) -> bool {
    let mut source = PWSTR(ptr::null_mut());
    unsafe {
        webview.Source(&mut source).is_ok()
            && trusted_document(&CoTaskMemPWSTR::from(source).to_string())
    }
}

struct BridgeJob {
    document: u64,
    id: String,
    method: String,
    url: String,
    authorization: Option<String>,
    body: Option<String>,
}

struct BridgeReplyMsg {
    document: u64,
    reply_json: String,
    effects: Vec<RouterSideEffect>,
}

struct SharedBackend {
    storage: Storage,
    snapshot: SnapshotManager,
    sync_engine: SyncEngine,
    router: LocalApiRouter,
    system_online: Arc<AtomicBool>,
    pending_upload: AtomicBool,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_cv: Arc<(Mutex<bool>, Condvar)>,
    hwnd_raw: isize,
    worker_tx: Arc<Mutex<Option<mpsc::Sender<BridgeJob>>>>,
    reply_tx: mpsc::Sender<BridgeReplyMsg>,
    sync_tx: mpsc::Sender<SyncResult>,
    jwt_tx: mpsc::Sender<String>,
}

impl SharedBackend {
    fn post_ui(&self, msg: u32) {
        if self.shutdown_flag.load(Ordering::SeqCst) {
            return;
        }
        let hwnd = HWND(self.hwnd_raw as *mut _);
        unsafe {
            let _ = PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0));
        }
    }

    fn effective_online(&self) -> bool {
        let prefs = self.storage.get_prefs();
        !prefs.force_offline_mode && self.system_online.load(Ordering::SeqCst)
    }

    fn signal_shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        {
            let (lock, cv) = &*self.shutdown_cv;
            let mut stopped = lock.lock().unwrap();
            *stopped = true;
            cv.notify_all();
        }
        *self.worker_tx.lock().unwrap() = None;
    }
}

struct UiHost {
    hwnd: HWND,
    dpi: Cell<u32>,
    controller: RefCell<Option<ICoreWebView2Controller>>,
    webview: RefCell<Option<ICoreWebView2>>,
    browser_pid: Cell<u32>,
    document: Cell<u64>,
    backend: Arc<SharedBackend>,
    reply_rx: RefCell<mpsc::Receiver<BridgeReplyMsg>>,
    sync_rx: RefCell<mpsc::Receiver<SyncResult>>,
    jwt_rx: RefCell<mpsc::Receiver<String>>,
    state: RefCell<UiViewState>,
    layout: RefCell<ToolbarLayout>,
    pending_print_on_load: Cell<bool>,
    tracking_mouse: Cell<bool>,
}

impl UiHost {
    fn refresh_state_from_storage(&self) {
        let prefs = self.backend.storage.get_prefs();
        let sys_online = self.backend.system_online.load(Ordering::SeqCst);
        let chars = self.backend.storage.get_all_characters();
        let conflicts = chars
            .iter()
            .filter(|c| c.sync_state == SyncState::Conflict)
            .map(|c| ConflictUi {
                id: c.id.clone(),
                name: extract_character_name(&c.raw_json),
                local_updated_at: c.local_updated_at.clone(),
                server_updated_at: c.conflict_server_updated_at.clone(),
            })
            .collect();
        let spells_count = self.backend.storage.count_spells();
        let snapshot_status = self.backend.snapshot.get_status();
        let is_syncing = self.backend.sync_engine.is_syncing();
        let dpi = self.dpi.get();

        let (height_changed, _is_online) = {
            let mut state = self.state.borrow_mut();
            let prev_header_h = ui::header_height(&state, dpi);
            state.is_online = sys_online && !prefs.force_offline_mode;
            state.is_syncing = is_syncing;
            state.prefs = prefs;
            state.snapshot = snapshot_status;
            state.total_characters = chars.len();
            state.dirty_characters = chars
                .iter()
                .filter(|c| c.sync_state == SyncState::Dirty)
                .count();
            state.conflicts = conflicts;
            state.spells_count = spells_count;
            if state.current_url.is_empty() {
                state.current_url = INITIAL_URL.to_string();
            }
            let next_header_h = ui::header_height(&state, dpi);
            (next_header_h != prev_header_h, state.is_online)
        };

        if height_changed {
            self.resize_webview();
        }
        self.sync_offline_chrome_script();
        ui::invalidate_toolbar(self.hwnd);
    }

    fn resize_webview(&self) {
        let ctrl = self.controller.borrow().clone();
        let Some(ctrl) = ctrl else {
            return;
        };
        let top = {
            let state = self.state.borrow();
            ui::header_height(&state, self.dpi.get())
        };
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
            let _ = ctrl.SetBounds(RECT {
                left: 0,
                top: top.min(rc.bottom),
                right: rc.right,
                bottom: rc.bottom,
            });
        }
    }

    fn sync_offline_chrome_script(&self) {
        let wv = self.webview.borrow().clone();
        let Some(wv) = wv else {
            return;
        };
        let hide = !self.state.borrow().is_online;
        let script = ui::to_wide(&format!(
            "window.__lssSetOfflineChrome && window.__lssSetOfflineChrome({hide});"
        ));
        unsafe {
            let _ = wv.ExecuteScript(PCWSTR(script.as_ptr()), None);
        }
    }

    fn sync_jwt_cookie_to_webview(&self) {
        let wv = self.webview.borrow().clone();
        let Some(wv) = wv else {
            return;
        };
        let prefs = self.backend.storage.get_prefs();
        if prefs.auth_required {
            return;
        }
        let Some(jwt) = prefs.jwt else {
            return;
        };
        if let Ok(wv2) = wv.cast::<ICoreWebView2_2>() {
            if let Ok(cm) = unsafe { wv2.CookieManager() } {
                let val_w = ui::to_wide(&format!("\"{jwt}\""));
                unsafe {
                    if let Ok(cookie) = cm.CreateCookie(
                        w!("lss-jwt"),
                        PCWSTR(val_w.as_ptr()),
                        w!(".longstoryshort.app"),
                        w!("/"),
                    ) {
                        let _ = cookie.SetIsSecure(true);
                        let _ = cookie.SetSameSite(COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE);
                        let _ = cm.AddOrUpdateCookie(&cookie);
                    }
                }
            }
        }
    }

    fn request_cookie_jwt_extraction(&self) {
        if !trusted_document(&self.state.borrow().current_url)
        {
            return;
        }
        let wv = self.webview.borrow().clone();
        let Some(wv) = wv else {
            return;
        };
        let Ok(wv2) = wv.cast::<ICoreWebView2_2>() else {
            return;
        };
        let Ok(cm) = (unsafe { wv2.CookieManager() }) else {
            return;
        };
        let jwt_tx = self.backend.jwt_tx.clone();
        let backend = self.backend.clone();
        let handler = GetCookiesCompletedHandler::create(Box::new(move |err, list| {
            if err.is_err() {
                return Ok(());
            }
            let Some(list) = list else { return Ok(()) };
            let mut count = 0u32;
            unsafe {
                if list.Count(&mut count).is_err() {
                    return Ok(());
                }
                for idx in 0..count {
                    let Ok(cookie) = list.GetValueAtIndex(idx) else {
                        continue;
                    };
                    let mut name_pw = PWSTR(ptr::null_mut());
                    if cookie.Name(&mut name_pw).is_ok() {
                        let name = CoTaskMemPWSTR::from(name_pw).to_string();
                        if name == "lss-jwt" {
                            let mut val_pw = PWSTR(ptr::null_mut());
                            if cookie.Value(&mut val_pw).is_ok() {
                                let raw_val = CoTaskMemPWSTR::from(val_pw).to_string();
                                let clean = raw_val
                                    .trim()
                                    .trim_start_matches('"')
                                    .trim_end_matches('"')
                                    .to_string();
                                if !clean.is_empty()
                                    && clean != "0"
                                    && clean != "null"
                                    && clean != "undefined"
                                {
                                    let _ = jwt_tx.send(clean);
                                    backend.post_ui(WM_APP_COOKIE_JWT);
                                }
                            }
                            break;
                        }
                    }
                }
            }
            Ok(())
        }));
        unsafe {
            let _ = cm.GetCookies(w!("https://longstoryshort.app"), &handler);
        }
    }

    fn start_sync(&self, include_snapshot: bool) {
        let prefs = self.backend.storage.get_prefs();
        if prefs.force_offline_mode {
            self.set_banner(Some("Отключите автономный режим для синхронизации"));
            return;
        }
        if !self.backend.system_online.load(Ordering::SeqCst) {
            self.set_banner(Some(
                "Нет интернета — изменения сохранены локально и будут выгружены при подключении",
            ));
            return;
        }
        if self.backend.sync_engine.is_syncing() {
            return;
        }

        self.state.borrow_mut().is_syncing = true;
        self.set_banner(Some("Синхронизация с аккаунтом LSS..."));

        let backend = self.backend.clone();
        std::thread::spawn(move || {
            let res = backend.sync_engine.sync_all(include_snapshot);
            let _ = backend.sync_tx.send(res);
            backend.post_ui(WM_APP_SYNC_DONE);
        });
    }

    fn on_authenticated_session_active(&self) {
        self.refresh_state_from_storage();
        let should_sync = {
            let st = self.state.borrow();
            !st.is_syncing
                && st.is_online
                && (!st.snapshot.is_ready || st.prefs.last_full_sync_at_ms == 0 || st.dirty_characters > 0)
        };
        if should_sync {
            self.start_sync(true);
        }
    }

    fn trigger_offline_print(&self, char_id: &str) {
        let is_builder = self
            .state
            .borrow()
            .current_url
            .contains("/characters/builder/");
        if !is_builder {
            self.pending_print_on_load.set(true);
            let wv = self.webview.borrow().clone();
            if let Some(wv) = wv {
                let url = ui::to_wide(&format!(
                    "https://longstoryshort.app/characters/builder/{char_id}/"
                ));
                unsafe {
                    let _ = wv.Navigate(PCWSTR(url.as_ptr()));
                }
            }
        } else {
            self.print_current_page();
        }
    }

    fn print_current_page(&self) {
        let wv = self.webview.borrow().clone();
        if let Some(wv) = wv {
            unsafe {
                let _ = wv.ExecuteScript(w!("window.print();"), None);
            }
        }
    }

    fn set_banner(&self, msg: Option<&str>) {
        let dpi = self.dpi.get();
        let height_changed = {
            let mut state = self.state.borrow_mut();
            let prev_h = ui::header_height(&state, dpi);
            state.banner_message = msg.map(|s| s.to_string());
            let next_h = ui::header_height(&state, dpi);
            next_h != prev_h
        };
        if height_changed {
            self.resize_webview();
        }
        ui::invalidate_toolbar(self.hwnd);
    }

    fn handle_action(&self, action: UiAction) {
        match action {
            UiAction::None => {}
            UiAction::GoHome => {
                self.sync_jwt_cookie_to_webview();
                let wv = self.webview.borrow().clone();
                if let Some(wv) = wv {
                    let url_w = ui::to_wide(INITIAL_URL);
                    unsafe {
                        let _ = wv.Navigate(PCWSTR(url_w.as_ptr()));
                    }
                }
            }
            UiAction::Reload => {
                self.sync_jwt_cookie_to_webview();
                let wv = self.webview.borrow().clone();
                if let Some(wv) = wv {
                    unsafe {
                        let _ = wv.Reload();
                    }
                }
            }
            UiAction::OpenSignIn => {
                let wv = self.webview.borrow().clone();
                if let Some(wv) = wv {
                    unsafe {
                        let _ = wv.Navigate(w!(
                            "https://longstoryshort.app/characters/list/?signin=true"
                        ));
                    }
                }
            }
            UiAction::SyncNow => {
                self.start_sync(true);
            }
            UiAction::ToggleForceOffline => {
                let next = !self.backend.storage.get_prefs().force_offline_mode;
                self.backend.storage.set_force_offline_mode(next);
                self.refresh_state_from_storage();
                if next {
                    self.set_banner(Some(
                        "Включён автономный режим (изменения сохраняются локально)",
                    ));
                } else {
                    self.set_banner(Some("Автономный режим выключен"));
                    self.backend.pending_upload.store(true, Ordering::SeqCst);
                }
            }
            UiAction::PrintPdf => {
                self.print_current_page();
            }
            UiAction::ShowOfflineDetails => {
                let state_snap = self.state.borrow().clone();
                let root = self
                    .backend
                    .storage
                    .data_root
                    .to_string_lossy()
                    .into_owned();
                let next = ui::show_offline_details_dialog(self.hwnd, &state_snap, &root);
                self.handle_action(next);
            }
            UiAction::ResolveConflict(index, resolution) => {
                if self.backend.storage.get_prefs().force_offline_mode {
                    self.set_banner(Some("Отключите автономный режим для разрешения конфликта"));
                    return;
                }
                let char_id = {
                    let st = self.state.borrow();
                    st.conflicts.get(index).map(|c| c.id.clone())
                };
                let Some(char_id) = char_id else {
                    return;
                };
                if self.backend.sync_engine.is_syncing() {
                    return;
                }
                self.state.borrow_mut().is_syncing = true;
                self.set_banner(Some("Разрешение конфликта..."));
                let backend = self.backend.clone();
                std::thread::spawn(move || {
                    let res = backend.sync_engine.resolve_conflict(&char_id, resolution);
                    let _ = backend.sync_tx.send(res);
                    backend.post_ui(WM_APP_SYNC_DONE);
                });
            }
            UiAction::OpenDataDir => {
                let root = self
                    .backend
                    .storage
                    .data_root
                    .to_string_lossy()
                    .into_owned();
                ui::open_folder(&root);
            }
            UiAction::DismissBanner => {
                self.set_banner(None);
            }
        }
    }

    fn drain_async_queues(&self) {
        let replies: Vec<BridgeReplyMsg> = self.reply_rx.borrow().try_iter().collect();
        if !replies.is_empty() {
            let wv = self.webview.borrow().clone();
            for msg in replies {
                if msg.document != self.document.get() { continue; }
                if let Some(ref wv) = wv {
                    if !trusted_webview(wv) { continue; }
                    let wide = ui::to_wide(&msg.reply_json);
                    unsafe {
                        let _ = wv.PostWebMessageAsString(PCWSTR(wide.as_ptr()));
                    }
                }
                for eff in msg.effects {
                    match eff {
                        RouterSideEffect::SignedOut => {
                            if let Some(ref view) = wv {
                                unsafe {
                                    if let Ok(cm) = view.cast::<ICoreWebView2_2>().and_then(|v| v.CookieManager()) {
                                        let _ = cm.DeleteCookies(w!("lss-jwt"), w!("https://longstoryshort.app/"));
                                    }
                                }
                            }
                            self.refresh_state_from_storage();
                        }
                        RouterSideEffect::Authenticated => self.on_authenticated_session_active(),
                        RouterSideEffect::OfflinePdfRequested(id) => {
                            self.trigger_offline_print(&id)
                        }
                        RouterSideEffect::DirtyPatchQueued => self.refresh_state_from_storage(),
                    }
                }
            }
        }

        let syncs: Vec<SyncResult> = self.sync_rx.borrow().try_iter().collect();
        for res in syncs {
            self.refresh_state_from_storage();
            match res {
                SyncResult::Success {
                    synced_characters,
                    conflicts,
                    spells_count,
                } => {
                    if conflicts > 0 {
                        self.set_banner(Some(&format!(
                            "Синхронизировано, но обнаружено конфликтов: {conflicts}"
                        )));
                    } else {
                        self.set_banner(Some(&format!(
                            "Оффлайн-база готова: персонажей {synced_characters}, заклинаний {spells_count}"
                        )));
                    }
                }
                SyncResult::AuthRequired => {
                    self.set_banner(Some("Требуется вход в аккаунт LSS для синхронизации"));
                }
                SyncResult::Error(err) => {
                    self.set_banner(Some(&format!("Ошибка синка: {err}")));
                }
            }
        }

        let jwts: Vec<String> = self.jwt_rx.borrow().try_iter().collect();
        for jwt in jwts {
            let prefs = self.backend.storage.get_prefs();
            if prefs.jwt.as_deref() != Some(jwt.as_str()) {
                if let Some(tx) = self.backend.worker_tx.lock().unwrap().as_ref() {
                    let _ = tx.send(BridgeJob {
                        document: self.document.get(), id: "cookie-session".into(),
                        method: "GET".into(), url: "https://api.longstoryshort.app/auth/user/".into(),
                        authorization: Some(format!("Bearer {jwt}")), body: None,
                    });
                }
            }
        }
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let storage = match Storage::open_portable() {
        Ok(s) => s,
        Err(e) => {
            show_fatal_error(&format!("Не удалось открыть локальную базу данных:\n{e}"));
            return;
        }
    };
    let api = LssApiClient::new_default();
    let snapshot = SnapshotManager::new(storage.clone(), api.clone());
    let sync_engine = SyncEngine::new(storage.clone(), api.clone(), snapshot.clone());
    let router = LocalApiRouter {
        storage: storage.clone(),
        api: api.clone(),
        sync_engine: sync_engine.clone(),
    };

    let initial_online = net_monitor::check_currently_online();
    let system_online = Arc::new(AtomicBool::new(initial_online));
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let shutdown_cv = Arc::new((Mutex::new(false), Condvar::new()));

    let hwnd = create_main_window();
    if hwnd.0.is_null() {
        return;
    }
    enable_dark_titlebar(hwnd);

    let (worker_tx_raw, worker_rx) = mpsc::channel::<BridgeJob>();
    let worker_tx = Arc::new(Mutex::new(Some(worker_tx_raw)));
    let (reply_tx, reply_rx) = mpsc::channel::<BridgeReplyMsg>();
    let (sync_tx, sync_rx) = mpsc::channel::<SyncResult>();
    let (jwt_tx, jwt_rx) = mpsc::channel::<String>();

    let backend = Arc::new(SharedBackend {
        storage,
        snapshot,
        sync_engine,
        router,
        system_online: system_online.clone(),
        pending_upload: AtomicBool::new(true),
        shutdown_flag: shutdown_flag.clone(),
        shutdown_cv: shutdown_cv.clone(),
        hwnd_raw: hwnd.0 as isize,
        worker_tx: worker_tx.clone(),
        reply_tx,
        sync_tx,
        jwt_tx,
    });

    // Fixed 4-thread pool for bridge API handling
    let shared_rx = Arc::new(Mutex::new(worker_rx));
    let mut worker_handles = Vec::with_capacity(5);
    for _ in 0..4 {
        let rx = shared_rx.clone();
        let b = backend.clone();
        worker_handles.push(std::thread::spawn(move || loop {
            if b.shutdown_flag.load(Ordering::SeqCst) {
                break;
            }
            let job = {
                let guard = rx.lock().unwrap();
                guard.recv().ok()
            };
            let Some(job) = job else { break };
            if b.shutdown_flag.load(Ordering::SeqCst) {
                break;
            }
            let sys_online = b.system_online.load(Ordering::SeqCst);
            let (resp, effects) = b.router.handle_api_call(
                &job.method,
                &job.url,
                job.authorization.as_deref(),
                job.body.as_deref(),
                sys_online,
            );
            if effects.iter().any(|e| matches!(e, RouterSideEffect::DirtyPatchQueued)) {
                b.pending_upload.store(true, Ordering::SeqCst);
            }
            let reply_json = serde_json::json!({
                "id": job.id,
                "passthrough": resp.passthrough,
                "status": resp.status,
                "statusText": resp.status_text,
                "body": resp.body,
                "contentType": resp.content_type,
            })
            .to_string();
            let _ = b.reply_tx.send(BridgeReplyMsg { document: job.document, reply_json, effects });
            b.post_ui(WM_APP_BRIDGE_REPLY);
        }));
    }

    // Interruptible background network monitor
    {
        let b = backend.clone();
        worker_handles.push(std::thread::spawn(move || {
            let mut prev = initial_online;
            loop {
                if wait_or_shutdown(&b.shutdown_cv, Duration::from_secs(2)) { break; }
                let now = net_monitor::check_currently_online();
                if now != prev {
                    prev = now;
                    b.system_online.store(now, Ordering::SeqCst);
                    b.post_ui(WM_APP_NETWORK_CHANGED);
                    if now { b.pending_upload.store(true, Ordering::SeqCst); }
                }
                if !now || !b.pending_upload.swap(false, Ordering::SeqCst) { continue; }
                let prefs = b.storage.get_prefs();
                if prefs.force_offline_mode || prefs.jwt.is_none() || prefs.auth_required ||
                    b.storage.get_dirty_characters().is_empty() { continue; }
                let res = b.sync_engine.flush_dirty_only();
                let _ = b.sync_tx.send(res);
                b.post_ui(WM_APP_SYNC_DONE);
            }
        }));
    }

    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let host = Rc::new(UiHost {
        hwnd,
        dpi: Cell::new(dpi),
        controller: RefCell::new(None),
        webview: RefCell::new(None),
        browser_pid: Cell::new(0),
        document: Cell::new(0),
        backend: backend.clone(),
        reply_rx: RefCell::new(reply_rx),
        sync_rx: RefCell::new(sync_rx),
        jwt_rx: RefCell::new(jwt_rx),
        state: RefCell::new(UiViewState {
            current_url: INITIAL_URL.to_string(),
            ..Default::default()
        }),
        layout: RefCell::new(ToolbarLayout::default()),
        pending_print_on_load: Cell::new(false),
        tracking_mouse: Cell::new(false),
    });
    host.refresh_state_from_storage();

    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Rc::into_raw(host.clone()) as isize);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd);
    }

    if let Err(_err) = init_webview2(&host) {
        backend.signal_shutdown();
        ui::show_missing_webview2_dialog(hwnd);
        return;
    }

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Ensure background workers and WebView2 child browser tree exit cleanly
    backend.signal_shutdown();
    let browser_pid = host.browser_pid.get();
    ensure_webview2_process_tree_closed(browser_pid);
    std::process::exit(0);
}

fn wait_or_shutdown(cv_pair: &(Mutex<bool>, Condvar), duration: Duration) -> bool {
    let (lock, cv) = cv_pair;
    let guard = lock.lock().unwrap();
    if *guard {
        return true;
    }
    let (guard, _) = cv.wait_timeout(guard, duration).unwrap();
    *guard
}

fn ensure_webview2_process_tree_closed(browser_pid: u32) {
    if browser_pid == 0 {
        return;
    }
    unsafe {
        if let Ok(proc_handle) = OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            browser_pid,
        ) {
            let wait_res = WaitForSingleObject(proc_handle, 1500);
            if wait_res != WAIT_OBJECT_0 {
                terminate_process_tree(browser_pid);
            }
            let _ = CloseHandle(proc_handle);
        }
    }
}

fn terminate_process_tree(root_pid: u32) {
    unsafe {
        let mut descendants = Vec::new();
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut pe = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut all_procs = Vec::new();
            if Process32FirstW(snap, &mut pe).is_ok() {
                loop {
                    all_procs.push((pe.th32ProcessID, pe.th32ParentProcessID));
                    if Process32NextW(snap, &mut pe).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);

            let mut frontier = vec![root_pid];
            while let Some(parent) = frontier.pop() {
                for &(pid, ppid) in &all_procs {
                    if ppid == parent && pid != 0 && pid != root_pid && !descendants.contains(&pid)
                    {
                        descendants.push(pid);
                        frontier.push(pid);
                    }
                }
            }
        }

        for pid in descendants {
            if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                let _ = TerminateProcess(h, 0);
                let _ = CloseHandle(h);
            }
        }
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, root_pid) {
            let _ = TerminateProcess(h, 0);
            let _ = CloseHandle(h);
        }
    }
}

fn init_webview2(host: &Rc<UiHost>) -> windows::core::Result<()> {
    let hwnd = host.hwnd;
    let backend = host.backend.clone();

    let fixed_folder = find_fixed_webview2_folder(&backend.storage.data_root);
    let user_data_w = ui::to_wide(&backend.storage.webview_profile_dir.to_string_lossy());
    let browser_folder_w = fixed_folder
        .as_ref()
        .map(|p| ui::to_wide(&p.to_string_lossy()));

    let opts = CoreWebView2EnvironmentOptions::default();
    unsafe {
        opts.set_additional_browser_arguments(
            "--disable-background-networking --disk-cache-size=67108864".to_string(),
        );
    }
    let env_opts: ICoreWebView2EnvironmentOptions = opts.into();

    let env = {
        let (tx, rx) = mpsc::channel();
        CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| unsafe {
                let browser_pcw = browser_folder_w
                    .as_ref()
                    .map(|v| PCWSTR(v.as_ptr()))
                    .unwrap_or(PCWSTR::null());
                CreateCoreWebView2EnvironmentWithOptions(
                    browser_pcw,
                    PCWSTR(user_data_w.as_ptr()),
                    &env_opts,
                    &handler,
                )
                .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |err, env| {
                err?;
                let _ = tx.send(env.ok_or_else(|| windows::core::Error::from(E_POINTER)));
                Ok(())
            }),
        )
        .map_err(|_| windows::core::Error::from(E_POINTER))?;
        rx.recv()
            .map_err(|_| windows::core::Error::from(E_POINTER))??
    };

    let controller = {
        let (tx, rx) = mpsc::channel();
        CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| unsafe {
                env.CreateCoreWebView2Controller(hwnd, &handler)
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |err, ctrl| {
                err?;
                let _ = tx.send(ctrl.ok_or_else(|| windows::core::Error::from(E_POINTER)));
                Ok(())
            }),
        )
        .map_err(|_| windows::core::Error::from(E_POINTER))?;
        rx.recv()
            .map_err(|_| windows::core::Error::from(E_POINTER))??
    };

    let webview = unsafe { controller.CoreWebView2()? };
    let mut pid = 0u32;
    unsafe {
        let _ = webview.BrowserProcessId(&mut pid);
    }
    host.browser_pid.set(pid);

    unsafe {
        controller.SetIsVisible(true)?;
        let settings = webview.Settings()?;
        settings.SetIsScriptEnabled(true)?;
        settings.SetIsWebMessageEnabled(true)?;
        settings.SetAreDefaultContextMenusEnabled(true)?;
        settings.SetAreDevToolsEnabled(cfg!(debug_assertions))?;
        settings.SetIsStatusBarEnabled(false)?;
    }

    let initially_offline = !backend.effective_online();
    let doc_js = ui::to_wide(&bridge_js::build_document_start_js(initially_offline));
    unsafe {
        webview.AddScriptToExecuteOnDocumentCreated(PCWSTR(doc_js.as_ptr()), None)?;
        webview.AddWebResourceRequestedFilter(
            w!("https://*"),
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
        )?;
    }

    let env_for_req = unsafe {
        webview
            .cast::<ICoreWebView2_2>()
            .ok()
            .and_then(|w2| w2.Environment().ok())
    };
    let use_snapshot_flag = Arc::new(AtomicBool::new(false));
    {
        let b = backend.clone();
        let snap_flag = use_snapshot_flag.clone();
        let mut token = 0i64;
        unsafe {
            webview.add_WebResourceRequested(
                &WebResourceRequestedEventHandler::create(Box::new(move |_sender, args| {
                    let Some(args) = args else { return Ok(()) };
                    let Some(ref env) = env_for_req else {
                        return Ok(());
                    };
                    let Ok(req) = args.Request() else {
                        return Ok(());
                    };
                    let mut uri_pw = PWSTR(ptr::null_mut());
                    if req.Uri(&mut uri_pw).is_err() {
                        return Ok(());
                    }
                    let raw_url = CoTaskMemPWSTR::from(uri_pw).to_string();
                    let mut ctx = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
                    let _ = args.ResourceContext(&mut ctx);
                    let is_main_frame = ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT;

                    let is_online = b.effective_online();
                    let is_offline = !is_online;
                    let target = url_router::classify(&raw_url);

                    match target {
                        RouteTarget::MuteTelemetryOrSw => {
                            let body = if raw_url.contains("/sw.js") {
                                b"// sw disabled in LSS Offline\n".as_slice()
                            } else {
                                b"".as_slice()
                            };
                            if let Some(resp) = create_mem_response(
                                env,
                                200,
                                "OK",
                                body,
                                "Content-Type: application/javascript; charset=utf-8\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: https://longstoryshort.app",
                            ) {
                                let _ = args.SetResponse(&resp);
                            }
                        }
                        RouteTarget::FrontendHtml { snapshot_key, .. } => {
                            let prefs = b.storage.get_prefs();
                            let is_login_nav = raw_url.contains("signin=true")
                                || (is_online && (prefs.jwt.is_none() || prefs.auth_required));
                            if !is_login_nav {
                                if let Some(path) = b.snapshot.resolve_frontend_file(&snapshot_key) {
                                    if let Ok(bytes) = std::fs::read(path) {
                                        snap_flag.store(true, Ordering::SeqCst);
                                        if let Some(resp) = create_mem_response(
                                            env,
                                            200,
                                            "OK",
                                            &bytes,
                                            "Content-Type: text/html; charset=utf-8\r\nCache-Control: no-cache",
                                        ) {
                                            let _ = args.SetResponse(&resp);
                                            return Ok(());
                                        }
                                    }
                                }
                            }
                            snap_flag.store(false, Ordering::SeqCst);
                            if is_offline {
                                let html = "<!doctype html><html><meta charset='utf-8'><body style='background:#20222C;color:#fff;font-family:Segoe UI,sans-serif;padding:32px'><h2>Нет оффлайн-кэша</h2><p>Подключитесь к интернету, войдите в аккаунт Long Story Short и нажмите <b>Синхр.</b> в верхней панели.</p></body></html>";
                                if let Some(resp) = create_mem_response(
                                    env,
                                    200,
                                    "OK",
                                    html.as_bytes(),
                                    "Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store",
                                ) {
                                    let _ = args.SetResponse(&resp);
                                }
                            }
                        }
                        RouteTarget::FrontendAsset {
                            relative_path,
                            fallback_path,
                        } => {
                            if !is_offline && !snap_flag.load(Ordering::SeqCst) {
                                return Ok(());
                            }
                            let resolved = b
                                .snapshot
                                .resolve_frontend_file(&relative_path)
                                .or_else(|| {
                                    fallback_path
                                        .as_deref()
                                        .and_then(|fp| b.snapshot.resolve_frontend_file(fp))
                                });
                            if let Some(path) = resolved {
                                if let Ok(bytes) = std::fs::read(path) {
                                    let mime = url_router::guess_mime_type(&relative_path);
                                    let headers = format!(
                                        "Content-Type: {mime}\r\nCache-Control: max-age=31536000\r\nAccess-Control-Allow-Origin: https://longstoryshort.app"
                                    );
                                    if let Some(resp) =
                                        create_mem_response(env, 200, "OK", &bytes, &headers)
                                    {
                                        let _ = args.SetResponse(&resp);
                                    }
                                    return Ok(());
                                }
                            }
                            if is_offline {
                                let mime = url_router::guess_mime_type(&relative_path);
                                let headers =
                                    format!("Content-Type: {mime}\r\nCache-Control: no-store");
                                if let Some(resp) =
                                    create_mem_response(env, 404, "Not Found", b"", &headers)
                                {
                                    let _ = args.SetResponse(&resp);
                                }
                            }
                        }
                        RouteTarget::Avatar {
                            normalized_url,
                            cache_key,
                        } => {
                            if let Some(path) = b.snapshot.resolve_avatar_file(&cache_key) {
                                if let Ok(bytes) = std::fs::read(path) {
                                    let mime = url_router::guess_mime_type(&normalized_url);
                                    let headers = format!(
                                        "Content-Type: {mime}\r\nAccess-Control-Allow-Origin: *"
                                    );
                                    if let Some(resp) =
                                        create_mem_response(env, 200, "OK", &bytes, &headers)
                                    {
                                        let _ = args.SetResponse(&resp);
                                    }
                                    return Ok(());
                                }
                            }
                            if is_offline {
                                if let Some(resp) = create_mem_response(
                                    env,
                                    404,
                                    "Not Found",
                                    b"",
                                    "Content-Type: text/plain",
                                ) {
                                    let _ = args.SetResponse(&resp);
                                }
                            }
                        }
                        RouteTarget::Api { path, .. } => {
                            if is_offline {
                                let clean = path.trim_end_matches('/');
                                if clean.ends_with("/events") || clean == "/messenger/connect" {
                                    if let Some(resp) = create_mem_response(
                                        env,
                                        200,
                                        "OK",
                                        b": ok\n\n",
                                        "Content-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nAccess-Control-Allow-Origin: https://longstoryshort.app",
                                    ) {
                                        let _ = args.SetResponse(&resp);
                                    }
                                } else if let Some(resp) = create_mem_response(
                                    env,
                                    503,
                                    "Service Unavailable",
                                    br#"{"statusCode":503,"message":"Offline"}"#,
                                    "Content-Type: application/json; charset=utf-8\r\nAccess-Control-Allow-Origin: https://longstoryshort.app",
                                ) {
                                    let _ = args.SetResponse(&resp);
                                }
                            }
                        }
                        RouteTarget::Passthrough => {
                            if is_main_frame {
                                snap_flag.store(false, Ordering::SeqCst);
                            }
                            if is_offline && !is_main_frame {
                                if let Some(resp) = create_mem_response(
                                    env,
                                    404,
                                    "Not Found",
                                    b"",
                                    "Content-Type: text/plain",
                                ) {
                                    let _ = args.SetResponse(&resp);
                                }
                            }
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }
    }

    {
        let host_doc = host.clone();
        let mut token = 0i64;
        unsafe {
            webview.add_ContentLoading(
                &ContentLoadingEventHandler::create(Box::new(move |_, _| {
                    host_doc.document.set(host_doc.document.get().wrapping_add(1));
                    Ok(())
                })), &mut token,
            )?;
        }
        let host_msg = host.clone();
        let tx_holder = backend.worker_tx.clone();
        let mut token = 0i64;
        unsafe {
            webview.add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
                    let (Some(sender), Some(args)) = (sender, args) else { return Ok(()) };
                    let mut source = PWSTR(ptr::null_mut());
                    if args.Source(&mut source).is_err()
                        || !trusted_document(&CoTaskMemPWSTR::from(source).to_string())
                        || !trusted_webview(&sender)
                    { return Ok(()); }
                    let mut msg_pw = PWSTR(ptr::null_mut());
                    if args.TryGetWebMessageAsString(&mut msg_pw).is_ok() {
                        let raw = CoTaskMemPWSTR::from(msg_pw).to_string();
                        if let Ok(req) = serde_json::from_str::<BridgeRequestMsg>(&raw) {
                            let body_str = req.body.map(|v| match v {
                                Value::String(s) => s,
                                other => other.to_string(),
                            });
                            if let Some(ref tx) = *tx_holder.lock().unwrap() {
                                let _ = tx.send(BridgeJob {
                                    document: host_msg.document.get(), id: req.id,
                                    method: req.method.unwrap_or_else(|| "GET".to_string()),
                                    url: req.url.unwrap_or_default(),
                                    authorization: req.authorization,
                                    body: body_str,
                                });
                            }
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }
    }

    {
        let h = host.clone();
        let mut t1 = 0i64;
        unsafe {
            webview.add_SourceChanged(
                &SourceChangedEventHandler::create(Box::new(move |sender, _args| {
                    if let Some(wv) = sender {
                        let mut uri_pw = PWSTR(ptr::null_mut());
                        if wv.Source(&mut uri_pw).is_ok() {
                            let url = CoTaskMemPWSTR::from(uri_pw).to_string();
                            h.state.borrow_mut().current_url = url;
                            h.sync_offline_chrome_script();
                            h.request_cookie_jwt_extraction();
                            ui::invalidate_toolbar(h.hwnd);
                        }
                    }
                    Ok(())
                })),
                &mut t1,
            )?;
        }
    }

    {
        let h = host.clone();
        let mut t2 = 0i64;
        unsafe {
            webview.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |sender, _args| {
                    if let Some(wv) = sender {
                        let mut uri_pw = PWSTR(ptr::null_mut());
                        if wv.Source(&mut uri_pw).is_ok() {
                            let url = CoTaskMemPWSTR::from(uri_pw).to_string();
                            h.state.borrow_mut().current_url = url;
                        }
                    }
                    h.sync_offline_chrome_script();
                    h.request_cookie_jwt_extraction();
                    let is_builder = h
                        .state
                        .borrow()
                        .current_url
                        .contains("/characters/builder/");
                    if h.pending_print_on_load.get() && is_builder {
                        h.pending_print_on_load.set(false);
                        let wv_opt = h.webview.borrow().clone();
                        if let Some(wv_ref) = wv_opt {
                            let _ = wv_ref.ExecuteScript(
                                w!("setTimeout(function(){ window.print(); }, 1200);"),
                                None,
                            );
                        }
                    }
                    ui::invalidate_toolbar(h.hwnd);
                    Ok(())
                })),
                &mut t2,
            )?;
        }
    }

    {
        let b = backend.clone();
        let wv_for_new_win = webview.clone();
        let mut t3 = 0i64;
        unsafe {
            webview.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |_sender, args| {
                    if let Some(args) = args {
                        let mut uri_pw = PWSTR(ptr::null_mut());
                        if args.Uri(&mut uri_pw).is_ok() {
                            let target_url = CoTaskMemPWSTR::from(uri_pw).to_string();
                            if !b.effective_online() {
                                let _ = args.SetHandled(true);
                            } else if target_url.starts_with("https://longstoryshort.app/characters/") {
                                let _ = args.SetHandled(true);
                                let target_w = ui::to_wide(&target_url);
                                let _ = wv_for_new_win.Navigate(PCWSTR(target_w.as_ptr()));
                            }
                        }
                    }
                    Ok(())
                })),
                &mut t3,
            )?;
        }
    }

    *host.controller.borrow_mut() = Some(controller);
    *host.webview.borrow_mut() = Some(webview.clone());
    host.resize_webview();
    host.sync_jwt_cookie_to_webview();

    let init_w = ui::to_wide(INITIAL_URL);
    unsafe {
        webview.Navigate(PCWSTR(init_w.as_ptr()))?;
    }
    Ok(())
}

fn create_mem_response(
    env: &ICoreWebView2Environment,
    status: i32,
    reason: &str,
    bytes: &[u8],
    headers: &str,
) -> Option<ICoreWebView2WebResourceResponse> {
    let stream = unsafe {
        if bytes.is_empty() {
            SHCreateMemStream(None)
        } else {
            SHCreateMemStream(Some(bytes))
        }
    }?;
    let reason_w = ui::to_wide(reason);
    let headers_w = ui::to_wide(headers);
    unsafe {
        env.CreateWebResourceResponse(
            &stream,
            status,
            PCWSTR(reason_w.as_ptr()),
            PCWSTR(headers_w.as_ptr()),
        )
        .ok()
    }
}

fn find_fixed_webview2_folder(data_root: &Path) -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("WebView2Fixed");
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    let p = data_root.join("WebView2Fixed");
    if p.is_dir() {
        Some(p)
    } else {
        None
    }
}

fn extract_character_name(raw_json: &str) -> String {
    let Ok(outer) = serde_json::from_str::<Value>(raw_json) else {
        return "Персонаж".to_string();
    };
    let Some(data_str) = outer.get("data").and_then(|v| v.as_str()) else {
        return "Персонаж".to_string();
    };
    let Ok(data_obj) = serde_json::from_str::<Value>(data_str) else {
        return "Безымянный персонаж".to_string();
    };
    data_obj
        .get("name")
        .and_then(|n| n.get("value"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Безымянный персонаж")
        .to_string()
}

fn create_main_window() -> HWND {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let icon = LoadIconW(Some(HINSTANCE(hinst.0)), PCWSTR(1 as *const u16)).ok();

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
            hInstance: HINSTANCE(hinst.0),
            hIcon: icon.unwrap_or_default(),
            hIconSm: icon.unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("LssOfflineMainWindow"),
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let title = ui::to_wide("LSS Offline");
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("LssOfflineMainWindow"),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1220,
            820,
            None,
            None,
            Some(HINSTANCE(hinst.0)),
            None,
        )
        .unwrap_or_default()
    }
}

fn enable_dark_titlebar(hwnd: HWND) {
    let val: BOOL = BOOL(1);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(20),
            &val as *const BOOL as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

fn show_fatal_error(msg: &str) {
    let text_w = ui::to_wide(msg);
    let title_w = ui::to_wide("LSS Offline");
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            MB_ICONERROR | MB_OK,
        );
    }
}

extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if ptr == 0 {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let host = unsafe { Rc::from_raw(ptr as *const UiHost) };
    let keep = host.clone();
    std::mem::forget(host);

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let dpi = keep.dpi.get();
            let state_snap = keep.state.borrow().clone();
            if let Ok(mut layout) = keep.layout.try_borrow_mut() {
                ui::paint_toolbar(hwnd, &state_snap, &mut layout, dpi);
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            let dpi = keep.dpi.get();
            mmi.ptMinTrackSize.x = ui::scale_px(520, dpi);
            mmi.ptMinTrackSize.y = ui::scale_px(420, dpi);
            LRESULT(0)
        }
        WM_SIZE => {
            keep.resize_webview();
            ui::invalidate_toolbar(hwnd);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            keep.dpi.set(new_dpi.max(96));
            let suggested = unsafe { &*(lparam.0 as *const RECT) };
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            keep.resize_webview();
            ui::invalidate_toolbar(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let hit = {
                let mut layout = keep.layout.borrow_mut();
                let hit = layout.hit_test(x, y);
                if hit != layout.hovered {
                    layout.hovered = hit;
                    ui::invalidate_toolbar(hwnd);
                }
                hit
            };
            if !keep.tracking_mouse.get() {
                keep.tracking_mouse.set(true);
                let mut tme = windows::Win32::UI::Input::KeyboardAndMouse::TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<
                        windows::Win32::UI::Input::KeyboardAndMouse::TRACKMOUSEEVENT,
                    >() as u32,
                    dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe {
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::TrackMouseEvent(&mut tme);
                }
            }
            unsafe {
                let cursor_id = if hit == HitTarget::None {
                    IDC_ARROW
                } else {
                    IDC_HAND
                };
                if let Ok(cur) = LoadCursorW(None, cursor_id) {
                    SetCursor(Some(cur));
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            keep.tracking_mouse.set(false);
            let changed = {
                let mut layout = keep.layout.borrow_mut();
                if layout.hovered != HitTarget::None {
                    layout.hovered = HitTarget::None;
                    true
                } else {
                    false
                }
            };
            if changed {
                ui::invalidate_toolbar(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let hit = keep.layout.borrow().hit_test(x, y);
            let action = match hit {
                HitTarget::Back => UiAction::GoHome,
                HitTarget::Sync => {
                    if keep.state.borrow().prefs.auth_required {
                        UiAction::OpenSignIn
                    } else {
                        UiAction::SyncNow
                    }
                }
                HitTarget::Status => {
                    let first_conflict = keep.state.borrow().conflicts.first().cloned();
                    if let Some(c) = first_conflict {
                        ui::show_conflict_dialog(hwnd, &c, 0)
                    } else {
                        UiAction::ShowOfflineDetails
                    }
                }
                HitTarget::Menu => {
                    let menu_rc = keep.layout.borrow().menu_rect;
                    let force_offline = keep.state.borrow().prefs.force_offline_mode;
                    ui::show_overflow_menu(hwnd, &menu_rc, force_offline)
                }
                HitTarget::BannerClose => UiAction::DismissBanner,
                HitTarget::None => UiAction::None,
            };
            keep.handle_action(action);
            LRESULT(0)
        }
        WM_APP_BRIDGE_REPLY | WM_APP_SYNC_DONE | WM_APP_COOKIE_JWT => {
            keep.drain_async_queues();
            LRESULT(0)
        }
        WM_APP_NETWORK_CHANGED | WM_APP_REFRESH_UI => {
            keep.refresh_state_from_storage();
            LRESULT(0)
        }
        WM_CLOSE => {
            keep.backend.signal_shutdown();
            let ctrl = keep.controller.borrow_mut().take();
            if let Some(ctrl) = ctrl {
                unsafe {
                    let _ = ctrl.Close();
                }
            }
            *keep.webview.borrow_mut() = None;
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Rc::from_raw(ptr as *const UiHost));
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

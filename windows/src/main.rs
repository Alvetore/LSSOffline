#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod core;
mod storage;
mod sync;
mod ui;
mod webview;

use serde::Deserialize;
use serde_json::Value;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::*;
use windows::core::{w, BOOL, Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{E_POINTER, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::core::url_router::{self, RouteTarget};
use crate::storage::{Storage, SyncState};
use crate::sync::api_client::LssApiClient;
use crate::sync::net_monitor;
use crate::sync::snapshot::SnapshotManager;
use crate::sync::sync_engine::{SyncEngine, SyncResult};
use crate::ui::{
    ConflictUi, HitTarget, ToolbarLayout, UiAction, UiViewState, INITIAL_URL,
};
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

struct BridgeJob {
    id: String,
    method: String,
    url: String,
    authorization: Option<String>,
    body: Option<String>,
}

struct BridgeReplyMsg {
    reply_json: String,
    effects: Vec<RouterSideEffect>,
}

struct SharedBackend {
    storage: Storage,
    snapshot: SnapshotManager,
    sync_engine: SyncEngine,
    router: LocalApiRouter,
    system_online: Arc<AtomicBool>,
    hwnd_raw: isize,
    reply_tx: mpsc::Sender<BridgeReplyMsg>,
    sync_tx: mpsc::Sender<SyncResult>,
    jwt_tx: mpsc::Sender<String>,
}

impl SharedBackend {
    fn post_ui(&self, msg: u32) {
        let hwnd = HWND(self.hwnd_raw as *mut _);
        unsafe {
            let _ = PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0));
        }
    }

    fn effective_online(&self) -> bool {
        let prefs = self.storage.get_prefs();
        !prefs.force_offline_mode && self.system_online.load(Ordering::SeqCst)
    }
}

struct UiHost {
    hwnd: HWND,
    dpi: u32,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    backend: Arc<SharedBackend>,
    worker_tx: mpsc::Sender<BridgeJob>,
    reply_rx: mpsc::Receiver<BridgeReplyMsg>,
    sync_rx: mpsc::Receiver<SyncResult>,
    jwt_rx: mpsc::Receiver<String>,
    state: UiViewState,
    layout: ToolbarLayout,
    pending_print_on_load: bool,
    tracking_mouse: bool,
}

impl UiHost {
    fn refresh_state_from_storage(&mut self) {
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

        let prev_header_h = ui::header_height(&self.state, self.dpi);
        self.state.is_online = sys_online && !prefs.force_offline_mode;
        self.state.is_syncing = self.backend.sync_engine.is_syncing();
        self.state.prefs = prefs;
        self.state.snapshot = self.backend.snapshot.get_status();
        self.state.total_characters = chars.len();
        self.state.dirty_characters = chars
            .iter()
            .filter(|c| c.sync_state == SyncState::Dirty)
            .count();
        self.state.conflicts = conflicts;
        self.state.spells_count = self.backend.storage.count_spells();
        if self.state.current_url.is_empty() {
            self.state.current_url = INITIAL_URL.to_string();
        }
        let next_header_h = ui::header_height(&self.state, self.dpi);
        if next_header_h != prev_header_h {
            self.resize_webview();
        }
        self.sync_offline_chrome_script();
        ui::invalidate_toolbar(self.hwnd);
    }

    fn resize_webview(&self) {
        let Some(ref ctrl) = self.controller else {
            return;
        };
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
            let top = ui::header_height(&self.state, self.dpi).min(rc.bottom);
            let _ = ctrl.SetBounds(RECT {
                left: 0,
                top,
                right: rc.right,
                bottom: rc.bottom,
            });
        }
    }

    fn sync_offline_chrome_script(&self) {
        let Some(ref wv) = self.webview else {
            return;
        };
        let hide = !self.state.is_online;
        let script = ui::to_wide(&format!(
            "window.__lssSetOfflineChrome && window.__lssSetOfflineChrome({hide});"
        ));
        unsafe {
            let _ = wv.ExecuteScript(PCWSTR(script.as_ptr()), None);
        }
    }

    fn sync_jwt_cookie_to_webview(&self) {
        let Some(ref wv) = self.webview else {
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
        let Some(ref wv) = self.webview else {
            return;
        };
        if !self.state.current_url.starts_with("https://longstoryshort.app") {
            return;
        }
        let Ok(wv2) = wv.cast::<ICoreWebView2_2>() else {
            return;
        };
        let Ok(cm) = (unsafe { wv2.CookieManager() }) else {
            return;
        };
        let jwt_tx = self.backend.jwt_tx.clone();
        let hwnd_raw = self.backend.hwnd_raw;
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
                                    let _ = PostMessageW(
                                        Some(HWND(hwnd_raw as *mut _)),
                                        WM_APP_COOKIE_JWT,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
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

    fn start_sync(&mut self, include_snapshot: bool) {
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

        self.state.is_syncing = true;
        self.set_banner(Some("Синхронизация с аккаунтом LSS..."));
        ui::invalidate_toolbar(self.hwnd);

        let backend = self.backend.clone();
        std::thread::spawn(move || {
            let res = backend.sync_engine.sync_all(include_snapshot);
            let _ = backend.sync_tx.send(res);
            backend.post_ui(WM_APP_SYNC_DONE);
        });
    }

    fn on_authenticated_session_active(&mut self) {
        self.refresh_state_from_storage();
        if !self.state.is_syncing
            && self.state.is_online
            && (!self.state.snapshot.is_ready || self.state.prefs.last_full_sync_at_ms == 0)
        {
            self.start_sync(true);
        }
    }

    fn trigger_offline_print(&mut self, char_id: &str) {
        let Some(ref wv) = self.webview else {
            return;
        };
        if !self.state.current_url.contains("/characters/builder/") {
            self.pending_print_on_load = true;
            let url = ui::to_wide(&format!(
                "https://longstoryshort.app/characters/builder/{char_id}/"
            ));
            unsafe {
                let _ = wv.Navigate(PCWSTR(url.as_ptr()));
            }
        } else {
            self.print_current_page();
        }
    }

    fn print_current_page(&self) {
        if let Some(ref wv) = self.webview {
            unsafe {
                let _ = wv.ExecuteScript(w!("window.print();"), None);
            }
        }
    }

    fn set_banner(&mut self, msg: Option<&str>) {
        let prev_h = ui::header_height(&self.state, self.dpi);
        self.state.banner_message = msg.map(|s| s.to_string());
        let next_h = ui::header_height(&self.state, self.dpi);
        if next_h != prev_h {
            self.resize_webview();
        }
        ui::invalidate_toolbar(self.hwnd);
    }

    fn handle_action(&mut self, action: UiAction) {
        match action {
            UiAction::None => {}
            UiAction::GoHome => {
                self.sync_jwt_cookie_to_webview();
                if let Some(ref wv) = self.webview {
                    let url_w = ui::to_wide(INITIAL_URL);
                    unsafe {
                        let _ = wv.Navigate(PCWSTR(url_w.as_ptr()));
                    }
                }
            }
            UiAction::Reload => {
                self.sync_jwt_cookie_to_webview();
                if let Some(ref wv) = self.webview {
                    unsafe {
                        let _ = wv.Reload();
                    }
                }
            }
            UiAction::OpenSignIn => {
                if let Some(ref wv) = self.webview {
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
                }
            }
            UiAction::PrintPdf => {
                self.print_current_page();
            }
            UiAction::ShowOfflineDetails => {}
            UiAction::ResolveConflict(index, resolution) => {
                let Some(char_id) = self.state.conflicts.get(index).map(|c| c.id.clone()) else {
                    return;
                };
                if self.backend.sync_engine.is_syncing() {
                    return;
                }
                self.state.is_syncing = true;
                self.set_banner(Some("Разрешение конфликта..."));
                let backend = self.backend.clone();
                std::thread::spawn(move || {
                    let res = backend.sync_engine.resolve_conflict(&char_id, resolution);
                    let _ = backend.sync_tx.send(res);
                    backend.post_ui(WM_APP_SYNC_DONE);
                });
            }
            UiAction::OpenDataDir => {
                let root = self.backend.storage.data_root.to_string_lossy().into_owned();
                ui::open_url_or_path(&root);
            }
            UiAction::DismissBanner => {
                self.set_banner(None);
            }
        }
    }

    fn drain_async_queues(&mut self) {
        while let Ok(msg) = self.reply_rx.try_recv() {
            if let Some(ref wv) = self.webview {
                let wide = ui::to_wide(&msg.reply_json);
                unsafe {
                    let _ = wv.PostWebMessageAsString(PCWSTR(wide.as_ptr()));
                }
            }
            for eff in msg.effects {
                match eff {
                    RouterSideEffect::Authenticated => self.on_authenticated_session_active(),
                    RouterSideEffect::OfflinePdfRequested(id) => self.trigger_offline_print(&id),
                    RouterSideEffect::DirtyPatchQueued => self.refresh_state_from_storage(),
                }
            }
        }

        while let Ok(res) = self.sync_rx.try_recv() {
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

        while let Ok(jwt) = self.jwt_rx.try_recv() {
            let prefs = self.backend.storage.get_prefs();
            if prefs.jwt.as_deref() != Some(jwt.as_str()) {
                self.backend.storage.set_jwt(Some(&jwt));
                self.backend.storage.set_auth_required(false);
                self.on_authenticated_session_active();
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

    let hwnd = create_main_window();
    if hwnd.0.is_null() {
        return;
    }
    enable_dark_titlebar(hwnd);

    let (worker_tx, worker_rx) = mpsc::channel::<BridgeJob>();
    let (reply_tx, reply_rx) = mpsc::channel::<BridgeReplyMsg>();
    let (sync_tx, sync_rx) = mpsc::channel::<SyncResult>();
    let (jwt_tx, jwt_rx) = mpsc::channel::<String>();

    let backend = Arc::new(SharedBackend {
        storage,
        snapshot,
        sync_engine,
        router,
        system_online: system_online.clone(),
        hwnd_raw: hwnd.0 as isize,
        reply_tx,
        sync_tx,
        jwt_tx,
    });

    // Fixed 4-thread pool for bridge API handling
    let shared_rx = Arc::new(std::sync::Mutex::new(worker_rx));
    for _ in 0..4 {
        let rx = shared_rx.clone();
        let b = backend.clone();
        std::thread::spawn(move || loop {
            let job = {
                let guard = rx.lock().unwrap();
                guard.recv().ok()
            };
            let Some(job) = job else { break };
            let sys_online = b.system_online.load(Ordering::SeqCst);
            let (resp, effects) = b.router.handle_api_call(
                &job.method,
                &job.url,
                job.authorization.as_deref(),
                job.body.as_deref(),
                sys_online,
            );
            let reply_json = serde_json::json!({
                "id": job.id,
                "passthrough": resp.passthrough,
                "status": resp.status,
                "statusText": resp.status_text,
                "body": resp.body,
                "contentType": resp.content_type,
            })
            .to_string();
            let _ = b.reply_tx.send(BridgeReplyMsg { reply_json, effects });
            b.post_ui(WM_APP_BRIDGE_REPLY);
        });
    }

    // Lightweight background network monitor
    {
        let b = backend.clone();
        std::thread::spawn(move || {
            let mut prev = initial_online;
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let now = net_monitor::check_currently_online();
                if now != prev {
                    prev = now;
                    b.system_online.store(now, Ordering::SeqCst);
                    b.post_ui(WM_APP_NETWORK_CHANGED);
                    if now && !b.storage.get_prefs().force_offline_mode {
                        std::thread::sleep(Duration::from_millis(1500));
                        if net_monitor::check_currently_online()
                            && !b.storage.get_prefs().force_offline_mode
                            && b.storage.get_prefs().jwt.is_some()
                            && !b.storage.get_dirty_characters().is_empty()
                        {
                            let res = b.sync_engine.flush_dirty_only();
                            let _ = b.sync_tx.send(res);
                            b.post_ui(WM_APP_SYNC_DONE);
                        }
                    }
                }
            }
        });
    }

    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let host = Rc::new(RefCell::new(UiHost {
        hwnd,
        dpi,
        controller: None,
        webview: None,
        backend: backend.clone(),
        worker_tx,
        reply_rx,
        sync_rx,
        jwt_rx,
        state: UiViewState {
            current_url: INITIAL_URL.to_string(),
            ..Default::default()
        },
        layout: ToolbarLayout::default(),
        pending_print_on_load: false,
        tracking_mouse: false,
    }));
    host.borrow_mut().refresh_state_from_storage();

    unsafe {
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            Rc::into_raw(host.clone()) as isize,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd);
    }

    if let Err(err) = init_webview2(&host) {
        ui::show_missing_webview2_dialog(hwnd);
        let _ = err;
        return;
    }

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn init_webview2(host_rc: &Rc<RefCell<UiHost>>) -> windows::core::Result<()> {
    let (hwnd, backend) = {
        let h = host_rc.borrow();
        (h.hwnd, h.backend.clone())
    };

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

    // Intercept HTTP/HTTPS resource loads for offline snapshot, assets, fonts, avatars, telemetry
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

    // Receive JS fetch bridge requests
    {
        let worker_tx = host_rc.borrow().worker_tx.clone();
        let mut token = 0i64;
        unsafe {
            webview.add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(move |_sender, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut msg_pw = PWSTR(ptr::null_mut());
                    if args.TryGetWebMessageAsString(&mut msg_pw).is_ok() {
                        let raw = CoTaskMemPWSTR::from(msg_pw).to_string();
                        if let Ok(req) = serde_json::from_str::<BridgeRequestMsg>(&raw) {
                            let body_str = req.body.map(|v| match v {
                                Value::String(s) => s,
                                other => other.to_string(),
                            });
                            let _ = worker_tx.send(BridgeJob {
                                id: req.id,
                                method: req.method.unwrap_or_else(|| "GET".to_string()),
                                url: req.url.unwrap_or_default(),
                                authorization: req.authorization,
                                body: body_str,
                            });
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }
    }

    // Track SPA and page URL transitions + extract cookies + offline chrome styling
    {
        let h = host_rc.clone();
        let mut t1 = 0i64;
        unsafe {
            webview.add_SourceChanged(
                &SourceChangedEventHandler::create(Box::new(move |sender, _args| {
                    if let Some(wv) = sender {
                        let mut uri_pw = PWSTR(ptr::null_mut());
                        if wv.Source(&mut uri_pw).is_ok() {
                            let url = CoTaskMemPWSTR::from(uri_pw).to_string();
                            let mut host = h.borrow_mut();
                            host.state.current_url = url;
                            host.sync_offline_chrome_script();
                            host.request_cookie_jwt_extraction();
                            ui::invalidate_toolbar(host.hwnd);
                        }
                    }
                    Ok(())
                })),
                &mut t1,
            )?;
        }
    }

    {
        let h = host_rc.clone();
        let mut t2 = 0i64;
        unsafe {
            webview.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |sender, _args| {
                    let mut host = h.borrow_mut();
                    if let Some(wv) = sender {
                        let mut uri_pw = PWSTR(ptr::null_mut());
                        if wv.Source(&mut uri_pw).is_ok() {
                            host.state.current_url = CoTaskMemPWSTR::from(uri_pw).to_string();
                        }
                    }
                    host.sync_offline_chrome_script();
                    host.request_cookie_jwt_extraction();
                    if host.pending_print_on_load
                        && host.state.current_url.contains("/characters/builder/")
                    {
                        host.pending_print_on_load = false;
                        if let Some(ref wv_ref) = host.webview {
                            let _ = wv_ref.ExecuteScript(
                                w!("setTimeout(function(){ window.print(); }, 1200);"),
                                None,
                            );
                        }
                    }
                    ui::invalidate_toolbar(host.hwnd);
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

    {
        let mut host = host_rc.borrow_mut();
        host.controller = Some(controller);
        host.webview = Some(webview.clone());
        host.resize_webview();
        host.sync_jwt_cookie_to_webview();
    }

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
    let val: BOOL = TRUE_BOOL;
    unsafe {
        // DWMWA_USE_IMMUTABLE_DARK_MODE = 20
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(20),
            &val as *const BOOL as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}
const TRUE_BOOL: BOOL = BOOL(1);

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

extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if ptr == 0 {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let host_rc = unsafe { Rc::from_raw(ptr as *const RefCell<UiHost>) };
    let keep = host_rc.clone();
    std::mem::forget(host_rc);

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut host = keep.borrow_mut();
            let dpi = host.dpi;
            let state = host.state.clone();
            ui::paint_toolbar(hwnd, &state, &mut host.layout, dpi);
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            let dpi = keep.borrow().dpi;
            mmi.ptMinTrackSize.x = ui::scale_px(520, dpi);
            mmi.ptMinTrackSize.y = ui::scale_px(420, dpi);
            LRESULT(0)
        }
        WM_SIZE => {
            keep.borrow().resize_webview();
            ui::invalidate_toolbar(hwnd);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            {
                let mut host = keep.borrow_mut();
                host.dpi = new_dpi.max(96);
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
                host.resize_webview();
            }
            ui::invalidate_toolbar(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut host = keep.borrow_mut();
            let hit = host.layout.hit_test(x, y);
            if hit != host.layout.hovered {
                host.layout.hovered = hit;
                ui::invalidate_toolbar(hwnd);
            }
            if !host.tracking_mouse {
                host.tracking_mouse = true;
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
            let mut host = keep.borrow_mut();
            host.tracking_mouse = false;
            if host.layout.hovered != HitTarget::None {
                host.layout.hovered = HitTarget::None;
                ui::invalidate_toolbar(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let hit = keep.borrow().layout.hit_test(x, y);
            let mut action = match hit {
                HitTarget::Back => UiAction::GoHome,
                HitTarget::Sync => {
                    if keep.borrow().state.prefs.auth_required {
                        UiAction::OpenSignIn
                    } else {
                        UiAction::SyncNow
                    }
                }
                HitTarget::Status => {
                    let first_conflict = keep.borrow().state.conflicts.first().cloned();
                    if let Some(c) = first_conflict {
                        ui::show_conflict_dialog(hwnd, &c, 0)
                    } else {
                        UiAction::ShowOfflineDetails
                    }
                }
                HitTarget::Menu => {
                    let (menu_rc, force_offline) = {
                        let h = keep.borrow();
                        (h.layout.menu_rect, h.state.prefs.force_offline_mode)
                    };
                    ui::show_overflow_menu(hwnd, &menu_rc, force_offline)
                }
                HitTarget::BannerClose => UiAction::DismissBanner,
                HitTarget::None => UiAction::None,
            };
            if action == UiAction::ShowOfflineDetails {
                let (state_snap, root) = {
                    let h = keep.borrow();
                    (
                        h.state.clone(),
                        h.backend.storage.data_root.to_string_lossy().into_owned(),
                    )
                };
                action = ui::show_offline_details_dialog(hwnd, &state_snap, &root);
            }
            keep.borrow_mut().handle_action(action);
            LRESULT(0)
        }
        WM_APP_BRIDGE_REPLY
        | WM_APP_SYNC_DONE
        | WM_APP_COOKIE_JWT => {
            keep.borrow_mut().drain_async_queues();
            LRESULT(0)
        }
        WM_APP_NETWORK_CHANGED
        | WM_APP_REFRESH_UI => {
            keep.borrow_mut().refresh_state_from_storage();
            LRESULT(0)
        }
        WM_CLOSE => {
            {
                let mut host = keep.borrow_mut();
                if let Some(ctrl) = host.controller.take() {
                    unsafe {
                        let _ = ctrl.Close();
                    }
                }
            }
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Rc::from_raw(ptr as *const RefCell<UiHost>));
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

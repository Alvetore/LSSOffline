use chrono::{DateTime, Local, TimeZone};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, Ellipse,
    EndPaint, FillRect, GetStockObject, InvalidateRect, LineTo, MoveToEx, RoundRect,
    SelectObject, SetBkMode, SetTextColor, DEFAULT_CHARSET, DEFAULT_GUI_FONT, DT_CALCRECT,
    DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER, HBRUSH, HFONT, HGDIOBJ, NULL_BRUSH,
    PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows::Win32::UI::Controls::{
    TaskDialogIndirect, TASKDIALOGCONFIG, TASKDIALOG_BUTTON, TASKDIALOG_COMMON_BUTTON_FLAGS,
    TDF_ALLOW_DIALOG_CANCELLATION, TDF_USE_COMMAND_LINKS,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetClientRect, TrackPopupMenu, MF_CHECKED,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, SW_SHOWNORMAL, TPM_LEFTALIGN, TPM_RETURNCMD,
    TPM_TOPALIGN,
};

use crate::storage::PrefsState;
use crate::sync::snapshot::SnapshotStatus;
use crate::sync::sync_engine::ConflictResolution;

pub const INITIAL_URL: &str = "https://longstoryshort.app/characters/list/";

#[derive(Debug, Clone)]
pub struct ConflictUi {
    pub id: String,
    pub name: String,
    pub local_updated_at: Option<String>,
    pub server_updated_at: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct UiViewState {
    pub is_online: bool,
    pub is_syncing: bool,
    pub prefs: PrefsState,
    pub snapshot: SnapshotStatus,
    pub total_characters: usize,
    pub dirty_characters: usize,
    pub conflicts: Vec<ConflictUi>,
    pub spells_count: usize,
    pub banner_message: Option<String>,
    pub current_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HitTarget {
    #[default]
    None,
    Back,
    Status,
    Sync,
    Menu,
    BannerClose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAction {
    None,
    GoHome,
    Reload,
    OpenSignIn,
    SyncNow,
    ToggleForceOffline,
    PrintPdf,
    ShowOfflineDetails,
    ResolveConflict(usize, ConflictResolution),
    OpenDataDir,
    DismissBanner,
}

#[derive(Default)]
pub struct ToolbarLayout {
    pub total_height: i32,
    pub back_rect: RECT,
    pub status_rect: RECT,
    pub sync_rect: RECT,
    pub menu_rect: RECT,
    pub banner_close_rect: RECT,
    pub hovered: HitTarget,
}

impl ToolbarLayout {
    pub fn hit_test(&self, x: i32, y: i32) -> HitTarget {
        if pt_in_rect(&self.back_rect, x, y) {
            HitTarget::Back
        } else if pt_in_rect(&self.status_rect, x, y) {
            HitTarget::Status
        } else if pt_in_rect(&self.sync_rect, x, y) {
            HitTarget::Sync
        } else if pt_in_rect(&self.menu_rect, x, y) {
            HitTarget::Menu
        } else if pt_in_rect(&self.banner_close_rect, x, y) {
            HitTarget::BannerClose
        } else {
            HitTarget::None
        }
    }
}

pub fn header_height(state: &UiViewState, dpi: u32) -> i32 {
    let base = scale_px(44, dpi);
    if state
        .banner_message
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        base + scale_px(28, dpi)
    } else {
        base
    }
}

pub fn scale_px(logical: i32, dpi: u32) -> i32 {
    ((logical as f32) * (dpi.max(96) as f32 / 96.0)).round() as i32
}

pub fn paint_toolbar(hwnd: HWND, state: &UiViewState, layout: &mut ToolbarLayout, dpi: u32) {
    let mut client = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut client);
    }
    let width = (client.right - client.left).max(1);
    let bar_h = scale_px(44, dpi);
    let total_h = header_height(state, dpi);
    layout.total_height = total_h;
    layout.back_rect = RECT::default();
    layout.status_rect = RECT::default();
    layout.sync_rect = RECT::default();
    layout.menu_rect = RECT::default();
    layout.banner_close_rect = RECT::default();

    let mut ps = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    if hdc.0.is_null() {
        return;
    }

    let bg_brush = unsafe { CreateSolidBrush(rgb(0x18, 0x1A, 0x22)) };
    let header_rect = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: bar_h,
    };
    unsafe {
        FillRect(hdc, &header_rect, bg_brush);
        let _ = DeleteObject(HGDIOBJ(bg_brush.0));
    }

    let font = create_ui_font(scale_px(14, dpi), false);
    let bold_font = create_ui_font(scale_px(14, dpi), true);
    let old_font = unsafe { SelectObject(hdc, HGDIOBJ(font.0)) };
    unsafe { SetBkMode(hdc, TRANSPARENT) };

    let pad_x = scale_px(10, dpi);
    let gap = scale_px(8, dpi);
    let ctrl_top = scale_px(6, dpi);
    let ctrl_bottom = bar_h - scale_px(6, dpi);
    let mut left_x = pad_x;

    // Back button on sheet routes
    let is_sheet_route = state.current_url.contains("/characters/digital/")
        || state.current_url.contains("/characters/builder/");
    if is_sheet_route {
        let label = to_wide("← Список");
        let text_w = measure_text_width(hdc, &label);
        let btn_w = text_w + scale_px(20, dpi);
        let rc = RECT {
            left: left_x,
            top: ctrl_top,
            right: left_x + btn_w,
            bottom: ctrl_bottom,
        };
        layout.back_rect = rc;
        let fill = if layout.hovered == HitTarget::Back {
            rgb(0x36, 0x3D, 0x54)
        } else {
            rgb(0x2B, 0x30, 0x42)
        };
        draw_round_pill(hdc, &rc, scale_px(14, dpi), fill, rgb(0x3D, 0x45, 0x5E));
        draw_centered_text(hdc, &label, &rc, rgb(0xFF, 0xFF, 0xFF));
        left_x = rc.right + gap;
    }

    // Right controls: Menu button ('⋮') and Sync button
    let menu_w = scale_px(32, dpi);
    let menu_rc = RECT {
        left: (width - pad_x - menu_w).max(left_x),
        top: ctrl_top,
        right: width - pad_x,
        bottom: ctrl_bottom,
    };
    layout.menu_rect = menu_rc;
    if layout.hovered == HitTarget::Menu {
        draw_round_pill(
            hdc,
            &menu_rc,
            scale_px(8, dpi),
            rgb(0x2B, 0x30, 0x42),
            rgb(0x3D, 0x45, 0x5E),
        );
    }
    let menu_txt = to_wide("⋮");
    unsafe { SelectObject(hdc, HGDIOBJ(bold_font.0)) };
    draw_centered_text(hdc, &menu_txt, &menu_rc, rgb(0xFF, 0xFF, 0xFF));
    unsafe { SelectObject(hdc, HGDIOBJ(font.0)) };

    let sync_label_str = if state.is_syncing {
        "Синк..."
    } else if state.prefs.auth_required {
        "Войти"
    } else {
        "Синхр."
    };
    let sync_wide = to_wide(sync_label_str);
    let sync_w = (measure_text_width(hdc, &sync_wide) + scale_px(24, dpi)).max(scale_px(82, dpi));
    let sync_right = (menu_rc.left - gap).max(left_x);
    let sync_rc = RECT {
        left: (sync_right - sync_w).max(left_x),
        top: ctrl_top,
        right: sync_right,
        bottom: ctrl_bottom,
    };
    layout.sync_rect = sync_rc;
    let sync_bg = if state.is_syncing {
        rgb(0x25, 0x28, 0x36)
    } else if layout.hovered == HitTarget::Sync {
        rgb(0x3B, 0x5B, 0xDB)
    } else {
        rgb(0x2B, 0x30, 0x42)
    };
    let sync_border = if state.is_syncing {
        rgb(0x38, 0x3D, 0x50)
    } else {
        rgb(0x4C, 0x6E, 0xF5)
    };
    draw_round_pill(hdc, &sync_rc, scale_px(14, dpi), sync_bg, sync_border);
    let sync_fg = if state.is_syncing {
        rgb(0xAD, 0xB5, 0xBD)
    } else {
        rgb(0xFF, 0xFF, 0xFF)
    };
    draw_centered_text(hdc, &sync_wide, &sync_rc, sync_fg);

    // Status pill takes remaining width
    let status_right = (sync_rc.left - gap).max(left_x + scale_px(40, dpi));
    let status_rc = RECT {
        left: left_x,
        top: ctrl_top,
        right: status_right,
        bottom: ctrl_bottom,
    };
    if status_rc.right > status_rc.left + scale_px(20, dpi) {
        layout.status_rect = status_rc;
        let status_bg = if layout.hovered == HitTarget::Status {
            rgb(0x2E, 0x33, 0x45)
        } else {
            rgb(0x25, 0x28, 0x36)
        };
        draw_round_pill(hdc, &status_rc, scale_px(14, dpi), status_bg, rgb(0x34, 0x3A, 0x4E));

        let dot_color = status_dot_color(state);
        let dot_r = scale_px(4, dpi);
        let dot_cx = status_rc.left + scale_px(12, dpi);
        let dot_cy = (status_rc.top + status_rc.bottom) / 2;
        draw_circle(hdc, dot_cx, dot_cy, dot_r, dot_color);

        let status_str = status_text(state);
        let mut status_wide = to_wide(&status_str);
        let mut text_rc = RECT {
            left: dot_cx + dot_r + scale_px(8, dpi),
            top: status_rc.top,
            right: status_rc.right - scale_px(10, dpi),
            bottom: status_rc.bottom,
        };
        unsafe {
            SetTextColor(hdc, rgb(0xFF, 0xFF, 0xFF));
            DrawTextW(
                hdc,
                &mut status_wide,
                &mut text_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
    }

    // Bottom divider
    draw_line(
        hdc,
        0,
        bar_h - 1,
        width,
        bar_h - 1,
        rgb(0x2A, 0x2E, 0x3E),
    );

    // Optional status banner row
    if let Some(ref banner) = state.banner_message {
        if !banner.trim().is_empty() {
            let banner_rc = RECT {
                left: 0,
                top: bar_h,
                right: width,
                bottom: total_h,
            };
            let banner_brush = unsafe { CreateSolidBrush(rgb(0x2B, 0x30, 0x42)) };
            unsafe {
                FillRect(hdc, &banner_rc, banner_brush);
                let _ = DeleteObject(HGDIOBJ(banner_brush.0));
            }

            let close_w = scale_px(28, dpi);
            let close_rc = RECT {
                left: width - pad_x - close_w,
                top: bar_h + 2,
                right: width - pad_x,
                bottom: total_h - 2,
            };
            layout.banner_close_rect = close_rc;
            let close_txt = to_wide("✕");
            draw_centered_text(hdc, &close_txt, &close_rc, rgb(0xAD, 0xB5, 0xBD));

            let mut banner_wide = to_wide(banner);
            let mut b_text_rc = RECT {
                left: pad_x,
                top: bar_h,
                right: close_rc.left - scale_px(6, dpi),
                bottom: total_h,
            };
            unsafe {
                SetTextColor(hdc, rgb(0xE9, 0xEC, 0xEF));
                DrawTextW(
                    hdc,
                    &mut banner_wide,
                    &mut b_text_rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
            draw_line(
                hdc,
                0,
                total_h - 1,
                width,
                total_h - 1,
                rgb(0x36, 0x3D, 0x54),
            );
        }
    }

    unsafe {
        SelectObject(hdc, old_font);
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = DeleteObject(HGDIOBJ(bold_font.0));
        let _ = EndPaint(hwnd, &ps);
    }
}

pub fn invalidate_toolbar(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

pub fn show_overflow_menu(hwnd: HWND, anchor_rc: &RECT, force_offline: bool) -> UiAction {
    unsafe {
        let Ok(hmenu) = CreatePopupMenu() else {
            return UiAction::None;
        };
        let _ = AppendMenuW(hmenu, MF_STRING, 1, w!("Список персонажей"));
        let _ = AppendMenuW(hmenu, MF_STRING, 2, w!("Обновить страницу"));
        let _ = AppendMenuW(hmenu, MF_STRING, 3, w!("Печать / Сохранить PDF"));
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(hmenu, MF_STRING, 4, w!("Статус оффлайн-кэша"));
        let offline_flags = if force_offline {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING | MF_UNCHECKED
        };
        let _ = AppendMenuW(hmenu, offline_flags, 5, w!("Автономный режим"));
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(hmenu, MF_STRING, 6, w!("Открыть папку данных"));

        let mut pt = POINT {
            x: anchor_rc.right,
            y: anchor_rc.bottom,
        };
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt);

        let cmd = TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = DestroyMenu(hmenu);

        match cmd.0 {
            1 => UiAction::GoHome,
            2 => UiAction::Reload,
            3 => UiAction::PrintPdf,
            4 => UiAction::ShowOfflineDetails,
            5 => UiAction::ToggleForceOffline,
            6 => UiAction::OpenDataDir,
            _ => UiAction::None,
        }
    }
}

pub fn show_offline_details_dialog(hwnd: HWND, state: &UiViewState, data_root: &str) -> UiAction {
    let snapshot_line = if state.snapshot.is_ready {
        let short_hash = state
            .snapshot
            .hash
            .as_deref()
            .map(|h| format!(", {}", &h[..h.len().min(8)]))
            .unwrap_or_default();
        format!("Готов ({} файлов{short_hash})", state.snapshot.asset_count)
    } else {
        "Не загружен".to_string()
    };
    let last_sync_line = if state.prefs.last_full_sync_at_ms > 0 {
        format_local_ms(state.prefs.last_full_sync_at_ms)
    } else {
        "Ещё не выполнялся".to_string()
    };
    let offline_mode_line = if state.prefs.force_offline_mode {
        "Включён"
    } else {
        "Выключен"
    };
    let body = format!(
        "Оба вида листа (Интерактивный + Классический): {snapshot_line}\n\
         Персонажей в локальной БД: {}\n\
         Заклинаний в локальной БД: {}\n\
         Ожидают выгрузки на LSS: {}\n\
         Конфликтов: {}\n\
         Последний полный синк: {last_sync_line}\n\
         Автономный режим: {offline_mode_line}\n\n\
         Папка данных (portable):\n{data_root}",
        state.total_characters,
        state.spells_count,
        state.dirty_characters,
        state.conflicts.len()
    );

    let title_w = to_wide("LSS Offline — Статус кэша");
    let instr_w = to_wide("Готовность к игре без интернета");
    let body_w = to_wide(&body);
    let btn1_w = to_wide("Синхронизировать всё сейчас");
    let btn2_str = if state.prefs.force_offline_mode {
        "Выйти из автономного режима"
    } else {
        "Включить автономный режим"
    };
    let btn2_w = to_wide(btn2_str);
    let btn3_w = to_wide("Открыть папку данных");
    let btn4_w = to_wide("Закрыть");

    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: 101,
            pszButtonText: PCWSTR(btn1_w.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: 102,
            pszButtonText: PCWSTR(btn2_w.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: 103,
            pszButtonText: PCWSTR(btn3_w.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: 104,
            pszButtonText: PCWSTR(btn4_w.as_ptr()),
        },
    ];

    let mut cfg = TASKDIALOGCONFIG::default();
    cfg.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
    cfg.hwndParent = hwnd;
    cfg.dwFlags = TDF_USE_COMMAND_LINKS | TDF_ALLOW_DIALOG_CANCELLATION;
    cfg.dwCommonButtons = TASKDIALOG_COMMON_BUTTON_FLAGS(0);
    cfg.pszWindowTitle = PCWSTR(title_w.as_ptr());
    cfg.pszMainInstruction = PCWSTR(instr_w.as_ptr());
    cfg.pszContent = PCWSTR(body_w.as_ptr());
    cfg.cButtons = buttons.len() as u32;
    cfg.pButtons = buttons.as_ptr();
    cfg.nDefaultButton = 101;

    let mut pressed = 0i32;
    unsafe {
        let _ = TaskDialogIndirect(&cfg, Some(&mut pressed), None, None);
    }

    match pressed {
        101 => UiAction::SyncNow,
        102 => UiAction::ToggleForceOffline,
        103 => UiAction::OpenDataDir,
        _ => UiAction::None,
    }
}

pub fn show_conflict_dialog(hwnd: HWND, conflict: &ConflictUi, index: usize) -> UiAction {
    let title_w = to_wide("Конфликт синхронизации");
    let instr_str = format!("Конфликт: {}", conflict.name);
    let instr_w = to_wide(&instr_str);
    let body = format!(
        "Персонаж был изменён и на этом ПК, и на сервере LSS.\n\
         Локально: {}\n\
         Сервер: {}\n\n\
         Выберите действие:",
        conflict.local_updated_at.as_deref().unwrap_or("—"),
        conflict.server_updated_at.as_deref().unwrap_or("—")
    );
    let body_w = to_wide(&body);

    let b1 = to_wide("Сохранить обе версии (копией в LSS)");
    let b2 = to_wide("Перезаписать версией с этого ПК");
    let b3 = to_wide("Загрузить с сервера (отменить локальные правки)");
    let b4 = to_wide("Позже");

    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: 201,
            pszButtonText: PCWSTR(b1.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: 202,
            pszButtonText: PCWSTR(b2.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: 203,
            pszButtonText: PCWSTR(b3.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: 204,
            pszButtonText: PCWSTR(b4.as_ptr()),
        },
    ];

    let mut cfg = TASKDIALOGCONFIG::default();
    cfg.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
    cfg.hwndParent = hwnd;
    cfg.dwFlags = TDF_USE_COMMAND_LINKS | TDF_ALLOW_DIALOG_CANCELLATION;
    cfg.pszWindowTitle = PCWSTR(title_w.as_ptr());
    cfg.pszMainInstruction = PCWSTR(instr_w.as_ptr());
    cfg.pszContent = PCWSTR(body_w.as_ptr());
    cfg.cButtons = buttons.len() as u32;
    cfg.pButtons = buttons.as_ptr();
    cfg.nDefaultButton = 201;

    let mut pressed = 0i32;
    unsafe {
        let _ = TaskDialogIndirect(&cfg, Some(&mut pressed), None, None);
    }

    match pressed {
        201 => UiAction::ResolveConflict(index, ConflictResolution::KeepBoth),
        202 => UiAction::ResolveConflict(index, ConflictResolution::UseLocal),
        203 => UiAction::ResolveConflict(index, ConflictResolution::UseServer),
        _ => UiAction::None,
    }
}

pub fn show_missing_webview2_dialog(hwnd: HWND) {
    let title_w = to_wide("LSS Offline — Требуется WebView2 Runtime");
    let instr_w = to_wide("Не найден Microsoft Edge WebView2 Runtime");
    let body_w = to_wide(
        "Для отображения листа персонажа на старых или урезанных сборках Windows нужен встроенный движок WebView2 (в Windows 11 и актуальной Windows 10 он уже установлен).\n\n\
         Вы можете скачать официальный WebView2 Bootstrapper или положить портативный Fixed Version в папку «WebView2Fixed» рядом с программой.",
    );
    let b1 = to_wide("Скачать WebView2 с сайта Microsoft");
    let b2 = to_wide("Выйти");
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: 301,
            pszButtonText: PCWSTR(b1.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: 302,
            pszButtonText: PCWSTR(b2.as_ptr()),
        },
    ];

    let mut cfg = TASKDIALOGCONFIG::default();
    cfg.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
    cfg.hwndParent = hwnd;
    cfg.dwFlags = TDF_USE_COMMAND_LINKS | TDF_ALLOW_DIALOG_CANCELLATION;
    cfg.pszWindowTitle = PCWSTR(title_w.as_ptr());
    cfg.pszMainInstruction = PCWSTR(instr_w.as_ptr());
    cfg.pszContent = PCWSTR(body_w.as_ptr());
    cfg.cButtons = buttons.len() as u32;
    cfg.pButtons = buttons.as_ptr();
    cfg.nDefaultButton = 301;

    let mut pressed = 0i32;
    unsafe {
        let _ = TaskDialogIndirect(&cfg, Some(&mut pressed), None, None);
    }
    if pressed == 301 {
        open_url_or_path("https://go.microsoft.com/fwlink/p/?LinkId=2124703");
    }
}

pub fn open_folder(path: &str) {
    if std::process::Command::new("explorer.exe")
        .arg(path)
        .spawn()
        .is_err()
    {
        open_url_or_path(path);
    }
}

pub fn open_url_or_path(target: &str) {
    let target_w = to_wide(target);
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(target_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn status_dot_color(state: &UiViewState) -> COLORREF {
    if !state.conflicts.is_empty() || state.prefs.auth_required {
        rgb(0xE0, 0x31, 0x31)
    } else if !state.is_online || state.dirty_characters > 0 {
        rgb(0xF0, 0x8C, 0x00)
    } else if state.snapshot.is_ready {
        rgb(0x2F, 0x9E, 0x44)
    } else {
        rgb(0x86, 0x8E, 0x96)
    }
}

fn status_text(state: &UiViewState) -> String {
    if state.prefs.auth_required {
        format!("Нужен вход ({} в очереди)", state.dirty_characters)
    } else if !state.conflicts.is_empty() {
        format!("Конфликт ({})", state.conflicts.len())
    } else if !state.is_online && state.dirty_characters > 0 {
        format!("Оффлайн • {} изм.", state.dirty_characters)
    } else if !state.is_online {
        format!("Оффлайн • Кэш: {}", state.total_characters)
    } else if state.dirty_characters > 0 {
        format!("Выгрузка: {}", state.dirty_characters)
    } else if state.snapshot.is_ready {
        format!("Готово к оффлайну ({})", state.total_characters)
    } else {
        "Онлайн • Нажмите Синхр.".to_string()
    }
}

fn format_local_ms(ms: i64) -> String {
    let secs = ms / 1000;
    let nanos = ((ms % 1000).max(0) * 1_000_000) as u32;
    let dt: Option<DateTime<Local>> = Local.timestamp_opt(secs, nanos).single();
    dt.map(|d| d.format("%d.%m.%Y %H:%M").to_string())
        .unwrap_or_else(|| "—".to_string())
}

pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pt_in_rect(rc: &RECT, x: i32, y: i32) -> bool {
    rc.right > rc.left && rc.bottom > rc.top && x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

fn create_ui_font(height: i32, bold: bool) -> HFONT {
    unsafe {
        let weight = if bold { 700 } else { 500 };
        let f = CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
            w!("Segoe UI"),
        );
        if f.0.is_null() {
            HFONT(GetStockObject(DEFAULT_GUI_FONT).0)
        } else {
            f
        }
    }
}

fn measure_text_width(hdc: windows::Win32::Graphics::Gdi::HDC, text: &[u16]) -> i32 {
    let mut rc = RECT::default();
    let mut buf = text.to_vec();
    unsafe {
        DrawTextW(hdc, &mut buf, &mut rc, DT_CALCRECT | DT_SINGLELINE);
    }
    (rc.right - rc.left).max(0)
}

fn draw_centered_text(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    text: &[u16],
    rc: &RECT,
    color: COLORREF,
) {
    let mut copy_rc = *rc;
    let mut buf = text.to_vec();
    unsafe {
        SetTextColor(hdc, color);
        DrawTextW(
            hdc,
            &mut buf,
            &mut copy_rc,
            windows::Win32::Graphics::Gdi::DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }
}

fn draw_round_pill(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    rc: &RECT,
    radius: i32,
    fill: COLORREF,
    border: COLORREF,
) {
    unsafe {
        let brush: HBRUSH = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, border);
        let old_b = SelectObject(hdc, HGDIOBJ(brush.0));
        let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, radius, radius);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

fn draw_circle(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    cx: i32,
    cy: i32,
    r: i32,
    fill: COLORREF,
) {
    unsafe {
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, fill);
        let old_b = SelectObject(hdc, HGDIOBJ(brush.0));
        let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = Ellipse(hdc, cx - r, cy - r, cx + r + 1, cy + r + 1);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = DeleteObject(HGDIOBJ(pen.0));
        let _ = NULL_BRUSH;
    }
}

fn draw_line(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    color: COLORREF,
) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 1, color);
        let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = MoveToEx(hdc, x1, y1, None);
        let _ = LineTo(hdc, x2, y2);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

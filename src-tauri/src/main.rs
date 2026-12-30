#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cli_paths;
mod diagnostics;
mod models;
#[cfg(test)]
mod orders;
mod providers;
#[cfg(test)]
mod random_orders;
mod settings;
mod state;
mod theme;
mod tray_icon;
mod win32;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Local, TimeZone};
use serde::Serialize;
use serde_json::{json, Value};
use tauri::image::Image;
use tauri::menu::{CheckMenuItemBuilder, Menu, MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};

use cli_paths::CliKind;
use diagnostics::Log;
use models::{
    now_ms, AppPayload, BarPosition, ServiceId, SyncChoice, TaskbarMetrics, UsageSnapshot,
};
use providers::{ChoiceResult, Places, ShownWatch, Trigger, UsageAggregator};
use settings::{RunState, SettingsError, SettingsStore};
use state::{
    Change, Core, Dialogs, QueryPermit, ServiceSet, ALL_SERVICES, CLAUDE_ONLY, NO_SERVICE,
};
use theme::{SystemLook, TaskbarView};
use tokusa_lib::claude_limits::LimitsFile;
use tokusa_lib::settings_file::{default_settings_path, Settings};
use tray_icon::{
    build_tray_tooltip, palette, render_fixed_icon_rgba, render_tray_icon_rgba, select_tray_bars,
    TrayBar,
};
use win32::{
    apply_auto_launch, ask, clamp_to_rect, classify_run, compute_aligned_bar_bounds,
    configure_overlay_window, ensure_bar_above_taskbar, finalize_menu_dismiss, force_focus_window,
    get_cursor_pos_dip, get_display_nearest_dip_point, get_primary_display_info,
    get_window_rect_dip, is_window_shown, pick_file, prepare_foreground_for_menu, read_run_entry,
    read_run_value, read_system_look, read_taskbar_registry, read_tray_notify_rect, rect_drifted,
    resolve_run, resolve_taskbar_metrics, set_window_bounds_dip, set_window_shown,
    set_window_taskbar_owner, watch_system_look, Rect, RunChoice, RunMatch, TrayRectPx,
};

const POPUP_WIDTH: i32 = 420;
const POPUP_DEFAULT_HEIGHT: i32 = 560;
const BAR_DEFAULT_WIDTH: i32 = 460;
const CLAUDE_FILE_INTERVAL: Duration = Duration::from_secs(5);
const TRAY_ID: &str = "main-tray";
const WEBVIEW_LOW_MEM_ARGS: &str = "--disable-gpu --renderer-process-limit=1";

#[derive(Clone, Copy)]
struct DragSession {
    start_cursor_x: i32,
    start_cursor_y: i32,
    start_win_x: i32,
    start_win_y: i32,
    last_x: i32,
    last_y: i32,
}

struct AppState {
    core: Core,
    taskbar: Mutex<TaskbarMetrics>,
    system: Mutex<SystemLook>,
    tray_rect_px: Mutex<Option<TrayRectPx>>,
    last_bar_size: Mutex<(i32, i32)>,
    popup_height: Mutex<i32>,
    popup_pinned: AtomicBool,
    /// A native window waits for an answer. The popup stays until then.
    asking: AtomicBool,
    is_quitting: AtomicBool,
    last_popup_toggle_ms: AtomicI64,
    last_popup_show_ms: AtomicI64,
    drag_session: Mutex<Option<DragSession>>,
    /// Held while the state is read and sent, so that an older state never arrives last.
    sending: Mutex<()>,
}

impl AppState {
    fn new() -> Self {
        let store = SettingsStore::load(default_settings_path(), read_run_entry());
        let display = get_primary_display_info(1.0);
        let reg = read_taskbar_registry();
        let taskbar = resolve_taskbar_metrics(&display, &reg);
        let tray_rect = read_tray_notify_rect();
        let bar_h = taskbar.bar_height;
        let places = Arc::new(Places::system());
        let claude = LimitsFile::system();
        let aggregator = UsageAggregator::new(places.clone(), claude.clone());
        let aggregator = aggregator.with_log(Log::system());

        Self {
            core: Core::new(store, aggregator, places, claude),
            taskbar: Mutex::new(taskbar),
            system: Mutex::new(SystemLook::new(read_system_look())),
            tray_rect_px: Mutex::new(tray_rect),
            last_bar_size: Mutex::new((BAR_DEFAULT_WIDTH, bar_h)),
            popup_height: Mutex::new(POPUP_DEFAULT_HEIGHT),
            popup_pinned: AtomicBool::new(false),
            asking: AtomicBool::new(false),
            is_quitting: AtomicBool::new(false),
            last_popup_toggle_ms: AtomicI64::new(0),
            last_popup_show_ms: AtomicI64::new(0),
            drag_session: Mutex::new(None),
            sending: Mutex::new(()),
        }
    }

    fn payload(&self) -> AppPayload {
        let (snapshot, settings) = self.core.state();
        let looks = self.system.lock().unwrap().looks(&settings.settings);
        AppPayload {
            snapshot,
            settings,
            taskbar: TaskbarView {
                metrics: self.taskbar.lock().unwrap().clone(),
                looks,
            },
        }
    }
}

fn hwnd_of(win: &WebviewWindow) -> Option<isize> {
    #[cfg(windows)]
    {
        win.hwnd().ok().map(|h| h.0 as isize)
    }
    #[cfg(not(windows))]
    {
        let _ = win;
        None
    }
}

fn scale_of(win: &WebviewWindow) -> f64 {
    win.scale_factor().unwrap_or(1.0).max(0.5)
}

/// Shows or hides a window, always on the main thread. The library does nothing if it believes that
/// the window is like that already, but it does not hear of everything that is done to a window.
/// So what Windows says counts.
fn set_shown(window: &WebviewWindow, shown: bool) {
    let target = window.clone();
    let _ = window.run_on_main_thread(move || {
        let _ = match shown {
            true => target.show(),
            false => target.hide(),
        };
        if let Some(hwnd) = hwnd_of(&target) {
            set_window_shown(hwnd, shown);
        }
    });
}

/// The only place that shows or hides the mini-bar: on the main thread and as the settings say at
/// that moment. Any other thread may have read them long ago, because it waits for the main thread
/// for as long as a menu is open.
fn update_bar_visibility(app: &AppHandle) {
    let bar_app = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(bar) = bar_app.get_webview_window("bar") else {
            return;
        };
        let Some(hwnd) = hwnd_of(&bar) else {
            return;
        };
        let wanted = bar_app.state::<AppState>().core.settings().bar_visible;
        if !wanted {
            set_shown(&bar, false);
        } else if !is_window_shown(hwnd) {
            apply_bar_position(&bar_app, None, None);
            set_shown(&bar, true);
            configure_overlay_window(hwnd, true);
            sync_bar_ownership(&bar_app);
        }
    });
}

fn sync_bar_ownership(app: &AppHandle) {
    if let Some(bar) = app.get_webview_window("bar") {
        if let Some(hwnd) = hwnd_of(&bar) {
            set_window_taskbar_owner(hwnd, true);
        }
    }
}

fn compute_expected_bar_rect(
    app: &AppHandle,
    bar: &WebviewWindow,
    width_opt: Option<i32>,
    height_opt: Option<i32>,
    update_saved_size: bool,
) -> (Rect, f64) {
    let state = app.state::<AppState>();
    let settings = state.core.settings();
    let taskbar = state.taskbar.lock().unwrap().clone();
    let tray_rect = *state.tray_rect_px.lock().unwrap();
    let scale = scale_of(bar);
    let display = get_primary_display_info(scale);

    let (w, h) = {
        let mut sz = state.last_bar_size.lock().unwrap();
        let w = width_opt.unwrap_or(sz.0).clamp(120, 920);
        let h = height_opt.unwrap_or(taskbar.bar_height).max(24);
        if update_saved_size {
            *sz = (w, h);
        }
        (w, h)
    };

    let (x, y) = if let Some(pos) = settings.bar_position {
        let target_disp =
            get_display_nearest_dip_point(pos.x + w / 2, pos.y + h / 2, display.scale_factor);
        clamp_to_rect(pos.x, pos.y, w, h, target_disp.bounds)
    } else {
        let rect = compute_aligned_bar_bounds(&display, w, h, &settings.bar_align, tray_rect);
        (rect.x, rect.y)
    };

    (
        Rect {
            x,
            y,
            width: w,
            height: h,
        },
        display.scale_factor,
    )
}

fn apply_bar_position(app: &AppHandle, width_opt: Option<i32>, height_opt: Option<i32>) {
    let Some(bar) = app.get_webview_window("bar") else {
        return;
    };
    let Some(hwnd) = hwnd_of(&bar) else {
        return;
    };
    let (rect, scale) = compute_expected_bar_rect(app, &bar, width_opt, height_opt, true);
    set_window_bounds_dip(hwnd, rect.x, rect.y, rect.width, rect.height, scale, true);
}

fn heal_bar_position_if_drifted(app: &AppHandle) {
    let state = app.state::<AppState>();
    if !state.core.settings().bar_visible {
        return;
    }
    if state.drag_session.lock().unwrap().is_some() {
        return;
    }
    let Some(bar) = app.get_webview_window("bar") else {
        return;
    };
    let Some(hwnd) = hwnd_of(&bar) else {
        return;
    };
    let (expected, scale) = compute_expected_bar_rect(app, &bar, None, None, false);
    let drifted = match get_window_rect_dip(hwnd, scale) {
        Some(actual) => rect_drifted(actual, expected, 2),
        None => true,
    };
    if drifted {
        set_window_bounds_dip(
            hwnd,
            expected.x,
            expected.y,
            expected.width,
            expected.height,
            scale,
            true,
        );
    }
}

/// The whole popup has to be on the screen. What does not fit scrolls in it.
fn popup_height(wanted: i32, work_area: i32) -> i32 {
    wanted.min(work_area - 16).max(120)
}

fn position_popup_window(app: &AppHandle, target_height_opt: Option<i32>) {
    let Some(popup) = app.get_webview_window("popup") else {
        return;
    };
    let Some(popup_hwnd) = hwnd_of(&popup) else {
        return;
    };
    let state = app.state::<AppState>();
    let wanted = {
        let mut wanted = state.popup_height.lock().unwrap();
        if let Some(height) = target_height_opt {
            *wanted = height.clamp(180, 760);
        }
        *wanted
    };

    let scale = scale_of(&popup);
    let primary = get_primary_display_info(scale);
    let eff_scale = primary.scale_factor;

    let bar = app
        .get_webview_window("bar")
        .filter(|bar| bar.is_visible().unwrap_or(false))
        .and_then(|bar| get_window_rect_dip(hwnd_of(&bar)?, eff_scale))
        .map(|bar| {
            let bar_h = state.last_bar_size.lock().unwrap().1.max(24);
            let (cx, cy) = (bar.x + bar.width / 2, bar.y + bar_h / 2);
            (bar, bar_h, get_display_nearest_dip_point(cx, cy, eff_scale))
        });
    let wa = bar.map_or(primary, |(_, _, display)| display).work_area;
    let height = popup_height(wanted, wa.height);
    let (anchor_x, anchor_y) = match bar {
        Some((bar, bar_h, _)) => {
            let on_the_left = bar.x + bar.width / 2 < wa.x + wa.width / 2;
            let x = if on_the_left {
                bar.x
            } else {
                bar.x + bar.width - POPUP_WIDTH
            };
            let above = bar.y - height - 8;
            let y = if above < wa.y + 8 {
                bar.y + bar_h + 8
            } else {
                above
            };
            (x, y)
        }
        None => (
            wa.x + wa.width - POPUP_WIDTH - 12,
            wa.y + wa.height - height - 12,
        ),
    };

    let x = anchor_x.clamp(wa.x + 8, (wa.x + wa.width - POPUP_WIDTH - 8).max(wa.x + 8));
    let y = anchor_y.clamp(wa.y + 8, (wa.y + wa.height - height - 8).max(wa.y + 8));

    set_window_bounds_dip(popup_hwnd, x, y, POPUP_WIDTH, height, eff_scale, true);
}

fn ensure_popup_window(app: &AppHandle) -> Option<WebviewWindow> {
    if let Some(existing) = app.get_webview_window("popup") {
        return Some(existing);
    }
    let popup_win = WebviewWindowBuilder::new(app, "popup", WebviewUrl::App("popup.html".into()))
        .title("")
        .inner_size(POPUP_WIDTH as f64, POPUP_DEFAULT_HEIGHT as f64)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .resizable(false)
        .minimizable(false)
        .maximizable(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .visible(false)
        .additional_browser_args(WEBVIEW_LOW_MEM_ARGS)
        .build()
        .ok()?;

    if let Some(hwnd) = hwnd_of(&popup_win) {
        configure_overlay_window(hwnd, false);
    }
    position_popup_window(app, Some(POPUP_DEFAULT_HEIGHT));

    let popup_handle = app.clone();
    popup_win.on_window_event(move |event| match event {
        WindowEvent::Focused(false) => {
            let app_c = popup_handle.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(140)).await;
                let st = app_c.state::<AppState>();
                if st.popup_pinned.load(Ordering::Relaxed) || st.asking.load(Ordering::Relaxed) {
                    return;
                }
                // Ignore spurious blur right after initial creation/show
                let since_show = now_ms() - st.last_popup_show_ms.load(Ordering::Relaxed);
                if since_show < 380 {
                    return;
                }
                if let Some(p) = app_c.get_webview_window("popup") {
                    if !p.is_focused().unwrap_or(false) {
                        set_shown(&p, false);
                    }
                }
            });
        }
        WindowEvent::CloseRequested { api, .. } => {
            let st = popup_handle.state::<AppState>();
            if !st.is_quitting.load(Ordering::Relaxed) {
                api.prevent_close();
                if let Some(p) = popup_handle.get_webview_window("popup") {
                    set_shown(&p, false);
                }
            }
        }
        _ => {}
    });

    Some(popup_win)
}

/// Must NEVER run directly on the main Win32 UI thread when creating a new WebviewWindow
/// (WebView2 deadlocks if built inside a sync command/tray callback). Always call from an async task.
fn toggle_popup_worker(app: &AppHandle) {
    let state = app.state::<AppState>();
    if state.asking.load(Ordering::Relaxed) {
        return;
    }
    let now = now_ms();
    let prev = state.last_popup_toggle_ms.load(Ordering::Relaxed);
    if now - prev < 180 {
        return;
    }
    state.last_popup_toggle_ms.store(now, Ordering::Relaxed);

    let Some(popup) = ensure_popup_window(app) else {
        return;
    };
    if popup.is_visible().unwrap_or(false) {
        set_shown(&popup, false);
    } else {
        state.last_popup_show_ms.store(now_ms(), Ordering::Relaxed);
        position_popup_window(app, None);
        let _ = popup.show();
        if let Some(hwnd) = hwnd_of(&popup) {
            configure_overlay_window(hwnd, false);
            force_focus_window(hwnd);
        }
        let _ = popup.set_focus();
        broadcast_state(app);
    }
}

fn spawn_toggle_popup(app: &AppHandle) {
    let app_c = app.clone();
    tauri::async_runtime::spawn(async move {
        toggle_popup_worker(&app_c);
    });
}

fn build_context_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let state = app.state::<AppState>();
    let (snapshot, view) = state.core.state();
    let settings = &view.settings;
    let popup_visible = app
        .get_webview_window("popup")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);

    let toggle_label = if popup_visible {
        "상세 대시보드 닫기"
    } else {
        "상세 대시보드 열기"
    };
    let mode_label = if settings.display_mode == "used" {
        "표시 기준: 사용량(%) → 잔여량으로 전환"
    } else {
        "표시 기준: 잔여량(%) → 사용량으로 전환"
    };

    let item_toggle = MenuItemBuilder::with_id("toggle_popup", toggle_label).build(app)?;
    let sync = state.core.aggregator.sync_choice();
    let connected = settings.enabled_services.flags().contains(&true);
    let is_late = snapshot.services.values().any(tray_icon::is_late);
    let label = sync_label(sync, connected, is_late);
    let item_refresh = MenuItemBuilder::with_id("refresh_now", label)
        .enabled(sync == Some(SyncChoice::Possible))
        .build(app)?;
    let item_visible = CheckMenuItemBuilder::with_id("bar_visible", "작업 표시줄 미니바 표시")
        .checked(settings.bar_visible)
        .build(app)?;
    let item_locked = CheckMenuItemBuilder::with_id("bar_locked", "미니바 위치 잠금")
        .checked(settings.bar_locked)
        .build(app)?;
    let item_compact = CheckMenuItemBuilder::with_id("bar_compact", "컴팩트 미니바")
        .checked(settings.bar_compact)
        .build(app)?;
    let item_progress =
        CheckMenuItemBuilder::with_id("bar_show_progress", "하단 프로그레스 바 표시")
            .checked(settings.bar_show_progress)
            .build(app)?;
    let item_left = MenuItemBuilder::with_id("align_left", "좌측 정렬").build(app)?;
    let item_right = MenuItemBuilder::with_id("align_right", "우측 정렬").build(app)?;
    let item_mode = MenuItemBuilder::with_id("toggle_display_mode", mode_label).build(app)?;
    let autolaunch_label = match view.runtime.run_state {
        RunState::On | RunState::Off => "Windows 시작 시 자동 실행",
        RunState::Conflict => "Windows 시작 시 자동 실행 (등록 확인 필요)",
        RunState::Unknown => "Windows 시작 시 자동 실행 (상태 확인 불가)",
    };
    let item_autolaunch = CheckMenuItemBuilder::with_id("auto_launch", autolaunch_label)
        .checked(settings.auto_launch)
        .build(app)?;
    let item_quit = MenuItemBuilder::with_id("quit", "종료").build(app)?;

    MenuBuilder::new(app)
        .items(&[&item_toggle, &item_refresh])
        .separator()
        .items(&[
            &item_visible,
            &item_locked,
            &item_compact,
            &item_progress,
            &item_left,
            &item_right,
        ])
        .separator()
        .items(&[&item_mode, &item_autolaunch])
        .separator()
        .item(&item_quit)
        .build()
}

/// The menu is made long before it is opened, so it names a time and not a number of seconds.
/// `is_late` is about the services that are shown.
fn sync_label(sync: Option<SyncChoice>, connected: bool, is_late: bool) -> String {
    match sync {
        Some(SyncChoice::Possible) => "지금 동기화".to_string(),
        Some(SyncChoice::Running) => "지금 동기화 (동기화 중…)".to_string(),
        Some(SyncChoice::WaitUntil(until)) => {
            format!("지금 동기화 ({} 이후 가능)", clock_time(until))
        }
        None if is_late => "지금 동기화 (동기화 중…)".to_string(),
        None if connected => "지금 동기화 (설정에서 연결을 확인하세요)".to_string(),
        None => "지금 동기화 (연결 안 됨)".to_string(),
    }
}

/// Rounded up to a whole second, so that it is never too early.
fn clock_time(at_ms: i64) -> String {
    let time = Local
        .timestamp_millis_opt(at_ms.saturating_add(999))
        .single();
    time.map_or_else(|| "—".to_string(), |t| t.format("%H:%M:%S").to_string())
}

/// Without any service to show it is the icon of the app itself.
fn tray_image(bars: &[TrayBar], system: &SystemLook, settings: &Settings) -> Image<'static> {
    let size = system.now().tray_size;
    let rgba = if bars.is_empty() {
        render_fixed_icon_rgba(size)
    } else {
        let colors = palette(system.looks(settings).tray_theme, system.now());
        render_tray_icon_rgba(bars, &colors, size)
    };
    Image::new_owned(rgba, size, size)
}

/// Reads again what Windows says about colors and scaling. Queries and saves nothing.
fn look_again(app: &AppHandle) {
    let state = app.state::<AppState>();
    let changed = state.system.lock().unwrap().update(read_system_look());
    if changed {
        heal_bar_position_if_drifted(app);
        broadcast_state(app);
    }
}

fn update_tray_visuals(app: &AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let state = app.state::<AppState>();
    let (snapshot, view) = state.core.state();

    // The picture and the words are of the same moment.
    let now = now_ms();
    let bars = select_tray_bars(&view.settings, &snapshot, now);
    let image = tray_image(&bars, &state.system.lock().unwrap(), &view.settings);
    let _ = tray.set_icon(Some(image));
    let _ = tray.set_tooltip(Some(build_tray_tooltip(&bars, &snapshot, &view, now)));
    if let Ok(menu) = build_context_menu(app) {
        let _ = tray.set_menu(Some(menu));
    }
}

fn broadcast_state(app: &AppHandle) {
    let state = app.state::<AppState>();
    {
        let _sending = state.sending.lock().unwrap();
        let _ = app.emit("state:update", state.payload());
    }
    // Always on the main thread and with the state of that moment, so that an older one is never
    // drawn last. Only the state is read there; no lock is held while it runs.
    let tray_app = app.clone();
    let _ = app.run_on_main_thread(move || update_tray_visuals(&tray_app));
}

/// Whatever leads to a query: the start, the schedule, a sync by the user, or an automatic refresh
/// that was turned on. A new connection brings its own permits.
async fn refresh(app: &AppHandle, trigger: Trigger, targets: ServiceSet) {
    let plan = app.state::<AppState>().core.prepare_query(trigger, targets);
    show_change(app, plan.change);
    query(app, plan.permits).await;
}

async fn query(app: &AppHandle, permits: Vec<QueryPermit>) {
    app.state::<AppState>().core.aggregator.run(permits).await;
    broadcast_state(app);
}

/// Every change of the settings ends here, also one that was only found in the file. `Core` has
/// already cancelled and hidden what is no longer allowed; this makes it visible everywhere.
fn show_change(app: &AppHandle, change: Change) {
    let begins = change.begins();
    let Change {
        before,
        after,
        permits,
        ..
    } = change;
    let look = |settings: &Settings| (settings.theme, settings.transparent_mini_bar);
    let new_look = look(&before) != look(&after);
    update_bar_visibility(app);
    if (&before.bar_position, &before.bar_align) != (&after.bar_position, &after.bar_align) {
        apply_bar_position(app, None, None);
    }
    if new_look {
        look_again(app);
    }
    broadcast_state(app);
    // Connecting a service asks it once, now or never.
    if !permits.is_empty() {
        let app = app.clone();
        tauri::async_runtime::spawn(async move { query(&app, permits).await });
    }
    // Turning on an automatic refresh asks once, as soon as it may.
    if begins != NO_SERVICE {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            refresh(&app, Trigger::SettingsChange, begins).await;
        });
    }
}

fn update_settings_and_apply(app: &AppHandle, patch: &Value) {
    let state = app.state::<AppState>();
    show_change(
        app,
        state.core.update(patch, apply_auto_launch, read_run_entry),
    );
}

fn align_bar_impl(app: &AppHandle, align: &str) -> AppPayload {
    let normalized = if align == "left" { "left" } else { "right" };
    if normalized == "right" {
        let state = app.state::<AppState>();
        if let Some(rect) = read_tray_notify_rect() {
            *state.tray_rect_px.lock().unwrap() = Some(rect);
        }
    }
    update_settings_and_apply(app, &json!({ "barAlign": normalized, "barPosition": null }));
    apply_bar_position(app, None, None);
    app.state::<AppState>().payload()
}

fn handle_menu_action(app: &AppHandle, id: &str) {
    if id == "quit" {
        // Before anything that could wait for a change of the settings.
        return quit_app(app.clone());
    }
    let state = app.state::<AppState>();
    let cur = state.core.settings();
    match id {
        "toggle_popup" => spawn_toggle_popup(app),
        "refresh_now" => {
            let app_clone = app.clone();
            tauri::async_runtime::spawn(async move {
                refresh(&app_clone, Trigger::Manual, ALL_SERVICES).await
            });
        }
        "bar_visible" => {
            update_settings_and_apply(app, &json!({ "barVisible": !cur.bar_visible }));
        }
        "bar_locked" => {
            update_settings_and_apply(app, &json!({ "barLocked": !cur.bar_locked }));
        }
        "bar_compact" => {
            update_settings_and_apply(app, &json!({ "barCompact": !cur.bar_compact }));
        }
        "bar_show_progress" => {
            update_settings_and_apply(app, &json!({ "barShowProgress": !cur.bar_show_progress }));
        }
        "align_left" => {
            align_bar_impl(app, "left");
        }
        "align_right" => {
            align_bar_impl(app, "right");
        }
        "toggle_display_mode" => {
            let next_mode = if cur.display_mode == "used" {
                "remaining"
            } else {
                "used"
            };
            update_settings_and_apply(app, &json!({ "displayMode": next_mode }));
        }
        "auto_launch" => {
            update_settings_and_apply(app, &json!({ "autoLaunch": !cur.auto_launch }));
        }
        _ => {}
    }
}

// --- IPC Commands ---

#[tauri::command]
fn get_state(state: tauri::State<'_, AppState>) -> AppPayload {
    state.payload()
}

#[tauri::command]
async fn refresh_usage(app: AppHandle) -> AppPayload {
    let core = &app.state::<AppState>().core;
    let plan = core.prepare_query(Trigger::Manual, ALL_SERVICES);
    show_change(&app, plan.change);
    let asking = app.clone();
    let ask = |permits| async move { query(&asking, permits).await };
    core.aggregator.ask_or_late(plan.permits, ask).await;
    app.state::<AppState>().payload()
}

#[tauri::command]
fn update_settings(app: AppHandle, patch: Value) -> AppPayload {
    update_settings_and_apply(&app, &patch);
    app.state::<AppState>().payload()
}

/// Native windows on top of the popup, one at a time. Paths are shown and picked only here; they
/// stay in the backend.
struct Asking {
    app: AppHandle,
    owner: Option<isize>,
}

impl Asking {
    fn begin(app: &AppHandle) -> Option<Self> {
        if app.state::<AppState>().asking.swap(true, Ordering::Relaxed) {
            return None;
        }
        let popup = app.get_webview_window("popup");
        let popup = popup.filter(|popup| popup.is_visible().unwrap_or(false));
        Some(Self {
            app: app.clone(),
            owner: popup.and_then(|popup| hwnd_of(&popup)),
        })
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        // This would also show it again if it has been closed meanwhile.
        if let Some(popup) = self.owner.filter(|&popup| is_window_shown(popup)) {
            force_focus_window(popup);
        }
        let state = self.app.state::<AppState>();
        state.last_popup_show_ms.store(now_ms(), Ordering::Relaxed);
        state.asking.store(false, Ordering::Relaxed);
    }
}

impl Dialogs for Asking {
    fn agrees_to_replace(&self) -> bool {
        let text = "새 위치를 저장하면 기존 파일 전체를 교체합니다. Claude CLI, Codex와 Antigravity의 위치를 각각 다시 지정해야 합니다. 실행 파일과 로그인 정보는 변경하지 않습니다.";
        let title = "저장된 설치 위치 파일을 읽을 수 없습니다.";
        ask(self.owner, title, text, &["교체하고 위치 다시 지정"]).is_some()
    }

    fn pick(&self, kind: CliKind, searched: bool) -> Option<PathBuf> {
        if searched {
            let text = format!("설치된 {}을(를) 직접 선택할 수 있습니다.", kind.exe_name());
            ask(self.owner, "도구를 찾을 수 없습니다", &text, &["파일 선택"])?;
        }
        pick_file(self.owner, kind.exe_name())
    }

    fn show(&self, change: Change) {
        show_change(&self.app, change);
    }
}

/// Runs `work` where it may wait for the user. The default if another question is still open.
async fn asking<T: Default + Send + 'static>(
    app: AppHandle,
    work: impl FnOnce(&Core, &Asking) -> T + Send + 'static,
) -> T {
    let work = move || {
        let asking = Asking::begin(&app)?;
        Some(work(&app.state::<AppState>().core, &asking))
    };
    let done = tauri::async_runtime::spawn_blocking(work).await;
    done.ok().flatten().unwrap_or_default()
}

/// Connects one service. `pick` lets the user point at the program at once.
#[tauri::command]
async fn connect_service(app: AppHandle, service: ServiceId, pick: bool) -> ChoiceResult {
    asking(app, move |core, user| {
        core.connect_asking(service, pick, user, read_run_entry)
    })
    .await
}

/// Another location for a connected CLI, searched for again or picked. That alone asks nothing.
#[tauri::command]
async fn relocate_cli(app: AppHandle, kind: CliKind, pick: bool) -> ChoiceResult {
    asking(app, move |core, user| {
        core.relocate_asking(kind, pick, user, read_run_entry)
    })
    .await
}

/// What became of the question about a startup entry that is not that of this copy.
#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
enum RunAnswer {
    Settled,
    #[default]
    Cancelled,
    /// Nothing that tokusa could have written. It is never changed.
    NotOurs,
    /// Somebody changed it while the user was deciding.
    ChangedMeanwhile,
    Failed,
}

#[tauri::command]
async fn check_run_entry(app: AppHandle) -> RunAnswer {
    asking(app, |core, user| {
        let found = read_run_value();
        let (value, current) = match &found {
            Ok((value, current)) => (Ok(value.as_ref()), current.as_str()),
            Err(error) => (Err(*error), ""),
        };
        let before = match classify_run(value, current) {
            RunMatch::Moved(before) => before,
            RunMatch::Other => return RunAnswer::NotOurs,
            RunMatch::Unreadable => return RunAnswer::Failed,
            RunMatch::Own | RunMatch::Absent => {
                user.show(core.note_run(Ok(()), read_run_entry));
                return RunAnswer::Settled;
            }
        };
        let text = format!(
            "기존 등록: {before}\n현재 위치: {}",
            current.trim_matches('"')
        );
        let title = "자동 실행이 다른 위치의 tokusa.exe로 등록되어 있습니다.";
        let answer = ask(
            user.owner,
            title,
            &text,
            &["현재 위치로 변경", "자동 실행 해제"],
        );
        let (Some(answer), Ok(Some(seen))) = (answer, value) else {
            return RunAnswer::Cancelled;
        };
        let choice = [RunChoice::MoveHere, RunChoice::Remove][answer];
        let changed = resolve_run(seen, choice);
        user.show(core.note_run(changed, read_run_entry));
        match changed {
            Ok(()) => RunAnswer::Settled,
            Err(SettingsError::RunConflict) => RunAnswer::ChangedMeanwhile,
            Err(_) => RunAnswer::Failed,
        }
    })
    .await
}

#[tauri::command]
async fn toggle_popup(app: AppHandle) {
    toggle_popup_worker(&app);
}

#[tauri::command]
fn hide_popup(app: AppHandle) {
    if let Some(popup) = app.get_webview_window("popup") {
        set_shown(&popup, false);
    }
}

#[tauri::command]
fn set_popup_pinned(app: AppHandle, pinned: bool) {
    app.state::<AppState>()
        .popup_pinned
        .store(pinned, Ordering::Relaxed);
}

#[tauri::command]
fn resize_popup(app: AppHandle, height: f64) {
    let clamped = (height.round() as i32).clamp(180, 760);
    let state = app.state::<AppState>();
    let cur = *state.popup_height.lock().unwrap();
    if (cur - clamped).abs() > 1 {
        position_popup_window(&app, Some(clamped));
    }
}

#[tauri::command]
fn resize_bar(app: AppHandle, width: f64, _height: f64) {
    let state = app.state::<AppState>();
    let w = (width.round() as i32).clamp(120, 920);
    let h = state.taskbar.lock().unwrap().bar_height.max(24);
    let (prev_w, prev_h) = *state.last_bar_size.lock().unwrap();
    if (prev_w - w).abs() > 1 || prev_h != h {
        apply_bar_position(&app, Some(w), Some(h));
    }
}

#[tauri::command]
fn start_bar_drag(app: AppHandle) {
    let state = app.state::<AppState>();
    if state.core.settings().bar_locked {
        return;
    }
    let Some(bar) = app.get_webview_window("bar") else {
        return;
    };
    let Some(hwnd) = hwnd_of(&bar) else {
        return;
    };
    let scale = get_primary_display_info(scale_of(&bar)).scale_factor;
    if let (Some((cx, cy)), Some(rect)) =
        (get_cursor_pos_dip(scale), get_window_rect_dip(hwnd, scale))
    {
        *state.drag_session.lock().unwrap() = Some(DragSession {
            start_cursor_x: cx,
            start_cursor_y: cy,
            start_win_x: rect.x,
            start_win_y: rect.y,
            last_x: rect.x,
            last_y: rect.y,
        });
    }
}

#[tauri::command]
fn update_bar_drag(app: AppHandle) {
    let state = app.state::<AppState>();
    if state.core.settings().bar_locked {
        *state.drag_session.lock().unwrap() = None;
        return;
    }
    let Some(bar) = app.get_webview_window("bar") else {
        return;
    };
    let Some(hwnd) = hwnd_of(&bar) else {
        return;
    };
    let scale = get_primary_display_info(scale_of(&bar)).scale_factor;
    let Some((cx, cy)) = get_cursor_pos_dip(scale) else {
        return;
    };
    let (w, h) = *state.last_bar_size.lock().unwrap();

    let mut guard = state.drag_session.lock().unwrap();
    let Some(session) = guard.as_mut() else {
        return;
    };
    let target_x = session.start_win_x + (cx - session.start_cursor_x);
    let target_y = session.start_win_y + (cy - session.start_cursor_y);
    let disp = get_display_nearest_dip_point(target_x + w / 2, target_y + h / 2, scale);
    let (clamped_x, clamped_y) = clamp_to_rect(target_x, target_y, w, h, disp.bounds);

    if clamped_x != session.last_x || clamped_y != session.last_y {
        session.last_x = clamped_x;
        session.last_y = clamped_y;
        set_window_bounds_dip(hwnd, clamped_x, clamped_y, w, h, scale, true);
    }
}

fn save_bar_position(app: &AppHandle, pos: BarPosition) {
    let wanted = Some(pos.clone());
    let change = app.state::<AppState>().core.move_bar(pos, read_run_entry);
    let saved = change.after.bar_position == wanted;
    show_change(app, change);
    if !saved {
        apply_bar_position(app, None, None);
    }
}

#[tauri::command]
fn end_bar_drag(app: AppHandle) {
    let state = app.state::<AppState>();
    let session = state.drag_session.lock().unwrap().take();
    if let Some(s) = session {
        save_bar_position(
            &app,
            BarPosition {
                x: s.last_x,
                y: s.last_y,
            },
        );
    }
}

#[tauri::command]
fn move_bar_by(app: AppHandle, dx: f64, dy: f64) {
    let state = app.state::<AppState>();
    if state.core.settings().bar_locked {
        return;
    }
    let Some(bar) = app.get_webview_window("bar") else {
        return;
    };
    let Some(hwnd) = hwnd_of(&bar) else {
        return;
    };
    let scale = get_primary_display_info(scale_of(&bar)).scale_factor;
    let Some(rect) = get_window_rect_dip(hwnd, scale) else {
        return;
    };
    let (w, h) = *state.last_bar_size.lock().unwrap();
    let nx = rect.x + dx.round() as i32;
    let ny = rect.y + dy.round() as i32;
    let disp = get_display_nearest_dip_point(nx + w / 2, ny + h / 2, scale);
    let (cx, cy) = clamp_to_rect(nx, ny, w, h, disp.bounds);
    set_window_bounds_dip(hwnd, cx, cy, w, h, scale, true);
    save_bar_position(&app, BarPosition { x: cx, y: cy });
}

#[tauri::command]
fn align_bar(app: AppHandle, align: String) -> AppPayload {
    align_bar_impl(&app, &align)
}

#[tauri::command]
fn reset_bar_position(app: AppHandle) -> AppPayload {
    let align = app.state::<AppState>().core.settings().bar_align;
    align_bar_impl(&app, &align)
}

#[tauri::command]
async fn open_bar_context_menu(app: AppHandle) {
    // bar is non-focusable (WS_EX_NOACTIVATE), so using popup's focusable HWND as menu owner
    // with SetForegroundWindow + PostMessage(WM_NULL) guarantees clean dismissal on outside click.
    let Some(popup) = ensure_popup_window(&app) else {
        return;
    };
    let Ok(menu) = build_context_menu(&app) else {
        return;
    };
    if let Some(hwnd) = hwnd_of(&popup) {
        prepare_foreground_for_menu(hwnd);
        let _ = popup.popup_menu(&menu);
        finalize_menu_dismiss(hwnd);
    }
    // Clear hover state on the mini-bar after native context menu closes (prevents stuck hover highlight)
    if let Some(bar) = app.get_webview_window("bar") {
        let _ = bar.eval("document.getElementById('bar-pill')?.classList.remove('is-hovered')");
    }
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    let state = app.state::<AppState>();
    state.is_quitting.store(true, Ordering::Relaxed);
    state.core.aggregator.quit();
    app.exit(0);
}

fn main() {
    let state = AppState::new();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            spawn_toggle_popup(app);
        }))
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            get_state,
            refresh_usage,
            update_settings,
            connect_service,
            relocate_cli,
            check_run_entry,
            toggle_popup,
            hide_popup,
            set_popup_pinned,
            resize_popup,
            resize_bar,
            start_bar_drag,
            update_bar_drag,
            end_bar_drag,
            move_bar_by,
            align_bar,
            reset_bar_position,
            open_bar_context_menu,
            quit_app,
        ])
        .setup(|app| {
            let app_handle = app.handle().clone();

            // 1. Build System Tray
            let initial_settings = app.state::<AppState>().core.settings();
            let bars = select_tray_bars(&initial_settings, &UsageSnapshot::default(), now_ms());
            let menu = build_context_menu(&app_handle)?;
            let image = {
                let state = app.state::<AppState>();
                let system = state.system.lock().unwrap();
                tray_image(&bars, &system, &initial_settings)
            };
            TrayIconBuilder::with_id(TRAY_ID)
                .icon(image)
                .tooltip("tokusa — 불러오는 중...")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        spawn_toggle_popup(tray.app_handle());
                    }
                })
                .build(app)?;

            // Handle context menu actions invoked via menu.popup(...)
            app.on_menu_event(|app, event| {
                handle_menu_action(app, event.id().as_ref());
            });

            // 2. Create Taskbar Mini-Bar Window (transparent, frameless, non-focusable)
            let init_h = app.state::<AppState>().taskbar.lock().unwrap().bar_height as f64;
            let bar_win = WebviewWindowBuilder::new(app, "bar", WebviewUrl::App("bar.html".into()))
                .title("")
                .inner_size(BAR_DEFAULT_WIDTH as f64, init_h)
                .decorations(false)
                .transparent(true)
                .shadow(false)
                .resizable(false)
                .minimizable(false)
                .maximizable(false)
                .skip_taskbar(true)
                .always_on_top(true)
                .focusable(false)
                .visible(false)
                .additional_browser_args(WEBVIEW_LOW_MEM_ARGS)
                .build()?;

            if let Some(hwnd) = hwnd_of(&bar_win) {
                configure_overlay_window(hwnd, true);
            }
            apply_bar_position(&app_handle, Some(BAR_DEFAULT_WIDTH), None);
            update_bar_visibility(&app_handle);

            // Popup window is created lazily on first open to minimize idle RAM usage.

            // 3. Background: Initial fetch + periodic usage refresh
            let changed_app = app_handle.clone();
            app.state::<AppState>().core.aggregator.on_change(move || {
                changed_app.state::<AppState>().core.settle();
                broadcast_state(&changed_app);
            });
            let first_app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                refresh(&first_app, Trigger::Scheduled, ALL_SERVICES).await;
            });
            // Does not wait for that: what one service shows gets old while another one is slow.
            let refresh_app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                let mut watch = ShownWatch::default();
                loop {
                    let next = refresh_app.state::<AppState>().core.aggregator.next_look();
                    tokio::time::sleep(next).await;
                    let aggregator = &refresh_app.state::<AppState>().core.aggregator;
                    aggregator.look_at_runs();
                    if aggregator.is_due() {
                        // A slow service must not delay the others.
                        let app = refresh_app.clone();
                        tauri::async_runtime::spawn(async move {
                            refresh(&app, Trigger::Scheduled, ALL_SERVICES).await;
                        });
                    }
                    // A value that gets old or expires, or a wait that ends, is seen at once and
                    // everywhere.
                    if watch.has_changed(aggregator.shown()) {
                        broadcast_state(&refresh_app);
                    }
                    aggregator.tell_late();
                }
            });

            // Claude Code writes the limits to a small file on its own. Looking there is not a request.
            let claude_app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(CLAUDE_FILE_INTERVAL).await;
                    // Not even this small file is read before the settings have been looked at,
                    // and they are looked at even if Claude seems to be off.
                    let core = &claude_app.state::<AppState>().core;
                    let plan = core.prepare_query(Trigger::Poll, CLAUDE_ONLY);
                    if plan.noticed {
                        show_change(&claude_app, plan.change);
                    }
                    core.aggregator.run(plan.permits).await;
                }
            });

            // 4. Background: Lightweight Z-order & visibility self-heal (300ms, no-op in steady state)
            let z_app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let expected_visible = z_app.state::<AppState>().core.settings().bar_visible;
                    if let Some(bar) = z_app.get_webview_window("bar") {
                        if let Some(bar_hwnd) = hwnd_of(&bar) {
                            let popup_hwnd =
                                z_app.get_webview_window("popup").and_then(|p| hwnd_of(&p));
                            // What was read above may be outdated by now, so nothing is shown here.
                            if ensure_bar_above_taskbar(bar_hwnd, popup_hwnd, expected_visible) {
                                update_bar_visibility(&z_app);
                            }
                        }
                    }
                }
            });

            let look_app = app_handle.clone();
            watch_system_look(move || look_again(&look_app));

            // 5. Background: Native Win32 taskbar size/metrics/tray-rect watcher (zero process spawn)
            let watch_app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                let mut tick: u64 = 0;
                loop {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    tick += 1;
                    // In case no message came, for example while the PC was asleep.
                    look_again(&watch_app);
                    let state = watch_app.state::<AppState>();
                    let display = get_primary_display_info(1.0);
                    let reg = read_taskbar_registry();
                    let next_metrics = resolve_taskbar_metrics(&display, &reg);
                    let next_tray = read_tray_notify_rect();

                    let metrics_changed = {
                        let mut cur = state.taskbar.lock().unwrap();
                        if *cur != next_metrics {
                            *cur = next_metrics;
                            true
                        } else {
                            false
                        }
                    };

                    let tray_changed = if let Some(nr) = next_tray {
                        let mut cur_tr = state.tray_rect_px.lock().unwrap();
                        if *cur_tr != Some(nr) {
                            *cur_tr = Some(nr);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };

                    if metrics_changed {
                        apply_bar_position(&watch_app, None, None);
                        if watch_app
                            .get_webview_window("popup")
                            .and_then(|w| w.is_visible().ok())
                            .unwrap_or(false)
                        {
                            position_popup_window(&watch_app, None);
                        }
                        broadcast_state(&watch_app);
                    } else if tray_changed {
                        let s = state.core.settings();
                        if s.bar_position.is_none() && s.bar_align == "right" {
                            apply_bar_position(&watch_app, None, None);
                        }
                    }

                    // Self-heal position drift (e.g. after monitor sleep/wake or display topology change)
                    heal_bar_position_if_drifted(&watch_app);

                    // Lightly verify taskbar ownership every ~10s (handles explorer.exe restart)
                    if tick.is_multiple_of(5) {
                        sync_bar_ownership(&watch_app);
                    }
                    // Every ~30s, update the countdowns and see what the settings file says now.
                    // Queries nothing.
                    if tick.is_multiple_of(15) {
                        let plan = state.core.prepare_query(Trigger::Poll, NO_SERVICE);
                        match plan.noticed {
                            true => show_change(&watch_app, plan.change),
                            false => broadcast_state(&watch_app),
                        }
                    }
                }
            });

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tokusa");
}

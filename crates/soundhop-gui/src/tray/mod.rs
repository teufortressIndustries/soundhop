//! Cross-platform Native System Tray (`tray-icon` + `muda`) with dynamic RGBA status icons,
//! Multi-Room peer toggles, per-app routing submenus, mic pass-through, volume presets, and
//! child dialog launchers.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::lock_or_recover;

use muda::MenuEvent;
use soundhop_core::constants::{PROTOCOL_VERSION, VERSION};
use soundhop_core::daemon::Daemon;
use soundhop_core::discovery::Peer;
use soundhop_core::ipc::{
    find_soundhop_process_with_arg, is_running as ipc_is_running, ping as ipc_ping,
    request as ipc_request,
};
use soundhop_core::service::sync_appimage_paths_if_installed;
use soundhop_core::util::{
    is_own_non_loopback_ip, is_private_address, now_secs, replace_stale_instance, InstanceLockInfo,
};
use tray_icon::{Icon, TrayIconBuilder, TrayIconEvent};

const EMBEDDED_PNG: &[u8] = include_bytes!("../../../../assets/soundhop.png");

mod actions;
mod menu;
#[cfg(test)]
mod tests;

pub use menu::build_tray_menu;
use actions::{handle_menu_action, spawn_self_args};
use menu::{
    build_tray_menu_from_snapshot, collect_tray_snapshot, format_tray_tooltip, TrayMenuSnapshot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayBadgeState {
    Idle,
    Sharing,
    Connected,
    MultiRoom,
    Error,
}

fn base_tray_rgba() -> &'static [u8] {
    static BASE_ICON_RGBA: OnceLock<Vec<u8>> = OnceLock::new();
    BASE_ICON_RGBA.get_or_init(|| {
        let mut rgba = vec![0u8; 64 * 64 * 4];
        if let Ok(img) = image::load_from_memory(EMBEDDED_PNG) {
            let resized = img.resize_exact(64, 64, image::imageops::FilterType::Lanczos3);
            let raw = resized.to_rgba8();
            rgba.copy_from_slice(raw.as_raw());
        } else {
            for y in 0..64 {
                for x in 0..64 {
                    let dx = x as i32 - 32;
                    let dy = y as i32 - 32;
                    if dx * dx + dy * dy <= 28 * 28 {
                        let idx = (y * 64 + x) * 4;
                        rgba[idx] = 45;
                        rgba[idx + 1] = 135;
                        rgba[idx + 2] = 245;
                        rgba[idx + 3] = 255;
                    }
                }
            }
        }
        rgba
    })
}

/// Generates a 64x64 RGBA tray icon with a colored status badge in the bottom-right corner.
pub fn build_tray_icon(state: TrayBadgeState) -> Icon {
    let mut rgba = base_tray_rgba().to_vec();

    let badge_color: Option<[u8; 4]> = match state {
        TrayBadgeState::Idle => None,
        TrayBadgeState::Sharing => Some([50, 160, 250, 255]), // Blue
        TrayBadgeState::Connected => Some([46, 204, 113, 255]), // Green
        TrayBadgeState::MultiRoom => Some([165, 94, 234, 255]), // Purple
        TrayBadgeState::Error => Some([231, 76, 60, 255]),    // Red
    };

    if let Some(color) = badge_color {
        let cx = 50i32;
        let cy = 50i32;
        let r_inner = 10i32;
        let r_outer = 12i32;
        for y in 36..64 {
            for x in 36..64 {
                let dx = x as i32 - cx;
                let dy = y as i32 - cy;
                let d2 = dx * dx + dy * dy;
                let idx = (y * 64 + x) * 4;
                if d2 <= r_inner * r_inner {
                    rgba[idx] = color[0];
                    rgba[idx + 1] = color[1];
                    rgba[idx + 2] = color[2];
                    rgba[idx + 3] = color[3];
                } else if d2 <= r_outer * r_outer {
                    rgba[idx] = 20;
                    rgba[idx + 1] = 24;
                    rgba[idx + 2] = 30;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }

    Icon::from_rgba(rgba, 64, 64).expect("Valid 64x64 RGBA icon")
}

pub(super) fn is_external_daemon(daemon: &Daemon) -> bool {
    lock_or_recover(&daemon.ipc).is_none() && ipc_is_running(None)
}

pub(super) fn daemon_peers(daemon: &Daemon) -> Vec<Peer> {
    let mut peers: Vec<Peer> = lock_or_recover(&daemon.discovery)
        .as_ref()
        .map(|d| d.peers())
        .unwrap_or_default();
    let mut seen_ids: HashSet<String> = peers.iter().map(|p| p.id.clone()).collect();
    let own_id = lock_or_recover(&daemon.controller.config).device.id.clone();

    if is_external_daemon(daemon) {
        if let Ok(resp) = ipc_request(
            "peers",
            serde_json::json!({}),
            None,
            Duration::from_millis(400),
        ) {
            if let Some(arr) = resp.get("peers").and_then(|v| v.as_array()) {
                for item in arr {
                    let id = item
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let host = item
                        .get("host")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if id.is_empty()
                        || id == own_id
                        || seen_ids.contains(&id)
                        || !is_private_address(&host)
                        || is_own_non_loopback_ip(&host)
                    {
                        continue;
                    }
                    let name = item
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&host)
                        .to_string();
                    let port = item.get("port").and_then(|v| v.as_u64()).unwrap_or(4713) as u16;
                    let version = item
                        .get("version")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let protocol =
                        item.get("protocol")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(u64::from(PROTOCOL_VERSION)) as u32;
                    let security = item
                        .get("security")
                        .and_then(|v| v.as_str())
                        .unwrap_or("trusted-lan")
                        .to_string();
                    let platform = item
                        .get("platform")
                        .and_then(|v| v.as_str())
                        .unwrap_or("linux")
                        .to_string();
                    let rtt_ms = item.get("rtt_ms").and_then(|v| v.as_f64());
                    seen_ids.insert(id.clone());
                    peers.push(Peer {
                        id,
                        name,
                        host,
                        port,
                        version,
                        protocol,
                        security,
                        platform,
                        last_seen: now_secs(),
                        source: "ipc".to_string(),
                        rtt_ms,
                    });
                }
            }
        }
    }

    let st = lock_or_recover(&daemon.controller.state).clone();
    for kp in st.known_peers.values() {
        if kp.id.is_empty()
            || kp.id == own_id
            || seen_ids.contains(&kp.id)
            || !is_private_address(&kp.host)
            || is_own_non_loopback_ip(&kp.host)
        {
            continue;
        }
        seen_ids.insert(kp.id.clone());
        peers.push(Peer {
            id: kp.id.clone(),
            name: kp.name.clone(),
            host: kp.host.clone(),
            port: kp.port,
            version: kp.version.clone(),
            protocol: PROTOCOL_VERSION,
            security: kp.security.clone(),
            platform: kp.platform.clone(),
            last_seen: kp.last_seen,
            source: "remembered".to_string(),
            rtt_ms: daemon
                .controller
                .telemetry
                .peer_stats(&kp.id)
                .map(|n| n.last_rtt_ms),
        });
    }

    peers
}

fn find_legacy_tray_holder() -> Option<InstanceLockInfo> {
    if let Some(pid) = find_soundhop_process_with_arg("tray") {
        let ver = ipc_ping(None)
            .filter(|p| p.pid == Some(pid))
            .map(|p| p.version)
            .unwrap_or_default();
        return Some(InstanceLockInfo {
            pid: Some(pid),
            version: ver,
        });
    }
    if let Some(info) = ipc_ping(None) {
        if info.version != VERSION && info.pid.is_some() {
            return Some(InstanceLockInfo {
                pid: info.pid,
                version: info.version,
            });
        }
    }
    None
}

/// Pump pending native OS UI events without blocking.
///
/// Returns `false` if the platform event loop signaled a quit request
/// (e.g., `WM_QUIT` on Windows), or `true` to keep running.
#[cfg(target_os = "linux")]
fn pump_platform_events() -> bool {
    while gtk::events_pending() {
        gtk::main_iteration_do(false);
    }
    true
}

#[cfg(target_os = "windows")]
mod win32_session {
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, PostQuitMessage, RegisterClassW,
        UnregisterClassW, WM_CLOSE, WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW, WS_OVERLAPPED,
    };

    static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

    pub fn shutdown_requested() -> bool {
        SHUTDOWN_REQUESTED.load(Ordering::Acquire)
    }

    pub fn reset_shutdown_flag() {
        SHUTDOWN_REQUESTED.store(false, Ordering::Release);
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_QUERYENDSESSION => {
                // Return TRUE (1) so Windows logoff/shutdown proceeds without blocking.
                1
            }
            WM_ENDSESSION => {
                if wparam != 0 {
                    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
                    PostQuitMessage(0);
                }
                0
            }
            WM_CLOSE => {
                SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// Hidden top-level Win32 window so this tray thread receives broadcast
    /// `WM_QUERYENDSESSION`, `WM_ENDSESSION`, and `WM_CLOSE` notifications.
    pub struct SessionShutdownWindow {
        hwnd: HWND,
        class_name: Vec<u16>,
    }

    impl SessionShutdownWindow {
        pub fn create() -> Option<Self> {
            reset_shutdown_flag();
            let class_name: Vec<u16> = "SoundHopTraySessionWnd\0".encode_utf16().collect();
            let title: Vec<u16> = "SoundHop\0".encode_utf16().collect();
            // SAFETY: Valid null-terminated UTF-16 class/title buffers and valid `wnd_proc`.
            unsafe {
                let hinstance = GetModuleHandleW(std::ptr::null());
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: class_name.as_ptr(),
                    ..std::mem::zeroed()
                };
                let _ = RegisterClassW(&wc);
                let hwnd = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    hinstance,
                    std::ptr::null(),
                );
                if hwnd.is_null() {
                    return None;
                }
                Some(Self { hwnd, class_name })
            }
        }
    }

    impl Drop for SessionShutdownWindow {
        fn drop(&mut self) {
            // SAFETY: `self.hwnd` was created on this thread via `CreateWindowExW`.
            unsafe {
                if !self.hwnd.is_null() {
                    DestroyWindow(self.hwnd);
                }
                let hinstance = GetModuleHandleW(std::ptr::null());
                UnregisterClassW(self.class_name.as_ptr(), hinstance);
            }
        }
    }
}

/// Pump pending native OS UI events without blocking.
///
/// Returns `false` if the platform event loop signaled a quit request
/// (`WM_QUIT`, `WM_CLOSE`, `WM_ENDSESSION`), or `true` to keep running.
#[cfg(target_os = "windows")]
fn pump_platform_events() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WM_CLOSE, WM_ENDSESSION,
        WM_QUERYENDSESSION, WM_QUIT,
    };

    if win32_session::shutdown_requested() {
        return false;
    }

    // SAFETY: `MSG` is a plain-old-data C struct populated by `PeekMessageW`.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // SAFETY: Passing a null HWND pumps all queued messages for the current thread
    // (required on Windows for `tray-icon` and `muda` menu callbacks).
    while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
        match msg.message {
            WM_QUIT | WM_CLOSE => {
                return false;
            }
            WM_QUERYENDSESSION => {
                // SAFETY: `msg` was just populated by `PeekMessageW`.
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            WM_ENDSESSION => {
                // SAFETY: `msg` was just populated by `PeekMessageW`.
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if msg.wParam != 0 {
                    return false;
                }
            }
            _ => {
                // SAFETY: `msg` was just populated by `PeekMessageW`.
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        if win32_session::shutdown_requested() {
            return false;
        }
    }
    !win32_session::shutdown_requested()
}

/// Pump pending native OS UI events without blocking.
///
/// Returns `false` if the platform event loop signaled a quit request,
/// or `true` to keep running.
#[cfg(target_os = "macos")]
fn pump_platform_events() -> bool {
    use core_foundation::runloop::{
        kCFRunLoopDefaultMode, kCFRunLoopRunHandledSource, CFRunLoopRunInMode,
    };

    const MAX_PUMP_ITERATIONS: usize = 64;
    for _ in 0..MAX_PUMP_ITERATIONS {
        // SAFETY: `kCFRunLoopDefaultMode` is a valid CoreFoundation run-loop mode
        // constant, and `CFRunLoopRunInMode` is called on the main thread with a
        // zero timeout and `returnAfterSourceHandled = 1` (non-blocking).
        let result = unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.0, 1) };
        if result != kCFRunLoopRunHandledSource {
            break;
        }
    }
    true
}

/// Pump pending native OS UI events without blocking.
///
/// Returns `false` if the platform event loop signaled a quit request,
/// or `true` to keep running.
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn pump_platform_events() -> bool {
    true
}

/// Runs the native system tray and embedded background daemon loop.
pub fn run_tray(verbose: bool) -> Result<i32, String> {
    let _ = sync_appimage_paths_if_installed(true);

    let _lock = match replace_stale_instance("tray", Some(find_legacy_tray_holder)) {
        Some(l) => l,
        None => {
            if verbose {
                eprintln!("SoundHop system tray is already running in this session.");
            }
            return Ok(0);
        }
    };

    #[cfg(target_os = "linux")]
    {
        gtk::init().map_err(|e| format!("Failed to initialize GTK for system tray: {e}"))?;
    }

    #[cfg(target_os = "windows")]
    let _session_window = win32_session::SessionShutdownWindow::create();

    let daemon = Daemon::new(None, None, !verbose, None);
    if daemon.start().is_err() {
        daemon.start_discovery_only();
    }

    let ctrl = Arc::clone(&daemon.controller);
    let initial_st = lock_or_recover(&ctrl.state).clone();
    let initial_cfg = lock_or_recover(&ctrl.config).clone();
    let initial_and = ctrl.android_session.status();
    let mut initial_snap = TrayMenuSnapshot::from_parts_with_web(
        Vec::new(),
        Vec::new(),
        initial_st,
        initial_cfg,
        initial_and
            .get("active")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        ctrl.pending_pair_requests(),
        ctrl.web_broadcast_status(),
    );
    initial_snap.set_android_bluetooth_pause(
        initial_and
            .get("paused_for_bluetooth")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        initial_and
            .get("bluetooth_device")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    );
    let initial_icon = build_tray_icon(initial_snap.badge);
    let initial_menu = build_tray_menu_from_snapshot(&initial_snap);
    let mut last_tooltip = format_tray_tooltip(&initial_snap);
    let tray_icon = TrayIconBuilder::new()
        .with_tooltip(&last_tooltip)
        .with_icon(initial_icon)
        .with_menu(Box::new(initial_menu))
        .build()
        .map_err(|e| format!("Failed to create system tray icon: {e}"))?;

    soundhop_core::util::install_signal_handlers();
    let running = Arc::new(AtomicBool::new(true));
    let quit_all_requested = Arc::new(AtomicBool::new(false));
    let mut last_badge = initial_snap.badge;
    let mut last_sig = initial_snap.signature;

    let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
    let (ui_tx, ui_rx) = mpsc::channel::<TrayMenuSnapshot>();
    let worker_daemon = Arc::clone(&daemon);
    let worker_running = Arc::clone(&running);
    let worker_quit_all = Arc::clone(&quit_all_requested);

    let worker_handle = std::thread::spawn(move || {
        const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(4);
        let _ = ui_tx.send(collect_tray_snapshot(&worker_daemon));
        let mut next_refresh_due = Instant::now() + SNAPSHOT_INTERVAL;
        while worker_running.load(Ordering::Relaxed)
            && !soundhop_core::util::signal_stop_requested()
        {
            let wait_dur = next_refresh_due.saturating_duration_since(Instant::now());
            match cmd_rx.recv_timeout(wait_dur) {
                Ok(id_str) => {
                    handle_menu_action(&id_str, &worker_daemon, &worker_running, &worker_quit_all);
                    let snap = collect_tray_snapshot(&worker_daemon);
                    let _ = ui_tx.send(snap);
                    next_refresh_due = Instant::now() + SNAPSHOT_INTERVAL;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let snap = collect_tray_snapshot(&worker_daemon);
                    if snap.peers.is_empty() {
                        if let Some(disc) = lock_or_recover(&worker_daemon.discovery).as_ref() {
                            disc.probe();
                        }
                    }
                    let _ = ui_tx.send(snap);
                    let _ = now_secs();
                    next_refresh_due = Instant::now() + SNAPSHOT_INTERVAL;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    while running.load(Ordering::Relaxed) && !soundhop_core::util::signal_stop_requested() {
        if !pump_platform_events() {
            running.store(false, Ordering::SeqCst);
            break;
        }

        let mut had_events = false;

        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            had_events = true;
            if matches!(event, TrayIconEvent::DoubleClick { .. }) {
                spawn_self_args(&["--gui-tab", "home"]);
            }
        }

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            had_events = true;
            let id_str = event.id.0;
            if id_str == "quit_tray" {
                quit_all_requested.store(true, Ordering::SeqCst);
                running.store(false, Ordering::SeqCst);
                break;
            } else if id_str == "open_gui" {
                spawn_self_args(&["--gui-tab", "home"]);
            } else if id_str == "open_settings" {
                spawn_self_args(&["--gui-tab", "settings"]);
            } else if id_str == "open_android_wizard" {
                spawn_self_args(&["--gui-tab", "phone"]);
            } else {
                let _ = cmd_tx.send(id_str);
            }
        }

        let mut latest_snap: Option<TrayMenuSnapshot> = None;
        while let Ok(snap) = ui_rx.try_recv() {
            had_events = true;
            latest_snap = Some(snap);
        }
        if let Some(snap) = latest_snap {
            if snap.badge != last_badge {
                let _ = tray_icon.set_icon(Some(build_tray_icon(snap.badge)));
                last_badge = snap.badge;
            }
            let next_tooltip = format_tray_tooltip(&snap);
            if next_tooltip != last_tooltip {
                let _ = tray_icon.set_tooltip(Some(&next_tooltip));
                last_tooltip = next_tooltip;
            }
            if snap.signature != last_sig {
                tray_icon.set_menu(Some(Box::new(build_tray_menu_from_snapshot(&snap))));
                last_sig = snap.signature;
            }
        }

        let sleep_ms = if had_events { 15 } else { 100 };
        std::thread::sleep(Duration::from_millis(sleep_ms));
    }

    running.store(false, Ordering::SeqCst);
    daemon.request_stop();
    drop(cmd_tx);
    let _ = worker_handle.join();
    daemon.shutdown();
    if quit_all_requested.load(Ordering::SeqCst) {
        let _ = soundhop_core::service::quit_all_soundhop(None);
    }
    Ok(0)
}


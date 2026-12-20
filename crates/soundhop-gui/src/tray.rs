//! Cross-platform Native System Tray (`tray-icon` + `muda`) with dynamic RGBA status icons,
//! Multi-Room peer toggles, per-app routing submenus, mic pass-through, volume presets, and
//! child dialog launchers.

use std::collections::HashSet;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::lock_or_recover;

use muda::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use soundhop_core::constants::{PROTOCOL_VERSION, VERSION};
use soundhop_core::controller::{ConnectOptions, Controller};
use soundhop_core::daemon::Daemon;
use soundhop_core::discovery::Peer;
use soundhop_core::ipc::{
    find_soundhop_process_with_arg, is_running as ipc_is_running, ping as ipc_ping,
    request as ipc_request,
};
use soundhop_core::pairing::PendingPairRequest;
use soundhop_core::service::sync_appimage_paths_if_installed;
use soundhop_core::util::{
    is_own_non_loopback_ip, is_private_address, now_secs, replace_stale_instance, InstanceLockInfo,
};
use soundhop_core::web::WebBroadcastStatus;
use tray_icon::{Icon, TrayIconBuilder, TrayIconEvent};

const EMBEDDED_PNG: &[u8] = include_bytes!("../../../assets/soundhop.png");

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

fn is_external_daemon(daemon: &Daemon) -> bool {
    lock_or_recover(&daemon.ipc).is_none() && ipc_is_running(None)
}

fn daemon_peers(daemon: &Daemon) -> Vec<Peer> {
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

pub fn build_tray_menu(controller: &Controller, peers: &[Peer]) -> Menu {
    let st = lock_or_recover(&controller.state).clone();
    let cfg = lock_or_recover(&controller.config).clone();
    let streams = controller.list_apps();
    let and_st = controller.android_session.status();
    let and_running = and_st
        .get("active")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let and_paused_bt = and_st
        .get("paused_for_bluetooth")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let and_bt_device = and_st
        .get("bluetooth_device")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let pending_pair_requests = controller.pending_pair_requests();
    let web_status = controller.web_broadcast_status();
    let mut snap = TrayMenuSnapshot::from_parts_with_web(
        peers.to_vec(),
        streams,
        st,
        cfg,
        and_running,
        pending_pair_requests,
        web_status,
    );
    snap.set_android_bluetooth_pause(and_paused_bt, and_bt_device);
    build_tray_menu_from_snapshot(&snap)
}

#[derive(Clone)]
struct TrayMenuSnapshot {
    peers: Vec<Peer>,
    streams: Vec<serde_json::Value>,
    connected: bool,
    multiroom: bool,
    connected_peer: String,
    connected_name: String,
    connected_host: String,
    multiroom_peer_ids: Vec<String>,
    keep_local: bool,
    sharing_enabled: bool,
    auto_enabled: bool,
    mic_active: bool,
    mic_direction: String,
    routed_apps_lower: HashSet<String>,
    android_active: bool,
    android_paused_for_bluetooth: bool,
    android_bluetooth_device: String,
    pending_pair_requests: Vec<PendingPairRequest>,
    web_broadcast_active: bool,
    web_urls: Vec<String>,
    web_localhost_url: String,
    web_client_count: usize,
    badge: TrayBadgeState,
    signature: String,
}

impl TrayMenuSnapshot {
    fn primary_web_url(&self) -> &str {
        self.web_urls
            .first()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.web_localhost_url.as_str())
    }

    #[cfg(test)]
    fn from_parts(
        peers: Vec<Peer>,
        streams: Vec<serde_json::Value>,
        st: soundhop_core::state::State,
        cfg: soundhop_core::config::Config,
        android_active: bool,
        pending_pair_requests: Vec<PendingPairRequest>,
    ) -> Self {
        Self::from_parts_with_web(
            peers,
            streams,
            st,
            cfg,
            android_active,
            pending_pair_requests,
            WebBroadcastStatus::default(),
        )
    }

    fn from_parts_with_web(
        peers: Vec<Peer>,
        streams: Vec<serde_json::Value>,
        st: soundhop_core::state::State,
        cfg: soundhop_core::config::Config,
        android_active: bool,
        pending_pair_requests: Vec<PendingPairRequest>,
        web_status: WebBroadcastStatus,
    ) -> Self {
        let connected = st.is_connected();
        let multiroom = st.is_multiroom();
        let multiroom_peer_ids: Vec<String> = st
            .multiroom_peers
            .iter()
            .map(|s| s.peer_id.clone())
            .collect();
        let sharing_enabled = cfg.sharing.enabled || st.listener_module > 0;
        let auto_enabled = cfg.connection.auto_connect && !st.auto_paused;
        let mic_active = !st.connected_source.is_empty();
        let routed_apps_lower: HashSet<String> = st.routed_apps.keys().cloned().collect();
        let web_broadcast_active = web_status.active;
        let web_urls = web_status.urls;
        let web_localhost_url = web_status.localhost_url;
        let web_client_count = web_status.clients.len();
        let badge = if multiroom {
            TrayBadgeState::MultiRoom
        } else if connected {
            TrayBadgeState::Connected
        } else if sharing_enabled || web_broadcast_active {
            TrayBadgeState::Sharing
        } else {
            TrayBadgeState::Idle
        };
        let primary_web = web_urls
            .first()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(web_localhost_url.as_str());
        let signature = compute_menu_signature(
            &peers,
            &streams,
            &st.connected_peer,
            &st.connected_name,
            &multiroom_peer_ids,
            sharing_enabled,
            auto_enabled,
            st.keep_local,
            mic_active,
            &st.mic_direction,
            android_active,
            false,
            &pending_pair_requests,
            web_broadcast_active,
            web_client_count,
            primary_web,
        );
        Self {
            peers,
            streams,
            connected,
            multiroom,
            connected_peer: st.connected_peer,
            connected_name: st.connected_name,
            connected_host: st.connected_host,
            multiroom_peer_ids,
            keep_local: st.keep_local,
            sharing_enabled,
            auto_enabled,
            mic_active,
            mic_direction: st.mic_direction,
            routed_apps_lower,
            android_active,
            android_paused_for_bluetooth: false,
            android_bluetooth_device: String::new(),
            pending_pair_requests,
            web_broadcast_active,
            web_urls,
            web_localhost_url,
            web_client_count,
            badge,
            signature,
        }
    }

    fn set_android_bluetooth_pause(&mut self, paused: bool, bt_device: String) {
        self.android_paused_for_bluetooth = paused;
        self.android_bluetooth_device = bt_device;
        let primary_web = self
            .web_urls
            .first()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.web_localhost_url.as_str());
        self.signature = compute_menu_signature(
            &self.peers,
            &self.streams,
            &self.connected_peer,
            &self.connected_name,
            &self.multiroom_peer_ids,
            self.sharing_enabled,
            self.auto_enabled,
            self.keep_local,
            self.mic_active,
            &self.mic_direction,
            self.android_active,
            self.android_paused_for_bluetooth,
            &self.pending_pair_requests,
            self.web_broadcast_active,
            self.web_client_count,
            primary_web,
        );
    }
}

fn web_broadcast_menu_items(
    snap: &TrayMenuSnapshot,
) -> Vec<(&'static str, String, bool, Option<bool>)> {
    let mut items = vec![(
        "toggle_web_broadcast",
        "Web Broadcast (Listen on Phone)".to_string(),
        true,
        Some(snap.web_broadcast_active),
    )];
    if snap.web_broadcast_active {
        items.push((
            "copy_web_url",
            "Copy Listen URL".to_string(),
            !snap.primary_web_url().is_empty(),
            None,
        ));
        items.push((
            "noop_web_listeners",
            format!("Web Listeners: {}", snap.web_client_count),
            false,
            None,
        ));
    }
    items
}

fn build_tray_menu_from_snapshot(snap: &TrayMenuSnapshot) -> Menu {
    let menu = Menu::new();

    if !snap.pending_pair_requests.is_empty() {
        let count = snap.pending_pair_requests.len();
        let title = if count == 1 {
            format!(
                "Pair Request: {} (Code: {})",
                snap.pending_pair_requests[0].display_name, snap.pending_pair_requests[0].sas_code
            )
        } else {
            format!("Pending Pair Requests ({count})")
        };
        let pair_sub = Submenu::new(title, true);
        for req in &snap.pending_pair_requests {
            let info_item = MenuItem::with_id(
                MenuId::new(format!("noop_pair:{}", req.request_id)),
                format!("{} — Code: {}", req.display_name, req.sas_code),
                false,
                None,
            );
            let _ = pair_sub.append(&info_item);
            let approve_item = MenuItem::with_id(
                MenuId::new(format!("pair_approve:{}", req.request_id)),
                format!("Approve {}", req.display_name),
                true,
                None,
            );
            let _ = pair_sub.append(&approve_item);
            let deny_item = MenuItem::with_id(
                MenuId::new(format!("pair_deny:{}", req.request_id)),
                format!("Deny {}", req.display_name),
                true,
                None,
            );
            let _ = pair_sub.append(&deny_item);
            let _ = pair_sub.append(&PredefinedMenuItem::separator());
        }
        let review_item =
            MenuItem::with_id(MenuId::new("open_gui"), "Review in SoundHop...", true, None);
        let _ = pair_sub.append(&review_item);
        let _ = menu.append(&pair_sub);
        let _ = menu.append(&PredefinedMenuItem::separator());
    }

    let open_item = MenuItem::with_id(MenuId::new("open_gui"), "Open SoundHop", true, None);
    let _ = menu.append(&open_item);

    let status_text = if snap.multiroom {
        format!("Multi-room: {}", snap.connected_name)
    } else if snap.connected {
        format!("Playing on: {}", snap.connected_name)
    } else if snap.sharing_enabled {
        "Ready • Sharing my speakers".to_string()
    } else {
        "Ready • Playing on this device".to_string()
    };
    let header_item = MenuItem::with_id(MenuId::new("noop_header"), status_text, false, None);
    let _ = menu.append(&header_item);
    let _ = menu.append(&PredefinedMenuItem::separator());

    let connected_ids: HashSet<String> = if !snap.multiroom_peer_ids.is_empty() {
        snap.multiroom_peer_ids.iter().cloned().collect()
    } else if !snap.connected_peer.is_empty() {
        let mut s = HashSet::new();
        s.insert(snap.connected_peer.clone());
        s
    } else {
        HashSet::new()
    };

    let play_header = MenuItem::with_id(MenuId::new("noop_play_on"), "Play Audio On", false, None);
    let _ = menu.append(&play_header);

    let local_chk = CheckMenuItem::with_id(
        MenuId::new("action_disconnect"),
        "This Device (Local Speakers)",
        snap.connected,
        !snap.connected,
        None,
    );
    let _ = menu.append(&local_chk);

    if snap.peers.is_empty() {
        let no_peers = MenuItem::with_id(
            MenuId::new("noop_peers"),
            "Looking for nearby speakers...",
            false,
            None,
        );
        let _ = menu.append(&no_peers);
    } else {
        for peer in &snap.peers {
            let is_conn = connected_ids.contains(&peer.id)
                || (snap.connected_host == peer.host && !snap.connected_peer.is_empty());
            let rtt_suffix = peer
                .rtt_ms
                .map(|r| format!(" ({r:.0} ms)"))
                .unwrap_or_default();
            let label = format!("{}{}", peer.name, rtt_suffix);
            let item = CheckMenuItem::with_id(
                MenuId::new(format!("peer_toggle:{}", peer.id)),
                label,
                true,
                is_conn,
                None,
            );
            let _ = menu.append(&item);
        }

        if snap.peers.len() > 1 {
            let multi_sub = Submenu::new("Multiple Speakers", true);
            for peer in &snap.peers {
                let is_in_group = connected_ids.contains(&peer.id);
                let chk = CheckMenuItem::with_id(
                    MenuId::new(format!("multiroom_toggle:{}", peer.id)),
                    format!("Include {}", peer.name),
                    true,
                    is_in_group,
                    None,
                );
                let _ = multi_sub.append(&chk);
            }
            let _ = multi_sub.append(&PredefinedMenuItem::separator());
            let keep_local_chk = CheckMenuItem::with_id(
                MenuId::new("multiroom_keep_local"),
                "Keep Playing on This Device Too",
                snap.multiroom && !snap.multiroom_peer_ids.is_empty(),
                snap.keep_local,
                None,
            );
            let _ = multi_sub.append(&keep_local_chk);
            let broadcast_all = MenuItem::with_id(
                MenuId::new("multiroom_broadcast_all"),
                "Play on All Speakers",
                true,
                None,
            );
            let _ = multi_sub.append(&broadcast_all);
            let _ = menu.append(&multi_sub);
        }
    }

    let _ = menu.append(&PredefinedMenuItem::separator());

    let share_chk = CheckMenuItem::with_id(
        MenuId::new("toggle_share"),
        "Share My Speakers",
        true,
        snap.sharing_enabled,
        None,
    );
    let _ = menu.append(&share_chk);

    let auto_chk = CheckMenuItem::with_id(
        MenuId::new("toggle_autoconnect"),
        "Auto-Connect to Last Speaker",
        true,
        snap.auto_enabled,
        None,
    );
    let _ = menu.append(&auto_chk);

    for (id, label, enabled, checked_opt) in web_broadcast_menu_items(snap) {
        if let Some(checked) = checked_opt {
            let item = CheckMenuItem::with_id(MenuId::new(id), label, enabled, checked, None);
            let _ = menu.append(&item);
        } else {
            let item = MenuItem::with_id(MenuId::new(id), label, enabled, None);
            let _ = menu.append(&item);
        }
    }

    // Apps submenu (plain labels, no & mnemonics)
    let app_sub = Submenu::new("Apps", true);
    if snap.streams.is_empty() {
        #[cfg(target_os = "windows")]
        let empty_label = "System-wide audio (WASAPI)";
        #[cfg(not(target_os = "windows"))]
        let empty_label = "No apps playing right now";
        let empty = MenuItem::with_id(MenuId::new("noop_apps"), empty_label, false, None);
        let _ = app_sub.append(&empty);
    } else {
        for stream in &snap.streams {
            let app_name = stream
                .get("app_name")
                .and_then(|v| v.as_str())
                .unwrap_or("App");
            let media_name = stream
                .get("media_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let is_routed = stream
                .get("is_remote")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || stream
                    .get("routed_rule")
                    .and_then(|v| v.as_str())
                    .map(|r| r == "remote")
                    .unwrap_or(false);
            let label = if media_name.is_empty() {
                app_name.to_string()
            } else {
                format!("{app_name} - {media_name}")
            };
            let chk = CheckMenuItem::with_id(
                MenuId::new(format!("app_route:{app_name}")),
                label,
                snap.connected,
                is_routed,
                None,
            );
            let _ = app_sub.append(&chk);
        }
    }
    let _ = menu.append(&app_sub);

    // Volume submenu (avoid '&' which GTK treats as mnemonic underline)
    let vol_sub = Submenu::new("Volume and Mute", snap.connected);
    for pct in [25u32, 50, 75, 100, 125] {
        let item = MenuItem::with_id(
            MenuId::new(format!("vol_set:{pct}")),
            format!("Volume {pct}%"),
            snap.connected,
            None,
        );
        let _ = vol_sub.append(&item);
    }
    let _ = vol_sub.append(&PredefinedMenuItem::separator());
    let mute_item = MenuItem::with_id(
        MenuId::new("vol_mute_toggle"),
        "Toggle Mute",
        snap.connected,
        None,
    );
    let _ = vol_sub.append(&mute_item);
    let _ = menu.append(&vol_sub);

    // Microphone submenu (Linux PulseAudio/PipeWire pass-through only)
    #[cfg(not(target_os = "windows"))]
    {
        let mic_sub = Submenu::new("Microphone", true);
        let mic_send = CheckMenuItem::with_id(
            MenuId::new("mic_send_toggle"),
            "Send My Microphone",
            snap.connected || snap.mic_active,
            snap.mic_active && snap.mic_direction == "send",
            None,
        );
        let mic_recv = CheckMenuItem::with_id(
            MenuId::new("mic_recv_toggle"),
            "Hear Peer Microphone",
            snap.connected || snap.mic_active,
            snap.mic_active && snap.mic_direction == "receive",
            None,
        );
        let _ = mic_sub.append(&mic_send);
        let _ = mic_sub.append(&mic_recv);
        if snap.mic_active {
            let mic_off =
                MenuItem::with_id(MenuId::new("mic_stop"), "Turn Off Microphone", true, None);
            let _ = mic_sub.append(&mic_off);
        }
        let _ = menu.append(&mic_sub);
    }

    // Phone Audio action
    let and_wiz = MenuItem::with_id(
        MenuId::new("open_android_wizard"),
        "Phone Audio...",
        true,
        None,
    );
    let _ = menu.append(&and_wiz);
    if snap.android_active {
        let and_stop =
            MenuItem::with_id(MenuId::new("android_stop"), "Stop Phone Audio", true, None);
        let _ = menu.append(&and_stop);
    } else if snap.android_paused_for_bluetooth {
        let paused_item = MenuItem::with_id(
            MenuId::new("noop_android_paused_bt"),
            "Phone Audio: Paused (Bluetooth)",
            false,
            None,
        );
        let _ = menu.append(&paused_item);
        let and_stop =
            MenuItem::with_id(MenuId::new("android_stop"), "Stop Phone Audio", true, None);
        let _ = menu.append(&and_stop);
    }

    let _ = menu.append(&PredefinedMenuItem::separator());

    let settings_item =
        MenuItem::with_id(MenuId::new("open_settings"), "Preferences...", true, None);
    let _ = menu.append(&settings_item);

    let quit_item = MenuItem::with_id(MenuId::new("quit_tray"), "Quit SoundHop", true, None);
    let _ = menu.append(&quit_item);

    menu
}

fn format_tray_tooltip(snap: &TrayMenuSnapshot) -> String {
    let web_suffix = if snap.web_broadcast_active {
        format!(" + Web ({})", snap.web_client_count)
    } else {
        String::new()
    };
    let raw = if !snap.pending_pair_requests.is_empty() {
        let count = snap.pending_pair_requests.len();
        if count == 1 {
            format!(
                "SoundHop — Pair request from {} (Code: {})",
                snap.pending_pair_requests[0].display_name, snap.pending_pair_requests[0].sas_code
            )
        } else {
            format!("SoundHop — {count} pending pair requests")
        }
    } else if snap.multiroom && !snap.multiroom_peer_ids.is_empty() {
        if !snap.connected_name.is_empty() {
            format!(
                "SoundHop — Streaming to {}{web_suffix}",
                snap.connected_name
            )
        } else {
            format!(
                "SoundHop — Streaming to {} speakers{web_suffix}",
                snap.multiroom_peer_ids.len()
            )
        }
    } else if snap.connected {
        if !snap.connected_name.is_empty() {
            format!(
                "SoundHop — Streaming to {}{web_suffix}",
                snap.connected_name
            )
        } else {
            format!("SoundHop — Streaming{web_suffix}")
        }
    } else if snap.android_active {
        format!("SoundHop — Receiving phone audio{web_suffix}")
    } else if snap.android_paused_for_bluetooth {
        "SoundHop — Phone audio paused (Bluetooth)".to_string()
    } else if snap.web_broadcast_active {
        let listeners = snap.web_client_count;
        let noun = if listeners == 1 {
            "listener"
        } else {
            "listeners"
        };
        if snap.sharing_enabled {
            format!("SoundHop — Web Broadcast ({listeners} {noun}) • Sharing speakers")
        } else {
            format!("SoundHop — Web Broadcast ({listeners} {noun})")
        }
    } else if snap.sharing_enabled {
        "SoundHop — Sharing speakers".to_string()
    } else {
        "SoundHop — Idle".to_string()
    };

    // Windows NOTIFYICONDATAW.szTip supports up to 127 UTF-16 code units.
    const MAX_TOOLTIP_CHARS: usize = 120;
    if raw.chars().count() <= MAX_TOOLTIP_CHARS {
        raw
    } else {
        let truncated: String = raw.chars().take(MAX_TOOLTIP_CHARS - 3).collect();
        format!("{truncated}...")
    }
}

fn resolve_gui_executable_from(current_exe: &std::path::Path) -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(dir) = current_exe.parent() {
            let gui_exe = dir.join("soundhop-gui.exe");
            if gui_exe.is_file() {
                return gui_exe;
            }
        }
    }
    current_exe.to_path_buf()
}

fn spawn_self_args(args: &[&str]) {
    if let Ok(current_exe) = std::env::current_exe() {
        let exe = resolve_gui_executable_from(&current_exe);
        let mut cmd = Command::new(exe);
        cmd.args(args);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        soundhop_core::util::close_fds_pre_exec(&mut cmd);
        if let Ok(mut child) = cmd.spawn() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

fn collect_tray_snapshot(daemon: &Daemon) -> TrayMenuSnapshot {
    let peers = daemon_peers(daemon);
    if is_external_daemon(daemon) {
        let status_json = ipc_request(
            "status",
            serde_json::json!({}),
            None,
            Duration::from_millis(600),
        )
        .ok();
        let apps = ipc_request(
            "apps",
            serde_json::json!({}),
            None,
            Duration::from_millis(500),
        )
        .ok()
        .and_then(|v| v.get("apps").and_then(|a| a.as_array()).cloned())
        .unwrap_or_default();
        let pending_pair_requests: Vec<PendingPairRequest> = ipc_request(
            "pair_pending",
            serde_json::json!({}),
            None,
            Duration::from_millis(400),
        )
        .ok()
        .and_then(|v| v.get("requests").and_then(|a| a.as_array()).cloned())
        .map(|arr| {
            arr.into_iter()
                .filter_map(|item| serde_json::from_value::<PendingPairRequest>(item).ok())
                .collect()
        })
        .unwrap_or_default();

        if let Some(st_json) = status_json {
            let conn = st_json.get("connection").filter(|c| !c.is_null());
            let connected = conn.is_some();
            let multiroom = conn
                .and_then(|c| c.get("multiroom"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let connected_peer = conn
                .and_then(|c| c.get("peer_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let connected_name = conn
                .and_then(|c| c.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let connected_host = conn
                .and_then(|c| c.get("host"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let keep_local = conn
                .and_then(|c| c.get("keep_local"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let multiroom_peer_ids: Vec<String> = conn
                .and_then(|c| c.get("multiroom_peers"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| {
                            p.get("peer_id")
                                .and_then(|x| x.as_str())
                                .map(|s| s.to_string())
                        })
                        .collect()
                })
                .unwrap_or_default();
            let sharing_enabled = st_json
                .get("sharing")
                .and_then(|s| s.get("enabled"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let auto_enabled = st_json
                .get("auto")
                .and_then(|a| a.get("enabled"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                && !st_json
                    .get("auto")
                    .and_then(|a| a.get("paused"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            let mic_active = conn
                .and_then(|c| c.get("with_mic"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mic_direction = conn
                .and_then(|c| c.get("mic_direction"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let android_active = st_json
                .get("android")
                .and_then(|a| a.get("active"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let android_paused_for_bluetooth = st_json
                .get("android")
                .and_then(|a| a.get("paused_for_bluetooth"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let android_bluetooth_device = st_json
                .get("android")
                .and_then(|a| a.get("bluetooth_device"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let wb = st_json.get("web_broadcast").filter(|w| !w.is_null());
            let web_broadcast_active = wb
                .and_then(|w| w.get("active"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let web_urls: Vec<String> = wb
                .and_then(|w| w.get("urls"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let web_localhost_url = wb
                .and_then(|w| w.get("localhost_url"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let web_client_count = wb
                .and_then(|w| w.get("clients"))
                .and_then(|v| v.as_array())
                .map(|arr| arr.len())
                .unwrap_or(0);
            let routed_apps_lower: HashSet<String> = apps
                .iter()
                .filter(|a| {
                    a.get("is_remote")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                        || a.get("routed_rule")
                            .and_then(|v| v.as_str())
                            .map(|r| r == "remote")
                            .unwrap_or(false)
                })
                .filter_map(|a| {
                    a.get("app_name")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_lowercase())
                })
                .collect();
            let badge = if multiroom {
                TrayBadgeState::MultiRoom
            } else if connected {
                TrayBadgeState::Connected
            } else if sharing_enabled || web_broadcast_active {
                TrayBadgeState::Sharing
            } else {
                TrayBadgeState::Idle
            };
            let primary_web = web_urls
                .first()
                .map(String::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(web_localhost_url.as_str());
            let signature = compute_menu_signature(
                &peers,
                &apps,
                &connected_peer,
                &connected_name,
                &multiroom_peer_ids,
                sharing_enabled,
                auto_enabled,
                keep_local,
                mic_active,
                &mic_direction,
                android_active,
                android_paused_for_bluetooth,
                &pending_pair_requests,
                web_broadcast_active,
                web_client_count,
                primary_web,
            );
            return TrayMenuSnapshot {
                peers,
                streams: apps,
                connected,
                multiroom,
                connected_peer,
                connected_name,
                connected_host,
                multiroom_peer_ids,
                keep_local,
                sharing_enabled,
                auto_enabled,
                mic_active,
                mic_direction,
                routed_apps_lower,
                android_active,
                android_paused_for_bluetooth,
                android_bluetooth_device,
                pending_pair_requests,
                web_broadcast_active,
                web_urls,
                web_localhost_url,
                web_client_count,
                badge,
                signature,
            };
        }
    }

    let ctrl = &daemon.controller;
    let st = lock_or_recover(&ctrl.state).clone();
    let cfg = lock_or_recover(&ctrl.config).clone();
    let streams = ctrl.list_apps();
    let and_st = ctrl.android_session.status();
    let and_running = and_st
        .get("active")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let and_paused_bt = and_st
        .get("paused_for_bluetooth")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let and_bt_device = and_st
        .get("bluetooth_device")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let pending_pair_requests = ctrl.pending_pair_requests();
    let web_status = ctrl.web_broadcast_status();
    let mut snap = TrayMenuSnapshot::from_parts_with_web(
        peers,
        streams,
        st,
        cfg,
        and_running,
        pending_pair_requests,
        web_status,
    );
    snap.set_android_bluetooth_pause(and_paused_bt, and_bt_device);
    snap
}

fn handle_menu_action(
    id_str: &str,
    daemon: &Daemon,
    running: &AtomicBool,
    quit_all_requested: &AtomicBool,
) {
    let ctrl = &daemon.controller;
    let external = is_external_daemon(daemon);

    if id_str == "quit_tray" {
        quit_all_requested.store(true, Ordering::SeqCst);
        running.store(false, Ordering::SeqCst);
        return;
    }
    if id_str == "open_gui" {
        spawn_self_args(&["--gui-tab", "home"]);
        return;
    }
    if id_str == "open_settings" {
        spawn_self_args(&["--gui-tab", "settings"]);
        return;
    }
    if id_str == "open_android_wizard" {
        spawn_self_args(&["--gui-tab", "phone"]);
        return;
    }
    if let Some(req_id) = id_str.strip_prefix("pair_approve:") {
        if external {
            let _ = ipc_request(
                "pair_approve",
                serde_json::json!({ "request_id": req_id }),
                None,
                Duration::from_secs(5),
            );
        } else {
            let _ = ctrl.approve_pair_request(req_id);
        }
        return;
    }
    if let Some(req_id) = id_str.strip_prefix("pair_deny:") {
        if external {
            let _ = ipc_request(
                "pair_deny",
                serde_json::json!({ "request_id": req_id }),
                None,
                Duration::from_secs(5),
            );
        } else {
            let _ = ctrl.deny_pair_request(req_id);
        }
        return;
    }
    if id_str == "android_stop" {
        if external {
            let _ = ipc_request(
                "android_stop",
                serde_json::json!({}),
                None,
                Duration::from_secs(5),
            );
        } else {
            let _ = ctrl.android_session.stop();
        }
        return;
    }
    if id_str == "action_disconnect" {
        if external {
            let _ = ipc_request(
                "disconnect",
                serde_json::json!({}),
                None,
                Duration::from_secs(6),
            );
        } else {
            let _ = ctrl.disconnect(false, None, true, Some(true), false, false);
        }
        return;
    }
    if id_str == "toggle_share" {
        if external {
            let currently_enabled = ipc_request(
                "status",
                serde_json::json!({}),
                None,
                Duration::from_millis(600),
            )
            .ok()
            .and_then(|v| {
                v.get("sharing")
                    .and_then(|s| s.get("enabled"))
                    .and_then(|b| b.as_bool())
            })
            .unwrap_or_else(|| lock_or_recover(&ctrl.config).sharing.enabled);
            let _ = ipc_request(
                "share",
                serde_json::json!({ "enabled": !currently_enabled }),
                None,
                Duration::from_secs(5),
            );
        } else {
            let currently_enabled = lock_or_recover(&ctrl.config).sharing.enabled;
            let next_enabled = !currently_enabled;
            let _ = ctrl.share(next_enabled, Some(true));
            if let Some(disc) = lock_or_recover(&daemon.discovery).as_ref() {
                disc.set_advertising(next_enabled);
            }
        }
        return;
    }
    if id_str == "toggle_autoconnect" {
        if external {
            let cur = ipc_request(
                "status",
                serde_json::json!({}),
                None,
                Duration::from_millis(600),
            )
            .ok()
            .and_then(|v| {
                v.get("auto")
                    .and_then(|a| a.get("enabled"))
                    .and_then(|b| b.as_bool())
            })
            .unwrap_or_else(|| lock_or_recover(&ctrl.config).connection.auto_connect);
            let _ = ipc_request(
                "auto",
                serde_json::json!({ "action": if cur { "off" } else { "on" } }),
                None,
                Duration::from_secs(3),
            );
        } else {
            let cur = lock_or_recover(&ctrl.config).connection.auto_connect;
            let _ = ctrl.set_auto(!cur);
        }
        return;
    }
    if id_str == "toggle_web_broadcast" {
        if external {
            let currently_active = ipc_request(
                "web_status",
                serde_json::json!({}),
                None,
                Duration::from_millis(600),
            )
            .ok()
            .and_then(|v| {
                v.get("web_broadcast")
                    .and_then(|w| w.get("active"))
                    .and_then(|b| b.as_bool())
            })
            .unwrap_or(false);
            let cmd = if currently_active {
                "web_stop"
            } else {
                "web_start"
            };
            match ipc_request(cmd, serde_json::json!({}), None, Duration::from_secs(6)) {
                Ok(v) if v.get("ok").and_then(|o| o.as_bool()) == Some(false) => {
                    let err = v
                        .get("error")
                        .and_then(|e| e.as_str())
                        .unwrap_or("unknown error");
                    tracing::warn!(cmd, error = %err, "tray IPC command returned ok=false");
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(cmd, error = %e, "tray IPC command failed");
                }
            }
        } else if ctrl.web_broadcast.is_active() {
            if let Err(e) = ctrl.stop_web_broadcast() {
                tracing::warn!(error = %e, "tray failed to stop web broadcast");
            }
        } else if let Err(e) = ctrl.start_web_broadcast(None, None, None) {
            tracing::warn!(error = %e, "tray failed to start web broadcast");
        }
        return;
    }
    if id_str == "copy_web_url" {
        let url_opt = if external {
            ipc_request(
                "web_status",
                serde_json::json!({}),
                None,
                Duration::from_millis(600),
            )
            .ok()
            .and_then(|v| {
                let wb = v.get("web_broadcast")?;
                wb.get("urls")
                    .and_then(|u| u.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .or_else(|| {
                        wb.get("localhost_url")
                            .and_then(|s| s.as_str())
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                    })
            })
        } else {
            let st = ctrl.web_broadcast_status();
            st.urls
                .into_iter()
                .find(|s| !s.is_empty())
                .or_else(|| (!st.localhost_url.is_empty()).then_some(st.localhost_url))
        };
        if let Some(url) = url_opt {
            let _ = copy_text_to_clipboard(&url);
        }
        return;
    }

    let peers = daemon_peers(daemon);

    if let Some(peer_id) = id_str.strip_prefix("peer_toggle:") {
        if external {
            let snap = collect_tray_snapshot(daemon);
            if snap.multiroom && snap.multiroom_peer_ids.iter().any(|id| id == peer_id) {
                let remaining: Vec<String> = snap
                    .multiroom_peer_ids
                    .into_iter()
                    .filter(|id| id != peer_id)
                    .collect();
                if remaining.is_empty() {
                    let _ = ipc_request(
                        "disconnect",
                        serde_json::json!({}),
                        None,
                        Duration::from_secs(6),
                    );
                } else {
                    let _ = ipc_request(
                        "connect",
                        serde_json::json!({ "peers": remaining, "keep_local": snap.keep_local }),
                        None,
                        Duration::from_secs(12),
                    );
                }
            } else if snap.connected_peer == peer_id {
                let _ = ipc_request(
                    "disconnect",
                    serde_json::json!({}),
                    None,
                    Duration::from_secs(6),
                );
            } else {
                let _ = ipc_request(
                    "connect",
                    serde_json::json!({ "peer": peer_id }),
                    None,
                    Duration::from_secs(10),
                );
            }
        } else {
            let st = lock_or_recover(&ctrl.state).clone();
            let active_multi: Vec<String> = st
                .multiroom_peers
                .iter()
                .map(|s| s.peer_id.clone())
                .collect();
            if st.is_multiroom() && active_multi.iter().any(|id| id == peer_id) {
                let remaining: Vec<String> = active_multi
                    .into_iter()
                    .filter(|id| id != peer_id)
                    .collect();
                let target_peers: Vec<Peer> = peers
                    .into_iter()
                    .filter(|p| remaining.contains(&p.id))
                    .collect();
                if target_peers.is_empty() {
                    let _ = ctrl.disconnect(false, None, true, Some(true), false, false);
                } else {
                    let _ = ctrl.connect_multi(
                        &target_peers,
                        ConnectOptions {
                            keep_local: st.keep_local,
                            notify_user: Some(true),
                            by: "tray".to_string(),
                            ..Default::default()
                        },
                    );
                }
            } else if st.connected_peer == peer_id {
                let _ = ctrl.disconnect(false, None, true, Some(true), false, false);
            } else if let Some(peer) = peers.iter().find(|p| p.id == peer_id) {
                let _ = ctrl.connect(
                    peer,
                    ConnectOptions {
                        notify_user: Some(true),
                        by: "tray".to_string(),
                        ..Default::default()
                    },
                );
            }
        }
        return;
    }
    if let Some(peer_id) = id_str.strip_prefix("multiroom_toggle:") {
        if external {
            let snap = collect_tray_snapshot(daemon);
            let mut active_ids = if !snap.multiroom_peer_ids.is_empty() {
                snap.multiroom_peer_ids
            } else if !snap.connected_peer.is_empty() {
                vec![snap.connected_peer]
            } else {
                Vec::new()
            };
            if active_ids.iter().any(|x| x == peer_id) {
                active_ids.retain(|x| x != peer_id);
            } else {
                active_ids.push(peer_id.to_string());
            }
            if active_ids.is_empty() {
                let _ = ipc_request(
                    "disconnect",
                    serde_json::json!({}),
                    None,
                    Duration::from_secs(6),
                );
            } else {
                let _ = ipc_request(
                    "connect",
                    serde_json::json!({ "peers": active_ids, "keep_local": snap.keep_local }),
                    None,
                    Duration::from_secs(12),
                );
            }
        } else {
            let st = lock_or_recover(&ctrl.state).clone();
            let mut active_ids: Vec<String> = if !st.multiroom_peers.is_empty() {
                st.multiroom_peers
                    .iter()
                    .map(|s| s.peer_id.clone())
                    .collect()
            } else if !st.connected_peer.is_empty() {
                vec![st.connected_peer.clone()]
            } else {
                Vec::new()
            };
            if active_ids.contains(&peer_id.to_string()) {
                active_ids.retain(|x| x != peer_id);
            } else {
                active_ids.push(peer_id.to_string());
            }
            let target_peers: Vec<Peer> = peers
                .into_iter()
                .filter(|p| active_ids.contains(&p.id))
                .collect();
            if target_peers.is_empty() {
                let _ = ctrl.disconnect(false, None, true, Some(true), false, false);
            } else {
                let _ = ctrl.connect_multi(
                    &target_peers,
                    ConnectOptions {
                        keep_local: st.keep_local,
                        notify_user: Some(true),
                        by: "tray".to_string(),
                        ..Default::default()
                    },
                );
            }
        }
        return;
    }
    if id_str == "multiroom_keep_local" {
        if external {
            let snap = collect_tray_snapshot(daemon);
            if !snap.multiroom_peer_ids.is_empty() {
                let _ = ipc_request(
                    "connect",
                    serde_json::json!({
                        "peers": snap.multiroom_peer_ids,
                        "keep_local": !snap.keep_local,
                    }),
                    None,
                    Duration::from_secs(12),
                );
            }
        } else {
            let st = lock_or_recover(&ctrl.state).clone();
            let new_keep = !st.keep_local;
            let active_ids: Vec<String> = st
                .multiroom_peers
                .iter()
                .map(|s| s.peer_id.clone())
                .collect();
            let target_peers: Vec<Peer> = peers
                .into_iter()
                .filter(|p| active_ids.contains(&p.id))
                .collect();
            if !target_peers.is_empty() {
                let _ = ctrl.connect_multi(
                    &target_peers,
                    ConnectOptions {
                        keep_local: new_keep,
                        notify_user: Some(true),
                        by: "tray".to_string(),
                        ..Default::default()
                    },
                );
            }
        }
        return;
    }
    if id_str == "multiroom_broadcast_all" {
        if !peers.is_empty() {
            if external {
                let snap = collect_tray_snapshot(daemon);
                let all_ids: Vec<String> = peers.into_iter().map(|p| p.id).collect();
                let _ = ipc_request(
                    "connect",
                    serde_json::json!({ "peers": all_ids, "keep_local": snap.keep_local }),
                    None,
                    Duration::from_secs(12),
                );
            } else {
                let st = lock_or_recover(&ctrl.state).clone();
                let _ = ctrl.connect_multi(
                    &peers,
                    ConnectOptions {
                        keep_local: st.keep_local,
                        notify_user: Some(true),
                        by: "tray".to_string(),
                        ..Default::default()
                    },
                );
            }
        }
        return;
    }
    if let Some(app_name) = id_str.strip_prefix("app_route:") {
        if external {
            let snap = collect_tray_snapshot(daemon);
            let already = snap.routed_apps_lower.contains(&app_name.to_lowercase());
            let target = if already { "local" } else { "remote" };
            let _ = ipc_request(
                "route",
                serde_json::json!({ "app": app_name, "target": target, "save": false }),
                None,
                Duration::from_secs(4),
            );
        } else {
            let st = lock_or_recover(&ctrl.state).clone();
            let already = st.routed_apps.contains_key(&app_name.to_lowercase());
            if already {
                let _ = ctrl.route_app(app_name, Some("local"), false);
            } else {
                let _ = ctrl.route_app(app_name, Some("remote"), false);
            }
        }
        return;
    }
    if id_str == "mic_send_toggle" {
        if external {
            let snap = collect_tray_snapshot(daemon);
            let payload = if snap.mic_active && snap.mic_direction == "send" {
                serde_json::json!({ "action": "off" })
            } else {
                serde_json::json!({ "action": "enable", "direction": "send" })
            };
            let _ = ipc_request("mic", payload, None, Duration::from_secs(5));
        } else {
            let st = lock_or_recover(&ctrl.state).clone();
            if !st.connected_source.is_empty() && st.mic_direction == "send" {
                let _ = ctrl.disable_mic();
            } else {
                let _ = ctrl.enable_mic("send");
            }
        }
        return;
    }
    if id_str == "mic_recv_toggle" {
        if external {
            let snap = collect_tray_snapshot(daemon);
            let payload = if snap.mic_active && snap.mic_direction == "receive" {
                serde_json::json!({ "action": "off" })
            } else {
                serde_json::json!({ "action": "enable", "direction": "receive" })
            };
            let _ = ipc_request("mic", payload, None, Duration::from_secs(5));
        } else {
            let st = lock_or_recover(&ctrl.state).clone();
            if !st.connected_source.is_empty() && st.mic_direction == "receive" {
                let _ = ctrl.disable_mic();
            } else {
                let _ = ctrl.enable_mic("receive");
            }
        }
        return;
    }
    if id_str == "mic_stop" {
        if external {
            let _ = ipc_request(
                "mic",
                serde_json::json!({ "action": "off" }),
                None,
                Duration::from_secs(5),
            );
        } else {
            let _ = ctrl.disable_mic();
        }
        return;
    }
    if let Some(pct_str) = id_str.strip_prefix("vol_set:") {
        if let Ok(pct) = pct_str.parse::<u32>() {
            if external {
                let _ = ipc_request(
                    "volume",
                    serde_json::json!({ "volume": pct }),
                    None,
                    Duration::from_secs(2),
                );
            } else {
                let _ = ctrl.set_volume(Some(pct), None, true);
            }
        }
        return;
    }
    if id_str == "vol_mute_toggle" {
        if external {
            let cur_mute = ipc_request(
                "status",
                serde_json::json!({}),
                None,
                Duration::from_millis(600),
            )
            .ok()
            .and_then(|v| {
                v.get("volume")
                    .and_then(|vol| vol.get("mute"))
                    .and_then(|b| b.as_bool())
            })
            .unwrap_or(false);
            let _ = ipc_request(
                "volume",
                serde_json::json!({ "mute": !cur_mute }),
                None,
                Duration::from_secs(2),
            );
        } else {
            let v = ctrl.get_volume();
            let cur_mute = v.get("mute").and_then(|x| x.as_bool()).unwrap_or(false);
            let _ = ctrl.set_volume(None, Some(!cur_mute), true);
        }
    }
}

fn copy_text_to_clipboard(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "windows") {
        &[("clip.exe", &[])]
    } else if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    for (bin, args) in candidates {
        let mut cmd = Command::new(bin);
        cmd.args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        soundhop_core::util::close_fds_pre_exec(&mut cmd);
        if let Ok(mut child) = cmd.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if let Ok(status) = child.wait() {
                if status.success() {
                    return true;
                }
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn compute_menu_signature(
    peers: &[Peer],
    streams: &[serde_json::Value],
    connected_peer: &str,
    connected_name: &str,
    multiroom_peer_ids: &[String],
    sharing_enabled: bool,
    auto_enabled: bool,
    keep_local: bool,
    mic_active: bool,
    mic_direction: &str,
    android_active: bool,
    android_paused_for_bluetooth: bool,
    pending_pair_requests: &[PendingPairRequest],
    web_broadcast_active: bool,
    web_client_count: usize,
    web_primary_url: &str,
) -> String {
    let peer_sig: Vec<String> = peers
        .iter()
        .map(|p| format!("{}:{}:{}:{}", p.id, p.name, p.host, p.port))
        .collect();
    let app_sig: Vec<String> = streams
        .iter()
        .map(|a| {
            let name = a.get("app_name").and_then(|v| v.as_str()).unwrap_or("");
            let media = a.get("media_name").and_then(|v| v.as_str()).unwrap_or("");
            let remote = a
                .get("is_remote")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let rule = a.get("routed_rule").and_then(|v| v.as_str()).unwrap_or("");
            format!("{name}:{media}:{remote}:{rule}")
        })
        .collect();
    let mut sorted_multi: Vec<&str> = multiroom_peer_ids.iter().map(String::as_str).collect();
    sorted_multi.sort_unstable();
    let pair_sig: Vec<String> = pending_pair_requests
        .iter()
        .map(|r| format!("{}:{}", r.request_id, r.sas_code))
        .collect();
    format!(
        "peers={}|apps={}|conn={}|cname={}|multi={}|share={}|auto={}|keep={}|mic_on={}|mic={}|and={}:{}|pair={}|web={}:{}:{}",
        peer_sig.join(","),
        app_sig.join(","),
        connected_peer,
        connected_name,
        sorted_multi.join(","),
        sharing_enabled,
        auto_enabled,
        keep_local,
        mic_active,
        mic_direction,
        android_active,
        android_paused_for_bluetooth,
        pair_sig.join(","),
        web_broadcast_active,
        web_client_count,
        web_primary_url,
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_tray_icon_badges() {
        for state in [
            TrayBadgeState::Idle,
            TrayBadgeState::Sharing,
            TrayBadgeState::Connected,
            TrayBadgeState::MultiRoom,
            TrayBadgeState::Error,
        ] {
            let _icon = build_tray_icon(state);
        }
    }

    #[test]
    fn test_tray_menu_labels_avoid_gtk_mnemonics() {
        let src = include_str!("tray.rs");
        let prod_src = src.split("#[cfg(test)]").next().unwrap_or(src);
        for forbidden in [
            "Volume & Mute",
            "Settings & Routing",
            "Android Audio & Wi-Fi",
        ] {
            assert!(
                !prod_src.contains(forbidden),
                "Tray menu must not contain single '&' mnemonic string: {forbidden}"
            );
        }
    }

    #[test]
    fn test_compute_menu_signature_tracks_apps_and_android() {
        let s1 = compute_menu_signature(
            &[],
            &[],
            "",
            "",
            &[],
            false,
            false,
            false,
            false,
            "",
            false,
            false,
            &[],
            false,
            0,
            "",
        );
        let s2 = compute_menu_signature(
            &[],
            &[serde_json::json!({
                "app_name": "spotify",
                "media_name": "Track 1",
                "is_remote": true,
                "routed_rule": "remote"
            })],
            "",
            "",
            &[],
            false,
            false,
            false,
            false,
            "",
            false,
            false,
            &[],
            false,
            0,
            "",
        );
        let s3 = compute_menu_signature(
            &[],
            &[],
            "",
            "",
            &[],
            false,
            false,
            false,
            false,
            "",
            true,
            false,
            &[],
            false,
            0,
            "",
        );
        let s4 = compute_menu_signature(
            &[],
            &[],
            "",
            "",
            &[],
            false,
            false,
            false,
            false,
            "",
            false,
            true,
            &[],
            false,
            0,
            "",
        );
        assert_ne!(s1, s2);
        assert_ne!(s1, s3);
        assert_ne!(s1, s4);
    }

    #[test]
    fn test_compute_menu_signature_tracks_multiroom_mic_active_and_connected_name() {
        let base = compute_menu_signature(
            &[],
            &[],
            "peer-1",
            "Living Room",
            &["peer-1".to_string(), "peer-2".to_string()],
            false,
            false,
            false,
            false,
            "send",
            false,
            false,
            &[],
            false,
            0,
            "",
        );
        // Same count of multiroom peers, different peer IDs
        let diff_multi = compute_menu_signature(
            &[],
            &[],
            "peer-1",
            "Living Room",
            &["peer-1".to_string(), "peer-3".to_string()],
            false,
            false,
            false,
            false,
            "send",
            false,
            false,
            &[],
            false,
            0,
            "",
        );
        assert_ne!(base, diff_multi);

        // Same mic_direction, different mic_active
        let diff_mic = compute_menu_signature(
            &[],
            &[],
            "peer-1",
            "Living Room",
            &["peer-1".to_string(), "peer-2".to_string()],
            false,
            false,
            false,
            true,
            "send",
            false,
            false,
            &[],
            false,
            0,
            "",
        );
        assert_ne!(base, diff_mic);

        // Different connected_name
        let diff_name = compute_menu_signature(
            &[],
            &[],
            "peer-1",
            "Kitchen",
            &["peer-1".to_string(), "peer-2".to_string()],
            false,
            false,
            false,
            false,
            "send",
            false,
            false,
            &[],
            false,
            0,
            "",
        );
        assert_ne!(base, diff_name);
    }

    #[test]
    fn test_format_tray_tooltip_reflects_live_state() {
        let mut st = soundhop_core::state::State::default();
        let mut cfg = soundhop_core::config::Config::default();

        // Idle
        cfg.sharing.enabled = false;
        let idle = TrayMenuSnapshot::from_parts(
            Vec::new(),
            Vec::new(),
            st.clone(),
            cfg.clone(),
            false,
            Vec::new(),
        );
        assert_eq!(format_tray_tooltip(&idle), "SoundHop — Idle");

        // Sharing speakers
        cfg.sharing.enabled = true;
        let sharing = TrayMenuSnapshot::from_parts(
            Vec::new(),
            Vec::new(),
            st.clone(),
            cfg.clone(),
            false,
            Vec::new(),
        );
        assert_eq!(format_tray_tooltip(&sharing), "SoundHop — Sharing speakers");

        // Receiving phone audio
        let phone = TrayMenuSnapshot::from_parts(
            Vec::new(),
            Vec::new(),
            st.clone(),
            cfg.clone(),
            true,
            Vec::new(),
        );
        assert_eq!(
            format_tray_tooltip(&phone),
            "SoundHop — Receiving phone audio"
        );

        // Pending pair request takes priority in tooltip
        let pending = vec![PendingPairRequest {
            request_id: "req-1".to_string(),
            device_id: "dev-1".to_string(),
            display_name: "Studio Laptop".to_string(),
            platform: "linux".to_string(),
            remote_addr: "192.168.1.42:51234".to_string(),
            fingerprint: "aa:bb:cc:dd".to_string(),
            sas_code: "482-913".to_string(),
            created_at: 100.0,
            expires_at: 160.0,
            outgoing: false,
        }];
        let pair_snap = TrayMenuSnapshot::from_parts(
            Vec::new(),
            Vec::new(),
            st.clone(),
            cfg.clone(),
            false,
            pending,
        );
        assert_eq!(
            format_tray_tooltip(&pair_snap),
            "SoundHop — Pair request from Studio Laptop (Code: 482-913)"
        );

        // Streaming to a single peer
        st.connected_peer = "peer-1".to_string();
        st.connected_name = "Living Room".to_string();
        st.connected_sink = "sink-1".to_string();
        let streaming = TrayMenuSnapshot::from_parts(
            Vec::new(),
            Vec::new(),
            st.clone(),
            cfg.clone(),
            false,
            Vec::new(),
        );
        assert_eq!(
            format_tray_tooltip(&streaming),
            "SoundHop — Streaming to Living Room"
        );

        // Long peer name is truncated safely within Windows szTip limits
        st.connected_name = "A".repeat(160);
        let long_tip = format_tray_tooltip(&TrayMenuSnapshot::from_parts(
            Vec::new(),
            Vec::new(),
            st,
            cfg,
            false,
            Vec::new(),
        ));
        assert!(long_tip.chars().count() <= 120);
        assert!(long_tip.ends_with("..."));
    }

    #[test]
    fn test_resolve_gui_executable_prefers_sibling_gui_on_windows() {
        let dir = std::env::temp_dir().join(format!("soundhop-tray-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cli_exe = dir.join("soundhop.exe");
        let gui_exe = dir.join("soundhop-gui.exe");
        let _ = std::fs::write(&cli_exe, b"");

        // Without sibling soundhop-gui.exe -> falls back to current_exe
        let _ = std::fs::remove_file(&gui_exe);
        assert_eq!(resolve_gui_executable_from(&cli_exe), cli_exe);

        // With sibling soundhop-gui.exe -> prefers soundhop-gui.exe on Windows
        let _ = std::fs::write(&gui_exe, b"");
        #[cfg(target_os = "windows")]
        assert_eq!(resolve_gui_executable_from(&cli_exe), gui_exe);
        #[cfg(not(target_os = "windows"))]
        assert_eq!(resolve_gui_executable_from(&cli_exe), cli_exe);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_web_broadcast_tray_menu_snapshot_signature_and_tooltip() {
        use soundhop_core::web::WebClientInfo;

        let st = soundhop_core::state::State::default();
        let mut cfg = soundhop_core::config::Config::default();
        cfg.sharing.enabled = false;

        let inactive = TrayMenuSnapshot::from_parts_with_web(
            Vec::new(),
            Vec::new(),
            st.clone(),
            cfg.clone(),
            false,
            Vec::new(),
            WebBroadcastStatus::default(),
        );
        assert!(!inactive.web_broadcast_active);
        assert_eq!(inactive.badge, TrayBadgeState::Idle);
        let inactive_items = web_broadcast_menu_items(&inactive);
        assert_eq!(inactive_items.len(), 1);
        assert_eq!(inactive_items[0].0, "toggle_web_broadcast");
        assert_eq!(inactive_items[0].1, "Web Broadcast (Listen on Phone)");
        assert_eq!(inactive_items[0].3, Some(false));

        let active_one = TrayMenuSnapshot::from_parts_with_web(
            Vec::new(),
            Vec::new(),
            st.clone(),
            cfg.clone(),
            false,
            Vec::new(),
            WebBroadcastStatus {
                active: true,
                http_port: 4717,
                webrtc_udp_port: 4718,
                urls: vec!["http://192.168.1.42:4717/#t=tok1".to_string()],
                localhost_url: "http://localhost:4717/#t=tok1".to_string(),
                token_required: true,
                token: Some("tok1".to_string()),
                clients: vec![WebClientInfo {
                    id: "c1".to_string(),
                    remote_addr: "192.168.1.99:12345".to_string(),
                    transport: "webrtc".to_string(),
                    user_agent: "Chrome".to_string(),
                    connected_since: 1.0,
                    bytes_sent: 512,
                    rtt_ms: Some(9.0),
                    dropped_frames: 0,
                }],
                adb_reversed_serials: Vec::new(),
                keep_local: true,
                pipeline_running: true,
                capture_source: "soundhop_web_broadcast.monitor".to_string(),
            },
        );
        assert!(active_one.web_broadcast_active);
        assert_eq!(active_one.badge, TrayBadgeState::Sharing);
        assert_ne!(inactive.signature, active_one.signature);
        assert_eq!(
            format_tray_tooltip(&active_one),
            "SoundHop — Web Broadcast (1 listener)"
        );

        let active_items = web_broadcast_menu_items(&active_one);
        assert_eq!(active_items.len(), 3);
        assert_eq!(active_items[0].0, "toggle_web_broadcast");
        assert_eq!(active_items[0].1, "Web Broadcast (Listen on Phone)");
        assert_eq!(active_items[0].3, Some(true));
        assert_eq!(active_items[1].0, "copy_web_url");
        assert_eq!(active_items[1].1, "Copy Listen URL");
        assert!(active_items[1].2);
        assert_eq!(active_items[2].0, "noop_web_listeners");
        assert_eq!(active_items[2].1, "Web Listeners: 1");
        assert!(!active_items[2].2);

        // Token rotation updates signature even with same listener count
        let mut rotated_status = WebBroadcastStatus {
            active: true,
            http_port: 4717,
            webrtc_udp_port: 4718,
            urls: vec!["http://192.168.1.42:4717/#t=tok2".to_string()],
            localhost_url: "http://localhost:4717/#t=tok2".to_string(),
            token_required: true,
            token: Some("tok2".to_string()),
            clients: Vec::new(),
            adb_reversed_serials: Vec::new(),
            keep_local: true,
            pipeline_running: false,
            capture_source: String::new(),
        };
        let active_zero = TrayMenuSnapshot::from_parts_with_web(
            Vec::new(),
            Vec::new(),
            st.clone(),
            cfg.clone(),
            false,
            Vec::new(),
            rotated_status.clone(),
        );
        assert_ne!(active_one.signature, active_zero.signature);
        assert_eq!(
            format_tray_tooltip(&active_zero),
            "SoundHop — Web Broadcast (0 listeners)"
        );

        rotated_status.urls = vec!["http://192.168.1.42:4717/#t=tok3".to_string()];
        let active_rotated = TrayMenuSnapshot::from_parts_with_web(
            Vec::new(),
            Vec::new(),
            st,
            cfg,
            false,
            Vec::new(),
            rotated_status,
        );
        assert_ne!(active_zero.signature, active_rotated.signature);
    }
}

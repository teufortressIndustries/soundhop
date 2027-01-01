//! Native system tray menu snapshot collection, builder, tooltip, and signature hashing.

use std::collections::HashSet;
use std::time::Duration;

use muda::{CheckMenuItem, Menu, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use soundhop_core::controller::Controller;
use soundhop_core::daemon::Daemon;
use soundhop_core::discovery::Peer;
use soundhop_core::ipc::request as ipc_request;
use soundhop_core::pairing::PendingPairRequest;
use soundhop_core::web::WebBroadcastStatus;

use crate::lock_or_recover;

use super::{daemon_peers, is_external_daemon, TrayBadgeState};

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
pub(super) struct TrayMenuSnapshot {
    pub(super) peers: Vec<Peer>,
    pub(super) streams: Vec<serde_json::Value>,
    pub(super) connected: bool,
    pub(super) multiroom: bool,
    pub(super) connected_peer: String,
    pub(super) connected_name: String,
    pub(super) connected_host: String,
    pub(super) multiroom_peer_ids: Vec<String>,
    pub(super) keep_local: bool,
    pub(super) sharing_enabled: bool,
    pub(super) auto_enabled: bool,
    pub(super) mic_active: bool,
    pub(super) mic_direction: String,
    pub(super) routed_apps_lower: HashSet<String>,
    pub(super) android_active: bool,
    pub(super) android_paused_for_bluetooth: bool,
    pub(super) android_bluetooth_device: String,
    pub(super) pending_pair_requests: Vec<PendingPairRequest>,
    pub(super) web_broadcast_active: bool,
    pub(super) web_urls: Vec<String>,
    pub(super) web_localhost_url: String,
    pub(super) web_client_count: usize,
    pub(super) badge: TrayBadgeState,
    pub(super) signature: String,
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
    pub(super) fn from_parts(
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

    pub(super) fn from_parts_with_web(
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

    pub(super) fn set_android_bluetooth_pause(&mut self, paused: bool, bt_device: String) {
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

pub(super) fn web_broadcast_menu_items(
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

pub(super) fn build_tray_menu_from_snapshot(snap: &TrayMenuSnapshot) -> Menu {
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

pub(super) fn format_tray_tooltip(snap: &TrayMenuSnapshot) -> String {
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

pub(super) fn collect_tray_snapshot(daemon: &Daemon) -> TrayMenuSnapshot {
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

#[allow(clippy::too_many_arguments)]
pub(super) fn compute_menu_signature(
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

//! Plain-language UI state snapshots, view models, and status hydration.

use std::collections::HashSet;
use std::time::Instant;

use soundhop_core::android::{AdbDevice, ToolStatus};
use soundhop_core::config::Config;
use soundhop_core::controller::Controller;
use soundhop_core::discovery::Peer;
use soundhop_core::pairing::{PendingPairRequest, TrustedPeer};
use soundhop_core::state::{ActivePeerSession, KnownAndroidDevice, State};
use soundhop_core::telemetry::TelemetrySnapshot;
use soundhop_core::transport::GstreamerRuntimeStatus;
use soundhop_core::util::{is_own_non_loopback_ip, is_private_address};

use crate::lock_or_recover;

#[derive(Debug, Clone, PartialEq)]
pub struct PeerView {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub platform: String,
    pub security: String,
    pub rtt_ms: Option<f64>,
    pub online: bool,
    pub paired: bool,
}

impl PeerView {
    pub fn signal_label(&self) -> &'static str {
        if !self.online {
            return "Saved (offline)";
        }
        match self.rtt_ms {
            Some(r) if r < 8.0 => "Excellent signal",
            Some(r) if r < 25.0 => "Good signal",
            Some(_) => "Fair signal",
            None => "Ready to connect",
        }
    }

    pub fn platform_label(&self) -> &'static str {
        if self.platform.eq_ignore_ascii_case("windows") {
            "Windows"
        } else {
            "Linux"
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppStreamView {
    pub app_name: String,
    pub media_name: String,
    pub is_remote: bool,
    pub routed_rule: String,
    pub persistent: bool,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct WebClientView {
    pub id: String,
    pub remote_addr: String,
    pub transport: String,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub connected_since: f64,
    #[serde(default)]
    pub bytes_sent: u64,
    #[serde(default)]
    pub rtt_ms: Option<f64>,
    #[serde(default)]
    pub dropped_frames: u32,
}

#[derive(Debug, Clone)]
pub struct GuiToast {
    pub message: String,
    pub is_error: bool,
    pub created_at: Instant,
}

#[derive(Debug, Clone)]
pub struct GuiSnapshot {
    pub daemon_connected: bool,
    pub config: Config,
    pub connected: bool,
    pub multiroom: bool,
    pub connected_peer_id: String,
    pub connected_name: String,
    pub connected_host: String,
    pub connected_port: u16,
    pub connected_duration: String,
    pub multiroom_peers: Vec<ActivePeerSession>,
    pub keep_local: bool,
    pub sharing_enabled: bool,
    pub auto_connect: bool,
    pub auto_paused: bool,
    pub volume_level: u32,
    pub volume_muted: bool,
    pub mic_enabled: bool,
    pub mic_direction: String,
    pub peers: Vec<PeerView>,
    pub apps: Vec<AppStreamView>,
    pub audio_active: bool,
    pub audio_dbfs: f32,
    pub audio_peak: f32,
    pub rtt_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub android_tools: ToolStatus,
    pub android_devices: Vec<AdbDevice>,
    pub android_history: Vec<KnownAndroidDevice>,
    pub android_session_active: bool,
    pub android_session_device: String,
    pub android_paused_for_bluetooth: bool,
    pub android_bluetooth_device: String,
    pub android_installing: bool,
    pub android_starting: bool,
    pub firewall_kind: String,
    pub firewall_active: bool,
    pub firewall_detail: String,
    pub firewall_ports_allowed: Option<bool>,
    pub service_running: bool,
    pub service_enabled: bool,
    pub autostart_installed: bool,
    pub diagnostics_running: bool,
    pub diagnostics_summary: Option<String>,
    pub diagnostics_healthy: Option<bool>,
    pub bug_report_json: Option<String>,
    pub bug_report_path: Option<String>,
    pub busy_message: Option<String>,
    pub refreshing_peers: bool,
    pub refreshing_android: bool,
    pub pending_peer_id: Option<String>,
    pub show_onboarding: bool,
    pub listener_security: String,
    pub paired_peer_count: usize,
    pub trusted_peers: Vec<TrustedPeer>,
    pub pending_pair_requests: Vec<PendingPairRequest>,
    pub audio_profile: String,
    pub connected_transport: String,
    pub jitter_buf_ms: Option<u16>,
    pub dropped_frames: Option<u32>,
    pub gstreamer_status: Option<GstreamerRuntimeStatus>,
    pub gstreamer_error: Option<String>,
    pub adb_ready: bool,
    pub scrcpy_ready: bool,
    pub web_broadcast_active: bool,
    pub web_http_port: u16,
    pub web_webrtc_port: u16,
    pub web_urls: Vec<String>,
    pub web_localhost_url: String,
    pub web_token: Option<String>,
    pub web_token_required: bool,
    pub web_clients: Vec<WebClientView>,
    pub web_adb_reversed: Vec<String>,
    pub web_keep_local: bool,
    pub hydrated: bool,
}

impl GuiSnapshot {
    pub fn from_controller(controller: &Controller) -> Self {
        let cfg = lock_or_recover(&controller.config).clone();
        let st = lock_or_recover(&controller.state).clone();
        let web_st = controller.web_broadcast_status();
        let android_st = controller.android_session.status();
        let android_paused_for_bluetooth = android_st
            .get("paused_for_bluetooth")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let android_bluetooth_device = android_st
            .get("bluetooth_device")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let trusted_peers = redact_trusted_peers(controller.trusted_peers());
        let pending_pair_requests = controller.pending_pair_requests();
        let mut paired_ids: HashSet<String> = st.paired_peers.keys().cloned().collect();
        for tp in &trusted_peers {
            paired_ids.insert(tp.device_id.clone());
        }

        Self {
            daemon_connected: false,
            show_onboarding: !cfg.ui.onboarding_completed && st.known_peers.is_empty(),
            listener_security: st.listener_security.clone(),
            paired_peer_count: paired_ids.len(),
            trusted_peers,
            pending_pair_requests,
            audio_profile: cfg.audio.profile.clone(),
            config: cfg.clone(),
            connected: st.is_connected(),
            multiroom: st.is_multiroom(),
            connected_peer_id: st.connected_peer.clone(),
            connected_name: st.connected_name.clone(),
            connected_host: st.connected_host.clone(),
            connected_port: st.connected_port,
            connected_duration: String::new(),
            multiroom_peers: st.multiroom_peers.clone(),
            keep_local: st.keep_local,
            sharing_enabled: cfg.sharing.enabled || st.listener_module > 0,
            auto_connect: cfg.connection.auto_connect,
            auto_paused: st.auto_paused,
            volume_level: 100,
            volume_muted: false,
            mic_enabled: !st.connected_source.is_empty(),
            mic_direction: st.mic_direction.clone(),
            peers: Vec::new(),
            apps: Vec::new(),
            audio_active: false,
            audio_dbfs: -60.0,
            audio_peak: 0.0,
            rtt_ms: None,
            jitter_ms: None,
            android_tools: ToolStatus {
                scrcpy_path: None,
                scrcpy_version: String::new(),
                adb_path: None,
                adb_version: String::new(),
                is_managed: false,
            },
            android_devices: Vec::new(),
            android_history: parse_android_history(controller.android_history()),
            android_session_active: st.android_active,
            android_session_device: st.android_model,
            android_paused_for_bluetooth,
            android_bluetooth_device,
            android_installing: false,
            android_starting: false,
            firewall_kind: "none".to_string(),
            firewall_active: false,
            firewall_detail: String::new(),
            firewall_ports_allowed: None,
            service_running: false,
            service_enabled: false,
            autostart_installed: false,
            diagnostics_running: false,
            diagnostics_summary: None,
            diagnostics_healthy: None,
            bug_report_json: None,
            bug_report_path: None,
            busy_message: None,
            refreshing_peers: false,
            refreshing_android: false,
            pending_peer_id: None,
            connected_transport: String::new(),
            jitter_buf_ms: None,
            dropped_frames: None,
            gstreamer_status: None,
            gstreamer_error: None,
            adb_ready: false,
            scrcpy_ready: false,
            web_broadcast_active: web_st.active,
            web_http_port: web_st.http_port,
            web_webrtc_port: web_st.webrtc_udp_port,
            web_urls: web_st.urls,
            web_localhost_url: web_st.localhost_url,
            web_token: web_st.token,
            web_token_required: if web_st.active {
                web_st.token_required
            } else {
                cfg.sharing.web_require_token
            },
            web_clients: web_st
                .clients
                .into_iter()
                .map(|c| WebClientView {
                    id: c.id,
                    remote_addr: c.remote_addr,
                    transport: c.transport,
                    user_agent: c.user_agent,
                    connected_since: c.connected_since,
                    bytes_sent: c.bytes_sent,
                    rtt_ms: c.rtt_ms,
                    dropped_frames: c.dropped_frames,
                })
                .collect(),
            web_adb_reversed: if web_st.active || !web_st.adb_reversed_serials.is_empty() {
                web_st.adb_reversed_serials
            } else {
                st.web_adb_reverse_serials
            },
            web_keep_local: if web_st.active {
                web_st.keep_local
            } else {
                cfg.sharing.web_keep_local
            },
            hydrated: false,
        }
    }

    pub fn output_headline(&self) -> String {
        if self.multiroom && !self.multiroom_peers.is_empty() {
            format!("Playing on {} speakers", self.multiroom_peers.len())
        } else if self.connected && !self.connected_name.is_empty() {
            format!("Playing on {}", self.connected_name)
        } else {
            "Playing on This Device".to_string()
        }
    }

    pub fn output_subtitle(&self) -> String {
        if self.multiroom && !self.multiroom_peers.is_empty() {
            let names: Vec<&str> = self
                .multiroom_peers
                .iter()
                .map(|p| p.name.as_str())
                .collect();
            if self.keep_local {
                format!("{} + This device", names.join(", "))
            } else {
                names.join(", ")
            }
        } else if self.connected {
            if let Some(rtt) = self.rtt_ms {
                if rtt < 15.0 {
                    "Connected • Great signal".to_string()
                } else {
                    "Connected • Wireless audio active".to_string()
                }
            } else {
                "Connected • Streaming wirelessly".to_string()
            }
        } else if self.sharing_enabled {
            format!(
                "Local speakers active • Visible as \"{}\"",
                self.config.device.name
            )
        } else {
            "Local speakers active".to_string()
        }
    }

    pub fn is_peer_connected(&self, peer_id: &str) -> bool {
        if self.multiroom_peers.iter().any(|p| p.peer_id == peer_id) {
            return true;
        }
        self.connected && self.connected_peer_id == peer_id
    }
}

pub(super) fn redact_trusted_peers(peers: Vec<TrustedPeer>) -> Vec<TrustedPeer> {
    peers
        .into_iter()
        .map(|mut p| {
            p.pairwise_secret = [0u8; 32];
            p
        })
        .collect()
}

pub(super) fn parse_trusted_peers_json(values: &[serde_json::Value]) -> Vec<TrustedPeer> {
    values
        .iter()
        .filter_map(|v| {
            let device_id = v.get("device_id")?.as_str()?.trim().to_string();
            if device_id.is_empty() || device_id == "lan-group" {
                return None;
            }
            let display_name = v
                .get("display_name")
                .and_then(|x| x.as_str())
                .unwrap_or(&device_id)
                .to_string();
            let mut ed25519_pub = [0u8; 32];
            if let Some(hex_str) = v.get("ed25519_pub_hex").and_then(|x| x.as_str()) {
                if hex_str.len() == 64 {
                    for (i, chunk) in hex_str.as_bytes().as_chunks::<2>().0.iter().enumerate() {
                        if let Ok(s) = std::str::from_utf8(chunk) {
                            if let Ok(b) = u8::from_str_radix(s, 16) {
                                ed25519_pub[i] = b;
                            }
                        }
                    }
                }
            }
            let fingerprint = v
                .get("fingerprint")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let paired_at = v.get("paired_at").and_then(|x| x.as_f64()).unwrap_or(0.0);
            Some(TrustedPeer {
                device_id,
                display_name,
                ed25519_pub,
                pairwise_secret: [0u8; 32],
                fingerprint,
                paired_at,
            })
        })
        .collect()
}

pub(super) fn parse_pending_pair_requests_json(
    values: &[serde_json::Value],
) -> Vec<PendingPairRequest> {
    values
        .iter()
        .filter_map(|v| serde_json::from_value::<PendingPairRequest>(v.clone()).ok())
        .collect()
}

pub(super) fn parse_android_history(values: Vec<serde_json::Value>) -> Vec<KnownAndroidDevice> {
    values
        .into_iter()
        .filter_map(|v| serde_json::from_value::<KnownAndroidDevice>(v).ok())
        .collect()
}

pub(super) fn sort_android_history(state: &State) -> Vec<KnownAndroidDevice> {
    let mut devs: Vec<KnownAndroidDevice> = state.known_android_devices.values().cloned().collect();
    devs.sort_by(|a, b| {
        b.last_connected
            .max(b.last_seen)
            .partial_cmp(&a.last_connected.max(a.last_seen))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    devs
}

pub fn security_friendly_label(mode: &str) -> &'static str {
    match mode {
        "psk" => "PIN-Paired Devices Only",
        "cookie" => "System Audio Cookie",
        "open" => "Open (No Check)",
        _ => "Home Wi-Fi (Automatic)",
    }
}

pub(super) struct RefreshUpdate {
    daemon_connected: bool,
    show_onboarding_initial: bool,
    config: Config,
    connected: bool,
    multiroom: bool,
    connected_peer_id: String,
    connected_name: String,
    connected_host: String,
    connected_port: u16,
    connected_duration: String,
    multiroom_peers: Vec<ActivePeerSession>,
    keep_local: bool,
    sharing_enabled: bool,
    auto_connect: bool,
    auto_paused: bool,
    volume_level: u32,
    volume_muted: bool,
    mic_enabled: bool,
    mic_direction: String,
    peers: Vec<PeerView>,
    apps: Vec<AppStreamView>,
    audio_active: bool,
    audio_dbfs: f32,
    audio_peak: f32,
    rtt_ms: Option<f64>,
    jitter_ms: Option<f64>,
    android_history: Vec<KnownAndroidDevice>,
    android_session_active: bool,
    android_session_device: String,
    android_paused_for_bluetooth: bool,
    android_bluetooth_device: String,
    listener_security: String,
    paired_peer_count: usize,
    trusted_peers: Vec<TrustedPeer>,
    pending_pair_requests: Vec<PendingPairRequest>,
    audio_profile: String,
    connected_transport: String,
    jitter_buf_ms: Option<u16>,
    dropped_frames: Option<u32>,
    adb_ready: Option<bool>,
    scrcpy_ready: Option<bool>,
    web_broadcast_active: bool,
    web_http_port: u16,
    web_webrtc_port: u16,
    web_urls: Vec<String>,
    web_localhost_url: String,
    web_token: Option<String>,
    web_token_required: bool,
    web_clients: Vec<WebClientView>,
    web_adb_reversed: Vec<String>,
    web_keep_local: bool,
}

impl RefreshUpdate {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn from_status(
        daemon_up: bool,
        cfg: Config,
        st: State,
        local_telem: TelemetrySnapshot,
        status_json: &serde_json::Value,
        apps_json: Vec<serde_json::Value>,
        live_peers: &[Peer],
        trusted_peers: Vec<TrustedPeer>,
        pending_pair_requests: Vec<PendingPairRequest>,
    ) -> Self {
        // Parse connection block
        let conn = status_json.get("connection").filter(|c| !c.is_null());
        let connected = conn.is_some();
        let multiroom = conn
            .and_then(|c| c.get("multiroom"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let connected_peer_id = conn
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
        let connected_port = conn
            .and_then(|c| c.get("port"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u16;
        let connected_duration = conn
            .and_then(|c| c.get("duration"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let keep_local = conn
            .and_then(|c| c.get("keep_local"))
            .and_then(|v| v.as_bool())
            .unwrap_or(st.keep_local);
        let multiroom_peers: Vec<ActivePeerSession> = conn
            .and_then(|c| c.get("multiroom_peers"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or(st.multiroom_peers.clone());
        let rtt_ms = conn.and_then(|c| c.get("rtt_ms")).and_then(|v| v.as_f64());
        let jitter_ms = conn
            .and_then(|c| c.get("jitter_ms"))
            .and_then(|v| v.as_f64());
        let connected_transport = conn
            .and_then(|c| c.get("transport"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let jitter_buf_ms = conn
            .and_then(|c| c.get("jitter_buf_ms"))
            .and_then(|v| v.as_u64())
            .and_then(|v| u16::try_from(v).ok());
        let dropped_frames = conn
            .and_then(|c| c.get("dropped_frames"))
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());

        // Volume
        let vol_obj = status_json.get("volume").filter(|v| !v.is_null());
        let volume_level = vol_obj
            .and_then(|v| v.get("level"))
            .and_then(|v| v.as_u64())
            .unwrap_or(100) as u32;
        let volume_muted = vol_obj
            .and_then(|v| v.get("mute"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Sharing & Auto
        let sharing_enabled = status_json
            .get("sharing")
            .and_then(|s| s.get("enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(cfg.sharing.enabled);
        let listener_security = status_json
            .get("sharing")
            .and_then(|s| s.get("listener_security"))
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(|| st.listener_security.clone());
        let auto_connect = status_json
            .get("auto")
            .and_then(|a| a.get("enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(cfg.connection.auto_connect);
        let auto_paused = status_json
            .get("auto")
            .and_then(|a| a.get("paused"))
            .and_then(|v| v.as_bool())
            .unwrap_or(st.auto_paused);

        // Mic
        let mic_enabled = conn
            .and_then(|c| c.get("with_mic"))
            .and_then(|v| v.as_bool())
            .unwrap_or(!st.connected_source.is_empty());
        let mic_direction = conn
            .and_then(|c| c.get("mic_direction"))
            .and_then(|v| v.as_str())
            .unwrap_or(&st.mic_direction)
            .to_string();

        // Android session
        let and_obj = status_json.get("android");
        let android_session_active = and_obj
            .and_then(|a| a.get("active"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let android_session_device = and_obj
            .and_then(|a| a.get("device_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let android_paused_for_bluetooth = and_obj
            .and_then(|a| a.get("paused_for_bluetooth"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let android_bluetooth_device = and_obj
            .and_then(|a| a.get("bluetooth_device"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let tools_obj = status_json.get("android_tools").filter(|v| !v.is_null());
        let adb_ready = tools_obj
            .and_then(|t| t.get("adb_ready"))
            .and_then(|v| v.as_bool());
        let scrcpy_ready = tools_obj
            .and_then(|t| t.get("scrcpy_ready"))
            .and_then(|v| v.as_bool());

        // Web Broadcast
        let web_obj = status_json.get("web_broadcast").filter(|v| !v.is_null());
        let web_broadcast_active = web_obj
            .and_then(|w| w.get("active"))
            .and_then(|v| v.as_bool())
            .unwrap_or(st.web_broadcast_active);
        let web_http_port = web_obj
            .and_then(|w| w.get("http_port"))
            .and_then(|v| v.as_u64())
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or(if web_broadcast_active { st.web_port } else { 0 });
        let web_webrtc_port = web_obj
            .and_then(|w| w.get("webrtc_udp_port"))
            .and_then(|v| v.as_u64())
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or(0);
        let web_urls: Vec<String> = web_obj
            .and_then(|w| w.get("urls"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let web_localhost_url = web_obj
            .and_then(|w| w.get("localhost_url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        // While inactive, status reports the *last started* session's cached settings,
        // which can be stale. The saved config is the source of truth in that case.
        let web_token_required = if web_broadcast_active {
            web_obj
                .and_then(|w| w.get("token_required"))
                .and_then(|v| v.as_bool())
                .unwrap_or(cfg.sharing.web_require_token)
        } else {
            cfg.sharing.web_require_token
        };
        let web_token = web_obj
            .and_then(|w| w.get("token"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from);
        let web_clients: Vec<WebClientView> = web_obj
            .and_then(|w| w.get("clients"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| serde_json::from_value::<WebClientView>(c.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        let web_adb_reversed: Vec<String> = web_obj
            .and_then(|w| w.get("adb_reversed_serials"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_else(|| st.web_adb_reverse_serials.clone());
        let web_keep_local = if web_broadcast_active {
            web_obj
                .and_then(|w| w.get("keep_local"))
                .and_then(|v| v.as_bool())
                .unwrap_or(cfg.sharing.web_keep_local)
        } else {
            cfg.sharing.web_keep_local
        };

        // Audio level (prefer local telemetry if active, else daemon snapshot)
        let daemon_audio = status_json.get("telemetry").and_then(|t| t.get("audio"));
        let (audio_active, audio_dbfs, audio_peak) = if local_telem.audio.active {
            (
                true,
                local_telem.audio.dbfs,
                local_telem
                    .audio
                    .peak_left
                    .max(local_telem.audio.peak_right),
            )
        } else if let Some(da) = daemon_audio {
            let active = da.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
            let dbfs = da.get("dbfs").and_then(|v| v.as_f64()).unwrap_or(-60.0) as f32;
            let pl = da.get("peak_left").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
            let pr = da.get("peak_right").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
            (active, dbfs, pl.max(pr))
        } else {
            (
                false,
                local_telem.audio.dbfs,
                local_telem
                    .audio
                    .peak_left
                    .max(local_telem.audio.peak_right),
            )
        };

        // Peers (merge live + remembered)
        let mut paired_ids: HashSet<String> =
            if let Some(arr) = status_json.get("paired_peers").and_then(|v| v.as_array()) {
                arr.iter()
                    .filter_map(|item| item.get("peer_id").and_then(|v| v.as_str()))
                    .filter(|pid| !pid.is_empty())
                    .map(String::from)
                    .collect()
            } else {
                st.paired_peers.keys().cloned().collect()
            };
        let trusted_peers = redact_trusted_peers(trusted_peers);
        for tp in &trusted_peers {
            if !tp.device_id.is_empty() {
                paired_ids.insert(tp.device_id.clone());
            }
        }
        let audio_profile = status_json
            .get("audio")
            .and_then(|a| a.get("profile"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| cfg.audio.profile.clone());
        let mut peer_views = Vec::new();
        let mut seen_ids = HashSet::new();
        for p in live_peers {
            if p.id == cfg.device.id || seen_ids.contains(&p.id) {
                continue;
            }
            if !is_private_address(&p.host) || is_own_non_loopback_ip(&p.host) {
                continue;
            }
            seen_ids.insert(p.id.clone());
            peer_views.push(PeerView {
                id: p.id.clone(),
                name: p.name.clone(),
                host: p.host.clone(),
                port: p.port,
                platform: p.platform.clone(),
                security: p.security.clone(),
                rtt_ms: p.rtt_ms,
                online: true,
                paired: paired_ids.contains(&p.id),
            });
        }
        for kp in st.known_peers.values() {
            if kp.id.is_empty()
                || kp.id == cfg.device.id
                || seen_ids.contains(&kp.id)
                || !is_private_address(&kp.host)
                || is_own_non_loopback_ip(&kp.host)
            {
                continue;
            }
            seen_ids.insert(kp.id.clone());
            let is_conn =
                connected_peer_id == kp.id || multiroom_peers.iter().any(|mp| mp.peer_id == kp.id);
            peer_views.push(PeerView {
                id: kp.id.clone(),
                name: kp.name.clone(),
                host: kp.host.clone(),
                port: kp.port,
                platform: kp.platform.clone(),
                security: kp.security.clone(),
                rtt_ms: if is_conn { rtt_ms } else { None },
                online: is_conn,
                paired: paired_ids.contains(&kp.id),
            });
        }

        // Apps
        let apps: Vec<AppStreamView> = apps_json
            .into_iter()
            .map(|a| {
                let id = a.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let app_name = a
                    .get("app_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("App")
                    .to_string();
                let media_name = a
                    .get("media_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let is_remote = a
                    .get("is_remote")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let routed_rule = a
                    .get("routed_rule")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let persistent = a
                    .get("persistent")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                AppStreamView {
                    app_name,
                    media_name,
                    is_remote,
                    routed_rule,
                    persistent,
                    active: id > 0,
                }
            })
            .collect();

        let show_onboarding_initial = !cfg.ui.onboarding_completed && st.known_peers.is_empty();
        let android_history = sort_android_history(&st);
        Self {
            daemon_connected: daemon_up,
            show_onboarding_initial,
            config: cfg,
            connected,
            multiroom,
            connected_peer_id,
            connected_name,
            connected_host,
            connected_port,
            connected_duration,
            multiroom_peers,
            keep_local,
            sharing_enabled,
            auto_connect,
            auto_paused,
            volume_level,
            volume_muted,
            mic_enabled,
            mic_direction,
            peers: peer_views,
            apps,
            audio_active,
            audio_dbfs,
            audio_peak,
            rtt_ms,
            jitter_ms,
            android_history,
            android_session_active,
            android_session_device,
            android_paused_for_bluetooth,
            android_bluetooth_device,
            listener_security,
            paired_peer_count: paired_ids.len(),
            trusted_peers,
            pending_pair_requests,
            audio_profile,
            connected_transport,
            jitter_buf_ms,
            dropped_frames,
            adb_ready,
            scrcpy_ready,
            web_broadcast_active,
            web_http_port,
            web_webrtc_port,
            web_urls,
            web_localhost_url,
            web_token,
            web_token_required,
            web_clients,
            web_adb_reversed,
            web_keep_local,
        }
    }

    pub(super) fn apply_to(self, guard: &mut GuiSnapshot, onboarding_reopened: bool) -> bool {
        let mut changed = !guard.hydrated;
        if !guard.hydrated && !onboarding_reopened {
            changed |= guard.show_onboarding != self.show_onboarding_initial;
            guard.show_onboarding = self.show_onboarding_initial;
        }
        changed |= guard.daemon_connected != self.daemon_connected
            || guard.connected != self.connected
            || guard.multiroom != self.multiroom
            || guard.connected_peer_id != self.connected_peer_id
            || guard.connected_name != self.connected_name
            || guard.connected_host != self.connected_host
            || guard.connected_port != self.connected_port
            || guard.connected_duration != self.connected_duration
            || guard.multiroom_peers.len() != self.multiroom_peers.len()
            || guard.keep_local != self.keep_local
            || guard.sharing_enabled != self.sharing_enabled
            || guard.auto_connect != self.auto_connect
            || guard.auto_paused != self.auto_paused
            || guard.volume_level != self.volume_level
            || guard.volume_muted != self.volume_muted
            || guard.mic_enabled != self.mic_enabled
            || guard.mic_direction != self.mic_direction
            || guard.peers != self.peers
            || guard.apps != self.apps
            || guard.audio_active != self.audio_active
            || (self.audio_active
                && ((guard.audio_dbfs - self.audio_dbfs).abs() > 0.25
                    || (guard.audio_peak - self.audio_peak).abs() > 0.01))
            || guard.rtt_ms != self.rtt_ms
            || guard.jitter_ms != self.jitter_ms
            || guard.connected_transport != self.connected_transport
            || guard.jitter_buf_ms != self.jitter_buf_ms
            || guard.dropped_frames != self.dropped_frames
            || guard.android_session_active != self.android_session_active
            || guard.android_session_device != self.android_session_device
            || guard.android_paused_for_bluetooth != self.android_paused_for_bluetooth
            || guard.android_bluetooth_device != self.android_bluetooth_device
            || guard.config.android.bluetooth_policy != self.config.android.bluetooth_policy
            || guard.listener_security != self.listener_security
            || guard.paired_peer_count != self.paired_peer_count
            || guard.trusted_peers.len() != self.trusted_peers.len()
            || guard.pending_pair_requests.len() != self.pending_pair_requests.len()
            || guard.audio_profile != self.audio_profile
            || guard.web_broadcast_active != self.web_broadcast_active
            || guard.web_http_port != self.web_http_port
            || guard.web_webrtc_port != self.web_webrtc_port
            || guard.web_urls != self.web_urls
            || guard.web_localhost_url != self.web_localhost_url
            || guard.web_token != self.web_token
            || guard.web_token_required != self.web_token_required
            || guard.web_clients != self.web_clients
            || guard.web_adb_reversed != self.web_adb_reversed
            || guard.web_keep_local != self.web_keep_local
            || guard.config.device.name != self.config.device.name
            || guard.config.ui.theme != self.config.ui.theme
            || guard.config.sharing.security != self.config.sharing.security
            || guard.config.sharing.port != self.config.sharing.port
            || guard.config.sharing.v3_port != self.config.sharing.v3_port
            || guard.config.sharing.pair_port != self.config.sharing.pair_port
            || guard.config.sharing.rtp_port != self.config.sharing.rtp_port
            || guard.config.sharing.web_port != self.config.sharing.web_port
            || guard.config.sharing.webrtc_port != self.config.sharing.webrtc_port
            || guard.config.sharing.web_require_token != self.config.sharing.web_require_token
            || guard.config.sharing.web_keep_local != self.config.sharing.web_keep_local
            || guard.config.connection.latency_ms != self.config.connection.latency_ms
            || guard.config.discovery.port != self.config.discovery.port
            || guard.config.discovery.mdns != self.config.discovery.mdns
            || guard.config.discovery.udp != self.config.discovery.udp
            || guard.config.routing.default_mode != self.config.routing.default_mode;

        if let Some(adb) = self.adb_ready {
            changed |= guard.adb_ready != adb;
            guard.adb_ready = adb;
        }
        if let Some(scrcpy) = self.scrcpy_ready {
            changed |= guard.scrcpy_ready != scrcpy;
            guard.scrcpy_ready = scrcpy;
        }

        guard.hydrated = true;
        guard.daemon_connected = self.daemon_connected;
        guard.config = self.config;
        guard.connected = self.connected;
        guard.multiroom = self.multiroom;
        guard.connected_peer_id = self.connected_peer_id;
        guard.connected_name = self.connected_name;
        guard.connected_host = self.connected_host;
        guard.connected_port = self.connected_port;
        guard.connected_duration = self.connected_duration;
        guard.multiroom_peers = self.multiroom_peers;
        guard.keep_local = self.keep_local;
        guard.sharing_enabled = self.sharing_enabled;
        guard.auto_connect = self.auto_connect;
        guard.auto_paused = self.auto_paused;
        guard.volume_level = self.volume_level;
        guard.volume_muted = self.volume_muted;
        guard.mic_enabled = self.mic_enabled;
        guard.mic_direction = self.mic_direction;
        guard.peers = self.peers;
        guard.apps = self.apps;
        guard.audio_active = self.audio_active;
        guard.audio_dbfs = self.audio_dbfs;
        guard.audio_peak = self.audio_peak;
        guard.rtt_ms = self.rtt_ms;
        guard.jitter_ms = self.jitter_ms;
        guard.connected_transport = self.connected_transport;
        guard.jitter_buf_ms = self.jitter_buf_ms;
        guard.dropped_frames = self.dropped_frames;
        if !self.android_history.is_empty() {
            changed |= guard.android_history.len() != self.android_history.len();
            guard.android_history = self.android_history;
        }
        guard.android_session_active = self.android_session_active;
        guard.android_session_device = self.android_session_device;
        guard.android_paused_for_bluetooth = self.android_paused_for_bluetooth;
        guard.android_bluetooth_device = self.android_bluetooth_device;
        guard.listener_security = self.listener_security;
        guard.paired_peer_count = self.paired_peer_count;
        guard.trusted_peers = self.trusted_peers;
        guard.pending_pair_requests = self.pending_pair_requests;
        guard.audio_profile = self.audio_profile;
        guard.web_broadcast_active = self.web_broadcast_active;
        guard.web_http_port = self.web_http_port;
        guard.web_webrtc_port = self.web_webrtc_port;
        guard.web_urls = self.web_urls;
        guard.web_localhost_url = self.web_localhost_url;
        guard.web_token = self.web_token;
        guard.web_token_required = self.web_token_required;
        guard.web_clients = self.web_clients;
        guard.web_adb_reversed = self.web_adb_reversed;
        guard.web_keep_local = self.web_keep_local;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soundhop_core::constants::{PROTOCOL_VERSION, VERSION};
    use soundhop_core::state::{KnownPeer, PairedPeer};
    use soundhop_core::telemetry::AudioLevelSnapshot;

    fn empty_telemetry() -> TelemetrySnapshot {
        TelemetrySnapshot {
            audio: AudioLevelSnapshot::default(),
            peers: Default::default(),
        }
    }

    #[test]
    fn test_peer_view_paired_is_false_for_unpaired_psk_peers_and_exposes_listener_security() {
        let cfg = Config::default();
        let mut st = State::default();
        st.known_peers.insert(
            "known-unpaired-psk".to_string(),
            KnownPeer {
                id: "known-unpaired-psk".to_string(),
                name: "Saved Studio".to_string(),
                host: "192.168.1.51".to_string(),
                port: 4713,
                version: VERSION.to_string(),
                security: "psk".to_string(),
                platform: "linux".to_string(),
                last_seen: 100.0,
            },
        );
        st.paired_peers.insert(
            "live-paired-psk".to_string(),
            PairedPeer {
                peer_id: "live-paired-psk".to_string(),
                name: "Paired Desk".to_string(),
                shared_key_hex: "abc".to_string(),
                cookie_hex: "def".to_string(),
                paired_at: 100.0,
            },
        );

        let live_peers = vec![
            Peer {
                id: "live-unpaired-psk".to_string(),
                name: "Unpaired Host".to_string(),
                host: "192.168.1.50".to_string(),
                port: 4713,
                version: VERSION.to_string(),
                protocol: PROTOCOL_VERSION,
                security: "psk".to_string(),
                platform: "linux".to_string(),
                last_seen: 100.0,
                source: "udp".to_string(),
                rtt_ms: Some(3.2),
            },
            Peer {
                id: "live-paired-psk".to_string(),
                name: "Paired Desk".to_string(),
                host: "192.168.1.52".to_string(),
                port: 4713,
                version: VERSION.to_string(),
                protocol: PROTOCOL_VERSION,
                security: "psk".to_string(),
                platform: "linux".to_string(),
                last_seen: 100.0,
                source: "udp".to_string(),
                rtt_ms: Some(4.1),
            },
        ];

        let status_json = serde_json::json!({
            "sharing": {
                "enabled": true,
                "listener_security": "cookie",
            },
            "paired_peers": [
                { "peer_id": "live-paired-psk", "name": "Paired Desk" }
            ],
        });

        let update = RefreshUpdate::from_status(
            true,
            cfg,
            st,
            empty_telemetry(),
            &status_json,
            Vec::new(),
            &live_peers,
            Vec::new(),
            Vec::new(),
        );

        assert_eq!(update.listener_security, "cookie");
        assert_eq!(update.paired_peer_count, 1);

        let unpaired_live = update
            .peers
            .iter()
            .find(|p| p.id == "live-unpaired-psk")
            .unwrap();
        assert!(
            !unpaired_live.paired,
            "unpaired live psk peer must NOT be marked paired"
        );

        let unpaired_known = update
            .peers
            .iter()
            .find(|p| p.id == "known-unpaired-psk")
            .unwrap();
        assert!(
            !unpaired_known.paired,
            "unpaired known psk peer must NOT be marked paired"
        );

        let paired_live = update
            .peers
            .iter()
            .find(|p| p.id == "live-paired-psk")
            .unwrap();
        assert!(paired_live.paired);
    }

    #[test]
    fn test_web_broadcast_snapshot_hydration_and_apply_to() {
        let cfg = Config::default();
        let st = State::default();
        let status_json = serde_json::json!({
            "web_broadcast": {
                "active": true,
                "http_port": 4717,
                "webrtc_udp_port": 4718,
                "urls": ["http://192.168.1.42:4717/#t=tok123"],
                "localhost_url": "http://localhost:4717/#t=tok123",
                "token_required": true,
                "token": "tok123",
                "keep_local": false,
                "adb_reversed_serials": ["USB123"],
                "clients": [
                    {
                        "id": "rtc-1",
                        "remote_addr": "192.168.1.99:54321",
                        "transport": "webrtc",
                        "user_agent": "Chrome Mobile",
                        "connected_since": 12.0,
                        "bytes_sent": 4096,
                        "rtt_ms": 14.5,
                        "dropped_frames": 2
                    },
                    {
                        "id": "ws-2",
                        "remote_addr": "127.0.0.1:44444",
                        "transport": "ws",
                        "user_agent": "Firefox",
                        "connected_since": 20.0,
                        "bytes_sent": 1024,
                        "rtt_ms": null,
                        "dropped_frames": 0
                    }
                ]
            },
            "android_tools": {
                "adb_ready": true,
                "scrcpy_ready": false
            }
        });

        let update = RefreshUpdate::from_status(
            true,
            cfg.clone(),
            st.clone(),
            empty_telemetry(),
            &status_json,
            Vec::new(),
            &[],
            Vec::new(),
            Vec::new(),
        );

        let mut guard = GuiSnapshot::from_controller(&Controller::new(
            Some(cfg.clone()),
            Some(st.clone()),
            None,
            None,
            None,
            false,
        ));
        assert!(!guard.web_broadcast_active);
        assert!(update.apply_to(&mut guard, false));
        assert!(guard.web_broadcast_active);
        assert_eq!(guard.web_http_port, 4717);
        assert_eq!(guard.web_webrtc_port, 4718);
        assert_eq!(guard.web_urls, vec!["http://192.168.1.42:4717/#t=tok123"]);
        assert_eq!(guard.web_localhost_url, "http://localhost:4717/#t=tok123");
        assert_eq!(guard.web_token.as_deref(), Some("tok123"));
        assert!(guard.web_token_required);
        assert!(!guard.web_keep_local);
        assert_eq!(guard.web_adb_reversed, vec!["USB123"]);
        assert_eq!(guard.web_clients.len(), 2);
        assert_eq!(guard.web_clients[0].transport, "webrtc");
        assert_eq!(guard.web_clients[0].rtt_ms, Some(14.5));
        assert_eq!(guard.web_clients[0].dropped_frames, 2);
        assert_eq!(guard.web_clients[1].transport, "ws");
        assert!(guard.adb_ready);
        assert!(!guard.scrcpy_ready);

        // Applying an identical status again reports no change
        let update_same = RefreshUpdate::from_status(
            true,
            cfg,
            st,
            empty_telemetry(),
            &status_json,
            Vec::new(),
            &[],
            Vec::new(),
            Vec::new(),
        );
        assert!(!update_same.apply_to(&mut guard, false));
    }

    #[test]
    fn test_inactive_web_status_uses_saved_config_for_keep_local_and_token() {
        let mut cfg = Config::default();
        cfg.sharing.web_keep_local = false;
        cfg.sharing.web_require_token = false;

        // Status for an inactive broadcast reports the last session's cached
        // settings; those must not override the saved config in the UI.
        let stale_status = serde_json::json!({
            "web_broadcast": {
                "active": false,
                "keep_local": true,
                "token_required": true
            }
        });
        let update = RefreshUpdate::from_status(
            true,
            cfg.clone(),
            State::default(),
            empty_telemetry(),
            &stale_status,
            Vec::new(),
            &[],
            Vec::new(),
            Vec::new(),
        );
        assert!(!update.web_keep_local);
        assert!(!update.web_token_required);

        // While a broadcast is live, the running session is authoritative.
        let live_status = serde_json::json!({
            "web_broadcast": {
                "active": true,
                "keep_local": true,
                "token_required": true
            }
        });
        let update_live = RefreshUpdate::from_status(
            true,
            cfg,
            State::default(),
            empty_telemetry(),
            &live_status,
            Vec::new(),
            &[],
            Vec::new(),
            Vec::new(),
        );
        assert!(update_live.web_keep_local);
        assert!(update_live.web_token_required);
    }

    #[test]
    fn test_android_bluetooth_pause_snapshot_hydration_and_idempotency() {
        let cfg = Config::default();
        let st = State::default();
        let status_json = serde_json::json!({
            "android": {
                "active": false,
                "paused_for_bluetooth": true,
                "paused_reason": "bluetooth",
                "bluetooth_device": "Redmi Buds 6 Pro",
                "device_name": "Xiaomi 2211133G"
            }
        });

        let update = RefreshUpdate::from_status(
            true,
            cfg.clone(),
            st.clone(),
            empty_telemetry(),
            &status_json,
            Vec::new(),
            &[],
            Vec::new(),
            Vec::new(),
        );
        let mut guard = GuiSnapshot::from_controller(&Controller::new(
            Some(cfg.clone()),
            Some(st.clone()),
            None,
            None,
            None,
            false,
        ));
        assert!(!guard.android_paused_for_bluetooth);
        assert!(update.apply_to(&mut guard, false));
        assert!(guard.android_paused_for_bluetooth);
        assert_eq!(guard.android_bluetooth_device, "Redmi Buds 6 Pro");
        assert_eq!(guard.android_session_device, "Xiaomi 2211133G");

        let update_same = RefreshUpdate::from_status(
            true,
            cfg,
            st,
            empty_telemetry(),
            &status_json,
            Vec::new(),
            &[],
            Vec::new(),
            Vec::new(),
        );
        assert!(!update_same.apply_to(&mut guard, false));
    }
}

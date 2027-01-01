//! Daemon IPC request dispatcher (`handle_ipc`).

use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::android::is_bluetooth_affected_source;
use crate::constants::VERSION;
use crate::controller::ConnectOptions;
use crate::discovery::discover_once_with_meta;
use crate::util::{lock_or_recover, now_secs, runtime_dir};

use super::supervisor::{split_wifi_serial, AndroidReconnectTarget};
use super::Daemon;

impl Daemon {
    pub fn handle_ipc(&self, req: Value) -> Value {
        let cmd = req.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
        match cmd {
            "ping" => serde_json::json!({
                "ok": true,
                "pong": true,
                "pid": std::process::id(),
                "version": VERSION,
            }),
            "status" => {
                let peers = lock_or_recover(&self.discovery)
                    .as_ref()
                    .map(|d| d.peers())
                    .unwrap_or_default();
                let mut st = self.controller.status(Some(&peers));
                if let Some(obj) = st.as_object_mut() {
                    obj.insert("ok".to_string(), Value::Bool(true));
                    obj.insert(
                        "daemon".to_string(),
                        serde_json::json!({
                            "running": true,
                            "pid": std::process::id(),
                            "uptime_s": (now_secs() - self.started_at).max(0.0),
                            "advertising": self.advertising.load(Ordering::SeqCst),
                            "v3_active": self.controller.is_v3_active(),
                            "legacy_pa_disabled": self.controller.is_legacy_pa_disabled(),
                            "trusted_peers_count": self.controller.trusted_peers().len(),
                            "warnings": *lock_or_recover(&self.warnings),
                            "runtime_dir": runtime_dir().to_string_lossy(),
                        }),
                    );
                }
                st
            }
            "peers" | "discover" => {
                let timeout = req
                    .get("timeout")
                    .and_then(|v| v.as_f64())
                    .filter(|t| t.is_finite() && *t > 0.0)
                    .map(|t| t.clamp(0.1, 15.0));
                let disc_opt = self
                    .discovery
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(disc) = disc_opt {
                    disc.probe();
                    if let Some(t) = timeout {
                        thread::sleep(Duration::from_secs_f64(t));
                    }
                    let list: Vec<Value> = disc.peers().into_iter().map(|p| p.to_json()).collect();
                    serde_json::json!({ "ok": true, "peers": list })
                } else if let Some(t) = timeout {
                    let cfg = self
                        .controller
                        .config
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    let psk =
                        (!cfg.sharing.psk_hash.is_empty()).then_some(cfg.sharing.psk_hash.as_str());
                    let found_with_meta =
                        discover_once_with_meta(t, cfg.discovery.port, &cfg.device.id, psk);
                    let mut list = Vec::with_capacity(found_with_meta.len());
                    for (p, meta) in found_with_meta {
                        if let Some(m) = meta {
                            self.controller.remember_peer_v3_meta(&p.id, m);
                        }
                        self.controller.remember_peer(&p);
                        list.push(p.to_json());
                    }
                    serde_json::json!({ "ok": true, "peers": list })
                } else {
                    serde_json::json!({ "ok": true, "peers": [] })
                }
            }
            "connect" => {
                let peer_arg = req
                    .get("peer")
                    .or_else(|| req.get("query"))
                    .and_then(|v| v.as_str());
                let peers_arr = req.get("peers").and_then(|v| v.as_array());
                let host = req.get("host").and_then(|v| v.as_str());
                let port = req.get("port").and_then(|v| v.as_u64()).map(|p| p as u16);
                let name = req.get("name").and_then(|v| v.as_str());
                let switch_default = req.get("switch_default").and_then(|v| v.as_bool());
                let move_streams = req.get("move_streams").and_then(|v| v.as_bool());
                let keep_local = req
                    .get("keep_local")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let with_mic = req
                    .get("with_mic")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let mic_direction = req
                    .get("mic_direction")
                    .and_then(|v| v.as_str())
                    .unwrap_or("send")
                    .to_string();
                let latency_ms = req
                    .get("latency_ms")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0);
                let remember = req
                    .get("remember")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                if let Some(lat) = latency_ms {
                    self.controller
                        .config
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .connection
                        .latency_ms = Some(lat);
                }

                let opts = ConnectOptions {
                    switch_default,
                    move_streams,
                    keep_local,
                    by: "manual".to_string(),
                    notify_user: None,
                    with_mic,
                    mic_direction,
                };

                if let Some(arr) = peers_arr.filter(|a| !a.is_empty()) {
                    let mut resolved = Vec::new();
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            match self.resolve_peer(Some(s), None, port, None) {
                                Ok(p) => resolved.push(p),
                                Err(e) => return serde_json::json!({ "ok": false, "error": e }),
                            }
                        }
                    }
                    match self.controller.connect_multi(&resolved, opts) {
                        Ok(res) => {
                            if remember {
                                if let Some(first) = resolved.first() {
                                    self.controller
                                        .config
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .connection
                                        .last_peer = first.id.clone();
                                    self.controller.remember_peer(first);
                                    self.controller.save();
                                }
                            }
                            serde_json::json!({ "ok": true, "connection": res })
                        }
                        Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                    }
                } else {
                    match self.resolve_peer(peer_arg, host, port, name) {
                        Ok(peer) => match self.controller.connect(&peer, opts) {
                            Ok(res) => {
                                if remember {
                                    self.controller
                                        .config
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .connection
                                        .last_peer = peer.id.clone();
                                    self.controller.remember_peer(&peer);
                                    self.controller.save();
                                }
                                serde_json::json!({ "ok": true, "connection": res })
                            }
                            Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                        },
                        Err(e) => serde_json::json!({ "ok": false, "error": e }),
                    }
                }
            }
            "disconnect" => {
                let forget = req.get("forget").and_then(|v| v.as_bool()).unwrap_or(false);
                let restore = req.get("restore").and_then(|v| v.as_bool());
                let all = req.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
                match self
                    .controller
                    .disconnect(forget, restore, true, None, all, false)
                {
                    Ok(res) => res,
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "pair" => {
                if req.get("clear").and_then(|v| v.as_bool()).unwrap_or(false) {
                    let res = self.controller.clear_pairing();
                    self.setup_sharing();
                    self.setup_discovery();
                    return res;
                }
                let peer = req.get("peer").and_then(|v| v.as_str()).unwrap_or("");
                let secret = req.get("secret").and_then(|v| v.as_str());
                match self.controller.pair_peer(peer, secret) {
                    Ok(res) => {
                        self.setup_sharing();
                        self.setup_discovery();
                        res
                    }
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "pair_request" => {
                let explicit_host = req
                    .get("host")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let peer_query = req
                    .get("peer")
                    .or_else(|| req.get("query"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let pair_port = req
                    .get("pair_port")
                    .or_else(|| req.get("port"))
                    .and_then(|v| v.as_u64())
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|&p| p > 0);
                let code = req.get("code").and_then(|v| v.as_str());

                let resolved_host = if let Some(h) = explicit_host {
                    Ok(h.to_string())
                } else if let Some(q) = peer_query {
                    self.resolve_peer(Some(q), None, None, None).map(|p| p.host)
                } else {
                    Err("Specify host or peer for pair_request".to_string())
                };
                match resolved_host {
                    Ok(host) => match self.controller.pair_request(&host, pair_port, code) {
                        Ok(res) => res,
                        Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                    },
                    Err(e) => serde_json::json!({ "ok": false, "error": e }),
                }
            }
            "pair_pending" => {
                let requests = self.controller.pending_pair_requests();
                serde_json::json!({
                    "ok": true,
                    "requests": requests,
                })
            }
            "pair_approve" => {
                let id = req
                    .get("request_id")
                    .or_else(|| req.get("id"))
                    .or_else(|| req.get("code"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match self.controller.approve_pair_request(id) {
                    Ok(res) => res,
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "pair_deny" => {
                let id = req
                    .get("request_id")
                    .or_else(|| req.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match self.controller.deny_pair_request(id) {
                    Ok(res) => res,
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "pair_revoke" => {
                let device_id = req
                    .get("device_id")
                    .or_else(|| req.get("peer_id"))
                    .or_else(|| req.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match self.controller.revoke_trusted_peer(device_id) {
                    Ok(res) => res,
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "pair_list" => {
                let peers: Vec<Value> = self
                    .controller
                    .trusted_peers()
                    .iter()
                    .map(|p| p.to_public_json())
                    .collect();
                serde_json::json!({
                    "ok": true,
                    "trusted_peers": peers,
                })
            }
            "pair_code" => self.controller.generate_headless_pair_code(),
            "share" => {
                let enabled = req.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                let port_changed = if let Some(p) = req
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|&p| p > 0)
                {
                    let mut cfg = self
                        .controller
                        .config
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let changed = cfg.sharing.port != p;
                    cfg.sharing.port = p;
                    changed
                } else {
                    false
                };
                match self.controller.share(enabled, None) {
                    Ok(mut res) => {
                        self.advertising.store(enabled, Ordering::SeqCst);
                        if port_changed {
                            self.setup_discovery();
                        } else if let Some(disc) = lock_or_recover(&self.discovery).as_ref() {
                            disc.set_advertising(enabled);
                        }
                        if let Some(obj) = res.as_object_mut() {
                            obj.entry("ok".to_string()).or_insert(Value::Bool(true));
                        }
                        res
                    }
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "apps" => {
                serde_json::json!({ "ok": true, "apps": self.controller.list_apps() })
            }
            "route" => {
                let app = req.get("app").and_then(|v| v.as_str()).unwrap_or("");
                let target = req.get("target").and_then(|v| v.as_str());
                let save = req.get("save").and_then(|v| v.as_bool()).unwrap_or(false);
                match self.controller.route_app(app, target, save) {
                    Ok(res) => res,
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "unroute" => {
                let all = req.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
                let app = if all {
                    None
                } else {
                    req.get("app").and_then(|v| v.as_str())
                };
                let remove_rule = req
                    .get("remove_rule")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match self.controller.unroute_app(app, remove_rule) {
                    Ok(res) => res,
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "firewall_status" => {
                let ports = self.controller.firewall_ports();
                let st = crate::firewall::detect_for_ports(&ports);
                serde_json::json!({
                    "ok": true,
                    "kind": st.kind,
                    "active": st.active,
                    "detail": st.detail,
                    "ports_allowed": st.ports_allowed,
                })
            }
            "firewall_open" => {
                let ports = self.controller.firewall_ports();
                let res = crate::firewall::open_ports_non_interactive(&ports, false);
                res.to_json()
            }
            "mic" => {
                let action = req
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("status");
                let direction = req
                    .get("direction")
                    .and_then(|v| v.as_str())
                    .unwrap_or("send");
                match action {
                    "on" | "enable" | "send" | "receive" => {
                        let dir = if matches!(action, "send" | "receive") {
                            action
                        } else {
                            direction
                        };
                        match self.controller.enable_mic(dir) {
                            Ok(res) => res,
                            Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                        }
                    }
                    "off" | "disable" => match self.controller.disable_mic() {
                        Ok(res) => res,
                        Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                    },
                    _ => {
                        let st = lock_or_recover(&self.controller.state);
                        serde_json::json!({
                            "ok": true,
                            "enabled": !st.connected_source.is_empty(),
                            "direction": st.mic_direction,
                            "source": st.connected_source,
                        })
                    }
                }
            }
            "volume" => {
                let vol = req.get("volume").and_then(|v| v.as_u64()).map(|v| v as u32);
                let mute = req.get("mute").and_then(|v| v.as_bool());
                if vol.is_some() || mute.is_some() {
                    self.controller.set_volume(vol, mute, true)
                } else {
                    self.controller.get_volume()
                }
            }
            "auto" => {
                let action = req
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("status");
                match action {
                    "on" => self.controller.set_auto(true),
                    "off" => self.controller.set_auto(false),
                    "pause" => self.controller.pause_auto(true),
                    "resume" => self.controller.pause_auto(false),
                    _ => {
                        let enabled = lock_or_recover(&self.controller.config)
                            .connection
                            .auto_connect;
                        let paused = lock_or_recover(&self.controller.state).auto_paused;
                        serde_json::json!({ "ok": true, "auto_connect": enabled, "paused": paused })
                    }
                }
            }
            "telemetry" => {
                serde_json::json!({
                    "ok": true,
                    "telemetry": self.controller.telemetry_snapshot(),
                })
            }
            "config_patch" => {
                if let Some(patch) = req.get("patch") {
                    let old_sharing = lock_or_recover(&self.controller.config).sharing.clone();
                    let res = lock_or_recover(&self.controller.config).apply_patch(patch);
                    if let Err(e) = res {
                        return serde_json::json!({ "ok": false, "error": e.to_string() });
                    }
                    let new_sharing = lock_or_recover(&self.controller.config).sharing.clone();
                    self.controller.save();
                    self.sync_web_broadcast_on_config_change(&old_sharing, &new_sharing);
                    self.setup_sharing();
                    self.setup_discovery();
                    self.setup_android_mdns();
                }
                let cfg_json = lock_or_recover(&self.controller.config).to_json_value();
                serde_json::json!({ "ok": true, "config": cfg_json })
            }
            "reload" => {
                let old_sharing = lock_or_recover(&self.controller.config).sharing.clone();
                match self.controller.reload_config() {
                    Ok(cfg) => {
                        self.sync_web_broadcast_on_config_change(&old_sharing, &cfg.sharing);
                        self.setup_sharing();
                        self.setup_discovery();
                        self.setup_android_mdns();
                        serde_json::json!({ "ok": true, "config": cfg.to_json_value() })
                    }
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "android_status" => {
                serde_json::json!({
                    "ok": true,
                    "session": self.controller.android_session.status(),
                    "tools": self.controller.android_tool_status(),
                    "devices": self.controller.android_list_devices(),
                    "mdns_devices": self.android_mdns_devices(),
                    "history": self.controller.android_history(),
                })
            }
            "android_start" => {
                let serial = req.get("serial").and_then(|v| v.as_str()).unwrap_or("");
                let name = req
                    .get("device_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let codec = req.get("codec").and_then(|v| v.as_str());
                let source = req.get("source").and_then(|v| v.as_str());
                let as_mic = req.get("as_mic").and_then(|v| v.as_bool()).unwrap_or(false);
                let buffer_ms = req
                    .get("buffer_ms")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                let bit_rate = req
                    .get("bit_rate")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                let duplicate = req
                    .get("duplicate")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let (wifi_host, wifi_port) = split_wifi_serial(serial);
                let cfg_android = lock_or_recover(&self.controller.config).android.clone();
                let eff_codec = codec
                    .map(str::to_string)
                    .unwrap_or(cfg_android.default_codec);
                let eff_source = if as_mic {
                    "mic".to_string()
                } else {
                    source
                        .map(str::to_string)
                        .unwrap_or(cfg_android.default_source)
                };
                let bt_policy = cfg_android.bluetooth_policy.as_str();
                let display_phone = if name.is_empty() { serial } else { name };
                let mut notify_only_bt: Option<crate::android::BluetoothAudioState> = None;

                if is_bluetooth_affected_source(&eff_source, as_mic) && bt_policy != "ignore" {
                    if let Ok(bt) = self
                        .controller
                        .android_manager
                        .get_bluetooth_audio_state(serial)
                    {
                        if bt.connected {
                            let bt_label = bt.display_label();
                            match bt_policy {
                                "pause_and_resume" => {
                                    self.android_manually_stopped.store(false, Ordering::SeqCst);
                                    *lock_or_recover(&self.android_last_session) =
                                        Some(AndroidReconnectTarget {
                                            serial: serial.to_string(),
                                            device_name: display_phone.to_string(),
                                            codec: eff_codec.clone(),
                                            source: eff_source.clone(),
                                            as_mic,
                                            buffer_ms,
                                            bit_rate,
                                            duplicate,
                                            wifi_host: wifi_host.clone(),
                                            wifi_port,
                                        });
                                    let st =
                                        self.controller.android_session.set_paused_for_bluetooth(
                                            serial,
                                            display_phone,
                                            &eff_codec,
                                            &eff_source,
                                            &bt_label,
                                            &bt.profile,
                                        );
                                    let now = now_secs();
                                    {
                                        let mut state = lock_or_recover(&self.controller.state);
                                        state.android_active = false;
                                        state.android_serial = serial.to_string();
                                        state.android_model = display_phone.to_string();
                                        state.android_codec = eff_codec;
                                        state.android_source = eff_source;
                                        state.android_as_mic = as_mic;
                                        state.remember_android_device(
                                            serial,
                                            display_phone,
                                            "",
                                            &wifi_host,
                                            wifi_port,
                                            !wifi_host.is_empty(),
                                            true,
                                            Some(now),
                                        );
                                    }
                                    self.controller.save();
                                    let msg = format!(
                                        "Phone audio paused — {bt_label} connected to {display_phone}. Will resume when Bluetooth disconnects."
                                    );
                                    crate::util::append_log_line("INFO", &msg);
                                    self.notify_android(&msg);
                                    return serde_json::json!({
                                        "ok": true,
                                        "paused_for_bluetooth": true,
                                        "bluetooth_device": bt_label,
                                        "session": st,
                                    });
                                }
                                "stop" => {
                                    let err = format!(
                                        "Bluetooth audio ({bt_label}) is connected to {display_phone}. Disconnect Bluetooth or switch Capture From to App Playback."
                                    );
                                    crate::util::append_log_line("WARN", &err);
                                    self.notify_android(&err);
                                    return serde_json::json!({ "ok": false, "error": err });
                                }
                                "notify_only" => {
                                    notify_only_bt = Some(bt);
                                }
                                _ => {}
                            }
                        }
                    }
                }

                match self.controller.android_session.start(
                    serial,
                    name,
                    Some(&eff_codec),
                    Some(&eff_source),
                    as_mic,
                    buffer_ms,
                    bit_rate,
                    duplicate,
                ) {
                    Ok(mut st) => {
                        if let Some(bt) = notify_only_bt {
                            let bt_label = bt.display_label();
                            self.controller
                                .android_session
                                .update_bluetooth_device(&bt_label, &bt.profile);
                            st = self.controller.android_session.status();
                            let msg = format!(
                                "{bt_label} connected to {display_phone} — PC audio will stop while Bluetooth is active."
                            );
                            crate::util::append_log_line("WARN", &msg);
                            self.notify_android(&msg);
                        }
                        self.android_manually_stopped.store(false, Ordering::SeqCst);
                        *lock_or_recover(&self.android_last_session) =
                            Some(AndroidReconnectTarget {
                                serial: serial.to_string(),
                                device_name: display_phone.to_string(),
                                codec: eff_codec.clone(),
                                source: eff_source.clone(),
                                as_mic,
                                buffer_ms,
                                bit_rate,
                                duplicate,
                                wifi_host: wifi_host.clone(),
                                wifi_port,
                            });
                        let now = now_secs();
                        {
                            let mut state = lock_or_recover(&self.controller.state);
                            state.android_active = true;
                            state.android_serial = serial.to_string();
                            state.android_model = display_phone.to_string();
                            state.android_codec = eff_codec;
                            state.android_source = eff_source;
                            state.android_as_mic = as_mic;
                            state.android_since = now;
                            state.remember_android_device(
                                serial,
                                display_phone,
                                "",
                                &wifi_host,
                                wifi_port,
                                !wifi_host.is_empty(),
                                true,
                                Some(now),
                            );
                        }
                        self.controller.save();
                        serde_json::json!({ "ok": true, "session": st })
                    }
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "android_resume" => {
                if !self.controller.android_session.is_paused_for_bluetooth() {
                    if self.controller.android_session.is_active() {
                        return serde_json::json!({
                            "ok": true,
                            "session": self.controller.android_session.status(),
                        });
                    }
                    return serde_json::json!({
                        "ok": false,
                        "error": "No paused Android audio session to resume.",
                    });
                }
                let Some(target) = lock_or_recover(&self.android_last_session).clone() else {
                    return serde_json::json!({
                        "ok": false,
                        "error": "No saved Android audio session target to resume.",
                    });
                };
                let display_phone = if target.device_name.is_empty() {
                    target.serial.as_str()
                } else {
                    target.device_name.as_str()
                };
                if let Ok(bt) = self
                    .controller
                    .android_manager
                    .get_bluetooth_audio_state(&target.serial)
                {
                    if bt.connected {
                        let bt_label = bt.display_label();
                        self.controller
                            .android_session
                            .update_bluetooth_device(&bt_label, &bt.profile);
                        return serde_json::json!({
                            "ok": false,
                            "error": format!(
                                "{bt_label} is still connected to {display_phone}. Disconnect Bluetooth or switch Capture From to App Playback."
                            ),
                        });
                    }
                }
                match self.controller.android_session.start(
                    &target.serial,
                    &target.device_name,
                    Some(&target.codec),
                    Some(&target.source),
                    target.as_mic,
                    target.buffer_ms,
                    target.bit_rate,
                    target.duplicate,
                ) {
                    Ok(st) => {
                        self.android_manually_stopped.store(false, Ordering::SeqCst);
                        let now = now_secs();
                        {
                            let mut state = lock_or_recover(&self.controller.state);
                            state.android_active = true;
                            state.android_serial = target.serial.clone();
                            state.android_model = display_phone.to_string();
                            state.android_codec = target.codec.clone();
                            state.android_source = target.source.clone();
                            state.android_as_mic = target.as_mic;
                            state.android_since = now;
                        }
                        self.controller.save();
                        let msg = format!(
                            "Phone audio resumed from {display_phone} — Bluetooth disconnected."
                        );
                        crate::util::append_log_line("INFO", &msg);
                        self.notify_android(&msg);
                        serde_json::json!({ "ok": true, "session": st })
                    }
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "android_stop" => {
                self.android_manually_stopped.store(true, Ordering::SeqCst);
                *lock_or_recover(&self.android_last_session) = None;
                let st = self.controller.android_session.stop();
                {
                    let mut state = lock_or_recover(&self.controller.state);
                    state.android_active = false;
                }
                self.controller.save();
                serde_json::json!({ "ok": true, "session": st })
            }
            "web_start" | "broadcast_start" => {
                let port = req
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .and_then(|p| u16::try_from(p).ok());
                let webrtc_port = req
                    .get("webrtc_port")
                    .and_then(|v| v.as_u64())
                    .and_then(|p| u16::try_from(p).ok())
                    .or_else(|| (port == Some(0)).then_some(0));
                let keep_local = req.get("keep_local").and_then(|v| v.as_bool());
                let require_token = req.get("require_token").and_then(|v| v.as_bool());
                let adb_reverse_opt = req.get("adb_reverse").and_then(|v| v.as_bool());
                let serial = req
                    .get("serial")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let open_browser = req
                    .get("open_browser")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                match self.controller.start_web_broadcast_with_ports(
                    port,
                    webrtc_port,
                    keep_local,
                    require_token,
                ) {
                    Ok(mut status) => {
                        if adb_reverse_opt == Some(true) {
                            match self.controller.web_adb_reverse(
                                serial,
                                Some(status.http_port),
                                true,
                                open_browser,
                            ) {
                                Ok(next) => status = next,
                                Err(e) => {
                                    let _ = self.controller.stop_web_broadcast();
                                    return serde_json::json!({
                                        "ok": false,
                                        "error": e.to_string(),
                                    });
                                }
                            }
                        } else if adb_reverse_opt.is_none()
                            && lock_or_recover(&self.controller.config)
                                .sharing
                                .web_adb_reverse
                        {
                            if let Ok(next) = self.controller.web_adb_reverse(
                                serial,
                                Some(status.http_port),
                                true,
                                open_browser,
                            ) {
                                status = next;
                            }
                        }
                        serde_json::json!({ "ok": true, "web_broadcast": status })
                    }
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "web_stop" | "broadcast_stop" => match self.controller.stop_web_broadcast() {
                Ok(status) => serde_json::json!({ "ok": true, "web_broadcast": status }),
                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
            },
            "web_status" | "broadcast_status" => serde_json::json!({
                "ok": true,
                "web_broadcast": self.controller.web_broadcast_status(),
            }),
            "web_rotate_token" => match self.controller.rotate_web_token() {
                Ok(status) => serde_json::json!({
                    "ok": true,
                    "token": status.token,
                    "urls": status.urls,
                    "web_broadcast": status,
                }),
                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
            },
            "web_kick" => {
                let client_id = req
                    .get("client_id")
                    .or_else(|| req.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match self.controller.kick_web_client(client_id) {
                    Ok(kicked) => serde_json::json!({
                        "ok": true,
                        "kicked": kicked,
                        "web_broadcast": self.controller.web_broadcast_status(),
                    }),
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "web_adb_reverse" => {
                let serial = req
                    .get("serial")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let port = req
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|&p| p > 0);
                let enable = req.get("enable").and_then(|v| v.as_bool()).unwrap_or(true);
                let open_browser = req
                    .get("open_browser")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match self
                    .controller
                    .web_adb_reverse(serial, port, enable, open_browser)
                {
                    Ok(status) => serde_json::json!({ "ok": true, "web_broadcast": status }),
                    Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
                }
            }
            "logs" => {
                let limit = req
                    .get("lines")
                    .or_else(|| req.get("limit"))
                    .and_then(|v| v.as_u64())
                    .map(|n| (n as usize).clamp(1, 2000))
                    .unwrap_or(200);
                let lines = self.collect_recent_logs(limit);
                serde_json::json!({
                    "ok": true,
                    "lines": lines,
                })
            }
            "stop" => {
                self.request_stop();
                serde_json::json!({ "ok": true, "stopping": true })
            }
            _ => serde_json::json!({
                "ok": false,
                "error": format!("Unknown IPC command: {cmd}")
            }),
        }
    }

}

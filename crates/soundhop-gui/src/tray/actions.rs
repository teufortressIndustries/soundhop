//! System tray menu action dispatch, GUI launcher, and clipboard helpers.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use soundhop_core::controller::ConnectOptions;
use soundhop_core::daemon::Daemon;
use soundhop_core::discovery::Peer;
use soundhop_core::ipc::request as ipc_request;

use crate::lock_or_recover;

use super::menu::collect_tray_snapshot;
use super::{daemon_peers, is_external_daemon};

pub(super) fn resolve_gui_executable_from(current_exe: &std::path::Path) -> std::path::PathBuf {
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

pub(super) fn spawn_self_args(args: &[&str]) {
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

pub(super) fn handle_menu_action(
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

pub(super) fn copy_text_to_clipboard(text: &str) -> bool {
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


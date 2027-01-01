    use super::*;

    #[test]
    fn test_try_replace_stale_daemon_stops_old_version() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("daemon.sock");
        let cfg_path = dir.path().join("config.toml");
        let state_path = dir.path().join("state.json");
        let stop_called = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop_called);
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();

        let old_server = Arc::new(IpcServer::new(
            Arc::new(move |req| {
                let cmd = req.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                match cmd {
                    "ping" => serde_json::json!({
                        "ok": true,
                        "pong": true,
                        "version": "2.0.4",
                    }),
                    "stop" => {
                        stop_flag.store(true, Ordering::SeqCst);
                        let _ = stop_tx.send(());
                        serde_json::json!({ "ok": true, "stopping": true })
                    }
                    _ => serde_json::json!({ "ok": true }),
                }
            }),
            Some(sock.clone()),
        ));
        old_server.start().unwrap();

        let stopper = Arc::clone(&old_server);
        let stopper_thread = thread::spawn(move || {
            let _ = stop_rx.recv_timeout(Duration::from_secs(10));
            stopper.stop();
        });

        let daemon = Daemon::new(Some(cfg_path), Some(state_path), false, Some(sock.clone()));
        daemon.try_replace_stale_daemon();
        let _ = stopper_thread.join();

        assert!(stop_called.load(Ordering::SeqCst));
        assert!(!is_reachable(Some(&sock)));
    }

    #[test]
    fn test_resolve_peer_by_known_name_and_host_does_not_deadlock() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let state_path = dir.path().join("state.json");
        let daemon = Daemon::new(Some(cfg_path), Some(state_path), false, None);
        daemon.controller.set_save_enabled(false);

        daemon.controller.state.lock().unwrap().known_peers.insert(
            "peer-living-room".to_string(),
            crate::state::KnownPeer {
                id: "peer-living-room".to_string(),
                name: "Living Room".to_string(),
                host: "192.168.1.50".to_string(),
                port: 4713,
                last_seen: now_secs(),
                ..Default::default()
            },
        );

        let by_name = daemon
            .resolve_peer(Some("living room"), None, None, None)
            .expect("resolve_peer by known name should succeed without deadlocking");
        assert_eq!(by_name.id, "peer-living-room");
        assert_eq!(by_name.host, "192.168.1.50");

        let by_host = daemon
            .resolve_peer(Some("192.168.1.50"), None, None, None)
            .expect("resolve_peer by known host should succeed without deadlocking");
        assert_eq!(by_host.id, "peer-living-room");
    }

    #[test]
    fn test_ipc_logs_discover_and_connect_share_options() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let state_path = dir.path().join("state.json");
        let daemon = Daemon::new(Some(cfg_path), Some(state_path), false, None);
        daemon.controller.set_save_enabled(false);

        // "logs" returns {"ok": true, "lines": [...]} including daemon warnings.
        daemon
            .warnings
            .lock()
            .unwrap()
            .push("test warning line".to_string());
        let logs_resp = daemon.handle_ipc(serde_json::json!({ "cmd": "logs", "lines": 50 }));
        assert_eq!(logs_resp["ok"], true);
        let lines = logs_resp["lines"].as_array().unwrap();
        assert!(lines
            .iter()
            .any(|l| l.as_str().is_some_and(|s| s.contains("test warning line"))));

        // "discover" works both without and with optional "timeout".
        let disc_default = daemon.handle_ipc(serde_json::json!({ "cmd": "discover" }));
        assert_eq!(disc_default["ok"], true);
        assert!(disc_default["peers"].is_array());

        let disc_timeout =
            daemon.handle_ipc(serde_json::json!({ "cmd": "discover", "timeout": 0.1 }));
        assert_eq!(disc_timeout["ok"], true);
        assert!(disc_timeout["peers"].is_array());

        // "share" applies optional "port" to config (even if backend is unavailable in test env).
        let _ = daemon.handle_ipc(serde_json::json!({
            "cmd": "share",
            "enabled": false,
            "port": 4899,
        }));
        assert_eq!(daemon.controller.config.lock().unwrap().sharing.port, 4899);

        // "connect" applies optional "latency_ms" to config.
        let _ = daemon.handle_ipc(serde_json::json!({
            "cmd": "connect",
            "host": "127.0.0.1",
            "port": 1,
            "latency_ms": 45,
            "remember": true,
        }));
        assert_eq!(
            daemon
                .controller
                .config
                .lock()
                .unwrap()
                .connection
                .latency_ms,
            Some(45)
        );
    }

    #[test]
    fn test_daemon_android_auto_switch_wifi_and_mdns_gating() {
        use crate::android::AndroidManager;
        use crate::backend::linux::LinuxAudioBackend;
        use crate::util::{CommandResult, MockRunner};

        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let state_path = dir.path().join("state.json");
        let fake_adb = dir.path().join("adb");
        fs::write(&fake_adb, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_adb, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let adb_calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let adb_calls_c = Arc::clone(&adb_calls);
        let runner = Arc::new(MockRunner::new(move |args, _| {
            let joined = args.join(" ");
            adb_calls_c.lock().unwrap().push(joined.clone());
            if joined.contains("devices -l") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "List of devices attached\nUSB12345\tdevice product:shiba model:Pixel_8 device:shiba transport_id:1\n".to_string(),
                    stderr: String::new(),
                });
            }
            if joined.contains("ip -f inet addr show wlan0") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "    inet 192.168.1.91/24 scope global wlan0\n".to_string(),
                    stderr: String::new(),
                });
            }
            if joined.contains("tcpip 5555") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "restarting in TCP mode port: 5555\n".to_string(),
                    stderr: String::new(),
                });
            }
            if joined.contains("connect 192.168.1.91:5555") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "connected to 192.168.1.91:5555\n".to_string(),
                    stderr: String::new(),
                });
            }
            if joined.contains("mdns services") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "List of discovered mdns services\nadb-pixel\t_adb-tls-connect._tcp.\t192.168.1.91:38455\n".to_string(),
                    stderr: String::new(),
                });
            }
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }));

        let backend = Arc::new(LinuxAudioBackend::with_runner(Arc::clone(&runner) as _));
        let android_mgr = Arc::new(AndroidManager::with_runner(
            "",
            &fake_adb.to_string_lossy(),
            runner,
        ));
        let mut controller = Controller::new(
            None,
            None,
            Some(backend),
            Some(cfg_path),
            Some(state_path),
            false,
        );
        controller.android_manager = Arc::clone(&android_mgr);
        let controller = Arc::new(controller);
        controller.set_save_enabled(false);
        let daemon = Daemon::with_controller(Arc::clone(&controller), None);

        let mut tracker = AndroidSupervisorState::default();

        // 1. auto_switch_wifi = false -> does NOT switch USB device or populate history.
        {
            let mut cfg = lock_or_recover(&daemon.controller.config);
            cfg.android.auto_switch_wifi = false;
            cfg.android.auto_reconnect = false;
            cfg.android.mdns_discovery = false;
        }
        daemon.run_android_supervisor_tick(&mut tracker);
        assert!(daemon.controller.android_history().is_empty());
        assert!(daemon.android_mdns_devices().is_empty());

        // 2. auto_switch_wifi = true -> switches USB device to Wi-Fi and records in android_history.
        {
            let mut cfg = lock_or_recover(&daemon.controller.config);
            cfg.android.auto_switch_wifi = true;
            cfg.android.mdns_discovery = true;
        }
        daemon.run_android_supervisor_tick(&mut tracker);
        let history = daemon.controller.android_history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["serial"], "192.168.1.91:5555");
        assert_eq!(history[0]["is_wifi"], true);

        // 3. mdns_discovery = true -> exposes discovered wireless Android endpoints.
        let mdns_devs = daemon.android_mdns_devices();
        assert_eq!(mdns_devs.len(), 1);
        assert_eq!(mdns_devs[0].endpoint(), "192.168.1.91:38455");
        assert!(mdns_devs[0].tls);
    }

    #[test]
    fn test_daemon_android_auto_reconnect_bounded_and_respects_flag_and_manual_stop() {
        use crate::android::{AndroidCaptureSession, AndroidManager};
        use crate::backend::linux::LinuxAudioBackend;
        use crate::util::{CommandResult, MockRunner};

        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let state_path = dir.path().join("state.json");
        let fake_adb = dir.path().join("adb");
        fs::write(&fake_adb, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_adb, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let connect_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let connect_calls_c = Arc::clone(&connect_calls);
        let runner = Arc::new(MockRunner::new(move |args, _| {
            let joined = args.join(" ");
            if joined.contains("connect 192.168.1.92:5555") {
                connect_calls_c.fetch_add(1, Ordering::SeqCst);
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "connected to 192.168.1.92:5555\n".to_string(),
                    stderr: String::new(),
                });
            }
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }));

        let backend: Arc<dyn crate::backend::AudioBackend> =
            Arc::new(LinuxAudioBackend::with_runner(Arc::clone(&runner) as _));
        // Create an executable stub with a nonexistent shebang so `find_scrcpy()` selects it
        // (never falling back to any system `scrcpy`) while `Command::spawn` fails deterministically.
        let failing_scrcpy = dir.path().join("failing-scrcpy");
        fs::write(
            &failing_scrcpy,
            b"#!/nonexistent/soundhop-test-interpreter\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&failing_scrcpy, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let android_mgr = Arc::new(AndroidManager::with_runner(
            &failing_scrcpy.to_string_lossy(),
            &fake_adb.to_string_lossy(),
            runner,
        ));
        let android_session = Arc::new(AndroidCaptureSession::new(
            Arc::clone(&android_mgr),
            Arc::clone(&backend),
        ));
        let mut controller = Controller::new(
            None,
            None,
            Some(backend),
            Some(cfg_path),
            Some(state_path),
            false,
        );
        controller.android_manager = android_mgr;
        controller.android_session = android_session;
        let controller = Arc::new(controller);
        controller.set_save_enabled(false);

        // Seed state with a previously active/known Wi-Fi Android device in android_history.
        {
            let mut st = lock_or_recover(&controller.state);
            st.android_active = true;
            st.android_serial = "192.168.1.92:5555".to_string();
            st.android_model = "Pixel 8".to_string();
            st.remember_android_device(
                "192.168.1.92:5555",
                "Pixel 8",
                "Google",
                "192.168.1.92",
                5555,
                true,
                true,
                Some(now_secs()),
            );
        }

        let daemon = Daemon::with_controller(Arc::clone(&controller), None);
        let mut tracker = AndroidSupervisorState {
            max_reconnect_attempts: 2,
            backoff_base: Duration::ZERO,
            ..Default::default()
        };

        // 1. auto_reconnect = false -> zero reconnect attempts.
        {
            let mut cfg = lock_or_recover(&daemon.controller.config);
            cfg.android.auto_switch_wifi = false;
            cfg.android.auto_reconnect = false;
        }
        daemon.run_android_supervisor_tick(&mut tracker);
        assert_eq!(tracker.reconnect_attempts, 0);
        assert_eq!(connect_calls.load(Ordering::SeqCst), 0);

        // 2. auto_reconnect = true -> attempts bounded to max_reconnect_attempts (2).
        lock_or_recover(&daemon.controller.config)
            .android
            .auto_reconnect = true;
        daemon.run_android_supervisor_tick(&mut tracker);
        daemon.run_android_supervisor_tick(&mut tracker);
        daemon.run_android_supervisor_tick(&mut tracker);
        assert_eq!(tracker.reconnect_attempts, 2);
        assert_eq!(connect_calls.load(Ordering::SeqCst), 2);

        // 3. Manual stop resets and prevents further auto-reconnect attempts.
        tracker.reconnect_attempts = 0;
        let _ = daemon.handle_ipc(serde_json::json!({ "cmd": "android_stop" }));
        daemon.run_android_supervisor_tick(&mut tracker);
        assert_eq!(tracker.reconnect_attempts, 0);
        assert_eq!(connect_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_daemon_pairing_v2_ipc_commands() {
        let dir_resp = tempfile::tempdir().unwrap();
        let dir_init = tempfile::tempdir().unwrap();
        let resp_daemon = Daemon::new(
            Some(dir_resp.path().join("config.toml")),
            Some(dir_resp.path().join("state.json")),
            false,
            None,
        );
        let init_daemon = Daemon::new(
            Some(dir_init.path().join("config.toml")),
            Some(dir_init.path().join("state.json")),
            false,
            None,
        );

        // Bind responder PairingServer on an ephemeral loopback port
        let resp_identity = resp_daemon.controller.device_identity().unwrap();
        let resp_manager = resp_daemon.controller.pairing_manager();
        let resp_ctrl_weak = Arc::downgrade(&resp_daemon.controller);
        resp_manager.set_on_paired(move |peer| {
            if let Some(ctrl) = resp_ctrl_weak.upgrade() {
                lock_or_recover(&ctrl.state).upsert_trusted_peer(peer);
                ctrl.save();
            }
        });
        let srv = PairingServer::start(
            std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0),
            resp_identity,
            "Responder Host".to_string(),
            resp_manager,
        )
        .unwrap();
        let pair_port = srv.local_addr().port();
        *lock_or_recover(&resp_daemon.pairing_server) = Some(srv);

        // 1. Headless code flow via IPC: pair_code -> pair_request -> pair_list -> pair_revoke
        let code_resp = resp_daemon.handle_ipc(serde_json::json!({ "cmd": "pair_code" }));
        assert_eq!(code_resp["ok"], true);
        let code = code_resp["code"].as_str().unwrap().to_string();

        let req_resp = init_daemon.handle_ipc(serde_json::json!({
            "cmd": "pair_request",
            "host": "127.0.0.1",
            "pair_port": pair_port,
            "code": code,
        }));
        assert_eq!(req_resp["ok"], true);
        assert_eq!(req_resp["paired"], true);

        let list_init = init_daemon.handle_ipc(serde_json::json!({ "cmd": "pair_list" }));
        assert_eq!(list_init["ok"], true);
        let trusted = list_init["trusted_peers"].as_array().unwrap();
        assert_eq!(trusted.len(), 1);
        let resp_dev_id = trusted[0]["device_id"].as_str().unwrap().to_string();
        assert!(
            trusted[0].get("pairwise_secret").is_none(),
            "pair_list must never expose raw pairwise_secret"
        );

        let revoke_resp = init_daemon.handle_ipc(serde_json::json!({
            "cmd": "pair_revoke",
            "device_id": resp_dev_id,
        }));
        assert_eq!(revoke_resp["ok"], true);
        assert_eq!(revoke_resp["revoked"], true);
        let list_after = init_daemon.handle_ipc(serde_json::json!({ "cmd": "pair_list" }));
        assert!(list_after["trusted_peers"].as_array().unwrap().is_empty());

        // 2. Interactive deny flow via IPC: pair_request -> pair_pending -> pair_deny
        let init_clone = Arc::clone(&init_daemon);
        let client_thread = thread::spawn(move || {
            init_clone.handle_ipc(serde_json::json!({
                "cmd": "pair_request",
                "host": "127.0.0.1",
                "pair_port": pair_port,
            }))
        });

        let pending_id = loop {
            let p = resp_daemon.handle_ipc(serde_json::json!({ "cmd": "pair_pending" }));
            let arr = p["requests"].as_array().unwrap();
            if !arr.is_empty() {
                break arr[0]["request_id"].as_str().unwrap().to_string();
            }
            thread::sleep(Duration::from_millis(10));
        };
        let deny_resp = resp_daemon.handle_ipc(serde_json::json!({
            "cmd": "pair_deny",
            "request_id": pending_id,
        }));
        assert_eq!(deny_resp["ok"], true);
        assert_eq!(deny_resp["denied"], true);

        let client_res = client_thread.join().unwrap();
        assert_eq!(client_res["ok"], false);

        resp_daemon.shutdown();
    }

    #[test]
    fn test_daemon_prunes_disappeared_web_adb_reverse_serials_and_cleans_stale_on_startup() {
        use crate::android::AndroidManager;
        use crate::backend::linux::LinuxAudioBackend;
        use crate::util::{CommandResult, MockRunner};

        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let state_path = dir.path().join("state.json");
        let fake_adb = dir.path().join("adb");
        fs::write(&fake_adb, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_adb, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let show_device = Arc::new(AtomicBool::new(true));
        let show_device_c = Arc::clone(&show_device);
        let removed_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
        let removed_cmds_c = Arc::clone(&removed_cmds);

        let runner = Arc::new(MockRunner::new(move |args, _| {
            let joined = args.join(" ");
            if joined.contains("devices -l") {
                let stdout = if show_device_c.load(Ordering::SeqCst) {
                    "List of devices attached\nUSB999\tdevice product:shiba model:Pixel_8 device:shiba transport_id:1\n"
                        .to_string()
                } else {
                    "List of devices attached\n".to_string()
                };
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout,
                    stderr: String::new(),
                });
            }
            if joined.contains("reverse --remove") {
                removed_cmds_c.lock().unwrap().push(joined);
            }
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }));

        let backend = Arc::new(LinuxAudioBackend::with_runner(Arc::clone(&runner) as _));
        let android_mgr = Arc::new(AndroidManager::with_runner(
            "",
            &fake_adb.to_string_lossy(),
            runner,
        ));
        let mut controller = Controller::new(
            None,
            None,
            Some(backend),
            Some(cfg_path),
            Some(state_path),
            false,
        );
        controller.android_manager = android_mgr;
        let controller = Arc::new(controller);
        controller.set_save_enabled(false);
        {
            let mut cfg = lock_or_recover(&controller.config);
            cfg.sharing.enabled = false;
            cfg.sharing.web_enabled = false;
            cfg.android.auto_switch_wifi = false;
            cfg.android.auto_reconnect = false;
        }
        let daemon = Daemon::with_controller(Arc::clone(&controller), None);

        // 1. Stale web_adb_reverse_serials from an unclean shutdown are cleaned up in setup_sharing().
        {
            let mut st = lock_or_recover(&daemon.controller.state);
            st.web_adb_reverse_serials.push("STALE_USB".to_string());
        }
        daemon.setup_sharing();
        assert!(lock_or_recover(&daemon.controller.state)
            .web_adb_reverse_serials
            .is_empty());
        assert!(removed_cmds
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("STALE_USB") && c.contains("reverse --remove-all")));

        // 2. Active reverse tunnel stays while USB999 is present, and is pruned when it disappears.
        removed_cmds.lock().unwrap().clear();
        daemon
            .controller
            .web_adb_reverse(Some("USB999"), Some(4717), true, false)
            .unwrap();
        assert_eq!(
            lock_or_recover(&daemon.controller.state).web_adb_reverse_serials,
            vec!["USB999".to_string()]
        );

        let mut tracker = AndroidSupervisorState::default();
        daemon.run_android_supervisor_tick(&mut tracker);
        assert_eq!(
            lock_or_recover(&daemon.controller.state).web_adb_reverse_serials,
            vec!["USB999".to_string()]
        );

        show_device.store(false, Ordering::SeqCst);
        daemon.run_android_supervisor_tick(&mut tracker);
        assert!(lock_or_recover(&daemon.controller.state)
            .web_adb_reverse_serials
            .is_empty());
        assert!(daemon
            .controller
            .android_manager
            .tracked_reverse_tunnels()
            .is_empty());
        assert!(removed_cmds
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("USB999") && c.contains("reverse --remove")));
    }

    #[cfg(unix)]
    #[test]
    fn test_daemon_android_bluetooth_pause_resume_and_playback_exempt() {
        use crate::android::{AndroidCaptureSession, AndroidManager};
        use crate::backend::linux::LinuxAudioBackend;
        use crate::util::{CommandResult, MockRunner};

        const BT_CONNECTED_DUMP: &str = "\
- STREAM_MUSIC:
   Devices: bt_a2dp(80)
AudioDeviceBroker:
  Connected devices:
    [DeviceInfo: type:0x80 (bt_a2dp) name:Redmi Buds 6 Pro addr:XX:XX:XX:XX:E3:5F codec: 23000000]
";
        const BT_DISCONNECTED_DUMP: &str = "\
- STREAM_MUSIC:
   Devices: speaker(2)
AudioDeviceBroker:
  Connected devices:
    [DeviceInfo: type:0x10 (bt_sco) name: addr:XX:XX:XX:XX:00:00 codec: 0]
";

        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let state_path = dir.path().join("state.json");
        let fake_adb = dir.path().join("adb");
        let fake_scrcpy = dir.path().join("scrcpy");
        fs::write(&fake_adb, b"#!/bin/sh\n").unwrap();
        fs::write(&fake_scrcpy, b"#!/bin/sh\nexec sleep 30\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_adb, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&fake_scrcpy, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // 0 = disconnected, 1 = connected, 2 = adb error
        let bt_mode = Arc::new(std::sync::atomic::AtomicU8::new(1));
        let bt_mode_c = Arc::clone(&bt_mode);
        let runner = Arc::new(MockRunner::new(move |args, _| {
            let joined = args.join(" ");
            if joined.contains("dumpsys audio") {
                return match bt_mode_c.load(Ordering::SeqCst) {
                    1 => Ok(CommandResult {
                        args: args.to_vec(),
                        returncode: 0,
                        stdout: BT_CONNECTED_DUMP.to_string(),
                        stderr: String::new(),
                    }),
                    2 => Ok(CommandResult {
                        args: args.to_vec(),
                        returncode: 1,
                        stdout: String::new(),
                        stderr: "adb: device offline".to_string(),
                    }),
                    _ => Ok(CommandResult {
                        args: args.to_vec(),
                        returncode: 0,
                        stdout: BT_DISCONNECTED_DUMP.to_string(),
                        stderr: String::new(),
                    }),
                };
            }
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }));

        let backend: Arc<dyn crate::backend::AudioBackend> =
            Arc::new(LinuxAudioBackend::with_runner(Arc::clone(&runner) as _));
        let android_mgr = Arc::new(AndroidManager::with_runner(
            &fake_scrcpy.to_string_lossy(),
            &fake_adb.to_string_lossy(),
            runner,
        ));
        let android_session = Arc::new(AndroidCaptureSession::new(
            Arc::clone(&android_mgr),
            Arc::clone(&backend),
        ));
        let mut controller = Controller::new(
            None,
            None,
            Some(backend),
            Some(cfg_path),
            Some(state_path),
            false,
        );
        controller.android_manager = android_mgr;
        controller.android_session = android_session;
        let controller = Arc::new(controller);
        controller.set_save_enabled(false);
        {
            let mut cfg = lock_or_recover(&controller.config);
            cfg.android.auto_switch_wifi = false;
            cfg.android.auto_reconnect = true;
            cfg.android.bluetooth_policy = "pause_and_resume".to_string();
        }
        let daemon = Daemon::with_controller(Arc::clone(&controller), None);
        let mut tracker = AndroidSupervisorState {
            bt_check_interval: Duration::ZERO,
            bt_resume_debounce: Duration::ZERO,
            ..Default::default()
        };

        // 1. android_start with BT connected on "output" -> paused_for_bluetooth (no scrcpy spawned).
        let start_out = daemon.handle_ipc(serde_json::json!({
            "cmd": "android_start",
            "serial": "192.168.1.99:5555",
            "device_name": "Xiaomi 2211133G",
            "codec": "aac",
            "source": "output",
            "as_mic": false,
        }));
        assert_eq!(start_out["ok"], true);
        assert_eq!(start_out["paused_for_bluetooth"], true);
        assert_eq!(start_out["bluetooth_device"], "Redmi Buds 6 Pro");
        assert!(!daemon.controller.android_session.is_active());
        assert!(daemon.controller.android_session.is_paused_for_bluetooth());

        // 5a. android_resume while BT still connected returns error.
        let resume_err = daemon.handle_ipc(serde_json::json!({ "cmd": "android_resume" }));
        assert_eq!(resume_err["ok"], false);
        assert!(resume_err["error"]
            .as_str()
            .unwrap()
            .contains("Redmi Buds 6 Pro"));

        // 1b. BT disconnects -> supervisor tick resumes scrcpy automatically.
        bt_mode.store(0, Ordering::SeqCst);
        daemon.run_android_supervisor_tick(&mut tracker);
        assert!(daemon.controller.android_session.is_active());
        assert!(!daemon.controller.android_session.is_paused_for_bluetooth());

        // 3. Mid-session BT connect -> pauses scrcpy; ADB error does NOT falsely resume; BT disconnect resumes.
        bt_mode.store(1, Ordering::SeqCst);
        daemon.run_android_supervisor_tick(&mut tracker);
        assert!(!daemon.controller.android_session.is_active());
        assert!(daemon.controller.android_session.is_paused_for_bluetooth());

        bt_mode.store(2, Ordering::SeqCst);
        daemon.run_android_supervisor_tick(&mut tracker);
        assert!(!daemon.controller.android_session.is_active());
        assert!(
            daemon.controller.android_session.is_paused_for_bluetooth(),
            "transient ADB error must not trigger resume"
        );

        bt_mode.store(0, Ordering::SeqCst);
        daemon.run_android_supervisor_tick(&mut tracker);
        assert!(daemon.controller.android_session.is_active());

        // 4. android_stop while paused clears pause and prevents auto-resume on BT disconnect.
        bt_mode.store(1, Ordering::SeqCst);
        daemon.run_android_supervisor_tick(&mut tracker);
        assert!(daemon.controller.android_session.is_paused_for_bluetooth());
        let stop_res = daemon.handle_ipc(serde_json::json!({ "cmd": "android_stop" }));
        assert_eq!(stop_res["ok"], true);
        assert!(!daemon.controller.android_session.is_paused_for_bluetooth());
        bt_mode.store(0, Ordering::SeqCst);
        daemon.run_android_supervisor_tick(&mut tracker);
        assert!(!daemon.controller.android_session.is_active());

        // 5b. android_resume succeeds immediately once BT is disconnected.
        bt_mode.store(1, Ordering::SeqCst);
        let _ = daemon.handle_ipc(serde_json::json!({
            "cmd": "android_start",
            "serial": "192.168.1.99:5555",
            "device_name": "Xiaomi 2211133G",
            "source": "output",
        }));
        assert!(daemon.controller.android_session.is_paused_for_bluetooth());
        bt_mode.store(0, Ordering::SeqCst);
        let resume_ok = daemon.handle_ipc(serde_json::json!({ "cmd": "android_resume" }));
        assert_eq!(resume_ok["ok"], true);
        assert!(daemon.controller.android_session.is_active());
        let _ = daemon.handle_ipc(serde_json::json!({ "cmd": "android_stop" }));

        // 2. android_start with BT connected on "playback" starts scrcpy normally (exempt from BT pause).
        bt_mode.store(1, Ordering::SeqCst);
        let start_pb = daemon.handle_ipc(serde_json::json!({
            "cmd": "android_start",
            "serial": "192.168.1.99:5555",
            "device_name": "Xiaomi 2211133G",
            "codec": "aac",
            "source": "playback",
            "as_mic": false,
        }));
        assert_eq!(start_pb["ok"], true);
        assert!(start_pb.get("paused_for_bluetooth").is_none());
        assert!(daemon.controller.android_session.is_active());
        assert!(!daemon.controller.android_session.is_paused_for_bluetooth());

        // Supervisor tick also leaves "playback" active even while BT is connected.
        daemon.run_android_supervisor_tick(&mut tracker);
        assert!(daemon.controller.android_session.is_active());
        assert!(!daemon.controller.android_session.is_paused_for_bluetooth());

        let _ = daemon.controller.android_session.stop();
    }

    #[test]
    fn test_daemon_instance_lock_prevents_dual_start() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("daemon.sock");
        let make_daemon = || {
            let mut cfg = crate::config::Config::default();
            cfg.sharing.enabled = false;
            cfg.discovery.udp = false;
            cfg.discovery.mdns = false;
            cfg.android.mdns_discovery = false;
            cfg.connection.auto_connect = false;
            let runner = Arc::new(crate::util::MockRunner::new(|args, _| {
                Ok(crate::util::CommandResult {
                    args: args.to_vec(),
                    returncode: 1,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }));
            let backend = Arc::new(crate::backend::linux::LinuxAudioBackend::with_runner(runner));
            let ctrl = Arc::new(Controller::new(
                Some(cfg),
                Some(crate::state::State::default()),
                Some(backend),
                None,
                None,
                false,
            ));
            ctrl.set_save_enabled(false);
            Daemon::with_controller_for_test(ctrl, Some(sock.clone()))
        };

        let d1 = make_daemon();
        let d2 = make_daemon();
        d1.start().expect("first daemon should acquire lock and start");
        let err = d2.start().unwrap_err();
        assert_eq!(err, "SoundHop daemon is already running");

        d1.shutdown();
        let d3 = make_daemon();
        d3.start().expect("new daemon should start after shutdown");
        d3.shutdown();
    }

    #[test]
    fn test_probe_connected_peers_checks_all_multiroom_peers() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open_port = listener.local_addr().unwrap().port();
        let closed_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };

        let ctrl = Arc::new(Controller::new(
            Some(crate::config::Config::default()),
            Some(crate::state::State::default()),
            Some(Arc::new(crate::backend::linux::LinuxAudioBackend::with_runner(Arc::new(crate::util::MockRunner::new(|args, _| Ok(crate::util::CommandResult { args: args.to_vec(), returncode: 0, stdout: String::new(), stderr: String::new() })))))),
            None,
            None,
            false,
        ));
        ctrl.set_save_enabled(false);
        let daemon = Daemon::with_controller_for_test(ctrl, None);

        let mut st = crate::state::State::default();
        st.connected_peer = "p1".to_string();
        st.connected_host = "127.0.0.1".to_string();
        st.connected_port = open_port;
        st.multiroom_peers = vec![
            crate::state::ActivePeerSession {
                peer_id: "p1".to_string(),
                name: "Room 1".to_string(),
                host: "127.0.0.1".to_string(),
                port: open_port,
                sink_name: "soundhop_p1".to_string(),
                module_id: 1,
            },
            crate::state::ActivePeerSession {
                peer_id: "p2".to_string(),
                name: "Room 2".to_string(),
                host: "127.0.0.1".to_string(),
                port: closed_port,
                sink_name: "soundhop_p2".to_string(),
                module_id: 2,
            },
        ];
        assert!(!daemon.probe_connected_peers(&st));

        st.multiroom_peers.pop();
        assert!(daemon.probe_connected_peers(&st));
    }

    use super::*;
    use crate::backend::AudioBackend;
    use mdns_sd::ServiceInfo;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use std::thread;

    #[test]
    fn test_parse_adb_devices_and_encoders() {
        let adb_out = "List of devices attached\nR58M123456\tdevice usb:1-2 product:beyond1 model:SM_G973F device:beyond1 transport_id:1\n192.168.1.80:5555\tdevice product:pixel model:Pixel_8 device:shiba transport_id:2\n";
        let devs = parse_adb_devices_output(adb_out);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].serial, "R58M123456");
        assert_eq!(devs[0].model, "SM_G973F");
        assert!(!devs[0].is_wifi);
        assert!(devs[1].is_wifi);
        assert_eq!(devs[1].ip, "192.168.1.80");
        assert_eq!(devs[1].port, 5555);

        let enc_out = "List of audio encoders:\n    --audio-codec=opus --audio-encoder=c2.android.opus.encoder\n    --audio-codec=aac --audio-encoder=c2.android.aac.encoder\n";
        let info = parse_scrcpy_encoders(enc_out);
        assert!(info.codecs.contains_key("opus"));
        assert!(info.codecs.contains_key("aac"));
    }

    #[test]
    fn test_validate_adb_target_and_capture_args() {
        assert_eq!(
            validate_adb_target("192.168.1.10:5555").unwrap(),
            "192.168.1.10:5555"
        );
        assert!(validate_adb_target("--help").is_err());
        assert!(validate_adb_target("-s").is_err());
        assert!(validate_adb_target("abc def").is_err());
        assert!(validate_adb_target("   ").is_err());

        let dir = tempfile::tempdir().unwrap();
        let fake_scrcpy = dir.path().join("scrcpy");
        fs::write(&fake_scrcpy, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_scrcpy, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mgr = AndroidManager::new(&fake_scrcpy.to_string_lossy(), "");

        assert!(mgr
            .build_capture_args("-evil", "opus", Some("output"), None, None, false)
            .is_err());
        assert!(mgr
            .build_capture_args("R58M123", "opus", Some("invalid_source"), None, None, false)
            .is_err());
        let args = mgr
            .build_capture_args("R58M123", "opus", Some("output"), Some(50), None, false)
            .unwrap();
        assert!(args.contains(&"--audio-source=output".to_string()));
        assert!(args.contains(&"R58M123".to_string()));
    }

    #[test]
    fn test_build_capture_args_gates_audio_dup_on_playback_source() {
        let dir = tempfile::tempdir().unwrap();
        let fake_scrcpy = dir.path().join("scrcpy");
        fs::write(&fake_scrcpy, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_scrcpy, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mgr = AndroidManager::new(&fake_scrcpy.to_string_lossy(), "");

        for src in [None, Some("output"), Some("mic")] {
            let args = mgr
                .build_capture_args("R58M123", "opus", src, Some(50), None, true)
                .unwrap();
            assert!(
                !args.contains(&"--audio-dup".to_string()),
                "unexpected --audio-dup for source {src:?}: {args:?}"
            );
        }

        for src in [Some("playback"), Some(" Playback ")] {
            let args = mgr
                .build_capture_args("R58M123", "opus", src, Some(50), None, true)
                .unwrap();
            assert!(args.contains(&"--audio-source=playback".to_string()));
            assert!(
                args.contains(&"--audio-dup".to_string()),
                "expected --audio-dup for source {src:?}: {args:?}"
            );
        }

        let no_dup = mgr
            .build_capture_args("R58M123", "opus", Some("playback"), Some(50), None, false)
            .unwrap();
        assert!(!no_dup.contains(&"--audio-dup".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn test_start_fails_when_scrcpy_exits_immediately_nonzero() {
        use crate::backend::linux::LinuxAudioBackend;
        use crate::util::{CommandResult, MockRunner};

        let dir = tempfile::tempdir().unwrap();
        let fake_scrcpy = dir.path().join("scrcpy");
        fs::write(
            &fake_scrcpy,
            b"#!/bin/sh\necho \"ERROR: --audio-dup is specific to --audio-source=playback\" >&2\nexit 1\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_scrcpy, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mgr = Arc::new(AndroidManager::new(&fake_scrcpy.to_string_lossy(), ""));
        let runner = Arc::new(MockRunner::new(|args, _| {
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }));
        let backend: Arc<dyn AudioBackend> = Arc::new(LinuxAudioBackend::with_runner(runner));
        let session = AndroidCaptureSession::new(mgr, backend);

        let err = session
            .start(
                "R58M123",
                "Pixel",
                Some("opus"),
                Some("output"),
                false,
                None,
                None,
                false,
            )
            .expect_err("start should fail when scrcpy exits immediately with non-zero status");
        assert!(
            err.to_string()
                .contains("--audio-dup is specific to --audio-source=playback"),
            "unexpected error: {err}"
        );
        assert!(!session.is_active());
    }

    #[cfg(unix)]
    #[test]
    fn test_virtual_mic_cleanup_on_exited_child_and_load_failure() {
        use crate::backend::linux::LinuxAudioBackend;
        use crate::util::{CommandResult, MockRunner};
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let fake_scrcpy = dir.path().join("scrcpy");
        fs::write(&fake_scrcpy, b"#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_scrcpy, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mgr = Arc::new(AndroidManager::new(&fake_scrcpy.to_string_lossy(), ""));

        // Case 1: child exits on its own -> status()/is_active() cleans up modules and restores source.
        let fail_remap = Arc::new(AtomicBool::new(false));
        let fail_remap_c = Arc::clone(&fail_remap);
        let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_c = Arc::clone(&calls);

        let runner = Arc::new(MockRunner::new(move |args, _| {
            let joined = args.join(" ");
            calls_c.lock().unwrap().push(joined.clone());
            if joined.contains("load-module module-null-sink") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "101\n".to_string(),
                    stderr: String::new(),
                });
            }
            if joined.contains("load-module module-remap-source") {
                if fail_remap_c.load(Ordering::SeqCst) {
                    return Ok(CommandResult {
                        args: args.to_vec(),
                        returncode: 1,
                        stdout: String::new(),
                        stderr: "module load failed".to_string(),
                    });
                }
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "102\n".to_string(),
                    stderr: String::new(),
                });
            }
            if joined.contains("info") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "Default Source: alsa_input.orig_mic\n".to_string(),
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
        let backend: Arc<dyn AudioBackend> = Arc::new(LinuxAudioBackend::with_runner(runner));
        let session = AndroidCaptureSession::new(Arc::clone(&mgr), Arc::clone(&backend));

        let _ = session
            .start("R58M123", "Pixel", None, None, true, None, None, false)
            .expect("start should succeed");

        // Wait briefly for the immediate-exit fake scrcpy child to terminate.
        for _ in 0..50 {
            if !session.is_active() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!session.is_active());
        let recorded = calls.lock().unwrap().clone();
        assert!(
            recorded.iter().any(|c| c.contains("unload-module 102")),
            "expected remap-source module 102 to be unloaded; calls: {recorded:?}"
        );
        assert!(
            recorded.iter().any(|c| c.contains("unload-module 101")),
            "expected null-sink module 101 to be unloaded; calls: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .any(|c| c.contains("set-default-source alsa_input.orig_mic")),
            "expected default source to be restored; calls: {recorded:?}"
        );

        // Case 2: module-remap-source fails -> null-sink 101 is unloaded and default source is NOT changed.
        calls.lock().unwrap().clear();
        fail_remap.store(true, Ordering::SeqCst);
        let err = session
            .start("R58M123", "Pixel", None, None, true, None, None, false)
            .expect_err("start should fail when remap-source load fails");
        assert!(err.to_string().contains("virtual mic source"));
        let recorded2 = calls.lock().unwrap().clone();
        assert!(
            recorded2.iter().any(|c| c.contains("unload-module 101")),
            "expected null-sink 101 to be rolled back; calls: {recorded2:?}"
        );
        assert!(
            !recorded2
                .iter()
                .any(|c| c.contains("set-default-source soundhop_android_mic")),
            "must not switch default source when remap-source failed; calls: {recorded2:?}"
        );
    }

    #[test]
    fn test_aarch64_scrcpy_checksum_fails_closed_and_verifies() {
        // Linux aarch64 v3.1 has no pinned upstream checksum -> must fail closed.
        let err = resolve_scrcpy_sha256("linux", "aarch64", DEFAULT_SCRCPY_VERSION, None)
            .expect_err("linux/aarch64 must fail closed without an explicit verified SHA-256");
        let msg = err.to_string();
        assert!(msg.contains("aarch64"), "unexpected error: {msg}");
        assert!(msg.contains("scrcpy"), "unexpected error: {msg}");

        // Custom unpinned version also fails closed without an explicit SHA-256.
        assert!(resolve_scrcpy_sha256("linux", "x86_64", "9.9.9", None).is_err());

        // Pinned platforms resolve cleanly.
        assert_eq!(
            resolve_scrcpy_sha256("linux", "x86_64", DEFAULT_SCRCPY_VERSION, None).unwrap(),
            SCRCPY_V3_1_SHA256_LINUX_X86_64
        );
        assert_eq!(
            resolve_scrcpy_sha256("windows", "x86_64", DEFAULT_SCRCPY_VERSION, None).unwrap(),
            SCRCPY_V3_1_SHA256_WIN64
        );

        // Explicit verified hash is accepted on aarch64.
        let explicit = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        assert_eq!(
            resolve_scrcpy_sha256("linux", "aarch64", DEFAULT_SCRCPY_VERSION, Some(explicit))
                .unwrap(),
            explicit
        );

        // Checksum verification enforces constant-time match and rejects mismatches.
        assert!(verify_scrcpy_sha256(explicit, &explicit.to_uppercase()).is_ok());
        assert!(verify_scrcpy_sha256("deadbeef", explicit).is_err());
        assert!(verify_scrcpy_sha256(explicit, "").is_err());
    }

    #[test]
    fn test_mdns_discovery_flag_gates_adb_wireless_discovery() {
        use crate::util::MockRunner;
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().unwrap();
        let fake_adb = dir.path().join("adb");
        fs::write(&fake_adb, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_adb, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_c = Arc::clone(&call_count);
        let runner = Arc::new(MockRunner::new(move |args, _| {
            call_count_c.fetch_add(1, Ordering::SeqCst);
            if args.iter().any(|a| a == "mdns") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "List of discovered mdns services\nadb-R58M123-abc123\t_adb-tls-connect._tcp.\t192.168.1.77:37123\npixel8-tcp\t_adb._tcp.\t192.168.1.88:5555\npublic-host\t_adb._tcp.\t8.8.8.8:5555\n".to_string(),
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

        let mgr = AndroidManager::with_runner("", &fake_adb.to_string_lossy(), runner);

        // Disabled flag: returns empty without running adb.
        let disabled = mgr.discover_mdns_devices(false, Duration::ZERO);
        assert!(disabled.is_empty());
        assert_eq!(call_count.load(Ordering::SeqCst), 0);

        // Enabled flag: returns both private TLS and TCP endpoints, filtering out public IPs.
        let enabled = mgr.discover_mdns_devices(true, Duration::ZERO);
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
        assert_eq!(enabled.len(), 2);
        assert!(enabled
            .iter()
            .any(|d| d.endpoint() == "192.168.1.77:37123" && d.tls));
        assert!(enabled
            .iter()
            .any(|d| d.endpoint() == "192.168.1.88:5555" && !d.tls));

        // ServiceInfo parser handles `_adb-tls-connect._tcp.local.` cleanly.
        let empty_props: &[(&str, &str)] = &[];
        let info = ServiceInfo::new(
            ADB_MDNS_TLS_CONNECT_SERVICE_TYPE,
            "adb-pixel-8",
            "pixel8.local.",
            "192.168.1.99",
            41234,
            empty_props,
        )
        .unwrap();
        let parsed = parse_adb_mdns_service_info(&info).expect("should parse private ADB mDNS");
        assert_eq!(parsed.name, "adb-pixel-8");
        assert_eq!(parsed.endpoint(), "192.168.1.99:41234");
        assert!(parsed.tls);
    }

    #[test]
    fn test_auto_switch_wifi_flag_gates_usb_to_tcpip_switch() {
        use crate::util::MockRunner;

        let dir = tempfile::tempdir().unwrap();
        let fake_adb = dir.path().join("adb");
        fs::write(&fake_adb, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_adb, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_c = Arc::clone(&calls);
        let runner = Arc::new(MockRunner::new(move |args, _| {
            let joined = args.join(" ");
            calls_c.lock().unwrap().push(joined.clone());
            if joined.contains("ip -f inet addr show wlan0") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "    inet 192.168.1.64/24 brd 192.168.1.255 scope global wlan0\n"
                        .to_string(),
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
            if joined.contains("connect 192.168.1.64:5555") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "connected to 192.168.1.64:5555\n".to_string(),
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

        let mgr = AndroidManager::with_runner("", &fake_adb.to_string_lossy(), runner);
        let usb_dev = AdbDevice {
            serial: "R58M123456".to_string(),
            state: "device".to_string(),
            model: "Pixel_8".to_string(),
            product: "shiba".to_string(),
            device: "shiba".to_string(),
            transport_id: "1".to_string(),
            is_wifi: false,
            ip: String::new(),
            port: 5555,
            android_version: "14".to_string(),
            sdk_version: 34,
            manufacturer: "Google".to_string(),
        };

        // Disabled flag: returns Ok(None) and makes zero adb calls.
        let skipped = mgr
            .auto_switch_usb_to_wifi(&usb_dev, false, 5555)
            .expect("disabled auto_switch_wifi should succeed with None");
        assert!(skipped.is_none());
        assert!(calls.lock().unwrap().is_empty());

        // Enabled flag: switches USB device to Wi-Fi and returns outcome.
        let outcome = mgr
            .auto_switch_usb_to_wifi(&usb_dev, true, 5555)
            .expect("enabled auto_switch_wifi should succeed")
            .expect("expected WifiSwitchOutcome");
        assert_eq!(outcome.usb_serial, "R58M123456");
        assert_eq!(outcome.wifi_serial, "192.168.1.64:5555");
        assert_eq!(outcome.ip, "192.168.1.64");
        assert_eq!(outcome.port, 5555);
        assert_eq!(outcome.model, "Pixel_8");

        let recorded = calls.lock().unwrap().clone();
        assert!(recorded.iter().any(|c| c.contains("tcpip 5555")));
        assert!(recorded
            .iter()
            .any(|c| c.contains("connect 192.168.1.64:5555")));
    }

    fn make_fake_adb(dir: &tempfile::TempDir) -> PathBuf {
        let fake_adb = dir.path().join("adb");
        fs::write(&fake_adb, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_adb, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fake_adb
    }

    #[test]
    fn test_tool_status_adb_ready_vs_scrcpy_ready() {
        use crate::util::MockRunner;

        let adb_only = ToolStatus {
            scrcpy_path: None,
            scrcpy_version: String::new(),
            adb_path: Some(PathBuf::from("/usr/bin/adb")),
            adb_version: "1.0.41".to_string(),
            is_managed: false,
        };
        assert!(adb_only.adb_ready());
        assert!(!adb_only.scrcpy_ready());
        assert!(!adb_only.ready());

        let scrcpy_only = ToolStatus {
            scrcpy_path: Some(PathBuf::from("/usr/bin/scrcpy")),
            scrcpy_version: "3.1".to_string(),
            adb_path: None,
            adb_version: String::new(),
            is_managed: false,
        };
        assert!(!scrcpy_only.adb_ready());
        assert!(!scrcpy_only.scrcpy_ready());
        assert!(!scrcpy_only.ready());

        let both = ToolStatus {
            scrcpy_path: Some(PathBuf::from("/usr/bin/scrcpy")),
            scrcpy_version: "3.1".to_string(),
            adb_path: Some(PathBuf::from("/usr/bin/adb")),
            adb_version: "1.0.41".to_string(),
            is_managed: false,
        };
        assert!(both.adb_ready());
        assert!(both.scrcpy_ready());
        assert!(both.ready());

        let neither = ToolStatus {
            scrcpy_path: None,
            scrcpy_version: String::new(),
            adb_path: None,
            adb_version: String::new(),
            is_managed: false,
        };
        assert!(!neither.adb_ready());
        assert!(!neither.scrcpy_ready());
        assert!(!neither.ready());

        let dir = tempfile::tempdir().unwrap();
        let fake_adb = make_fake_adb(&dir);
        let runner = Arc::new(MockRunner::new(move |args, _| {
            let joined = args.join(" ");
            if joined.ends_with(" version") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "Android Debug Bridge version 1.0.41\nVersion 35.0.0\n".to_string(),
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
        let mgr = AndroidManager::with_runner("", &fake_adb.to_string_lossy(), runner);
        let status = mgr.get_tool_status();
        assert!(status.adb_ready());
        assert_eq!(status.adb_version, "1.0.41");
        assert_eq!(status.ready(), status.scrcpy_ready());
    }

    #[test]
    fn test_reverse_tunnel_setup_list_and_remove() {
        use crate::util::MockRunner;

        let dir = tempfile::tempdir().unwrap();
        let fake_adb = make_fake_adb(&dir);

        let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_c = Arc::clone(&calls);
        let mode = Arc::new(Mutex::new("ok".to_string()));
        let mode_c = Arc::clone(&mode);

        let runner = Arc::new(MockRunner::new(move |args, _| {
            calls_c.lock().unwrap().push(args.to_vec());
            let cur_mode = mode_c.lock().unwrap().clone();
            if args.windows(2).any(|w| w == ["reverse", "--list"]) {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: "host-1 tcp:4717 tcp:4717\nhost-1 tcp:4718 tcp:4718\n\n".to_string(),
                    stderr: String::new(),
                });
            }
            if args.iter().any(|a| a == "--remove" || a == "--remove-all") {
                match cur_mode.as_str() {
                    "offline" => {
                        return Ok(CommandResult {
                            args: args.to_vec(),
                            returncode: 1,
                            stdout: String::new(),
                            stderr: "adb: error: device offline".to_string(),
                        });
                    }
                    "not_found" => {
                        return Ok(CommandResult {
                            args: args.to_vec(),
                            returncode: 1,
                            stdout: String::new(),
                            stderr: "adb: error: device 'R58M123' not found".to_string(),
                        });
                    }
                    "listener_missing" => {
                        return Ok(CommandResult {
                            args: args.to_vec(),
                            returncode: 1,
                            stdout: String::new(),
                            stderr: "adb: error: listener 'tcp:4717' not found".to_string(),
                        });
                    }
                    "perm_denied" => {
                        return Ok(CommandResult {
                            args: args.to_vec(),
                            returncode: 1,
                            stdout: String::new(),
                            stderr: "adb: error: insufficient permissions".to_string(),
                        });
                    }
                    _ => {}
                }
            }
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }));

        let mgr = AndroidManager::with_runner("", &fake_adb.to_string_lossy(), runner);

        // Input validation
        assert!(mgr.setup_reverse_tunnel("-evil", 4717, 4717).is_err());
        assert!(mgr.setup_reverse_tunnel("R58M123", 0, 4717).is_err());
        assert!(mgr.setup_reverse_tunnel("R58M123", 4717, 0).is_err());
        assert!(mgr.remove_reverse_tunnel("-evil", Some(4717)).is_err());
        assert!(mgr.remove_reverse_tunnel("R58M123", Some(0)).is_err());
        assert!(mgr.list_reverse_tunnels("bad serial").is_err());
        assert!(calls.lock().unwrap().is_empty());

        // Setup and list
        mgr.setup_reverse_tunnel("R58M123", 4717, 4717).unwrap();
        mgr.setup_reverse_tunnel("R58M123", 4718, 4718).unwrap();
        assert_eq!(
            mgr.tracked_reverse_tunnels(),
            vec![("R58M123".to_string(), 4717), ("R58M123".to_string(), 4718)]
        );

        let listed = mgr.list_reverse_tunnels("R58M123").unwrap();
        assert_eq!(
            listed,
            vec![
                "host-1 tcp:4717 tcp:4717".to_string(),
                "host-1 tcp:4718 tcp:4718".to_string()
            ]
        );

        // Remove single port
        mgr.remove_reverse_tunnel("R58M123", Some(4717)).unwrap();
        assert_eq!(
            mgr.tracked_reverse_tunnels(),
            vec![("R58M123".to_string(), 4718)]
        );

        // Remove all ports for serial
        mgr.remove_reverse_tunnel("R58M123", None).unwrap();
        assert!(mgr.tracked_reverse_tunnels().is_empty());

        // Benign offline/not-found errors during teardown are ignored and clear tracking
        for err_mode in ["offline", "not_found", "listener_missing"] {
            *mode.lock().unwrap() = "ok".to_string();
            mgr.setup_reverse_tunnel("R58M123", 4717, 4717).unwrap();
            *mode.lock().unwrap() = err_mode.to_string();
            mgr.remove_reverse_tunnel("R58M123", Some(4717))
                .expect("benign teardown error must be ignored");
            assert!(mgr.tracked_reverse_tunnels().is_empty());
        }

        // Non-benign teardown errors still fail
        *mode.lock().unwrap() = "ok".to_string();
        mgr.setup_reverse_tunnel("R58M123", 4717, 4717).unwrap();
        *mode.lock().unwrap() = "perm_denied".to_string();
        assert!(mgr.remove_reverse_tunnel("R58M123", Some(4717)).is_err());

        let recorded = calls.lock().unwrap().clone();
        assert!(recorded.iter().any(|a| {
            a.ends_with(&[
                "-s".into(),
                "R58M123".into(),
                "reverse".into(),
                "tcp:4717".into(),
                "tcp:4717".into(),
            ])
        }));
        assert!(recorded.iter().any(|a| {
            a.ends_with(&[
                "-s".into(),
                "R58M123".into(),
                "reverse".into(),
                "--remove".into(),
                "tcp:4717".into(),
            ])
        }));
        assert!(recorded.iter().any(|a| {
            a.ends_with(&[
                "-s".into(),
                "R58M123".into(),
                "reverse".into(),
                "--remove-all".into(),
            ])
        }));
        assert!(recorded.iter().any(|a| {
            a.ends_with(&[
                "-s".into(),
                "R58M123".into(),
                "reverse".into(),
                "--list".into(),
            ])
        }));
    }

    #[test]
    fn test_disconnect_wifi_cleans_up_tracked_reverse_tunnels() {
        use crate::util::MockRunner;

        let dir = tempfile::tempdir().unwrap();
        let fake_adb = make_fake_adb(&dir);

        let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_c = Arc::clone(&calls);
        let runner = Arc::new(MockRunner::new(move |args, _| {
            calls_c.lock().unwrap().push(args.join(" "));
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout: "disconnected everything".to_string(),
                stderr: String::new(),
            })
        }));

        let mgr = AndroidManager::with_runner("", &fake_adb.to_string_lossy(), runner);
        mgr.setup_reverse_tunnel("192.168.1.50:5555", 4717, 4717)
            .unwrap();
        mgr.setup_reverse_tunnel("192.168.1.60:5555", 4717, 4717)
            .unwrap();
        mgr.setup_reverse_tunnel("R58M123456", 4717, 4717).unwrap();

        // Disconnecting a specific Wi-Fi target cleans up only that target's tunnel.
        let (ok, _) = mgr.disconnect_wifi(Some("192.168.1.50:5555"));
        assert!(ok);
        assert_eq!(
            mgr.tracked_reverse_tunnels(),
            vec![
                ("192.168.1.60:5555".to_string(), 4717),
                ("R58M123456".to_string(), 4717),
            ]
        );

        // Disconnecting all Wi-Fi targets cleans remaining Wi-Fi tunnels while preserving USB.
        let (ok, _) = mgr.disconnect_wifi(None);
        assert!(ok);
        assert_eq!(
            mgr.tracked_reverse_tunnels(),
            vec![("R58M123456".to_string(), 4717)]
        );

        let recorded = calls.lock().unwrap().clone();
        assert!(recorded
            .iter()
            .any(|c| c.contains("-s 192.168.1.50:5555 reverse --remove tcp:4717")));
        assert!(recorded
            .iter()
            .any(|c| c.contains("-s 192.168.1.60:5555 reverse --remove tcp:4717")));
        assert!(!recorded
            .iter()
            .any(|c| c.contains("-s R58M123456 reverse --remove")));
    }

    #[test]
    fn test_open_browser_url_allowlist_and_injection_rejection() {
        use crate::util::MockRunner;

        let dir = tempfile::tempdir().unwrap();
        let fake_adb = make_fake_adb(&dir);

        let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_c = Arc::clone(&calls);
        let runner = Arc::new(MockRunner::new(move |args, _| {
            calls_c.lock().unwrap().push(args.to_vec());
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout: "Starting: Intent { act=android.intent.action.VIEW }".to_string(),
                stderr: String::new(),
            })
        }));

        let mgr = AndroidManager::with_runner("", &fake_adb.to_string_lossy(), runner);

        let valid_urls = [
            "http://localhost:4717",
            "http://localhost:4717/",
            "http://localhost:4717/#t=0123456789abcdef0123456789abcdef",
            "http://127.0.0.1:4717",
            "http://127.0.0.1:4717/",
            "http://127.0.0.1:4717/?foo=bar&v=1#t=abc_.-~",
        ];
        for url in valid_urls {
            mgr.open_browser_url("R58M123456", url)
                .unwrap_or_else(|e| panic!("expected valid URL {url:?} to succeed: {e}"));
        }
        assert_eq!(calls.lock().unwrap().len(), valid_urls.len());
        assert_eq!(
            calls.lock().unwrap()[2],
            vec![
                fake_adb.to_string_lossy().to_string(),
                "-s".to_string(),
                "R58M123456".to_string(),
                "shell".to_string(),
                "am".to_string(),
                "start".to_string(),
                "-a".to_string(),
                "android.intent.action.VIEW".to_string(),
                "-d".to_string(),
                "'http://localhost:4717/#t=0123456789abcdef0123456789abcdef'".to_string(),
            ]
        );

        calls.lock().unwrap().clear();
        let rejected_urls = [
            "",
            "http://192.168.1.10:4717/#t=abc",
            "http://evil.com/",
            "https://localhost:4717/",
            "javascript:alert(1)",
            "http://localhost/",
            "http://127.0.0.1/",
            "http://localhost:0/",
            "http://localhost:04717/",
            "http://localhost:99999/",
            "http://localhost:4717.evil.com/",
            "http://127.0.0.1:4717.evil.com/",
            "http://localhost:4717/#t=abc;id",
            "http://localhost:4717/#t=$(id)",
            "http://localhost:4717/#t=`id`",
            "http://localhost:4717/#t=abc def",
            "http://localhost:4717/#t=\"abc\"",
            "http://localhost:4717/#t='abc'",
            "http://localhost:4717/#t=abc\nid",
            "http://localhost:4717/#t=abc|cat",
        ];
        for url in rejected_urls {
            assert!(
                mgr.open_browser_url("R58M123456", url).is_err(),
                "expected malicious/disallowed URL {url:?} to be rejected"
            );
        }
        assert!(mgr
            .open_browser_url("-evil", "http://localhost:4717/")
            .is_err());
        assert!(
            calls.lock().unwrap().is_empty(),
            "rejected URLs/serials must never invoke adb"
        );
    }

    #[test]
    fn test_parse_dumpsys_audio_bluetooth_real_xiaomi_and_edge_cases() {
        // Real Xiaomi 2211133G (Android 15) excerpt with Redmi Buds 6 Pro connected
        // alongside always-present dummy 00:00 bt_sco and input 0x80000008 bt_sco_hs entries.
        let xiaomi_connected = r#"
- STREAM_MUSIC:
   Muted: false
   Muted Internally: false
   Min: 0
   Max: 150
   streamVolume:50
   Current: 1 (earpiece): 0, 2 (speaker): 0, 10 (bt_sco): 140, 80 (bt_a2dp): 50, 8000 (remote_submix): 150, 20000000 (ble_headset): 100, 40000000 (default): 100
   Devices: bt_a2dp(80)
   Volume Group: music

AudioDeviceBroker:
  Connected devices:
    [DeviceInfo: type:0x10 (bt_sco) name: addr:XX:XX:XX:XX:00:00 identity addr:XX:XX:XX:XX:00:00 codec: 0 group:-1 peer addr: peer identity addr: disabled modes: {}]
    [DeviceInfo: type:0x80000008 (bt_sco_hs) name: addr:XX:XX:XX:XX:00:00 identity addr:XX:XX:XX:XX:00:00 codec: 0 group:-1 peer addr: peer identity addr: disabled modes: {}]
    [DeviceInfo: type:0x80 (bt_a2dp) name:Redmi Buds 6 Pro addr:XX:XX:XX:XX:E3:5F identity addr:XX:XX:XX:XX:E3:5F codec: 23000000 group:-1 peer addr: peer identity addr: disabled modes: {}]

  APM Connected device (A2DP sink only):
     type:0x80 (bt_a2dp) addr:0x80:00:BB:43:7A:E3:5F
"#;
        let st = parse_dumpsys_audio_bluetooth(xiaomi_connected);
        assert!(st.connected);
        assert_eq!(st.device_name, "Redmi Buds 6 Pro");
        assert_eq!(st.profile, "bt_a2dp");
        assert_eq!(st.display_label(), "Redmi Buds 6 Pro");

        // Disconnected state with ONLY dummy 00:00 bt_sco and input bt_sco_hs entries.
        let disconnected_with_placeholders = r#"
- STREAM_TTS (aliased to: STREAM_MUSIC):
   Devices: bt_a2dp(80)

- STREAM_MUSIC:
   Muted: false
   streamVolume:50
   Current: 2 (speaker): 50, 80 (bt_a2dp): 50, 8000 (remote_submix): 150
   Devices: speaker(2), remote_submix(8000)

AudioDeviceBroker:
  Connected devices:
    [DeviceInfo: type:0x10 (bt_sco) name: addr:XX:XX:XX:XX:00:00 identity addr:XX:XX:XX:XX:00:00 codec: 0 group:-1 peer addr: peer identity addr: disabled modes: {}]
    [DeviceInfo: type:0x80000008 (bt_sco_hs) name: addr:XX:XX:XX:XX:00:00 identity addr:XX:XX:XX:XX:00:00 codec: 0 group:-1 peer addr: peer identity addr: disabled modes: {}]

  APM Connected device (A2DP sink only):
"#;
        let dis = parse_dumpsys_audio_bluetooth(disconnected_with_placeholders);
        assert!(
            !dis.connected,
            "dummy SCO entries and STREAM_TTS must not report BT connected"
        );
        assert_eq!(dis.display_label(), "Bluetooth headphones");

        // LE Audio (ble_headset) headset connected.
        let le_audio = r#"
- STREAM_MUSIC:
   Devices: ble_headset(20000000)

AudioDeviceBroker:
  Connected devices:
    [DeviceInfo: type:0x20000000 (ble_headset) name:Pixel Buds Pro 2 addr:XX:XX:XX:XX:AA:BB codec: 0 group:1]
"#;
        let le = parse_dumpsys_audio_bluetooth(le_audio);
        assert!(le.connected);
        assert_eq!(le.device_name, "Pixel Buds Pro 2");
        assert_eq!(le.profile, "ble_headset");

        // Fallback name from Active communication device when Connected devices lacks name.
        let comm_fallback = r#"
- STREAM_MUSIC:
   Devices: bt_a2dp(80)

  Active communication device: AudioDeviceAttributes: role:output type:bt_a2dp addr:XX:XX:XX:XX:E3:5F name:Redmi Buds 6 Pro profiles:[{ENCODING_PCM_16BIT}]
"#;
        let fb = parse_dumpsys_audio_bluetooth(comm_fallback);
        assert!(fb.connected);
        assert_eq!(fb.device_name, "Redmi Buds 6 Pro");
        assert_eq!(fb.profile, "bt_a2dp");

        // Empty output reports disconnected.
        assert!(!parse_dumpsys_audio_bluetooth("").connected);
    }

    #[test]
    fn test_is_bluetooth_affected_source() {
        assert!(is_bluetooth_affected_source("", false));
        assert!(is_bluetooth_affected_source("output", false));
        assert!(is_bluetooth_affected_source(" OUTPUT ", false));
        assert!(!is_bluetooth_affected_source("playback", false));
        assert!(!is_bluetooth_affected_source("mic", false));
        assert!(!is_bluetooth_affected_source("mic-unprocessed", false));
        assert!(!is_bluetooth_affected_source("output", true));
        assert!(!is_bluetooth_affected_source("", true));
    }

    #[test]
    fn test_capture_session_bluetooth_pause_lifecycle() {
        use crate::backend::linux::LinuxAudioBackend;
        use crate::util::MockRunner;

        let runner = Arc::new(MockRunner::new(|args, _| {
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }));
        let backend: Arc<dyn AudioBackend> = Arc::new(LinuxAudioBackend::with_runner(runner));
        let mgr = Arc::new(AndroidManager::new("", ""));
        let session = AndroidCaptureSession::new(mgr, backend);

        assert!(!session.is_active());
        assert!(!session.is_paused_for_bluetooth());

        let paused = session.set_paused_for_bluetooth(
            "192.168.1.99:5555",
            "Xiaomi 2211133G",
            "aac",
            "output",
            "Redmi Buds 6 Pro",
            "bt_a2dp",
        );
        assert!(!session.is_active());
        assert!(session.is_paused_for_bluetooth());
        assert_eq!(paused["active"], false);
        assert_eq!(paused["paused_for_bluetooth"], true);
        assert_eq!(paused["paused_reason"], "bluetooth");
        assert_eq!(paused["bluetooth_device"], "Redmi Buds 6 Pro");
        assert_eq!(paused["bluetooth_profile"], "bt_a2dp");
        assert_eq!(paused["serial"], "192.168.1.99:5555");
        assert_eq!(paused["device_name"], "Xiaomi 2211133G");
        assert_eq!(paused["codec"], "aac");
        assert_eq!(paused["source"], "output");

        session.update_bluetooth_device("Sony WH-1000XM5", "ble_headset");
        let updated = session.status();
        assert_eq!(updated["bluetooth_device"], "Sony WH-1000XM5");
        assert_eq!(updated["bluetooth_profile"], "ble_headset");

        let stopped = session.stop();
        assert!(!session.is_paused_for_bluetooth());
        assert_eq!(stopped["paused_for_bluetooth"], false);
        assert_eq!(stopped["paused_reason"], "");
        assert_eq!(stopped["bluetooth_device"], "");
        assert_eq!(stopped["serial"], "");
    }

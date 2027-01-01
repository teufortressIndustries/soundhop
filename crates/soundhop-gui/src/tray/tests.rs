    use super::*;
    use super::actions::*;
    use super::menu::*;
    use soundhop_core::pairing::PendingPairRequest;
    use soundhop_core::web::WebBroadcastStatus;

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
        let src = include_str!("menu.rs");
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

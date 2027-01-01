//! Daemon auto-connect supervisor, Android watchdog, and audio event monitor.

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::android::is_bluetooth_affected_source;
use crate::constants::{OFFLINE_PROBE_LIMIT, SUPERVISOR_INTERVAL_SECS};
use crate::controller::ConnectOptions;
use crate::util::{command_exists, lock_or_recover, now_secs, tcp_probe_rtt};

use super::Daemon;

const ANDROID_AUTO_RECONNECT_MAX_ATTEMPTS: u32 = 3;

const ANDROID_BT_CHECK_INTERVAL_SECS: u64 = 4;
const ANDROID_BT_RESUME_DEBOUNCE_MS: u64 = 1500;

#[derive(Debug, Clone)]
pub(crate) struct AndroidReconnectTarget {
    pub serial: String,
    pub device_name: String,
    pub codec: String,
    pub source: String,
    pub as_mic: bool,
    pub buffer_ms: Option<u32>,
    pub bit_rate: Option<u32>,
    pub duplicate: bool,
    pub wifi_host: String,
    pub wifi_port: u16,
}

#[derive(Debug)]
pub(crate) struct AndroidSupervisorState {
    pub attempted_usb_switches: HashSet<String>,
    pub last_usb_scan: Option<Instant>,
    pub was_active: bool,
    pub last_session: Option<AndroidReconnectTarget>,
    pub reconnect_attempts: u32,
    pub max_reconnect_attempts: u32,
    pub next_reconnect_after: Option<Instant>,
    pub backoff_base: Duration,
    pub last_bt_check: Option<Instant>,
    pub bt_check_interval: Duration,
    pub bt_disconnected_since: Option<Instant>,
    pub bt_resume_debounce: Duration,
    pub bt_notify_only_warned: bool,
}

impl Default for AndroidSupervisorState {
    fn default() -> Self {
        Self {
            attempted_usb_switches: HashSet::new(),
            last_usb_scan: None,
            was_active: false,
            last_session: None,
            reconnect_attempts: 0,
            max_reconnect_attempts: ANDROID_AUTO_RECONNECT_MAX_ATTEMPTS,
            next_reconnect_after: None,
            backoff_base: Duration::from_secs(2),
            last_bt_check: None,
            bt_check_interval: Duration::from_secs(ANDROID_BT_CHECK_INTERVAL_SECS),
            bt_disconnected_since: None,
            bt_resume_debounce: Duration::from_millis(ANDROID_BT_RESUME_DEBOUNCE_MS),
            bt_notify_only_warned: false,
        }
    }
}

impl AndroidSupervisorState {
    fn backoff_for_attempt(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(4);
        self.backoff_base.saturating_mul(1u32 << shift)
    }
}


impl Daemon {
    pub(super) fn probe_connected_peers(&self, st: &crate::state::State) -> bool {
        if !st.multiroom_peers.is_empty() {
            let mut all_ok = true;
            for sess in &st.multiroom_peers {
                if self.controller.is_sht3_peer_active(&sess.peer_id) {
                    continue;
                }
                if let Some(rtt) = tcp_probe_rtt(&sess.host, sess.port, Duration::from_millis(1200))
                {
                    self.controller.telemetry.record_rtt(&sess.peer_id, rtt);
                } else {
                    all_ok = false;
                }
            }
            return all_ok;
        }
        if self.controller.is_sht3_peer_active(&st.connected_peer) {
            return true;
        }
        if let Some(rtt) = tcp_probe_rtt(
            &st.connected_host,
            st.connected_port,
            Duration::from_millis(1200),
        ) {
            self.controller
                .telemetry
                .record_rtt(&st.connected_peer, rtt);
            true
        } else {
            false
        }
    }

    pub(super) fn supervisor_loop(&self) {
        let mut offline_count = 0u32;
        let mut last_reconcile = Instant::now();
        let mut android_tracker = AndroidSupervisorState::default();
        while !self.should_stop() {
            if self.sleep_interruptible(
                Duration::from_secs_f64(SUPERVISOR_INTERVAL_SECS),
                Duration::from_millis(50),
            ) {
                break;
            }
            if last_reconcile.elapsed() >= Duration::from_secs(10) {
                let _ = self.controller.reconcile();
                last_reconcile = Instant::now();
            } else {
                self.controller.reload_from_disk();
            }

            let st = lock_or_recover(&self.controller.state).clone();
            let cfg = lock_or_recover(&self.controller.config).clone();

            if st.is_connected() {
                if st.connected_peer == "web-broadcast" {
                    offline_count = 0;
                } else if self.controller.has_dead_sht3_session() {
                    let _ = self.controller.teardown_dead_sht3_session();
                    offline_count = 0;
                } else {
                    if self.controller.sht3_outbound_active() {
                        self.controller.sync_sht3_telemetry();
                    }
                    if self.probe_connected_peers(&st) {
                        offline_count = 0;
                    } else {
                        offline_count += 1;
                        if offline_count >= OFFLINE_PROBE_LIMIT {
                            let _ = self.controller.disconnect(
                                false,
                                None,
                                false,
                                Some(true),
                                false,
                                false,
                            );
                            offline_count = 0;
                        }
                    }
                }
            } else if cfg.connection.auto_connect
                && !st.auto_paused
                && !cfg.connection.last_peer.is_empty()
            {
                let target_id = &cfg.connection.last_peer;
                let peer_opt = lock_or_recover(&self.discovery)
                    .as_ref()
                    .and_then(|d| d.store.get(target_id))
                    .or_else(|| self.controller.known_peer(target_id));
                if let Some(peer) = peer_opt {
                    let _ = self.controller.connect(
                        &peer,
                        ConnectOptions {
                            by: "auto".to_string(),
                            ..Default::default()
                        },
                    );
                }
            }

            self.run_android_supervisor_tick(&mut android_tracker);
        }
    }

    pub(super) fn notify_android(&self, body: &str) {
        if self.controller.should_notify(None) {
            crate::util::notify("SoundHop", body, "normal");
        }
    }

    pub(crate) fn run_android_supervisor_tick(&self, tracker: &mut AndroidSupervisorState) {
        let cfg = lock_or_recover(&self.controller.config).clone();

        // 1. Auto-switch newly connected USB Android devices to ADB TCP/IP Wi-Fi mode,
        // and prune any tracked Web Broadcast `adb reverse` serials whose device disappeared.
        const ANDROID_USB_SCAN_INTERVAL: Duration = Duration::from_secs(8);
        let mut scanned_devices: Option<Vec<crate::android::AdbDevice>> = None;
        if cfg.android.auto_switch_wifi {
            if tracker
                .last_usb_scan
                .is_none_or(|t| t.elapsed() >= ANDROID_USB_SCAN_INTERVAL)
            {
                tracker.last_usb_scan = Some(Instant::now());
                let devices = self.controller.android_manager.list_devices();
                let live_serials: HashSet<&str> =
                    devices.iter().map(|d| d.serial.as_str()).collect();
                tracker
                    .attempted_usb_switches
                    .retain(|s| live_serials.contains(s.as_str()));

                for dev in &devices {
                    if dev.is_wifi || !dev.is_ready() {
                        continue;
                    }
                    if tracker.attempted_usb_switches.contains(&dev.serial) {
                        continue;
                    }
                    tracker.attempted_usb_switches.insert(dev.serial.clone());
                    match self
                        .controller
                        .android_manager
                        .auto_switch_usb_to_wifi(dev, true, 5555)
                    {
                        Ok(Some(outcome)) => {
                            let now = now_secs();
                            {
                                let mut st = lock_or_recover(&self.controller.state);
                                st.remember_android_device(
                                    &outcome.wifi_serial,
                                    &outcome.model,
                                    &outcome.manufacturer,
                                    &outcome.ip,
                                    outcome.port,
                                    true,
                                    true,
                                    Some(now),
                                );
                            }
                            self.controller.save();
                            crate::util::append_log_line(
                                "INFO",
                                &format!(
                                    "Auto-switched Android USB device {} to Wi-Fi {}",
                                    outcome.usb_serial, outcome.wifi_serial
                                ),
                            );
                        }
                        Ok(None) => {}
                        Err(err) => {
                            crate::util::append_log_line(
                                "WARN",
                                &format!("Auto Wi-Fi switch skipped for {}: {err}", dev.serial),
                            );
                        }
                    }
                }
                scanned_devices = Some(devices);
            }
        } else {
            tracker.attempted_usb_switches.clear();
            tracker.last_usb_scan = None;
        }

        self.prune_web_adb_reverse_serials(&cfg, scanned_devices.as_deref());

        // 2. Bluetooth-aware Android audio session supervision.
        // Case 1: Session is currently paused because Bluetooth headphones are connected.
        if self.controller.android_session.is_paused_for_bluetooth() {
            if self.android_manually_stopped.load(Ordering::SeqCst) {
                self.controller.android_session.clear_bluetooth_pause();
                tracker.bt_disconnected_since = None;
                return;
            }
            let poll_due = tracker
                .last_bt_check
                .is_none_or(|t| t.elapsed() >= tracker.bt_check_interval)
                || tracker
                    .bt_disconnected_since
                    .is_some_and(|s| s.elapsed() >= tracker.bt_resume_debounce);
            if !poll_due {
                return;
            }
            tracker.last_bt_check = Some(Instant::now());

            let target_opt = tracker
                .last_session
                .clone()
                .or_else(|| lock_or_recover(&self.android_last_session).clone());
            let Some(target) = target_opt else {
                return;
            };
            let display_phone = if target.device_name.is_empty() {
                target.serial.as_str()
            } else {
                target.device_name.as_str()
            };

            match self
                .controller
                .android_manager
                .get_bluetooth_audio_state(&target.serial)
            {
                Ok(bt) if bt.connected => {
                    tracker.bt_disconnected_since = None;
                    self.controller
                        .android_session
                        .update_bluetooth_device(&bt.display_label(), &bt.profile);
                }
                Ok(_) => {
                    let since = *tracker
                        .bt_disconnected_since
                        .get_or_insert_with(Instant::now);
                    if since.elapsed() < tracker.bt_resume_debounce {
                        return;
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
                        Ok(_) => {
                            tracker.bt_disconnected_since = None;
                            tracker.reconnect_attempts = 0;
                            tracker.next_reconnect_after = None;
                            tracker.was_active = true;
                            tracker.bt_notify_only_warned = false;
                            tracker.last_session = Some(target.clone());
                            *lock_or_recover(&self.android_last_session) = Some(target.clone());
                            let now = now_secs();
                            {
                                let mut st = lock_or_recover(&self.controller.state);
                                st.android_active = true;
                                st.android_serial = target.serial.clone();
                                st.android_model = target.device_name.clone();
                                st.android_codec = target.codec.clone();
                                st.android_source = target.source.clone();
                                st.android_as_mic = target.as_mic;
                                st.android_since = now;
                                st.remember_android_device(
                                    &target.serial,
                                    &target.device_name,
                                    "",
                                    &target.wifi_host,
                                    target.wifi_port,
                                    !target.wifi_host.is_empty(),
                                    true,
                                    Some(now),
                                );
                            }
                            self.controller.save();
                            let msg = format!(
                                "Phone audio resumed from {display_phone} — Bluetooth disconnected."
                            );
                            crate::util::append_log_line("INFO", &msg);
                            self.notify_android(&msg);
                        }
                        Err(err) => {
                            tracker.bt_disconnected_since = None;
                            tracker.was_active = true;
                            self.controller.android_session.clear_bluetooth_pause();
                            crate::util::append_log_line(
                                "WARN",
                                &format!(
                                    "Failed to resume Android audio session for {} after Bluetooth disconnect: {err}",
                                    target.serial
                                ),
                            );
                        }
                    }
                }
                Err(_) => {
                    // Transient ADB error or unplugged device — never trigger a false resume.
                }
            }
            return;
        }

        // Case 2: Session is currently active — monitor Bluetooth routing on `output` only.
        if self.controller.android_session.is_active() {
            let sess = self.controller.android_session.status();
            let serial = sess["serial"].as_str().unwrap_or("").to_string();
            let device_name = sess["device_name"].as_str().unwrap_or("").to_string();
            let codec = sess["codec"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(&cfg.android.default_codec)
                .to_string();
            let source = sess["source"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(&cfg.android.default_source)
                .to_string();
            let as_mic = sess["as_mic"].as_bool().unwrap_or(false);
            let (wifi_host, wifi_port) = split_wifi_serial(&serial);
            let target = AndroidReconnectTarget {
                serial,
                device_name,
                codec,
                source,
                as_mic,
                buffer_ms: Some(cfg.android.buffer_ms),
                bit_rate: Some(cfg.android.bit_rate),
                duplicate: cfg.android.duplicate_audio,
                wifi_host,
                wifi_port,
            };
            tracker.was_active = true;
            tracker.reconnect_attempts = 0;
            tracker.next_reconnect_after = None;
            tracker.last_session = Some(target.clone());
            *lock_or_recover(&self.android_last_session) = Some(target.clone());
            self.android_manually_stopped.store(false, Ordering::SeqCst);

            let bt_policy = cfg.android.bluetooth_policy.as_str();
            if is_bluetooth_affected_source(&target.source, target.as_mic)
                && bt_policy != "ignore"
                && tracker
                    .last_bt_check
                    .is_none_or(|t| t.elapsed() >= tracker.bt_check_interval)
            {
                tracker.last_bt_check = Some(Instant::now());
                let display_phone = if target.device_name.is_empty() {
                    target.serial.as_str()
                } else {
                    target.device_name.as_str()
                };
                match self
                    .controller
                    .android_manager
                    .get_bluetooth_audio_state(&target.serial)
                {
                    Ok(bt) if bt.connected => {
                        let bt_label = bt.display_label();
                        match bt_policy {
                            "pause_and_resume" => {
                                self.controller.android_session.set_paused_for_bluetooth(
                                    &target.serial,
                                    display_phone,
                                    &target.codec,
                                    &target.source,
                                    &bt_label,
                                    &bt.profile,
                                );
                                {
                                    let mut st = lock_or_recover(&self.controller.state);
                                    st.android_active = false;
                                }
                                self.controller.save();
                                tracker.bt_disconnected_since = None;
                                tracker.reconnect_attempts = 0;
                                let msg = format!(
                                    "Phone audio paused — {bt_label} connected to {display_phone}. Will resume when Bluetooth disconnects."
                                );
                                crate::util::append_log_line("INFO", &msg);
                                self.notify_android(&msg);
                            }
                            "stop" => {
                                self.android_manually_stopped.store(true, Ordering::SeqCst);
                                *lock_or_recover(&self.android_last_session) = None;
                                tracker.last_session = None;
                                tracker.was_active = false;
                                tracker.bt_disconnected_since = None;
                                let _ = self.controller.android_session.stop();
                                {
                                    let mut st = lock_or_recover(&self.controller.state);
                                    st.android_active = false;
                                }
                                self.controller.save();
                                let msg = format!(
                                    "Phone audio stopped — {bt_label} connected to {display_phone}."
                                );
                                crate::util::append_log_line("INFO", &msg);
                                self.notify_android(&msg);
                            }
                            "notify_only" => {
                                self.controller
                                    .android_session
                                    .update_bluetooth_device(&bt_label, &bt.profile);
                                if !tracker.bt_notify_only_warned {
                                    tracker.bt_notify_only_warned = true;
                                    let msg = format!(
                                        "{bt_label} connected to {display_phone} — PC audio will stop while Bluetooth is active."
                                    );
                                    crate::util::append_log_line("WARN", &msg);
                                    self.notify_android(&msg);
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(_) => {
                        tracker.bt_notify_only_warned = false;
                        self.controller
                            .android_session
                            .update_bluetooth_device("", "");
                    }
                    Err(_) => {
                        // Ignore transient ADB errors while streaming.
                    }
                }
            }
            return;
        }

        if !cfg.android.auto_reconnect || self.android_manually_stopped.load(Ordering::SeqCst) {
            tracker.reconnect_attempts = 0;
            tracker.next_reconnect_after = None;
            return;
        }

        if tracker.reconnect_attempts >= tracker.max_reconnect_attempts {
            return;
        }
        if tracker
            .next_reconnect_after
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            return;
        }

        let target_opt = self.resolve_android_reconnect_target(tracker, &cfg);
        let Some(target) = target_opt else {
            return;
        };

        if !target.wifi_host.is_empty() {
            let _ = self
                .controller
                .android_manager
                .connect_wifi(&target.wifi_host, target.wifi_port);
        }

        if is_bluetooth_affected_source(&target.source, target.as_mic)
            && cfg.android.bluetooth_policy == "pause_and_resume"
        {
            if let Ok(bt) = self
                .controller
                .android_manager
                .get_bluetooth_audio_state(&target.serial)
            {
                if bt.connected {
                    let display_phone = if target.device_name.is_empty() {
                        target.serial.as_str()
                    } else {
                        target.device_name.as_str()
                    };
                    let bt_label = bt.display_label();
                    tracker.reconnect_attempts = 0;
                    tracker.next_reconnect_after = None;
                    tracker.bt_disconnected_since = None;
                    tracker.last_bt_check = Some(Instant::now());
                    tracker.last_session = Some(target.clone());
                    *lock_or_recover(&self.android_last_session) = Some(target.clone());
                    self.controller.android_session.set_paused_for_bluetooth(
                        &target.serial,
                        display_phone,
                        &target.codec,
                        &target.source,
                        &bt_label,
                        &bt.profile,
                    );
                    {
                        let mut st = lock_or_recover(&self.controller.state);
                        st.android_active = false;
                    }
                    self.controller.save();
                    let msg = format!(
                        "Phone audio paused — {bt_label} connected to {display_phone}. Will resume when Bluetooth disconnects."
                    );
                    crate::util::append_log_line("INFO", &msg);
                    self.notify_android(&msg);
                    return;
                }
            }
        }

        tracker.reconnect_attempts += 1;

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
            Ok(_) => {
                tracker.reconnect_attempts = 0;
                tracker.next_reconnect_after = None;
                tracker.was_active = true;
                tracker.last_session = Some(target.clone());
                *lock_or_recover(&self.android_last_session) = Some(target.clone());
                let now = now_secs();
                {
                    let mut st = lock_or_recover(&self.controller.state);
                    st.android_active = true;
                    st.android_serial = target.serial.clone();
                    st.android_model = target.device_name.clone();
                    st.android_codec = target.codec.clone();
                    st.android_source = target.source.clone();
                    st.android_as_mic = target.as_mic;
                    st.android_since = now;
                    st.remember_android_device(
                        &target.serial,
                        &target.device_name,
                        "",
                        &target.wifi_host,
                        target.wifi_port,
                        !target.wifi_host.is_empty(),
                        true,
                        Some(now),
                    );
                }
                self.controller.save();
                crate::util::append_log_line(
                    "INFO",
                    &format!(
                        "Auto-reconnected Android audio session for {}",
                        target.serial
                    ),
                );
            }
            Err(err) => {
                let backoff = tracker.backoff_for_attempt(tracker.reconnect_attempts);
                tracker.next_reconnect_after = Some(Instant::now() + backoff);
                crate::util::append_log_line(
                    "WARN",
                    &format!(
                        "Android auto-reconnect attempt {}/{} for {} failed: {err}",
                        tracker.reconnect_attempts, tracker.max_reconnect_attempts, target.serial
                    ),
                );
            }
        }
    }

    fn prune_web_adb_reverse_serials(
        &self,
        cfg: &crate::config::Config,
        scanned_devices: Option<&[crate::android::AdbDevice]>,
    ) {
        let tracked_state = lock_or_recover(&self.controller.state)
            .web_adb_reverse_serials
            .clone();
        let tracked_mgr = self.controller.android_manager.tracked_reverse_tunnels();
        let need_auto_usb =
            cfg.sharing.web_adb_reverse && self.controller.web_broadcast.is_active();
        if tracked_state.is_empty() && tracked_mgr.is_empty() && !need_auto_usb {
            return;
        }

        let owned_devices;
        let devices = match scanned_devices {
            Some(list) => list,
            None => {
                owned_devices = self.controller.android_manager.list_devices();
                &owned_devices
            }
        };
        let live_serials: HashSet<&str> = devices.iter().map(|d| d.serial.as_str()).collect();

        let mut all_tracked: std::collections::BTreeSet<String> =
            tracked_state.iter().cloned().collect();
        for (s, _) in tracked_mgr {
            all_tracked.insert(s);
        }

        let mut removed_any = false;
        for serial in &all_tracked {
            if !live_serials.contains(serial.as_str()) {
                let _ = self
                    .controller
                    .android_manager
                    .remove_reverse_tunnel(serial, None);
                removed_any = true;
            }
        }
        if removed_any {
            let updated = {
                let mut st = lock_or_recover(&self.controller.state);
                st.web_adb_reverse_serials
                    .retain(|s| live_serials.contains(s.as_str()));
                st.web_adb_reverse_serials.clone()
            };
            self.controller
                .web_broadcast
                .set_adb_reversed_serials(updated);
            self.controller.save();
        }

        if need_auto_usb {
            let active_port = self.controller.web_broadcast_status().http_port;
            if active_port > 0 {
                let current_reversed = lock_or_recover(&self.controller.state)
                    .web_adb_reverse_serials
                    .clone();
                for dev in devices {
                    if !dev.is_wifi && dev.is_ready() && !current_reversed.contains(&dev.serial) {
                        let _ = self.controller.web_adb_reverse(
                            Some(&dev.serial),
                            Some(active_port),
                            true,
                            false,
                        );
                    }
                }
            }
        }
    }

    fn resolve_android_reconnect_target(
        &self,
        tracker: &AndroidSupervisorState,
        cfg: &crate::config::Config,
    ) -> Option<AndroidReconnectTarget> {
        if tracker.was_active {
            if let Some(target) = tracker
                .last_session
                .clone()
                .or_else(|| lock_or_recover(&self.android_last_session).clone())
            {
                return Some(target);
            }
        }

        let st = lock_or_recover(&self.controller.state).clone();
        if st.android_active && !st.android_serial.is_empty() {
            let (mut wifi_host, mut wifi_port) = split_wifi_serial(&st.android_serial);
            if wifi_host.is_empty() {
                if let Some(known) = st.known_android_devices.get(&st.android_serial) {
                    if !known.last_ip.is_empty() {
                        wifi_host = known.last_ip.clone();
                        wifi_port = known.last_port;
                    }
                }
            }
            let serial = if !wifi_host.is_empty() && !st.android_serial.contains(':') {
                format!("{wifi_host}:{wifi_port}")
            } else {
                st.android_serial.clone()
            };
            return Some(AndroidReconnectTarget {
                serial,
                device_name: st.android_model.clone(),
                codec: if st.android_codec.is_empty() {
                    cfg.android.default_codec.clone()
                } else {
                    st.android_codec.clone()
                },
                source: if st.android_source.is_empty() {
                    cfg.android.default_source.clone()
                } else {
                    st.android_source.clone()
                },
                as_mic: st.android_as_mic,
                buffer_ms: Some(cfg.android.buffer_ms),
                bit_rate: Some(cfg.android.bit_rate),
                duplicate: cfg.android.duplicate_audio,
                wifi_host,
                wifi_port,
            });
        }

        // Fall back to a known device in `android_history` marked `auto_connect` that was
        // previously connected.
        let known = st
            .known_android_devices
            .values()
            .filter(|d| d.auto_connect && d.last_connected > 0.0)
            .max_by(|a, b| {
                a.last_connected
                    .partial_cmp(&b.last_connected)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })?;
        let serial = if !known.last_ip.is_empty() {
            format!("{}:{}", known.last_ip, known.last_port)
        } else {
            known.serial.clone()
        };
        if serial.is_empty() {
            return None;
        }
        Some(AndroidReconnectTarget {
            serial,
            device_name: known.display_name(),
            codec: cfg.android.default_codec.clone(),
            source: cfg.android.default_source.clone(),
            as_mic: false,
            buffer_ms: Some(cfg.android.buffer_ms),
            bit_rate: Some(cfg.android.bit_rate),
            duplicate: cfg.android.duplicate_audio,
            wifi_host: known.last_ip.clone(),
            wifi_port: known.last_port,
        })
    }

    pub(super) fn audio_monitor_loop(&self) {
        if !command_exists("pactl") {
            self.controller.backend.set_subscribe_active(false);
            while !self.should_stop() {
                if lock_or_recover(&self.controller.state).is_connected() {
                    let _ = self.controller.sync_remote_volume();
                    let _ = self.controller.enforce_routed_apps();
                }
                if self.sleep_interruptible(Duration::from_millis(500), Duration::from_millis(50)) {
                    break;
                }
            }
            return;
        }

        while !self.should_stop() {
            let mut cmd = Command::new("pactl");
            cmd.arg("subscribe")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            crate::util::close_fds_pre_exec(&mut cmd);
            crate::util::set_parent_death_signal(&mut cmd);
            let stdout_opt = {
                let mut child_guard = self
                    .audio_monitor_child
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if self.should_stop() {
                    break;
                }
                match cmd.spawn() {
                    Ok(mut child) => {
                        let out = child.stdout.take();
                        *child_guard = Some(child);
                        out
                    }
                    Err(_) => None,
                }
            };
            if stdout_opt.is_none() {
                if self.sleep_interruptible(Duration::from_secs(3), Duration::from_millis(50)) {
                    break;
                }
                continue;
            }

            if let Some(stdout) = stdout_opt {
                self.controller.backend.set_subscribe_active(true);
                let reader = BufReader::new(stdout);
                let mut last_app_sync: Option<Instant> = None;
                let mut last_vol_sync: Option<Instant> = None;
                for line in reader.lines().map_while(Result::ok) {
                    if self.should_stop() {
                        break;
                    }
                    self.controller.backend.invalidate_on_event(&line);
                    let lower = line.to_lowercase();
                    if lower.contains("on sink-input") {
                        if last_app_sync.is_none_or(|t| t.elapsed() >= Duration::from_millis(150)) {
                            let _ = self.controller.enforce_routed_apps();
                            last_app_sync = Some(Instant::now());
                        }
                    } else if lower.contains("on sink")
                        && last_vol_sync.is_none_or(|t| t.elapsed() >= Duration::from_millis(150))
                    {
                        let _ = self.controller.sync_remote_volume();
                        last_vol_sync = Some(Instant::now());
                    }
                }
                self.controller.backend.set_subscribe_active(false);
            }

            if let Some(mut child) = lock_or_recover(&self.audio_monitor_child).take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if !self.should_stop()
                && self.sleep_interruptible(Duration::from_secs(1), Duration::from_millis(50))
            {
                break;
            }
        }
    }

}

pub(super) fn split_wifi_serial(serial: &str) -> (String, u16) {
    if let Some((host, port_str)) = serial.rsplit_once(':') {
        let clean_host = host.trim_matches(|c| c == '[' || c == ']');
        if !clean_host.is_empty() {
            let port = port_str.parse::<u16>().unwrap_or(5555);
            return (clean_host.to_string(), port);
        }
    }
    (String::new(), 5555)
}


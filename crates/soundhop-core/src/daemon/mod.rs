//! The SoundHop user daemon: owns the TCP audio listener, UDP/mDNS discovery,
//! `AudioEventMonitor` (`pactl subscribe`), `TelemetryMonitor`, auto-connect supervisor,
//! and local IPC control socket.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::android::{AdbMdnsBrowser, DiscoveredAdbDevice};
use crate::constants::VERSION;
use crate::controller::Controller;
use crate::discovery::{
    default_v3_caps, discover_once_with_meta, BeaconV3Meta, DiscoveryManager, Peer,
};
use crate::ipc::{is_reachable, ping, request as ipc_request, IpcServer};
use crate::pairing::PairingServer;
use crate::util::{
    ensure_dir, is_private_address, lock_or_recover, now_secs, pid_path, socket_path,
    split_host_port,
};

mod ipc_handlers;
mod supervisor;
#[cfg(test)]
mod tests;

use supervisor::AndroidReconnectTarget;
#[cfg(test)]
use supervisor::AndroidSupervisorState;

pub struct Daemon {
    pub controller: Arc<Controller>,
    pub discovery: Mutex<Option<Arc<DiscoveryManager>>>,
    pub android_mdns: Mutex<Option<Arc<AdbMdnsBrowser>>>,
    pub pairing_server: Mutex<Option<PairingServer>>,
    pub ipc: Mutex<Option<IpcServer>>,
    instance_lock: Mutex<Option<crate::util::InstanceLock>>,
    pub(super) ipc_path: Option<PathBuf>,
    pub(super) stop_flag: Arc<AtomicBool>,
    pub(super) started_at: f64,
    pub(super) advertising: Arc<AtomicBool>,
    pub(super) android_manually_stopped: AtomicBool,
    pub(super) android_last_session: Mutex<Option<AndroidReconnectTarget>>,
    pub(super) warnings: Arc<Mutex<BTreeMap<&'static str, Vec<String>>>>,
    supervisor_thread: Mutex<Option<JoinHandle<()>>>,
    audio_monitor_thread: Mutex<Option<JoinHandle<()>>>,
    pub(super) audio_monitor_child: Arc<Mutex<Option<std::process::Child>>>,
    disable_log: bool,
}

impl Daemon {
    pub fn new(
        config_path: Option<PathBuf>,
        state_path: Option<PathBuf>,
        notify_enabled: bool,
        ipc_path: Option<PathBuf>,
    ) -> Arc<Self> {
        let controller = Arc::new(Controller::new(
            None,
            None,
            None,
            config_path,
            state_path,
            notify_enabled,
        ));
        Self::with_controller(controller, ipc_path)
    }

    pub fn with_controller(controller: Arc<Controller>, ipc_path: Option<PathBuf>) -> Arc<Self> {
        Self::with_controller_inner(controller, ipc_path, false)
    }

    pub fn new_for_test(
        config_path: Option<PathBuf>,
        state_path: Option<PathBuf>,
        notify_enabled: bool,
        ipc_path: Option<PathBuf>,
    ) -> Arc<Self> {
        let controller = Arc::new(Controller::new(
            None,
            None,
            None,
            config_path,
            state_path,
            notify_enabled,
        ));
        Self::with_controller_for_test(controller, ipc_path)
    }

    pub fn with_controller_for_test(
        controller: Arc<Controller>,
        ipc_path: Option<PathBuf>,
    ) -> Arc<Self> {
        Self::with_controller_inner(controller, ipc_path, true)
    }

    fn with_controller_inner(
        controller: Arc<Controller>,
        ipc_path: Option<PathBuf>,
        disable_log: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            controller,
            discovery: Mutex::new(None),
            android_mdns: Mutex::new(None),
            pairing_server: Mutex::new(None),
            ipc: Mutex::new(None),
            instance_lock: Mutex::new(None),
            ipc_path,
            stop_flag: Arc::new(AtomicBool::new(false)),
            started_at: now_secs(),
            advertising: Arc::new(AtomicBool::new(false)),
            android_manually_stopped: AtomicBool::new(false),
            android_last_session: Mutex::new(None),
            warnings: Arc::new(Mutex::new(BTreeMap::new())),
            supervisor_thread: Mutex::new(None),
            audio_monitor_thread: Mutex::new(None),
            audio_monitor_child: Arc::new(Mutex::new(None)),
            disable_log,
        })
    }

    fn daemon_lock_paths(&self) -> (PathBuf, PathBuf) {
        if let Some(ref sock) = self.ipc_path {
            (
                sock.with_extension("lock"),
                sock.with_extension("lock.info"),
            )
        } else {
            (
                crate::util::instance_lock_path("daemon"),
                crate::util::instance_lock_info_path("daemon"),
            )
        }
    }

    fn acquire_daemon_lock(&self) -> Result<crate::util::InstanceLock, String> {
        let (lock_path, info_path) = self.daemon_lock_paths();
        if let Some(lock) =
            crate::util::try_acquire_instance_lock_at(lock_path.clone(), info_path.clone())
        {
            if is_reachable(self.ipc_path.as_deref()) {
                self.try_replace_stale_daemon();
            }
            if is_reachable(self.ipc_path.as_deref()) {
                drop(lock);
                return Err("SoundHop daemon is already running".to_string());
            }
            return Ok(lock);
        }

        let ping_info = ping(self.ipc_path.as_deref());
        let lock_info = crate::util::read_instance_lock_info_at(&lock_path, &info_path);
        let holder_version = ping_info
            .as_ref()
            .map(|p| p.version.as_str())
            .filter(|v| !v.is_empty())
            .or_else(|| lock_info.as_ref().map(|i| i.version.as_str()))
            .unwrap_or("");
        if !holder_version.is_empty() && holder_version != VERSION {
            if ping_info.is_some() {
                self.try_replace_stale_daemon();
            } else if let Some(pid) = lock_info.and_then(|i| i.pid) {
                if crate::ipc::is_soundhop_process(pid) {
                    let _ = crate::ipc::terminate_process(pid);
                }
            }
            for _ in 0..30 {
                if let Some(lock) =
                    crate::util::try_acquire_instance_lock_at(lock_path.clone(), info_path.clone())
                {
                    return Ok(lock);
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        Err("SoundHop daemon is already running".to_string())
    }

    pub fn start(self: &Arc<Self>) -> Result<(), String> {
        let lock = self.acquire_daemon_lock()?;
        *lock_or_recover(&self.instance_lock) = Some(lock);
        if !self.disable_log {
            crate::util::init_daemon_log();
        }
        self.stop_flag.store(false, Ordering::SeqCst);
        let _ = self.controller.reconcile();
        self.setup_sharing();
        self.setup_pairing_server();
        self.setup_discovery();
        self.setup_android_mdns();

        let self_weak = Arc::downgrade(self);
        let ipc_server = IpcServer::new(
            Arc::new(move |req| {
                if let Some(daemon) = self_weak.upgrade() {
                    daemon.handle_ipc(req)
                } else {
                    serde_json::json!({ "ok": false, "error": "Daemon shutting down" })
                }
            }),
            self.ipc_path.clone(),
        );
        if let Err(e) = ipc_server.start() {
            *lock_or_recover(&self.instance_lock) = None;
            return Err(e.to_string());
        }
        *lock_or_recover(&self.ipc) = Some(ipc_server);

        self.write_pid();

        let sup_daemon = Arc::clone(self);
        *lock_or_recover(&self.supervisor_thread) = Some(thread::spawn(move || {
            sup_daemon.supervisor_loop();
        }));

        let mon_daemon = Arc::clone(self);
        *lock_or_recover(&self.audio_monitor_thread) = Some(thread::spawn(move || {
            mon_daemon.audio_monitor_loop();
        }));

        Ok(())
    }

    /// Start UDP/mDNS discovery without owning the IPC socket (used when an external
    /// `soundhop daemon` service is already running on the host).
    pub fn start_discovery_only(&self) {
        let enabled = lock_or_recover(&self.controller.config).sharing.enabled;
        self.advertising.store(enabled, Ordering::SeqCst);
        self.setup_discovery();
    }

    fn try_replace_stale_daemon(&self) {
        let Some(info) = ping(self.ipc_path.as_deref()) else {
            return;
        };
        if info.version == VERSION {
            return;
        }
        crate::util::append_log_line(
            "INFO",
            &format!(
                "Replacing stale daemon v{} (pid={:?}) with v{VERSION}",
                info.version, info.pid
            ),
        );
        let _ = ipc_request(
            "stop",
            serde_json::json!({}),
            self.ipc_path.as_deref(),
            Duration::from_secs(1),
        );
        let tracked_pid = info.pid.filter(|&pid| crate::ipc::is_soundhop_process(pid));
        #[cfg(unix)]
        if let Some(pid) = tracked_pid {
            let _ = crate::ipc::terminate_process(pid);
        }
        for attempt in 0..30 {
            let ipc_down = !is_reachable(self.ipc_path.as_deref());
            let proc_exited = tracked_pid
                .map(|pid| !crate::ipc::is_process_alive(pid))
                .unwrap_or(true);
            if ipc_down && proc_exited {
                break;
            }
            // On Windows, give graceful IPC stop 1.5s before falling back to TerminateProcess.
            #[cfg(windows)]
            if attempt == 15 {
                if let Some(pid) = tracked_pid {
                    let _ = crate::ipc::terminate_process(pid);
                }
            }
            #[cfg(not(windows))]
            let _ = attempt;
            thread::sleep(Duration::from_millis(100));
        }
        if !is_reachable(self.ipc_path.as_deref()) {
            let sock = self.ipc_path.clone().unwrap_or_else(socket_path);
            let _ = fs::remove_file(&sock);
            let _ = fs::remove_file(sock.with_extension("port"));
            let _ = fs::remove_file(sock.with_extension("auth"));
        }
    }

    pub fn run_until_stopped(self: &Arc<Self>) -> Result<(), String> {
        crate::util::install_signal_handlers();
        self.start()?;
        while !self.stop_flag.load(Ordering::SeqCst) && !crate::util::signal_stop_requested() {
            thread::sleep(Duration::from_millis(40));
        }
        self.shutdown();
        Ok(())
    }

    pub fn request_stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(mut child) = lock_or_recover(&self.audio_monitor_child).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn shutdown(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(mut child) = lock_or_recover(&self.audio_monitor_child).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if self.controller.android_session.is_active() {
            let _ = self.controller.android_session.stop();
        }
        if let Some(ipc) = lock_or_recover(&self.ipc).take() {
            ipc.stop();
        }
        if let Some(srv) = lock_or_recover(&self.pairing_server).take() {
            srv.stop();
        }
        self.controller.sht3_manager.stop_listener();
        let _ = self.controller.stop_web_broadcast();
        if let Some(disc) = lock_or_recover(&self.discovery).take() {
            disc.stop();
        }
        if let Some(browser) = lock_or_recover(&self.android_mdns).take() {
            browser.stop();
        }
        if let Some(h) = lock_or_recover(&self.supervisor_thread).take() {
            let _ = h.join();
        }
        if let Some(h) = lock_or_recover(&self.audio_monitor_thread).take() {
            let _ = h.join();
        }
        let disconnect_on_quit = lock_or_recover(&self.controller.config)
            .connection
            .disconnect_on_quit;
        if disconnect_on_quit && lock_or_recover(&self.controller.state).is_connected() {
            let _ = self
                .controller
                .disconnect(false, None, false, Some(false), true, false);
        }
        let _ = fs::remove_file(pid_path());
        *lock_or_recover(&self.instance_lock) = None;
        crate::util::append_log_line("INFO", "SoundHop daemon stopped");
    }

    pub(super) fn set_warnings(&self, subsystem: &'static str, msgs: Vec<String>) {
        let mut guard = lock_or_recover(&self.warnings);
        if msgs.is_empty() {
            guard.remove(subsystem);
        } else {
            guard.insert(subsystem, msgs);
        }
    }

    pub(super) fn all_warnings(&self) -> Vec<String> {
        lock_or_recover(&self.warnings)
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect()
    }

    fn setup_sharing(&self) {
        self.advertising.store(false, Ordering::SeqCst);
        let cfg = lock_or_recover(&self.controller.config).sharing.clone();
        if !cfg.enabled {
            let _ = self.controller.stop_listener(Some(false));
            self.set_warnings("listener", Vec::new());
        } else {
            match self.controller.start_listener(Some(false)) {
                Ok(_) => {
                    self.advertising.store(true, Ordering::SeqCst);
                    self.set_warnings("listener", Vec::new());
                }
                Err(e) => {
                    let msg = format!("Could not start the audio listener: {e}");
                    crate::util::append_log_line("WARN", &msg);
                    self.set_warnings("listener", vec![msg]);
                }
            }
        }

        if !self.controller.web_broadcast.is_active() {
            self.controller.cleanup_stale_web_adb_reverse();
        }
        if cfg.web_enabled && !self.controller.web_broadcast.is_active() {
            match self.controller.start_web_broadcast(None, None, None) {
                Ok(st) => {
                    self.set_warnings("web", Vec::new());
                    if cfg.web_adb_reverse {
                        let _ =
                            self.controller
                                .web_adb_reverse(None, Some(st.http_port), true, false);
                    }
                }
                Err(e) => {
                    let msg = format!("Could not start Web Broadcast: {e}");
                    crate::util::append_log_line("WARN", &msg);
                    self.set_warnings("web", vec![msg]);
                }
            }
        } else if !cfg.web_enabled {
            self.set_warnings("web", Vec::new());
        }
    }

    pub(super) fn sync_web_broadcast_on_config_change(
        &self,
        old_cfg: &crate::config::SharingConfig,
        new_cfg: &crate::config::SharingConfig,
    ) {
        if !self.controller.web_broadcast.is_active() {
            return;
        }
        if old_cfg.web_enabled && !new_cfg.web_enabled {
            let _ = self.controller.stop_web_broadcast();
            return;
        }
        let needs_rebind = old_cfg.web_port != new_cfg.web_port
            || old_cfg.webrtc_port != new_cfg.webrtc_port
            || old_cfg.web_require_token != new_cfg.web_require_token
            || old_cfg.web_keep_local != new_cfg.web_keep_local
            || old_cfg.web_max_clients != new_cfg.web_max_clients
            || old_cfg.web_https != new_cfg.web_https
            || old_cfg.web_tls_cert_path != new_cfg.web_tls_cert_path
            || old_cfg.web_tls_key_path != new_cfg.web_tls_key_path;
        if !needs_rebind {
            return;
        }
        // `Config::apply_patch()` normalizes zero ports back to defaults. Treat that
        // normalization as "no explicit port change" so token/keep-local/max-client
        // patches keep the session on its original (possibly ephemeral) ports.
        let web_port_changed = if old_cfg.web_port == 0 {
            new_cfg.web_port != crate::constants::DEFAULT_WEB_PORT
        } else {
            old_cfg.web_port != new_cfg.web_port
        };
        let rtc_port_changed = if old_cfg.webrtc_port == 0 {
            new_cfg.webrtc_port != crate::constants::DEFAULT_WEBRTC_PORT
        } else {
            old_cfg.webrtc_port != new_cfg.webrtc_port
        };

        let prev_status = self.controller.web_broadcast_status();
        let prev_serials = prev_status.adb_reversed_serials.clone();
        let _ = self.controller.stop_web_broadcast();
        let restarted = if web_port_changed || rtc_port_changed {
            self.controller.start_web_broadcast(None, None, None)
        } else {
            self.controller.restart_web_broadcast_preserving_ports(
                prev_status.http_port,
                prev_status.webrtc_udp_port,
            )
        };
        match restarted {
            Ok(st) => {
                self.set_warnings("web", Vec::new());
                for serial in prev_serials {
                    let _ = self.controller.web_adb_reverse(
                        Some(&serial),
                        Some(st.http_port),
                        true,
                        false,
                    );
                }
            }
            Err(e) => {
                let msg = format!("Could not rebind Web Broadcast after config change: {e}");
                crate::util::append_log_line("WARN", &msg);
                self.set_warnings("web", vec![msg]);
            }
        }
    }

    fn setup_pairing_server(&self) {
        if let Some(old) = lock_or_recover(&self.pairing_server).take() {
            old.stop();
        }
        let cfg = lock_or_recover(&self.controller.config).clone();
        let identity = match self.controller.device_identity() {
            Ok(id) => id,
            Err(e) => {
                let msg = format!("Could not load device identity for Pairing v2: {e}");
                crate::util::append_log_line("WARN", &msg);
                self.set_warnings("pairing", vec![msg]);
                return;
            }
        };
        let manager = self.controller.pairing_manager();
        let ctrl_weak = Arc::downgrade(&self.controller);
        manager.set_on_paired(move |peer| {
            if let Some(ctrl) = ctrl_weak.upgrade() {
                lock_or_recover(&ctrl.state).upsert_trusted_peer(peer);
                ctrl.save();
            }
        });
        match PairingServer::start_on_port(
            cfg.sharing.pair_port,
            identity,
            cfg.device.name.clone(),
            manager,
        ) {
            Ok(srv) => {
                self.set_warnings("pairing", Vec::new());
                *lock_or_recover(&self.pairing_server) = Some(srv);
            }
            Err(e) => {
                let msg = format!(
                    "Pairing v2 server unavailable on port {}: {e}",
                    cfg.sharing.pair_port
                );
                crate::util::append_log_line("WARN", &msg);
                self.set_warnings("pairing", vec![msg]);
            }
        }
    }

    pub(super) fn setup_discovery(&self) {
        if let Some(old) = lock_or_recover(&self.discovery).take() {
            old.stop();
        }
        let cfg = lock_or_recover(&self.controller.config).clone();
        let psk = if cfg.sharing.psk_hash.is_empty() {
            None
        } else {
            Some(cfg.sharing.psk_hash.clone())
        };
        let pub_fp = self
            .controller
            .device_identity()
            .ok()
            .map(|id| id.fingerprint());
        let v3_meta = BeaconV3Meta {
            v3_port: Some(cfg.sharing.v3_port),
            pair_port: Some(cfg.sharing.pair_port),
            pub_fp,
            caps: default_v3_caps(),
        };
        let disc = Arc::new(
            DiscoveryManager::new(
                cfg.device.id.clone(),
                cfg.device.name.clone(),
                cfg.sharing.port,
                cfg.discovery.port,
                cfg.sharing.security.clone(),
                psk,
                cfg.discovery.interval_s,
                cfg.discovery.udp,
                cfg.discovery.mdns,
            )
            .with_v3_meta(v3_meta),
        );
        let ctrl_clone = Arc::clone(&self.controller);
        let disc_store = Arc::clone(&disc.store);
        disc.store.set_on_peer(move |peer| {
            if let Some(meta) = disc_store.v3_meta(&peer.id) {
                ctrl_clone.remember_peer_v3_meta(&peer.id, meta);
            }
            ctrl_clone.remember_peer(peer);
        });
        let warnings = disc.start(self.advertising.load(Ordering::SeqCst));
        for w in &warnings {
            crate::util::append_log_line("WARN", &format!("Discovery: {w}"));
        }
        self.set_warnings("discovery", warnings);
        *lock_or_recover(&self.discovery) = Some(disc);
    }

    pub(super) fn setup_android_mdns(&self) {
        let enabled = lock_or_recover(&self.controller.config)
            .android
            .mdns_discovery;
        if !enabled {
            self.set_warnings("android_mdns", Vec::new());
            if let Some(old) = lock_or_recover(&self.android_mdns).take() {
                old.stop();
            }
            return;
        }
        let mut guard = lock_or_recover(&self.android_mdns);
        if guard.is_some() {
            return;
        }
        let browser = Arc::new(AdbMdnsBrowser::new());
        if let Err(err) = browser.start() {
            let msg = format!("Android ADB mDNS discovery unavailable: {err}");
            crate::util::append_log_line("WARN", &msg);
            self.set_warnings("android_mdns", vec![msg]);
            return;
        }
        self.set_warnings("android_mdns", Vec::new());
        *guard = Some(browser);
    }

    pub fn android_mdns_devices(&self) -> Vec<DiscoveredAdbDevice> {
        let enabled = lock_or_recover(&self.controller.config)
            .android
            .mdns_discovery;
        if !enabled {
            return Vec::new();
        }
        let mut merged: BTreeMap<String, DiscoveredAdbDevice> = BTreeMap::new();
        if let Some(browser) = lock_or_recover(&self.android_mdns).as_ref() {
            for dev in browser.devices() {
                merged.insert(dev.endpoint(), dev);
            }
        }
        for dev in self
            .controller
            .android_manager
            .discover_mdns_devices(true, Duration::ZERO)
        {
            merged.insert(dev.endpoint(), dev);
        }
        merged.into_values().collect()
    }

    fn write_pid(&self) {
        let p = pid_path();
        if let Some(parent) = p.parent() {
            let _ = ensure_dir(parent);
        }
        let _ = fs::write(&p, format!("{}\n", std::process::id()));
        lock_or_recover(&self.controller.state).daemon_last_started = now_secs();
        self.controller.save();
    }

    pub(super) fn should_stop(&self) -> bool {
        self.stop_flag.load(Ordering::Relaxed) || crate::util::signal_stop_requested()
    }

    /// Sleeps up to `total` in `slice` increments, returning `true` early if stop is requested.
    pub(super) fn sleep_interruptible(&self, total: Duration, slice: Duration) -> bool {
        let deadline = Instant::now() + total;
        while Instant::now() < deadline {
            if self.should_stop() {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(slice));
        }
        self.should_stop()
    }

    pub fn resolve_peer(
        &self,
        query: Option<&str>,
        host: Option<&str>,
        port: Option<u16>,
        name: Option<&str>,
    ) -> Result<Peer, String> {
        let cfg = lock_or_recover(&self.controller.config).clone();
        if let Some(h) = host.filter(|s| !s.trim().is_empty()) {
            let (parsed_host, parsed_port) = split_host_port(h, port.unwrap_or(cfg.sharing.port));
            if !is_private_address(&parsed_host) {
                return Err(format!("Refusing non-private host: {parsed_host}"));
            }
            let p_id = format!("manual-{parsed_host}-{parsed_port}");
            return Ok(Peer {
                id: p_id,
                name: name
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&parsed_host)
                    .to_string(),
                host: parsed_host,
                port: parsed_port,
                version: VERSION.to_string(),
                protocol: crate::constants::PROTOCOL_VERSION,
                security: "trusted-lan".to_string(),
                platform: "linux".to_string(),
                last_seen: now_secs(),
                source: "manual".to_string(),
                rtt_ms: None,
            });
        }

        let live_peers = {
            let guard = lock_or_recover(&self.discovery);
            if let Some(d) = guard.as_ref() {
                let peers = d.peers();
                for p in &peers {
                    if let Some(meta) = d.peer_v3_meta(&p.id) {
                        self.controller.remember_peer_v3_meta(&p.id, meta);
                    }
                }
                peers
            } else {
                Vec::new()
            }
        };

        let q = query.unwrap_or("").trim();
        if q.is_empty() {
            if !cfg.connection.last_peer.is_empty() {
                if let Some(p) = live_peers
                    .iter()
                    .find(|p| p.id == cfg.connection.last_peer)
                    .cloned()
                    .or_else(|| self.controller.known_peer(&cfg.connection.last_peer))
                {
                    return Ok(p);
                }
            }
            if live_peers.len() == 1 {
                return Ok(live_peers[0].clone());
            }
            if live_peers.is_empty() {
                return Err("No devices found on the local network.".to_string());
            }
            return Err("Multiple devices found; specify a name, ID, or host.".to_string());
        }

        let q_lower = q.to_lowercase();
        for p in &live_peers {
            if p.id.eq_ignore_ascii_case(q)
                || p.name.eq_ignore_ascii_case(q)
                || p.host.eq_ignore_ascii_case(q)
                || p.name.to_lowercase().contains(&q_lower)
            {
                return Ok(p.clone());
            }
        }
        if let Some(kp) = self.controller.known_peer(q) {
            return Ok(kp);
        }
        let matched_known_id = {
            let st = self
                .controller
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            st.known_peers
                .values()
                .find(|kp| kp.name.eq_ignore_ascii_case(q) || kp.host.eq_ignore_ascii_case(q))
                .map(|kp| kp.id.clone())
        };
        if let Some(id) = matched_known_id {
            return self
                .controller
                .known_peer(&id)
                .ok_or_else(|| format!("Unknown device: {q}"));
        }
        let psk = (!cfg.sharing.psk_hash.is_empty()).then_some(cfg.sharing.psk_hash.as_str());
        for (found, meta) in discover_once_with_meta(0.8, cfg.discovery.port, &cfg.device.id, psk) {
            if let Some(m) = meta {
                self.controller.remember_peer_v3_meta(&found.id, m);
            }
            self.controller.remember_peer(&found);
            if found.id.eq_ignore_ascii_case(q)
                || found.name.eq_ignore_ascii_case(q)
                || found.host.eq_ignore_ascii_case(q)
                || found.name.to_lowercase().contains(&q_lower)
            {
                return Ok(found);
            }
        }
        if is_private_address(q) {
            let (parsed_host, parsed_port) = split_host_port(q, port.unwrap_or(cfg.sharing.port));
            return Ok(Peer {
                id: format!("manual-{parsed_host}-{parsed_port}"),
                name: name.unwrap_or(&parsed_host).to_string(),
                host: parsed_host,
                port: parsed_port,
                version: VERSION.to_string(),
                protocol: crate::constants::PROTOCOL_VERSION,
                security: "trusted-lan".to_string(),
                platform: "linux".to_string(),
                last_seen: now_secs(),
                source: "manual".to_string(),
                rtt_ms: None,
            });
        }
        Err(format!("Device not found: {q}"))
    }

    pub(super) fn collect_recent_logs(&self, max_lines: usize) -> Vec<String> {
        let mut lines = Vec::new();
        let path = crate::util::log_path();
        if let Ok(raw) = fs::read_to_string(&path) {
            for line in raw.lines() {
                if !line.trim().is_empty() {
                    lines.push(line.to_string());
                }
            }
        }
        for w in self.all_warnings() {
            lines.push(format!("[daemon] {w}"));
        }
        let android_st = self.controller.android_session.status();
        if let Some(arr) = android_st.get("recent_logs").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    lines.push(s.to_string());
                }
            }
        }
        if lines.len() > max_lines {
            let drain_count = lines.len() - max_lines;
            lines.drain(0..drain_count);
        }
        lines
    }
}

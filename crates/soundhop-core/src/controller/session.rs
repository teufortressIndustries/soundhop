//! Single & multi-room connection orchestration, disconnection, and auto-connect controls.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

use zeroize::Zeroizing;

use crate::backend::TunnelParams;
use crate::config::{is_paired_security_mode, Config};
use crate::constants::{MULTIROOM_SINK_NAME, PROTOCOL_VERSION, SINK_PREFIX};
use crate::discovery::{discover_once_with_meta, BeaconV3Meta, Peer};
use crate::pairing::TrustedPeer;
use crate::security::soundhop_cookie_path;
use crate::state::ActivePeerSession;
use crate::transport::{AudioProfile, CaptureEndpoint, OutboundConfig, DEFAULT_V3_PORT};
use crate::util::{
    is_own_non_loopback_ip, is_private_address, lock_or_recover, notify, now_secs, tcp_probe_rtt,
};

use super::{ConnectOptions, Controller, ControllerError};

/// Parse `config.audio.profile` into an [`AudioProfile`], defaulting to [`AudioProfile::OpusBalanced`].
pub fn parse_audio_profile(raw: &str) -> AudioProfile {
    match raw.trim().to_lowercase().as_str() {
        "opus-low-latency" | "opus_low_latency" => AudioProfile::OpusLowLatency,
        "opus-low-bandwidth" | "opus_low_bandwidth" => AudioProfile::OpusLowBandwidth,
        "pcm-lossless" | "pcm_lossless" => AudioProfile::PcmLossless,
        _ => AudioProfile::OpusBalanced,
    }
}

fn effective_outbound_profile(raw: &str) -> AudioProfile {
    parse_audio_profile(raw)
}

struct Sht3PeerTarget {
    trusted: TrustedPeer,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    meta: BeaconV3Meta,
    target_ip: IpAddr,
    v3_port: u16,
}

enum PeerTransportPlan {
    Sht3(Box<Sht3PeerTarget>),
    PaTcp,
}

impl Controller {
    fn resolve_live_peer(&self, peer: &Peer, cfg: &Config) -> Peer {
        let probe_port = match (
            self.lookup_trusted_peer(&peer.id),
            self.peer_v3_meta(&peer.id)
                .filter(BeaconV3Meta::supports_gst_srtp),
        ) {
            (Some(_), Some(meta)) => meta.v3_port.filter(|&p| p > 0).unwrap_or(peer.port),
            _ => peer.port,
        };
        if !is_own_non_loopback_ip(&peer.host)
            && tcp_probe_rtt(&peer.host, probe_port, Duration::from_millis(800)).is_some()
        {
            return peer.clone();
        }
        let psk = (!cfg.sharing.psk_hash.is_empty()).then_some(cfg.sharing.psk_hash.as_str());
        for (found, meta) in discover_once_with_meta(0.7, cfg.discovery.port, &cfg.device.id, psk) {
            if let Some(m) = meta {
                self.remember_peer_v3_meta(&found.id, m);
            }
            if found.id == peer.id || found.name.eq_ignore_ascii_case(&peer.name) {
                self.remember_peer(&found);
                return found;
            }
        }
        peer.clone()
    }

    fn build_sht3_outbound_config(
        cfg: &Config,
        target_ip: IpAddr,
        v3_port: u16,
        trusted: &TrustedPeer,
        profile: AudioProfile,
    ) -> OutboundConfig {
        let jitter_ms = cfg
            .connection
            .latency_ms
            .map(|ms| ms.clamp(10, 500) as u16)
            .unwrap_or(40);
        let reconnect_secs = if cfg.connection.disconnect_grace_s.is_finite() {
            cfg.connection.disconnect_grace_s.clamp(0.0, 3600.0)
        } else {
            0.0
        };
        OutboundConfig::new(
            cfg.device.id.clone(),
            SocketAddr::new(target_ip, v3_port),
            Zeroizing::new(trusted.pairwise_secret),
        )
        .with_profile(profile)
        .with_jitter_ms(jitter_ms)
        .with_reconnect_window(Duration::from_secs_f64(reconnect_secs))
    }

    fn resolved_v3_port(cfg: &Config, meta: &BeaconV3Meta) -> u16 {
        let default_v3_port = if cfg.sharing.v3_port == 0 {
            DEFAULT_V3_PORT
        } else {
            cfg.sharing.v3_port
        };
        meta.v3_port.filter(|&p| p > 0).unwrap_or(default_v3_port)
    }

    pub fn connect(
        &self,
        peer: &Peer,
        opts: ConnectOptions,
    ) -> Result<serde_json::Value, ControllerError> {
        let _op_guard = lock_or_recover(&self.connect_lock);
        self.connect_internal(peer, opts)
    }

    fn connect_internal(
        &self,
        peer: &Peer,
        opts: ConnectOptions,
    ) -> Result<serde_json::Value, ControllerError> {
        self.reload_from_disk_locked();
        let cfg = lock_or_recover(&self.config).clone();
        if opts.keep_local || cfg.connection.keep_local_output {
            let mut m_opts = opts;
            m_opts.keep_local = true;
            return self.connect_multi_internal(std::slice::from_ref(peer), m_opts);
        }
        self.ensure_backend()?;
        let resolved_peer = self.resolve_live_peer(peer, &cfg);
        let peer = &resolved_peer;
        self.validate_peer(peer, &cfg)?;

        let trusted_peer = self.lookup_trusted_peer(&peer.id);
        let v3_meta = self.peer_v3_meta(&peer.id);
        if let (Some(trusted), Some(meta)) = (
            trusted_peer,
            v3_meta.filter(BeaconV3Meta::supports_gst_srtp),
        ) {
            return self.connect_sht3_internal(peer, &trusted, &meta, &cfg, opts);
        }
        if is_paired_security_mode(&peer.security) {
            return Err(ControllerError::Message(
                "This device requires pairing over encrypted GStreamer SRTP transport. Pair with it first."
                    .to_string(),
            ));
        }

        if let Some(rtt) = tcp_probe_rtt(&peer.host, peer.port, Duration::from_millis(1500)) {
            self.telemetry.record_rtt(&peer.id, rtt);
        } else {
            self.log_line(
                "WARN",
                &format!(
                    "Connect failed: {} unreachable at {}:{}",
                    peer.display_name(),
                    peer.host,
                    peer.port
                ),
            );
            return Err(ControllerError::Message(format!(
                "{} is not accepting audio at {}:{}. Is it online and sharing?",
                peer.display_name(),
                peer.host,
                peer.port
            )));
        }

        if lock_or_recover(&self.state).connected_peer == "web-broadcast" {
            let _ = self.stop_web_broadcast_internal();
        } else if lock_or_recover(&self.state).is_connected() {
            let _ = self.disconnect_internal(false, false, false, Some(false), true, false, false);
        }

        self.remember_previous_default();
        let sink_name = Self::sink_name_for(peer);
        let selective_default = cfg.routing.default_mode == "selective";
        let switch_default = opts
            .switch_default
            .unwrap_or(cfg.connection.switch_default && !selective_default);
        let move_streams = opts
            .move_streams
            .unwrap_or(cfg.connection.move_streams && !selective_default);

        let cookie_path = self.tunnel_cookie_path(peer, &cfg);
        let module_id = self
            .backend
            .connect_tunnel(&TunnelParams {
                host: &peer.host,
                port: peer.port,
                sink_name: &sink_name,
                description: &peer.display_name(),
                reconnect_delay_ms: cfg.connection.reconnect_delay_ms,
                latency_ms: cfg.connection.latency_ms,
                extra_args: &cfg.connection.extra_tunnel_args,
                cookie_path,
            })
            .map_err(|e| {
                self.log_line(
                    "ERROR",
                    &format!(
                        "Connect failed: tunnel error to {}: {e}",
                        peer.display_name()
                    ),
                );
                ControllerError::Message(format!(
                    "Could not create an audio tunnel to {}: {e}",
                    peer.display_name()
                ))
            })?;

        {
            let mut st = lock_or_recover(&self.state);
            st.connected_peer = peer.id.clone();
            st.connected_name = peer.display_name();
            st.connected_host = peer.host.clone();
            st.connected_port = peer.port;
            st.connected_sink = sink_name.clone();
            st.connected_module = module_id;
            st.multiroom_peers = vec![ActivePeerSession {
                peer_id: peer.id.clone(),
                name: peer.display_name(),
                host: peer.host.clone(),
                port: peer.port,
                sink_name: sink_name.clone(),
                module_id,
            }];
            st.combine_module = 0;
            st.keep_local = false;
            st.connected_since = now_secs();
            st.connected_by = opts.by.clone();
            st.auto_paused = false;
            st.last_synced_volume = 100;
            st.last_synced_mute = false;
        }
        lock_or_recover(&self.config).connection.last_peer = peer.id.clone();
        self.remember_peer(peer);

        if opts.with_mic {
            let _ = self.enable_mic_internal(&opts.mic_direction);
        }
        self.save();

        if switch_default {
            let _ = self.make_default(&sink_name, move_streams);
        }
        let _ = self.enforce_routed_apps();

        if self.should_notify(opts.notify_user) {
            notify(
                "SoundHop",
                &format!("Audio is now playing on {}", peer.display_name()),
                "normal",
            );
        }
        self.log_line(
            "INFO",
            &format!(
                "Connected to {} ({}:{}, transport=pa-tcp)",
                peer.display_name(),
                peer.host,
                peer.port
            ),
        );
        Ok(self.connection_dict())
    }

    fn lookup_trusted_peer(&self, peer_id: &str) -> Option<TrustedPeer> {
        self.pairing_manager()
            .trust_store()
            .get(peer_id)
            .or_else(|| {
                lock_or_recover(&self.state)
                    .find_trusted_peer(peer_id)
                    .cloned()
            })
    }

    #[cfg(any(target_os = "linux", test))]
    fn unload_existing_null_sinks(&self, sink_name: &str) {
        if let Ok(modules) = self.backend.modules() {
            for m in modules {
                if m.name == "module-null-sink" && m.arg("sink_name").as_deref() == Some(sink_name)
                {
                    let _ = self.backend.unload_module(m.id, true);
                }
            }
        }
    }

    pub(super) fn create_outbound_capture(
        &self,
        sink_name: &str,
        description: &str,
        frame_ms: u8,
    ) -> Result<(CaptureEndpoint, u32), ControllerError> {
        let _ = frame_ms;
        #[cfg(test)]
        if let Some(factory) = lock_or_recover(&self.capture_factory_override).clone() {
            if self.capture_creates_null_sink.load(Ordering::Acquire) {
                self.unload_existing_null_sinks(sink_name);
                let clean_desc = crate::util::slugify(description, 48);
                let module_id = self
                    .backend
                    .load_module(
                        "module-null-sink",
                        &[
                            format!("sink_name={sink_name}"),
                            format!("sink_properties=device.description={clean_desc}"),
                        ],
                    )
                    .map_err(|e| {
                        ControllerError::Message(format!(
                            "Could not create virtual audio sink {sink_name}: {e}"
                        ))
                    })?;
                return match factory() {
                    Ok(capture) => Ok((capture, module_id)),
                    Err(e) => {
                        let _ = self.backend.unload_module(module_id, true);
                        Err(ControllerError::Message(format!(
                            "Could not start encrypted audio capture: {e}"
                        )))
                    }
                };
            }
            let capture = factory().map_err(|e| {
                ControllerError::Message(format!("Could not start encrypted audio capture: {e}"))
            })?;
            return Ok((capture, 0));
        }

        #[cfg(target_os = "linux")]
        {
            self.unload_existing_null_sinks(sink_name);
            let clean_desc = crate::util::slugify(description, 48);
            let module_id = self
                .backend
                .load_module(
                    "module-null-sink",
                    &[
                        format!("sink_name={sink_name}"),
                        format!("sink_properties=device.description={clean_desc}"),
                    ],
                )
                .map_err(|e| {
                    ControllerError::Message(format!(
                        "Could not create virtual audio sink {sink_name}: {e}"
                    ))
                })?;
            let monitor = format!("{sink_name}.monitor");
            Ok((
                CaptureEndpoint::SystemPulseMonitor { device: monitor },
                module_id,
            ))
        }

        #[cfg(target_os = "windows")]
        {
            let _ = (sink_name, description);
            Ok((CaptureEndpoint::SystemWasapiLoopback, 0))
        }

        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = (sink_name, description);
            Err(ControllerError::Message(
                "Encrypted outbound audio capture is not supported on this platform".to_string(),
            ))
        }
    }

    fn connect_sht3_internal(
        &self,
        peer: &Peer,
        trusted: &TrustedPeer,
        meta: &BeaconV3Meta,
        cfg: &Config,
        opts: ConnectOptions,
    ) -> Result<serde_json::Value, ControllerError> {
        let v3_port = Self::resolved_v3_port(cfg, meta);
        let target_ip: IpAddr = peer.host.parse().map_err(|e| {
            ControllerError::Message(format!("Invalid peer address {}: {e}", peer.host))
        })?;

        if let Some(rtt) = tcp_probe_rtt(&peer.host, v3_port, Duration::from_millis(1500)) {
            self.telemetry.record_rtt(&peer.id, rtt);
        } else {
            self.log_line(
                "WARN",
                &format!(
                    "Connect failed: {} unreachable for SRTP at {}:{}",
                    peer.display_name(),
                    peer.host,
                    v3_port
                ),
            );
            return Err(ControllerError::Message(format!(
                "{} is not accepting encrypted GStreamer SRTP audio at {}:{}. Is it online and sharing?",
                peer.display_name(),
                peer.host,
                v3_port
            )));
        }

        if lock_or_recover(&self.state).connected_peer == "web-broadcast" {
            let _ = self.stop_web_broadcast_internal();
        } else if lock_or_recover(&self.state).is_connected()
            || self.sht3_mode_active.load(Ordering::Acquire)
        {
            let _ = self.disconnect_internal(false, false, false, Some(false), true, false, false);
        }

        self.remember_previous_default();
        let sink_name = Self::sink_name_for(peer);
        let selective_default = cfg.routing.default_mode == "selective";
        let switch_default = opts
            .switch_default
            .unwrap_or(cfg.connection.switch_default && !selective_default);
        let move_streams = opts
            .move_streams
            .unwrap_or(cfg.connection.move_streams && !selective_default);

        let profile = effective_outbound_profile(&cfg.audio.profile);
        let outbound_cfg =
            Self::build_sht3_outbound_config(cfg, target_ip, v3_port, trusted, profile);

        let (capture, module_id) =
            self.create_outbound_capture(&sink_name, &peer.display_name(), profile.frame_ms())?;
        if module_id > 0 {
            self.backend.set_sink_volume(&sink_name, 100);
            self.backend.set_sink_mute(&sink_name, false);
        }
        let handle = match self.sht3_manager.start_outbound(outbound_cfg, capture) {
            Ok(h) => h,
            Err(e) => {
                if module_id > 0 {
                    let _ = self.backend.unload_module(module_id, true);
                }
                self.log_line(
                    "ERROR",
                    &format!(
                        "Connect failed: SRTP outbound error to {}: {e}",
                        peer.display_name()
                    ),
                );
                return Err(ControllerError::Message(format!(
                    "Could not establish encrypted GStreamer SRTP audio stream to {}: {e}",
                    peer.display_name()
                )));
            }
        };

        lock_or_recover(&self.sht3_outbounds).insert(peer.id.clone(), handle);
        self.sht3_mode_active.store(true, Ordering::Release);

        let connected_name = if opts.keep_local {
            format!("{} + Local", peer.display_name())
        } else {
            peer.display_name()
        };
        {
            let mut st = lock_or_recover(&self.state);
            st.connected_peer = peer.id.clone();
            st.connected_name = connected_name;
            st.connected_host = peer.host.clone();
            st.connected_port = v3_port;
            st.connected_sink = sink_name.clone();
            st.connected_module = module_id;
            st.multiroom_peers = vec![ActivePeerSession {
                peer_id: peer.id.clone(),
                name: peer.display_name(),
                host: peer.host.clone(),
                port: v3_port,
                sink_name: sink_name.clone(),
                module_id,
            }];
            st.combine_module = 0;
            st.keep_local = opts.keep_local;
            st.connected_since = now_secs();
            st.connected_by = opts.by.clone();
            st.auto_paused = false;
            st.last_synced_volume = 100;
            st.last_synced_mute = false;
        }
        lock_or_recover(&self.config).connection.last_peer = peer.id.clone();
        self.remember_peer(peer);

        if opts.with_mic {
            let _ = self.enable_mic_internal(&opts.mic_direction);
        }
        self.save();

        if switch_default && module_id > 0 {
            let _ = self.make_default(&sink_name, move_streams);
        }
        let _ = self.enforce_routed_apps();

        if self.should_notify(opts.notify_user) {
            notify(
                "SoundHop",
                &format!(
                    "Encrypted audio (SRTP) is now playing on {}",
                    peer.display_name()
                ),
                "normal",
            );
        }
        self.log_line(
            "INFO",
            &format!(
                "Connected to {} ({}:{}, transport=gst-srtp)",
                peer.display_name(),
                peer.host,
                v3_port
            ),
        );
        Ok(self.connection_dict())
    }

    fn rollback_multi_sessions(
        &self,
        inserted_sht3_ids: &[String],
        sessions: &[ActivePeerSession],
    ) {
        if !inserted_sht3_ids.is_empty() {
            let handles: Vec<_> = {
                let mut guard = lock_or_recover(&self.sht3_outbounds);
                inserted_sht3_ids
                    .iter()
                    .filter_map(|id| guard.remove(id))
                    .collect()
            };
            for h in handles {
                h.stop();
            }
            if lock_or_recover(&self.sht3_outbounds).is_empty() {
                self.sht3_mode_active.store(false, Ordering::Release);
            }
        }
        for s in sessions {
            if s.module_id > 0 {
                let _ = self.backend.unload_module(s.module_id, true);
            }
        }
    }

    /// Connect to multiple peers simultaneously (or 1 peer + local speakers) using `module-combine-sink`.
    pub fn connect_multi(
        &self,
        peers: &[Peer],
        opts: ConnectOptions,
    ) -> Result<serde_json::Value, ControllerError> {
        let _op_guard = lock_or_recover(&self.connect_lock);
        self.connect_multi_internal(peers, opts)
    }

    fn connect_multi_internal(
        &self,
        peers: &[Peer],
        opts: ConnectOptions,
    ) -> Result<serde_json::Value, ControllerError> {
        if peers.is_empty() {
            return Err(ControllerError::Message(
                "At least one peer is required for connection".to_string(),
            ));
        }
        if peers.len() == 1 && !opts.keep_local {
            return self.connect_internal(&peers[0], opts);
        }
        self.reload_from_disk_locked();
        self.ensure_backend()?;
        let cfg = lock_or_recover(&self.config).clone();
        let resolved_peers: Vec<Peer> = peers
            .iter()
            .map(|p| self.resolve_live_peer(p, &cfg))
            .collect();
        let peers = &resolved_peers[..];

        let mut plans = Vec::with_capacity(peers.len());
        for p in peers {
            self.validate_peer(p, &cfg)?;
            let trusted_peer = self.lookup_trusted_peer(&p.id);
            let v3_meta = self.peer_v3_meta(&p.id);
            if let (Some(trusted), Some(meta)) = (
                trusted_peer,
                v3_meta.filter(BeaconV3Meta::supports_gst_srtp),
            ) {
                let v3_port = Self::resolved_v3_port(&cfg, &meta);
                let target_ip: IpAddr = p.host.parse().map_err(|e| {
                    ControllerError::Message(format!("Invalid peer address {}: {e}", p.host))
                })?;
                if let Some(rtt) = tcp_probe_rtt(&p.host, v3_port, Duration::from_millis(1500)) {
                    self.telemetry.record_rtt(&p.id, rtt);
                } else {
                    return Err(ControllerError::Message(format!(
                        "{} is not accepting encrypted GStreamer SRTP audio at {}:{}. Is it online and sharing?",
                        p.display_name(),
                        p.host,
                        v3_port
                    )));
                }
                plans.push(PeerTransportPlan::Sht3(Box::new(Sht3PeerTarget {
                    trusted,
                    meta,
                    target_ip,
                    v3_port,
                })));
            } else {
                if is_paired_security_mode(&p.security) {
                    return Err(ControllerError::Message(
                        "This device requires pairing over encrypted GStreamer SRTP transport. Pair with it first."
                            .to_string(),
                    ));
                }
                if let Some(rtt) = tcp_probe_rtt(&p.host, p.port, Duration::from_millis(1500)) {
                    self.telemetry.record_rtt(&p.id, rtt);
                } else {
                    return Err(ControllerError::Message(format!(
                        "{} is not accepting audio at {}:{}",
                        p.display_name(),
                        p.host,
                        p.port
                    )));
                }
                plans.push(PeerTransportPlan::PaTcp);
            }
        }

        // On Windows, WASAPI loopback already keeps local speakers active, so a single
        // SHT3 peer with `keep_local` connects directly via SHT3 without module-combine-sink.
        #[cfg(target_os = "windows")]
        if peers.len() == 1 && opts.keep_local {
            if let Some(PeerTransportPlan::Sht3(target)) = plans.first() {
                return self.connect_sht3_internal(
                    &peers[0],
                    &target.trusted,
                    &target.meta,
                    &cfg,
                    opts,
                );
            }
        }

        if lock_or_recover(&self.state).connected_peer == "web-broadcast" {
            let _ = self.stop_web_broadcast_internal();
        } else if lock_or_recover(&self.state).is_connected()
            || self.sht3_mode_active.load(Ordering::Acquire)
        {
            let _ = self.disconnect_internal(false, false, false, Some(false), true, false, false);
        }
        self.remember_previous_default();

        let mut sessions = Vec::new();
        let mut slave_sinks = Vec::new();
        let mut inserted_sht3_ids = Vec::new();
        if opts.keep_local {
            let prev = lock_or_recover(&self.state).previous_default_sink.clone();
            let local_sink = self.local_default_candidate(&prev);
            if !local_sink.is_empty() {
                slave_sinks.push(local_sink);
            }
        }

        let profile = effective_outbound_profile(&cfg.audio.profile);
        for (p, plan) in peers.iter().zip(plans.iter()) {
            let sname = Self::sink_name_for(p);
            match plan {
                PeerTransportPlan::Sht3(target) => {
                    let outbound_cfg = Self::build_sht3_outbound_config(
                        &cfg,
                        target.target_ip,
                        target.v3_port,
                        &target.trusted,
                        profile,
                    );
                    let (capture, module_id) = match self.create_outbound_capture(
                        &sname,
                        &p.display_name(),
                        profile.frame_ms(),
                    ) {
                        Ok(res) => res,
                        Err(e) => {
                            self.rollback_multi_sessions(&inserted_sht3_ids, &sessions);
                            return Err(e);
                        }
                    };
                    if module_id > 0 {
                        self.backend.set_sink_volume(&sname, 100);
                        self.backend.set_sink_mute(&sname, false);
                    }
                    let handle = match self.sht3_manager.start_outbound(outbound_cfg, capture) {
                        Ok(h) => h,
                        Err(e) => {
                            if module_id > 0 {
                                let _ = self.backend.unload_module(module_id, true);
                            }
                            self.rollback_multi_sessions(&inserted_sht3_ids, &sessions);
                            return Err(ControllerError::Message(format!(
                                "Could not establish encrypted GStreamer SRTP audio stream to {}: {e}",
                                p.display_name()
                            )));
                        }
                    };
                    lock_or_recover(&self.sht3_outbounds).insert(p.id.clone(), handle);
                    inserted_sht3_ids.push(p.id.clone());
                    self.sht3_mode_active.store(true, Ordering::Release);
                    slave_sinks.push(sname.clone());
                    sessions.push(ActivePeerSession {
                        peer_id: p.id.clone(),
                        name: p.display_name(),
                        host: p.host.clone(),
                        port: target.v3_port,
                        sink_name: sname,
                        module_id,
                    });
                    self.remember_peer(p);
                }
                PeerTransportPlan::PaTcp => {
                    let cookie_path = self.tunnel_cookie_path(p, &cfg);
                    match self.backend.connect_tunnel(&TunnelParams {
                        host: &p.host,
                        port: p.port,
                        sink_name: &sname,
                        description: &p.display_name(),
                        reconnect_delay_ms: cfg.connection.reconnect_delay_ms,
                        latency_ms: cfg.connection.latency_ms,
                        extra_args: &cfg.connection.extra_tunnel_args,
                        cookie_path,
                    }) {
                        Ok(mid) => {
                            slave_sinks.push(sname.clone());
                            sessions.push(ActivePeerSession {
                                peer_id: p.id.clone(),
                                name: p.display_name(),
                                host: p.host.clone(),
                                port: p.port,
                                sink_name: sname,
                                module_id: mid,
                            });
                            self.remember_peer(p);
                        }
                        Err(e) => {
                            self.rollback_multi_sessions(&inserted_sht3_ids, &sessions);
                            return Err(e.into());
                        }
                    }
                }
            }
        }

        let names_joined: Vec<String> = sessions.iter().map(|s| s.name.clone()).collect();
        let label = names_joined.join("+");
        let combine_mod =
            match self
                .backend
                .create_combined_sink(MULTIROOM_SINK_NAME, &label, &slave_sinks)
            {
                Ok(id) => id,
                Err(e) => {
                    self.rollback_multi_sessions(&inserted_sht3_ids, &sessions);
                    return Err(e.into());
                }
            };

        let first = sessions[0].clone();
        {
            let mut st = lock_or_recover(&self.state);
            st.connected_peer = first.peer_id.clone();
            st.connected_name = if opts.keep_local {
                format!("{label} + Local")
            } else {
                label.clone()
            };
            st.connected_host = first.host.clone();
            st.connected_port = first.port;
            st.connected_sink = MULTIROOM_SINK_NAME.to_string();
            st.connected_module = combine_mod;
            st.multiroom_peers = sessions;
            st.combine_module = combine_mod;
            st.keep_local = opts.keep_local;
            st.connected_since = now_secs();
            st.connected_by = opts.by;
            st.auto_paused = false;
        }
        lock_or_recover(&self.config).connection.last_peer = first.peer_id.clone();
        if opts.with_mic {
            let _ = self.enable_mic_internal(&opts.mic_direction);
        }
        self.save();

        let switch_default = opts.switch_default.unwrap_or(cfg.connection.switch_default);
        let move_streams = opts.move_streams.unwrap_or(cfg.connection.move_streams);
        if switch_default {
            let _ = self.make_default(MULTIROOM_SINK_NAME, move_streams);
        }
        let _ = self.enforce_routed_apps();

        if self.should_notify(opts.notify_user) {
            notify(
                "SoundHop Multi-Room",
                &format!("Broadcasting audio to {label}"),
                "normal",
            );
        }
        self.log_line(
            "INFO",
            &format!(
                "Multi-room connected: {label} (peers={}, keep_local={})",
                peers.len(),
                opts.keep_local
            ),
        );
        Ok(self.connection_dict())
    }

    pub(crate) fn cookie_path_for_security(
        &self,
        peer_security: &str,
        is_manual: bool,
        cfg: &Config,
    ) -> Option<PathBuf> {
        let peer_requires_auth = matches!(peer_security, "psk" | "paired" | "pin" | "cookie");
        let manual_with_local_auth = is_manual
            && matches!(
                cfg.sharing.security.as_str(),
                "psk" | "paired" | "pin" | "cookie"
            );
        if !peer_requires_auth && !manual_with_local_auth {
            return None;
        }
        let has_pairing = !cfg.sharing.psk_hash.trim().is_empty()
            && !lock_or_recover(&self.state).paired_peers.is_empty();
        if has_pairing || peer_security == "cookie" {
            Some(soundhop_cookie_path())
        } else {
            None
        }
    }

    pub(crate) fn tunnel_cookie_path(&self, peer: &Peer, cfg: &Config) -> Option<PathBuf> {
        self.cookie_path_for_security(&peer.security, peer.source == "manual", cfg)
    }

    fn validate_peer(&self, peer: &Peer, cfg: &Config) -> Result<(), ControllerError> {
        if peer.id.trim().is_empty() {
            return Err(ControllerError::Message(
                "Invalid peer: missing device id".to_string(),
            ));
        }
        if peer.id == cfg.device.id {
            return Err(ControllerError::Message("That is this device".to_string()));
        }
        if !is_private_address(&peer.host) || is_own_non_loopback_ip(&peer.host) {
            return Err(ControllerError::Message(format!(
                "Refusing to connect to invalid or self-owned address {}",
                peer.host
            )));
        }
        if !peer.compatible() {
            return Err(ControllerError::Message(format!(
                "{} speaks SoundHop protocol {}; this version speaks {}. Update both devices.",
                peer.display_name(),
                peer.protocol,
                PROTOCOL_VERSION
            )));
        }
        if is_paired_security_mode(&peer.security) {
            if self.lookup_trusted_peer(&peer.id).is_none() {
                return Err(ControllerError::Message(
                    "This device requires pairing. Pair with it first.".to_string(),
                ));
            }
            let has_gst_srtp = self
                .peer_v3_meta(&peer.id)
                .is_some_and(|meta| meta.supports_gst_srtp());
            if !has_gst_srtp {
                return Err(ControllerError::Message(format!(
                    "{} requires pairing but does not advertise encrypted GStreamer SRTP transport. Update SoundHop on both devices.",
                    peer.display_name()
                )));
            }
        }
        Ok(())
    }

    pub fn disconnect(
        &self,
        forget: bool,
        restore: Option<bool>,
        pause_auto: bool,
        notify_user: Option<bool>,
        all_tunnels: bool,
        stop_android: bool,
    ) -> Result<serde_json::Value, ControllerError> {
        let _op_guard = lock_or_recover(&self.connect_lock);
        self.reload_from_disk_locked();
        let cfg_restore = lock_or_recover(&self.config).connection.restore_default;
        self.disconnect_internal(
            forget,
            restore.unwrap_or(cfg_restore),
            pause_auto,
            notify_user,
            false,
            all_tunnels,
            stop_android,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn disconnect_internal(
        &self,
        forget: bool,
        restore: bool,
        pause_auto: bool,
        notify_user: Option<bool>,
        keep_previous: bool,
        all_tunnels: bool,
        stop_android: bool,
    ) -> Result<serde_json::Value, ControllerError> {
        let mut removed = Vec::new();
        let sht3_handles: Vec<_> = {
            let mut guard = lock_or_recover(&self.sht3_outbounds);
            guard.drain().map(|(_, h)| h).collect()
        };
        for handle in sht3_handles {
            handle.stop();
        }
        self.sht3_mode_active.store(false, Ordering::Release);
        if (stop_android || all_tunnels) && self.android_session.is_active() {
            let _ = self.android_session.stop();
        }
        let st_snapshot = lock_or_recover(&self.state).clone();
        // Web Broadcast owns the connection state on Linux, but on Windows (and while
        // coexisting with a peer session) it may leave `connected_peer` untouched. Treat
        // any active broadcast without a real peer session as a no-op disconnect.
        let web_broadcast_only = self.web_broadcast.is_active()
            && (st_snapshot.connected_peer == "web-broadcast" || !st_snapshot.is_connected());
        if web_broadcast_only {
            return Ok(serde_json::json!({
                "disconnected": false,
                "peer": st_snapshot.connected_name,
                "removed_modules": [],
                "restored_to": "",
                "forgotten": false,
                "auto_paused": st_snapshot.auto_paused,
                "note": "Web Broadcast is active; stop it with web_stop",
            }));
        }
        if st_snapshot.combine_module > 0 {
            if let Ok(true) = self.backend.unload_module(st_snapshot.combine_module, true) {
                removed.push(st_snapshot.combine_module);
            }
        }
        for sess in &st_snapshot.multiroom_peers {
            if sess.module_id > 0 {
                if let Ok(true) = self.backend.unload_module(sess.module_id, true) {
                    removed.push(sess.module_id);
                }
            }
        }
        if st_snapshot.connected_module > 0 && !removed.contains(&st_snapshot.connected_module) {
            if let Ok(true) = self
                .backend
                .unload_module(st_snapshot.connected_module, true)
            {
                removed.push(st_snapshot.connected_module);
            }
        }
        if st_snapshot.web_null_module > 0
            && !removed.contains(&st_snapshot.web_null_module)
            && !self.web_broadcast.is_active()
        {
            if let Ok(true) = self
                .backend
                .unload_module(st_snapshot.web_null_module, true)
            {
                removed.push(st_snapshot.web_null_module);
            }
        }
        if !st_snapshot.connected_source.is_empty() || !st_snapshot.mic_direction.is_empty() {
            let _ = self.disable_mic_internal();
        }
        if let Ok(extra) = self.backend.unload_tunnels(SINK_PREFIX) {
            for id in extra {
                if !removed.contains(&id) {
                    removed.push(id);
                }
            }
        }

        let mut restored_to = String::new();
        if restore {
            let candidate = self.local_default_candidate(&st_snapshot.previous_default_sink);
            if !candidate.is_empty() && self.backend.set_default_sink(&candidate).is_ok() {
                restored_to = candidate.clone();
                if lock_or_recover(&self.config).connection.move_streams {
                    let _ = self.backend.move_sink_inputs(&candidate, None);
                }
            }
        }

        {
            let mut st = lock_or_recover(&self.state);
            st.clear_connection();
            if st_snapshot.connected_peer == "web-broadcast" && !self.web_broadcast.is_active() {
                st.clear_web_broadcast();
            }
            if !keep_previous {
                st.previous_default_sink.clear();
                st.previous_default_source.clear();
            }
            if forget {
                let mut cfg = lock_or_recover(&self.config);
                if cfg.connection.last_peer == st_snapshot.connected_peer {
                    cfg.connection.last_peer.clear();
                }
                if !st_snapshot.connected_peer.is_empty() {
                    st.forget_peer(&st_snapshot.connected_peer);
                }
            }
            if pause_auto {
                st.auto_paused = true;
            }
        }
        self.save();

        if (!removed.is_empty() || !restored_to.is_empty()) && self.should_notify(notify_user) {
            if !restored_to.is_empty() {
                notify(
                    "SoundHop",
                    &format!("Audio restored to {restored_to}"),
                    "normal",
                );
            } else {
                notify("SoundHop", "Remote audio disconnected", "normal");
            }
        }

        if st_snapshot.is_connected() || !removed.is_empty() {
            self.log_line(
                "INFO",
                &format!(
                    "Disconnected from '{}' (removed_modules={}, restored_to='{}')",
                    st_snapshot.connected_name,
                    removed.len(),
                    restored_to
                ),
            );
        }

        Ok(serde_json::json!({
            "disconnected": true,
            "peer": st_snapshot.connected_name,
            "removed_modules": removed,
            "restored_to": restored_to,
            "forgotten": forget,
            "auto_paused": lock_or_recover(&self.state).auto_paused,
        }))
    }

    fn connection_dict(&self) -> serde_json::Value {
        let st = lock_or_recover(&self.state);
        if st.connected_peer == "web-broadcast" || !st.is_connected() {
            return serde_json::Value::Null;
        }
        let transport = self.connection_transport_label(&st);
        serde_json::json!({
            "connected": st.is_connected(),
            "peer_id": st.connected_peer,
            "name": st.connected_name,
            "host": st.connected_host,
            "port": st.connected_port,
            "sink": st.connected_sink,
            "module": st.connected_module,
            "transport": transport,
            "multiroom": st.is_multiroom(),
            "multiroom_peers": st.multiroom_peers,
            "keep_local": st.keep_local,
            "source": st.connected_source,
            "with_mic": !st.connected_source.is_empty(),
            "mic_direction": st.mic_direction,
            "since": st.connected_since,
            "by": st.connected_by,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use crate::backend::linux::LinuxAudioBackend;
    use crate::config::Config;
    use crate::constants::{PROTOCOL_VERSION, VERSION};
    use crate::controller::{ConnectOptions, Controller};
    use crate::discovery::Peer;
    use crate::state::State;
    use crate::util::{now_secs, CommandResult, MockRunner};

    #[test]
    fn test_connect_multi_rolls_back_on_combined_sink_failure() {
        let listener1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port1 = listener1.local_addr().unwrap().port();
        let listener2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = listener2.local_addr().unwrap().port();

        let peer1 = Peer {
            id: "p1".to_string(),
            name: "p1".to_string(),
            host: "127.0.0.1".to_string(),
            port: port1,
            version: VERSION.to_string(),
            protocol: PROTOCOL_VERSION,
            security: "open".to_string(),
            platform: "linux".to_string(),
            last_seen: now_secs(),
            source: "manual".to_string(),
            rtt_ms: None,
        };
        let peer2 = Peer {
            id: "p2".to_string(),
            name: "p2".to_string(),
            host: "127.0.0.1".to_string(),
            port: port2,
            ..peer1.clone()
        };

        let sname1 = Controller::sink_name_for(&peer1);
        let sname2 = Controller::sink_name_for(&peer2);
        let sname1_c = sname1.clone();
        let sname2_c = sname2.clone();

        let unloaded = Arc::new(Mutex::new(Vec::<String>::new()));
        let unloaded_c = Arc::clone(&unloaded);
        let active_sinks = Arc::new(Mutex::new(Vec::<(u32, String)>::new()));
        let active_sinks_c = Arc::clone(&active_sinks);

        let runner = Arc::new(MockRunner::new(move |args, _| {
            let joined = args.join(" ");
            if joined.contains("unload-module") {
                unloaded_c.lock().unwrap().push(joined.clone());
            }
            if joined.contains("module-combine-sink") {
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 1,
                    stdout: String::new(),
                    stderr: "combine failed".to_string(),
                });
            }
            let stdout = if joined.contains("info") {
                "Server Name: PulseAudio (on PipeWire 1.2.0)\nDefault Sink: alsa_output.pci\n"
                    .to_string()
            } else if joined.contains("list short sinks") {
                let mut out =
                    "1\talsa_output.pci\tPipeWire\ts16le 2ch 48000Hz\tRUNNING\n".to_string();
                for (id, s) in active_sinks_c.lock().unwrap().iter() {
                    out.push_str(&format!(
                        "{id}\t{s}\tmodule-tunnel-sink\ts16le 2ch 48000Hz\tRUNNING\n"
                    ));
                }
                out
            } else if joined.contains("module-tunnel-sink")
                && joined.contains(&format!("sink_name={sname1_c}"))
            {
                active_sinks_c.lock().unwrap().push((201, sname1_c.clone()));
                "201\n".to_string()
            } else if joined.contains("module-tunnel-sink")
                && joined.contains(&format!("sink_name={sname2_c}"))
            {
                active_sinks_c.lock().unwrap().push((202, sname2_c.clone()));
                "202\n".to_string()
            } else {
                String::new()
            };
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout,
                stderr: String::new(),
            })
        }));

        let backend = Arc::new(LinuxAudioBackend::with_runner(runner));
        let ctrl = Controller::new(
            Some(Config::default()),
            Some(State::default()),
            Some(backend),
            None,
            None,
            false,
        );
        ctrl.set_save_enabled(false);

        let res = ctrl.connect_multi(&[peer1, peer2], ConnectOptions::default());
        assert!(res.is_err());

        let unloaded_cmds = unloaded.lock().unwrap();
        assert!(unloaded_cmds.iter().any(|c| c.contains("201")));
        assert!(unloaded_cmds.iter().any(|c| c.contains("202")));
        drop(listener1);
        drop(listener2);
    }

    #[test]
    fn test_tunnel_cookie_path_omits_cookie_in_trusted_lan_and_validate_peer_enforces_pairing() {
        let runner = Arc::new(MockRunner::new(|args, _| {
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }));
        let backend = Arc::new(LinuxAudioBackend::with_runner(runner));
        let ctrl = Controller::new(
            Some(Config::default()),
            Some(State::default()),
            Some(backend),
            None,
            None,
            false,
        );
        ctrl.set_save_enabled(false);

        let lan_peer = Peer {
            id: "peer-lan".to_string(),
            name: "Living Room".to_string(),
            host: "192.168.1.40".to_string(),
            port: 4713,
            version: VERSION.to_string(),
            protocol: PROTOCOL_VERSION,
            security: "trusted-lan".to_string(),
            platform: "linux".to_string(),
            last_seen: now_secs(),
            source: "udp".to_string(),
            rtt_ms: None,
        };
        let psk_peer = Peer {
            id: "peer-psk".to_string(),
            name: "Studio".to_string(),
            security: "psk".to_string(),
            ..lan_peer.clone()
        };
        let paired_peer = Peer {
            id: "peer-paired".to_string(),
            name: "Office".to_string(),
            security: "paired".to_string(),
            ..lan_peer.clone()
        };

        let cfg_unpaired = ctrl.config.lock().unwrap().clone();
        // Unpaired client: trusted-lan has no cookie and passes validation
        assert!(ctrl.tunnel_cookie_path(&lan_peer, &cfg_unpaired).is_none());
        assert!(ctrl.validate_peer(&lan_peer, &cfg_unpaired).is_ok());

        // Unpaired client: psk and paired peers must be rejected with actionable error
        let err_psk = ctrl
            .validate_peer(&psk_peer, &cfg_unpaired)
            .unwrap_err()
            .to_string();
        assert_eq!(err_psk, "This device requires pairing. Pair with it first.");
        let err_paired = ctrl
            .validate_peer(&paired_peer, &cfg_unpaired)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err_paired,
            "This device requires pairing. Pair with it first."
        );
        assert!(ctrl.tunnel_cookie_path(&psk_peer, &cfg_unpaired).is_none());

        // Once paired via Pairing v2 + advertising SHT3: psk/paired peers pass validation.
        // Without SHT3 advertisement, paired peers MUST still be rejected (never fall back to PA-TCP).
        {
            let mut cfg = ctrl.config.lock().unwrap();
            cfg.sharing.security = "psk".to_string();
            cfg.sharing.psk_hash = "deadbeef".to_string();
        }
        ctrl.state.lock().unwrap().paired_peers.insert(
            "lan-group".to_string(),
            crate::state::PairedPeer {
                peer_id: "lan-group".to_string(),
                name: "lan-group".to_string(),
                shared_key_hex: "deadbeef".to_string(),
                cookie_hex: "cafebabe".to_string(),
                paired_at: 100.0,
            },
        );
        for target_id in ["peer-psk", "peer-paired"] {
            ctrl.record_trusted_peer(crate::pairing::TrustedPeer {
                device_id: target_id.to_string(),
                display_name: target_id.to_string(),
                ed25519_pub: [0x11u8; 32],
                pairwise_secret: [0x22u8; 32],
                fingerprint: "0102-0304-0506-0708".to_string(),
                paired_at: 100.0,
            });
        }
        let cfg_paired = ctrl.config.lock().unwrap().clone();
        // Trusted peer WITHOUT gst-srtp metadata must still be rejected with an actionable error.
        let err_no_sht3 = ctrl
            .validate_peer(&paired_peer, &cfg_paired)
            .unwrap_err()
            .to_string();
        assert!(
            err_no_sht3.contains("SRTP"),
            "expected SRTP error, got: {err_no_sht3}"
        );

        // Once the peer advertises gst-srtp (v3_port + caps), validation succeeds.
        for target_id in ["peer-psk", "peer-paired"] {
            ctrl.remember_peer_v3_meta(
                target_id,
                crate::discovery::BeaconV3Meta {
                    v3_port: Some(4714),
                    pair_port: Some(4715),
                    pub_fp: Some("0102-0304-0506-0708".to_string()),
                    caps: vec![
                        "gst-srtp".to_string(),
                        "opus".to_string(),
                        "pcm".to_string(),
                    ],
                },
            );
        }
        assert!(ctrl.validate_peer(&psk_peer, &cfg_paired).is_ok());
        assert!(ctrl.validate_peer(&paired_peer, &cfg_paired).is_ok());
        assert!(ctrl.tunnel_cookie_path(&psk_peer, &cfg_paired).is_some());
        assert!(ctrl.tunnel_cookie_path(&paired_peer, &cfg_paired).is_some());
        assert!(
            ctrl.tunnel_cookie_path(&lan_peer, &cfg_paired).is_none(),
            "trusted-lan peers must never receive pulse-cookie"
        );
    }

    #[test]
    fn test_config_audio_profile_maps_to_audio_profile() {
        use crate::controller::parse_audio_profile;
        use crate::transport::AudioProfile;

        assert_eq!(
            parse_audio_profile("opus-balanced"),
            AudioProfile::OpusBalanced
        );
        assert_eq!(
            parse_audio_profile("opus-low-latency"),
            AudioProfile::OpusLowLatency
        );
        assert_eq!(
            parse_audio_profile("opus-low-bandwidth"),
            AudioProfile::OpusLowBandwidth
        );
        assert_eq!(
            parse_audio_profile("pcm-lossless"),
            AudioProfile::PcmLossless
        );
        // Case-insensitive, whitespace-trimmed, and unknown/empty default to OpusBalanced.
        assert_eq!(
            parse_audio_profile("  OPUS-LOW-LATENCY "),
            AudioProfile::OpusLowLatency
        );
        assert_eq!(parse_audio_profile(""), AudioProfile::OpusBalanced);
        assert_eq!(
            parse_audio_profile("unknown-profile"),
            AudioProfile::OpusBalanced
        );
        assert_eq!(
            parse_audio_profile(&Config::default().audio.profile),
            AudioProfile::OpusBalanced
        );
    }

    #[cfg(feature = "gstreamer")]
    #[test]
    fn test_outbound_connect_uses_sht3_for_trusted_peer_and_never_falls_back_to_pa_tcp() {
        use std::net::TcpListener;

        use crate::discovery::BeaconV3Meta;
        use crate::pairing::TrustedPeer;
        use crate::transport::{CaptureEndpoint, PlaybackEndpoint};

        let tunnel_calls = Arc::new(Mutex::new(0usize));
        let tunnel_calls_c = Arc::clone(&tunnel_calls);

        let make_runner = move || {
            let tc = Arc::clone(&tunnel_calls_c);
            Arc::new(MockRunner::new(move |args, _| {
                let joined = args.join(" ");
                if joined.contains("module-tunnel-sink") {
                    *tc.lock().unwrap() += 1;
                }
                let stdout = if joined.contains("info") {
                    "Server Name: PulseAudio (on PipeWire 1.2.0)\nDefault Sink: alsa_output.pci\n"
                        .to_string()
                } else {
                    String::new()
                };
                Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout,
                    stderr: String::new(),
                })
            }))
        };

        let free_v3_port = {
            let sock = TcpListener::bind("127.0.0.1:0").unwrap();
            sock.local_addr().unwrap().port()
        };

        // Start a remote receiver Controller in "paired" mode on free_v3_port.
        let mut server_cfg = Config::default();
        server_cfg.device.id = "server-v3".to_string();
        server_cfg.sharing.security = "paired".to_string();
        server_cfg.sharing.v3_port = free_v3_port;
        server_cfg.sharing.rtp_port = 0;
        let server_ctrl = Controller::new(
            Some(server_cfg),
            Some(State::default()),
            Some(Arc::new(LinuxAudioBackend::with_runner(make_runner()))),
            None,
            None,
            false,
        );
        server_ctrl.set_save_enabled(false);
        server_ctrl.set_playback_factory(Arc::new(|_peer_id| {
            Ok(PlaybackEndpoint::TestAppSink(Arc::new(Mutex::new(
                Vec::new(),
            ))))
        }));

        let k_pair = [0x99u8; 32];
        server_ctrl.record_trusted_peer(TrustedPeer {
            device_id: "client-v3".to_string(),
            display_name: "Client Rig".to_string(),
            ed25519_pub: [0x33u8; 32],
            pairwise_secret: k_pair,
            fingerprint: "1234-5678-9ABC-DEF0".to_string(),
            paired_at: 100.0,
        });
        server_ctrl.start_listener(Some(false)).unwrap();
        let bound_v3_port = server_ctrl.sht3_manager.listener_addr().unwrap().port();

        // Client controller configured with pcm-lossless profile.
        let mut client_cfg = Config::default();
        client_cfg.device.id = "client-v3".to_string();
        client_cfg.audio.profile = "pcm-lossless".to_string();
        let client_ctrl = Controller::new(
            Some(client_cfg),
            Some(State::default()),
            Some(Arc::new(LinuxAudioBackend::with_runner(make_runner()))),
            None,
            None,
            false,
        );
        client_ctrl.set_save_enabled(false);
        client_ctrl.set_capture_factory(Arc::new(|| {
            Ok(CaptureEndpoint::TestSineWave {
                freq_hz: 440.0,
                netsim: None,
            })
        }));

        let server_peer = Peer {
            id: "server-v3".to_string(),
            name: "Studio Receiver".to_string(),
            host: "127.0.0.1".to_string(),
            port: 4713,
            version: VERSION.to_string(),
            protocol: PROTOCOL_VERSION,
            security: "paired".to_string(),
            platform: "linux".to_string(),
            last_seen: now_secs(),
            source: "udp".to_string(),
            rtt_ms: None,
        };

        // 1. Before trusting server-v3, connect() must fail and NEVER invoke module-tunnel-sink.
        let err = client_ctrl
            .connect(&server_peer, ConnectOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("requires pairing"));
        assert_eq!(*tunnel_calls.lock().unwrap(), 0);

        // 2. Trust server-v3 and record its gst-srtp BeaconV3Meta -> connect() uses gst-srtp!
        client_ctrl.record_trusted_peer(TrustedPeer {
            device_id: "server-v3".to_string(),
            display_name: "Studio Receiver".to_string(),
            ed25519_pub: [0x44u8; 32],
            pairwise_secret: k_pair,
            fingerprint: "FEDC-BA98-7654-3210".to_string(),
            paired_at: 100.0,
        });
        client_ctrl.remember_peer_v3_meta(
            "server-v3",
            BeaconV3Meta {
                v3_port: Some(bound_v3_port),
                pair_port: Some(4715),
                pub_fp: Some("FEDC-BA98-7654-3210".to_string()),
                caps: vec![
                    "gst-srtp".to_string(),
                    "opus".to_string(),
                    "pcm".to_string(),
                ],
            },
        );

        let conn_res = client_ctrl
            .connect(&server_peer, ConnectOptions::default())
            .expect("trusted gst-srtp connect should succeed");
        assert_eq!(conn_res["connected"], true);
        assert_eq!(conn_res["transport"], "gst-srtp");
        assert_eq!(conn_res["port"], bound_v3_port);
        assert_eq!(
            *tunnel_calls.lock().unwrap(),
            0,
            "gst-srtp connection must not load legacy PA module-tunnel-sink"
        );

        client_ctrl
            .disconnect(false, Some(false), false, Some(false), false, false)
            .unwrap();
        assert!(!client_ctrl.sht3_outbound_active());
        server_ctrl.stop_listener(Some(false)).unwrap();
    }

    #[cfg(feature = "gstreamer")]
    #[test]
    fn test_paired_sht3_keep_local_multiroom_volume_revoke_and_rollback() {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use std::time::{Duration, Instant};

        use crate::constants::MULTIROOM_SINK_NAME;
        use crate::discovery::BeaconV3Meta;
        use crate::pairing::TrustedPeer;
        use crate::transport::{CaptureEndpoint, PlaybackEndpoint};

        let make_server = |dev_id: &str| {
            let free_port = {
                let sock = TcpListener::bind("127.0.0.1:0").unwrap();
                sock.local_addr().unwrap().port()
            };
            let runner = Arc::new(MockRunner::new(|args, _| {
                let joined = args.join(" ");
                let stdout = if joined.contains("info") {
                    "Server Name: PulseAudio (on PipeWire 1.2.0)\nDefault Sink: alsa_output.pci\n"
                        .to_string()
                } else {
                    String::new()
                };
                Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout,
                    stderr: String::new(),
                })
            }));
            let mut cfg = Config::default();
            cfg.device.id = dev_id.to_string();
            cfg.sharing.security = "paired".to_string();
            cfg.sharing.v3_port = free_port;
            cfg.sharing.rtp_port = 0;
            let ctrl = Controller::new(
                Some(cfg),
                Some(State::default()),
                Some(Arc::new(LinuxAudioBackend::with_runner(runner))),
                None,
                None,
                false,
            );
            ctrl.set_save_enabled(false);
            ctrl.set_playback_factory(Arc::new(|_| {
                Ok(PlaybackEndpoint::TestAppSink(Arc::new(Mutex::new(
                    Vec::new(),
                ))))
            }));
            ctrl
        };

        let srv1 = make_server("srv-sht3-1");
        let srv2 = make_server("srv-sht3-2");
        let k1 = [0xA1u8; 32];
        let k2 = [0xB2u8; 32];
        srv1.record_trusted_peer(TrustedPeer {
            device_id: "cli-multi".to_string(),
            display_name: "Client".to_string(),
            ed25519_pub: [0x11u8; 32],
            pairwise_secret: k1,
            fingerprint: "1111-1111-1111-1111".to_string(),
            paired_at: 100.0,
        });
        srv2.record_trusted_peer(TrustedPeer {
            device_id: "cli-multi".to_string(),
            display_name: "Client".to_string(),
            ed25519_pub: [0x11u8; 32],
            pairwise_secret: k2,
            fingerprint: "1111-1111-1111-1111".to_string(),
            paired_at: 100.0,
        });
        srv1.start_listener(Some(false)).unwrap();
        srv2.start_listener(Some(false)).unwrap();
        let port1 = srv1.sht3_manager.listener_addr().unwrap().port();
        let port2 = srv2.sht3_manager.listener_addr().unwrap().port();

        let tunnel_calls = Arc::new(Mutex::new(0usize));
        let tunnel_calls_c = Arc::clone(&tunnel_calls);
        let unloaded = Arc::new(Mutex::new(Vec::<u32>::new()));
        let unloaded_c = Arc::clone(&unloaded);
        let combine_slaves = Arc::new(Mutex::new(Vec::<String>::new()));
        let combine_slaves_c = Arc::clone(&combine_slaves);
        let fail_combine = Arc::new(AtomicBool::new(false));
        let fail_combine_c = Arc::clone(&fail_combine);
        let active_sinks = Arc::new(Mutex::new(Vec::<(u32, String)>::new()));
        let active_sinks_c = Arc::clone(&active_sinks);
        let next_mod = Arc::new(AtomicU32::new(301));
        let next_mod_c = Arc::clone(&next_mod);

        let cli_runner = Arc::new(MockRunner::new(move |args, _| {
            let joined = args.join(" ");
            if joined.contains("module-tunnel-sink") {
                *tunnel_calls_c.lock().unwrap() += 1;
            }
            if joined.contains("module-combine-sink") {
                if fail_combine_c.load(Ordering::SeqCst) {
                    return Ok(CommandResult {
                        args: args.to_vec(),
                        returncode: 1,
                        stdout: String::new(),
                        stderr: "combine failed".to_string(),
                    });
                }
                if let Some(slaves) = args.iter().find_map(|a| a.strip_prefix("slaves=")) {
                    *combine_slaves_c.lock().unwrap() =
                        slaves.split(',').map(String::from).collect();
                }
                let id = next_mod_c.fetch_add(1, Ordering::SeqCst);
                active_sinks_c
                    .lock()
                    .unwrap()
                    .push((id, MULTIROOM_SINK_NAME.to_string()));
                return Ok(CommandResult {
                    args: args.to_vec(),
                    returncode: 0,
                    stdout: format!("{id}\n"),
                    stderr: String::new(),
                });
            }
            let stdout = if joined.contains("info") {
                "Server Name: PulseAudio (on PipeWire 1.2.0)\nDefault Sink: alsa_output.pci\n"
                    .to_string()
            } else if joined.contains("load-module module-null-sink") {
                let id = next_mod_c.fetch_add(1, Ordering::SeqCst);
                let sname = args
                    .iter()
                    .find_map(|a| a.strip_prefix("sink_name="))
                    .unwrap_or("soundhop_null")
                    .to_string();
                active_sinks_c.lock().unwrap().push((id, sname));
                format!("{id}\n")
            } else if joined.contains("unload-module") {
                if let Some(id) = args.last().and_then(|s| s.parse::<u32>().ok()) {
                    unloaded_c.lock().unwrap().push(id);
                    active_sinks_c.lock().unwrap().retain(|(mid, _)| *mid != id);
                }
                String::new()
            } else if joined.contains("list short sinks") {
                let mut out =
                    "1\talsa_output.pci\tPipeWire\ts16le 2ch 48000Hz\tRUNNING\n".to_string();
                for (id, sname) in active_sinks_c.lock().unwrap().iter() {
                    out.push_str(&format!(
                        "{id}\t{sname}\tmodule-null-sink\ts16le 2ch 48000Hz\tRUNNING\n"
                    ));
                }
                out
            } else {
                String::new()
            };
            Ok(CommandResult {
                args: args.to_vec(),
                returncode: 0,
                stdout,
                stderr: String::new(),
            })
        }));

        let mut cli_cfg = Config::default();
        cli_cfg.device.id = "cli-multi".to_string();
        cli_cfg.audio.profile = "pcm-lossless".to_string();
        let client_ctrl = Controller::new(
            Some(cli_cfg),
            Some(State::default()),
            Some(Arc::new(LinuxAudioBackend::with_runner(cli_runner))),
            None,
            None,
            false,
        );
        client_ctrl.set_save_enabled(false);
        client_ctrl.set_capture_creates_null_sink(true);
        client_ctrl.set_capture_factory(Arc::new(|| {
            Ok(CaptureEndpoint::TestSineWave {
                freq_hz: 440.0,
                netsim: None,
            })
        }));

        for (id, name, k, port) in [
            ("srv-sht3-1", "Room One", k1, port1),
            ("srv-sht3-2", "Room Two", k2, port2),
        ] {
            client_ctrl.record_trusted_peer(TrustedPeer {
                device_id: id.to_string(),
                display_name: name.to_string(),
                ed25519_pub: [0x33u8; 32],
                pairwise_secret: k,
                fingerprint: "2222-3333-4444-5555".to_string(),
                paired_at: 100.0,
            });
            client_ctrl.remember_peer_v3_meta(
                id,
                BeaconV3Meta {
                    v3_port: Some(port),
                    pair_port: Some(4715),
                    pub_fp: Some("2222-3333-4444-5555".to_string()),
                    caps: vec!["gst-srtp".to_string(), "pcm".to_string()],
                },
            );
        }

        let peer1 = Peer {
            id: "srv-sht3-1".to_string(),
            name: "Room One".to_string(),
            host: "127.0.0.1".to_string(),
            port: 4713,
            version: VERSION.to_string(),
            protocol: PROTOCOL_VERSION,
            security: "paired".to_string(),
            platform: "linux".to_string(),
            last_seen: now_secs(),
            source: "udp".to_string(),
            rtt_ms: None,
        };
        let peer2 = Peer {
            id: "srv-sht3-2".to_string(),
            name: "Room Two".to_string(),
            ..peer1.clone()
        };

        // 1. Single paired gst-srtp peer with keep_local: true connects via gst-srtp.
        let single_res = client_ctrl
            .connect(
                &peer1,
                ConnectOptions {
                    keep_local: true,
                    ..Default::default()
                },
            )
            .expect("paired gst-srtp keep_local connect should succeed");
        assert_eq!(single_res["connected"], true);
        assert_eq!(single_res["transport"], "gst-srtp");
        assert_eq!(single_res["keep_local"], true);
        assert_eq!(*tunnel_calls.lock().unwrap(), 0);
        assert!(client_ctrl.sht3_outbound_active());

        // 2. Multi-room with 2 paired gst-srtp peers + keep_local: true creates null sinks + combine sink.
        let multi_res = client_ctrl
            .connect_multi(
                &[peer1.clone(), peer2.clone()],
                ConnectOptions {
                    keep_local: true,
                    ..Default::default()
                },
            )
            .expect("multi-room paired gst-srtp connect should succeed");
        assert_eq!(multi_res["connected"], true);
        assert_eq!(multi_res["transport"], "gst-srtp");
        assert_eq!(multi_res["multiroom"], true);
        assert_eq!(multi_res["keep_local"], true);
        assert_eq!(*tunnel_calls.lock().unwrap(), 0);
        assert_eq!(client_ctrl.sht3_outbounds.lock().unwrap().len(), 2);
        let slaves = combine_slaves.lock().unwrap().clone();
        assert!(slaves.contains(&"alsa_output.pci".to_string()));
        assert!(slaves.contains(&Controller::sink_name_for(&peer1)));
        assert!(slaves.contains(&Controller::sink_name_for(&peer2)));

        // 3. Volume/mute broadcasts across all outbound handles.
        client_ctrl.set_volume(Some(55), Some(true), true);
        let vol_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let v1 = client_ctrl
                .sht3_outbounds
                .lock()
                .unwrap()
                .get("srv-sht3-1")
                .map(|h| {
                    let t = h.telemetry();
                    (t.remote_volume, t.remote_muted)
                });
            let v2 = client_ctrl
                .sht3_outbounds
                .lock()
                .unwrap()
                .get("srv-sht3-2")
                .map(|h| {
                    let t = h.telemetry();
                    (t.remote_volume, t.remote_muted)
                });
            if v1 == Some((55, true)) && v2 == Some((55, true)) {
                break;
            }
            assert!(
                Instant::now() < vol_deadline,
                "timed out waiting for multiroom volume/mute broadcast: v1={v1:?} v2={v2:?}"
            );
            std::thread::sleep(Duration::from_millis(15));
        }

        // 4. revoke_trusted_peer removes & stops the matching peer in sht3_outbounds.
        let revoke = client_ctrl.revoke_trusted_peer("srv-sht3-2").unwrap();
        assert_eq!(revoke["revoked"], true);
        assert_eq!(revoke["disconnected"], true);
        assert_eq!(client_ctrl.sht3_outbounds.lock().unwrap().len(), 1);
        assert!(!client_ctrl.is_sht3_peer_active("srv-sht3-2"));
        assert!(client_ctrl.is_sht3_peer_active("srv-sht3-1"));

        // 5. Rollback when module-combine-sink fails must stop sht3_outbounds & unload null-sinks.
        client_ctrl
            .disconnect(false, Some(false), false, Some(false), false, false)
            .unwrap();
        client_ctrl.record_trusted_peer(TrustedPeer {
            device_id: "srv-sht3-2".to_string(),
            display_name: "Room Two".to_string(),
            ed25519_pub: [0x33u8; 32],
            pairwise_secret: k2,
            fingerprint: "2222-3333-4444-5555".to_string(),
            paired_at: 100.0,
        });
        unloaded.lock().unwrap().clear();
        fail_combine.store(true, Ordering::SeqCst);
        let rollback_err = client_ctrl.connect_multi(&[peer1, peer2], ConnectOptions::default());
        assert!(rollback_err.is_err());
        assert!(client_ctrl.sht3_outbounds.lock().unwrap().is_empty());
        assert!(!client_ctrl.sht3_outbound_active());
        assert!(!client_ctrl.has_dead_sht3_session());
        assert_eq!(unloaded.lock().unwrap().len(), 2);

        srv1.stop_listener(Some(false)).unwrap();
        srv2.stop_listener(Some(false)).unwrap();
    }
}

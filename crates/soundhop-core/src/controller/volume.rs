//! Volume management, remote volume synchronization, and status volume telemetry.

use std::collections::HashSet;

use crate::state::State;
use crate::telemetry::AudioLevelSnapshot;
use crate::util::{lock_or_recover, now_secs};

use super::Controller;

impl Controller {
    fn is_pure_srtp_null_sink(&self, st: &State) -> bool {
        st.is_connected()
            && st.connected_peer != "web-broadcast"
            && st.combine_module == 0
            && st.connected_module > 0
            && st.connected_sink.starts_with(crate::constants::SINK_PREFIX)
            && self.sht3_outbound_active()
    }

    fn effective_srtp_volume(st: &State) -> (u32, bool) {
        let vol = if st.last_synced_volume >= 0 {
            st.last_synced_volume as u32
        } else {
            100
        };
        (vol, st.last_synced_mute)
    }

    fn cookie_path_for_peer_id(&self, peer_id: &str) -> Option<std::path::PathBuf> {
        let cfg = lock_or_recover(&self.config).clone();
        let peer_security = lock_or_recover(&self.state)
            .known_peers
            .get(peer_id)
            .map(|p| p.security.clone());
        match peer_security {
            Some(sec) => self.cookie_path_for_security(&sec, false, &cfg),
            None => self.cookie_path_for_security("", true, &cfg),
        }
    }

    fn broadcast_remote_volume(&self, st: &State, vol: u32, mute: bool) {
        let sht3_peer_ids: HashSet<String> = {
            let guard = lock_or_recover(&self.sht3_outbounds);
            for handle in guard.values() {
                if handle.is_running() {
                    let _ = handle.set_volume(vol.min(150) as u8);
                    let _ = handle.set_mute(mute);
                }
            }
            guard.keys().cloned().collect()
        };
        if !st.multiroom_peers.is_empty() {
            for sess in &st.multiroom_peers {
                if !sht3_peer_ids.contains(&sess.peer_id) {
                    let cookie = self.cookie_path_for_peer_id(&sess.peer_id);
                    self.backend.remote_set_volume(
                        &sess.host,
                        sess.port,
                        vol,
                        Some(mute),
                        cookie.as_deref(),
                    );
                }
            }
        } else if !sht3_peer_ids.contains(&st.connected_peer) {
            let cookie = self.cookie_path_for_peer_id(&st.connected_peer);
            self.backend.remote_set_volume(
                &st.connected_host,
                st.connected_port,
                vol,
                Some(mute),
                cookie.as_deref(),
            );
        }
    }
    pub(super) fn status_volume_json(
        &self,
        st: &State,
        backend_available: bool,
        default_sink: &str,
    ) -> serde_json::Value {
        if !backend_available {
            return serde_json::Value::Null;
        }
        let active_sink = if !st.connected_sink.is_empty() {
            st.connected_sink.clone()
        } else {
            default_sink.to_string()
        };
        let (lvl, mute) = if self.is_pure_srtp_null_sink(st) {
            Self::effective_srtp_volume(st)
        } else {
            (
                self.backend.get_sink_volume(&active_sink),
                self.backend.get_sink_mute(&active_sink),
            )
        };
        // Update synthetic audio level meter only if parec telemetry has not written live PCM levels recently
        let now = now_secs();
        let existing_audio = self.telemetry.snapshot().audio;
        if now - existing_audio.updated_at > 1.5 {
            let any_stream = !self.backend.sink_inputs().unwrap_or_default().is_empty();
            let norm = if mute || !any_stream {
                0.0
            } else {
                (lvl as f32 / 100.0).clamp(0.0, 1.0) * 0.75
            };
            self.telemetry.set_audio_levels(AudioLevelSnapshot {
                peak_left: norm,
                peak_right: norm * 0.96,
                rms_left: norm * 0.7,
                rms_right: norm * 0.68,
                dbfs: if norm > 0.001 {
                    20.0 * norm.log10()
                } else {
                    -60.0
                },
                active: any_stream && !mute,
                updated_at: now,
            });
        }
        serde_json::json!({
            "level": lvl,
            "mute": mute,
            "sink": active_sink,
        })
    }

    pub fn get_volume(&self) -> serde_json::Value {
        let st = lock_or_recover(&self.state).clone();
        let sink = if !st.connected_sink.is_empty() {
            st.connected_sink.clone()
        } else {
            self.backend.default_sink().unwrap_or_default()
        };
        let (vol, mute) = if self.is_pure_srtp_null_sink(&st) {
            Self::effective_srtp_volume(&st)
        } else {
            (
                self.backend.get_sink_volume(&sink),
                self.backend.get_sink_mute(&sink),
            )
        };
        serde_json::json!({
            "volume": vol,
            "mute": mute,
            "sink": sink,
            "connected": st.is_connected(),
        })
    }

    pub fn set_volume(
        &self,
        volume: Option<u32>,
        mute: Option<bool>,
        sync_remote: bool,
    ) -> serde_json::Value {
        let st = lock_or_recover(&self.state).clone();
        let sink = if !st.connected_sink.is_empty() {
            st.connected_sink.clone()
        } else {
            self.backend.default_sink().unwrap_or_default()
        };
        if self.is_pure_srtp_null_sink(&st) {
            let (prev_vol, prev_mute) = Self::effective_srtp_volume(&st);
            let cur_vol = volume.unwrap_or(prev_vol);
            let cur_mute = mute.unwrap_or(prev_mute);
            if sync_remote && !st.connected_host.is_empty() {
                self.broadcast_remote_volume(&st, cur_vol, cur_mute);
            }
            let mut guard = lock_or_recover(&self.state);
            guard.last_synced_volume = cur_vol as i32;
            guard.last_synced_mute = cur_mute;
            drop(guard);
            return self.get_volume();
        }
        if let Some(v) = volume {
            self.backend.set_sink_volume(&sink, v);
        }
        if let Some(m) = mute {
            self.backend.set_sink_mute(&sink, m);
        }
        if st.combine_module > 0 {
            let srtp_ids: HashSet<String> = lock_or_recover(&self.sht3_outbounds)
                .keys()
                .cloned()
                .collect();
            for sess in &st.multiroom_peers {
                if srtp_ids.contains(&sess.peer_id) && sess.module_id > 0 {
                    self.backend.set_sink_volume(&sess.sink_name, 100);
                    self.backend.set_sink_mute(&sess.sink_name, false);
                }
            }
        }
        if sync_remote && st.is_connected() && !st.connected_host.is_empty() {
            let cur_vol = volume.unwrap_or_else(|| self.backend.get_sink_volume(&sink));
            let cur_mute = mute.unwrap_or_else(|| self.backend.get_sink_mute(&sink));
            self.broadcast_remote_volume(&st, cur_vol, cur_mute);
            let mut guard = lock_or_recover(&self.state);
            guard.last_synced_volume = cur_vol as i32;
            guard.last_synced_mute = cur_mute;
        }
        self.get_volume()
    }

    pub fn sync_remote_volume(&self) -> bool {
        let st = lock_or_recover(&self.state).clone();
        if !st.is_connected() || st.connected_host.is_empty() {
            return false;
        }
        let sink = if !st.connected_sink.is_empty() {
            st.connected_sink.clone()
        } else {
            self.backend.default_sink().unwrap_or_default()
        };
        let vol = self.backend.get_sink_volume(&sink);
        let mute = self.backend.get_sink_mute(&sink);
        if self.is_pure_srtp_null_sink(&st) {
            if vol == 100 && !mute {
                return false;
            }
            self.broadcast_remote_volume(&st, vol, mute);
            self.backend.set_sink_volume(&sink, 100);
            self.backend.set_sink_mute(&sink, false);
            let mut guard = lock_or_recover(&self.state);
            guard.last_synced_volume = vol as i32;
            guard.last_synced_mute = mute;
            return true;
        }
        if vol as i32 == st.last_synced_volume && mute == st.last_synced_mute {
            return false;
        }
        self.broadcast_remote_volume(&st, vol, mute);
        let mut guard = lock_or_recover(&self.state);
        guard.last_synced_volume = vol as i32;
        guard.last_synced_mute = mute;
        true
    }
}

#[cfg(all(test, feature = "gstreamer"))]
mod tests {
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::backend::linux::LinuxAudioBackend;
    use crate::config::Config;
    use crate::constants::{PROTOCOL_VERSION, VERSION};
    use crate::controller::{ConnectOptions, Controller};
    use crate::discovery::{BeaconV3Meta, Peer};
    use crate::pairing::TrustedPeer;
    use crate::state::State;
    use crate::transport::{CaptureEndpoint, PlaybackEndpoint};
    use crate::util::{now_secs, CommandResult, MockRunner};

    #[test]
    fn test_linux_srtp_set_volume_does_not_double_attenuate_local_null_sink() {
        let srv_runner = Arc::new(MockRunner::new(|args, _| {
            let stdout = if args.join(" ").contains("info") {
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
        let free_port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut srv_cfg = Config::default();
        srv_cfg.device.id = "srv-vol".to_string();
        srv_cfg.sharing.security = "paired".to_string();
        srv_cfg.sharing.v3_port = free_port;
        srv_cfg.sharing.rtp_port = 0;
        let srv = Controller::new(
            Some(srv_cfg),
            Some(State::default()),
            Some(Arc::new(LinuxAudioBackend::with_runner(srv_runner))),
            None,
            None,
            false,
        );
        srv.set_save_enabled(false);
        srv.set_playback_factory(Arc::new(|_| {
            Ok(PlaybackEndpoint::TestAppSink(Arc::new(Mutex::new(
                Vec::new(),
            ))))
        }));
        let k = [0x44u8; 32];
        srv.record_trusted_peer(TrustedPeer {
            device_id: "cli-vol".to_string(),
            display_name: "Client".to_string(),
            ed25519_pub: [0x11u8; 32],
            pairwise_secret: k,
            fingerprint: "1111-1111-1111-1111".to_string(),
            paired_at: 100.0,
        });
        srv.start_listener(Some(false)).unwrap();
        let bound_port = srv.sht3_manager.listener_addr().unwrap().port();

        let vol_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
        let vol_cmds_c = Arc::clone(&vol_cmds);
        let cli_runner = Arc::new(MockRunner::new(move |args, _| {
            let joined = args.join(" ");
            if joined.contains("set-sink-volume") || joined.contains("set-sink-mute") {
                vol_cmds_c.lock().unwrap().push(joined.clone());
            }
            let stdout = if joined.contains("info") {
                "Server Name: PulseAudio (on PipeWire 1.2.0)\nDefault Sink: alsa_output.pci\n"
                    .to_string()
            } else if joined.contains("load-module module-null-sink") {
                "301\n".to_string()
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
        cli_cfg.device.id = "cli-vol".to_string();
        cli_cfg.audio.profile = "pcm-lossless".to_string();
        let cli = Controller::new(
            Some(cli_cfg),
            Some(State::default()),
            Some(Arc::new(LinuxAudioBackend::with_runner(cli_runner))),
            None,
            None,
            false,
        );
        cli.set_save_enabled(false);
        cli.set_capture_creates_null_sink(true);
        cli.set_capture_factory(Arc::new(|| {
            Ok(CaptureEndpoint::TestSineWave {
                freq_hz: 440.0,
                netsim: None,
            })
        }));
        cli.record_trusted_peer(TrustedPeer {
            device_id: "srv-vol".to_string(),
            display_name: "Vol Peer".to_string(),
            ed25519_pub: [0x22u8; 32],
            pairwise_secret: k,
            fingerprint: "2222-2222-2222-2222".to_string(),
            paired_at: 100.0,
        });
        cli.remember_peer_v3_meta(
            "srv-vol",
            BeaconV3Meta {
                v3_port: Some(bound_port),
                pair_port: Some(4715),
                pub_fp: Some("2222-2222-2222-2222".to_string()),
                caps: vec!["gst-srtp".to_string(), "pcm".to_string()],
            },
        );
        let peer = Peer {
            id: "srv-vol".to_string(),
            name: "Vol Peer".to_string(),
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
        cli.connect(&peer, ConnectOptions::default()).unwrap();

        // Capture null-sink should have been pinned to 100% / unmuted at connect time.
        let init_cmds = vol_cmds.lock().unwrap().clone();
        assert!(init_cmds
            .iter()
            .any(|c| c.contains("set-sink-volume") && c.contains("100%")));
        assert!(init_cmds
            .iter()
            .any(|c| c.contains("set-sink-mute") && c.contains(" 0")));

        vol_cmds.lock().unwrap().clear();
        let res = cli.set_volume(Some(60), Some(true), true);
        assert_eq!(res["volume"], 60);
        assert_eq!(res["mute"], true);
        assert!(
            vol_cmds.lock().unwrap().is_empty(),
            "SRTP set_volume must not attenuate local capture null-sink: {:?}",
            *vol_cmds.lock().unwrap()
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let remote = cli.sht3_outbounds.lock().unwrap().get("srv-vol").map(|h| {
                let t = h.telemetry();
                (t.remote_volume, t.remote_muted)
            });
            if remote == Some((60, true)) {
                break;
            }
            assert!(Instant::now() < deadline, "remote volume did not sync");
            std::thread::sleep(Duration::from_millis(15));
        }

        cli.disconnect(false, Some(false), false, Some(false), false, false)
            .unwrap();
        srv.stop_listener(Some(false)).unwrap();
    }
}

//! Managed `scrcpy` Android audio capture session lifecycle.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::backend::AudioBackend;
use crate::constants::{
    DEFAULT_AUDIO_BIT_RATE, DEFAULT_AUDIO_BUFFER_MS, DEFAULT_AUDIO_CODEC,
};
use crate::util::now_secs;

use super::{AndroidError, AndroidManager};

struct CaptureInner {
    child: Option<Child>,
    serial: String,
    device_name: String,
    codec: String,
    source: String,
    as_mic: bool,
    paused_for_bluetooth: bool,
    paused_reason: String,
    bluetooth_device: String,
    bluetooth_profile: String,
    virtual_sink_module: u32,
    virtual_source_module: u32,
    previous_default_source: String,
    started_at: f64,
    log_lines: VecDeque<String>,
    last_error: String,
}

pub struct AndroidCaptureSession {
    pub manager: Arc<AndroidManager>,
    backend: Arc<dyn AudioBackend>,
    inner: Arc<Mutex<CaptureInner>>,
    op_lock: Mutex<()>,
}

impl Drop for AndroidCaptureSession {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl AndroidCaptureSession {
    pub fn new(manager: Arc<AndroidManager>, backend: Arc<dyn AudioBackend>) -> Self {
        Self {
            manager,
            backend,
            inner: Arc::new(Mutex::new(CaptureInner {
                child: None,
                serial: String::new(),
                device_name: String::new(),
                codec: String::new(),
                source: String::new(),
                as_mic: false,
                paused_for_bluetooth: false,
                paused_reason: String::new(),
                bluetooth_device: String::new(),
                bluetooth_profile: String::new(),
                virtual_sink_module: 0,
                virtual_source_module: 0,
                previous_default_source: String::new(),
                started_at: 0.0,
                log_lines: VecDeque::new(),
                last_error: String::new(),
            })),
            op_lock: Mutex::new(()),
        }
    }

    fn take_exited_cleanup(guard: &mut CaptureInner) -> Option<(u32, u32, String)> {
        guard.child = None;
        let src_mod = std::mem::take(&mut guard.virtual_source_module);
        let sink_mod = std::mem::take(&mut guard.virtual_sink_module);
        let prev_src = std::mem::take(&mut guard.previous_default_source);
        guard.as_mic = false;
        if src_mod > 0 || sink_mod > 0 || !prev_src.is_empty() {
            Some((src_mod, sink_mod, prev_src))
        } else {
            None
        }
    }

    fn cleanup_virtual_mic(&self, virt_src_mod: u32, virt_sink_mod: u32, prev_source: &str) {
        if virt_src_mod > 0 {
            let _ = self.backend.unload_module(virt_src_mod, true);
        }
        if virt_sink_mod > 0 {
            let _ = self.backend.unload_module(virt_sink_mod, true);
        }
        if !prev_source.is_empty() {
            let _ = self.backend.set_default_source(prev_source);
        }
    }

    pub fn is_active(&self) -> bool {
        let cleanup = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut child) = guard.child {
                if let Ok(None) = child.try_wait() {
                    return true;
                }
            }
            Self::take_exited_cleanup(&mut guard)
        };
        if let Some((src_mod, sink_mod, prev_src)) = cleanup {
            self.cleanup_virtual_mic(src_mod, sink_mod, &prev_src);
        }
        false
    }

    pub fn is_paused_for_bluetooth(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.paused_for_bluetooth
    }

    pub fn set_paused_for_bluetooth(
        &self,
        serial: &str,
        device_name: &str,
        codec: &str,
        source: &str,
        bt_device: &str,
        bt_profile: &str,
    ) -> serde_json::Value {
        let _op_guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let cleanup = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut child) = guard.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let cleanup = Self::take_exited_cleanup(&mut guard);
            guard.serial = serial.to_string();
            guard.device_name = if device_name.is_empty() {
                serial.to_string()
            } else {
                device_name.to_string()
            };
            guard.codec = codec.to_string();
            guard.source = source.to_string();
            guard.paused_for_bluetooth = true;
            guard.paused_reason = "bluetooth".to_string();
            guard.bluetooth_device = bt_device.to_string();
            guard.bluetooth_profile = bt_profile.to_string();
            guard.started_at = 0.0;
            cleanup
        };
        if let Some((src_mod, sink_mod, prev_src)) = cleanup {
            self.cleanup_virtual_mic(src_mod, sink_mod, &prev_src);
        }
        self.status()
    }

    pub fn update_bluetooth_device(&self, bt_device: &str, bt_profile: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.bluetooth_device = bt_device.to_string();
        guard.bluetooth_profile = bt_profile.to_string();
    }

    pub fn clear_bluetooth_pause(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.paused_for_bluetooth = false;
        guard.paused_reason.clear();
        guard.bluetooth_device.clear();
        guard.bluetooth_profile.clear();
    }

    pub fn status(&self) -> serde_json::Value {
        let (val, cleanup) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut active = false;
            let mut pid = 0u32;
            if let Some(ref mut child) = guard.child {
                if let Ok(None) = child.try_wait() {
                    active = true;
                    pid = child.id();
                }
            }
            let paused_bt = !active && guard.paused_for_bluetooth;
            let cleanup = if !active {
                Self::take_exited_cleanup(&mut guard)
            } else {
                None
            };
            let elapsed = if active {
                (now_secs() - guard.started_at).max(0.0)
            } else {
                0.0
            };
            let recent_logs: Vec<String> = guard
                .log_lines
                .iter()
                .rev()
                .take(20)
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let val = serde_json::json!({
                "active": active,
                "paused_for_bluetooth": paused_bt,
                "paused_reason": if paused_bt { &guard.paused_reason } else { "" },
                "bluetooth_device": if paused_bt || active { &guard.bluetooth_device } else { "" },
                "bluetooth_profile": if paused_bt || active { &guard.bluetooth_profile } else { "" },
                "serial": if active || paused_bt { &guard.serial } else { "" },
                "device_name": if active || paused_bt { &guard.device_name } else { "" },
                "codec": if active || paused_bt { &guard.codec } else { "" },
                "source": if active || paused_bt { &guard.source } else { "" },
                "as_mic": if active { guard.as_mic } else { false },
                "virtual_source": if active && guard.as_mic { "soundhop_android_mic" } else { "" },
                "pid": pid,
                "started_at": if active { guard.started_at } else { 0.0 },
                "uptime_s": elapsed,
                "last_error": guard.last_error,
                "recent_logs": recent_logs,
            });
            (val, cleanup)
        };
        if let Some((src_mod, sink_mod, prev_src)) = cleanup {
            self.cleanup_virtual_mic(src_mod, sink_mod, &prev_src);
        }
        val
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &self,
        serial: &str,
        device_name: &str,
        codec: Option<&str>,
        source: Option<&str>,
        as_mic: bool,
        buffer_ms: Option<u32>,
        bit_rate: Option<u32>,
        duplicate: bool,
    ) -> Result<serde_json::Value, AndroidError> {
        let _op_guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_active() {
            return Err(AndroidError::Message(
                "Audio capture is already active. Stop the current capture before starting another."
                    .to_string(),
            ));
        }
        #[cfg(not(target_os = "linux"))]
        if as_mic {
            return Err(AndroidError::Message(
                "Using your phone as a virtual microphone (--as-mic) is only supported on Linux (PipeWire/PulseAudio)."
                    .to_string(),
            ));
        }

        let effective_codec = codec.unwrap_or(DEFAULT_AUDIO_CODEC);
        let effective_source = if as_mic {
            "mic"
        } else {
            source.unwrap_or("output")
        };

        let args = self.manager.build_capture_args(
            serial,
            effective_codec,
            Some(effective_source),
            buffer_ms.or(Some(DEFAULT_AUDIO_BUFFER_MS)),
            bit_rate.or(Some(DEFAULT_AUDIO_BIT_RATE)),
            duplicate,
        )?;

        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut virt_sink_mod = 0;
        let mut virt_src_mod = 0;
        let mut prev_source = String::new();

        if as_mic {
            let sink_name = "soundhop_android_mic_sink";
            let source_name = "soundhop_android_mic";
            virt_sink_mod = self
                .backend
                .load_module(
                    "module-null-sink",
                    &[
                        format!("sink_name={sink_name}"),
                        "sink_properties=device.description=SoundHop-Android-Mic-Sink".to_string(),
                    ],
                )
                .map_err(|e| {
                    AndroidError::Message(format!("Failed to create virtual mic sink: {e}"))
                })?;
            virt_src_mod = match self.backend.load_module(
                "module-remap-source",
                &[
                    format!("source_name={source_name}"),
                    format!("master={sink_name}.monitor"),
                    "source_properties=device.description=Android-Microphone".to_string(),
                ],
            ) {
                Ok(rid) => rid,
                Err(e) => {
                    self.cleanup_virtual_mic(0, virt_sink_mod, "");
                    return Err(AndroidError::Message(format!(
                        "Failed to create virtual mic source: {e}"
                    )));
                }
            };
            prev_source = self.backend.default_source().unwrap_or_default();
            let _ = self.backend.set_default_source(source_name);
            cmd.env("SDL_AUDIODRIVER", "pulseaudio")
                .env("PULSE_SINK", sink_name)
                .env("PIPEWIRE_NODE", sink_name);
        }

        crate::util::close_fds_pre_exec(&mut cmd);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.cleanup_virtual_mic(virt_src_mod, virt_sink_mod, &prev_source);
                return Err(AndroidError::Message(format!(
                    "Failed to start scrcpy: {e}"
                )));
            }
        };

        let stdout_opt = child.stdout.take();
        let stderr_opt = child.stderr.take();

        let prior_cleanup = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let prior = Self::take_exited_cleanup(&mut g);
            g.child = Some(child);
            g.serial = serial.to_string();
            g.device_name = if device_name.is_empty() {
                serial.to_string()
            } else {
                device_name.to_string()
            };
            g.codec = effective_codec.to_string();
            g.source = effective_source.to_string();
            g.as_mic = as_mic;
            g.paused_for_bluetooth = false;
            g.paused_reason.clear();
            g.bluetooth_device.clear();
            g.bluetooth_profile.clear();
            g.virtual_sink_module = virt_sink_mod;
            g.virtual_source_module = virt_src_mod;
            g.previous_default_source = prev_source;
            g.started_at = now_secs();
            g.log_lines.clear();
            g.last_error.clear();
            prior
        };
        if let Some((old_src, old_sink, old_prev)) = prior_cleanup {
            let restore = if as_mic { "" } else { old_prev.as_str() };
            self.cleanup_virtual_mic(old_src, old_sink, restore);
        }

        if let Some(stdout) = stdout_opt {
            let inner_clone = Arc::clone(&self.inner);
            thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    let mut g = inner_clone.lock().unwrap_or_else(|e| e.into_inner());
                    if g.log_lines.len() >= 200 {
                        g.log_lines.pop_front();
                    }
                    g.log_lines.push_back(line);
                }
            });
        }
        let stderr_handle = stderr_opt.map(|stderr| {
            let inner_clone = Arc::clone(&self.inner);
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    let mut g = inner_clone.lock().unwrap_or_else(|e| e.into_inner());
                    if !line.trim().is_empty() {
                        g.last_error = line.clone();
                    }
                    if g.log_lines.len() >= 200 {
                        g.log_lines.pop_front();
                    }
                    g.log_lines.push_back(line);
                }
            })
        });

        // Brief startup liveness check so immediate scrcpy failures (e.g. invalid flags
        // or device errors) surface as an error instead of a false-positive "active" toast.
        let mut failed_status = None;
        for _ in 0..8 {
            thread::sleep(Duration::from_millis(25));
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut child) = g.child {
                match child.try_wait() {
                    Ok(Some(status)) if !status.success() => {
                        failed_status = Some(status);
                        break;
                    }
                    Ok(Some(_)) => break,
                    Ok(None) => {}
                    Err(_) => break,
                }
            } else {
                break;
            }
        }

        if let Some(status) = failed_status {
            if let Some(ref h) = stderr_handle {
                for _ in 0..10 {
                    if h.is_finished() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
            let (cleanup, detail) = {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let cleanup = Self::take_exited_cleanup(&mut g);
                let detail = if !g.last_error.trim().is_empty() {
                    g.last_error.clone()
                } else {
                    format!("scrcpy exited immediately with {status}")
                };
                (cleanup, detail)
            };
            if let Some((src_mod, sink_mod, prev_src)) = cleanup {
                self.cleanup_virtual_mic(src_mod, sink_mod, &prev_src);
            }
            return Err(AndroidError::Message(detail));
        }

        Ok(self.status())
    }

    pub fn stop(&self) -> serde_json::Value {
        let _op_guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let cleanup = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut child) = guard.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            guard.paused_for_bluetooth = false;
            guard.paused_reason.clear();
            guard.bluetooth_device.clear();
            guard.bluetooth_profile.clear();
            Self::take_exited_cleanup(&mut guard)
        };
        if let Some((src_mod, sink_mod, prev_src)) = cleanup {
            self.cleanup_virtual_mic(src_mod, sink_mod, &prev_src);
        }
        self.status()
    }
}


//! Android audio capture integration using `scrcpy` and `adb`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tar::Archive;
use thiserror::Error;

use crate::constants::{
    ADB_MDNS_TCP_SERVICE_TYPE, ADB_MDNS_TLS_CONNECT_SERVICE_TYPE, DEFAULT_SCRCPY_VERSION,
    SCRCPY_V3_1_SHA256_LINUX_AARCH64, SCRCPY_V3_1_SHA256_LINUX_X86_64, SCRCPY_V3_1_SHA256_WIN64,
    SUPPORTED_AUDIO_CODECS, SUPPORTED_AUDIO_SOURCES,
};
use crate::util::{
    data_dir, home_dir, is_executable, lock_or_recover, which_binary, CommandResult, ProcessRunner,
    SystemRunner,
};


mod bluetooth;
mod capture;
mod mdns;
#[cfg(test)]
mod tests;

pub use bluetooth::{
    is_bluetooth_affected_source, parse_dumpsys_audio_bluetooth, BluetoothAudioState,
};
pub use capture::AndroidCaptureSession;
pub use mdns::{
    parse_adb_mdns_service_info, parse_adb_mdns_services_output, AdbMdnsBrowser,
};

#[derive(Debug, Error)]
pub enum AndroidError {
    #[error("{0}")]
    Message(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub model: String,
    pub product: String,
    pub device: String,
    pub transport_id: String,
    pub is_wifi: bool,
    pub ip: String,
    pub port: u16,
    pub android_version: String,
    pub sdk_version: u32,
    pub manufacturer: String,
}

impl AdbDevice {
    pub fn is_ready(&self) -> bool {
        self.state == "device"
    }

    pub fn display_name(&self) -> String {
        let mut parts = Vec::new();
        if !self.manufacturer.is_empty() {
            parts.push(self.manufacturer.as_str());
        }
        if !self.model.is_empty() && self.model != self.manufacturer {
            parts.push(self.model.as_str());
        }
        if parts.is_empty() {
            self.serial.clone()
        } else {
            parts.join(" ")
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AudioEncoderInfo {
    pub codecs: BTreeMap<String, Vec<String>>,
    pub raw_output: String,
}

impl AudioEncoderInfo {
    pub fn available_codecs(&self) -> Vec<String> {
        SUPPORTED_AUDIO_CODECS
            .iter()
            .filter(|&&c| self.codecs.contains_key(c) || c == "raw")
            .map(|&c| c.to_string())
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolStatus {
    pub scrcpy_path: Option<PathBuf>,
    pub scrcpy_version: String,
    pub adb_path: Option<PathBuf>,
    pub adb_version: String,
    pub is_managed: bool,
}

impl ToolStatus {
    pub fn adb_ready(&self) -> bool {
        self.adb_path.is_some()
    }

    pub fn scrcpy_ready(&self) -> bool {
        self.scrcpy_path.is_some() && self.adb_path.is_some()
    }

    pub fn ready(&self) -> bool {
        self.scrcpy_ready()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredAdbDevice {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub service_type: String,
    pub tls: bool,
}

impl DiscoveredAdbDevice {
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WifiSwitchOutcome {
    pub usb_serial: String,
    pub wifi_serial: String,
    pub ip: String,
    pub port: u16,
    pub model: String,
    pub manufacturer: String,
}

/// Resolve the required SHA-256 checksum for a `scrcpy` download.
///
/// Fails closed if no pinned checksum exists for the requested OS/architecture/version
/// and no explicit `expected_sha256` was supplied by the caller.
pub fn resolve_scrcpy_sha256<'a>(
    target_os: &str,
    target_arch: &str,
    version: &str,
    expected_sha256: Option<&'a str>,
) -> Result<&'a str, AndroidError> {
    if let Some(explicit) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(explicit);
    }
    if version == DEFAULT_SCRCPY_VERSION {
        if target_os == "windows" {
            return Ok(SCRCPY_V3_1_SHA256_WIN64);
        }
        if target_os == "linux" && target_arch == "x86_64" {
            return Ok(SCRCPY_V3_1_SHA256_LINUX_X86_64);
        }
        if target_os == "linux" && target_arch == "aarch64" {
            if let Some(pinned) = SCRCPY_V3_1_SHA256_LINUX_AARCH64 {
                return Ok(pinned);
            }
            return Err(AndroidError::Message(format!(
                "Refusing unverified scrcpy v{version} download on linux/aarch64: no pinned SHA-256 checksum exists (upstream scrcpy v{version} does not publish a verified Linux aarch64 tarball). Install system `scrcpy` via your package manager, configure `android.scrcpy_path`, or provide an explicit verified SHA-256 checksum."
            )));
        }
    }
    Err(AndroidError::Message(format!(
        "Refusing unverified scrcpy v{version} download on {target_os}/{target_arch}: no pinned SHA-256 checksum exists. Install system `scrcpy`, configure `android.scrcpy_path`, or supply an explicit verified SHA-256 checksum."
    )))
}

pub fn verify_scrcpy_sha256(actual_hex: &str, expected_hex: &str) -> Result<(), AndroidError> {
    let actual_lower = actual_hex.trim().to_ascii_lowercase();
    let expected_lower = expected_hex.trim().to_ascii_lowercase();
    if expected_lower.is_empty()
        || !crate::security::constant_time_eq(actual_lower.as_bytes(), expected_lower.as_bytes())
    {
        return Err(AndroidError::Message(format!(
            "SHA-256 checksum mismatch: expected {expected_hex}, got {actual_hex}"
        )));
    }
    Ok(())
}

pub struct AndroidManager {
    pub custom_scrcpy: String,
    pub custom_adb: String,
    runner: Arc<dyn ProcessRunner>,
    reverse_tunnels: Mutex<BTreeSet<(String, u16)>>,
}

impl AndroidManager {
    pub fn new(scrcpy_path: &str, adb_path: &str) -> Self {
        Self {
            custom_scrcpy: scrcpy_path.trim().to_string(),
            custom_adb: adb_path.trim().to_string(),
            runner: Arc::new(SystemRunner),
            reverse_tunnels: Mutex::new(BTreeSet::new()),
        }
    }

    pub fn with_runner(scrcpy_path: &str, adb_path: &str, runner: Arc<dyn ProcessRunner>) -> Self {
        Self {
            custom_scrcpy: scrcpy_path.trim().to_string(),
            custom_adb: adb_path.trim().to_string(),
            runner,
            reverse_tunnels: Mutex::new(BTreeSet::new()),
        }
    }

    pub fn managed_dir() -> PathBuf {
        data_dir().join("scrcpy")
    }

    pub fn find_scrcpy(&self) -> Option<PathBuf> {
        let mut candidates = Vec::new();
        if !self.custom_scrcpy.is_empty() {
            candidates.push(PathBuf::from(&self.custom_scrcpy));
        }
        let names: &[&str] = if cfg!(windows) {
            &["scrcpy.exe", "scrcpy"]
        } else {
            &["scrcpy"]
        };
        let managed = Self::managed_dir();
        for &n in names {
            candidates.push(managed.join(n));
        }
        let home = home_dir();
        for &n in names {
            candidates.push(home.join(".local").join("bin").join(n));
            candidates.push(home.join("Applications").join("scrcpy").join(n));
        }
        for c in candidates {
            if c.is_file() && is_executable(&c) {
                return Some(c);
            }
        }
        for &n in names {
            if let Some(found) = which_binary(n) {
                return Some(found);
            }
        }
        None
    }

    pub fn find_adb(&self) -> Option<PathBuf> {
        let mut candidates = Vec::new();
        if !self.custom_adb.is_empty() {
            candidates.push(PathBuf::from(&self.custom_adb));
        }
        let names: &[&str] = if cfg!(windows) {
            &["adb.exe", "adb"]
        } else {
            &["adb"]
        };
        if let Some(scrcpy_bin) = self.find_scrcpy() {
            if let Some(parent) = scrcpy_bin.parent() {
                for &n in names {
                    candidates.push(parent.join(n));
                }
            }
        }
        let managed = Self::managed_dir();
        for &n in names {
            candidates.push(managed.join(n));
        }
        let home = home_dir();
        for &n in names {
            candidates.push(home.join(".local").join("bin").join(n));
        }
        for c in candidates {
            if c.is_file() && is_executable(&c) {
                return Some(c);
            }
        }
        for &n in names {
            if let Some(found) = which_binary(n) {
                return Some(found);
            }
        }
        None
    }

    pub fn get_tool_status(&self) -> ToolStatus {
        let scrcpy_bin = self.find_scrcpy();
        let adb_bin = self.find_adb();
        let mut scrcpy_version = String::new();
        let mut adb_version = String::new();
        let mut is_managed = false;

        if let Some(ref sbin) = scrcpy_bin {
            let managed_str = Self::managed_dir().to_string_lossy().to_string();
            is_managed = sbin.to_string_lossy().contains(&managed_str);
            let args = vec![sbin.to_string_lossy().to_string(), "--version".to_string()];
            if let Ok(res) = self.runner.run(&args, None, Duration::from_secs(3)) {
                let first = res.stdout.lines().next().unwrap_or("").trim();
                scrcpy_version = first
                    .strip_prefix("scrcpy ")
                    .and_then(|r| r.split_whitespace().next())
                    .unwrap_or(first)
                    .to_string();
            }
        }

        if let Some(ref abin) = adb_bin {
            let args = vec![abin.to_string_lossy().to_string(), "version".to_string()];
            if let Ok(res) = self.runner.run(&args, None, Duration::from_secs(3)) {
                for line in res.stdout.lines() {
                    if let Some(rest) = line.trim().strip_prefix("Android Debug Bridge version ") {
                        adb_version = rest.trim().to_string();
                        break;
                    }
                }
                if adb_version.is_empty() {
                    adb_version = "installed".to_string();
                }
            }
        }

        ToolStatus {
            scrcpy_path: scrcpy_bin,
            scrcpy_version,
            adb_path: adb_bin,
            adb_version,
            is_managed,
        }
    }

    pub fn install_scrcpy(
        &self,
        version: Option<&str>,
        expected_sha256: Option<&str>,
    ) -> Result<PathBuf, AndroidError> {
        let ver = version.unwrap_or(DEFAULT_SCRCPY_VERSION);
        // Fail closed before performing any network download if no pinned checksum exists.
        let pinned_sha256 = resolve_scrcpy_sha256(
            std::env::consts::OS,
            std::env::consts::ARCH,
            ver,
            expected_sha256,
        )?;
        let dest_dir = Self::managed_dir();
        fs::create_dir_all(&dest_dir)?;

        let (url, archive_path) = if cfg!(windows) {
            (
                format!(
                    "https://github.com/Genymobile/scrcpy/releases/download/v{ver}/scrcpy-win64-v{ver}.zip"
                ),
                dest_dir.join(format!("scrcpy-win64-{ver}.zip")),
            )
        } else {
            let arch = match std::env::consts::ARCH {
                "x86_64" => "x86_64",
                "aarch64" => "aarch64",
                other => {
                    return Err(AndroidError::Message(format!(
                        "Unsupported architecture for prebuilt scrcpy: {other}"
                    )))
                }
            };
            (
                format!(
                    "https://github.com/Genymobile/scrcpy/releases/download/v{ver}/scrcpy-linux-{arch}-v{ver}.tar.gz"
                ),
                dest_dir.join(format!("scrcpy-{arch}-{ver}.tar.gz")),
            )
        };

        if !url.starts_with("https://") {
            return Err(AndroidError::Message(format!(
                "Refusing non-HTTPS download URL: {url}"
            )));
        }

        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(60))
            .build();
        let resp = agent
            .get(&url)
            .set("User-Agent", "SoundHop-AndroidManager")
            .call()
            .map_err(|e| AndroidError::Message(format!("Failed to download {url}: {e}")))?;

        const MAX_ARCHIVE_BYTES: u64 = 100 * 1024 * 1024;
        let mut reader = resp.into_reader().take(MAX_ARCHIVE_BYTES + 1);
        let mut out_file = File::create(&archive_path)?;
        let mut hasher = Sha256::new();
        let mut total_read: u64 = 0;
        let mut buf = [0u8; 65536];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total_read += n as u64;
            if total_read > MAX_ARCHIVE_BYTES {
                drop(out_file);
                let _ = fs::remove_file(&archive_path);
                return Err(AndroidError::Message(
                    "Downloaded archive exceeded 100 MiB safety limit".to_string(),
                ));
            }
            out_file.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
        }
        drop(out_file);

        let actual = hex::encode(hasher.finalize());
        if let Err(err) = verify_scrcpy_sha256(&actual, pinned_sha256) {
            let _ = fs::remove_file(&archive_path);
            return Err(err);
        }

        let extract_res = if cfg!(windows) {
            extract_zip_safely(&archive_path, &dest_dir)
        } else {
            extract_tar_gz_safely(&archive_path, &dest_dir)
        };
        let _ = fs::remove_file(&archive_path);
        extract_res?;

        self.find_scrcpy().ok_or_else(|| {
            AndroidError::Message("scrcpy binary not found after extraction".to_string())
        })
    }

    fn run_adb(&self, args: &[&str], serial: Option<&str>) -> Result<CommandResult, AndroidError> {
        self.run_adb_with_timeout(args, serial, Duration::from_secs(10))
    }

    fn run_adb_with_timeout(
        &self,
        args: &[&str],
        serial: Option<&str>,
        timeout: Duration,
    ) -> Result<CommandResult, AndroidError> {
        let adb_bin = self.find_adb().ok_or_else(|| {
            AndroidError::Message(
                "adb command not found. Please install adb or run 'soundhop android install'."
                    .to_string(),
            )
        })?;
        let mut full = vec![adb_bin.to_string_lossy().to_string()];
        if let Some(s) = serial.filter(|s| !s.trim().is_empty()) {
            let clean = validate_adb_target(s)?;
            full.push("-s".to_string());
            full.push(clean.to_string());
        }
        for a in args {
            full.push((*a).to_string());
        }
        self.runner
            .run(&full, None, timeout)
            .map_err(|e| AndroidError::Message(e.to_string()))
    }

    pub fn get_bluetooth_audio_state(
        &self,
        serial: &str,
    ) -> Result<BluetoothAudioState, AndroidError> {
        let res = self.run_adb_with_timeout(
            &["shell", "dumpsys", "audio"],
            Some(serial),
            Duration::from_secs(3),
        )?;
        if !res.ok() {
            return Err(adb_command_error("adb shell dumpsys audio", &res));
        }
        Ok(parse_dumpsys_audio_bluetooth(&res.stdout))
    }

    pub fn list_devices(&self) -> Vec<AdbDevice> {
        let Ok(res) = self.run_adb(&["devices", "-l"], None) else {
            return Vec::new();
        };
        parse_adb_devices_output(&res.stdout)
    }

    pub fn get_device_wifi_ip(&self, serial: &str) -> Option<String> {
        if let Ok(res) = self.run_adb(&["shell", "ip -f inet addr show wlan0"], Some(serial)) {
            if let Some(ip) = extract_ipv4_after_inet(&res.stdout) {
                return Some(ip);
            }
        }
        if let Ok(res) = self.run_adb(&["shell", "ip route"], Some(serial)) {
            for line in res.stdout.lines() {
                if line.contains("wlan") && line.contains("src ") {
                    if let Some(after_src) = line.split("src ").nth(1) {
                        if let Some(tok) = after_src.split_whitespace().next() {
                            if tok.split('.').count() == 4 {
                                return Some(tok.to_string());
                            }
                        }
                    }
                }
            }
        }
        None
    }

    pub fn enable_tcpip(&self, serial: &str, port: u16) -> (bool, String) {
        let port_str = port.to_string();
        match self.run_adb(&["tcpip", &port_str], Some(serial)) {
            Ok(res) if res.ok() || res.stdout.contains("restarting in TCP mode") => {
                (true, format!("Device switched to TCP mode on port {port}"))
            }
            Ok(res) => (false, res.combined_output()),
            Err(e) => (false, e.to_string()),
        }
    }

    pub fn connect_wifi(&self, host: &str, port: u16) -> (bool, String) {
        let clean_host = match validate_adb_target(host) {
            Ok(h) => h,
            Err(e) => return (false, e.to_string()),
        };
        let target = if clean_host.contains(':') {
            clean_host.to_string()
        } else {
            format!("{clean_host}:{port}")
        };
        match self.run_adb(&["connect", &target], None) {
            Ok(res) => {
                let out = format!("{} {}", res.stdout, res.stderr);
                if out.contains("connected to") || out.contains("already connected") {
                    (true, format!("Connected to {target}"))
                } else {
                    (false, out.trim().to_string())
                }
            }
            Err(e) => (false, e.to_string()),
        }
    }

    pub fn disconnect_wifi(&self, target: Option<&str>) -> (bool, String) {
        let clean_target = match target.filter(|t| !t.trim().is_empty()) {
            Some(t) => match validate_adb_target(t) {
                Ok(c) => Some(c),
                Err(e) => return (false, e.to_string()),
            },
            None => None,
        };
        let tracked_to_clean: Vec<(String, u16)> = {
            let guard = lock_or_recover(&self.reverse_tunnels);
            guard
                .iter()
                .filter(|(serial, _)| match clean_target {
                    Some(t) => serial == t || (!t.contains(':') && serial == &format!("{t}:5555")),
                    None => serial.contains(':') || serial.contains("._adb"),
                })
                .cloned()
                .collect()
        };
        for (serial, port) in &tracked_to_clean {
            let _ = self.remove_reverse_tunnel(serial, Some(*port));
        }

        let args: Vec<&str> = match clean_target {
            Some(t) => vec!["disconnect", t],
            None => vec!["disconnect"],
        };
        match self.run_adb(&args, None) {
            Ok(res) => {
                if !tracked_to_clean.is_empty() {
                    let mut guard = lock_or_recover(&self.reverse_tunnels);
                    for entry in &tracked_to_clean {
                        guard.remove(entry);
                    }
                }
                (true, res.stdout.trim().to_string())
            }
            Err(e) => (false, e.to_string()),
        }
    }

    pub fn setup_reverse_tunnel(
        &self,
        serial: &str,
        remote_port: u16,
        local_port: u16,
    ) -> Result<(), AndroidError> {
        let clean_serial = validate_adb_target(serial)?;
        if remote_port == 0 || local_port == 0 {
            return Err(AndroidError::Message(format!(
                "Invalid reverse tunnel ports: remote={remote_port}, local={local_port} (must be non-zero)"
            )));
        }
        let remote_spec = format!("tcp:{remote_port}");
        let local_spec = format!("tcp:{local_port}");
        let res = self.run_adb(&["reverse", &remote_spec, &local_spec], Some(clean_serial))?;
        if !res.ok() {
            return Err(adb_command_error(
                &format!("adb reverse {remote_spec} {local_spec}"),
                &res,
            ));
        }
        lock_or_recover(&self.reverse_tunnels).insert((clean_serial.to_string(), remote_port));
        Ok(())
    }

    pub fn remove_reverse_tunnel(
        &self,
        serial: &str,
        remote_port: Option<u16>,
    ) -> Result<(), AndroidError> {
        let clean_serial = validate_adb_target(serial)?;
        let port_spec = match remote_port {
            Some(0) => {
                return Err(AndroidError::Message(
                    "Invalid reverse tunnel remote port: 0 (must be non-zero)".to_string(),
                ));
            }
            Some(port) => Some(format!("tcp:{port}")),
            None => None,
        };
        let args: Vec<&str> = match port_spec.as_deref() {
            Some(spec) => vec!["reverse", "--remove", spec],
            None => vec!["reverse", "--remove-all"],
        };
        let clear_tracked = || {
            let mut guard = lock_or_recover(&self.reverse_tunnels);
            match remote_port {
                Some(port) => {
                    guard.remove(&(clean_serial.to_string(), port));
                }
                None => {
                    guard.retain(|(s, _)| s != clean_serial);
                }
            }
        };

        match self.run_adb(&args, Some(clean_serial)) {
            Ok(res) if res.ok() => {
                clear_tracked();
                Ok(())
            }
            Ok(res) => {
                let detail = res.combined_output();
                if is_benign_reverse_teardown_error(&detail) {
                    clear_tracked();
                    Ok(())
                } else {
                    Err(adb_command_error("adb reverse remove", &res))
                }
            }
            Err(e) => {
                if is_benign_reverse_teardown_error(&e.to_string()) {
                    clear_tracked();
                    Ok(())
                } else {
                    Err(e)
                }
            }
        }
    }

    pub fn list_reverse_tunnels(&self, serial: &str) -> Result<Vec<String>, AndroidError> {
        let clean_serial = validate_adb_target(serial)?;
        let res = self.run_adb(&["reverse", "--list"], Some(clean_serial))?;
        if !res.ok() {
            return Err(adb_command_error("adb reverse --list", &res));
        }
        Ok(res
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToString::to_string)
            .collect())
    }

    pub fn tracked_reverse_tunnels(&self) -> Vec<(String, u16)> {
        lock_or_recover(&self.reverse_tunnels)
            .iter()
            .cloned()
            .collect()
    }

    pub fn open_browser_url(&self, serial: &str, url: &str) -> Result<(), AndroidError> {
        let clean_serial = validate_adb_target(serial)?;
        validate_local_browser_url(url)?;
        // Single-quote the validated URL (which cannot contain `'`) so characters
        // like `&` remain literal when `adb shell` invokes Android `/system/bin/sh`.
        let quoted_url = format!("'{url}'");
        let res = self.run_adb(
            &[
                "shell",
                "am",
                "start",
                "-a",
                "android.intent.action.VIEW",
                "-d",
                &quoted_url,
            ],
            Some(clean_serial),
        )?;
        if !res.ok() {
            return Err(adb_command_error("adb shell am start", &res));
        }
        Ok(())
    }

    /// Discover wireless Android ADB targets via `adb mdns services` and `mdns-sd`
    /// (`_adb-tls-connect._tcp.local.` and `_adb._tcp.local.`).
    ///
    /// Strictly gated by `enabled` (`config.android.mdns_discovery`).
    pub fn discover_mdns_devices(
        &self,
        enabled: bool,
        timeout: Duration,
    ) -> Vec<DiscoveredAdbDevice> {
        if !enabled {
            return Vec::new();
        }
        let mut found: BTreeMap<String, DiscoveredAdbDevice> = BTreeMap::new();
        if let Ok(res) = self.run_adb(&["mdns", "services"], None) {
            if res.ok() {
                for dev in parse_adb_mdns_services_output(&res.stdout) {
                    found.insert(dev.endpoint(), dev);
                }
            }
        }
        if !timeout.is_zero() {
            if let Ok(mdns) = ServiceDaemon::new() {
                let mut receivers = Vec::new();
                for svc_type in [ADB_MDNS_TLS_CONNECT_SERVICE_TYPE, ADB_MDNS_TCP_SERVICE_TYPE] {
                    if let Ok(rx) = mdns.browse(svc_type) {
                        receivers.push(rx);
                    }
                }
                let deadline = Instant::now() + timeout;
                while Instant::now() < deadline && !receivers.is_empty() {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let step = remaining.min(Duration::from_millis(50));
                    for rx in &receivers {
                        if let Ok(ServiceEvent::ServiceResolved(info)) = rx.recv_timeout(step) {
                            if let Some(dev) = parse_adb_mdns_service_info(&info) {
                                found.insert(dev.endpoint(), dev);
                            }
                        }
                    }
                }
                let _ = mdns.shutdown();
            }
        }
        found.into_values().collect()
    }

    /// Automatically switch a ready USB Android device into ADB TCP/IP Wi-Fi mode.
    ///
    /// Strictly gated by `enabled` (`config.android.auto_switch_wifi`).
    pub fn auto_switch_usb_to_wifi(
        &self,
        dev: &AdbDevice,
        enabled: bool,
        port: u16,
    ) -> Result<Option<WifiSwitchOutcome>, AndroidError> {
        if !enabled || dev.is_wifi || !dev.is_ready() {
            return Ok(None);
        }
        let ip = self.get_device_wifi_ip(&dev.serial).ok_or_else(|| {
            AndroidError::Message(format!(
                "Could not determine Wi-Fi IP for USB Android device {}",
                dev.serial
            ))
        })?;
        let (tcp_ok, tcp_msg) = self.enable_tcpip(&dev.serial, port);
        if !tcp_ok {
            return Err(AndroidError::Message(format!(
                "Failed to enable ADB TCP/IP on {}: {tcp_msg}",
                dev.serial
            )));
        }
        let (conn_ok, conn_msg) = self.connect_wifi(&ip, port);
        if !conn_ok {
            return Err(AndroidError::Message(format!(
                "Failed to connect to {ip}:{port} over Wi-Fi: {conn_msg}"
            )));
        }
        Ok(Some(WifiSwitchOutcome {
            usb_serial: dev.serial.clone(),
            wifi_serial: format!("{ip}:{port}"),
            ip,
            port,
            model: dev.model.clone(),
            manufacturer: dev.manufacturer.clone(),
        }))
    }

    pub fn list_encoders(&self, serial: Option<&str>) -> Result<AudioEncoderInfo, AndroidError> {
        let scrcpy_bin = self
            .find_scrcpy()
            .ok_or_else(|| AndroidError::Message("scrcpy is not installed.".to_string()))?;
        let mut args = vec![
            scrcpy_bin.to_string_lossy().to_string(),
            "--list-encoders".to_string(),
        ];
        if let Some(s) = serial.filter(|s| !s.trim().is_empty()) {
            let clean = validate_adb_target(s)?;
            args.push("-s".to_string());
            args.push(clean.to_string());
        }
        let Ok(res) = self.runner.run(&args, None, Duration::from_secs(10)) else {
            return Ok(default_encoders());
        };
        let combined = format!("{}\n{}", res.stdout, res.stderr);
        Ok(parse_scrcpy_encoders(&combined))
    }

    pub fn build_capture_args(
        &self,
        serial: &str,
        codec: &str,
        source: Option<&str>,
        buffer_ms: Option<u32>,
        bit_rate: Option<u32>,
        duplicate: bool,
    ) -> Result<Vec<String>, AndroidError> {
        let clean_serial = validate_adb_target(serial)?;
        let scrcpy_bin = self
            .find_scrcpy()
            .ok_or_else(|| AndroidError::Message("scrcpy binary not found.".to_string()))?;
        let mut cmd = vec![
            scrcpy_bin.to_string_lossy().to_string(),
            "-s".to_string(),
            clean_serial.to_string(),
            "--no-video".to_string(),
            "--no-window".to_string(),
            "--no-control".to_string(),
            "--require-audio".to_string(),
        ];
        let codec_clean = codec.trim().to_lowercase();
        if SUPPORTED_AUDIO_CODECS.contains(&codec_clean.as_str()) {
            cmd.push(format!("--audio-codec={codec_clean}"));
        }
        let effective_source = source
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);
        if let Some(ref src_clean) = effective_source {
            if !SUPPORTED_AUDIO_SOURCES.contains(&src_clean.as_str()) {
                return Err(AndroidError::Message(format!(
                    "Unsupported Android audio source: {}",
                    source.unwrap_or_default()
                )));
            }
            cmd.push(format!("--audio-source={src_clean}"));
        }
        if let Some(buf) = buffer_ms.filter(|&b| b > 0) {
            cmd.push(format!("--audio-buffer={buf}"));
        }
        if let Some(br) = bit_rate.filter(|&b| b > 0) {
            cmd.push(format!("--audio-bit-rate={br}"));
        }
        if duplicate {
            if effective_source.as_deref() == Some("playback") {
                cmd.push("--audio-dup".to_string());
            } else {
                crate::util::append_log_line(
                    "WARN",
                    &format!(
                        "Ignoring duplicate_audio for source '{}': scrcpy --audio-dup requires --audio-source=playback",
                        effective_source.as_deref().unwrap_or("output")
                    ),
                );
            }
        }
        Ok(cmd)
    }
}

/// Validate an ADB device serial or `host[:port]` target to prevent CLI option injection.
pub fn validate_adb_target(value: &str) -> Result<&str, AndroidError> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(AndroidError::Message(format!(
            "Invalid ADB target or device serial: {value:?}"
        )));
    }
    Ok(trimmed)
}

fn validate_local_browser_url(url: &str) -> Result<(), AndroidError> {
    if url.is_empty()
        || !url.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '.' | '-' | '~' | ':' | '/' | '?' | '=' | '#' | '&')
        })
    {
        return Err(AndroidError::Message(format!(
            "Refusing browser URL with disallowed characters: {url:?}"
        )));
    }

    let rest = url
        .strip_prefix("http://localhost:")
        .or_else(|| url.strip_prefix("http://127.0.0.1:"))
        .ok_or_else(|| {
            AndroidError::Message(format!(
                "Browser URL must start with http://localhost:<port> or http://127.0.0.1:<port>: {url:?}"
            ))
        })?;

    let port_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let port_str = &rest[..port_end];
    let after_port = &rest[port_end..];
    let valid_port = !port_str.is_empty()
        && !port_str.starts_with('0')
        && port_str.parse::<u16>().is_ok_and(|p| p > 0);
    let valid_boundary = after_port.is_empty()
        || after_port.starts_with('/')
        || after_port.starts_with('?')
        || after_port.starts_with('#');

    if !valid_port || !valid_boundary {
        return Err(AndroidError::Message(format!(
            "Browser URL has invalid localhost port or authority boundary: {url:?}"
        )));
    }

    Ok(())
}

pub(super) fn is_benign_reverse_teardown_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("adb command not found") {
        return false;
    }
    lower.contains("device offline")
        || lower.contains("device not found")
        || lower.contains("no devices")
        || (lower.contains("device '") && lower.contains("not found"))
        || (lower.contains("listener") && lower.contains("not found"))
        || (lower.contains("cannot remove") && lower.contains("not found"))
}

pub(super) fn adb_command_error(context: &str, res: &CommandResult) -> AndroidError {
    let detail = res.combined_output();
    if detail.is_empty() {
        AndroidError::Message(format!(
            "{context} failed with exit code {}",
            res.returncode
        ))
    } else {
        AndroidError::Message(format!("{context} failed: {detail}"))
    }
}

pub fn parse_adb_devices_output(stdout: &str) -> Vec<AdbDevice> {
    let mut devices = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("List of devices") || trimmed.starts_with('*')
        {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let serial = parts[0].to_string();
        let state = parts[1].to_string();
        let mut model = String::new();
        let mut product = String::new();
        let mut device_name = String::new();
        let mut transport_id = String::new();

        for &item in &parts[2..] {
            if let Some(v) = item.strip_prefix("model:") {
                model = v.to_string();
            } else if let Some(v) = item.strip_prefix("product:") {
                product = v.to_string();
            } else if let Some(v) = item.strip_prefix("device:") {
                device_name = v.to_string();
            } else if let Some(v) = item.strip_prefix("transport_id:") {
                transport_id = v.to_string();
            }
        }
        let is_wifi = serial.contains(':');
        let (ip, port) = if is_wifi {
            let mut sp = serial.splitn(2, ':');
            let h = sp.next().unwrap_or("").to_string();
            let p = sp
                .next()
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(5555);
            (h, p)
        } else {
            (String::new(), 5555)
        };
        devices.push(AdbDevice {
            serial,
            state,
            model,
            product,
            device: device_name,
            transport_id,
            is_wifi,
            ip,
            port,
            android_version: String::new(),
            sdk_version: 0,
            manufacturer: String::new(),
        });
    }
    devices
}

pub fn parse_scrcpy_encoders(output: &str) -> AudioEncoderInfo {
    let mut codecs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut in_audio = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.contains("List of audio encoders:") {
            in_audio = true;
            continue;
        }
        if !in_audio || trimmed.is_empty() || trimmed.starts_with("[server]") {
            continue;
        }
        let mut codec_name = None;
        let mut enc_name = None;
        for tok in trimmed.split_whitespace() {
            if let Some(c) = tok.strip_prefix("--audio-codec=") {
                codec_name = Some(c.to_lowercase());
            } else if let Some(e) = tok.strip_prefix("--audio-encoder=") {
                enc_name = Some(e.to_string());
            }
        }
        if let Some(c) = codec_name {
            let list = codecs.entry(c).or_default();
            if let Some(e) = enc_name {
                if !list.contains(&e) {
                    list.push(e);
                }
            }
        }
    }
    if codecs.is_empty() {
        return default_encoders();
    }
    AudioEncoderInfo {
        codecs,
        raw_output: output.to_string(),
    }
}

pub(super) fn default_encoders() -> AudioEncoderInfo {
    let mut codecs = BTreeMap::new();
    for &c in SUPPORTED_AUDIO_CODECS {
        codecs.insert(c.to_string(), Vec::new());
    }
    AudioEncoderInfo {
        codecs,
        raw_output: String::new(),
    }
}

fn extract_ipv4_after_inet(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(idx) = trimmed.find("inet ") {
            let rest = &trimmed[idx + 5..];
            if let Some(addr_cidr) = rest.split_whitespace().next() {
                let ip = addr_cidr.split('/').next().unwrap_or("");
                if ip.split('.').count() == 4 && !ip.starts_with("127.") {
                    return Some(ip.to_string());
                }
            }
        }
    }
    None
}

pub fn extract_tar_gz_safely(archive_path: &Path, dest_dir: &Path) -> Result<(), AndroidError> {
    let file = File::open(archive_path)?;
    let gz = GzDecoder::new(file);
    let mut archive = Archive::new(gz);
    for entry_res in archive.entries()? {
        let mut entry = entry_res?;
        let rel_path = entry.path()?.into_owned();
        if rel_path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        }) {
            continue;
        }
        // Strip single top-level directory if present
        let components: Vec<_> = rel_path.components().collect();
        let target_rel: PathBuf = if components.len() > 1 {
            components[1..].iter().collect()
        } else {
            rel_path
        };
        if target_rel.as_os_str().is_empty() {
            continue;
        }
        let out_path = dest_dir.join(&target_rel);
        if entry.header().entry_type().is_dir() {
            fs::create_dir_all(&out_path)?;
        } else if entry.header().entry_type().is_file() {
            if let Some(p) = out_path.parent() {
                fs::create_dir_all(p)?;
            }
            let mut out_f = File::create(&out_path)?;
            std::io::copy(&mut entry, &mut out_f)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = entry.header().mode().unwrap_or(0o644);
                let name_str = out_path.to_string_lossy();
                if name_str.ends_with("scrcpy") || name_str.ends_with("adb") || (mode & 0o111 != 0)
                {
                    let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(0o755));
                }
            }
        }
    }
    Ok(())
}

pub fn extract_zip_safely(archive_path: &Path, dest_dir: &Path) -> Result<(), AndroidError> {
    let file = File::open(archive_path)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| AndroidError::Message(format!("Invalid zip archive: {e}")))?;
    for i in 0..archive.len() {
        let mut member = archive
            .by_index(i)
            .map_err(|e| AndroidError::Message(e.to_string()))?;
        let Some(enclosed) = member.enclosed_name().map(|p| p.to_path_buf()) else {
            continue;
        };
        let components: Vec<_> = enclosed.components().collect();
        let target_rel: PathBuf = if components.len() > 1 {
            components[1..].iter().collect()
        } else {
            enclosed
        };
        if target_rel.as_os_str().is_empty() {
            continue;
        }
        let out_path = dest_dir.join(&target_rel);
        if member.is_dir() {
            fs::create_dir_all(&out_path)?;
        } else {
            if let Some(p) = out_path.parent() {
                fs::create_dir_all(p)?;
            }
            let mut out_f = File::create(&out_path)?;
            std::io::copy(&mut member, &mut out_f)?;
        }
    }
    Ok(())
}


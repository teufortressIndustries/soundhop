//! Typed TOML configuration with v2 persistent routing rules and security modes.

use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::constants::{
    DEFAULT_AUDIO_BIT_RATE, DEFAULT_AUDIO_BUFFER_MS, DEFAULT_AUDIO_CODEC, DEFAULT_AUDIO_PORT,
    DEFAULT_DISCOVERY_PORT, DEFAULT_LAN_NETWORKS, DEFAULT_WEBRTC_PORT, DEFAULT_WEB_MAX_CLIENTS,
    DEFAULT_WEB_PORT, SECURITY_MODES,
};
use crate::pairing::DEFAULT_PAIR_PORT;
use crate::transport::DEFAULT_V3_PORT;
use crate::util::{atomic_write, config_path, hostname_name, new_device_id};

/// Default UDP port for encrypted RTP/SRTP media streams.
pub const DEFAULT_RTP_PORT: u16 = 4716;

fn default_rtp_port() -> u16 {
    DEFAULT_RTP_PORT
}

fn default_web_port() -> u16 {
    DEFAULT_WEB_PORT
}

fn default_webrtc_port() -> u16 {
    DEFAULT_WEBRTC_PORT
}

fn default_web_require_token() -> bool {
    true
}

fn default_web_keep_local() -> bool {
    true
}

fn default_web_max_clients() -> u16 {
    DEFAULT_WEB_MAX_CLIENTS
}

fn default_web_https() -> bool {
    true
}

/// Valid values for `audio.profile`.
pub const VALID_AUDIO_PROFILES: &[&str] = &[
    "opus-balanced",
    "opus-low-latency",
    "opus-low-bandwidth",
    "pcm-lossless",
];

/// Valid values for `android.bluetooth_policy`.
pub const VALID_ANDROID_BLUETOOTH_POLICIES: &[&str] =
    &["pause_and_resume", "notify_only", "stop", "ignore"];

/// Default action when Bluetooth headphones connect during Android "All Phone Audio" (`output`) capture.
pub const DEFAULT_ANDROID_BLUETOOTH_POLICY: &str = "pause_and_resume";

fn default_android_bluetooth_policy() -> String {
    DEFAULT_ANDROID_BLUETOOTH_POLICY.to_string()
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("{0}")]
    Invalid(String),
    #[error("Cannot read {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("Cannot parse TOML in {path}: {source}")]
    TomlParse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DeviceConfig {
    pub name: String,
    pub id: String,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            name: hostname_name(),
            id: new_device_id(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SharingConfig {
    pub enabled: bool,
    pub port: u16,
    /// SoundHop Transport v3 (`SHT3`) encrypted audio TCP port (default `4714`).
    pub v3_port: u16,
    /// Pairing v2 interactive handshake TCP port (default `4715`).
    pub pair_port: u16,
    /// Encrypted RTP/SRTP media UDP port (default `4716`).
    #[serde(default = "default_rtp_port")]
    pub rtp_port: u16,
    pub security: String,
    pub allowed_networks: Vec<String>,
    /// Optional SHA-256 / HMAC pre-shared key hash for `psk` / `pin` security mode.
    pub psk_hash: String,
    /// Auto-start Web Broadcast when the daemon starts.
    #[serde(default)]
    pub web_enabled: bool,
    /// HTTP + WebSocket TCP port (default `4717`).
    #[serde(default = "default_web_port")]
    pub web_port: u16,
    /// Single multiplexed WebRTC ICE-Lite UDP port (default `4718`).
    #[serde(default = "default_webrtc_port")]
    pub webrtc_port: u16,
    /// Require per-session bearer token (`#t=<token>`) for Web Broadcast access (default `true`).
    #[serde(default = "default_web_require_token")]
    pub web_require_token: bool,
    /// Keep playing audio on local PC speakers while Web Broadcast is active (default `true`).
    #[serde(default = "default_web_keep_local")]
    pub web_keep_local: bool,
    /// Automatically establish `adb reverse` when a USB Android device is ready (default `false`).
    #[serde(default)]
    pub web_adb_reverse: bool,
    /// Maximum simultaneous browser listeners (default `8`, clamped `[1..=32]`).
    #[serde(default = "default_web_max_clients")]
    pub web_max_clients: u16,
    /// Serve LAN Web Broadcast over HTTPS with an auto-generated local CA/cert (default `true`).
    #[serde(default = "default_web_https")]
    pub web_https: bool,
    /// Optional path to a user-supplied PEM certificate chain for Web Broadcast HTTPS.
    #[serde(default)]
    pub web_tls_cert_path: String,
    /// Optional path to a user-supplied PEM private key for Web Broadcast HTTPS.
    #[serde(default)]
    pub web_tls_key_path: String,
}

impl Default for SharingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: DEFAULT_AUDIO_PORT,
            v3_port: DEFAULT_V3_PORT,
            pair_port: DEFAULT_PAIR_PORT,
            rtp_port: DEFAULT_RTP_PORT,
            security: "trusted-lan".to_string(),
            allowed_networks: DEFAULT_LAN_NETWORKS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            psk_hash: String::new(),
            web_enabled: false,
            web_port: DEFAULT_WEB_PORT,
            webrtc_port: DEFAULT_WEBRTC_PORT,
            web_require_token: true,
            web_keep_local: true,
            web_adb_reverse: false,
            web_max_clients: DEFAULT_WEB_MAX_CLIENTS,
            web_https: true,
            web_tls_cert_path: String::new(),
            web_tls_key_path: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AudioConfig {
    /// Transport v3 audio encoding profile (`opus-balanced`, `opus-low-latency`,
    /// `opus-low-bandwidth`, or `pcm-lossless`).
    pub profile: String,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            profile: "opus-balanced".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ConnectionConfig {
    #[serde(alias = "auto_reconnect")]
    pub auto_connect: bool,
    pub switch_default: bool,
    pub restore_default: bool,
    pub move_streams: bool,
    pub disconnect_on_quit: bool,
    pub keep_local_output: bool,
    pub last_peer: String,
    pub reconnect_delay_ms: u64,
    #[serde(alias = "buffer_latency_ms")]
    pub latency_ms: Option<u32>,
    pub extra_tunnel_args: Vec<String>,
    pub disconnect_grace_s: f64,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            auto_connect: true,
            switch_default: true,
            restore_default: true,
            move_streams: true,
            disconnect_on_quit: true,
            keep_local_output: false,
            last_peer: String::new(),
            reconnect_delay_ms: 3000,
            latency_ms: None,
            extra_tunnel_args: Vec::new(),
            disconnect_grace_s: 12.0,
        }
    }
}

/// Persistent per-application stream routing rules (v2 feature).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RoutingConfig {
    /// Default routing mode on connect: `"all"` or `"selective"`.
    pub default_mode: String,
    /// App names or binary names that should always be routed to remote speakers when connected.
    pub always_remote: Vec<String>,
    /// App names or binary names that should always stay on local speakers when connected.
    pub always_local: Vec<String>,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            default_mode: "all".to_string(),
            always_remote: Vec::new(),
            always_local: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DiscoveryConfig {
    pub udp: bool,
    pub mdns: bool,
    pub port: u16,
    pub interval_s: f64,
    pub timeout_s: f64,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            udp: true,
            mdns: true,
            port: DEFAULT_DISCOVERY_PORT,
            interval_s: 3.0,
            timeout_s: 20.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UiConfig {
    pub notifications: bool,
    pub start_tray: bool,
    pub theme: String,
    pub onboarding_completed: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            notifications: true,
            start_tray: false,
            theme: "dark".to_string(),
            onboarding_completed: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AndroidConfig {
    pub scrcpy_path: String,
    pub adb_path: String,
    pub default_codec: String,
    pub default_source: String,
    pub buffer_ms: u32,
    pub bit_rate: u32,
    pub duplicate_audio: bool,
    pub auto_switch_wifi: bool,
    pub auto_reconnect: bool,
    pub mdns_discovery: bool,
    pub last_serial: String,
    #[serde(default = "default_android_bluetooth_policy")]
    pub bluetooth_policy: String,
}

impl Default for AndroidConfig {
    fn default() -> Self {
        Self {
            scrcpy_path: String::new(),
            adb_path: String::new(),
            default_codec: DEFAULT_AUDIO_CODEC.to_string(),
            default_source: "output".to_string(),
            buffer_ms: DEFAULT_AUDIO_BUFFER_MS,
            bit_rate: DEFAULT_AUDIO_BIT_RATE,
            duplicate_audio: false,
            auto_switch_wifi: true,
            auto_reconnect: true,
            mdns_discovery: true,
            last_serial: String::new(),
            bluetooth_policy: default_android_bluetooth_policy(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    #[serde(skip)]
    pub path: PathBuf,
    pub device: DeviceConfig,
    pub sharing: SharingConfig,
    pub audio: AudioConfig,
    pub connection: ConnectionConfig,
    pub routing: RoutingConfig,
    pub discovery: DiscoveryConfig,
    pub ui: UiConfig,
    pub android: AndroidConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            path: config_path(),
            device: DeviceConfig::default(),
            sharing: SharingConfig::default(),
            audio: AudioConfig::default(),
            connection: ConnectionConfig::default(),
            routing: RoutingConfig::default(),
            discovery: DiscoveryConfig::default(),
            ui: UiConfig::default(),
            android: AndroidConfig::default(),
        }
    }
}

impl Config {
    pub fn load(path: Option<&Path>) -> Result<Self, ConfigError> {
        let target = path.map(Path::to_path_buf).unwrap_or_else(config_path);
        if !target.exists() {
            let mut cfg = Self {
                path: target,
                ..Self::default()
            };
            cfg.normalize()?;
            let _ = cfg.save(None);
            return Ok(cfg);
        }
        let raw_text = fs::read_to_string(&target).map_err(|source| ConfigError::Io {
            path: target.clone(),
            source,
        })?;
        let mut cfg: Self = toml::from_str(&raw_text).map_err(|source| ConfigError::TomlParse {
            path: target.clone(),
            source: Box::new(source),
        })?;
        cfg.path = target;
        cfg.normalize()?;
        Ok(cfg)
    }

    pub fn normalize(&mut self) -> Result<(), ConfigError> {
        let trimmed_name = self.device.name.trim();
        self.device.name = if trimmed_name.is_empty() {
            hostname_name()
        } else {
            trimmed_name.to_string()
        };
        if self.device.id.trim().is_empty() {
            self.device.id = new_device_id();
        } else {
            self.device.id = self.device.id.trim().to_string();
        }

        if self.sharing.port == 0 {
            self.sharing.port = DEFAULT_AUDIO_PORT;
        }
        if self.sharing.v3_port == 0 {
            self.sharing.v3_port = DEFAULT_V3_PORT;
        }
        if self.sharing.pair_port == 0 {
            self.sharing.pair_port = DEFAULT_PAIR_PORT;
        }
        if self.sharing.rtp_port == 0 {
            self.sharing.rtp_port = DEFAULT_RTP_PORT;
        }
        if self.sharing.web_port == 0 {
            self.sharing.web_port = DEFAULT_WEB_PORT;
        }
        if self.sharing.webrtc_port == 0 {
            self.sharing.webrtc_port = DEFAULT_WEBRTC_PORT;
        }
        self.sharing.web_max_clients = self.sharing.web_max_clients.clamp(1, 32);
        self.sharing.security = normalize_security(&self.sharing.security)?;
        self.sharing.psk_hash = self.sharing.psk_hash.trim().to_string();
        self.audio.profile = normalize_audio_profile(&self.audio.profile)?;

        let mut valid_nets = Vec::new();
        let source_nets: Vec<String> = if self.sharing.allowed_networks.is_empty() {
            DEFAULT_LAN_NETWORKS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            self.sharing.allowed_networks.clone()
        };
        for net_str in source_nets {
            let trimmed = net_str.trim();
            if trimmed.is_empty() {
                continue;
            }
            let valid = trimmed.parse::<IpNet>().is_ok() || trimmed.parse::<IpAddr>().is_ok();
            if !valid {
                return Err(ConfigError::Invalid(format!(
                    "Invalid network in sharing.allowed_networks: {trimmed}"
                )));
            }
            if !valid_nets.contains(&trimmed.to_string()) {
                valid_nets.push(trimmed.to_string());
            }
        }
        self.sharing.allowed_networks = valid_nets;

        if self.discovery.port == 0 {
            self.discovery.port = DEFAULT_DISCOVERY_PORT;
        }
        self.discovery.interval_s = self.discovery.interval_s.max(1.0);
        self.discovery.timeout_s = self.discovery.timeout_s.max(5.0);

        if let Some(0) = self.connection.latency_ms {
            self.connection.latency_ms = None;
        }
        self.connection.disconnect_grace_s = self.connection.disconnect_grace_s.max(3.0);
        let mut validated_extra = Vec::with_capacity(self.connection.extra_tunnel_args.len());
        for arg in &self.connection.extra_tunnel_args {
            validated_extra.push(validate_extra_tunnel_arg(arg)?);
        }
        self.connection.extra_tunnel_args = validated_extra;

        let mode = self.routing.default_mode.trim().to_lowercase();
        self.routing.default_mode = if mode == "selective" {
            "selective".to_string()
        } else {
            "all".to_string()
        };
        self.routing.always_remote = clean_app_list(&self.routing.always_remote);
        self.routing.always_local = clean_app_list(&self.routing.always_local);

        self.android.scrcpy_path = self.android.scrcpy_path.trim().to_string();
        self.android.adb_path = self.android.adb_path.trim().to_string();
        let codec = self.android.default_codec.trim().to_lowercase();
        self.android.default_codec = if codec.is_empty() {
            DEFAULT_AUDIO_CODEC.to_string()
        } else {
            codec
        };
        let src = self.android.default_source.trim().to_lowercase();
        self.android.default_source = if src.is_empty() {
            "output".to_string()
        } else {
            src
        };
        self.android.buffer_ms = self.android.buffer_ms.max(10);
        self.android.bit_rate = self.android.bit_rate.max(16_000);
        self.android.last_serial = self.android.last_serial.trim().to_string();
        self.android.bluetooth_policy =
            normalize_android_bluetooth_policy(&self.android.bluetooth_policy)?;

        let theme = self.ui.theme.trim().to_lowercase();
        self.ui.theme = match theme.as_str() {
            "light" => "light".to_string(),
            "system" | "auto" => "system".to_string(),
            _ => "dark".to_string(),
        };
        Ok(())
    }

    pub fn save(&mut self, path: Option<&Path>) -> Result<PathBuf, ConfigError> {
        let target = path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.path.clone());
        let text = self.to_toml_string();
        atomic_write(&target, &text).map_err(|source| ConfigError::Io {
            path: target.clone(),
            source,
        })?;
        self.path = target.clone();
        Ok(target)
    }

    pub fn to_toml_string(&self) -> String {
        let body = toml::to_string_pretty(self).unwrap_or_default();
        format!(
            "# SoundHop v2.0 configuration\n# See 'soundhop --help' or the README for descriptions.\n\n{body}"
        )
    }

    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_else(|_| serde_json::json!({}))
    }

    pub fn get_dotted(&self, dotted: &str) -> Result<serde_json::Value, ConfigError> {
        let normalized_key = resolve_config_alias(dotted);
        let root = self.to_json_value();
        let mut current = &root;
        for part in normalized_key.split('.') {
            match current.get(part) {
                Some(v) => current = v,
                None => {
                    return Err(ConfigError::Invalid(format!(
                        "Unknown configuration key: {dotted}"
                    )));
                }
            }
        }
        Ok(current.clone())
    }

    pub fn set_dotted(&mut self, dotted: &str, raw_value: &str) -> Result<(), ConfigError> {
        let normalized_key = resolve_config_alias(dotted);
        let parts: Vec<&str> = normalized_key.split('.').collect();
        if parts.len() != 2 {
            return Err(ConfigError::Invalid(
                "Use section.key, for example connection.auto_connect".to_string(),
            ));
        }
        let (section, key) = (parts[0], parts[1]);
        if section == "device" && key == "id" {
            return Err(ConfigError::Invalid(
                "device.id is managed automatically".to_string(),
            ));
        }
        let mut root = self.to_json_value();
        let Some(sec_obj) = root.get_mut(section).and_then(|v| v.as_object_mut()) else {
            return Err(ConfigError::Invalid(format!(
                "Unknown configuration key: {dotted}"
            )));
        };
        if !sec_obj.contains_key(key) {
            return Err(ConfigError::Invalid(format!(
                "Unknown configuration key: {dotted}"
            )));
        }
        let parsed_val = parse_config_value(raw_value);
        sec_obj.insert(key.to_string(), parsed_val);
        let path_backup = self.path.clone();
        let mut updated: Config = serde_json::from_value(root)
            .map_err(|e| ConfigError::Invalid(format!("Invalid value for {dotted}: {e}")))?;
        updated.path = path_backup;
        updated.normalize()?;
        *self = updated;
        Ok(())
    }

    pub fn apply_patch(&mut self, patch: &serde_json::Value) -> Result<(), ConfigError> {
        let Some(patch_obj) = patch.as_object() else {
            return Ok(());
        };
        let mut root = self.to_json_value();
        if let Some(root_obj) = root.as_object_mut() {
            for (sec_name, sec_vals) in patch_obj {
                if let (Some(target_sec), Some(src_sec)) = (
                    root_obj.get_mut(sec_name).and_then(|v| v.as_object_mut()),
                    sec_vals.as_object(),
                ) {
                    for (k, v) in src_sec {
                        if sec_name == "device" && k == "id" {
                            continue;
                        }
                        if target_sec.contains_key(k) {
                            target_sec.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
        }
        let path_backup = self.path.clone();
        let mut updated: Config = serde_json::from_value(root)
            .map_err(|e| ConfigError::Invalid(format!("Invalid config patch: {e}")))?;
        updated.path = path_backup;
        updated.normalize()?;
        *self = updated;
        Ok(())
    }
}

fn clean_app_list(list: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in list {
        let t = item.trim().to_lowercase();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// Validate a `connection.extra_tunnel_args` entry against an explicit allowlist of safe
/// PulseAudio tunnel parameters, preventing path (`cookie=`) or endpoint (`server=`) injection.
pub fn validate_extra_tunnel_arg(raw: &str) -> Result<String, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(';')
        || trimmed.contains('"')
        || trimmed.contains('\'')
        || trimmed.contains("..")
    {
        return Err(ConfigError::Invalid(format!(
            "Unsafe character in connection.extra_tunnel_args: {raw:?}"
        )));
    }
    let Some((key, val)) = trimmed.split_once('=') else {
        return Err(ConfigError::Invalid(format!(
            "Tunnel argument must be key=value: {trimmed}"
        )));
    };
    if !matches!(
        key,
        "rate" | "channels" | "format" | "latency_msec" | "reconnect_delay_msec"
    ) {
        return Err(ConfigError::Invalid(format!(
            "Disallowed tunnel argument key in connection.extra_tunnel_args: {key}"
        )));
    }
    if val.is_empty()
        || !val
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return Err(ConfigError::Invalid(format!(
            "Invalid value in connection.extra_tunnel_args for {key}: {val}"
        )));
    }
    Ok(trimmed.to_string())
}

fn resolve_config_alias(dotted: &str) -> &str {
    match dotted {
        "connection.auto_reconnect" => "connection.auto_connect",
        "connection.buffer_latency_ms" | "sharing.buffer_latency_ms" => "connection.latency_ms",
        other => other,
    }
}

pub fn is_paired_security_mode(security: &str) -> bool {
    matches!(
        security.trim().to_lowercase().as_str(),
        "psk" | "pin" | "paired"
    )
}

pub fn normalize_security(raw: &str) -> Result<String, ConfigError> {
    let lower = raw.trim().to_lowercase();
    let mapped = match lower.as_str() {
        "lan" | "trusted" | "private" => "trusted-lan",
        "anonymous" | "none" => "open",
        "psk" | "pin" | "paired" => "psk",
        other => other,
    };
    if SECURITY_MODES.contains(&mapped) {
        Ok(mapped.to_string())
    } else {
        Err(ConfigError::Invalid(format!(
            "sharing.security must be one of {}, paired",
            SECURITY_MODES.join(", ")
        )))
    }
}

pub fn normalize_audio_profile(raw: &str) -> Result<String, ConfigError> {
    let lower = raw.trim().to_lowercase();
    if lower.is_empty() {
        return Ok("opus-balanced".to_string());
    }
    if VALID_AUDIO_PROFILES.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(ConfigError::Invalid(format!(
            "audio.profile must be one of {}",
            VALID_AUDIO_PROFILES.join(", ")
        )))
    }
}

pub fn normalize_android_bluetooth_policy(raw: &str) -> Result<String, ConfigError> {
    let lower = raw.trim().to_lowercase();
    if lower.is_empty() {
        return Ok(DEFAULT_ANDROID_BLUETOOTH_POLICY.to_string());
    }
    if VALID_ANDROID_BLUETOOTH_POLICIES.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(ConfigError::Invalid(format!(
            "android.bluetooth_policy must be one of {}",
            VALID_ANDROID_BLUETOOTH_POLICIES.join(", ")
        )))
    }
}

pub fn parse_config_value(raw: &str) -> serde_json::Value {
    let text = raw.trim();
    let lower = text.to_lowercase();
    if matches!(lower.as_str(), "true" | "yes" | "on") {
        return serde_json::Value::Bool(true);
    }
    if matches!(lower.as_str(), "false" | "no" | "off") {
        return serde_json::Value::Bool(false);
    }
    if matches!(lower.as_str(), "none" | "null") {
        return serde_json::Value::Null;
    }
    if text.starts_with('[') && text.ends_with(']') {
        let inner = &text[1..text.len() - 1];
        let items: Vec<serde_json::Value> = inner
            .split(',')
            .map(|s| s.trim().trim_matches('"').trim_matches('\''))
            .filter(|s| !s.is_empty())
            .map(|s| serde_json::Value::String(s.to_string()))
            .collect();
        return serde_json::Value::Array(items);
    }
    if let Ok(i) = text.parse::<i64>() {
        return serde_json::Value::Number(i.into());
    }
    if let Ok(f) = text.parse::<f64>() {
        if let Some(num) = serde_json::Number::from_f64(f) {
            return serde_json::Value::Number(num);
        }
    }
    let unquoted = text.trim_matches('"').trim_matches('\'');
    serde_json::Value::String(unquoted.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_load_save_and_dotted() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_file = dir.path().join("config.toml");
        let mut cfg = Config::load(Some(&cfg_file)).unwrap();
        assert!(cfg_file.exists());
        assert_eq!(cfg.sharing.security, "trusted-lan");

        cfg.set_dotted("sharing.security", "psk").unwrap();
        cfg.set_dotted("routing.always_remote", "[\"spotify\", \"vlc\"]")
            .unwrap();
        cfg.set_dotted("connection.keep_local_output", "true")
            .unwrap();
        cfg.save(None).unwrap();

        let mut reloaded = Config::load(Some(&cfg_file)).unwrap();
        assert_eq!(reloaded.sharing.security, "psk");
        assert_eq!(
            reloaded.routing.always_remote,
            vec!["spotify".to_string(), "vlc".to_string()]
        );
        assert!(reloaded.connection.keep_local_output);
        assert_eq!(
            reloaded.get_dotted("sharing.security").unwrap(),
            serde_json::Value::String("psk".to_string())
        );
        assert_eq!(reloaded.ui.theme, "dark");
        assert!(!reloaded.ui.onboarding_completed);

        reloaded.set_dotted("ui.theme", "light").unwrap();
        reloaded
            .set_dotted("ui.onboarding_completed", "true")
            .unwrap();
        assert_eq!(reloaded.ui.theme, "light");
        assert!(reloaded.ui.onboarding_completed);
    }

    #[test]
    fn test_ui_config_backwards_compat_toml() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_file = dir.path().join("legacy.toml");
        fs::write(
            &cfg_file,
            "[ui]\nnotifications = false\nstart_tray = true\n",
        )
        .unwrap();
        let cfg = Config::load(Some(&cfg_file)).unwrap();
        assert!(!cfg.ui.notifications);
        assert!(cfg.ui.start_tray);
        assert_eq!(cfg.ui.theme, "dark");
        assert!(!cfg.ui.onboarding_completed);
    }

    #[test]
    fn test_invalid_network_rejected() {
        let mut cfg = Config::default();
        cfg.sharing.allowed_networks = vec!["not-an-ip".to_string()];
        assert!(cfg.normalize().is_err());
    }

    #[test]
    fn test_extra_tunnel_args_rejects_cookie_and_server_injection() {
        let mut cfg = Config::default();
        cfg.connection.extra_tunnel_args =
            vec!["rate=44100".to_string(), "latency_msec=80".to_string()];
        assert!(cfg.normalize().is_ok());

        for bad in [
            "cookie=/etc/shadow",
            "server=tcp:evil:4713",
            "sink_name=custom",
            "rate=48000;evil",
            "latency_msec=../10",
        ] {
            let mut bad_cfg = Config::default();
            bad_cfg.connection.extra_tunnel_args = vec![bad.to_string()];
            assert!(
                bad_cfg.normalize().is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn test_v3_ports_audio_profile_and_security_normalization() {
        let mut cfg = Config::default();
        assert_eq!(cfg.sharing.v3_port, 4714);
        assert_eq!(cfg.sharing.pair_port, 4715);
        assert_eq!(cfg.audio.profile, "opus-balanced");

        for sec in ["psk", "pin", "paired", "PAIRED", "PIN"] {
            cfg.set_dotted("sharing.security", sec).unwrap();
            assert_eq!(cfg.sharing.security, "psk");
            assert!(is_paired_security_mode(sec));
        }

        for profile in VALID_AUDIO_PROFILES {
            cfg.set_dotted("audio.profile", profile).unwrap();
            assert_eq!(cfg.audio.profile, *profile);
        }
        assert!(cfg.set_dotted("audio.profile", "mp3-invalid").is_err());

        cfg.set_dotted("sharing.v3_port", "4724").unwrap();
        cfg.set_dotted("sharing.pair_port", "4725").unwrap();
        cfg.set_dotted("sharing.rtp_port", "4726").unwrap();
        assert_eq!(cfg.sharing.v3_port, 4724);
        assert_eq!(cfg.sharing.pair_port, 4725);
        assert_eq!(cfg.sharing.rtp_port, 4726);
    }

    #[test]
    fn test_rtp_port_default_backwards_compat_and_round_trip() {
        assert_eq!(DEFAULT_RTP_PORT, 4716);
        let default_cfg = Config::default();
        assert_eq!(default_cfg.sharing.rtp_port, DEFAULT_RTP_PORT);

        // Existing config.toml omitting sharing.rtp_port deserializes with DEFAULT_RTP_PORT.
        let dir = tempfile::tempdir().unwrap();
        let legacy_file = dir.path().join("legacy_sharing.toml");
        fs::write(
            &legacy_file,
            "[sharing]\nenabled = true\nport = 4713\nv3_port = 4714\npair_port = 4715\nsecurity = \"psk\"\n",
        )
        .unwrap();
        let mut loaded = Config::load(Some(&legacy_file)).unwrap();
        assert_eq!(loaded.sharing.rtp_port, DEFAULT_RTP_PORT);

        // Zero rtp_port normalizes back to DEFAULT_RTP_PORT.
        loaded.sharing.rtp_port = 0;
        loaded.normalize().unwrap();
        assert_eq!(loaded.sharing.rtp_port, DEFAULT_RTP_PORT);

        // Custom rtp_port round-trips through save/load and dotted accessors.
        loaded.set_dotted("sharing.rtp_port", "4816").unwrap();
        assert_eq!(
            loaded.get_dotted("sharing.rtp_port").unwrap(),
            serde_json::json!(4816)
        );
        loaded.save(None).unwrap();

        let reloaded = Config::load(Some(&legacy_file)).unwrap();
        assert_eq!(reloaded.sharing.rtp_port, 4816);
    }

    #[test]
    fn test_web_broadcast_config_backwards_compat_normalize_and_round_trip() {
        assert_eq!(DEFAULT_WEB_PORT, 4717);
        assert_eq!(DEFAULT_WEBRTC_PORT, 4718);
        assert_eq!(DEFAULT_WEB_MAX_CLIENTS, 8);

        let default_cfg = Config::default();
        assert!(!default_cfg.sharing.web_enabled);
        assert_eq!(default_cfg.sharing.web_port, DEFAULT_WEB_PORT);
        assert_eq!(default_cfg.sharing.webrtc_port, DEFAULT_WEBRTC_PORT);
        assert!(default_cfg.sharing.web_require_token);
        assert!(default_cfg.sharing.web_keep_local);
        assert!(!default_cfg.sharing.web_adb_reverse);
        assert_eq!(default_cfg.sharing.web_max_clients, DEFAULT_WEB_MAX_CLIENTS);

        // Existing config.toml omitting sharing.web_* fields deserializes with defaults.
        let dir = tempfile::tempdir().unwrap();
        let legacy_file = dir.path().join("legacy_web.toml");
        fs::write(
            &legacy_file,
            "[sharing]\nenabled = true\nport = 4713\nv3_port = 4714\npair_port = 4715\nsecurity = \"psk\"\n",
        )
        .unwrap();
        let mut loaded = Config::load(Some(&legacy_file)).unwrap();
        assert!(!loaded.sharing.web_enabled);
        assert_eq!(loaded.sharing.web_port, DEFAULT_WEB_PORT);
        assert_eq!(loaded.sharing.webrtc_port, DEFAULT_WEBRTC_PORT);
        assert!(loaded.sharing.web_require_token);
        assert!(loaded.sharing.web_keep_local);
        assert!(!loaded.sharing.web_adb_reverse);
        assert_eq!(loaded.sharing.web_max_clients, DEFAULT_WEB_MAX_CLIENTS);

        // Zero ports reset to defaults and web_max_clients clamps to [1..=32].
        loaded.sharing.web_port = 0;
        loaded.sharing.webrtc_port = 0;
        loaded.sharing.web_max_clients = 0;
        loaded.normalize().unwrap();
        assert_eq!(loaded.sharing.web_port, DEFAULT_WEB_PORT);
        assert_eq!(loaded.sharing.webrtc_port, DEFAULT_WEBRTC_PORT);
        assert_eq!(loaded.sharing.web_max_clients, 1);

        loaded.sharing.web_max_clients = 99;
        loaded.normalize().unwrap();
        assert_eq!(loaded.sharing.web_max_clients, 32);

        loaded.sharing.web_max_clients = 16;
        loaded.normalize().unwrap();
        assert_eq!(loaded.sharing.web_max_clients, 16);

        // Dotted accessors & save/reload round-trip.
        loaded.set_dotted("sharing.web_enabled", "true").unwrap();
        loaded.set_dotted("sharing.web_port", "4817").unwrap();
        loaded.set_dotted("sharing.webrtc_port", "4818").unwrap();
        loaded
            .set_dotted("sharing.web_require_token", "false")
            .unwrap();
        loaded
            .set_dotted("sharing.web_keep_local", "false")
            .unwrap();
        loaded
            .set_dotted("sharing.web_adb_reverse", "true")
            .unwrap();
        loaded.set_dotted("sharing.web_max_clients", "64").unwrap();
        assert_eq!(loaded.sharing.web_max_clients, 32);
        loaded.save(None).unwrap();

        let reloaded = Config::load(Some(&legacy_file)).unwrap();
        assert!(reloaded.sharing.web_enabled);
        assert_eq!(reloaded.sharing.web_port, 4817);
        assert_eq!(reloaded.sharing.webrtc_port, 4818);
        assert!(!reloaded.sharing.web_require_token);
        assert!(!reloaded.sharing.web_keep_local);
        assert!(reloaded.sharing.web_adb_reverse);
        assert_eq!(reloaded.sharing.web_max_clients, 32);
    }

    #[test]
    fn test_android_bluetooth_policy_default_backwards_compat_and_validation() {
        let default_cfg = Config::default();
        assert_eq!(
            default_cfg.android.bluetooth_policy,
            DEFAULT_ANDROID_BLUETOOTH_POLICY
        );

        let dir = tempfile::tempdir().unwrap();
        let legacy_file = dir.path().join("legacy_android.toml");
        fs::write(&legacy_file, "[android]\ndefault_source = \"output\"\n").unwrap();
        let mut loaded = Config::load(Some(&legacy_file)).unwrap();
        assert_eq!(loaded.android.bluetooth_policy, "pause_and_resume");

        for policy in VALID_ANDROID_BLUETOOTH_POLICIES {
            loaded
                .set_dotted("android.bluetooth_policy", &policy.to_uppercase())
                .unwrap();
            assert_eq!(loaded.android.bluetooth_policy, *policy);
        }

        loaded.android.bluetooth_policy = "   ".to_string();
        loaded.normalize().unwrap();
        assert_eq!(loaded.android.bluetooth_policy, "pause_and_resume");

        assert!(loaded
            .set_dotted("android.bluetooth_policy", "invalid_policy")
            .is_err());
    }
}

//! Android Bluetooth audio state detection from `dumpsys audio`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BluetoothAudioState {
    pub connected: bool,
    pub device_name: String,
    pub profile: String,
}

impl BluetoothAudioState {
    pub fn display_label(&self) -> String {
        let trimmed = self.device_name.trim();
        if trimmed.is_empty() {
            "Bluetooth headphones".to_string()
        } else {
            trimmed.to_string()
        }
    }
}

/// Returns `true` when the given Android audio capture source is affected by Bluetooth
/// headphone preemption (`output` / "All Phone Audio", which uses `REMOTE_SUBMIX`).
/// `playback` ("App Playback") and `mic*` / `as_mic` sessions are unaffected.
pub fn is_bluetooth_affected_source(source: &str, as_mic: bool) -> bool {
    !as_mic && {
        let s = source.trim();
        s.is_empty() || s.eq_ignore_ascii_case("output")
    }
}

fn is_bt_media_output_type(kind: &str) -> bool {
    matches!(
        kind,
        "bt_a2dp"
            | "bt_a2dp_hp"
            | "bt_a2dp_spk"
            | "ble_headset"
            | "ble_speaker"
            | "ble_broadcast"
            | "hearing_aid"
    )
}

fn is_bt_stream_route_type(kind: &str) -> bool {
    is_bt_media_output_type(kind) || matches!(kind, "bt_sco" | "bt_sco_hs" | "bt_sco_carkit")
}

/// Parse `adb shell dumpsys audio` output to detect connected/active Bluetooth audio output devices.
///
/// Ignores permanent placeholder SCO entries (e.g. `type:0x10 (bt_sco) ... addr:XX:XX:XX:XX:00:00`)
/// and input devices (`type & 0x8000_0000 != 0`) inside `Connected devices:`.
pub fn parse_dumpsys_audio_bluetooth(output: &str) -> BluetoothAudioState {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        None,
        ConnectedDevices,
        ApmConnectedDevice,
        StreamMusic,
    }

    let mut section = Section::None;
    let mut connected = false;
    let mut device_name = String::new();
    let mut profile = String::new();
    let mut active_comm_name = String::new();

    for line in output.lines() {
        let trimmed = line.trim();

        if trimmed == "Connected devices:" {
            section = Section::ConnectedDevices;
            continue;
        }
        if trimmed == "APM Connected device (A2DP sink only):" {
            section = Section::ApmConnectedDevice;
            continue;
        }
        if trimmed == "- STREAM_MUSIC:" || trimmed.starts_with("- STREAM_MUSIC (") {
            section = Section::StreamMusic;
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("Active communication device:") {
            let rest_lower = rest.to_ascii_lowercase();
            if rest_lower.contains("role:output") {
                if let Some(type_pos) = rest.find("type:") {
                    let after_type = &rest[type_pos + 5..];
                    let kind = after_type
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if is_bt_stream_route_type(&kind) {
                        if let Some(name_pos) = rest.find("name:") {
                            let after_name = &rest[name_pos + 5..];
                            let end_pos = after_name
                                .find(" profiles:")
                                .or_else(|| after_name.find(" addr:"))
                                .unwrap_or(after_name.len());
                            let candidate = after_name[..end_pos].trim();
                            if !candidate.is_empty() {
                                active_comm_name = candidate.to_string();
                            }
                        }
                    }
                }
            }
        }

        match section {
            Section::ConnectedDevices => {
                if trimmed.is_empty() || !trimmed.starts_with('[') {
                    section = Section::None;
                    continue;
                }
                if !trimmed.starts_with("[DeviceInfo:") {
                    continue;
                }
                let Some(type_pos) = trimmed.find("type:0x") else {
                    continue;
                };
                let after_hex = &trimmed[type_pos + 7..];
                let hex_end = after_hex
                    .find(|c: char| !c.is_ascii_hexdigit())
                    .unwrap_or(after_hex.len());
                let hex_str = &after_hex[..hex_end];
                if let Ok(code) = u32::from_str_radix(hex_str, 16) {
                    if code & 0x8000_0000 != 0 {
                        // Input device (e.g., 0x80000008 bt_sco_hs mic) — ignore.
                        continue;
                    }
                }
                let after_code = &after_hex[hex_end..];
                let Some(lp) = after_code.find('(') else {
                    continue;
                };
                let Some(rp) = after_code[lp + 1..].find(')') else {
                    continue;
                };
                let kind = after_code[lp + 1..lp + 1 + rp].trim().to_ascii_lowercase();
                if !is_bt_media_output_type(&kind) {
                    continue;
                }
                connected = true;
                if profile.is_empty() {
                    profile = kind;
                }
                if let Some(name_pos) = trimmed.find("name:") {
                    let after_name = &trimmed[name_pos + 5..];
                    let candidate = match after_name.find(" addr:") {
                        Some(addr_pos) => after_name[..addr_pos].trim(),
                        None => after_name.trim_end_matches(']').trim(),
                    };
                    if !candidate.is_empty() && device_name.is_empty() {
                        device_name = candidate.to_string();
                    }
                }
            }
            Section::ApmConnectedDevice => {
                if trimmed.is_empty() {
                    section = Section::None;
                    continue;
                }
                for kind in [
                    "bt_a2dp",
                    "bt_a2dp_hp",
                    "bt_a2dp_spk",
                    "ble_headset",
                    "ble_speaker",
                    "ble_broadcast",
                    "hearing_aid",
                ] {
                    let needle = format!("({kind})");
                    if trimmed.to_ascii_lowercase().contains(&needle) {
                        connected = true;
                        if profile.is_empty() {
                            profile = kind.to_string();
                        }
                        break;
                    }
                }
            }
            Section::StreamMusic => {
                if trimmed.is_empty() || trimmed.starts_with("- STREAM_") {
                    section = Section::None;
                    continue;
                }
                if let Some(devs_str) = trimmed.strip_prefix("Devices:") {
                    for raw_tok in devs_str.split([',', ' ', '\t']) {
                        let tok = raw_tok.trim();
                        if tok.is_empty() {
                            continue;
                        }
                        let kind = tok.split('(').next().unwrap_or(tok).to_ascii_lowercase();
                        if is_bt_stream_route_type(&kind) {
                            connected = true;
                            if profile.is_empty() {
                                profile = kind;
                            }
                            break;
                        }
                    }
                }
            }
            Section::None => {}
        }
    }

    if connected && device_name.is_empty() && !active_comm_name.is_empty() {
        device_name = active_comm_name;
    }

    BluetoothAudioState {
        connected,
        device_name,
        profile,
    }
}


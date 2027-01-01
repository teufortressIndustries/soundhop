//! Android ADB wireless mDNS service discovery (`_adb-tls-connect._tcp`, `_adb._tcp`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::constants::{ADB_MDNS_TCP_SERVICE_TYPE, ADB_MDNS_TLS_CONNECT_SERVICE_TYPE};
use crate::util::{
    is_own_non_loopback_ip, is_private_address, lock_or_recover, select_best_peer_ip,
};

use super::{AndroidError, DiscoveredAdbDevice};

pub fn parse_adb_mdns_service_info(info: &ServiceInfo) -> Option<DiscoveredAdbDevice> {
    let port = info.get_port();
    if port == 0 {
        return None;
    }
    let host = select_best_peer_ip(info.get_addresses())?;
    if !is_private_address(&host) || is_own_non_loopback_ip(&host) {
        return None;
    }
    let service_type = info.get_type().to_string();
    let tls = service_type == ADB_MDNS_TLS_CONNECT_SERVICE_TYPE;
    let raw_full = info.get_fullname();
    let name = raw_full
        .strip_suffix(&format!(".{service_type}"))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| info.get_hostname().trim_end_matches('.'))
        .to_string();
    Some(DiscoveredAdbDevice {
        name,
        host,
        port,
        service_type,
        tls,
    })
}

pub fn parse_adb_mdns_services_output(stdout: &str) -> Vec<DiscoveredAdbDevice> {
    let mut devices = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("List of discovered") {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let name = parts[0].to_string();
        let raw_service = parts[1];
        let endpoint = parts[2];
        let service_type = if raw_service.contains("_adb-tls-connect._tcp") {
            ADB_MDNS_TLS_CONNECT_SERVICE_TYPE.to_string()
        } else if raw_service.contains("_adb._tcp") {
            ADB_MDNS_TCP_SERVICE_TYPE.to_string()
        } else {
            continue;
        };
        let Some((host, port_str)) = endpoint.rsplit_once(':') else {
            continue;
        };
        let host = host.trim_matches(|c| c == '[' || c == ']');
        let Ok(port) = port_str.parse::<u16>() else {
            continue;
        };
        if port == 0 || !is_private_address(host) || is_own_non_loopback_ip(host) {
            continue;
        }
        let tls = service_type == ADB_MDNS_TLS_CONNECT_SERVICE_TYPE;
        devices.push(DiscoveredAdbDevice {
            name,
            host: host.to_string(),
            port,
            service_type,
            tls,
        });
    }
    devices
}

/// Background mDNS browser for wireless Android ADB endpoints
/// (`_adb-tls-connect._tcp.local.` and `_adb._tcp.local.`).
pub struct AdbMdnsBrowser {
    devices: Arc<Mutex<BTreeMap<String, DiscoveredAdbDevice>>>,
    stop_flag: Arc<AtomicBool>,
    daemon: Mutex<Option<ServiceDaemon>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Default for AdbMdnsBrowser {
    fn default() -> Self {
        Self::new()
    }
}

impl AdbMdnsBrowser {
    pub fn new() -> Self {
        Self {
            devices: Arc::new(Mutex::new(BTreeMap::new())),
            stop_flag: Arc::new(AtomicBool::new(false)),
            daemon: Mutex::new(None),
            threads: Mutex::new(Vec::new()),
        }
    }

    pub fn start(&self) -> Result<(), AndroidError> {
        self.stop();
        self.stop_flag.store(false, Ordering::SeqCst);
        let mdns = ServiceDaemon::new().map_err(|e| {
            AndroidError::Message(format!("Failed to start Android ADB mDNS browser: {e}"))
        })?;
        let mut handles = Vec::new();
        for svc_type in [ADB_MDNS_TLS_CONNECT_SERVICE_TYPE, ADB_MDNS_TCP_SERVICE_TYPE] {
            if let Ok(receiver) = mdns.browse(svc_type) {
                let stop = Arc::clone(&self.stop_flag);
                let map = Arc::clone(&self.devices);
                let handle = thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        match receiver.recv_timeout(Duration::from_millis(250)) {
                            Ok(ServiceEvent::ServiceResolved(info)) => {
                                if let Some(dev) = parse_adb_mdns_service_info(&info) {
                                    lock_or_recover(&map).insert(dev.endpoint(), dev);
                                }
                            }
                            Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                                lock_or_recover(&map).retain(|_, d| !fullname.starts_with(&d.name));
                            }
                            _ => {}
                        }
                    }
                });
                handles.push(handle);
            }
        }
        *lock_or_recover(&self.daemon) = Some(mdns);
        *lock_or_recover(&self.threads) = handles;
        Ok(())
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(mdns) = lock_or_recover(&self.daemon).take() {
            let _ = mdns.shutdown();
        }
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *lock_or_recover(&self.threads));
        for h in handles {
            let _ = h.join();
        }
    }

    pub fn record_device(&self, dev: DiscoveredAdbDevice) {
        lock_or_recover(&self.devices).insert(dev.endpoint(), dev);
    }

    pub fn devices(&self) -> Vec<DiscoveredAdbDevice> {
        lock_or_recover(&self.devices).values().cloned().collect()
    }
}

impl Drop for AdbMdnsBrowser {
    fn drop(&mut self) {
        self.stop();
    }
}


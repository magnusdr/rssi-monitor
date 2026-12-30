use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub monitor: MonitorConfig,
    pub target: TargetConfig,
    pub server: ServerConfig,
    pub external: ExternalConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorConfig {
    pub sample_interval_ms: u32,
    pub wifi_poll_ms: u32,
    pub identity_poll_ms: u32,
    pub report_refresh_ms: u64,
    pub live_window_ms: u64,
    pub retention_hours: u32,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            sample_interval_ms: 1000,
            wifi_poll_ms: 2000,
            identity_poll_ms: 60_000,
            report_refresh_ms: 300_000,
            live_window_ms: 300_000,
            retention_hours: 24,
        }
    }
}

impl MonitorConfig {
    pub fn probe_timeout_ms(&self) -> u32 {
        (self.sample_interval_ms.saturating_mul(4)).clamp(250, 1000)
    }

    pub fn window_fill(&self) -> u64 {
        self.live_window_ms.max(60_000)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TargetConfig {
    pub wan: WanTargetConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct WanTargetConfig {
    pub host: String,
    pub label: String,
    pub expected_rtt_ms: f64,
    pub initial_verify_probes: u32,
}

impl Default for WanTargetConfig {
    fn default() -> Self {
        Self {
            host: "1.1.1.1".to_string(),
            label: "WAN / remote target".to_string(),
            expected_rtt_ms: 25.0,
            initial_verify_probes: 5,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub bind_ipv6: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalConfig {
    pub unifi_enabled: bool,
    pub openwrt_enabled: bool,
}

impl Config {
    pub fn validate(&mut self) -> Result<(), String> {
        let allowed = [100u32, 250, 500, 1000];
        if !allowed.contains(&self.monitor.sample_interval_ms) {
            return Err(format!(
                "monitor.sample_interval_ms must be one of {:?}",
                allowed
            ));
        }
        self.monitor.wifi_poll_ms = self.monitor.wifi_poll_ms.clamp(1000, 30_000);
        self.monitor.identity_poll_ms = self.monitor.identity_poll_ms.clamp(10_000, 3_600_000);
        self.monitor.report_refresh_ms = self.monitor.report_refresh_ms.clamp(30_000, 86_400_000);
        self.monitor.live_window_ms = self.monitor.live_window_ms.clamp(60_000, 3_600_000);
        self.monitor.retention_hours = self.monitor.retention_hours.clamp(1, 72);
        if self.target.wan.host.trim().is_empty() {
            return Err("target.wan.host must not be empty".into());
        }
        if !(1.0..=2000.0).contains(&self.target.wan.expected_rtt_ms) {
            return Err("target.wan.expected_rtt_ms must be between 1 and 2000".into());
        }
        self.target.wan.initial_verify_probes = self.target.wan.initial_verify_probes.clamp(1, 50);
        Ok(())
    }

    pub fn load_or_default(path: &Path) -> Result<(Self, bool), String> {
        if !path.exists() {
            let mut cfg = Config::default();
            cfg.validate()?;
            cfg.save(path)?;
            return Ok((cfg, true));
        }
        let raw =
            std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let mut cfg: Config =
            toml::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
        cfg.validate()?;
        Ok((cfg, false))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let text = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))
    }

    pub fn config_hash(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(toml::to_string(self).unwrap_or_default().as_bytes());
        hex16(&h.finalize()[..8])
    }
}

fn hex16(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

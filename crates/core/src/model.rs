use serde::{Deserialize, Serialize};

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TargetRole {
    #[default]
    Gateway,
    Wan,
}

impl TargetRole {
    pub const ALL: [TargetRole; 2] = [TargetRole::Gateway, TargetRole::Wan];

    pub fn as_i64(self) -> i64 {
        match self {
            TargetRole::Gateway => 0,
            TargetRole::Wan => 1,
        }
    }

    pub fn from_i64(v: i64) -> Option<Self> {
        match v {
            0 => Some(TargetRole::Gateway),
            1 => Some(TargetRole::Wan),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TargetRole::Gateway => "Gateway",
            TargetRole::Wan => "WAN",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            TargetRole::Gateway => "gw",
            TargetRole::Wan => "wan",
        }
    }

    pub fn index(self) -> usize {
        self.as_i64() as usize
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Reply,
    Timeout,
    Unreachable,
    NoRoute,
    #[default]
    LocalError,
}

impl Outcome {
    pub fn as_i64(self) -> i64 {
        match self {
            Outcome::Reply => 0,
            Outcome::Timeout => 1,
            Outcome::Unreachable => 2,
            Outcome::NoRoute => 3,
            Outcome::LocalError => 4,
        }
    }

    pub fn from_i64(v: i64) -> Option<Self> {
        match v {
            0 => Some(Outcome::Reply),
            1 => Some(Outcome::Timeout),
            2 => Some(Outcome::Unreachable),
            3 => Some(Outcome::NoRoute),
            4 => Some(Outcome::LocalError),
            _ => None,
        }
    }

    /// Lost / outage samples: counted in the loss and burst denominators.
    pub fn is_lost(self) -> bool {
        matches!(
            self,
            Outcome::Timeout | Outcome::Unreachable | Outcome::NoRoute
        )
    }

    /// Local probe errors / deliberately skipped ticks: data gaps, not packet loss.
    pub fn is_gap(self) -> bool {
        matches!(self, Outcome::LocalError)
    }
}

#[derive(Clone, Debug)]
pub struct ProbeSample {
    pub target: TargetRole,
    pub route_epoch_id: i64,
    pub seq: u64,
    pub ts_utc_ms: i64,
    pub sent_mono_us: u64,
    pub rtt_us: Option<u32>,
    pub outcome: Outcome,
}

impl ProbeSample {
    pub fn gap(
        target: TargetRole,
        route_epoch_id: i64,
        seq: u64,
        ts_utc_ms: i64,
        sent_mono_us: u64,
    ) -> Self {
        Self {
            target,
            route_epoch_id,
            seq,
            ts_utc_ms,
            sent_mono_us,
            rtt_us: None,
            outcome: Outcome::LocalError,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkSource {
    WlanApi,
    Unifi,
    OpenWrt,
    Snmp,
    Cli,
}

impl LinkSource {
    pub fn as_i64(self) -> i64 {
        match self {
            LinkSource::WlanApi => 0,
            LinkSource::Unifi => 1,
            LinkSource::OpenWrt => 2,
            LinkSource::Snmp => 3,
            LinkSource::Cli => 4,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LinkSource::WlanApi => "wlanapi",
            LinkSource::Unifi => "unifi",
            LinkSource::OpenWrt => "openwrt",
            LinkSource::Snmp => "snmp",
            LinkSource::Cli => "netsh",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkSourceMask {
    Native,
    Derived,
    Estimated,
    External,
    Cli,
    Unavailable,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LinkSample {
    pub ts_utc_ms: i64,
    pub source: Option<LinkSource>,
    pub if_guid: Option<String>,
    pub connected: bool,
    pub ssid: Option<String>,
    pub bssid: Option<String>,
    pub band: Option<String>,
    pub channel: Option<u32>,
    pub width_mhz: Option<u32>,
    pub phy_type: Option<String>,
    pub rssi_dbm: Option<i16>,
    pub quality_pct: Option<u8>,
    pub snr_db: Option<f32>,
    pub noise_dbm: Option<f32>,
    pub tx_rate_kbps: Option<u32>,
    pub rx_rate_kbps: Option<u32>,
    pub retry_delta: Option<u32>,
    pub tx_frames_delta: Option<u32>,
    pub channel_busy_pct: Option<f32>,
    /// Bitmask of fields whose values came from an external/non-native source.
    pub source_mask: u32,
    /// True when this Wi-Fi interface is the physical underlay of the active route.
    pub underlay_wifi: bool,
}

impl LinkSample {
    pub fn disconnected(underlay_wifi: bool) -> Self {
        Self {
            connected: false,
            underlay_wifi,
            ..Default::default()
        }
    }
}

pub const SRC_RSSI_FROM_QUALITY: u32 = 1 << 0;
pub const SRC_WIDTH_DERIVED: u32 = 1 << 1;
pub const SRC_RETRY_DERIVED: u32 = 1 << 2;
pub const SRC_SNR_EXTERNAL: u32 = 1 << 3;
pub const SRC_BUSY_EXTERNAL: u32 = 1 << 4;
pub const SRC_IDENTITY_LOCATION_GATED: u32 = 1 << 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectivityState {
    Warming,
    Online,
    Degraded,
    Offline,
    Paused,
}

impl ConnectivityState {
    pub fn label(self) -> &'static str {
        match self {
            ConnectivityState::Warming => "Warming up",
            ConnectivityState::Online => "Online",
            ConnectivityState::Degraded => "Degraded",
            ConnectivityState::Offline => "Offline",
            ConnectivityState::Paused => "Paused",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct RouteEpochRow {
    pub id: i64,
    pub session_id: i64,
    pub started_utc_ms: i64,
    pub target: TargetRole,
    pub target_label: String,
    pub target_addr: String,
    pub next_hop: Option<String>,
    pub src_addr: Option<String>,
    pub if_index: u32,
    pub if_alias: String,
    pub if_type: u32,
    pub verified: bool,
}

#[derive(Clone, Debug, Default)]
pub struct MonitorEvent {
    pub ts_utc_ms: i64,
    pub kind: String,
    pub detail: Option<String>,
}

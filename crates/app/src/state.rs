use netquality_core::model::ConnectivityState;
use netquality_core::score::ScoreResult;

#[derive(Clone, Debug)]
pub struct LiveSnapshot {
    #[allow(dead_code)]
    pub captured_at_utc_ms: i64,
    pub state: ConnectivityState,
    pub score: Option<ScoreResult>,
    pub gateway_p99_us: Option<u32>,
    pub wan_p99_us: Option<u32>,
    pub loss_pct: Option<f64>,
    pub rssi_dbm: Option<i16>,
    pub wan_verified: bool,
    pub gateway_filtered: bool,
    pub route_text: Option<String>,
    pub underlay_wifi: bool,
    pub is_vpn: bool,
    #[allow(dead_code)]
    pub paused: bool,
}

impl Default for LiveSnapshot {
    fn default() -> Self {
        Self {
            captured_at_utc_ms: 0,
            state: ConnectivityState::Warming,
            score: None,
            gateway_p99_us: None,
            wan_p99_us: None,
            loss_pct: None,
            rssi_dbm: None,
            wan_verified: false,
            gateway_filtered: false,
            route_text: None,
            underlay_wifi: false,
            is_vpn: false,
            paused: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ReportShared {
    pub generation: u64,
    pub built_at_utc_ms: Option<i64>,
    pub url: Option<String>,
    pub last_error: Option<String>,
    pub building: bool,
    pub token: Option<String>,
    pub port: Option<u16>,
}

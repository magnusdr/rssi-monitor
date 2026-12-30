//! Native Wi-Fi sampler using wlanapi.dll.
//!
//! Strategy:
//! 1. Try `wlan_intf_opcode_realtime_connection_quality` (newer Windows 11,
//!    location-free). The windows 0.101 bindings do not expose its structs, so
//!    it is queried by opcode and the returned bytes are parsed with explicit
//!    offset/size checks.
//! 2. Fall back to `wlan_intf_opcode_rssi` for RSSI every poll.
//! 3. Refresh identity / quality / rates via `current_connection` at
//!    `identity_poll_ms`, backing off on ERROR_ACCESS_DENIED (location).
//! 4. Query PHY statistics for retry/tx counter deltas whenever supported.

use std::ffi::c_void;
use std::ptr;

use windows::core::GUID;
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::NetworkManagement::WiFi::{
    wlan_interface_state_connected, wlan_intf_opcode_channel_number,
    wlan_intf_opcode_current_connection, wlan_intf_opcode_rssi, wlan_intf_opcode_statistics,
    WlanEnumInterfaces, WlanFreeMemory, WlanOpenHandle, WlanQueryInterface, DOT11_SSID,
    WLAN_CONNECTION_ATTRIBUTES, WLAN_INTERFACE_STATE, WLAN_INTF_OPCODE,
};

use netquality_core::model::{
    LinkSample, LinkSource, SRC_IDENTITY_LOCATION_GATED, SRC_RETRY_DERIVED, SRC_RSSI_FROM_QUALITY,
};

/// Aligned copy of memory returned by WlanQueryInterface.
struct RawBuf {
    words: Vec<u64>,
    len: usize,
}

impl RawBuf {
    fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.words.as_ptr() as *const u8, self.len) }
    }
    fn ptr(&self) -> *const u8 {
        self.words.as_ptr() as *const u8
    }
}

const OPCODE_REALTIME_QUALITY: WLAN_INTF_OPCODE = WLAN_INTF_OPCODE(19);
const ERR_ACCESS_DENIED: u32 = 5;
const ERR_INVALID_PARAMETER: u32 = 87;
const ERR_NOT_SUPPORTED: u32 = 50;

struct WlanMem(*mut c_void);
impl Drop for WlanMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WlanFreeMemory(self.0) };
        }
    }
}

#[derive(Clone, Debug, Default)]
struct CachedIdentity {
    ssid: Option<String>,
    bssid: Option<String>,
    phy_type: Option<String>,
    quality_pct: Option<u8>,
    tx_rate_kbps: Option<u32>,
    rx_rate_kbps: Option<u32>,
    channel_hint: Option<u32>,
    freq_mhz: Option<u32>,
}

#[derive(Clone, Debug)]
struct WifiIf {
    guid: GUID,
    state: WLAN_INTERFACE_STATE,
}

#[derive(Clone, Debug)]
struct Counters {
    tx: u64,
    retry: u64,
}

pub struct WifiMonitor {
    handle: HANDLE,
    identity: CachedIdentity,
    identity_next_ms: i64,
    identity_backoff_ms: i64,
    realtime_supported: Option<bool>,
    prev_counters: Option<Counters>,
    prev_connected: Option<bool>,
}

impl WifiMonitor {
    pub fn open() -> Result<Self, String> {
        let mut handle = HANDLE::default();
        let mut negotiated = 0u32;
        let code = unsafe { WlanOpenHandle(2, None, &mut negotiated, &mut handle) };
        if code != ERROR_SUCCESS.0 {
            return Err(format!("WlanOpenHandle failed ({code})"));
        }
        Ok(Self {
            handle,
            identity: CachedIdentity::default(),
            identity_next_ms: 0,
            identity_backoff_ms: 0,
            realtime_supported: None,
            prev_counters: None,
            prev_connected: None,
        })
    }

    /// Poll one snapshot. `underlay_wifi` is whether the active egress route is Wi-Fi.
    pub fn poll(
        &mut self,
        now_ms: i64,
        wifi_poll_ms: u32,
        identity_poll_ms: u32,
        underlay_wifi: bool,
    ) -> LinkSample {
        let mut sample = LinkSample {
            ts_utc_ms: now_ms,
            source: Some(LinkSource::WlanApi),
            underlay_wifi,
            ..Default::default()
        };

        let interfaces = match self.list_interfaces() {
            Some(v) => v,
            None => {
                sample.connected = false;
                self.reset_counters();
                return sample;
            }
        };
        let Some(chosen) = interfaces
            .iter()
            .find(|i| i.state == wlan_interface_state_connected)
            .or_else(|| interfaces.first())
        else {
            sample.connected = false;
            self.reset_counters();
            return sample;
        };
        sample.if_guid = Some(guid_string(&chosen.guid));

        if chosen.state != wlan_interface_state_connected {
            sample.connected = false;
            self.prev_connected = Some(false);
            self.prev_counters = None;
            return sample;
        }
        sample.connected = true;
        if self.prev_connected == Some(false) || self.prev_connected.is_none() {
            // Reconnect can change identity; allow an immediate identity refresh if due.
            if self.identity_next_ms == 0 {
                self.identity_next_ms = 0;
            }
        }
        self.prev_connected = Some(true);

        // 1) Location-free realtime quality.
        let mut got_realtime = false;
        if self.realtime_supported != Some(false) {
            match self.query_realtime(&chosen.guid) {
                Ok(rt) => {
                    self.realtime_supported = Some(true);
                    got_realtime = true;
                    sample.quality_pct = rt.quality_pct;
                    sample.rssi_dbm = rt
                        .rssi_dbm
                        .map(|v| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16);
                    sample.tx_rate_kbps = rt.tx_rate_kbps;
                    sample.rx_rate_kbps = rt.rx_rate_kbps;
                    sample.band = rt.freq_mhz.and_then(band_from_freq).map(str::to_string);
                    sample.width_mhz = rt.width_mhz;
                    sample.channel = self.query_channel(&chosen.guid).or_else(|| {
                        rt.freq_mhz
                            .and_then(|f| rt.primary_channel_hint.or_else(|| channel_from_freq(f)))
                    });
                    sample.phy_type = rt.phy_type.clone();
                }
                Err(code) if code == ERR_INVALID_PARAMETER || code == ERR_NOT_SUPPORTED => {
                    self.realtime_supported = Some(false);
                }
                Err(_) => {}
            }
        }

        // Refresh cached identity/quality/rates periodically, or when realtime gave nothing.
        if now_ms >= self.identity_next_ms || (!got_realtime && self.identity.quality_pct.is_none())
        {
            self.refresh_identity(&chosen.guid, now_ms, identity_poll_ms, underlay_wifi);
            self.identity_next_ms = now_ms + identity_poll_ms as i64;
            let _ = wifi_poll_ms;
        }

        // 2) RSSI fallback.
        if sample.rssi_dbm.is_none() {
            sample.rssi_dbm = self
                .query_rssi(&chosen.guid)
                .map(|v| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16);
        }

        // Fill fields from cache when realtime is absent.
        if sample.quality_pct.is_none() {
            sample.quality_pct = self.identity.quality_pct;
        }
        if sample.tx_rate_kbps.is_none() {
            sample.tx_rate_kbps = self.identity.tx_rate_kbps;
        }
        if sample.rx_rate_kbps.is_none() {
            sample.rx_rate_kbps = self.identity.rx_rate_kbps;
        }
        if sample.phy_type.is_none() {
            sample.phy_type = self.identity.phy_type.clone();
        }
        if sample.band.is_none() {
            sample.band = self
                .identity
                .freq_mhz
                .and_then(band_from_freq)
                .map(str::to_string);
        }
        if sample.channel.is_none() {
            sample.channel = self
                .identity
                .channel_hint
                .or_else(|| self.identity.freq_mhz.and_then(channel_from_freq));
        }
        sample.ssid = self.identity.ssid.clone();
        sample.bssid = self.identity.bssid.clone();

        // Last-resort RSSI from driver quality percentage.
        if sample.rssi_dbm.is_none() {
            if let Some(q) = sample.quality_pct {
                sample.rssi_dbm = Some(((q as i32) / 2 - 100).clamp(-100, -30) as i16);
                sample.source_mask |= SRC_RSSI_FROM_QUALITY;
            }
        }

        // 3) PHY counter deltas for retry proxy.
        let counters = self.query_counters(&chosen.guid);
        if let (Some(cur), Some(prev)) = (counters.as_ref(), self.prev_counters.as_ref()) {
            if cur.tx >= prev.tx && cur.retry >= prev.retry {
                let d_tx = cur.tx - prev.tx;
                let d_retry = cur.retry - prev.retry;
                if d_tx > 0 || d_retry > 0 {
                    sample.tx_frames_delta = Some(d_tx.min(u32::MAX as u64) as u32);
                    sample.retry_delta = Some(d_retry.min(u32::MAX as u64) as u32);
                    sample.source_mask |= SRC_RETRY_DERIVED;
                }
            }
        }
        if counters.is_some() {
            self.prev_counters = counters;
        } else {
            self.prev_counters = None;
        }

        sample
    }

    fn reset_counters(&mut self) {
        self.prev_counters = None;
        self.prev_connected = Some(false);
    }

    fn list_interfaces(&self) -> Option<Vec<WifiIf>> {
        let mut list_ptr: *mut windows::Win32::NetworkManagement::WiFi::WLAN_INTERFACE_INFO_LIST =
            ptr::null_mut();
        let code = unsafe { WlanEnumInterfaces(self.handle, None, &mut list_ptr) };
        if code != ERROR_SUCCESS.0 || list_ptr.is_null() {
            return None;
        }
        let _mem = WlanMem(list_ptr.cast());
        let list = unsafe { &*list_ptr };
        let n = list.dwNumberOfItems as usize;
        let infos = unsafe { std::slice::from_raw_parts(list.InterfaceInfo.as_ptr(), n) };
        let mut out = Vec::with_capacity(n);
        for info in infos {
            out.push(WifiIf {
                guid: info.InterfaceGuid,
                state: info.isState,
            });
        }
        Some(out)
    }

    fn query_raw(&self, guid: &GUID, opcode: WLAN_INTF_OPCODE) -> Result<RawBuf, u32> {
        let mut size = 0u32;
        let mut data: *mut c_void = ptr::null_mut();
        let code = unsafe {
            WlanQueryInterface(self.handle, guid, opcode, None, &mut size, &mut data, None)
        };
        if code != ERROR_SUCCESS.0 {
            return Err(code);
        }
        if data.is_null() || size == 0 {
            return Err(ERR_INVALID_PARAMETER);
        }
        let _mem = WlanMem(data);
        let len = size as usize;
        let mut words = vec![0u64; len.div_ceil(8)];
        unsafe {
            ptr::copy_nonoverlapping(data as *const u8, words.as_mut_ptr() as *mut u8, len);
        }
        Ok(RawBuf { words, len })
    }

    fn query_realtime(&self, guid: &GUID) -> Result<RealtimeQuality, u32> {
        let rb = self.query_raw(guid, OPCODE_REALTIME_QUALITY)?;
        let b = rb.bytes();
        if b.len() < 40 {
            return Err(ERR_INVALID_PARAMETER);
        }
        let phy = read_u32(b, 0).unwrap_or(0);
        let quality = read_u32(b, 4).unwrap_or(0).min(100) as u8;
        let rx = read_u32(b, 8).unwrap_or(0);
        let tx = read_u32(b, 12).unwrap_or(0);
        let num_links = read_u32(b, 20).unwrap_or(0);
        let mut rssi = None;
        let mut freq = None;
        let mut width = None;
        if num_links > 0 && b.len() >= 28 {
            freq = read_u32(b, 28).map(normalize_freq_mhz);
            let bw = read_u32(b, 32).unwrap_or(0);
            width = (bw > 0 && bw <= 320).then_some(bw);
            rssi = read_i32(b, 36);
        }
        Ok(RealtimeQuality {
            phy_type: phy_name(phy),
            quality_pct: Some(quality),
            tx_rate_kbps: (tx > 0).then_some(tx),
            rx_rate_kbps: (rx > 0).then_some(rx),
            rssi_dbm: rssi,
            freq_mhz: freq,
            width_mhz: width,
            primary_channel_hint: None,
        })
    }

    fn query_rssi(&self, guid: &GUID) -> Option<i32> {
        let rb = self.query_raw(guid, wlan_intf_opcode_rssi).ok()?;
        read_i32(rb.bytes(), 0)
    }

    fn query_channel(&self, guid: &GUID) -> Option<u32> {
        let rb = self.query_raw(guid, wlan_intf_opcode_channel_number).ok()?;
        let ch = read_u32(rb.bytes(), 0)?;
        (ch > 0).then_some(ch)
    }

    fn query_counters(&self, guid: &GUID) -> Option<Counters> {
        let rb = self.query_raw(guid, wlan_intf_opcode_statistics).ok()?;
        let b = rb.bytes();
        if b.len() < 224 {
            return None;
        }
        let n = read_u32(b, 216)? as usize;
        if n == 0 || n > 64 {
            return None;
        }
        let needed = 224 + n * 144;
        if b.len() < needed {
            return None;
        }
        let mut tx = 0u64;
        let mut retry = 0u64;
        for i in 0..n {
            let base = 224 + i * 144;
            tx = tx.saturating_add(read_u64(b, base)?);
            retry = retry.saturating_add(read_u64(b, base + 24)?);
        }
        if tx == 0 && retry == 0 {
            None
        } else {
            Some(Counters { tx, retry })
        }
    }

    fn refresh_identity(
        &mut self,
        guid: &GUID,
        now_ms: i64,
        identity_poll_ms: u32,
        _underlay: bool,
    ) {
        let rb = match self.query_raw(guid, wlan_intf_opcode_current_connection) {
            Ok(b) => b,
            Err(code) => {
                if code == ERR_ACCESS_DENIED {
                    self.identity_backoff_ms =
                        (self.identity_backoff_ms.max(60_000) * 2).min(900_000);
                    self.identity_next_ms = now_ms + self.identity_backoff_ms;
                } else {
                    self.identity_backoff_ms = 0;
                    self.identity_next_ms = now_ms + identity_poll_ms as i64;
                }
                return;
            }
        };
        self.identity_backoff_ms = 0;
        if rb.len < std::mem::size_of::<WLAN_CONNECTION_ATTRIBUTES>() {
            return;
        }
        // RawBuf is u64-aligned, so this cast satisfies WLAN_CONNECTION_ATTRIBUTES alignment.
        let conn = unsafe { &*(rb.ptr() as *const WLAN_CONNECTION_ATTRIBUTES) };
        let assoc = &conn.wlanAssociationAttributes;
        self.identity.ssid = Some(ssid_to_string(&assoc.dot11Ssid));
        self.identity.bssid = Some(format_bssid(&assoc.dot11Bssid));
        self.identity.quality_pct = Some(assoc.wlanSignalQuality.min(100) as u8);
        let rx = assoc.ulRxRate;
        let tx = assoc.ulTxRate;
        self.identity.rx_rate_kbps = (rx > 0).then_some(rx);
        self.identity.tx_rate_kbps = (tx > 0).then_some(tx);
        self.identity.phy_type = phy_name(assoc.dot11PhyType.0 as u32);
        self.identity.channel_hint = self.query_channel(guid);
        self.identity.freq_mhz = None;
        let _ = SRC_IDENTITY_LOCATION_GATED;
    }
}

impl Drop for WifiMonitor {
    fn drop(&mut self) {
        let _ =
            unsafe { windows::Win32::NetworkManagement::WiFi::WlanCloseHandle(self.handle, None) };
    }
}

#[derive(Clone, Debug)]
struct RealtimeQuality {
    phy_type: Option<String>,
    quality_pct: Option<u8>,
    tx_rate_kbps: Option<u32>,
    rx_rate_kbps: Option<u32>,
    rssi_dbm: Option<i32>,
    freq_mhz: Option<u32>,
    width_mhz: Option<u32>,
    primary_channel_hint: Option<u32>,
}

fn read_u32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_i32(b: &[u8], off: usize) -> Option<i32> {
    read_u32(b, off).map(|v| v as i32)
}

fn read_u64(b: &[u8], off: usize) -> Option<u64> {
    let s = b.get(off..off + 8)?;
    Some(u64::from_ne_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn normalize_freq_mhz(v: u32) -> u32 {
    if v >= 100_000 {
        v / 1000
    } else {
        v
    }
}

fn band_from_freq(freq_mhz: u32) -> Option<&'static str> {
    match freq_mhz {
        2400..=2500 => Some("2.4"),
        4900..=5920 => Some("5"),
        5925..=7125 => Some("6"),
        _ => None,
    }
}

fn channel_from_freq(freq_mhz: u32) -> Option<u32> {
    match freq_mhz {
        2412..=2484 => Some((freq_mhz - 2407) / 5),
        5000..=5895 => Some((freq_mhz - 5000) / 5),
        5955..=7115 => Some((freq_mhz - 5950) / 5),
        _ => None,
    }
}

fn phy_name(v: u32) -> Option<String> {
    let s = match v {
        1 => "FHSS",
        2 => "DSSS",
        3 => "IR",
        4 => "OFDM",
        5 => "HR-DSSS",
        6 => "ERP",
        7 => "802.11n",
        8 => "802.11ac",
        9 => "802.11ad",
        10 => "802.11ax",
        11 => "802.11be",
        _ => return None,
    };
    Some(s.to_string())
}

fn ssid_to_string(ssid: &DOT11_SSID) -> String {
    let len = (ssid.uSSIDLength as usize).min(ssid.ucSSID.len());
    let bytes = &ssid.ucSSID[..len];
    if bytes.is_empty() {
        "<hidden>".into()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn format_bssid(b: &[u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5]
    )
}

fn guid_string(g: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7]
    )
}

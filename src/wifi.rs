//! Live Wi-Fi RSSI sampling via the Windows WLAN API (`wlanapi.dll`).
//!
//! The current connection gives us the associated BSSID and Windows' own
//! signal-quality percentage. `WlanGetNetworkBssList` then gives us the raw
//! RSSI in dBm for the associated access point (`lRssi`), which is what the
//! tray icon and HUD display.

use std::ffi::c_void;
use std::ptr;

use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::NetworkManagement::WiFi::*;

/// A single snapshot of the active Wi-Fi connection.
#[derive(Debug, Clone, Default)]
pub struct WifiSample {
    pub connected: bool,
    pub interface_name: String,
    pub ssid: String,
    pub rssi_dbm: Option<i32>,
    /// Windows signal quality, 0..=100 (matches `netsh wlan show interfaces` "Signal").
    pub quality_pct: u32,
    pub channel: Option<u32>,
    pub band: Option<&'static str>,
    pub bssid: Option<[u8; 6]>,
    pub rx_rate_mbps: Option<u32>,
    pub tx_rate_mbps: Option<u32>,
    pub error: Option<String>,
}

impl WifiSample {
    pub fn disconnected(interface_name: impl Into<String>, error: Option<String>) -> Self {
        Self {
            interface_name: interface_name.into(),
            error,
            ..Default::default()
        }
    }

    /// 0..=4 signal bars derived directly from dBm.
    pub fn bars(&self) -> u32 {
        let Some(dbm) = self.rssi_dbm else {
            return 0;
        };
        if dbm >= -55 {
            4
        } else if dbm >= -65 {
            3
        } else if dbm >= -75 {
            2
        } else if dbm >= -85 {
            1
        } else {
            0
        }
    }

    /// A compact, human-readable summary for the tray tooltip.
    pub fn tooltip(&self) -> String {
        let mut lines = Vec::new();
        if !self.connected {
            lines.push("Wi-Fi: not connected".to_string());
            if let Some(err) = &self.error {
                lines.push(truncate(err, 60));
            }
            return lines.join("\n");
        }

        let signal = match self.rssi_dbm {
            Some(dbm) => format!("{dbm} dBm"),
            None => "-- dBm".to_string(),
        };
        lines.push(format!("Wi-Fi: {signal}  ({}%)", self.quality_pct));

        let mut details = truncate(&self.ssid, 28);
        if let (Some(band), Some(ch)) = (self.band, self.channel) {
            details.push_str(&format!("  •  {band} Ch {ch}"));
        }
        lines.push(details);
        lines.join("\n")
    }

    /// Multi-line plain-text details for the "Copy details" menu item.
    pub fn details_text(&self) -> String {
        if !self.connected {
            return match &self.error {
                Some(err) => format!("Wi-Fi: not connected ({err})"),
                None => "Wi-Fi: not connected".to_string(),
            };
        }
        let mut out = format!(
            "SSID: {}\nRSSI: {}\nSignal quality: {}%\n",
            self.ssid,
            self.rssi_dbm
                .map(|d| format!("{d} dBm"))
                .unwrap_or_else(|| "unavailable".into()),
            self.quality_pct
        );
        if let Some(band) = self.band {
            out.push_str(&format!("Band: {band}\n"));
        }
        if let Some(ch) = self.channel {
            out.push_str(&format!("Channel: {ch}\n"));
        }
        if let Some(bssid) = self.bssid {
            out.push_str(&format!(
                "BSSID: {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}\n",
                bssid[0], bssid[1], bssid[2], bssid[3], bssid[4], bssid[5]
            ));
        }
        if let Some(rate) = self.rx_rate_mbps {
            out.push_str(&format!("RX rate: {rate} Mbps\n"));
        }
        if let Some(rate) = self.tx_rate_mbps {
            out.push_str(&format!("TX rate: {rate} Mbps\n"));
        }
        out.push_str(&format!("Interface: {}", self.interface_name));
        out
    }
}

/// RAII wrapper for memory allocated by `WlanFreeMemory`.
struct WlanMem(*mut c_void);

impl Drop for WlanMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WlanFreeMemory(self.0) };
        }
    }
}

/// Client handle for `wlanapi.dll`. Kept open for the lifetime of the app.
pub struct WifiMonitor {
    handle: HANDLE,
}

impl WifiMonitor {
    pub fn open() -> Result<Self, String> {
        let mut handle = HANDLE::default();
        let mut negotiated = 0u32;
        // Request client version 2 (Windows Vista+).
        let code = unsafe { WlanOpenHandle(2, None, &mut negotiated, &mut handle) };
        if code != ERROR_SUCCESS.0 {
            return Err(format!("WlanOpenHandle failed (Win32 error {code})"));
        }
        Ok(Self { handle })
    }

    pub fn sample(&self) -> WifiSample {
        let mut if_list = ptr::null_mut();
        let code = unsafe { WlanEnumInterfaces(self.handle, None, &mut if_list) };
        if code != ERROR_SUCCESS.0 {
            return WifiSample::disconnected(
                "",
                Some(format!("WlanEnumInterfaces failed ({code})")),
            );
        }
        let _if_mem = WlanMem(if_list.cast());
        let list = unsafe { &*if_list };
        let count = list.dwNumberOfItems as usize;
        if count == 0 {
            return WifiSample::disconnected("", Some("No Wi-Fi adapter found".into()));
        }
        let interfaces =
            unsafe { std::slice::from_raw_parts(list.InterfaceInfo.as_ptr(), count) };

        // Prefer the connected interface, otherwise report the first one.
        let chosen = interfaces
            .iter()
            .find(|i| i.isState == wlan_interface_state_connected)
            .unwrap_or(&interfaces[0]);

        let name = utf16_to_string(&chosen.strInterfaceDescription);
        if chosen.isState != wlan_interface_state_connected {
            return WifiSample::disconnected(name, None);
        }

        // Query the current association (SSID, BSSID, signal quality, rates).
        let mut data_size = 0u32;
        let mut data = ptr::null_mut();
        let code = unsafe {
            WlanQueryInterface(
                self.handle,
                &chosen.InterfaceGuid,
                wlan_intf_opcode_current_connection,
                None,
                &mut data_size,
                &mut data,
                None,
            )
        };
        if code != ERROR_SUCCESS.0 {
            return WifiSample::disconnected(
                name,
                Some(format!("WlanQueryInterface failed ({code})")),
            );
        }
        let _conn_mem = WlanMem(data);
        if data.is_null() || (data_size as usize) < std::mem::size_of::<WLAN_CONNECTION_ATTRIBUTES>() {
            return WifiSample::disconnected(name, Some("Short connection data".into()));
        }
        let conn = unsafe { &*data.cast::<WLAN_CONNECTION_ATTRIBUTES>() };
        let assoc = &conn.wlanAssociationAttributes;
        let ssid = ssid_to_string(&assoc.dot11Ssid);
        let quality = assoc.wlanSignalQuality.min(100);

        let mut sample = WifiSample {
            connected: true,
            interface_name: name,
            ssid,
            rssi_dbm: None,
            quality_pct: quality,
            channel: None,
            band: None,
            bssid: Some(assoc.dot11Bssid),
            rx_rate_mbps: (assoc.ulRxRate > 0).then_some(assoc.ulRxRate / 1000),
            tx_rate_mbps: (assoc.ulTxRate > 0).then_some(assoc.ulTxRate / 1000),
            error: None,
        };

        // Look up the associated AP in the BSS list to get the raw dBm value.
        // Query all BSSs on this interface and match by BSSID: filtering by SSID
        // returns an empty list on some drivers.
        let mut bss_list = ptr::null_mut();
        let code = unsafe {
            WlanGetNetworkBssList(
                self.handle,
                &chosen.InterfaceGuid,
                None,
                assoc.dot11BssType,
                false,
                None,
                &mut bss_list,
            )
        };
        if code == ERROR_SUCCESS.0 && !bss_list.is_null() {
            let _bss_mem = WlanMem(bss_list.cast());
            let bss = unsafe { &*bss_list };
            let entries = unsafe {
                std::slice::from_raw_parts(
                    bss.wlanBssEntries.as_ptr(),
                    bss.dwNumberOfItems as usize,
                )
            };
            if let Some(entry) = entries
                .iter()
                .find(|e| e.dot11Bssid == assoc.dot11Bssid)
            {
                sample.rssi_dbm = Some(entry.lRssi);
                let freq_mhz = entry.ulChCenterFrequency / 1000;
                sample.channel = frequency_to_channel(freq_mhz);
                sample.band = frequency_to_band(freq_mhz);
            }
        }

        // Fallback: Windows computes signal quality roughly as (dBm + 100) * 2.
        if sample.rssi_dbm.is_none() {
            sample.rssi_dbm = Some((quality as i32 / 2) - 100);
        }

        sample
    }
}

impl Drop for WifiMonitor {
    fn drop(&mut self) {
        unsafe { WlanCloseHandle(self.handle, None) };
    }
}

fn ssid_to_string(ssid: &DOT11_SSID) -> String {
    let len = (ssid.uSSIDLength as usize).min(ssid.ucSSID.len());
    let bytes = &ssid.ucSSID[..len];
    if bytes.is_empty() {
        "<hidden>".to_string()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn utf16_to_string(chars: &[u16]) -> String {
    let len = chars.iter().position(|&c| c == 0).unwrap_or(chars.len());
    String::from_utf16_lossy(&chars[..len])
}

fn frequency_to_band(freq_mhz: u32) -> Option<&'static str> {
    match freq_mhz {
        2400..=3000 => Some("2.4 GHz"),
        5000..=5950 => Some("5 GHz"),
        5951..=7500 => Some("6 GHz"),
        0 => None,
        _ => Some("?"),
    }
}

fn frequency_to_channel(freq_mhz: u32) -> Option<u32> {
    match freq_mhz {
        2407..=2484 => Some((freq_mhz - 2407) / 5),
        5000..=5895 => Some((freq_mhz - 5000) / 5),
        5955..=7115 => Some((freq_mhz - 5950) / 5),
        _ => None,
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else {
        format!("{}…", &chars[..max_chars.saturating_sub(1)].iter().collect::<String>())
    }
}

//! Route, gateway and adapter discovery. IPv4 is the primary path in this MVP;
//! an IPv6-only route is reported as unavailable rather than guessed.

use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};

use windows::Win32::Foundation::WIN32_ERROR;
use windows::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GetBestRoute2, GET_ADAPTERS_ADDRESSES_FLAGS, IF_TYPE_IEEE80211,
    IF_TYPE_PPP, IF_TYPE_TUNNEL, IP_ADAPTER_ADDRESSES_LH, MIB_IPFORWARD_ROW2,
};
use windows::Win32::Networking::WinSock::{
    AF_INET, IN_ADDR, IN_ADDR_0, SOCKADDR_IN, SOCKADDR_INET,
};

const NO_ERROR: WIN32_ERROR = WIN32_ERROR(0);

#[derive(Clone, Debug)]
pub struct AdapterInfo {
    #[allow(dead_code)]
    pub if_index: u32,
    pub alias: String,
    pub if_type: u32,
    #[allow(dead_code)]
    pub mac: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteInfo {
    pub wan_ip: Ipv4Addr,
    pub gateway_ip: Option<Ipv4Addr>,
    pub local_ip: Option<Ipv4Addr>,
    pub if_index: u32,
    pub if_alias: String,
    pub if_type: u32,
    pub is_wifi: bool,
    pub is_vpn: bool,
    pub underlay_wifi: bool,
    pub key: String,
}

pub fn resolve_wan_v4(host: &str) -> Option<Ipv4Addr> {
    match resolve_wan_ip(host) {
        Some(IpAddr::V4(v4)) => Some(v4),
        _ => None,
    }
}

pub fn resolve_wan_ip(host: &str) -> Option<IpAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(ip);
    }
    let addrs = (host, 0u16).to_socket_addrs().ok()?;
    let mut v6 = None;
    for a in addrs {
        match a.ip() {
            IpAddr::V4(_) => return Some(a.ip()),
            IpAddr::V6(v) => {
                if v6.is_none() {
                    v6 = Some(IpAddr::V6(v));
                }
            }
        }
    }
    v6
}

fn to_sockaddr_in(ip: Ipv4Addr) -> SOCKADDR_INET {
    let sin = SOCKADDR_IN {
        sin_family: AF_INET,
        sin_port: 0,
        sin_addr: IN_ADDR {
            S_un: IN_ADDR_0 {
                S_addr: u32::from_ne_bytes(ip.octets()),
            },
        },
        sin_zero: [0; 8],
    };
    SOCKADDR_INET { Ipv4: sin }
}

fn from_sockaddr_in(sa: &SOCKADDR_INET) -> Option<Ipv4Addr> {
    let family = unsafe { sa.si_family };
    if family != AF_INET {
        return None;
    }
    let addr = unsafe { sa.Ipv4.sin_addr.S_un.S_addr };
    Some(Ipv4Addr::from(addr.to_ne_bytes()))
}

pub fn adapter_info(if_index: u32) -> Option<AdapterInfo> {
    unsafe {
        let mut size: u32 = 16 * 1024;
        let mut buf: Vec<u64> = Vec::new();
        let mut first = true;
        loop {
            buf.resize((size as usize).div_ceil(8) + 1, 0);
            let ptr = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            let ret = GetAdaptersAddresses(
                AF_INET.0 as u32,
                GET_ADAPTERS_ADDRESSES_FLAGS(0),
                None,
                Some(ptr),
                &mut size,
            );
            if ret == 0 {
                let mut cur = ptr;
                while !cur.is_null() {
                    let a = &*cur;
                    let idx = a.Anonymous1.Anonymous.IfIndex;
                    if idx == if_index {
                        let alias = pwstr_to_string(a.FriendlyName);
                        let len = (a.PhysicalAddressLength as usize).min(8);
                        let mac = if len > 0 {
                            Some(crate::util::hex(&a.PhysicalAddress[..len]))
                        } else {
                            None
                        };
                        return Some(AdapterInfo {
                            if_index: idx,
                            alias,
                            if_type: a.IfType,
                            mac,
                        });
                    }
                    cur = a.Next;
                }
                return None;
            }
            // ERROR_BUFFER_OVERFLOW = 111
            if ret == 111 && first {
                first = false;
                continue;
            }
            return None;
        }
    }
}

unsafe fn pwstr_to_string(p: windows::core::PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *p.0.add(len) != 0 {
        len += 1;
        if len > 1024 {
            break;
        }
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p.0, len))
}

pub fn resolve_route(wan: Ipv4Addr) -> Option<RouteInfo> {
    unsafe {
        let dest = to_sockaddr_in(wan);
        let mut route = MIB_IPFORWARD_ROW2::default();
        let mut src = SOCKADDR_INET::default();
        let ret = GetBestRoute2(None, 0, None, &dest, 0, &mut route, &mut src);
        if ret != NO_ERROR {
            return None;
        }
        let if_index = route.InterfaceIndex;
        let gateway_ip = from_sockaddr_in(&route.NextHop).filter(|ip| !ip.is_unspecified());
        let local_ip = from_sockaddr_in(&src).filter(|ip| !ip.is_unspecified());
        let adapter = adapter_info(if_index);
        let (if_alias, if_type) = adapter
            .map(|a| (a.alias, a.if_type))
            .unwrap_or_else(|| ("Unknown adapter".into(), 0));
        let is_wifi = if_type == IF_TYPE_IEEE80211;
        let is_vpn = matches!(if_type, IF_TYPE_PPP | IF_TYPE_TUNNEL);
        // VPN underlay detection is deliberately conservative in this MVP:
        // a VPN route never gets Wi-Fi credit unless an underlay lookup proves it.
        let underlay_wifi = is_wifi && !is_vpn;
        let key = format!(
            "{}|{}|{}|{}|{}",
            wan,
            gateway_ip.map(|g| g.to_string()).unwrap_or_default(),
            local_ip.map(|l| l.to_string()).unwrap_or_default(),
            if_index,
            if_alias
        );
        Some(RouteInfo {
            wan_ip: wan,
            gateway_ip,
            local_ip,
            if_index,
            if_alias,
            if_type,
            is_wifi,
            is_vpn,
            underlay_wifi,
            key,
        })
    }
}

#[allow(dead_code)]
fn _assert_size() -> usize {
    size_of::<MIB_IPFORWARD_ROW2>()
}

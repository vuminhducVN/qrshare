use super::transport::recv_wait;
use anyhow::{anyhow, Result};
use rand::rngs::OsRng;
use rand::RngCore;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_RESPONSE: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

#[derive(Debug, Clone, Copy)]
pub struct StunNatProbe {
    pub public_endpoint: SocketAddr,
    pub is_symmetric_nat: bool,
}

/// Queries two distinct STUN servers from the EXACT SAME `socket` to detect both:
/// 1) External public IPv4:port, and
/// 2) Whether this router is Cone NAT (`port1 == port2`) vs Symmetric NAT (`port1 != port2`).
pub fn probe_public_nat(socket: &UdpSocket) -> Result<StunNatProbe> {
    let ep1 = query_single_stun(socket, "stun.cloudflare.com:3478");
    let ep2 = query_single_stun(socket, "stun.l.google.com:19302")
        .or_else(|_| query_single_stun(socket, "stun1.l.google.com:19302"));

    match (ep1, ep2) {
        (Ok(a), Ok(b)) => Ok(StunNatProbe {
            public_endpoint: a,
            is_symmetric_nat: a.port() != b.port(),
        }),
        (Ok(a), Err(_)) => Ok(StunNatProbe {
            public_endpoint: a,
            is_symmetric_nat: false,
        }),
        (Err(_), Ok(b)) => Ok(StunNatProbe {
            public_endpoint: b,
            is_symmetric_nat: false,
        }),
        (Err(e), Err(_)) => Err(e),
    }
}

fn query_single_stun(socket: &UdpSocket, server: &str) -> Result<SocketAddr> {
    let addrs: Vec<SocketAddr> = server
        .to_socket_addrs()?
        .filter(|a| a.is_ipv4())
        .collect();
    let target = *addrs.first().ok_or_else(|| anyhow!("No IPv4 for STUN"))?;

    let mut tx_id = [0u8; 12];
    OsRng.fill_bytes(&mut tx_id);

    let mut req = [0u8; 20];
    req[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    req[2..4].copy_from_slice(&0u16.to_be_bytes());
    req[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    req[8..20].copy_from_slice(&tx_id);

    socket.send_to(&req, target)?;

    let mut buf = [0u8; 512];
    let end = Instant::now() + Duration::from_millis(650);
    while Instant::now() < end {
        let Some((n, _)) = recv_wait(socket, &mut buf, end - Instant::now()) else { continue };
        if let Some(mapped) = parse_stun_response(&buf[..n], &tx_id) {
            return Ok(mapped);
        }
    }
    Err(anyhow!("Không nhận được phản hồi STUN từ {}", server))
}

/// The address used for the default route (no packet is actually sent).
fn default_route_ipv4() -> Option<Ipv4Addr> {
    ["8.8.8.8:80", "1.1.1.1:80", "192.168.1.1:80"].iter().find_map(|probe| {
        let s = UdpSocket::bind("0.0.0.0:0").ok()?;
        s.connect(probe).ok()?;
        match s.local_addr().ok()?.ip() {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
            _ => None,
        }
    })
}

/// IPv4 addresses other devices can reach, best first: real Ethernet/Wi-Fi with a gateway before
/// VPNs and virtual switches (Tailscale, Hyper-V, WSL, VirtualBox...).
#[cfg(windows)]
pub fn local_ipv4s() -> Vec<Ipv4Addr> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    const VIRTUAL: [&str; 12] = [
        "virtual", "vethernet", "hyper-v", "vmware", "virtualbox", "wsl", "tailscale", "zerotier", "radmin", "hamachi", "vpn", "tap-",
    ];
    let default = default_route_ipv4();
    let mut found: Vec<(i32, Ipv4Addr)> = Vec::new();
    unsafe {
        let mut len = 32 * 1024u32;
        let mut buf = vec![0u64; len as usize / 8];
        let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_SKIP_MULTICAST;
        let mut rc = 111;
        for _ in 0..3 {
            rc = GetAdaptersAddresses(AF_INET as u32, flags, std::ptr::null(), buf.as_mut_ptr() as *mut _, &mut len);
            if rc != 111 {
                break;
            }
            buf = vec![0u64; len as usize / 8 + 1];
        }
        let mut a = if rc == 0 { buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH } else { std::ptr::null() };
        while !a.is_null() {
            let ad = &*a;
            a = ad.Next;
            if ad.OperStatus != 1 || ad.IfType == 24 {
                continue; // down, or loopback
            }
            let text = |p: *const u16| {
                let mut n = 0;
                while !p.is_null() && *p.add(n) != 0 {
                    n += 1;
                }
                if n == 0 { String::new() } else { String::from_utf16_lossy(std::slice::from_raw_parts(p, n)).to_lowercase() }
            };
            let label = format!("{} {}", text(ad.FriendlyName), text(ad.Description));
            let real = matches!(ad.IfType, 6 | 71) && !VIRTUAL.iter().any(|v| label.contains(v));
            let mut u = ad.FirstUnicastAddress;
            while !u.is_null() {
                let ua = &*u;
                u = ua.Next;
                let sa = ua.Address.lpSockaddr as *const SOCKADDR_IN;
                if sa.is_null() || (*sa).sin_family != AF_INET {
                    continue;
                }
                let ip = Ipv4Addr::from(u32::from_be((*sa).sin_addr.S_un.S_addr));
                if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() {
                    continue;
                }
                let score = (real as i32) * 8
                    + (!ad.FirstGatewayAddress.is_null()) as i32 * 4
                    + (Some(ip) == default) as i32 * 2
                    + ip.is_private() as i32;
                found.push((-score, ip));
            }
        }
    }
    found.sort_by_key(|(s, _)| *s);
    let mut out: Vec<Ipv4Addr> = found.into_iter().map(|(_, ip)| ip).collect();
    if out.is_empty() {
        out.extend(default);
    }
    out
}

#[cfg(not(windows))]
pub fn local_ipv4s() -> Vec<Ipv4Addr> {
    default_route_ipv4().into_iter().collect()
}

/// Test runs with `QRS_WAN_ONLY` pretend that the other side is on a different network.
pub fn wan_only() -> bool {
    cfg!(feature = "devtest") && std::env::var_os("QRS_WAN_ONLY").is_some()
}

pub fn drop_local_endpoints(list: &mut Vec<String>) {
    if wan_only() {
        list.retain(|e| matches!(e.parse::<SocketAddr>(), Ok(SocketAddr::V4(a)) if !super::upnp::is_private_or_cgnat(*a.ip())));
    }
}

pub fn discover_lan_ipv4(local_port: u16) -> Vec<SocketAddr> {
    local_ipv4s().into_iter().take(6).map(|ip| SocketAddr::new(IpAddr::V4(ip), local_port)).collect()
}

fn parse_stun_response(buf: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if buf.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    let msg_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let cookie = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if msg_type != STUN_BINDING_RESPONSE || cookie != STUN_MAGIC_COOKIE {
        return None;
    }
    if &buf[8..20] != expected_tx_id {
        return None;
    }

    let end = (20 + msg_len).min(buf.len());
    let mut pos = 20;
    let mut fallback_mapped: Option<SocketAddr> = None;

    while pos + 4 <= end {
        let attr_type = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let attr_len = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 4;
        if pos + attr_len > end {
            break;
        }
        let val = &buf[pos..pos + attr_len];

        if attr_type == ATTR_XOR_MAPPED_ADDRESS && val.len() >= 8 && val[1] == 0x01 {
            let xport = u16::from_be_bytes([val[2], val[3]]) ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            let xip = u32::from_be_bytes([val[4], val[5], val[6], val[7]]) ^ STUN_MAGIC_COOKIE;
            let ip = Ipv4Addr::from(xip);
            return Some(SocketAddr::new(IpAddr::V4(ip), xport));
        }
        if attr_type == ATTR_MAPPED_ADDRESS && val.len() >= 8 && val[1] == 0x01 {
            let port = u16::from_be_bytes([val[2], val[3]]);
            let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
            fallback_mapped = Some(SocketAddr::new(IpAddr::V4(ip), port));
        }

        let padded = (attr_len + 3) & !3;
        pos += padded;
    }

    fallback_mapped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_xor_mapped_parse_works() {
        let tx = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let mut resp = vec![0u8; 32];
        resp[0..2].copy_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
        resp[2..4].copy_from_slice(&12u16.to_be_bytes());
        resp[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        resp[8..20].copy_from_slice(&tx);
        resp[20..22].copy_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        resp[22..24].copy_from_slice(&8u16.to_be_bytes());
        resp[24] = 0;
        resp[25] = 0x01;
        let port = 54321u16 ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
        let ip = u32::from(Ipv4Addr::new(203, 113, 10, 42)) ^ STUN_MAGIC_COOKIE;
        resp[26..28].copy_from_slice(&port.to_be_bytes());
        resp[28..32].copy_from_slice(&ip.to_be_bytes());

        let parsed = parse_stun_response(&resp, &tx).unwrap();
        assert_eq!(parsed, "203.113.10.42:54321".parse::<SocketAddr>().unwrap());
    }
}

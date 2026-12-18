use anyhow::{anyhow, Result};
use rand::rngs::OsRng;
use rand::RngCore;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::Duration;

const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_RESPONSE: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

#[allow(dead_code)]
const DEFAULT_STUN_SERVERS: &[&str] = &[
    "stun.cloudflare.com:3478",
    "stun.l.google.com:19302",
    "stun1.l.google.com:19302",
];

#[derive(Debug, Clone, Copy)]
pub struct StunNatProbe {
    pub public_endpoint: SocketAddr,
    pub is_symmetric_nat: bool,
}

/// Queries two distinct STUN servers from the EXACT SAME `socket` to detect both:
/// 1) External public IPv4:port, and
/// 2) Whether this router is Cone NAT (`port1 == port2`) vs Symmetric NAT (`port1 != port2`).
pub fn probe_public_nat(socket: &UdpSocket) -> Result<StunNatProbe> {
    let old_timeout = socket.read_timeout().ok().flatten();
    let _ = socket.set_read_timeout(Some(Duration::from_millis(650)));

    let ep1 = query_single_stun(socket, "stun.cloudflare.com:3478");
    let ep2 = query_single_stun(socket, "stun.l.google.com:19302")
        .or_else(|_| query_single_stun(socket, "stun1.l.google.com:19302"));

    let _ = socket.set_read_timeout(old_timeout);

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

#[allow(dead_code)]
pub fn discover_public_endpoint(socket: &UdpSocket) -> Result<SocketAddr> {
    let old_timeout = socket.read_timeout().ok().flatten();
    let _ = socket.set_read_timeout(Some(Duration::from_millis(650)));
    let mut result = Err(anyhow!("Không phản hồi từ máy chủ STUN"));
    for server in DEFAULT_STUN_SERVERS {
        if let Ok(mapped) = query_single_stun(socket, server) {
            result = Ok(mapped);
            break;
        }
    }
    let _ = socket.set_read_timeout(old_timeout);
    result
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
    for _ in 0..4 {
        let (n, _) = socket.recv_from(&mut buf)?;
        if let Some(mapped) = parse_stun_response(&buf[..n], &tx_id) {
            return Ok(mapped);
        }
    }
    Err(anyhow!("Không nhận được phản hồi STUN từ {}", server))
}

/// Discovers the machine's primary LAN IPv4 address (no packets actually sent on wire).
pub fn discover_lan_ipv4(local_port: u16) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for probe in &["8.8.8.8:80", "1.1.1.1:80"] {
        if let Ok(tmp) = UdpSocket::bind("0.0.0.0:0") {
            if tmp.connect(probe).is_ok() {
                if let Ok(local) = tmp.local_addr() {
                    if let IpAddr::V4(v4) = local.ip() {
                        if !v4.is_loopback() && !v4.is_unspecified() {
                            let ep = SocketAddr::new(IpAddr::V4(v4), local_port);
                            if !out.contains(&ep) {
                                out.push(ep);
                            }
                        }
                    }
                }
            }
        }
    }
    out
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

use super::crypto::{
    decrypt_signaling_blob, encrypt_signaling_blob, signaling_key, signaling_topic,
};
use super::stun::discover_lan_ipv4;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_os = "android"))]
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const LAN_DISCOVERY_PORT: u16 = 19555;
pub const LAN_DISCOVERY_PORT_END: u16 = 19558;
const PUBLIC_RENDEZVOUS_BASE: &str = "https://ntfy.sh/";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionOffer {
    pub session_id: String,
    pub viewer_name: String,
    pub viewer_pub_b64: String,
    pub viewer_endpoints: Vec<String>,
    #[serde(default)]
    pub viewer_symmetric_nat: bool,
    pub timestamp_sec: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionAnswer {
    pub session_id: String,
    pub host_name: String,
    pub host_pub_b64: String,
    pub host_endpoints: Vec<String>,
    #[serde(default)]
    pub host_symmetric_nat: bool,
    pub relay_endpoint: Option<String>,
    pub accepted: bool,
    pub reason: Option<String>,
}

/// Optional custom VPS Signaling/Relay URL (e.g. "http://1.2.3.4:19500").
/// When empty, uses built-in zero-config LAN UDP broadcast + encrypted WAN rendezvous.
#[derive(Debug, Clone, Default)]
pub struct SignalingConfig {
    pub custom_server_url: String,
}

impl SignalingConfig {
    pub fn has_custom_server(&self) -> bool {
        let s = self.custom_server_url.trim();
        s.starts_with("http://") || s.starts_with("https://")
    }

    pub fn relay_udp_endpoint(&self) -> Option<String> {
        let s = self.custom_server_url.trim();
        let rest = s.strip_prefix("http://").or_else(|| s.strip_prefix("https://"))?;
        let authority = rest.split('/').next()?.trim();
        if authority.is_empty() {
            return None;
        }
        if let Some((host, port_str)) = authority.rsplit_once(':') {
            if let Ok(p) = port_str.parse::<u16>() {
                return Some(format!("{}:{}", host, p.saturating_add(1)));
            }
        }
        Some(format!("{}:19501", authority))
    }
}

pub fn derive_relay_token(session_id: &str) -> [u8; 8] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"voltdesk-relay-v1:");
    h.update(session_id.as_bytes());
    let digest = h.finalize();
    let mut tok = [0u8; 8];
    tok.copy_from_slice(&digest[..8]);
    tok
}

pub fn now_unix_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Sends an encrypted offer over LAN broadcast (instant <5ms on same Wi-Fi).
pub fn send_lan_offer(id9: &str, password: &str, offer: &ConnectionOffer) -> Option<ConnectionAnswer> {
    let key = signaling_key(id9, password);
    let plain = serde_json::to_vec(offer).ok()?;
    let blob = encrypt_signaling_blob(&key, &plain).ok()?;

    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(60)));

    let mut pkt = Vec::with_capacity(6 + id9.len() + blob.len());
    pkt.extend_from_slice(b"VDLAN1");
    pkt.extend_from_slice(id9.as_bytes());
    pkt.push(b':');
    pkt.extend_from_slice(blob.as_bytes());

    let lan_addrs = discover_lan_ipv4(LAN_DISCOVERY_PORT);
    for port in LAN_DISCOVERY_PORT..=LAN_DISCOVERY_PORT_END {
        let _ = sock.send_to(&pkt, SocketAddr::from(([255, 255, 255, 255], port)));
        for lan_addr in &lan_addrs {
            if let IpAddr::V4(v4) = lan_addr.ip() {
                let o = v4.octets();
                let bcast = SocketAddr::from((Ipv4Addr::new(o[0], o[1], o[2], 255), port));
                let _ = sock.send_to(&pkt, bcast);
            }
        }
        let _ = sock.send_to(&pkt, SocketAddr::from(([127, 0, 0, 1], port)));
    }

    let deadline = Instant::now() + Duration::from_millis(320);
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                if n > 6 && &buf[0..6] == b"VDANS1" {
                    if let Ok(resp_b64) = std::str::from_utf8(&buf[6..n]) {
                        if let Some(dec) = decrypt_signaling_blob(&key, resp_b64) {
                            if let Ok(ans) = serde_json::from_slice::<ConnectionAnswer>(&dec) {
                                if ans.session_id == offer.session_id {
                                    return Some(ans);
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => {
                // On Windows, sending to an unbound local port triggers WSAECONNRESET (10054) on recv_from;
                // continue draining so we still catch the valid answer from whichever port replied!
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) {
                    continue;
                }
            }
        }
    }
    None
}

pub fn publish_wan_offer(
    cfg: &SignalingConfig,
    id9: &str,
    password: &str,
    offer: &ConnectionOffer,
) -> Result<()> {
    let key = signaling_key(id9, password);
    let plain = serde_json::to_vec(offer)?;
    let blob = encrypt_signaling_blob(&key, &plain)?;
    let topic = signaling_topic(id9, "offer");
    post_mailbox(cfg, &topic, &blob)
}

pub fn poll_wan_offers(
    cfg: &SignalingConfig,
    id9: &str,
    password: &str,
    since_sec: u64,
) -> Vec<ConnectionOffer> {
    let key = signaling_key(id9, password);
    let topic = signaling_topic(id9, "offer");
    let messages = poll_mailbox(cfg, &topic, since_sec, "30s");
    let mut out = Vec::new();
    for msg in messages {
        if let Some(plain) = decrypt_signaling_blob(&key, &msg) {
            if let Ok(offer) = serde_json::from_slice::<ConnectionOffer>(&plain) {
                out.push(offer);
            }
        }
    }
    out
}

pub fn publish_wan_answer(
    cfg: &SignalingConfig,
    id9: &str,
    password: &str,
    answer: &ConnectionAnswer,
) -> Result<()> {
    let key = signaling_key(id9, password);
    let plain = serde_json::to_vec(answer)?;
    let blob = encrypt_signaling_blob(&key, &plain)?;
    let topic = signaling_topic(id9, &format!("ans_{}", answer.session_id));
    post_mailbox(cfg, &topic, &blob)
}

pub fn poll_wan_answer(
    cfg: &SignalingConfig,
    id9: &str,
    password: &str,
    session_id: &str,
    since_sec: u64,
) -> Option<ConnectionAnswer> {
    let key = signaling_key(id9, password);
    let topic = signaling_topic(id9, &format!("ans_{}", session_id));
    let messages = poll_mailbox(cfg, &topic, since_sec, "60s");
    for msg in messages.into_iter().rev() {
        if let Some(plain) = decrypt_signaling_blob(&key, &msg) {
            if let Ok(ans) = serde_json::from_slice::<ConnectionAnswer>(&plain) {
                if ans.session_id == session_id {
                    return Some(ans);
                }
            }
        }
    }
    None
}

/// Host real-time HTTPS streaming listener on public `ntfy.sh`.
pub fn stream_wan_offers<F>(id9: &str, shutdown: &AtomicBool, mut on_blob: F) -> Result<()>
where
    F: FnMut(String) -> bool,
{
    let topic = signaling_topic(id9, "offer");
    let url = format!("{}{}/json?since=30s", PUBLIC_RENDEZVOUS_BASE, topic);
    let agent = build_streaming_agent(65)?;

    let resp = agent
        .get(&url)
        .call()
        .map_err(|e| anyhow!("Signaling stream failed: {}", e))?;

    if resp.status() < 200 || resp.status() >= 300 {
        return Err(anyhow!("Signaling stream HTTP {}", resp.status()));
    }

    let reader = BufReader::new(resp.into_reader());
    for line_res in reader.lines() {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        let line = match line_res {
            Ok(l) => l,
            Err(e) => return Err(anyhow!("Stream read ended: {}", e)),
        };
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
            if val.get("event").and_then(|v| v.as_str()) == Some("message") {
                if let Some(m) = val.get("message").and_then(|v| v.as_str()) {
                    if !on_blob(m.to_string()) {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn wait_for_wan_answer(
    cfg: &SignalingConfig,
    id9: &str,
    password: &str,
    session_id: &str,
    since_sec: u64,
    stop: &AtomicBool,
    timeout: Duration,
) -> Option<ConnectionAnswer> {
    if cfg.has_custom_server() {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
            if let Some(ans) = poll_wan_answer(cfg, id9, password, session_id, since_sec) {
                return Some(ans);
            }
            std::thread::sleep(Duration::from_millis(350));
        }
        return None;
    }

    let key = signaling_key(id9, password);
    let topic = signaling_topic(id9, &format!("ans_{}", session_id));
    let url = format!("{}{}/json?since=60s", PUBLIC_RENDEZVOUS_BASE, topic);
    let agent = build_streaming_agent(timeout.as_secs().max(5)).ok()?;
    let resp = agent.get(&url).call().ok()?;
    let reader = BufReader::new(resp.into_reader());
    let deadline = Instant::now() + timeout;

    for line_res in reader.lines() {
        if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
            break;
        }
        let Ok(line) = line_res else {
            break;
        };
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
            if val.get("event").and_then(|v| v.as_str()) == Some("message") {
                if let Some(m) = val.get("message").and_then(|v| v.as_str()) {
                    if let Some(plain) = decrypt_signaling_blob(&key, m) {
                        if let Ok(ans) = serde_json::from_slice::<ConnectionAnswer>(&plain) {
                            if ans.session_id == session_id {
                                return Some(ans);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(not(target_os = "android"))]
fn tls_agent_builder() -> Result<ureq::AgentBuilder> {
    let tls = native_tls::TlsConnector::new()
        .map_err(|e| anyhow!("Windows TLS init failed: {}", e))?;
    Ok(ureq::AgentBuilder::new().tls_connector(Arc::new(tls)))
}

/// Android: ureq's built-in rustls (no OpenSSL on the phone).
#[cfg(target_os = "android")]
fn tls_agent_builder() -> Result<ureq::AgentBuilder> {
    Ok(ureq::AgentBuilder::new())
}

fn build_http_agent(timeout_secs: u64) -> Result<ureq::Agent> {
    Ok(tls_agent_builder()?
        .timeout(Duration::from_secs(timeout_secs))
        .build())
}

fn build_streaming_agent(read_timeout_secs: u64) -> Result<ureq::Agent> {
    Ok(tls_agent_builder()?
        .timeout_connect(Duration::from_secs(8))
        .timeout_read(Duration::from_secs(read_timeout_secs))
        .build())
}

fn post_mailbox(cfg: &SignalingConfig, topic: &str, payload: &str) -> Result<()> {
    let agent = build_http_agent(8)?;
    let url = if cfg.has_custom_server() {
        format!("{}/sig/{}", cfg.custom_server_url.trim_end_matches('/'), topic)
    } else {
        format!("{}{}", PUBLIC_RENDEZVOUS_BASE, topic)
    };

    let resp = agent
        .post(&url)
        .set("Content-Type", "text/plain; charset=utf-8")
        .send_string(payload)
        .map_err(|e| anyhow!("Signaling POST failed: {}", e))?;

    if resp.status() < 200 || resp.status() >= 300 {
        return Err(anyhow!("Signaling HTTP {}", resp.status()));
    }
    Ok(())
}

fn poll_mailbox(cfg: &SignalingConfig, topic: &str, since_sec: u64, relative_window: &str) -> Vec<String> {
    let agent = match build_http_agent(6) {
        Ok(a) => a,
        Err(_) => return Vec::new(),
    };

    if cfg.has_custom_server() {
        let url = format!(
            "{}/sig/{}?since={}",
            cfg.custom_server_url.trim_end_matches('/'),
            topic,
            since_sec
        );
        if let Ok(resp) = agent.get(&url).call() {
            if let Ok(list) = resp.into_json::<Vec<String>>() {
                return list;
            }
        }
        return Vec::new();
    }

    let url = format!(
        "{}{}/json?poll=1&since={}",
        PUBLIC_RENDEZVOUS_BASE, topic, relative_window
    );
    let mut results = Vec::new();
    if let Ok(resp) = agent.get(&url).call() {
        if let Ok(body) = resp.into_string() {
            for line in body.lines() {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
                    if val.get("event").and_then(|v| v.as_str()) == Some("message") {
                        if let Some(m) = val.get("message").and_then(|v| v.as_str()) {
                            results.push(m.to_string());
                        }
                    }
                }
            }
        }
    }
    results
}

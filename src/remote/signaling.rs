use super::crypto::{
    decrypt_signaling_blob, encrypt_signaling_blob, signaling_key, signaling_topic,
};
use super::stun::discover_lan_ipv4;
use super::transport::recv_wait;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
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

/// What came back for a connection request.
pub enum OfferReply {
    Answer(ConnectionAnswer),
    WrongPassword,
    /// Too many wrong passwords, the other PC ignores us for a minute.
    LockedOut,
    Nothing,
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

/// Sends an encrypted offer over LAN broadcast (a few ms on the same Wi-Fi). Broadcasts get lost
/// easily on Wi-Fi, so the request goes out up to four times.
pub fn send_lan_offer(id9: &str, password: &str, offer: &ConnectionOffer) -> OfferReply {
    if super::stun::wan_only() {
        return OfferReply::Nothing;
    }
    let key = signaling_key(id9, password);
    let Some(blob) = serde_json::to_vec(offer).ok().and_then(|p| encrypt_signaling_blob(&key, &p).ok()) else {
        return OfferReply::Nothing;
    };
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { return OfferReply::Nothing };
    let _ = sock.set_broadcast(true);

    let mut pkt = Vec::with_capacity(7 + id9.len() + blob.len());
    pkt.extend_from_slice(b"VDLAN1");
    pkt.extend_from_slice(id9.as_bytes());
    pkt.push(b':');
    pkt.extend_from_slice(blob.as_bytes());

    let mut targets = vec![Ipv4Addr::BROADCAST, Ipv4Addr::LOCALHOST];
    for lan in discover_lan_ipv4(0) {
        if let IpAddr::V4(v4) = lan.ip() {
            let o = v4.octets();
            targets.push(Ipv4Addr::new(o[0], o[1], o[2], 255));
        }
    }
    targets.dedup();

    let start = Instant::now();
    let mut deadline = start + Duration::from_millis(700);
    let mut next_send = start;
    let mut refused = None;
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        if refused.is_none() && Instant::now() >= next_send {
            next_send += Duration::from_millis(160);
            for port in LAN_DISCOVERY_PORT..=LAN_DISCOVERY_PORT_END {
                for ip in &targets {
                    let _ = sock.send_to(&pkt, (*ip, port));
                }
            }
        }
        let Some((n, _)) = recv_wait(&sock, &mut buf, Duration::from_millis(20)) else { continue };
        let msg = &buf[..n];
        if let Some(body) = msg.strip_prefix(b"VDANS1") {
            let ans = std::str::from_utf8(body)
                .ok()
                .and_then(|b| decrypt_signaling_blob(&key, b))
                .and_then(|d| serde_json::from_slice::<ConnectionAnswer>(&d).ok());
            if let Some(a) = ans.filter(|a| a.session_id == offer.session_id) {
                return OfferReply::Answer(a);
            }
        } else if refused.is_none() && (msg == b"VDBAD1W" || msg == b"VDBAD1L") {
            refused = Some(if msg == b"VDBAD1L" { OfferReply::LockedOut } else { OfferReply::WrongPassword });
            // Another copy of the app with the same ID may still say yes.
            deadline = Instant::now() + Duration::from_millis(80);
        }
    }
    refused.unwrap_or(OfferReply::Nothing)
}

fn wrong_password_topic(id9: &str, blob: &str) -> String {
    signaling_topic(id9, &format!("bad_{}", &blob[..blob.len().min(24)]))
}

/// Tells the viewer behind this undecipherable request that its password is wrong.
pub fn publish_wrong_password(cfg: &SignalingConfig, id9: &str, blob: &str) -> Result<()> {
    if !blob.is_ascii() {
        return Ok(());
    }
    post_mailbox(cfg, &wrong_password_topic(id9, blob), "BAD")
}

pub fn publish_wan_offer(
    cfg: &SignalingConfig,
    id9: &str,
    password: &str,
    offer: &ConnectionOffer,
) -> Result<String> {
    let key = signaling_key(id9, password);
    let plain = serde_json::to_vec(offer)?;
    let blob = encrypt_signaling_blob(&key, &plain)?;
    let topic = signaling_topic(id9, "offer");
    post_mailbox(cfg, &topic, &blob)?;
    Ok(blob)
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
    let mut opened_at = 0u64;
    for line_res in reader.lines() {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        let line = match line_res {
            Ok(l) => l,
            Err(e) => return Err(anyhow!("Stream read ended: {}", e)),
        };
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
            if val["event"].as_str() == Some("open") {
                opened_at = val["time"].as_u64().unwrap_or(0);
            }
            // Repeated from the server's memory: whoever sent it gave up after 15 seconds.
            let stale = val["time"].as_u64().is_some_and(|t| t + 13 < opened_at);
            if val.get("event").and_then(|v| v.as_str()) == Some("message") && !stale {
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

/// `offer_blob` is what `publish_wan_offer` returned.
#[allow(clippy::too_many_arguments)]
pub fn wait_for_wan_answer(
    cfg: &SignalingConfig,
    id9: &str,
    password: &str,
    session_id: &str,
    offer_blob: &str,
    since_sec: u64,
    stop: &AtomicBool,
    timeout: Duration,
) -> OfferReply {
    let deadline = Instant::now() + timeout;
    if cfg.has_custom_server() {
        while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
            if let Some(ans) = poll_wan_answer(cfg, id9, password, session_id, since_sec) {
                return OfferReply::Answer(ans);
            }
            std::thread::sleep(Duration::from_millis(350));
        }
        return OfferReply::Nothing;
    }

    let key = signaling_key(id9, password);
    let topic = signaling_topic(id9, &format!("ans_{}", session_id));
    let bad = wrong_password_topic(id9, offer_blob);
    let url = format!("{}{},{}/json?since=60s", PUBLIC_RENDEZVOUS_BASE, topic, bad);
    let Ok(agent) = build_streaming_agent(timeout.as_secs().max(5)) else { return OfferReply::Nothing };
    let Ok(resp) = agent.get(&url).call() else { return OfferReply::Nothing };

    for line in BufReader::new(resp.into_reader()).lines() {
        if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
            break;
        }
        let Ok(line) = line else { break };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        if val["event"].as_str() != Some("message") {
            continue;
        }
        if val["topic"].as_str() == Some(bad.as_str()) {
            return OfferReply::WrongPassword;
        }
        let ans = val["message"]
            .as_str()
            .and_then(|m| decrypt_signaling_blob(&key, m))
            .and_then(|p| serde_json::from_slice::<ConnectionAnswer>(&p).ok());
        if let Some(a) = ans.filter(|a| a.session_id == session_id) {
            return OfferReply::Answer(a);
        }
    }
    OfferReply::Nothing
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

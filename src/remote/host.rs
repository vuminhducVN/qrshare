use super::capture::{
    cursor_shape, enumerate_monitors, foreground_outranks_us, monitor_infos, secure_desktop_active, CaptureStatus, MonitorRect, ScreenCapturer,
};
use super::color::bgra_to_nv12;
use super::crypto::{
    b64_decode, b64_encode, decrypt_signaling_blob, encrypt_signaling_blob, signaling_key,
    EphemeralKeypair, SessionCipher,
};
use super::h264::{EncodedFrame, H264Encoder};
use super::input;
use super::protocol::*;
use super::reliable::{parse_ack, push_clipboard, ClipAssembler, InOrder, ReliableTx};
use super::signaling::{
    derive_relay_token, now_unix_sec, poll_wan_offers, publish_wan_answer, publish_wrong_password, stream_wan_offers,
    ConnectionAnswer, ConnectionOffer, SignalingConfig, LAN_DISCOVERY_PORT, LAN_DISCOVERY_PORT_END,
};
use super::stun::{discover_lan_ipv4, drop_local_endpoints};
use super::transport::{
    establish_udp_peer, recv_wait, send_frame_fragments, LinkType, PeerChannel, RelayConfig, SentCache, SentFrame,
};
use super::upnp::look_outside;
use anyhow::Result;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Shutdown::LockWorkStation;

#[derive(Debug, Clone)]
pub struct HostStatusSnapshot {
    #[allow(dead_code)]
    pub listening: bool,
    pub connected: bool,
    pub viewer_name: String,
    pub link_label: String,
    pub encoder_name: String,
    pub fps: u32,
    pub kbps: u32,
    pub status_text: String,
    pub logs: Vec<String>,
}

impl Default for HostStatusSnapshot {
    fn default() -> Self {
        Self {
            listening: true,
            connected: false,
            viewer_name: String::new(),
            link_label: String::new(),
            encoder_name: String::new(),
            fps: 0,
            kbps: 0,
            status_text: "Sẵn sàng nhận kết nối qua ID & Mật khẩu".to_string(),
            logs: Vec::new(),
        }
    }
}

struct HostShared {
    id9: String,
    password: String,
    sig_cfg: SignalingConfig,
    host_udp_port: u16,
    status: HostStatusSnapshot,
    active_session_stop: Option<Arc<AtomicBool>>,
    /// Counts sessions, so one that is still winding down cannot overwrite the status of its successor.
    session_no: u64,
    /// Who asked for the current session: name, their clock, our clock.
    last_offer: Option<(String, u64, Instant)>,
    seen_sessions: HashSet<String>,
}

/// Slows down password guessing: after a few wrong tries an address is ignored for a minute.
#[derive(Default)]
struct GuessGuard {
    tries: HashMap<IpAddr, (u32, Instant)>,
    recent: VecDeque<String>,
}

const MAX_WRONG: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(60);

impl GuessGuard {
    fn locked(&self, ip: IpAddr) -> bool {
        self.tries.get(&ip).is_some_and(|(n, at)| *n >= MAX_WRONG && at.elapsed() < LOCKOUT)
    }

    /// The same request arrives several times (broadcast on every port), it counts once.
    fn wrong(&mut self, ip: IpAddr, blob: &str) -> bool {
        if self.recent.iter().any(|b| b == blob) {
            return false;
        }
        self.recent.push_back(blob.to_string());
        if self.recent.len() > 32 {
            self.recent.pop_front();
        }
        self.tries.retain(|_, (_, at)| at.elapsed() < LOCKOUT);
        let e = self.tries.entry(ip).or_insert((0, Instant::now()));
        e.0 += 1;
        e.1 = Instant::now();
        true
    }

    fn right(&mut self, ip: IpAddr) {
        self.tries.remove(&ip);
    }
}

pub struct HostController {
    shared: Arc<Mutex<HostShared>>,
    shutdown: Arc<AtomicBool>,
}

impl HostController {
    pub fn start(id9: String, password: String, custom_server_url: String, host_udp_port: u16) -> Self {
        let shared = Arc::new(Mutex::new(HostShared {
            id9,
            password,
            sig_cfg: SignalingConfig { custom_server_url },
            host_udp_port,
            status: HostStatusSnapshot::default(),
            active_session_stop: None,
            session_no: 0,
            last_offer: None,
            seen_sessions: HashSet::new(),
        }));
        let shutdown = Arc::new(AtomicBool::new(false));

        {
            let sh = Arc::clone(&shared);
            let sd = Arc::clone(&shutdown);
            thread::Builder::new()
                .name("qrshare-lan-sig".into())
                .spawn(move || lan_discovery_loop(sh, sd))
                .ok();
        }

        {
            let sh = Arc::clone(&shared);
            let sd = Arc::clone(&shutdown);
            thread::Builder::new()
                .name("qrshare-wan-sig".into())
                .spawn(move || wan_signaling_loop(sh, sd))
                .ok();
        }

        Self { shared, shutdown }
    }

    pub fn update_credentials(&self, password: String, custom_server_url: String, host_udp_port: u16) {
        if let Ok(mut g) = self.shared.lock() {
            g.password = password;
            g.sig_cfg.custom_server_url = custom_server_url;
            g.host_udp_port = host_udp_port;
        }
    }

    pub fn snapshot(&self) -> HostStatusSnapshot {
        self.shared
            .lock()
            .map(|g| g.status.clone())
            .unwrap_or_default()
    }

    pub fn disconnect_active_viewer(&self) {
        if let Ok(mut g) = self.shared.lock() {
            if let Some(stop) = g.active_session_stop.take() {
                stop.store(true, Ordering::SeqCst);
            }
            g.status.connected = false;
            g.status.fps = 0;
            g.status.kbps = 0;
            g.status.viewer_name.clear();
            g.status.status_text = "Đã ngắt phiên điều khiển — Sẵn sàng nhận kết nối mới".to_string();
        }
    }
}

impl Drop for HostController {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.disconnect_active_viewer();
    }
}

fn push_log(shared: &Arc<Mutex<HostShared>>, msg: String) {
    #[cfg(feature = "devtest")]
    crate::ui_script::log(&format!("host: {}", msg));
    if let Ok(mut g) = shared.lock() {
        g.status.logs.push(msg);
        if g.status.logs.len() > 60 {
            let excess = g.status.logs.len() - 60;
            g.status.logs.drain(0..excess);
        }
    }
}

fn lan_discovery_loop(shared: Arc<Mutex<HostShared>>, shutdown: Arc<AtomicBool>) {
    let mut bound = None;
    for port in LAN_DISCOVERY_PORT..=LAN_DISCOVERY_PORT_END {
        if let Ok(s) = UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], port))) {
            bound = Some(s);
            break;
        }
    }
    let Some(sock) = bound else {
        push_log(&shared, "LAN: all discovery ports are taken, only Internet connections will work".into());
        return;
    };
    let mut buf = [0u8; 4096];
    let mut guard = GuessGuard::default();
    let mut last_reply: Option<(String, Vec<u8>)> = None;

    while !shutdown.load(Ordering::Relaxed) {
        let Some((n, src)) = recv_wait(&sock, &mut buf, Duration::from_millis(400)) else { continue };
        if n < 17 || &buf[0..6] != b"VDLAN1" {
            continue;
        }
        let body = match std::str::from_utf8(&buf[6..n]) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let (req_id, blob) = match body.split_once(':') {
            Some(p) => p,
            None => continue,
        };

        let (my_id, my_pass) = match shared.lock() {
            Ok(g) => (g.id9.clone(), g.password.clone()),
            Err(_) => continue,
        };
        if req_id != my_id {
            continue;
        }

        if guard.locked(src.ip()) {
            let _ = sock.send_to(b"VDBAD1L", src);
            continue;
        }
        let key = signaling_key(&my_id, &my_pass);
        let Some(plain) = decrypt_signaling_blob(&key, blob) else {
            let _ = sock.send_to(b"VDBAD1W", src);
            if guard.wrong(src.ip(), blob) {
                push_log(&shared, format!("Wrong password from {}", src.ip()));
            }
            continue;
        };
        guard.right(src.ip());
        let offer: ConnectionOffer = match serde_json::from_slice(&plain) {
            Ok(o) => o,
            Err(_) => continue,
        };
        // Our answer got lost and the viewer asks again: repeat it instead of ignoring the "duplicate".
        if let Some((sid, resp)) = &last_reply {
            if *sid == offer.session_id {
                let _ = sock.send_to(resp, src);
                continue;
            }
        }
        let sid = offer.session_id.clone();

        if let Some(answer) = accept_offer_and_spawn(&shared, offer, true) {
            if let Ok(ans_bytes) = serde_json::to_vec(&answer) {
                if let Ok(enc_ans) = encrypt_signaling_blob(&key, &ans_bytes) {
                    let mut resp = Vec::with_capacity(6 + enc_ans.len());
                    resp.extend_from_slice(b"VDANS1");
                    resp.extend_from_slice(enc_ans.as_bytes());
                    let _ = sock.send_to(&resp, src);
                    last_reply = Some((sid, resp));
                }
            }
        }
    }
}

fn wan_signaling_loop(shared: Arc<Mutex<HostShared>>, shutdown: Arc<AtomicBool>) {
    let mut since = now_unix_sec().saturating_sub(2);
    let mut backoff_sec = 2u64;
    let mut wrong: VecDeque<Instant> = VecDeque::new();

    while !shutdown.load(Ordering::Relaxed) {
        let (id9, pass, sig_cfg) = match shared.lock() {
            Ok(g) => (g.id9.clone(), g.password.clone(), g.sig_cfg.clone()),
            Err(_) => break,
        };

        if sig_cfg.has_custom_server() {
            let offers = poll_wan_offers(&sig_cfg, &id9, &pass, since);
            since = now_unix_sec().saturating_sub(3);

            for offer in offers {
                if let Some(answer) = accept_offer_and_spawn(&shared, offer, false) {
                    let _ = publish_wan_answer(&sig_cfg, &id9, &pass, &answer);
                }
            }

            for _ in 0..8 {
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            continue;
        }

        let sh_ref = Arc::clone(&shared);
        let res = stream_wan_offers(&id9, &shutdown, |blob| {
            let (cur_id, cur_pass, cur_cfg) = match sh_ref.lock() {
                Ok(g) => (g.id9.clone(), g.password.clone(), g.sig_cfg.clone()),
                Err(_) => return false,
            };
            if cur_cfg.has_custom_server() {
                return false;
            }
            wrong.retain(|t| t.elapsed() < LOCKOUT);
            if wrong.len() as u32 >= MAX_WRONG * 2 {
                return true; // someone is guessing: stay silent for a while
            }
            let key = signaling_key(&cur_id, &cur_pass);
            let plain = decrypt_signaling_blob(&key, &blob);
            if plain.is_none() {
                wrong.push_back(Instant::now());
                push_log(&sh_ref, "Wrong password (Internet)".into());
                let _ = publish_wrong_password(&cur_cfg, &cur_id, &blob);
            }
            if let Some(plain) = plain {
                if let Ok(offer) = serde_json::from_slice::<ConnectionOffer>(&plain) {
                    if let Some(answer) = accept_offer_and_spawn(&sh_ref, offer, false) {
                        let _ = publish_wan_answer(&cur_cfg, &cur_id, &cur_pass, &answer);
                    }
                }
            }
            true
        });

        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        match res {
            Ok(()) => {
                backoff_sec = 2;
            }
            Err(e) => {
                push_log(&shared, format!("Signaling reconnect in {}s ({})", backoff_sec, e));
                for _ in 0..(backoff_sec * 10) {
                    if shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                backoff_sec = (backoff_sec * 2).min(30);
            }
        }
    }
}

fn accept_offer_and_spawn(
    shared: &Arc<Mutex<HostShared>>,
    offer: ConnectionOffer,
    is_lan_offer: bool,
) -> Option<ConnectionAnswer> {
    let (host_udp_port, relay_ep_str, session_no) = {
        let mut g = shared.lock().ok()?;
        if g.seen_sessions.contains(&offer.session_id) {
            return None;
        }
        g.seen_sessions.insert(offer.session_id.clone());
        if g.seen_sessions.len() > 64 {
            g.seen_sessions.clear();
            g.seen_sessions.insert(offer.session_id.clone());
        }
        // A phone that changes networks asks again, and its earlier request may still arrive later over
        // the Internet. That one must not throw out the session that is already running.
        if let Some((name, asked_at, seen)) = &g.last_offer {
            if *name == offer.viewer_name && offer.timestamp_sec < *asked_at && seen.elapsed() < Duration::from_secs(40) {
                return None;
            }
        }
        g.last_offer = Some((offer.viewer_name.clone(), offer.timestamp_sec, Instant::now()));
        if let Some(old_stop) = g.active_session_stop.take() {
            old_stop.store(true, Ordering::SeqCst);
        }
        g.session_no += 1;
        g.status.status_text = format!("Đang kết nối với {}...", offer.viewer_name);
        (g.host_udp_port, g.sig_cfg.relay_udp_endpoint(), g.session_no)
    };

    let peer_pub_vec = b64_decode(&offer.viewer_pub_b64)?;
    if peer_pub_vec.len() != 32 {
        return None;
    }
    let mut peer_pub = [0u8; 32];
    peer_pub.copy_from_slice(&peer_pub_vec);

    let udp_sock = if host_udp_port > 0 {
        UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], host_udp_port)))
            .or_else(|_| UdpSocket::bind("0.0.0.0:0"))
            .ok()?
    } else {
        UdpSocket::bind("0.0.0.0:0").ok()?
    };
    let local_port = udp_sock.local_addr().ok()?.port();

    let lan_addrs = discover_lan_ipv4(local_port);
    let mut my_endpoints: Vec<String> = lan_addrs.iter().map(|a| a.to_string()).collect();
    my_endpoints.push(format!("127.0.0.1:{}", local_port));

    let mut my_symmetric_nat = false;

    if !is_lan_offer {
        let lan_ip = lan_addrs.first().and_then(|a| if let IpAddr::V4(v4) = a.ip() { Some(v4) } else { None });
        let (upnp, nat) = look_outside(&udp_sock, lan_ip);
        if let Some(upnp) = upnp {
            if upnp.is_public {
                let s = format!("{}:{}", upnp.external_ip, upnp.external_port);
                push_log(shared, format!("UPnP ({}) opened P2P port: {}", upnp.gateway_name, s));
                if !my_endpoints.contains(&s) {
                    my_endpoints.insert(0, s);
                }
            } else {
                push_log(shared, format!("Double NAT detected via {} (internal WAN: {})", upnp.gateway_name, upnp.external_ip));
            }
        }

        if let Some(probe) = nat {
            my_symmetric_nat = probe.is_symmetric_nat;
            let pub_ep = probe.public_endpoint;
            let stun_str = pub_ep.to_string();
            let direct_port_str = format!("{}:{}", pub_ep.ip(), local_port);
            push_log(
                shared,
                format!(
                    "NAT: {} ({})",
                    if my_symmetric_nat { "Symmetric NAT" } else { "Cone NAT" },
                    stun_str
                ),
            );
            if !my_endpoints.contains(&direct_port_str) {
                my_endpoints.insert(0, direct_port_str);
            }
            if !my_endpoints.contains(&stun_str) {
                my_endpoints.insert(0, stun_str);
            }
        }
    }

    drop_local_endpoints(&mut my_endpoints);
    let relay_cfg = relay_ep_str.as_deref().and_then(|ep| {
        let addr = ep
            .to_socket_addrs()
            .ok()?
            .find(|a| a.is_ipv4())?;
        Some(RelayConfig {
            relay_addr: addr,
            token: derive_relay_token(&offer.session_id),
            is_host: true,
        })
    });

    let host_kp = EphemeralKeypair::generate();
    let cipher = Arc::new(host_kp.derive_session_cipher(
        &peer_pub,
        offer.session_id.as_bytes(),
        true,
    ));

    let candidate_addrs: Vec<SocketAddr> = offer
        .viewer_endpoints
        .iter()
        .filter_map(|s| s.parse::<SocketAddr>().ok())
        .collect();

    let host_name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "QRShare-PC".to_string());
    let answer = ConnectionAnswer {
        session_id: offer.session_id.clone(),
        host_name: host_name.clone(),
        host_pub_b64: b64_encode(&host_kp.public),
        host_endpoints: my_endpoints,
        host_symmetric_nat: my_symmetric_nat,
        relay_endpoint: relay_ep_str,
        accepted: true,
        reason: None,
    };

    let session_stop = Arc::new(AtomicBool::new(false));
    if let Ok(mut g) = shared.lock() {
        if g.session_no != session_no {
            return None; // an even newer viewer is already connecting
        }
        g.active_session_stop = Some(Arc::clone(&session_stop));
    }

    let sh_clone = Arc::clone(shared);
    let viewer_name = offer.viewer_name.clone();
    let peer_symmetric_nat = offer.viewer_symmetric_nat;
    thread::Builder::new()
        .name("qrshare-host-session".into())
        .spawn(move || {
            run_host_udp_session(
                sh_clone,
                udp_sock,
                cipher,
                candidate_addrs,
                my_symmetric_nat,
                peer_symmetric_nat,
                relay_cfg,
                viewer_name,
                host_name,
                session_stop,
                session_no,
            );
        })
        .ok();

    Some(answer)
}

#[derive(Clone, Copy, PartialEq)]
struct StreamConfig {
    monitor_idx: i32,
    max_width: u32,
    target_fps: u32,
    bitrate_kbps: u32,
}

/// Everything the video thread and the input thread of one session share.
struct Session {
    sock: UdpSocket,
    peer: PeerChannel,
    cipher: Arc<SessionCipher>,
    stop: Arc<AtomicBool>,
    cfg: Mutex<StreamConfig>,
    config_dirty: AtomicBool,
    force_keyframe: AtomicBool,
    monitor: Mutex<MonitorRect>,
    viewer_caps: AtomicU8,
    sent: Mutex<SentCache>,
    /// Fragments the viewer reported lost since the last look.
    lost: AtomicU32,
    pace_bps: Option<u64>,
    clip: Mutex<input::ClipWatch>,
    tx: Arc<ReliableTx>,
}

impl Session {
    fn send(&self, plain: &[u8]) {
        if let Ok(wire) = self.cipher.encrypt_packet(plain) {
            let _ = self.peer.send(&self.sock, &wire);
        }
    }

    fn running(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
    }

    fn has_cap(&self, cap: u8) -> bool {
        self.viewer_caps.load(Ordering::Relaxed) & cap != 0
    }
}

const READY: &str = "Sẵn sàng nhận kết nối qua ID & Mật khẩu";

#[allow(clippy::too_many_arguments)]
fn run_host_udp_session(
    shared: Arc<Mutex<HostShared>>,
    udp_sock: UdpSocket,
    cipher: Arc<SessionCipher>,
    candidates: Vec<SocketAddr>,
    my_symmetric_nat: bool,
    peer_symmetric_nat: bool,
    relay_cfg: Option<RelayConfig>,
    viewer_name: String,
    host_name: String,
    stop: Arc<AtomicBool>,
    session_no: u64,
) {
    push_log(&shared, format!("Incoming request from '{}' -> punching P2P UDP...", viewer_name));
    let back_to_ready = |shared: &Arc<Mutex<HostShared>>| {
        if let Ok(mut g) = shared.lock() {
            if g.session_no == session_no {
                g.status.connected = false;
                g.status.fps = 0;
                g.status.kbps = 0;
                g.status.viewer_name.clear();
                g.status.status_text = READY.to_string();
            }
        }
    };

    let link = establish_udp_peer(
        udp_sock,
        &cipher,
        &candidates,
        true,
        my_symmetric_nat,
        peer_symmetric_nat,
        relay_cfg,
        Duration::from_secs(16),
    );
    let (sock, peer) = match link {
        Ok(v) => v,
        Err(e) => {
            push_log(&shared, format!("P2P connection failed: {}", e));
            back_to_ready(&shared);
            return;
        }
    };
    push_log(&shared, format!("Connected {} with '{}' ({})", peer.link_type.label(), viewer_name, peer.addr()));

    let Ok(tx_sock) = sock.try_clone() else {
        back_to_ready(&shared);
        return;
    };
    let tx = {
        let (peer, cipher) = (peer.clone(), Arc::clone(&cipher));
        ReliableTx::start(Box::new(move |plain| {
            if let Ok(wire) = cipher.encrypt_packet(plain) {
                let _ = peer.send(&tx_sock, &wire);
            }
        }))
    };
    let cfg = StreamConfig { monitor_idx: 0, max_width: 1920, target_fps: 30, bitrate_kbps: 7000 };
    let lan = peer.link_type == LinkType::DirectLan;
    let ses = Arc::new(Session {
        sock,
        peer,
        cipher,
        stop,
        cfg: Mutex::new(cfg),
        config_dirty: AtomicBool::new(false),
        force_keyframe: AtomicBool::new(true),
        monitor: Mutex::new(enumerate_monitors()[0]),
        viewer_caps: AtomicU8::new(0),
        sent: Mutex::new(SentCache::default()),
        lost: AtomicU32::new(0),
        // A big frame sent in one burst overflows the buffers of the router or the Wi-Fi chip.
        pace_bps: Some(if lan { 250_000_000 } else { 30_000_000 }),
        clip: Mutex::new(input::ClipWatch::new(false)),
        tx,
    });
    input::forget_spot();
    unsafe {
        timeBeginPeriod(1);
    }

    let spawn = |name: &str, f: fn(&Session)| {
        let s = Arc::clone(&ses);
        thread::Builder::new().name(name.into()).spawn(move || f(&s)).ok()
    };
    let workers = [spawn("qrshare-host-input", input_loop), spawn("qrshare-host-clip", clipboard_loop)];

    let res = video_loop(&shared, &ses, &host_name, &viewer_name, session_no);

    ses.stop.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        ses.send(&[OP_DISCONNECT]);
    }
    for w in workers.into_iter().flatten() {
        let _ = w.join();
    }
    unsafe {
        timeEndPeriod(1);
    }
    match res {
        Err(e) => push_log(&shared, format!("Session ended: {}", e)),
        Ok(()) => push_log(&shared, format!("Closed session with '{}'", viewer_name)),
    }
    back_to_ready(&shared);
}

fn clipboard_loop(ses: &Session) {
    let mut xfer = 0u16;
    while ses.running() {
        thread::sleep(Duration::from_millis(200));
        if !ses.has_cap(VIEWER_CAP_CLIP) {
            continue;
        }
        let new = ses.clip.lock().ok().and_then(|mut c| c.poll());
        if let Some(text) = new {
            xfer = xfer.wrapping_add(1);
            push_clipboard(&ses.tx, xfer, &text);
        }
    }
}

/// Lowers the bitrate while packets get lost and slowly brings it back afterwards.
struct Throttle {
    scale: f32,
    calm: u32,
}

impl Throttle {
    fn update(&mut self, lost: u32, sent: u32) -> bool {
        let ratio = lost as f32 / sent.max(20) as f32;
        let before = self.scale;
        if ratio > 0.06 {
            self.scale = (self.scale * 0.75).max(0.2);
            self.calm = 0;
        } else if ratio < 0.02 {
            self.calm += 1;
            if self.calm >= 4 && self.scale < 1.0 {
                self.scale = (self.scale * 1.2).min(1.0);
                self.calm = 0;
            }
        }
        (before - self.scale).abs() > 0.001
    }
}

fn new_encoder(w: usize, h: usize, cfg: &StreamConfig, scale: f32, failures: u32) -> Result<H264Encoder> {
    let bps = (cfg.bitrate_kbps as f32 * 1000.0 * scale) as u32;
    if failures >= 2 {
        H264Encoder::new_software(w as u32, h as u32, cfg.target_fps, bps)
    } else {
        H264Encoder::new(w as u32, h as u32, cfg.target_fps, bps)
    }
}

fn video_loop(
    shared: &Arc<Mutex<HostShared>>,
    ses: &Session,
    host_name: &str,
    viewer_name: &str,
    session_no: u64,
) -> Result<()> {
    let mut cfg = *ses.cfg.lock().unwrap();
    let mut capturer = ScreenCapturer::new(cfg.monitor_idx)?;
    *ses.monitor.lock().unwrap() = capturer.monitor();

    let mut throttle = Throttle { scale: 1.0, calm: 0 };
    let mut failures = 0u32;
    // 1080p at most while the line cannot carry more, or if only the CPU can encode.
    let mut narrow = false;
    let mut no_gpu = false;
    let dims = |cap: &ScreenCapturer, cfg: &StreamConfig, narrow: bool| {
        let max = if narrow { cfg.max_width.min(1920) } else { cfg.max_width };
        compute_encode_dims(cap.width(), cap.height(), max as usize)
    };
    let (mut enc_w, mut enc_h) = dims(&capturer, &cfg, narrow);
    let mut encoder = new_encoder(enc_w, enc_h, &cfg, 1.0, 0)?;

    push_log(
        shared,
        format!(
            "Streaming {}x{} @ {} FPS ({} kbps) via {} ({})",
            enc_w,
            enc_h,
            cfg.target_fps,
            cfg.bitrate_kbps,
            encoder.name,
            if capturer.is_dxgi() { "DXGI-GPU" } else { "GDI" }
        ),
    );
    if let Ok(mut g) = shared.lock() {
        if g.session_no == session_no {
            g.status.connected = true;
            g.status.viewer_name = viewer_name.to_string();
            g.status.link_label = ses.peer.link_type.label().to_string();
            g.status.encoder_name = encoder.name.clone();
            g.status.status_text = format!("Đang điều khiển bởi {} ({})", viewer_name, ses.peer.link_type.label());
        }
    }

    let long_ago = Instant::now() - Duration::from_secs(10);
    let mut nv12_buf = Vec::new();
    let mut frame_id: u32 = 1;
    let mut last_frame_start = long_ago;
    let mut last_keyframe = long_ago;
    let mut last_info = long_ago;
    let mut last_rank_check = long_ago;
    let mut needs_admin = false;
    let mut stats_start = Instant::now();
    let (mut frames_in_sec, mut bytes_in_sec, mut frags_in_sec) = (0u32, 0usize, 0u32);
    let mut idle_since = Instant::now();
    let mut pending_crisp_refresh = false;
    let mut capture_errors = 0u32;
    let mut cursor = (CURSOR_IN_VIDEO, long_ago);
    let mut strayed_since: Option<Instant> = None;

    while ses.running() {
        let geometry = capturer.take_geometry_changed();
        let dirty = ses.config_dirty.swap(false, Ordering::SeqCst);
        if dirty || geometry {
            let new_cfg = *ses.cfg.lock().unwrap();
            let mon_changed = new_cfg.monitor_idx != cfg.monitor_idx;
            let enc_changed = new_cfg != cfg || geometry || dims(&capturer, &new_cfg, narrow) != (enc_w, enc_h);
            cfg = new_cfg;
            if mon_changed {
                if let Ok(new_cap) = ScreenCapturer::new(cfg.monitor_idx) {
                    capturer = new_cap;
                }
            }
            *ses.monitor.lock().unwrap() = capturer.monitor();
            if enc_changed {
                (enc_w, enc_h) = dims(&capturer, &cfg, narrow);
                encoder = new_encoder(enc_w, enc_h, &cfg, throttle.scale, failures)?;
                ses.force_keyframe.store(true, Ordering::SeqCst);
                last_info = long_ago;
            }
        }

        if last_rank_check.elapsed() >= Duration::from_millis(250) {
            last_rank_check = Instant::now();
            let now = foreground_outranks_us();
            if now != needs_admin {
                needs_admin = now;
                last_info = long_ago; // tell the viewer right away
            }
        }
        // Repeated because it is a single unacknowledged packet.
        if last_info.elapsed() >= Duration::from_secs(2) {
            last_info = Instant::now();
            send_server_info(ses, host_name, &encoder.name, cfg.monitor_idx, secure_desktop_active(), needs_admin);
        }

        let interval = Duration::from_micros(1_000_000 / cfg.target_fps.max(10) as u64);
        // Counted from the start of the previous frame: capturing, encoding and sending are part of
        // the interval, not on top of it ("30 fps" used to be 24, and 15 at 4K).
        if let Some(rem) = interval.checked_sub(last_frame_start.elapsed()) {
            if rem > Duration::from_millis(1) {
                thread::sleep(rem - Duration::from_millis(1));
            }
        }
        let frame_start = Instant::now();

        // The viewer draws the pointer itself (no lag) unless somebody here moves the mouse
        // or an application uses its own pointer image.
        if ses.has_cap(VIEWER_CAP_CURSOR) {
            if input::pointer_is_remote() {
                strayed_since = None;
            } else {
                strayed_since.get_or_insert_with(Instant::now);
            }
            let shape = match strayed_since {
                Some(t) if t.elapsed() > Duration::from_millis(80) => CURSOR_IN_VIDEO,
                _ => cursor_shape(),
            };
            capturer.set_paint_cursor(shape == CURSOR_IN_VIDEO);
            if shape != cursor.0 || cursor.1.elapsed() > Duration::from_millis(700) {
                cursor = (shape, Instant::now());
                ses.send(&[OP_CURSOR, shape]);
            }
        }

        // One keyframe answers all requests made while it was on its way.
        let want_kf = ses.force_keyframe.load(Ordering::SeqCst) && last_keyframe.elapsed() >= Duration::from_millis(120);
        if want_kf {
            ses.force_keyframe.store(false, Ordering::SeqCst);
        }
        let crisp_settle = pending_crisp_refresh && idle_since.elapsed() >= Duration::from_millis(260);
        let heartbeat = idle_since.elapsed() >= Duration::from_millis(850);
        let force = want_kf || crisp_settle || heartbeat;

        if stats_start.elapsed() >= Duration::from_secs(1) {
            update_host_stats(shared, session_no, frames_in_sec, bytes_in_sec);
            if throttle.update(ses.lost.swap(0, Ordering::Relaxed), frags_in_sec) {
                encoder.set_bitrate((cfg.bitrate_kbps as f32 * 1000.0 * throttle.scale) as u32);
            }
            no_gpu |= encoder.is_software();
            let want_narrow = no_gpu || throttle.scale < 0.45 || (narrow && throttle.scale < 0.95);
            if want_narrow != narrow {
                narrow = want_narrow;
                if cfg.max_width > 1920 {
                    push_log(shared, format!("Resolution limit {}", if narrow { "on (weak line or no GPU encoder)" } else { "off" }));
                    ses.config_dirty.store(true, Ordering::SeqCst);
                }
            }
            (frames_in_sec, bytes_in_sec, frags_in_sec) = (0, 0, 0);
            stats_start = Instant::now();
        }

        let status = match capturer.capture(1, force) {
            Ok(s) => {
                capture_errors = 0;
                s
            }
            Err(e) => {
                // Lock screen, display asleep, driver restart: wait for it to come back.
                capture_errors += 1;
                if capture_errors == 1 {
                    push_log(shared, format!("Capture paused: {}", e));
                }
                if want_kf {
                    ses.force_keyframe.store(true, Ordering::SeqCst);
                }
                thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        if dims(&capturer, &cfg, narrow) != (enc_w, enc_h) {
            if want_kf {
                ses.force_keyframe.store(true, Ordering::SeqCst);
            }
            continue; // resolution just changed, the encoder is rebuilt at the top
        }

        if matches!(status, CaptureStatus::Unchanged) && !force {
            if !capturer.is_dxgi() {
                thread::sleep(Duration::from_millis(12));
            }
            continue;
        }
        if crisp_settle {
            pending_crisp_refresh = false;
        } else if !heartbeat {
            pending_crisp_refresh = true;
        }

        let (src_w, src_h) = (capturer.width(), capturer.height());
        bgra_to_nv12(capturer.frame_bgra(), src_w * 4, src_w, src_h, enc_w, enc_h, &mut nv12_buf);

        match encoder.encode_nv12(&nv12_buf, want_kf) {
            Ok(newest) => {
                let mut ready: Vec<EncodedFrame> = std::iter::from_fn(|| encoder.take_late()).collect();
                ready.extend(newest);
                for encoded in ready {
                    failures = 0;
                    let frame = Arc::new(SentFrame {
                        frame_id,
                        is_keyframe: encoded.is_keyframe,
                        width: enc_w as u16,
                        height: enc_h as u16,
                        data: encoded.data,
                    });
                    if let Ok(mut c) = ses.sent.lock() {
                        c.add(Arc::clone(&frame));
                    }
                    bytes_in_sec += send_frame_fragments(&ses.sock, &ses.peer, &ses.cipher, &frame, None, ses.pace_bps)?;
                    frags_in_sec += frame.frag_count() as u32;
                    frame_id = frame_id.wrapping_add(1).max(1);
                    frames_in_sec += 1;
                    if frame.is_keyframe {
                        last_keyframe = Instant::now();
                    }
                    idle_since = Instant::now();
                }
            }
            Err(e) => {
                failures += 1;
                push_log(shared, format!("Encoder restarted ({})", e));
                if failures > 5 {
                    return Err(e);
                }
                encoder = new_encoder(enc_w, enc_h, &cfg, throttle.scale, failures)?;
                ses.force_keyframe.store(true, Ordering::SeqCst);
                last_keyframe = long_ago;
            }
        }
        last_frame_start = frame_start;
    }
    Ok(())
}

fn update_host_stats(shared: &Arc<Mutex<HostShared>>, session_no: u64, fps: u32, bytes_in_sec: usize) {
    if let Ok(mut g) = shared.lock() {
        if g.session_no == session_no {
            g.status.fps = fps;
            g.status.kbps = ((bytes_in_sec * 8) / 1000) as u32;
        }
    }
}

fn send_server_info(ses: &Session, host_name: &str, encoder_name: &str, active_monitor: i32, blocked: bool, needs_admin: bool) {
    let info = ServerInfoMsg {
        host_name: host_name.to_string(),
        encoder_name: encoder_name.to_string(),
        active_monitor,
        monitors: monitor_infos(),
        caps: HOST_CAPS,
        blocked,
        needs_admin,
    };
    if let Ok(json) = serde_json::to_string(&info) {
        ses.send(&build_text_msg(OP_SERVER_INFO, &json));
    }
}

fn input_loop(ses: &Session) {
    let mut buf = [0u8; 4096];
    let mut order = InOrder::new(Duration::from_millis(100));
    let mut mouse = MouseGuard::default();
    let mut clip_in = ClipAssembler::default();
    let mut held_keys: HashMap<u16, (u16, bool)> = HashMap::new();
    let mut held_buttons: HashSet<u8> = HashSet::new();
    let mut last_packet_at = Instant::now();
    let mut last_keepalive_sent = Instant::now();

    while ses.running() {
        if last_packet_at.elapsed() > Duration::from_secs(12) {
            ses.stop.store(true, Ordering::SeqCst);
            break;
        }
        if last_keepalive_sent.elapsed() > Duration::from_secs(2) {
            ses.send(&[OP_KEEPALIVE]);
            last_keepalive_sent = Instant::now();
        }

        if let Some((n, src)) = recv_wait(&ses.sock, &mut buf, Duration::from_millis(20)) {
            let Some((wire_seq, plain)) = ses.cipher.decrypt_packet(&buf[..n]) else { continue };
            ses.peer.heard_from(src, wire_seq, Duration::from_millis(1500));
            if plain.is_empty() {
                continue;
            }
            last_packet_at = Instant::now();
            match plain[0] {
                OP_MOUSE_BUTTON | OP_MOUSE_WHEEL | OP_KEY_EVENT | OP_TEXT_INPUT | OP_SPECIAL_ACTION | OP_CLIP_CHUNK => {
                    if let Some(ack) = order.push(&plain) {
                        if ses.has_cap(VIEWER_CAP_RELIABLE) {
                            ses.send(&ack);
                        }
                    }
                }
                OP_MOUSE_MOVE if plain.len() >= 5 && mouse.fresh(wire_seq) => {
                    let x = u16::from_le_bytes([plain[1], plain[2]]);
                    let y = u16::from_le_bytes([plain[3], plain[4]]);
                    input::move_mouse(x, y, *ses.monitor.lock().unwrap());
                }
                _ => handle_control(ses, &plain, &mut order),
            }
        }

        while let Some(m) = order.pop() {
            match m[0] {
                OP_MOUSE_BUTTON if m.len() >= 11 => {
                    let (btn, down) = (m[5], m[6] != 0);
                    let x = u16::from_le_bytes([m[7], m[8]]);
                    let y = u16::from_le_bytes([m[9], m[10]]);
                    if down {
                        held_buttons.insert(btn);
                    } else if !held_buttons.remove(&btn) {
                        continue;
                    }
                    input::mouse_button(btn, down, x, y, *ses.monitor.lock().unwrap());
                }
                OP_MOUSE_WHEEL if m.len() >= 9 => {
                    input::mouse_wheel(i16::from_le_bytes([m[5], m[6]]), i16::from_le_bytes([m[7], m[8]]));
                }
                OP_KEY_EVENT if m.len() >= 10 => {
                    let vk = u16::from_le_bytes([m[5], m[6]]);
                    let scan = u16::from_le_bytes([m[7], m[8]]);
                    let (up, ext) = (m[9] & KEY_FLAG_UP != 0, m[9] & KEY_FLAG_EXTENDED != 0);
                    if up {
                        held_keys.remove(&vk);
                    } else {
                        held_keys.insert(vk, (scan, ext));
                    }
                    input::key_event(vk, scan, up, ext);
                }
                OP_TEXT_INPUT if m.len() > 5 => {
                    if let Ok(txt) = std::str::from_utf8(&m[5..]) {
                        input::type_unicode_text(txt);
                    }
                }
                OP_CLIP_CHUNK => {
                    if let Some(text) = clip_in.push(&m) {
                        if let Ok(mut c) = ses.clip.lock() {
                            c.put(&text);
                        }
                    }
                }
                OP_SPECIAL_ACTION if m.len() >= 6 => match m[5] {
                    ACTION_TASK_MANAGER => input::send_key_combo(&[0x11, 0x10, 0x1B]),
                    ACTION_SHOW_DESKTOP => input::send_key_combo(&[0x5B, 0x44]),
                    ACTION_ALT_TAB => input::send_key_combo(&[0x12, 0x09]),
                    ACTION_WIN_KEY => input::send_key_combo(&[0x5B]),
                    ACTION_LOCK_HOST => unsafe {
                        let _ = LockWorkStation();
                        ses.stop.store(true, Ordering::SeqCst);
                    },
                    _ => {}
                },
                _ => {}
            }
        }
    }

    let mon = *ses.monitor.lock().unwrap();
    for btn in held_buttons {
        input::release_button(btn, mon);
    }
    for (vk, (scan, ext)) in held_keys {
        input::key_event(vk, scan, true, ext);
    }
}

fn handle_control(ses: &Session, plain: &[u8], order: &mut InOrder) {
    match plain[0] {
        OP_VIEWER_CAPS if plain.len() >= 2 => {
            ses.viewer_caps.store(plain[1], Ordering::Relaxed);
            let reliable = plain[1] & VIEWER_CAP_RELIABLE != 0;
            ses.tx.set_acked(reliable);
            // Such a viewer repeats lost input by itself, so waiting for it is worth it.
            order.max_gap = Duration::from_millis(if reliable { 1500 } else { 100 });
        }
        OP_ACK => {
            if let Some((next, seq)) = parse_ack(plain) {
                ses.tx.on_ack(next, seq);
            }
        }
        OP_NACK => {
            let Some((id, mut list)) = parse_nack(plain) else { return };
            let frame = ses.sent.lock().ok().and_then(|c| c.get(id));
            if let Some(f) = frame {
                if list.is_empty() {
                    list = (0..f.frag_count() as u16).collect();
                }
                ses.lost.fetch_add(list.len() as u32, Ordering::Relaxed);
                let _ = send_frame_fragments(&ses.sock, &ses.peer, &ses.cipher, &f, Some(&list), ses.pace_bps);
            }
        }
        OP_SET_CONFIG if plain.len() >= 7 => {
            let new = StreamConfig {
                monitor_idx: (plain[1] as i8 as i32).max(0),
                max_width: (u16::from_le_bytes([plain[2], plain[3]]) as u32).clamp(640, 3840),
                target_fps: (plain[4] as u32).clamp(15, 60),
                bitrate_kbps: (u16::from_le_bytes([plain[5], plain[6]]) as u32).clamp(800, 25000),
            };
            if let Ok(mut c) = ses.cfg.lock() {
                if *c != new {
                    *c = new;
                    ses.config_dirty.store(true, Ordering::SeqCst);
                }
            }
        }
        OP_REQUEST_KEYFRAME => {
            ses.lost.fetch_add(10, Ordering::Relaxed);
            ses.force_keyframe.store(true, Ordering::SeqCst);
        }
        OP_PING if plain.len() >= 9 => {
            let mut pong = plain[..9].to_vec();
            pong[0] = OP_PONG;
            ses.send(&pong);
        }
        // Version 2.0 / Android: whole text in one packet, or empty = "send me yours".
        OP_CLIPBOARD_CLIENT => {
            if plain.len() > 1 {
                if let (Ok(txt), Ok(mut c)) = (std::str::from_utf8(&plain[1..]), ses.clip.lock()) {
                    c.put(txt);
                }
            } else if let Some(txt) = input::get_clipboard_text() {
                let mut end = txt.len().min(1200);
                while !txt.is_char_boundary(end) {
                    end -= 1;
                }
                if end > 0 {
                    ses.send(&build_text_msg(OP_CLIPBOARD_HOST, &txt[..end]));
                }
            }
        }
        OP_DISCONNECT => ses.stop.store(true, Ordering::SeqCst),
        _ => {}
    }
}

fn compute_encode_dims(src_w: usize, src_h: usize, max_width: usize) -> (usize, usize) {
    let (mut w, mut h) = if src_w > max_width && max_width >= 640 {
        let ratio = max_width as f64 / src_w as f64;
        (max_width, (src_h as f64 * ratio).round() as usize)
    } else {
        (src_w, src_h)
    };
    w = (w & !1).max(64);
    h = (h & !1).max(64);
    (w, h)
}

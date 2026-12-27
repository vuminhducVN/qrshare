use super::crypto::SessionCipher;
use super::protocol::{build_nack, VideoFragmentHeader, VIDEO_FLAG_KEYFRAME, VIDEO_FRAG_CHUNK};
use super::upnp::is_private_or_cgnat;
use anyhow::{anyhow, Result};
use rand::rngs::OsRng;
use rand::RngCore;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
#[link(name = "ws2_32")]
extern "system" {
    fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
    fn WSAPoll(fds: *mut PollFd, nfds: u32, timeout: i32) -> i32;
}

#[cfg(windows)]
#[repr(C)]
struct PollFd {
    fd: usize,
    events: i16,
    revents: i16,
}

/// Waits up to `wait` for one datagram. `None` = nothing arrived (or a harmless ICMP reset).
///
/// Never use `set_read_timeout` + `recv_from` on Windows for this: when SO_RCVTIMEO expires, the
/// cancelled receive swallows a datagram that lands at that very moment, i.e. random packet loss
/// even on localhost.
pub fn recv_wait(socket: &UdpSocket, buf: &mut [u8], wait: Duration) -> Option<(usize, SocketAddr)> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        const POLLRDNORM: i16 = 0x0100;
        let mut p = PollFd { fd: socket.as_raw_socket() as usize, events: POLLRDNORM, revents: 0 };
        let ms = wait.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        if unsafe { WSAPoll(&mut p, 1, ms) } <= 0 {
            return None;
        }
        socket.recv_from(buf).ok()
    }
    #[cfg(not(windows))]
    {
        let _ = socket.set_read_timeout(Some(wait.max(Duration::from_millis(1))));
        socket.recv_from(buf).ok()
    }
}

/// Expands OS UDP send/receive kernel buffers from Windows' tiny 64 KB default to 4 MB
/// so 4K & 60 FPS H.264 keyframes NEVER overflow the socket buffer and drop packets.
pub fn tune_udp_socket(socket: &UdpSocket) {
    let _ = socket;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        const SOL_SOCKET: i32 = 0xFFFF;
        const SO_SNDBUF: i32 = 0x1001;
        const SO_RCVBUF: i32 = 0x1002;
        let raw = socket.as_raw_socket() as usize;
        let buf_bytes: i32 = 4 * 1024 * 1024;
        unsafe {
            let _ = setsockopt(raw, SOL_SOCKET, SO_SNDBUF, &buf_bytes as *const i32 as *const u8, 4);
            let _ = setsockopt(raw, SOL_SOCKET, SO_RCVBUF, &buf_bytes as *const i32 as *const u8, 4);
        }
    }
}

pub const RELAY_MAGIC: &[u8; 4] = b"VDR1";
pub const RELAY_HEADER_LEN: usize = 13; // 4 magic + 8 token + 1 role (0=Host, 1=Viewer)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkType {
    DirectLan,
    DirectP2p,
    Relay,
}

impl LinkType {
    pub fn label(&self) -> &'static str {
        match self {
            LinkType::DirectLan => "LAN Trực tiếp",
            LinkType::DirectP2p => "P2P UDP Trực tiếp",
            LinkType::Relay => "Relay UDP (E2EE)",
        }
    }

    pub fn label_en(&self) -> &'static str {
        match self {
            LinkType::DirectLan => "Direct LAN",
            LinkType::DirectP2p => "Direct P2P UDP",
            LinkType::Relay => "Relay UDP (E2EE)",
        }
    }
}

/// Where the other side is. Clones share the address, so all threads follow a change.
#[derive(Debug, Clone)]
pub struct PeerChannel {
    addr: Arc<Mutex<Path>>,
    pub link_type: LinkType,
    pub relay_prefix: Option<[u8; RELAY_HEADER_LEN]>,
}

#[derive(Debug)]
struct Path {
    addr: SocketAddr,
    newest_seq: u64,
    last_heard: Instant,
}

impl PeerChannel {
    pub fn direct(peer_addr: SocketAddr) -> Self {
        Self { addr: Self::path(peer_addr), link_type: classify_link(peer_addr), relay_prefix: None }
    }

    pub fn relay(relay_addr: SocketAddr, token: [u8; 8], is_host: bool) -> Self {
        Self { addr: Self::path(relay_addr), link_type: LinkType::Relay, relay_prefix: Some(build_relay_prefix(token, is_host)) }
    }

    fn path(addr: SocketAddr) -> Arc<Mutex<Path>> {
        Arc::new(Mutex::new(Path { addr, newest_seq: 0, last_heard: Instant::now() }))
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr.lock().map(|p| p.addr).unwrap_or_else(|e| e.into_inner().addr)
    }

    /// Call for every packet that decrypted correctly (that alone proves who sent it, whatever
    /// address it came from).
    ///
    /// PCs with several networks (cable + Wi-Fi, VPN) are reachable on more than one address, and
    /// each side may have settled on a different one. The connection moves to the address that is
    /// really being used; the same goes for a router that changes the port in the middle of a
    /// session. `patience` differs between host and viewer so that both do not swap forever.
    pub fn heard_from(&self, src: SocketAddr, wire_seq: u64, patience: Duration) {
        let Ok(mut p) = self.addr.lock() else { return };
        if src == p.addr {
            p.last_heard = Instant::now();
        } else if self.relay_prefix.is_none() && wire_seq > p.newest_seq && p.last_heard.elapsed() > patience {
            p.addr = src;
            p.last_heard = Instant::now();
        }
        p.newest_seq = p.newest_seq.max(wire_seq);
    }

    pub fn send(&self, socket: &UdpSocket, wire: &[u8]) -> std::io::Result<usize> {
        #[cfg(any(test, feature = "devtest"))]
        if test_loss::drop_this() || test_loss::queue_full(wire.len()) {
            return Ok(wire.len());
        }
        if let Some(prefix) = self.relay_prefix {
            let total = RELAY_HEADER_LEN + wire.len();
            if total <= 2048 {
                let mut stack_buf = [0u8; 2048];
                stack_buf[..RELAY_HEADER_LEN].copy_from_slice(&prefix);
                stack_buf[RELAY_HEADER_LEN..total].copy_from_slice(wire);
                return socket.send_to(&stack_buf[..total], self.addr());
            }
            let mut heap_buf = Vec::with_capacity(total);
            heap_buf.extend_from_slice(&prefix);
            heap_buf.extend_from_slice(wire);
            socket.send_to(&heap_buf, self.addr())
        } else {
            socket.send_to(wire, self.addr())
        }
    }
}

pub fn build_relay_prefix(token: [u8; 8], is_host: bool) -> [u8; RELAY_HEADER_LEN] {
    let mut prefix = [0u8; RELAY_HEADER_LEN];
    prefix[0..4].copy_from_slice(RELAY_MAGIC);
    prefix[4..12].copy_from_slice(&token);
    prefix[12] = if is_host { 0 } else { 1 };
    prefix
}

#[derive(Debug, Clone, Copy)]
pub struct RelayConfig {
    pub relay_addr: SocketAddr,
    pub token: [u8; 8],
    pub is_host: bool,
}

fn find_public_ipv4_candidate(candidates: &[SocketAddr]) -> Option<SocketAddr> {
    candidates.iter().copied().find(|a| match a.ip() {
        IpAddr::V4(v4) => !is_private_or_cgnat(v4),
        IpAddr::V6(_) => false,
    })
}

fn generate_birthday_ports(hint_port: u16, count: usize) -> Vec<u16> {
    let mut ports = Vec::with_capacity(count);
    let mut seen = HashSet::with_capacity(count + 32);

    for delta in 1i32..=12 {
        for cand in [hint_port as i32 + delta, hint_port as i32 - delta] {
            if (1025..=65535).contains(&cand) {
                let p = cand as u16;
                if seen.insert(p) {
                    ports.push(p);
                }
            }
        }
    }

    let mut rng_buf = [0u8; 2];
    while ports.len() < count {
        OsRng.fill_bytes(&mut rng_buf);
        let raw = u16::from_le_bytes(rng_buf);
        let p = 1025 + (raw % (65535 - 1025));
        if seen.insert(p) {
            ports.push(p);
        }
    }
    ports
}

/// Performs multi-stage NAT traversal returning the winning `(UdpSocket, PeerChannel)`:
/// - Phase 1 (0..1.4s): Zero-hop direct punch (LAN + UPnP + DMZ + STUN Cone P2P).
/// - Phase 2 (1.4s..timeout): Tailscale-style Birthday-Attack Hard-NAT Traversal.
/// - Phase 3 (4s..timeout, if custom server configured): Automatic E2EE UDP Relay fallback.
#[allow(clippy::too_many_arguments)]
pub fn establish_udp_peer(
    primary_socket: UdpSocket,
    cipher: &SessionCipher,
    candidate_endpoints: &[SocketAddr],
    is_host: bool,
    my_symmetric_nat: bool,
    peer_symmetric_nat: bool,
    relay: Option<RelayConfig>,
    timeout: Duration,
) -> Result<(UdpSocket, PeerChannel)> {
    if candidate_endpoints.is_empty() && relay.is_none() {
        return Err(anyhow!("Không có địa chỉ UDP đích để kết nối."));
    }

    let punch_pkt = cipher.build_punch_packet();

    let start = Instant::now();
    let deadline = start + timeout;
    let relay_delay = if candidate_endpoints.is_empty() {
        Duration::from_millis(0)
    } else {
        Duration::from_secs(4)
    };
    let relay_channel = relay.map(|r| PeerChannel::relay(r.relay_addr, r.token, r.is_host));

    let phase1_end = (start + Duration::from_millis(1400)).min(deadline);
    let mut last_send = Instant::now() - Duration::from_secs(1);
    let mut recv_buf = [0u8; 2048];

    while Instant::now() < phase1_end {
        if last_send.elapsed() >= Duration::from_millis(110) {
            for &ep in candidate_endpoints {
                let _ = primary_socket.send_to(&punch_pkt, ep);
            }
            if let Some(ref rc) = relay_channel {
                if start.elapsed() >= relay_delay {
                    let _ = rc.send(&primary_socket, &punch_pkt);
                }
            }
            last_send = Instant::now();
        }

        if let Some((n, src)) = recv_wait(&primary_socket, &mut recv_buf, Duration::from_millis(25)) {
            if let Some(ch) = check_accepted_packet(&recv_buf[..n], src, cipher, &relay_channel, &primary_socket, &punch_pkt) {
                tune_udp_socket(&primary_socket);
                return Ok((primary_socket, ch));
            }
        }
    }

    let peer_pub_opt = find_public_ipv4_candidate(candidate_endpoints);
    let use_birthday = peer_pub_opt.is_some();

    if use_birthday && Instant::now() < deadline {
        let peer_pub = peer_pub_opt.unwrap();
        let i_am_multi_socket = if my_symmetric_nat != peer_symmetric_nat {
            my_symmetric_nat
        } else {
            !is_host
        };

        if i_am_multi_socket {
            let _ = primary_socket.set_nonblocking(true);
            let mut round = 0u32;
            while Instant::now() < deadline && round < 6 {
                round += 1;
                let mut pool: Vec<UdpSocket> = Vec::with_capacity(256);
                for _ in 0..256 {
                    if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
                        if s.set_nonblocking(true).is_ok() {
                            pool.push(s);
                        }
                    }
                }

                let round_start = Instant::now();
                let round_end = (round_start + Duration::from_millis(2100)).min(deadline);
                let mut wave = 0u32;
                let mut last_wave_at = round_start - Duration::from_secs(5);
                let mut last_primary_punch = round_start - Duration::from_secs(5);

                while Instant::now() < round_end {
                    if wave < 3 && last_wave_at.elapsed() >= Duration::from_millis(620) {
                        wave += 1;
                        for (idx, s) in pool.iter().enumerate() {
                            let _ = s.send_to(&punch_pkt, peer_pub);
                            if (idx + 1) % 24 == 0 {
                                std::thread::sleep(Duration::from_millis(4));
                            }
                        }
                        last_wave_at = Instant::now();
                    }

                    if last_primary_punch.elapsed() >= Duration::from_millis(200) {
                        for &ep in candidate_endpoints {
                            let _ = primary_socket.send_to(&punch_pkt, ep);
                        }
                        if let Some(ref rc) = relay_channel {
                            if start.elapsed() >= relay_delay {
                                let _ = rc.send(&primary_socket, &punch_pkt);
                            }
                        }
                        last_primary_punch = Instant::now();
                    }

                    if let Ok((n, src)) = primary_socket.recv_from(&mut recv_buf) {
                        if let Some(ch) = check_accepted_packet(&recv_buf[..n], src, cipher, &relay_channel, &primary_socket, &punch_pkt) {
                            let _ = primary_socket.set_nonblocking(false);
                                        tune_udp_socket(&primary_socket);
                            return Ok((primary_socket, ch));
                        }
                    }

                    let mut winner_idx: Option<(usize, PeerChannel)> = None;
                    for (idx, s) in pool.iter().enumerate() {
                        if let Ok((n, src)) = s.recv_from(&mut recv_buf) {
                            if let Some(ch) = check_accepted_packet(&recv_buf[..n], src, cipher, &None, s, &punch_pkt) {
                                winner_idx = Some((idx, ch));
                                break;
                            }
                        }
                    }

                    if let Some((idx, ch)) = winner_idx {
                        let winning_sock = pool.swap_remove(idx);
                        let _ = winning_sock.set_nonblocking(false);
                        tune_udp_socket(&winning_sock);
                        for _ in 0..6 {
                            let _ = ch.send(&winning_sock, &punch_pkt);
                        }
                        return Ok((winning_sock, ch));
                    }

                    std::thread::sleep(Duration::from_millis(8));
                }
            }
            let _ = primary_socket.set_nonblocking(false);
        } else {
            let target_ip = peer_pub.ip();
            let spray_ports = generate_birthday_ports(peer_pub.port(), 600);
            let mut spray_cursor = 0usize;
            let mut last_spray_tick = Instant::now() - Duration::from_secs(1);
            let mut last_direct_tick = Instant::now() - Duration::from_secs(1);

            while Instant::now() < deadline {
                if last_spray_tick.elapsed() >= Duration::from_millis(10) {
                    if spray_cursor < spray_ports.len() {
                        let batch_end = (spray_cursor + 24).min(spray_ports.len());
                        for &p in &spray_ports[spray_cursor..batch_end] {
                            let _ = primary_socket.send_to(&punch_pkt, SocketAddr::new(target_ip, p));
                        }
                        spray_cursor = batch_end;
                        last_spray_tick = Instant::now();
                    } else if last_spray_tick.elapsed() >= Duration::from_millis(1600) {
                        spray_cursor = 0;
                        last_spray_tick = Instant::now();
                    }
                }

                if last_direct_tick.elapsed() >= Duration::from_millis(180) {
                    for &ep in candidate_endpoints {
                        let _ = primary_socket.send_to(&punch_pkt, ep);
                    }
                    if let Some(ref rc) = relay_channel {
                        if start.elapsed() >= relay_delay {
                            let _ = rc.send(&primary_socket, &punch_pkt);
                        }
                    }
                    last_direct_tick = Instant::now();
                }

                for _ in 0..8 {
                    match recv_wait(&primary_socket, &mut recv_buf, Duration::from_millis(8)) {
                        Some((n, src)) => {
                            if let Some(ch) = check_accepted_packet(&recv_buf[..n], src, cipher, &relay_channel, &primary_socket, &punch_pkt) {
                                                tune_udp_socket(&primary_socket);
                                return Ok((primary_socket, ch));
                            }
                        }
                        None => break,
                    }
                }
            }
        }
    } else {
        while Instant::now() < deadline {
            if last_send.elapsed() >= Duration::from_millis(120) {
                for &ep in candidate_endpoints {
                    let _ = primary_socket.send_to(&punch_pkt, ep);
                }
                if let Some(ref rc) = relay_channel {
                    if start.elapsed() >= relay_delay {
                        let _ = rc.send(&primary_socket, &punch_pkt);
                    }
                }
                last_send = Instant::now();
            }
            if let Some((n, src)) = recv_wait(&primary_socket, &mut recv_buf, Duration::from_millis(25)) {
                if let Some(ch) = check_accepted_packet(&recv_buf[..n], src, cipher, &relay_channel, &primary_socket, &punch_pkt) {
                        tune_udp_socket(&primary_socket);
                    return Ok((primary_socket, ch));
                }
            }
        }
    }

    Err(anyhow!("p2p_blocked"))
}

fn check_accepted_packet(
    pkt: &[u8],
    src: SocketAddr,
    cipher: &SessionCipher,
    relay_channel: &Option<PeerChannel>,
    sock: &UdpSocket,
    punch_pkt: &[u8; 20],
) -> Option<PeerChannel> {
    let is_punch = cipher.is_valid_punch(pkt);
    let is_data = !is_punch && cipher.decrypt_packet(pkt).is_some();
    if !is_punch && !is_data {
        return None;
    }
    let ch = match relay_channel {
        Some(ref rc) if src == rc.addr() => rc.clone(),
        _ => PeerChannel::direct(src),
    };
    let repeats = if is_punch { 6 } else { 2 };
    for _ in 0..repeats {
        let _ = ch.send(sock, punch_pkt);
    }
    Some(ch)
}

fn classify_link(addr: SocketAddr) -> LinkType {
    match addr.ip() {
        IpAddr::V4(v4) => {
            if v4.is_loopback() || v4.is_private() || v4.is_link_local() {
                LinkType::DirectLan
            } else {
                LinkType::DirectP2p
            }
        }
        IpAddr::V6(_) => LinkType::DirectP2p,
    }
}

/// Simulated packet loss for stress tests (`QRS_LOSS=30` = 3 %).
#[cfg(any(test, feature = "devtest"))]
pub mod test_loss {
    use std::sync::atomic::{AtomicU32, Ordering};
    pub static PERMILLE: AtomicU32 = AtomicU32::new(0);
    /// `QRS_RATE=40`: a 40 Mbps Wi-Fi whose buffer holds 300 KB; what does not fit is lost.
    pub fn queue_full(bytes: usize) -> bool {
        static RATE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
        static QUEUE: std::sync::Mutex<Option<(std::time::Instant, f64)>> = std::sync::Mutex::new(None);
        let mbps = *RATE.get_or_init(|| std::env::var("QRS_RATE").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0));
        if mbps <= 0.0 {
            return false;
        }
        let mut q = QUEUE.lock().unwrap();
        let (at, fill) = q.unwrap_or((std::time::Instant::now(), 0.0));
        let left = (fill - at.elapsed().as_secs_f64() * mbps * 125_000.0).max(0.0);
        let full = left + bytes as f64 > 300_000.0;
        *q = Some((std::time::Instant::now(), if full { left } else { left + bytes as f64 }));
        full
    }

    pub fn drop_this() -> bool {
        static FROM_ENV: std::sync::Once = std::sync::Once::new();
        FROM_ENV.call_once(|| {
            if let Some(p) = std::env::var("QRS_LOSS").ok().and_then(|v| v.parse().ok()) {
                PERMILLE.store(p, Ordering::Relaxed);
            }
        });
        let p = PERMILLE.load(Ordering::Relaxed);
        p > 0 && rand::random::<u32>() % 1000 < p
    }
}

pub struct SentFrame {
    pub frame_id: u32,
    pub is_keyframe: bool,
    pub width: u16,
    pub height: u16,
    pub data: Vec<u8>,
}

impl SentFrame {
    pub fn frag_count(&self) -> usize {
        self.data.len().div_ceil(VIDEO_FRAG_CHUNK)
    }

    fn write_frag(&self, idx: usize, out: &mut Vec<u8>) {
        out.clear();
        VideoFragmentHeader {
            frame_id: self.frame_id,
            flags: if self.is_keyframe { VIDEO_FLAG_KEYFRAME } else { 0 },
            frag_idx: idx as u16,
            frag_count: self.frag_count() as u16,
            width: self.width,
            height: self.height,
        }
        .write_into(out);
        let start = idx * VIDEO_FRAG_CHUNK;
        out.extend_from_slice(&self.data[start..(start + VIDEO_FRAG_CHUNK).min(self.data.len())]);
    }
}

/// The last couple of seconds of video, kept so lost fragments can be sent again.
#[derive(Default)]
pub struct SentCache {
    frames: VecDeque<Arc<SentFrame>>,
    bytes: usize,
}

impl SentCache {
    pub fn add(&mut self, f: Arc<SentFrame>) {
        self.bytes += f.data.len();
        self.frames.push_back(f);
        while self.frames.len() > 120 || (self.bytes > 8 << 20 && self.frames.len() > 1) {
            if let Some(old) = self.frames.pop_front() {
                self.bytes -= old.data.len();
            }
        }
    }

    pub fn get(&self, frame_id: u32) -> Option<Arc<SentFrame>> {
        self.frames.iter().rev().find(|f| f.frame_id == frame_id).cloned()
    }
}

/// Sends the given fragments (`None` = all). A network hiccup only loses packets, never the session.
/// `pace_bps` spreads a big frame out so it does not overflow a slow router's queue.
pub fn send_frame_fragments(
    socket: &UdpSocket,
    peer: &PeerChannel,
    cipher: &SessionCipher,
    frame: &SentFrame,
    only: Option<&[u16]>,
    pace_bps: Option<u64>,
) -> Result<usize> {
    let count = frame.frag_count();
    if count == 0 {
        return Ok(0);
    }
    if count > u16::MAX as usize {
        return Err(anyhow!("frame too large"));
    }
    let mut plain = Vec::with_capacity(VideoFragmentHeader::SIZE + VIDEO_FRAG_CHUNK);
    let n = only.map(|o| o.len()).unwrap_or(count);
    let start = Instant::now();
    let mut bytes = 0usize;
    for i in 0..n {
        let idx = only.map(|o| o[i] as usize).unwrap_or(i);
        if idx >= count {
            continue;
        }
        frame.write_frag(idx, &mut plain);
        let wire = cipher.encrypt_packet(&plain)?;
        let _ = peer.send(socket, &wire);
        bytes += wire.len();
        if n > 12 && (i + 1) % 10 == 0 && i + 1 < n {
            match pace_bps {
                Some(bps) => {
                    let due = Duration::from_micros(bytes as u64 * 8_000_000 / bps.max(1_000_000));
                    if let Some(ahead) = due.checked_sub(start.elapsed()).filter(|a| *a >= Duration::from_millis(1)) {
                        std::thread::sleep(ahead);
                    }
                }
                None => {
                    let pace_end = Instant::now() + Duration::from_micros(120);
                    while Instant::now() < pace_end {
                        std::hint::spin_loop();
                    }
                }
            }
        }
    }
    Ok(bytes)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn send_video_frame_udp(
    socket: &UdpSocket,
    peer: &PeerChannel,
    cipher: &SessionCipher,
    frame_id: u32,
    is_keyframe: bool,
    width: u16,
    height: u16,
    h264_annex_b: &[u8],
) -> Result<usize> {
    let f = SentFrame { frame_id, is_keyframe, width, height, data: h264_annex_b.to_vec() };
    send_frame_fragments(socket, peer, cipher, &f, None, None)
}

#[allow(dead_code)] // the Android viewer and the tests read all of them
pub struct CompletedVideoFrame {
    pub frame_id: u32,
    pub is_keyframe: bool,
    pub width: u16,
    pub height: u16,
    pub data: Vec<u8>,
}

struct PartialFrame {
    width: u16,
    height: u16,
    is_keyframe: bool,
    /// 0 = nothing of this frame arrived yet, only its successors did.
    frag_count: u16,
    received_count: u16,
    frags: Vec<Option<Vec<u8>>>,
    first_seen: Instant,
    last_frag: Instant,
    last_nack: Option<Instant>,
}

impl PartialFrame {
    fn empty(now: Instant) -> Self {
        Self {
            width: 0,
            height: 0,
            is_keyframe: false,
            frag_count: 0,
            received_count: 0,
            frags: Vec::new(),
            first_seen: now,
            last_frag: now,
            last_nack: None,
        }
    }

    fn complete(&self) -> bool {
        self.frag_count > 0 && self.received_count == self.frag_count
    }

    fn finish(self, frame_id: u32) -> CompletedVideoFrame {
        let mut data = Vec::with_capacity(self.frag_count as usize * VIDEO_FRAG_CHUNK);
        for f in self.frags.into_iter().flatten() {
            data.extend_from_slice(&f);
        }
        CompletedVideoFrame { frame_id, is_keyframe: self.is_keyframe, width: self.width, height: self.height, data }
    }
}

/// Turns fragments back into frames, always handing them out in order.
///
/// With a host that can resend (`set_retransmit`), missing fragments are asked for again
/// (`take_nacks`) and only a frame that stays broken costs a new keyframe.
pub struct VideoReassembler {
    partials: BTreeMap<u32, PartialFrame>,
    last_completed_frame: u32,
    needs_keyframe: bool,
    last_kf_req: Instant,
    retransmit: bool,
    rtt: Duration,
}

impl VideoReassembler {
    pub fn new() -> Self {
        Self {
            partials: BTreeMap::new(),
            last_completed_frame: 0,
            needs_keyframe: true,
            // Every stream starts with a keyframe, no need to ask for one right away.
            last_kf_req: Instant::now(),
            retransmit: false,
            rtt: Duration::from_millis(30),
        }
    }

    pub fn set_retransmit(&mut self, on: bool) {
        self.retransmit = on;
    }

    pub fn set_rtt_ms(&mut self, ms: u32) {
        self.rtt = Duration::from_millis(ms.clamp(1, 1500) as u64);
    }

    /// Longest time a hole may block the picture before we ask for a fresh keyframe.
    fn patience(&self) -> Duration {
        if self.retransmit {
            (self.rtt * 8 + Duration::from_millis(60)).clamp(Duration::from_millis(150), Duration::from_millis(1200))
        } else {
            Duration::from_millis(95)
        }
    }

    fn ask_keyframe(&mut self) -> bool {
        let every = (self.rtt * 2).max(Duration::from_millis(200));
        let ask = self.last_kf_req.elapsed() >= every;
        if ask {
            self.last_kf_req = Instant::now();
        }
        ask
    }

    /// Returns a frame that is ready to decode and whether a keyframe should be requested.
    /// Call `pop_ready` afterwards until it returns `None`: one fragment can unblock several frames.
    pub fn push_fragment(&mut self, hdr: VideoFragmentHeader, chunk: &[u8]) -> (Option<CompletedVideoFrame>, bool) {
        if hdr.frag_count == 0 || hdr.frag_idx >= hdr.frag_count || hdr.frame_id <= self.last_completed_frame {
            return (None, false);
        }
        let now = Instant::now();

        // Frames between the newest known one and this one are missing completely.
        if self.retransmit && !self.needs_keyframe {
            let newest = self.partials.last_key_value().map(|(k, _)| *k).unwrap_or(self.last_completed_frame);
            if hdr.frame_id > newest + 1 && hdr.frame_id - newest < 90 {
                for id in newest + 1..hdr.frame_id {
                    self.partials.insert(id, PartialFrame::empty(now));
                }
            }
        }

        let p = self.partials.entry(hdr.frame_id).or_insert_with(|| PartialFrame::empty(now));
        if p.frag_count == 0 {
            p.width = hdr.width;
            p.height = hdr.height;
            p.is_keyframe = hdr.flags & VIDEO_FLAG_KEYFRAME != 0;
            p.frag_count = hdr.frag_count;
            p.frags = vec![None; hdr.frag_count as usize];
        }
        if let Some(slot @ None) = p.frags.get_mut(hdr.frag_idx as usize) {
            *slot = Some(chunk.to_vec());
            p.received_count += 1;
        }
        p.last_frag = now;

        let ready = self.pop_ready();
        let ask = ready.is_none() && self.poll_stuck();
        (ready, ask)
    }

    /// Newest keyframe that is still arriving or being repaired.
    fn keyframe_on_its_way(&self) -> Option<u32> {
        let limit = self.patience() * 2;
        self.partials.iter().rev().find(|(_, p)| p.is_keyframe && p.first_seen.elapsed() < limit).map(|(id, _)| *id)
    }

    pub fn pop_ready(&mut self) -> Option<CompletedVideoFrame> {
        // A complete keyframe makes everything before it irrelevant.
        let key = self.partials.iter().rev().find(|(_, p)| p.is_keyframe && p.complete()).map(|(id, _)| *id);
        let id = match key {
            Some(id) => id,
            None if self.needs_keyframe => return None,
            None => {
                let (&id, p) = self.partials.first_key_value()?;
                if id != self.last_completed_frame + 1 || !p.complete() {
                    return None;
                }
                id
            }
        };
        self.partials = self.partials.split_off(&id);
        let f = self.partials.remove(&id)?.finish(id);
        self.last_completed_frame = id;
        self.needs_keyframe = false;
        Some(f)
    }

    /// Call regularly, also when nothing arrives. True = request a keyframe now.
    pub fn poll_stuck(&mut self) -> bool {
        if !self.needs_keyframe {
            let mut patience = self.patience();
            // The host cannot resend and a later frame is already complete: no point in waiting
            // longer than plain reordering takes.
            if !self.retransmit && self.partials.values().any(|p| p.complete()) {
                patience = Duration::from_millis(25);
            }
            let stuck = match self.partials.first_key_value() {
                Some((_, p)) if p.complete() => p.last_frag.elapsed() > patience, // the one before it is missing
                Some((_, p)) => p.first_seen.elapsed() > patience,
                None => false,
            };
            if !stuck {
                return false;
            }
            self.needs_keyframe = true;
        }
        match self.keyframe_on_its_way() {
            Some(id) => {
                self.partials = self.partials.split_off(&id);
                false
            }
            None => {
                self.partials.clear();
                self.ask_keyframe()
            }
        }
    }

    /// Ready-to-send OP_NACK packets for everything that looks lost.
    pub fn take_nacks(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if !self.retransmit {
            return out;
        }
        let again = self.rtt * 5 / 4 + Duration::from_millis(12);
        let newest = self.partials.last_key_value().map(|(k, _)| *k).unwrap_or(0);
        // While waiting for a keyframe only the keyframe and what follows it is worth repairing.
        let from = if self.needs_keyframe {
            match self.partials.iter().find(|(_, p)| p.is_keyframe) {
                Some((id, _)) => *id,
                None => return out,
            }
        } else {
            0
        };
        for (&id, p) in self.partials.range_mut(from..) {
            if p.complete() || p.last_nack.is_some_and(|t| t.elapsed() < again) || out.len() >= 24 {
                continue;
            }
            // The sender is done with this frame if a later one showed up or it went quiet.
            let quiet = p.last_frag.elapsed();
            if !(id < newest && quiet >= Duration::from_millis(3) || quiet >= Duration::from_millis(14)) {
                continue;
            }
            let missing: Vec<u16> = p.frags.iter().enumerate().filter(|(_, f)| f.is_none()).map(|(i, _)| i as u16).take(500).collect();
            p.last_nack = Some(Instant::now());
            out.push(build_nack(id, &missing));
        }
        out
    }

    pub fn last_frame_id(&self) -> u32 {
        self.last_completed_frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use crate::remote::crypto::EphemeralKeypair;
    use crate::remote::signaling::derive_relay_token;

    #[test]
    fn udp_p2p_punch_and_encrypted_video_reassembly_works() {
        let host_kp = EphemeralKeypair::generate();
        let viewer_kp = EphemeralKeypair::generate();
        let salt = b"session-test-123";

        let host_cipher = host_kp.derive_session_cipher(&viewer_kp.public, salt, true);
        let viewer_cipher = viewer_kp.derive_session_cipher(&host_kp.public, salt, false);

        let host_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let viewer_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let host_addr = host_sock.local_addr().unwrap();
        let viewer_addr = viewer_sock.local_addr().unwrap();

        let t = std::thread::spawn(move || {
            establish_udp_peer(
                host_sock,
                &host_cipher,
                &[viewer_addr],
                true,
                false,
                false,
                None,
                Duration::from_secs(2),
            )
            .map(|(s, ch)| (s, ch, host_cipher))
        });

        let (viewer_sock, ch_v) = establish_udp_peer(
            viewer_sock,
            &viewer_cipher,
            &[host_addr],
            false,
            false,
            false,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let (host_sock, ch_h, host_cipher) = t.join().unwrap().unwrap();
        assert_eq!(ch_v.addr(), host_addr);
        assert_eq!(ch_h.addr(), viewer_addr);
        assert_eq!(ch_v.link_type, LinkType::DirectLan);
        assert_eq!(ch_h.link_type, LinkType::DirectLan);

        let fake_h264: Vec<u8> = (0..6000).map(|i| (i % 251) as u8).collect();
        send_video_frame_udp(&host_sock, &ch_h, &host_cipher, 1, true, 1920, 1080, &fake_h264).unwrap();

        viewer_sock.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut reasm = VideoReassembler::new();
        let mut buf = [0u8; 2048];
        let mut completed = None;
        for _ in 0..16 {
            if let Ok((n, _)) = viewer_sock.recv_from(&mut buf) {
                if let Some((_, plain)) = viewer_cipher.decrypt_packet(&buf[..n]) {
                    if let Some((hdr, chunk)) = VideoFragmentHeader::parse(&plain) {
                        let (frame, _) = reasm.push_fragment(hdr, chunk);
                        if frame.is_some() {
                            completed = frame;
                            break;
                        }
                    }
                }
            }
        }
        let f = completed.expect("Should reassemble complete video frame");
        assert_eq!(f.frame_id, 1);
        assert!(f.is_keyframe);
        assert_eq!(f.data, fake_h264);
    }

    #[test]
    fn both_sides_settle_on_the_same_path() {
        let a: [SocketAddr; 2] = ["10.0.0.1:1".parse().unwrap(), "10.9.0.1:1".parse().unwrap()];
        let b: [SocketAddr; 2] = ["10.0.0.2:2".parse().unwrap(), "10.9.0.2:2".parse().unwrap()];
        // Viewer A talks to B over network 0, host B answers over network 1.
        let (viewer, host) = (PeerChannel::direct(b[0]), PeerChannel::direct(a[1]));
        let net = |list: &[SocketAddr; 2], x: SocketAddr| list.iter().position(|y| *y == x).unwrap();
        let mut changes = 0;
        for seq in 1..=300u64 {
            let (v, h) = (net(&b, viewer.addr()), net(&a, host.addr()));
            host.heard_from(a[v], seq, Duration::from_millis(400));
            viewer.heard_from(b[h], seq, Duration::from_millis(60));
            changes += (net(&b, viewer.addr()) != v) as u32 + (net(&a, host.addr()) != h) as u32;
            std::thread::sleep(Duration::from_millis(3));
        }
        assert_eq!(net(&b, viewer.addr()), net(&a, host.addr()));
        assert_eq!(changes, 1);
    }

    #[test]
    fn udp_relay_forwarding_works() {
        let relay_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_addr = relay_sock.local_addr().unwrap();
        relay_sock.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_r = stop.clone();

        let relay_thread = std::thread::spawn(move || {
            let mut rooms: HashMap<[u8; 8], (Option<SocketAddr>, Option<SocketAddr>)> = HashMap::new();
            let mut buf = [0u8; 2048];
            while !stop_r.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok((n, src)) = relay_sock.recv_from(&mut buf) {
                    if n >= RELAY_HEADER_LEN && &buf[0..4] == RELAY_MAGIC {
                        let mut tok = [0u8; 8];
                        tok.copy_from_slice(&buf[4..12]);
                        let role = buf[12];
                        let entry = rooms.entry(tok).or_insert((None, None));
                        let target = if role == 0 {
                            entry.0 = Some(src);
                            entry.1
                        } else {
                            entry.1 = Some(src);
                            entry.0
                        };
                        if let Some(dst) = target {
                            if n > RELAY_HEADER_LEN {
                                let _ = relay_sock.send_to(&buf[RELAY_HEADER_LEN..n], dst);
                            }
                        }
                    }
                }
            }
        });

        let host_kp = EphemeralKeypair::generate();
        let viewer_kp = EphemeralKeypair::generate();
        let salt = b"relay-sess-999";
        let token = derive_relay_token("relay-sess-999");

        let host_cipher = host_kp.derive_session_cipher(&viewer_kp.public, salt, true);
        let viewer_cipher = viewer_kp.derive_session_cipher(&host_kp.public, salt, false);

        let host_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let viewer_sock = UdpSocket::bind("127.0.0.1:0").unwrap();

        let t = std::thread::spawn(move || {
            establish_udp_peer(
                host_sock,
                &host_cipher,
                &[],
                true,
                true,
                true,
                Some(RelayConfig { relay_addr, token, is_host: true }),
                Duration::from_secs(3),
            )
            .map(|(s, ch)| (s, ch, host_cipher))
        });

        let (viewer_sock, ch_v) = establish_udp_peer(
            viewer_sock,
            &viewer_cipher,
            &[],
            false,
            true,
            true,
            Some(RelayConfig { relay_addr, token, is_host: false }),
            Duration::from_secs(3),
        )
        .unwrap();
        let (host_sock, ch_h, host_cipher) = t.join().unwrap().unwrap();

        assert_eq!(ch_v.link_type, LinkType::Relay);
        assert_eq!(ch_h.link_type, LinkType::Relay);

        let fake_frame: Vec<u8> = (0..3200).map(|i| (i % 233) as u8).collect();
        send_video_frame_udp(&host_sock, &ch_h, &host_cipher, 1, true, 1280, 720, &fake_frame).unwrap();

        viewer_sock.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut reasm = VideoReassembler::new();
        let mut buf = [0u8; 2048];
        let mut completed = None;
        for _ in 0..12 {
            if let Ok((n, _)) = viewer_sock.recv_from(&mut buf) {
                if let Some((_, plain)) = viewer_cipher.decrypt_packet(&buf[..n]) {
                    if let Some((hdr, chunk)) = VideoFragmentHeader::parse(&plain) {
                        let (frame, _) = reasm.push_fragment(hdr, chunk);
                        if frame.is_some() {
                            completed = frame;
                            break;
                        }
                    }
                }
            }
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = relay_thread.join();

        let f = completed.expect("Should reassemble complete frame over UDP Relay");
        assert_eq!(f.data, fake_frame);
    }
}

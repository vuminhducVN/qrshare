use super::crypto::SessionCipher;
use super::protocol::{VideoFragmentHeader, VIDEO_FRAG_CHUNK};
use super::upnp::is_private_or_cgnat;
use anyhow::{anyhow, Result};
use rand::rngs::OsRng;
use rand::RngCore;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

#[cfg(windows)]
#[link(name = "ws2_32")]
extern "system" {
    fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
}

/// Expands OS UDP send/receive kernel buffers from Windows' tiny 64 KB default to 4 MB
/// so 4K & 60 FPS H.264 keyframes NEVER overflow the socket buffer and drop packets.
pub fn tune_udp_socket(socket: &UdpSocket) {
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

#[derive(Debug, Clone)]
pub struct PeerChannel {
    pub peer_addr: SocketAddr,
    pub link_type: LinkType,
    pub relay_prefix: Option<[u8; RELAY_HEADER_LEN]>,
}

impl PeerChannel {
    pub fn direct(peer_addr: SocketAddr) -> Self {
        let link_type = classify_link(peer_addr);
        Self {
            peer_addr,
            link_type,
            relay_prefix: None,
        }
    }

    pub fn relay(relay_addr: SocketAddr, token: [u8; 8], is_host: bool) -> Self {
        Self {
            peer_addr: relay_addr,
            link_type: LinkType::Relay,
            relay_prefix: Some(build_relay_prefix(token, is_host)),
        }
    }

    pub fn send(&self, socket: &UdpSocket, wire: &[u8]) -> std::io::Result<usize> {
        if let Some(prefix) = self.relay_prefix {
            let total = RELAY_HEADER_LEN + wire.len();
            if total <= 2048 {
                let mut stack_buf = [0u8; 2048];
                stack_buf[..RELAY_HEADER_LEN].copy_from_slice(&prefix);
                stack_buf[RELAY_HEADER_LEN..total].copy_from_slice(wire);
                return socket.send_to(&stack_buf[..total], self.peer_addr);
            }
            let mut heap_buf = Vec::with_capacity(total);
            heap_buf.extend_from_slice(&prefix);
            heap_buf.extend_from_slice(wire);
            socket.send_to(&heap_buf, self.peer_addr)
        } else {
            socket.send_to(wire, self.peer_addr)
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
    let old_timeout = primary_socket.read_timeout().ok().flatten();
    let _ = primary_socket.set_read_timeout(Some(Duration::from_millis(25)));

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

        if let Ok((n, src)) = primary_socket.recv_from(&mut recv_buf) {
            if let Some(ch) = check_accepted_packet(&recv_buf[..n], src, cipher, &relay_channel, &primary_socket, &punch_pkt) {
                let _ = primary_socket.set_read_timeout(old_timeout);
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
                            let _ = primary_socket.set_read_timeout(old_timeout);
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
                        let _ = winning_sock.set_read_timeout(old_timeout);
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

            let _ = primary_socket.set_read_timeout(Some(Duration::from_millis(8)));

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
                    match primary_socket.recv_from(&mut recv_buf) {
                        Ok((n, src)) => {
                            if let Some(ch) = check_accepted_packet(&recv_buf[..n], src, cipher, &relay_channel, &primary_socket, &punch_pkt) {
                                let _ = primary_socket.set_read_timeout(old_timeout);
                                tune_udp_socket(&primary_socket);
                                return Ok((primary_socket, ch));
                            }
                        }
                        Err(_) => break,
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
            if let Ok((n, src)) = primary_socket.recv_from(&mut recv_buf) {
                if let Some(ch) = check_accepted_packet(&recv_buf[..n], src, cipher, &relay_channel, &primary_socket, &punch_pkt) {
                    let _ = primary_socket.set_read_timeout(old_timeout);
                    tune_udp_socket(&primary_socket);
                    return Ok((primary_socket, ch));
                }
            }
        }
    }

    let _ = primary_socket.set_read_timeout(old_timeout);

    Err(anyhow!(
        "Không thể đục NAT P2P UDP (cả 2 đầu đều bị Symmetric NAT/CGNAT chặn cứng). Hãy thử lại hoặc cấu hình Server Signaling/Relay riêng trong Cài đặt."
    ))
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
        Some(ref rc) if src == rc.peer_addr => rc.clone(),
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
    if h264_annex_b.is_empty() {
        return Ok(0);
    }
    let frag_count = ((h264_annex_b.len() + VIDEO_FRAG_CHUNK - 1) / VIDEO_FRAG_CHUNK).max(1);
    if frag_count > u16::MAX as usize {
        return Err(anyhow!("Frame quá lớn"));
    }

    let mut total_wire_bytes = 0usize;
    let flags = if is_keyframe {
        super::protocol::VIDEO_FLAG_KEYFRAME
    } else {
        0
    };

    let mut plain = Vec::with_capacity(VideoFragmentHeader::SIZE + VIDEO_FRAG_CHUNK);
    for idx in 0..frag_count {
        let start = idx * VIDEO_FRAG_CHUNK;
        let end = (start + VIDEO_FRAG_CHUNK).min(h264_annex_b.len());
        plain.clear();
        let hdr = VideoFragmentHeader {
            frame_id,
            flags,
            frag_idx: idx as u16,
            frag_count: frag_count as u16,
            width,
            height,
        };
        hdr.write_into(&mut plain);
        plain.extend_from_slice(&h264_annex_b[start..end]);

        let wire = cipher.encrypt_packet(&plain)?;
        peer.send(socket, &wire)?;
        total_wire_bytes += wire.len();

        if frag_count > 12 && (idx + 1) % 10 == 0 && idx + 1 < frag_count {
            let pace_end = Instant::now() + Duration::from_micros(120);
            while Instant::now() < pace_end {
                std::hint::spin_loop();
            }
        }
    }

    Ok(total_wire_bytes)
}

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
    frag_count: u16,
    received_count: u16,
    frags: Vec<Option<Vec<u8>>>,
    first_seen: Instant,
}

pub struct VideoReassembler {
    partials: HashMap<u32, PartialFrame>,
    last_completed_frame: u32,
    needs_keyframe: bool,
    last_kf_req: Instant,
}

impl VideoReassembler {
    pub fn new() -> Self {
        Self {
            partials: HashMap::new(),
            last_completed_frame: 0,
            needs_keyframe: true,
            last_kf_req: Instant::now() - Duration::from_secs(5),
        }
    }

    pub fn push_fragment(
        &mut self,
        hdr: VideoFragmentHeader,
        chunk: &[u8],
    ) -> (Option<CompletedVideoFrame>, bool) {
        if hdr.frag_count == 0 || hdr.frag_idx >= hdr.frag_count {
            return (None, false);
        }
        if hdr.frame_id <= self.last_completed_frame && self.last_completed_frame != 0 {
            return (None, false);
        }

        let is_kf = (hdr.flags & super::protocol::VIDEO_FLAG_KEYFRAME) != 0;

        if self.needs_keyframe && !is_kf {
            let ask_kf = self.last_kf_req.elapsed() >= Duration::from_millis(250);
            if ask_kf {
                self.last_kf_req = Instant::now();
            }
            return (None, ask_kf);
        }

        let entry = self.partials.entry(hdr.frame_id).or_insert_with(|| PartialFrame {
            width: hdr.width,
            height: hdr.height,
            frag_count: hdr.frag_count,
            received_count: 0,
            frags: vec![None; hdr.frag_count as usize],
            first_seen: Instant::now(),
        });

        let slot = &mut entry.frags[hdr.frag_idx as usize];
        if slot.is_none() {
            *slot = Some(chunk.to_vec());
            entry.received_count += 1;
        }

        let done = entry.received_count == entry.frag_count;
        if !done {
            let mut lost_frame = false;
            self.partials.retain(|&fid, pf| {
                if fid < hdr.frame_id && pf.first_seen.elapsed() > Duration::from_millis(95) {
                    lost_frame = true;
                    return false;
                }
                true
            });
            if lost_frame {
                self.needs_keyframe = true;
                let ask_kf = self.last_kf_req.elapsed() >= Duration::from_millis(180);
                if ask_kf {
                    self.last_kf_req = Instant::now();
                }
                return (None, ask_kf);
            }
            return (None, false);
        }

        let pf = self.partials.remove(&hdr.frame_id).unwrap();
        let mut assembled = Vec::with_capacity(pf.frag_count as usize * VIDEO_FRAG_CHUNK);
        for f in pf.frags.into_iter().flatten() {
            assembled.extend_from_slice(&f);
        }

        let skipped = self.last_completed_frame != 0 && hdr.frame_id > self.last_completed_frame + 1;
        self.partials.retain(|&fid, _| fid > hdr.frame_id);

        if skipped && !is_kf {
            self.needs_keyframe = true;
            let ask_kf = self.last_kf_req.elapsed() >= Duration::from_millis(180);
            if ask_kf {
                self.last_kf_req = Instant::now();
            }
            return (None, ask_kf);
        }

        if is_kf {
            self.needs_keyframe = false;
        }
        self.last_completed_frame = hdr.frame_id;

        (
            Some(CompletedVideoFrame {
                frame_id: hdr.frame_id,
                is_keyframe: is_kf,
                width: pf.width,
                height: pf.height,
                data: assembled,
            }),
            false,
        )
    }

    pub fn last_frame_id(&self) -> u32 {
        self.last_completed_frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(ch_v.peer_addr, host_addr);
        assert_eq!(ch_h.peer_addr, viewer_addr);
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

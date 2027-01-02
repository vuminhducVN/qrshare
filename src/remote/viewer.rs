use super::color::nv12_to_color_image;
use super::crypto::{b64_decode, b64_encode, random_id9, EphemeralKeypair, SessionCipher};
use super::h264::H264Decoder;
use super::input;
use super::protocol::*;
use super::reliable::{parse_ack, push_clipboard, ClipAssembler, InOrder, ReliableTx};
use super::signaling::{
    derive_relay_token, now_unix_sec, publish_wan_offer, send_lan_offer, wait_for_wan_answer, ConnectionOffer,
    OfferReply, SignalingConfig,
};
use super::stun::{discover_lan_ipv4, drop_local_endpoints};
use super::transport::{establish_udp_peer, recv_wait, LinkType, PeerChannel, RelayConfig, VideoReassembler};
use super::upnp::look_outside;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub struct DecodedRgbaFrame {
    pub width: usize,
    pub height: usize,
    pub image: eframe::egui::ColorImage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerState {
    Connecting,
    Connected,
    Disconnected,
    Error,
}

/// Why there is no picture (any more).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Trouble {
    #[default]
    None,
    WrongPassword,
    LockedOut,
    NotFound,
    NoInternet,
    /// Both sides are behind networks that do not allow a direct connection.
    Blocked,
    /// The line went dead; worth reconnecting.
    Lost,
    HostEnded,
    Other,
}

#[derive(Debug, Clone)]
pub struct ViewerTelemetry {
    pub state: ViewerState,
    pub trouble: Trouble,
    pub host_name: String,
    pub encoder_name: String,
    pub link_label: String,
    pub fps: u32,
    pub ping_ms: u32,
    pub kbps: u32,
    pub monitors: Vec<MonitorInfo>,
    pub active_monitor: i32,
    pub status_message: String,
    /// CURSOR_*, see protocol.rs.
    pub cursor: u8,
    /// The other PC shows its lock screen or a UAC prompt.
    pub host_blocked: bool,
    /// The window in front over there only listens to administrators.
    pub host_needs_admin: bool,
    /// Nothing heard for a moment (weak network), the session may still recover.
    pub silent_ms: u32,
}

impl Default for ViewerTelemetry {
    fn default() -> Self {
        Self {
            state: ViewerState::Connecting,
            trouble: Trouble::None,
            host_name: String::new(),
            encoder_name: String::new(),
            link_label: String::new(),
            fps: 0,
            ping_ms: 0,
            kbps: 0,
            monitors: Vec::new(),
            active_monitor: 0,
            status_message: String::new(),
            cursor: CURSOR_IN_VIDEO,
            host_blocked: false,
            host_needs_admin: false,
            silent_ms: 0,
        }
    }
}

struct Wire {
    sock: UdpSocket,
    peer: PeerChannel,
    cipher: Arc<SessionCipher>,
}

impl Wire {
    fn send(&self, plain: &[u8]) {
        if let Ok(w) = self.cipher.encrypt_packet(plain) {
            let _ = self.peer.send(&self.sock, &w);
        }
    }
}

type Quality = (i8, u16, u8, u16);

/// Parts used by the UI, the worker and the clipboard thread.
struct Shared {
    stop: AtomicBool,
    sharpen: AtomicBool,
    clip_sync: AtomicBool,
    telemetry: Mutex<ViewerTelemetry>,
    frame: Mutex<Option<DecodedRgbaFrame>>,
    wire: Arc<Mutex<Option<Wire>>>,
    tx: Arc<ReliableTx>,
    clip: Mutex<input::ClipWatch>,
    /// Requested monitor/quality and when it was asked for; repeated a few times against loss.
    config: Mutex<Option<(Quality, Instant)>>,
    surrogate: AtomicU16,
    host_caps: AtomicU32,
    same_network: AtomicBool,
}

impl Shared {
    fn send(&self, plain: &[u8]) {
        if let Ok(g) = self.wire.lock() {
            if let Some(w) = g.as_ref() {
                w.send(plain);
            }
        }
    }

    fn send_quality(&self, (monitor, width, fps, kbps): Quality) {
        let (width, fps, kbps) = match width {
            0 => auto_quality(self.same_network.load(Ordering::Relaxed), widest_screen()),
            _ => (width, fps, kbps),
        };
        self.send(&build_set_config(monitor, width, fps, kbps));
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
pub struct ViewerSession {
    sh: Arc<Shared>,
}

impl ViewerSession {
    pub fn connect(
        target_id9: String,
        target_password: String,
        custom_server_url: String,
        initial_config: Option<Quality>,
        sharpen_enabled: bool,
        en: bool,
        repaint_ctx: eframe::egui::Context,
    ) -> Self {
        let wire: Arc<Mutex<Option<Wire>>> = Arc::new(Mutex::new(None));
        let wire_tx = Arc::clone(&wire);
        let sh = Arc::new(Shared {
            stop: AtomicBool::new(false),
            sharpen: AtomicBool::new(sharpen_enabled),
            clip_sync: AtomicBool::new(true),
            telemetry: Mutex::new(ViewerTelemetry::default()),
            frame: Mutex::new(None),
            wire,
            tx: ReliableTx::start(Box::new(move |plain| {
                if let Ok(g) = wire_tx.lock() {
                    if let Some(w) = g.as_ref() {
                        w.send(plain);
                    }
                }
            })),
            clip: Mutex::new(input::ClipWatch::new(true)),
            config: Mutex::new(initial_config.map(|c| (c, Instant::now()))),
            surrogate: AtomicU16::new(0),
            host_caps: AtomicU32::new(0),
            same_network: AtomicBool::new(false),
        });
        let sh_w = Arc::clone(&sh);
        let _ = thread::Builder::new().name("qrshare-viewer".into()).spawn(move || {
            let w = Worker { sh: Arc::clone(&sh_w), en, ctx: repaint_ctx };
            w.run(target_id9, target_password, SignalingConfig { custom_server_url });
            *sh_w.wire.lock().unwrap() = None;
        });
        Self { sh }
    }

    pub fn set_sharpen(&self, on: bool) {
        self.sh.sharpen.store(on, Ordering::Relaxed);
    }

    pub fn set_clip_sync(&self, on: bool) {
        self.sh.clip_sync.store(on, Ordering::Relaxed);
    }

    pub fn telemetry(&self) -> ViewerTelemetry {
        self.sh.telemetry.lock().map(|t| t.clone()).unwrap_or_default()
    }

    pub fn take_latest_frame(&self) -> Option<DecodedRgbaFrame> {
        self.sh.frame.lock().ok().and_then(|mut g| g.take())
    }

    pub fn send_mouse_move(&self, x: u16, y: u16) {
        self.sh.send(&build_mouse_move(x, y));
    }

    pub fn send_mouse_button(&self, button: u8, down: bool, x: u16, y: u16) {
        self.sh.tx.push(|s| build_mouse_button(s, button, down, x, y));
    }

    pub fn send_mouse_wheel(&self, dx: i16, dy: i16) {
        self.sh.tx.push(|s| build_mouse_wheel(s, dx, dy));
    }

    pub fn send_key_event(&self, vk: u16, scan: u16, is_up: bool, is_extended: bool) {
        self.sh.tx.push(|s| build_key_event(s, vk, scan, is_up, is_extended));
    }

    /// One UTF-16 unit from an input method; emoji arrive as two halves.
    pub fn send_utf16_unit(&self, unit: u16) {
        let high = self.sh.surrogate.swap(0, Ordering::Relaxed);
        if (0xD800..0xDC00).contains(&unit) {
            self.sh.surrogate.store(unit, Ordering::Relaxed);
            return;
        }
        let units = [high, unit];
        let text = String::from_utf16_lossy(if high != 0 { &units } else { &units[1..] });
        self.sh.tx.push(|s| build_text_input(s, &text));
    }

    pub fn send_config(&self, monitor_idx: i8, max_width: u16, fps: u8, bitrate_kbps: u16) {
        let q = (monitor_idx, max_width, fps, bitrate_kbps);
        if let Ok(mut c) = self.sh.config.lock() {
            *c = Some((q, Instant::now()));
        }
        for _ in 0..2 {
            self.sh.send_quality(q);
        }
    }

    pub fn send_special_action(&self, action: u8) {
        self.sh.tx.push(|s| build_special_action(s, action));
    }

    pub fn request_keyframe(&self) {
        self.sh.send(&build_request_keyframe(0));
    }

    pub fn disconnect(&self) {
        if !self.sh.stop.swap(true, Ordering::SeqCst) {
            for _ in 0..3 {
                self.sh.send(&[OP_DISCONNECT]);
            }
        }
    }
}

struct Worker {
    sh: Arc<Shared>,
    en: bool,
    ctx: eframe::egui::Context,
}

impl Worker {
    fn tr(&self, vi: &'static str, en: &'static str) -> &'static str {
        if self.en { en } else { vi }
    }

    fn status(&self, state: ViewerState, trouble: Trouble, msg: &str) {
        #[cfg(feature = "devtest")]
        crate::ui_script::log(&format!("viewer: {:?} {}", state, msg));
        if let Ok(mut t) = self.sh.telemetry.lock() {
            t.state = state;
            t.trouble = trouble;
            t.status_message = msg.to_string();
        }
        self.ctx.request_repaint();
    }

    fn busy(&self, vi: &'static str, en: &'static str) {
        self.status(ViewerState::Connecting, Trouble::None, self.tr(vi, en));
    }

    fn fail(&self, trouble: Trouble, vi: &'static str, en: &'static str) {
        self.status(ViewerState::Error, trouble, self.tr(vi, en));
    }

    fn run(&self, target_id9: String, password: String, sig_cfg: SignalingConfig) {
        let Ok(udp_sock) = UdpSocket::bind("0.0.0.0:0") else {
            return self.fail(Trouble::Other, "Windows không cho mở kết nối mạng.", "Windows refused to open a network socket.");
        };
        let local_port = udp_sock.local_addr().map(|a| a.port()).unwrap_or(0);
        self.busy("Đang tìm máy kia trong mạng...", "Looking for the other PC on this network...");

        let lan_addrs = discover_lan_ipv4(local_port);
        let mut my_endpoints: Vec<String> = lan_addrs.iter().map(|a| a.to_string()).collect();
        my_endpoints.push(format!("127.0.0.1:{}", local_port));

        let viewer_kp = EphemeralKeypair::generate();
        let session_id = format!("s{}_{}", now_unix_sec(), random_id9());
        let mut offer = ConnectionOffer {
            session_id: session_id.clone(),
            viewer_name: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "QRShare-Viewer".to_string()),
            viewer_pub_b64: b64_encode(&viewer_kp.public),
            viewer_endpoints: my_endpoints.clone(),
            viewer_symmetric_nat: false,
            timestamp_sec: now_unix_sec(),
        };

        let mut reply = send_lan_offer(&target_id9, &password, &offer);
        let mut my_symmetric_nat = false;

        if matches!(reply, OfferReply::Nothing) && !self.sh.stopped() {
            self.busy("Không cùng mạng, đang tìm qua Internet...", "Not on this network, trying over the Internet...");
            let lan_ip = lan_addrs.first().and_then(|a| if let IpAddr::V4(v4) = a.ip() { Some(v4) } else { None });
            let (upnp, nat) = look_outside(&udp_sock, lan_ip);
            if let Some(u) = upnp.filter(|u| u.is_public) {
                add_front(&mut my_endpoints, format!("{}:{}", u.external_ip, u.external_port));
            }
            if let Some(probe) = nat {
                my_symmetric_nat = probe.is_symmetric_nat;
                add_front(&mut my_endpoints, format!("{}:{}", probe.public_endpoint.ip(), local_port));
                add_front(&mut my_endpoints, probe.public_endpoint.to_string());
            }
            drop_local_endpoints(&mut my_endpoints);
            offer.viewer_endpoints = my_endpoints;
            offer.viewer_symmetric_nat = my_symmetric_nat;
            offer.timestamp_sec = now_unix_sec();

            let since = now_unix_sec().saturating_sub(2);
            match publish_wan_offer(&sig_cfg, &target_id9, &password, &offer) {
                Ok(blob) => {
                    self.busy("Đang chờ máy kia trả lời...", "Waiting for the other PC to answer...");
                    reply = wait_for_wan_answer(
                        &sig_cfg,
                        &target_id9,
                        &password,
                        &session_id,
                        &blob,
                        since,
                        &self.sh.stop,
                        Duration::from_secs(15),
                    );
                }
                Err(_) => {
                    // No Internet: the other PC may just have been too busy to answer the first time.
                    reply = send_lan_offer(&target_id9, &password, &offer);
                    if matches!(reply, OfferReply::Nothing) {
                        return self.fail(
                            Trouble::NoInternet,
                            "Không thấy máy kia trong mạng này, và máy bạn chưa vào được Internet để tìm tiếp.",
                            "The other PC is not on this network, and this PC cannot reach the Internet to look further.",
                        );
                    }
                }
            }
        }
        if self.sh.stopped() {
            return;
        }

        let answer = match reply {
            OfferReply::Answer(a) if a.accepted => a,
            OfferReply::Answer(_) => {
                return self.fail(Trouble::Other, "Máy kia từ chối kết nối.", "The other PC rejected the connection.")
            }
            OfferReply::WrongPassword => {
                return self.fail(
                    Trouble::WrongPassword,
                    "Sai mật khẩu. Xem lại mật khẩu đang hiện trên máy kia.",
                    "Wrong password. Check the password shown on the other PC.",
                )
            }
            OfferReply::LockedOut => {
                return self.fail(
                    Trouble::LockedOut,
                    "Nhập sai mật khẩu nhiều lần. Chờ 1 phút rồi thử lại.",
                    "Too many wrong passwords. Wait a minute, then try again.",
                )
            }
            OfferReply::Nothing => {
                return self.fail(
                    Trouble::NotFound,
                    "Không tìm thấy máy có ID này. Trên máy kia, mở QR Share, vào tab Điều khiển và bật công tắc.",
                    "No PC with this ID was found. On the other PC, open QR Share, go to Remote and turn the switch on.",
                )
            }
        };
        let Some(host_pub) = b64_decode(&answer.host_pub_b64).and_then(|v| <[u8; 32]>::try_from(v).ok()) else {
            return self.fail(Trouble::Other, "Máy kia trả lời sai định dạng.", "The other PC sent an invalid answer.");
        };

        let cipher = Arc::new(viewer_kp.derive_session_cipher(&host_pub, session_id.as_bytes(), false));
        let candidates: Vec<SocketAddr> = answer.host_endpoints.iter().filter_map(|s| s.parse().ok()).collect();
        let relay_ep = answer.relay_endpoint.clone().or_else(|| sig_cfg.relay_udp_endpoint());
        let relay_cfg = relay_ep.as_deref().and_then(|ep| {
            let relay_addr = ep.to_socket_addrs().ok()?.find(|a| a.is_ipv4())?;
            Some(RelayConfig { relay_addr, token: derive_relay_token(&session_id), is_host: false })
        });

        self.busy("Đã thấy máy kia, đang nối...", "Found the other PC, connecting...");
        let link = establish_udp_peer(
            udp_sock,
            &cipher,
            &candidates,
            false,
            my_symmetric_nat,
            answer.host_symmetric_nat,
            relay_cfg,
            Duration::from_secs(16),
        );
        let Ok((sock, peer)) = link else {
            return self.fail(
                Trouble::Blocked,
                "Hai máy thấy nhau nhưng mạng chặn kết nối thẳng (hay gặp khi cả hai dùng 4G). Đổi một máy sang Wi-Fi rồi thử lại.",
                "Both PCs see each other but the network blocks a direct connection (common when both use mobile data). Move one to Wi-Fi and retry.",
            );
        };
        if self.sh.stopped() {
            return;
        }
        let Ok(tx_sock) = sock.try_clone() else {
            return self.fail(Trouble::Other, "Windows không cho mở kết nối mạng.", "Windows refused to open a network socket.");
        };
        self.sh.same_network.store(peer.link_type == LinkType::DirectLan, Ordering::Relaxed);
        let link_str = if self.en { peer.link_type.label_en() } else { peer.link_type.label() };
        *self.sh.wire.lock().unwrap() = Some(Wire { sock: tx_sock, peer: peer.clone(), cipher: Arc::clone(&cipher) });
        if let Ok(mut t) = self.sh.telemetry.lock() {
            t.state = ViewerState::Connected;
            t.host_name = answer.host_name.clone();
            t.link_label = link_str.to_string();
            t.status_message = self.tr("Đang tải hình...", "Loading picture...").to_string();
        }
        self.ctx.request_repaint();

        let sh_c = Arc::clone(&self.sh);
        let _ = thread::Builder::new().name("qrshare-viewer-clip".into()).spawn(move || clipboard_loop(&sh_c));
        self.stream(&sock, &peer, &cipher);
        self.sh.stop.store(true, Ordering::SeqCst);
    }

    fn stream(&self, sock: &UdpSocket, peer: &PeerChannel, cipher: &SessionCipher) {
        let sh = &self.sh;
        let long_ago = Instant::now() - Duration::from_secs(10);
        let mut buf = [0u8; 4096];
        let mut video = VideoReassembler::new();
        let mut order = InOrder::new(Duration::from_millis(1500));
        let mut clip_in = ClipAssembler::default();
        let mut decoder: Option<(H264Decoder, usize, usize)> = None;
        let mut decode_errors = 0u32;

        if let Ok(mut c) = sh.config.lock() {
            *c = c.map(|(q, _)| (q, Instant::now())); // the clock starts now that we are connected
        }
        let clock = Instant::now();
        let mut last_ping_sent = long_ago;
        let mut last_hello = long_ago;
        let mut last_config = long_ago;
        let mut last_recv_at = Instant::now();
        let mut stats_start = Instant::now();
        let (mut frames, mut bytes) = (0u32, 0usize);
        let mut ping_ms = 0u32;
        let mut host_caps = 0u32;
        let mut told_caps = u8::MAX;
        #[cfg_attr(not(feature = "devtest"), allow(unused_variables, unused_assignments))]
        let mut kf_asked = 0u32;

        while !sh.stopped() {
            if last_ping_sent.elapsed() >= Duration::from_millis(if ping_ms == 0 { 200 } else { 1000 }) {
                last_ping_sent = Instant::now();
                sh.send(&build_ping_or_pong(OP_PING, clock.elapsed().as_micros() as u64));
            }

            // Tell the host what we can do; repeated because a single packet may get lost.
            let clip = if sh.clip_sync.load(Ordering::Relaxed) { VIEWER_CAP_CLIP } else { 0 };
            let caps = VIEWER_CAP_RELIABLE | VIEWER_CAP_CURSOR | clip;
            let hello_every = Duration::from_millis(if host_caps == 0 { 150 } else { 2000 });
            if caps != told_caps || last_hello.elapsed() >= hello_every {
                told_caps = caps;
                last_hello = Instant::now();
                sh.send(&[OP_VIEWER_CAPS, caps]);
            }

            // Repeated against loss. Version 2.0 hosts restart their encoder on every copy, so for
            // them it stops with the first picture.
            if last_config.elapsed() >= Duration::from_millis(200) && (host_caps != 0 || video.last_frame_id() == 0) {
                last_config = Instant::now();
                let want = *sh.config.lock().unwrap();
                if let Some((q, _)) = want.filter(|(_, at)| at.elapsed() < Duration::from_millis(1500)) {
                    sh.send_quality(q);
                }
            }

            let silent = last_recv_at.elapsed();
            if silent > Duration::from_secs(12) {
                self.status(
                    ViewerState::Disconnected,
                    Trouble::Lost,
                    self.tr("Mất kết nối với máy kia.", "Lost the connection to the other PC."),
                );
                break;
            }

            if stats_start.elapsed() >= Duration::from_secs(1) {
                let secs = stats_start.elapsed().as_secs_f64();
                if let Ok(mut t) = sh.telemetry.lock() {
                    t.fps = (frames as f64 / secs).round() as u32;
                    t.kbps = (bytes as f64 * 8.0 / 1000.0 / secs).round() as u32;
                    t.ping_ms = ping_ms;
                    t.silent_ms = silent.as_millis() as u32;
                    #[cfg(feature = "devtest")]
                    crate::ui_script::log(&format!("stats {}x{} {} fps {} kbps ping {}", decoder.as_ref().map_or(0, |d| d.1), decoder.as_ref().map_or(0, |d| d.2), t.fps, t.kbps, t.ping_ms));
                    #[cfg(feature = "devtest")]
                    crate::ui_script::log(&format!("keyframes asked {}", kf_asked));
                }
                (frames, bytes) = (0, 0);
                stats_start = Instant::now();
                self.ctx.request_repaint();
            }

            for nack in video.take_nacks() {
                sh.send(&nack);
            }
            let mut ask_kf = video.poll_stuck();

            if let Some((n, src)) = recv_wait(sock, &mut buf, Duration::from_millis(5)) {
                let Some((wire_seq, plain)) = cipher.decrypt_packet(&buf[..n]).filter(|(_, p)| !p.is_empty()) else { continue };
                peer.heard_from(src, wire_seq, Duration::from_millis(250));
                last_recv_at = Instant::now();
                bytes += n;
                match plain[0] {
                    OP_VIDEO_FRAG => {
                        let Some((hdr, chunk)) = VideoFragmentHeader::parse(&plain) else { continue };
                        let (mut ready, ask) = video.push_fragment(hdr, chunk);
                        ask_kf |= ask;
                        while let Some(f) = ready {
                            let (fw, fh) = (f.width as usize, f.height as usize);
                            if decoder.as_ref().is_none_or(|(_, w, h)| (*w, *h) != (fw, fh)) {
                                decoder = H264Decoder::new(fw as u32, fh as u32).ok().map(|d| (d, fw, fh));
                            }
                            ready = video.pop_ready();
                            // Several frames at once: every one must be decoded, only the last is shown.
                            let show = ready.is_none();
                            let Some((dec, ..)) = decoder.as_mut() else { continue };
                            match dec.decode(&f.data, fw, fh) {
                                Ok(Some(nv12)) => {
                                    decode_errors = 0;
                                    frames += 1;
                                    if show {
                                        let image = nv12_to_color_image(
                                            &nv12.data,
                                            nv12.stride,
                                            nv12.uv_offset_rows,
                                            nv12.width,
                                            nv12.height,
                                            sh.sharpen.load(Ordering::Relaxed),
                                        );
                                        if let Ok(mut g) = sh.frame.lock() {
                                            *g = Some(DecodedRgbaFrame { width: nv12.width, height: nv12.height, image });
                                        }
                                        self.ctx.request_repaint();
                                    }
                                }
                                Ok(None) => {}
                                Err(_) => {
                                    decode_errors += 1;
                                    decoder = None;
                                    ask_kf = true;
                                    if decode_errors > 20 {
                                        self.status(
                                            ViewerState::Disconnected,
                                            Trouble::Other,
                                            self.tr("Windows trên máy này không giải mã được hình (thiếu Media Feature Pack?).", "Windows on this PC cannot decode the video (Media Feature Pack missing?)."),
                                        );
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    OP_SERVER_INFO => {
                        if let Ok(info) = serde_json::from_slice::<ServerInfoMsg>(&plain[1..]) {
                            host_caps = info.caps;
                            sh.host_caps.store(host_caps, Ordering::Relaxed);
                            sh.tx.set_acked(host_caps & HOST_CAP_ACK != 0);
                            video.set_retransmit(host_caps & HOST_CAP_NACK != 0);
                            if let Ok(mut t) = sh.telemetry.lock() {
                                t.host_name = info.host_name;
                                t.encoder_name = info.encoder_name;
                                t.active_monitor = info.active_monitor;
                                t.monitors = info.monitors;
                                t.host_blocked = info.blocked;
                                t.host_needs_admin = info.needs_admin;
                            }
                        }
                    }
                    OP_CURSOR if plain.len() >= 2 => {
                        if let Ok(mut t) = sh.telemetry.lock() {
                            if t.cursor != plain[1] {
                                t.cursor = plain[1];
                                self.ctx.request_repaint();
                            }
                        }
                    }
                    OP_PONG if plain.len() >= 9 => {
                        let sent = u64::from_le_bytes(plain[1..9].try_into().unwrap());
                        let now = clock.elapsed().as_micros() as u64;
                        if now >= sent {
                            ping_ms = (((now - sent) as f64) / 1000.0).round().max(1.0) as u32;
                            sh.tx.set_rtt(ping_ms);
                            video.set_rtt_ms(ping_ms);
                        }
                    }
                    OP_ACK => {
                        if let Some((next, seq)) = parse_ack(&plain) {
                            sh.tx.on_ack(next, seq);
                        }
                    }
                    OP_CLIP_CHUNK => {
                        if let Some(ack) = order.push(&plain) {
                            sh.send(&ack);
                        }
                        while let Some(m) = order.pop() {
                            if let (Some(text), Ok(mut c)) = (clip_in.push(&m), sh.clip.lock()) {
                                c.put(&text);
                            }
                        }
                    }
                    OP_CLIPBOARD_HOST if plain.len() > 1 => {
                        if let (Ok(txt), Ok(mut c)) = (std::str::from_utf8(&plain[1..]), sh.clip.lock()) {
                            c.put(txt);
                        }
                    }
                    OP_DISCONNECT => {
                        self.status(
                            ViewerState::Disconnected,
                            Trouble::HostEnded,
                            self.tr("Máy kia đã ngắt kết nối.", "The other PC ended the session."),
                        );
                        break;
                    }
                    _ => {}
                }
            }
            if ask_kf {
                kf_asked = kf_asked.wrapping_add(1);
                sh.send(&build_request_keyframe(video.last_frame_id()));
            }
        }
    }
}

fn widest_screen() -> u16 {
    super::capture::enumerate_monitors().iter().map(|m| m.width.max(m.height)).max().unwrap_or(1920).clamp(0, 7680) as u16
}

fn add_front(list: &mut Vec<String>, ep: String) {
    if !list.contains(&ep) {
        list.insert(0, ep);
    }
}

fn clipboard_loop(sh: &Shared) {
    let mut xfer = 0u16;
    // Give the host a moment to say what it supports.
    for _ in 0..10 {
        if sh.host_caps.load(Ordering::Relaxed) == 0 {
            thread::sleep(Duration::from_millis(100));
        }
    }
    while !sh.stopped() {
        thread::sleep(Duration::from_millis(150));
        if !sh.clip_sync.load(Ordering::Relaxed) {
            continue;
        }
        let new = sh.clip.lock().ok().and_then(|mut c| c.poll());
        let Some(text) = new else { continue };
        if sh.host_caps.load(Ordering::Relaxed) & HOST_CAP_CLIP != 0 {
            xfer = xfer.wrapping_add(1);
            push_clipboard(&sh.tx, xfer, &text);
        } else if text.len() <= 1200 {
            sh.send(&build_text_msg(OP_CLIPBOARD_CLIENT, &text)); // version 2.0 host
        }
    }
}

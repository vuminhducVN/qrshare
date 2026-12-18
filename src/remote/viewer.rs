use super::color::nv12_to_color_image;
use super::crypto::{b64_decode, b64_encode, random_id9, EphemeralKeypair, SessionCipher};
use super::h264::H264Decoder;
use super::input;
use super::protocol::*;
use super::signaling::{
    derive_relay_token, now_unix_sec, publish_wan_offer, send_lan_offer, wait_for_wan_answer,
    ConnectionOffer, SignalingConfig,
};
use super::stun::{discover_lan_ipv4, probe_public_nat};
use super::transport::{establish_udp_peer, PeerChannel, RelayConfig, VideoReassembler};
use super::upnp::try_upnp_map_udp;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub struct DecodedRgbaFrame {
    #[allow(dead_code)]
    pub frame_id: u32,
    pub width: usize,
    pub height: usize,
    pub image: eframe::egui::ColorImage,
}

#[derive(Debug, Clone)]
pub struct ViewerTelemetry {
    pub state: ViewerState,
    pub host_name: String,
    pub encoder_name: String,
    pub link_label: String,
    pub fps: u32,
    pub ping_ms: u32,
    pub kbps: u32,
    pub monitors: Vec<MonitorInfo>,
    pub active_monitor: i32,
    pub status_message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerState {
    Connecting,
    Connected,
    Disconnected,
    Error,
}

impl Default for ViewerTelemetry {
    fn default() -> Self {
        Self {
            state: ViewerState::Connecting,
            host_name: String::new(),
            encoder_name: String::new(),
            link_label: String::new(),
            fps: 0,
            ping_ms: 0,
            kbps: 0,
            monitors: Vec::new(),
            active_monitor: 0,
            status_message: String::new(),
        }
    }
}

struct ActiveSender {
    sock: UdpSocket,
    peer: PeerChannel,
    cipher: Arc<SessionCipher>,
}

pub struct ViewerSession {
    #[allow(dead_code)]
    pub target_id9: String,
    stop: Arc<AtomicBool>,
    sharpen: Arc<AtomicBool>,
    telemetry: Arc<Mutex<ViewerTelemetry>>,
    latest_frame: Arc<Mutex<Option<DecodedRgbaFrame>>>,
    sender: Arc<Mutex<Option<ActiveSender>>>,
    input_seq: AtomicU32,
}

impl ViewerSession {
    pub fn connect(
        target_id9: String,
        target_password: String,
        custom_server_url: String,
        initial_config: Option<(i8, u16, u8, u16)>,
        sharpen_enabled: bool,
        en: bool,
        repaint_ctx: eframe::egui::Context,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let sharpen = Arc::new(AtomicBool::new(sharpen_enabled));
        let mut init_tel = ViewerTelemetry::default();
        init_tel.status_message = if en {
            "Searching for partner PC...".to_string()
        } else {
            "Đang tìm máy đối tác...".to_string()
        };
        let telemetry = Arc::new(Mutex::new(init_tel));
        let latest_frame = Arc::new(Mutex::new(None));
        let sender = Arc::new(Mutex::new(None));

        let stop_c = Arc::clone(&stop);
        let sharpen_c = Arc::clone(&sharpen);
        let tel_c = Arc::clone(&telemetry);
        let frame_c = Arc::clone(&latest_frame);
        let sender_c = Arc::clone(&sender);
        let id_c = target_id9.clone();

        thread::Builder::new()
            .name("qrshare-viewer".into())
            .spawn(move || {
                viewer_worker(
                    id_c,
                    target_password,
                    SignalingConfig { custom_server_url },
                    initial_config,
                    stop_c,
                    sharpen_c,
                    tel_c,
                    frame_c,
                    sender_c,
                    en,
                    repaint_ctx,
                );
            })
            .ok();

        Self {
            target_id9,
            stop,
            sharpen,
            telemetry,
            latest_frame,
            sender,
            input_seq: AtomicU32::new(1),
        }
    }

    pub fn set_sharpen(&self, enabled: bool) {
        self.sharpen.store(enabled, Ordering::Relaxed);
    }

    pub fn telemetry(&self) -> ViewerTelemetry {
        self.telemetry
            .lock()
            .map(|t| t.clone())
            .unwrap_or_default()
    }

    pub fn take_latest_frame(&self) -> Option<DecodedRgbaFrame> {
        self.latest_frame.lock().ok().and_then(|mut g| g.take())
    }

    pub fn send_mouse_move(&self, x_norm: u16, y_norm: u16) {
        self.send_unreliable(&build_mouse_move(x_norm, y_norm));
    }

    pub fn send_mouse_button(&self, button: u8, is_down: bool, x_norm: u16, y_norm: u16) {
        let seq = self.input_seq.fetch_add(1, Ordering::Relaxed);
        let pkt = build_mouse_button(seq, button, is_down, x_norm, y_norm);
        self.send_reliable_burst(&pkt);
    }

    pub fn send_mouse_wheel(&self, dx: i16, dy: i16) {
        let seq = self.input_seq.fetch_add(1, Ordering::Relaxed);
        let pkt = build_mouse_wheel(seq, dx, dy);
        self.send_reliable_burst(&pkt);
    }

    pub fn send_key_event(&self, vk: u16, scan: u16, is_up: bool, is_extended: bool) {
        let seq = self.input_seq.fetch_add(1, Ordering::Relaxed);
        let pkt = build_key_event(seq, vk, scan, is_up, is_extended);
        self.send_reliable_burst(&pkt);
    }

    pub fn send_config(&self, monitor_idx: i8, max_width: u16, fps: u8, bitrate_kbps: u16) {
        let pkt = build_set_config(monitor_idx, max_width, fps, bitrate_kbps);
        self.send_reliable_burst(&pkt);
    }

    pub fn send_special_action(&self, action: u8) {
        let seq = self.input_seq.fetch_add(1, Ordering::Relaxed);
        let pkt = build_special_action(seq, action);
        self.send_reliable_burst(&pkt);
    }

    pub fn push_clipboard_to_host(&self) {
        if let Some(txt) = input::get_clipboard_text() {
            let trimmed = if txt.len() > 1400 {
                let mut end = 1400;
                while end > 0 && !txt.is_char_boundary(end) {
                    end -= 1;
                }
                &txt[..end]
            } else {
                &txt
            };
            let pkt = build_text_msg(OP_CLIPBOARD_CLIENT, trimmed);
            self.send_reliable_burst(&pkt);
        }
    }

    pub fn pull_clipboard_from_host(&self) {
        self.send_unreliable(&[OP_CLIPBOARD_CLIENT]);
    }

    pub fn request_keyframe(&self) {
        self.send_unreliable(&build_request_keyframe(0));
    }

    pub fn disconnect(&self) {
        self.send_unreliable(&[OP_DISCONNECT]);
        self.stop.store(true, Ordering::SeqCst);
    }

    fn send_unreliable(&self, plain: &[u8]) {
        if let Ok(g) = self.sender.lock() {
            if let Some(ref s) = *g {
                if let Ok(wire) = s.cipher.encrypt_packet(plain) {
                    let _ = s.peer.send(&s.sock, &wire);
                }
            }
        }
    }

    fn send_reliable_burst(&self, plain: &[u8]) {
        if let Ok(g) = self.sender.lock() {
            if let Some(ref s) = *g {
                if let Ok(wire1) = s.cipher.encrypt_packet(plain) {
                    let _ = s.peer.send(&s.sock, &wire1);
                }
                if let Ok(wire2) = s.cipher.encrypt_packet(plain) {
                    let _ = s.peer.send(&s.sock, &wire2);
                }
            }
        }
    }
}

impl Drop for ViewerSession {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[allow(clippy::too_many_arguments)]
fn viewer_worker(
    target_id9: String,
    password: String,
    sig_cfg: SignalingConfig,
    initial_config: Option<(i8, u16, u8, u16)>,
    stop: Arc<AtomicBool>,
    sharpen: Arc<AtomicBool>,
    telemetry: Arc<Mutex<ViewerTelemetry>>,
    latest_frame: Arc<Mutex<Option<DecodedRgbaFrame>>>,
    sender: Arc<Mutex<Option<ActiveSender>>>,
    en: bool,
    repaint_ctx: eframe::egui::Context,
) {
    let tr = |vi: &'static str, e: &'static str| if en { e } else { vi };
    let set_status = |st: ViewerState, msg: &str| {
        if let Ok(mut t) = telemetry.lock() {
            t.state = st;
            t.status_message = msg.to_string();
        }
        repaint_ctx.request_repaint();
    };

    let udp_sock = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(e) => {
            set_status(ViewerState::Error, &format!("{}: {}", tr("Lỗi mở cổng UDP", "Failed to open UDP port"), e));
            return;
        }
    };
    let local_port = udp_sock.local_addr().map(|a| a.port()).unwrap_or(0);

    set_status(
        ViewerState::Connecting,
        tr("Đang quét LAN & lấy địa chỉ STUN P2P...", "Scanning LAN & probing STUN P2P..."),
    );

    let lan_addrs = discover_lan_ipv4(local_port);
    let mut my_endpoints: Vec<String> = lan_addrs.iter().map(|a| a.to_string()).collect();
    my_endpoints.push(format!("127.0.0.1:{}", local_port));

    let viewer_kp = EphemeralKeypair::generate();
    let session_id = format!("s{}_{}", now_unix_sec(), random_id9());
    let viewer_name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "QRShare-Viewer".to_string());

    let lan_offer = ConnectionOffer {
        session_id: session_id.clone(),
        viewer_name: viewer_name.clone(),
        viewer_pub_b64: b64_encode(&viewer_kp.public),
        viewer_endpoints: my_endpoints.clone(),
        viewer_symmetric_nat: false,
        timestamp_sec: now_unix_sec(),
    };

    let mut answer_opt = send_lan_offer(&target_id9, &password, &lan_offer);
    let mut my_symmetric_nat = false;

    if answer_opt.is_none() && !stop.load(Ordering::Relaxed) {
        if let Some(IpAddr::V4(lan_v4)) = lan_addrs.first().map(|a| a.ip()) {
            if let Some(upnp) = try_upnp_map_udp(local_port, lan_v4) {
                if upnp.is_public {
                    let s = format!("{}:{}", upnp.external_ip, upnp.external_port);
                    if !my_endpoints.contains(&s) {
                        my_endpoints.insert(0, s);
                    }
                }
            }
        }
        if let Ok(probe) = probe_public_nat(&udp_sock) {
            my_symmetric_nat = probe.is_symmetric_nat;
            let pub_ep = probe.public_endpoint;
            let s = pub_ep.to_string();
            let direct_s = format!("{}:{}", pub_ep.ip(), local_port);
            if !my_endpoints.contains(&direct_s) {
                my_endpoints.insert(0, direct_s);
            }
            if !my_endpoints.contains(&s) {
                my_endpoints.insert(0, s);
            }
        }

        set_status(
            ViewerState::Connecting,
            tr("Đang gửi yêu cầu kết nối mã hóa qua Internet...", "Sending encrypted connection offer over the Internet..."),
        );
        let wan_offer = ConnectionOffer {
            session_id: session_id.clone(),
            viewer_name,
            viewer_pub_b64: b64_encode(&viewer_kp.public),
            viewer_endpoints: my_endpoints,
            viewer_symmetric_nat: my_symmetric_nat,
            timestamp_sec: now_unix_sec(),
        };

        let since = now_unix_sec().saturating_sub(2);
        if let Err(e) = publish_wan_offer(&sig_cfg, &target_id9, &password, &wan_offer) {
            set_status(
                ViewerState::Error,
                &format!("{}: {}", tr("Không gửi được yêu cầu kết nối", "Could not send connection request"), e),
            );
            return;
        }

        set_status(
            ViewerState::Connecting,
            tr("Đang chờ máy đối tác xác thực ID & Mật khẩu...", "Waiting for partner PC to verify ID & Password..."),
        );
        answer_opt = wait_for_wan_answer(
            &sig_cfg,
            &target_id9,
            &password,
            &session_id,
            since,
            &stop,
            Duration::from_secs(15),
        );
    }

    if stop.load(Ordering::Relaxed) {
        return;
    }

    let answer = match answer_opt {
        Some(a) if a.accepted => a,
        Some(a) => {
            set_status(
                ViewerState::Error,
                a.reason
                    .as_deref()
                    .unwrap_or(tr("Máy đối tác từ chối kết nối.", "Partner PC rejected the connection.")),
            );
            return;
        }
        None => {
            set_status(
                ViewerState::Error,
                tr(
                    "Không tìm thấy máy đối tác hoặc sai Mật khẩu (kiểm tra máy kia đã mở tab Điều khiển trên QR Share chưa).",
                    "Partner PC not found or wrong password (check that Remote is enabled on the partner PC).",
                ),
            );
            return;
        }
    };

    let host_pub_vec = match b64_decode(&answer.host_pub_b64) {
        Some(v) if v.len() == 32 => v,
        _ => {
            set_status(ViewerState::Error, tr("Khóa công khai máy chủ không hợp lệ.", "Invalid host public key."));
            return;
        }
    };
    let mut host_pub = [0u8; 32];
    host_pub.copy_from_slice(&host_pub_vec);

    let cipher = Arc::new(viewer_kp.derive_session_cipher(&host_pub, session_id.as_bytes(), false));
    let candidates: Vec<SocketAddr> = answer
        .host_endpoints
        .iter()
        .filter_map(|s| s.parse::<SocketAddr>().ok())
        .collect();

    let relay_ep_str = answer
        .relay_endpoint
        .clone()
        .or_else(|| sig_cfg.relay_udp_endpoint());
    let relay_cfg = relay_ep_str.as_deref().and_then(|ep| {
        let addr = ep.to_socket_addrs().ok()?.find(|a| a.is_ipv4())?;
        Some(RelayConfig {
            relay_addr: addr,
            token: derive_relay_token(&session_id),
            is_host: false,
        })
    });

    set_status(
        ViewerState::Connecting,
        if my_symmetric_nat || answer.host_symmetric_nat {
            tr(
                "Đang xuyên Symmetric NAT (Birthday-Attack P2P UDP trực tiếp)...",
                "Traversing Symmetric NAT (Birthday-Attack direct P2P UDP)...",
            )
        } else {
            tr(
                "Đang đục NAT mở đường truyền P2P UDP trực tiếp...",
                "Punching NAT for direct P2P UDP stream...",
            )
        },
    );
    let (udp_sock, peer) = match establish_udp_peer(
        udp_sock,
        &cipher,
        &candidates,
        false,
        my_symmetric_nat,
        answer.host_symmetric_nat,
        relay_cfg,
        Duration::from_secs(16),
    ) {
        Ok(v) => v,
        Err(e) => {
            set_status(ViewerState::Error, &e.to_string());
            return;
        }
    };

    if let Ok(send_sock) = udp_sock.try_clone() {
        *sender.lock().unwrap() = Some(ActiveSender {
            sock: send_sock,
            peer: peer.clone(),
            cipher: Arc::clone(&cipher),
        });
    }

    if let Some((mon, mw, fps, kbps)) = initial_config {
        if let Ok(wire) = cipher.encrypt_packet(&build_set_config(mon, mw, fps, kbps)) {
            let _ = peer.send(&udp_sock, &wire);
            let _ = peer.send(&udp_sock, &wire);
        }
    }

    let link_str = if en { peer.link_type.label_en() } else { peer.link_type.label() };
    if let Ok(mut t) = telemetry.lock() {
        t.state = ViewerState::Connected;
        t.host_name = answer.host_name.clone();
        t.link_label = link_str.to_string();
        t.status_message = format!("{} {} ({})", tr("Đã kết nối", "Connected via"), link_str, peer.peer_addr);
    }
    repaint_ctx.request_repaint();

    let _ = udp_sock.set_read_timeout(Some(Duration::from_millis(80)));
    let mut buf = [0u8; 4096];
    let mut reassembler = VideoReassembler::new();
    let mut decoder: Option<H264Decoder> = None;
    let mut dec_w = 0usize;
    let mut dec_h = 0usize;

    let clock_start = Instant::now();
    let mut last_ping_sent = Instant::now() - Duration::from_secs(5);
    let mut last_recv_at = Instant::now();
    let mut stats_start = Instant::now();
    let mut frames_in_sec = 0u32;
    let mut bytes_in_sec = 0usize;
    let mut last_ping_ms = 0u32;

    while !stop.load(Ordering::Relaxed) {
        if last_ping_sent.elapsed() >= Duration::from_secs(1) {
            let us = clock_start.elapsed().as_micros() as u64;
            if let Ok(wire) = cipher.encrypt_packet(&build_ping_or_pong(OP_PING, us)) {
                let _ = peer.send(&udp_sock, &wire);
            }
            last_ping_sent = Instant::now();
        }

        if last_recv_at.elapsed() > Duration::from_secs(12) {
            set_status(
                ViewerState::Disconnected,
                tr("Mất kết nối với máy chính (hết thời gian chờ).", "Lost connection to host PC (timeout)."),
            );
            break;
        }

        if stats_start.elapsed() >= Duration::from_secs(1) {
            let secs = stats_start.elapsed().as_secs_f64().max(0.2);
            let fps = (frames_in_sec as f64 / secs).round() as u32;
            let kbps = ((bytes_in_sec as f64 * 8.0 / 1000.0) / secs).round() as u32;
            if let Ok(mut t) = telemetry.lock() {
                t.fps = fps;
                t.kbps = kbps;
                t.ping_ms = last_ping_ms;
            }
            frames_in_sec = 0;
            bytes_in_sec = 0;
            stats_start = Instant::now();
            repaint_ctx.request_repaint();
        }

        let (n, src) = match udp_sock.recv_from(&mut buf) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if src != peer.peer_addr {
            continue;
        }
        let (_, plain) = match cipher.decrypt_packet(&buf[..n]) {
            Some(v) => v,
            None => continue,
        };
        if plain.is_empty() {
            continue;
        }
        last_recv_at = Instant::now();
        bytes_in_sec += n;

        match plain[0] {
            OP_VIDEO_FRAG => {
                if let Some((hdr, chunk)) = VideoFragmentHeader::parse(&plain) {
                    let (completed_opt, ask_kf) = reassembler.push_fragment(hdr, chunk);
                    if ask_kf {
                        if let Ok(wire) = cipher.encrypt_packet(&build_request_keyframe(reassembler.last_frame_id())) {
                            let _ = peer.send(&udp_sock, &wire);
                        }
                    }

                    if let Some(frame) = completed_opt {
                        let fw = frame.width as usize;
                        let fh = frame.height as usize;
                        if decoder.is_none() || dec_w != fw || dec_h != fh {
                            if let Ok(d) = H264Decoder::new(fw as u32, fh as u32) {
                                decoder = Some(d);
                                dec_w = fw;
                                dec_h = fh;
                            }
                        }
                        if let Some(ref mut dec) = decoder {
                            if let Ok(Some(nv12)) = dec.decode(&frame.data, fw, fh) {
                                let image = nv12_to_color_image(
                                    &nv12.data,
                                    nv12.stride,
                                    nv12.uv_offset_rows,
                                    nv12.width,
                                    nv12.height,
                                    sharpen.load(Ordering::Relaxed),
                                );
                                let out_frame = DecodedRgbaFrame {
                                    frame_id: frame.frame_id,
                                    width: nv12.width,
                                    height: nv12.height,
                                    image,
                                };
                                if let Ok(mut g) = latest_frame.lock() {
                                    *g = Some(out_frame);
                                }
                                frames_in_sec += 1;
                                repaint_ctx.request_repaint();
                            } else if frame.is_keyframe {
                                dec.flush();
                            }
                        }
                    }
                }
            }
            OP_SERVER_INFO if plain.len() > 1 => {
                if let Ok(json) = std::str::from_utf8(&plain[1..]) {
                    if let Ok(info) = serde_json::from_str::<ServerInfoMsg>(json) {
                        if let Ok(mut t) = telemetry.lock() {
                            t.host_name = info.host_name;
                            t.encoder_name = info.encoder_name;
                            t.active_monitor = info.active_monitor;
                            t.monitors = info.monitors;
                        }
                        repaint_ctx.request_repaint();
                    }
                }
            }
            OP_PONG if plain.len() >= 9 => {
                let sent_us = u64::from_le_bytes([
                    plain[1], plain[2], plain[3], plain[4], plain[5], plain[6], plain[7], plain[8],
                ]);
                let now_us = clock_start.elapsed().as_micros() as u64;
                if now_us >= sent_us {
                    last_ping_ms = (((now_us - sent_us) as f64) / 1000.0).round().max(1.0) as u32;
                }
            }
            OP_CLIPBOARD_HOST if plain.len() > 1 => {
                if let Ok(txt) = std::str::from_utf8(&plain[1..]) {
                    input::set_clipboard_text(txt);
                }
            }
            OP_DISCONNECT => {
                set_status(
                    ViewerState::Disconnected,
                    tr("Máy chính đã đóng phiên điều khiển.", "Host PC ended the remote session."),
                );
                break;
            }
            _ => {}
        }
    }

    *sender.lock().unwrap() = None;
}

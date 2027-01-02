//! Android port of `src/remote/viewer.rs::viewer_worker`: identical signaling / NAT punching /
//! encryption, but completed H.264 frames go to Java (`onFrame`) instead of a Windows decoder.

use crate::remote::crypto::{b64_decode, b64_encode, random_id9, EphemeralKeypair, SessionCipher};
use crate::remote::protocol::*;
use crate::remote::signaling::{
    derive_relay_token, now_unix_sec, publish_wan_offer, send_lan_offer, wait_for_wan_answer, ConnectionOffer,
    OfferReply, SignalingConfig,
};
use crate::remote::stun::discover_lan_ipv4;
use crate::remote::reliable::{parse_ack, push_clipboard, ReliableTx};
use crate::remote::transport::{establish_udp_peer, recv_wait, LinkType, PeerChannel, RelayConfig, VideoReassembler};
use crate::remote::upnp::look_outside;
use jni::objects::{GlobalRef, JValue};
use jni::JavaVM;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[path = "../../../src/remote/creds.rs"]
mod creds;
pub use creds::parse_smart_credentials;

pub const STATE_CONNECTING: i32 = 0;
pub const STATE_CONNECTED: i32 = 1;
pub const STATE_DISCONNECTED: i32 = 2;
pub const STATE_ERROR: i32 = 3;
pub const STATE_LOST: i32 = 4;
pub const STATE_REFUSED: i32 = 5;

/// (monitor, width, fps, kbps). Width <= 0 = automatic, minus the widest picture this phone decodes.
pub type Quality = (i8, i32, u8, u16);

fn quality_packet((monitor, width, fps, kbps): Quality, same_network: bool) -> Vec<u8> {
    let (w, fps, kbps) = match width {
        w if w > 0 => (w as u16, fps, kbps),
        w => auto_quality(same_network, w.unsigned_abs() as u16),
    };
    build_set_config(monitor, w, fps, kbps)
}

struct ActiveSender {
    sock: UdpSocket,
    peer: PeerChannel,
    cipher: Arc<SessionCipher>,
}

pub struct Session {
    stop: Arc<AtomicBool>,
    sender: Arc<Mutex<Option<ActiveSender>>>,
    /// Ordered and repeated until the PC confirms it: keys, clicks, text, clipboard.
    tx: Arc<ReliableTx>,
    host_caps: Arc<AtomicU32>,
    same_network: Arc<AtomicBool>,
}

/// Calls back into the Java `Native.Callback` object from the worker thread.
struct Cb {
    vm: JavaVM,
    obj: GlobalRef,
    /// Set once Java has moved on; a session that is still winding down must not talk any more.
    stop: Arc<AtomicBool>,
}

impl Cb {
    fn with_env<F: FnOnce(&mut jni::JNIEnv, &GlobalRef)>(&self, f: F) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut env) = self.vm.attach_current_thread_as_daemon() {
            f(&mut env, &self.obj);
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
        }
    }

    fn status(&self, state: i32, msg: &str) {
        self.with_env(|env, obj| {
            if let Ok(s) = env.new_string(msg) {
                let _ = env.call_method(obj, "onStatus", "(ILjava/lang/String;)V", &[JValue::Int(state), JValue::Object(&s)]);
                let _ = env.delete_local_ref(s);
            }
        });
    }

    fn connected(&self, host_name: &str, link: &str, local: bool) {
        self.with_env(|env, obj| {
            if let (Ok(h), Ok(l)) = (env.new_string(host_name), env.new_string(link)) {
                let _ = env.call_method(
                    obj,
                    "onConnected",
                    "(Ljava/lang/String;Ljava/lang/String;Z)V",
                    &[JValue::Object(&h), JValue::Object(&l), JValue::Bool(local as u8)],
                );
                let _ = env.delete_local_ref(h);
                let _ = env.delete_local_ref(l);
            }
        });
    }

    fn frame(&self, data: &[u8], w: i32, h: i32, key: bool) {
        self.with_env(|env, obj| {
            if let Ok(arr) = env.byte_array_from_slice(data) {
                let _ = env.call_method(
                    obj,
                    "onFrame",
                    "([BIIZ)V",
                    &[JValue::Object(&arr), JValue::Int(w), JValue::Int(h), JValue::Bool(key as u8)],
                );
                let _ = env.delete_local_ref(arr);
            }
        });
    }

    fn text(&self, method: &str, s: &str) {
        self.with_env(|env, obj| {
            if let Ok(js) = env.new_string(s) {
                let _ = env.call_method(obj, method, "(Ljava/lang/String;)V", &[JValue::Object(&js)]);
                let _ = env.delete_local_ref(js);
            }
        });
    }

    fn stats(&self, fps: i32, kbps: i32, ping: i32) {
        self.with_env(|env, obj| {
            let _ = env.call_method(obj, "onStats", "(III)V", &[JValue::Int(fps), JValue::Int(kbps), JValue::Int(ping)]);
        });
    }
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub fn connect(
        vm: JavaVM,
        cb: GlobalRef,
        id9: String,
        password: String,
        server: String,
        device_name: String,
        initial_config: Quality,
        en: bool,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let sender: Arc<Mutex<Option<ActiveSender>>> = Arc::new(Mutex::new(None));
        let sender_tx = Arc::clone(&sender);
        let tx = ReliableTx::start(Box::new(move |plain| {
            if let Ok(g) = sender_tx.lock() {
                if let Some(s) = g.as_ref() {
                    if let Ok(wire) = s.cipher.encrypt_packet(plain) {
                        let _ = s.peer.send(&s.sock, &wire);
                    }
                }
            }
        }));
        let host_caps = Arc::new(AtomicU32::new(0));
        let same_network = Arc::new(AtomicBool::new(false));
        let (tx_c, caps_c, lan_c) = (Arc::clone(&tx), Arc::clone(&host_caps), Arc::clone(&same_network));
        let stop_c = Arc::clone(&stop);
        let sender_c = Arc::clone(&sender);
        let _ = thread::Builder::new().name("qrshare-viewer".into()).spawn(move || {
            let cb = Cb { vm, obj: cb, stop: Arc::clone(&stop_c) };
            worker(
                &cb,
                id9,
                password,
                SignalingConfig { custom_server_url: server },
                device_name,
                initial_config,
                &stop_c,
                &sender_c,
                &tx_c,
                &caps_c,
                &lan_c,
                en,
            );
            *sender_c.lock().unwrap() = None;
        });
        Self { stop, sender, tx, host_caps, same_network }
    }

    pub fn mouse_move(&self, x: u16, y: u16) {
        self.send_unreliable(&build_mouse_move(x, y));
    }

    pub fn mouse_button(&self, button: u8, down: bool, x: u16, y: u16) {
        // A move first so the click always lands where the finger/cursor is.
        self.send_unreliable(&build_mouse_move(x, y));
        self.tx.push(|seq| build_mouse_button(seq, button, down, x, y));
    }

    pub fn mouse_wheel(&self, dx: i16, dy: i16) {
        self.tx.push(|seq| build_mouse_wheel(seq, dx, dy));
    }

    pub fn key(&self, vk: u16, up: bool, extended: bool) {
        self.tx.push(|seq| build_key_event(seq, vk, 0, up, extended));
    }

    pub fn text(&self, t: &str) {
        // Keep each packet well under the UDP payload limit; split on char boundaries.
        let mut start = 0;
        while start < t.len() {
            let mut end = (start + 900).min(t.len());
            while end > start && !t.is_char_boundary(end) {
                end -= 1;
            }
            self.tx.push(|seq| build_text_input(seq, &t[start..end]));
            start = end;
        }
    }

    pub fn config(&self, monitor: i8, max_width: i32, fps: u8, kbps: u16) {
        let q = quality_packet((monitor, max_width, fps, kbps), self.same_network.load(Ordering::Relaxed));
        self.send_reliable_burst(&q);
    }

    pub fn special(&self, action: u8) {
        self.tx.push(|seq| build_special_action(seq, action));
    }

    pub fn push_clipboard(&self, txt: &str) {
        if self.host_caps.load(Ordering::Relaxed) & HOST_CAP_CLIP != 0 && push_clipboard(&self.tx, now_unix_sec() as u16, txt) {
            return;
        }
        let mut end = txt.len().min(1400);
        while end > 0 && !txt.is_char_boundary(end) {
            end -= 1;
        }
        if end > 0 {
            self.send_reliable_burst(&build_text_msg(OP_CLIPBOARD_CLIENT, &txt[..end]));
        }
    }

    pub fn pull_clipboard(&self) {
        self.send_unreliable(&[OP_CLIPBOARD_CLIENT]);
    }

    pub fn unconfirmed(&self) -> i32 {
        self.tx.unconfirmed()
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
                for _ in 0..2 {
                    if let Ok(wire) = s.cipher.encrypt_packet(plain) {
                        let _ = s.peer.send(&s.sock, &wire);
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn worker(
    cb: &Cb,
    target_id9: String,
    password: String,
    sig_cfg: SignalingConfig,
    device_name: String,
    initial_config: Quality,
    stop: &Arc<AtomicBool>,
    sender: &Arc<Mutex<Option<ActiveSender>>>,
    tx: &Arc<ReliableTx>,
    host_caps: &AtomicU32,
    same_network: &AtomicBool,
    en: bool,
) {
    let tr = |vi: &'static str, e: &'static str| if en { e } else { vi };

    let udp_sock = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(e) => {
            cb.status(STATE_ERROR, &format!("{}: {}", tr("Lỗi mở cổng UDP", "Failed to open UDP port"), e));
            return;
        }
    };
    let local_port = udp_sock.local_addr().map(|a| a.port()).unwrap_or(0);

    cb.status(STATE_CONNECTING, tr("Đang tìm máy trong cùng Wi-Fi...", "Searching on the same Wi-Fi..."));

    let lan_addrs = discover_lan_ipv4(local_port);
    let mut my_endpoints: Vec<String> = lan_addrs.iter().map(|a| a.to_string()).collect();

    let viewer_kp = EphemeralKeypair::generate();
    let session_id = format!("s{}_{}", now_unix_sec(), random_id9());
    let viewer_name = if device_name.trim().is_empty() { "Android".to_string() } else { device_name };

    let lan_offer = ConnectionOffer {
        session_id: session_id.clone(),
        viewer_name: viewer_name.clone(),
        viewer_pub_b64: b64_encode(&viewer_kp.public),
        viewer_endpoints: my_endpoints.clone(),
        viewer_symmetric_nat: false,
        timestamp_sec: now_unix_sec(),
    };

    let mut reply = send_lan_offer(&target_id9, &password, &lan_offer);
    let mut my_symmetric_nat = false;

    if matches!(reply, OfferReply::Nothing) && !stop.load(Ordering::Relaxed) {
        cb.status(STATE_CONNECTING, tr("Đang mở đường qua Internet...", "Opening a path over the Internet..."));
        let lan_ip = lan_addrs.first().and_then(|a| if let IpAddr::V4(v4) = a.ip() { Some(v4) } else { None });
        let (upnp, nat) = look_outside(&udp_sock, lan_ip);
        let mut add = |ep: String| {
            if !my_endpoints.contains(&ep) {
                my_endpoints.insert(0, ep);
            }
        };
        if let Some(u) = upnp.filter(|u| u.is_public) {
            add(format!("{}:{}", u.external_ip, u.external_port));
        }
        if let Some(probe) = nat {
            my_symmetric_nat = probe.is_symmetric_nat;
            add(format!("{}:{}", probe.public_endpoint.ip(), local_port));
            add(probe.public_endpoint.to_string());
        }

        cb.status(STATE_CONNECTING, tr("Đang gửi yêu cầu kết nối (mã hoá)...", "Sending encrypted connection request..."));
        let wan_offer = ConnectionOffer {
            session_id: session_id.clone(),
            viewer_name,
            viewer_pub_b64: b64_encode(&viewer_kp.public),
            viewer_endpoints: my_endpoints,
            viewer_symmetric_nat: my_symmetric_nat,
            timestamp_sec: now_unix_sec(),
        };
        let since = now_unix_sec().saturating_sub(2);
        let sent = publish_wan_offer(&sig_cfg, &target_id9, &password, &wan_offer);
        if let Err(e) = &sent {
            let es = e.to_string();
            let low = es.to_ascii_lowercase();
            let msg = if low.contains("dns") || low.contains("resolve") || low.contains("unreachable") || low.contains("lookup") {
                tr(
                    "Điện thoại chưa có mạng Internet. Bật Wi-Fi hoặc 4G (tắt chế độ máy bay) rồi thử lại.",
                    "This phone has no Internet. Turn on Wi-Fi or mobile data (airplane mode off) and retry.",
                )
                .to_string()
            } else {
                format!("{}: {}", tr("Không gửi được yêu cầu kết nối (kiểm tra mạng)", "Could not send connection request (check network)"), es)
            };
            cb.status(STATE_ERROR, &msg);
            return;
        }
        cb.status(STATE_CONNECTING, tr("Đang chờ máy tính xác nhận ID & mật khẩu...", "Waiting for the PC to verify ID & password..."));
        let blob = sent.unwrap_or_default();
        reply = wait_for_wan_answer(&sig_cfg, &target_id9, &password, &session_id, &blob, since, stop, Duration::from_secs(15));
    }

    if stop.load(Ordering::Relaxed) {
        return;
    }

    let answer = match reply {
        OfferReply::Answer(a) if a.accepted => a,
        other => {
            let state = if matches!(other, OfferReply::Nothing) { STATE_ERROR } else { STATE_REFUSED };
            let msg = match other {
                OfferReply::WrongPassword => tr(
                    "Sai mật khẩu. Xem lại mật khẩu đang hiện trên máy tính.",
                    "Wrong password. Check the password shown on the PC.",
                ),
                OfferReply::LockedOut => tr(
                    "Nhập sai mật khẩu nhiều lần. Chờ 1 phút rồi thử lại.",
                    "Too many wrong passwords. Wait a minute, then try again.",
                ),
                OfferReply::Answer(_) => tr("Máy tính từ chối kết nối.", "The PC rejected the connection."),
                OfferReply::Nothing => tr(
                    "Không tìm thấy máy có ID này. Trên máy tính, mở QR Share, vào tab Điều khiển và bật công tắc.",
                    "No PC with this ID was found. On the PC, open QR Share, go to Remote and turn the switch on.",
                ),
            };
            cb.status(state, msg);
            return;
        }
    };

    let host_pub_vec = match b64_decode(&answer.host_pub_b64) {
        Some(v) if v.len() == 32 => v,
        _ => {
            cb.status(STATE_ERROR, tr("Khoá máy tính không hợp lệ.", "Invalid host key."));
            return;
        }
    };
    let mut host_pub = [0u8; 32];
    host_pub.copy_from_slice(&host_pub_vec);

    let cipher = Arc::new(viewer_kp.derive_session_cipher(&host_pub, session_id.as_bytes(), false));
    let candidates: Vec<SocketAddr> = answer.host_endpoints.iter().filter_map(|s| s.parse::<SocketAddr>().ok()).collect();
    let relay_ep_str = answer.relay_endpoint.clone().or_else(|| sig_cfg.relay_udp_endpoint());
    let relay_cfg = relay_ep_str.as_deref().and_then(|ep| {
        let addr = ep.to_socket_addrs().ok()?.find(|a| a.is_ipv4())?;
        Some(RelayConfig { relay_addr: addr, token: derive_relay_token(&session_id), is_host: false })
    });

    cb.status(STATE_CONNECTING, tr("Đang nối thẳng 2 máy (P2P)...", "Connecting directly (P2P)..."));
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
        Err(_) => {
            cb.status(
                STATE_ERROR,
                tr(
                    "Hai máy thấy nhau nhưng mạng chặn kết nối thẳng. Đổi điện thoại hoặc máy tính sang Wi-Fi khác rồi thử lại.",
                    "The devices see each other but the network blocks a direct connection. Move one of them to another network and retry.",
                ),
            );
            return;
        }
    };

    if let Ok(send_sock) = udp_sock.try_clone() {
        *sender.lock().unwrap() = Some(ActiveSender { sock: send_sock, peer: peer.clone(), cipher: Arc::clone(&cipher) });
    }

    let lan = peer.link_type == LinkType::DirectLan;
    same_network.store(lan, Ordering::Relaxed);
    let quality = quality_packet(initial_config, lan);
    for _ in 0..3 {
        if let Ok(wire) = cipher.encrypt_packet(&quality) {
            let _ = peer.send(&udp_sock, &wire);
        }
    }

    let link_str = if en { peer.link_type.label_en() } else { peer.link_type.label() };
    let is_local = matches!(peer.addr().ip(), IpAddr::V4(v4) if v4.is_private() || v4.is_loopback());
    cb.connected(&answer.host_name, link_str, is_local);

    let send = |plain: &[u8]| {
        if let Ok(wire) = cipher.encrypt_packet(plain) {
            let _ = peer.send(&udp_sock, &wire);
        }
    };
    let mut last_hello = Instant::now() - Duration::from_secs(5);
    let mut buf = [0u8; 4096];
    let mut reassembler = VideoReassembler::new();

    let clock_start = Instant::now();
    let mut last_ping_sent = Instant::now() - Duration::from_secs(5);
    let mut last_recv_at = Instant::now();
    let mut stats_start = Instant::now();
    let mut frames_in_sec = 0u32;
    let mut bytes_in_sec = 0usize;
    let mut last_ping_ms = 0u32;
    let mut last_info = String::new();

    while !stop.load(Ordering::Relaxed) {
        if last_ping_sent.elapsed() >= Duration::from_secs(1) {
            let us = clock_start.elapsed().as_micros() as u64;
            if let Ok(wire) = cipher.encrypt_packet(&build_ping_or_pong(OP_PING, us)) {
                let _ = peer.send(&udp_sock, &wire);
            }
            last_ping_sent = Instant::now();
        }

        if last_recv_at.elapsed() > Duration::from_secs(12) {
            cb.status(STATE_LOST, tr("Mất kết nối với máy tính (quá thời gian chờ).", "Lost connection to the PC (timeout)."));
            return;
        }

        if stats_start.elapsed() >= Duration::from_secs(1) {
            let secs = stats_start.elapsed().as_secs_f64().max(0.2);
            let fps = (frames_in_sec as f64 / secs).round() as i32;
            let kbps = ((bytes_in_sec as f64 * 8.0 / 1000.0) / secs).round() as i32;
            cb.stats(fps, kbps, last_ping_ms as i32);
            frames_in_sec = 0;
            bytes_in_sec = 0;
            stats_start = Instant::now();
        }

        if last_hello.elapsed() >= Duration::from_millis(if host_caps.load(Ordering::Relaxed) == 0 { 200 } else { 2000 }) {
            last_hello = Instant::now();
            send(&[OP_VIEWER_CAPS, VIEWER_CAP_RELIABLE]);
        }
        for nack in reassembler.take_nacks() {
            send(&nack);
        }
        if reassembler.poll_stuck() {
            send(&build_request_keyframe(reassembler.last_frame_id()));
        }

        let Some((n, src)) = recv_wait(&udp_sock, &mut buf, Duration::from_millis(8)) else { continue };
        let (wire_seq, plain) = match cipher.decrypt_packet(&buf[..n]) {
            Some(v) => v,
            None => continue,
        };
        peer.heard_from(src, wire_seq, Duration::from_millis(250));
        if plain.is_empty() {
            continue;
        }
        last_recv_at = Instant::now();
        bytes_in_sec += n;

        match plain[0] {
            OP_VIDEO_FRAG => {
                if let Some((hdr, chunk)) = VideoFragmentHeader::parse(&plain) {
                    let (mut ready, ask_kf) = reassembler.push_fragment(hdr, chunk);
                    if ask_kf {
                        if let Ok(wire) = cipher.encrypt_packet(&build_request_keyframe(reassembler.last_frame_id())) {
                            let _ = peer.send(&udp_sock, &wire);
                        }
                    }
                    while let Some(frame) = ready {
                        cb.frame(&frame.data, frame.width as i32, frame.height as i32, frame.is_keyframe);
                        frames_in_sec += 1;
                        ready = reassembler.pop_ready();
                    }
                }
            }
            OP_SERVER_INFO if plain.len() > 1 => {
                if let Ok(json) = std::str::from_utf8(&plain[1..]) {
                    let caps = serde_json::from_str::<ServerInfoMsg>(json).map(|i| i.caps).unwrap_or(0);
                    host_caps.store(caps, Ordering::Relaxed);
                    tx.set_acked(caps & HOST_CAP_ACK != 0);
                    reassembler.set_retransmit(caps & HOST_CAP_NACK != 0);
                    // The PC repeats this every 2 seconds; Java only needs to hear about changes.
                    if json != last_info {
                        last_info = json.to_string();
                        cb.text("onServerInfo", json);
                    }
                }
            }
            OP_PONG if plain.len() >= 9 => {
                let sent_us = u64::from_le_bytes([plain[1], plain[2], plain[3], plain[4], plain[5], plain[6], plain[7], plain[8]]);
                let now_us = clock_start.elapsed().as_micros() as u64;
                if now_us >= sent_us {
                    last_ping_ms = (((now_us - sent_us) as f64) / 1000.0).round().max(1.0) as u32;
                    tx.set_rtt(last_ping_ms);
                    reassembler.set_rtt_ms(last_ping_ms);
                }
            }
            OP_CLIPBOARD_HOST if plain.len() > 1 => {
                if let Ok(txt) = std::str::from_utf8(&plain[1..]) {
                    cb.text("onClipboard", txt);
                }
            }
            OP_ACK => {
                if let Some((next, seq)) = parse_ack(&plain) {
                    tx.on_ack(next, seq);
                }
            }
            OP_DISCONNECT => {
                cb.status(STATE_DISCONNECTED, tr("Máy tính đã đóng phiên điều khiển.", "The PC ended the remote session."));
                return;
            }
            _ => {}
        }
    }
}

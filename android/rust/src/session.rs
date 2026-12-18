//! Android port of `src/remote/viewer.rs::viewer_worker`: identical signaling / NAT punching /
//! encryption, but completed H.264 frames go to Java (`onFrame`) instead of a Windows decoder.

use crate::remote::crypto::{b64_decode, b64_encode, random_id9, EphemeralKeypair, SessionCipher};
use crate::remote::protocol::*;
use crate::remote::signaling::{
    derive_relay_token, now_unix_sec, publish_wan_offer, send_lan_offer, wait_for_wan_answer, ConnectionOffer,
    SignalingConfig,
};
use crate::remote::stun::{discover_lan_ipv4, probe_public_nat};
use crate::remote::transport::{establish_udp_peer, PeerChannel, RelayConfig, VideoReassembler};
use crate::remote::upnp::try_upnp_map_udp;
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

struct ActiveSender {
    sock: UdpSocket,
    peer: PeerChannel,
    cipher: Arc<SessionCipher>,
}

pub struct Session {
    stop: Arc<AtomicBool>,
    sender: Arc<Mutex<Option<ActiveSender>>>,
    input_seq: AtomicU32,
}

/// Calls back into the Java `Native.Callback` object from the worker thread.
struct Cb {
    vm: JavaVM,
    obj: GlobalRef,
}

impl Cb {
    fn with_env<F: FnOnce(&mut jni::JNIEnv, &GlobalRef)>(&self, f: F) {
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
        initial_config: (i8, u16, u8, u16),
        en: bool,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let sender = Arc::new(Mutex::new(None));
        let stop_c = Arc::clone(&stop);
        let sender_c = Arc::clone(&sender);
        let _ = thread::Builder::new().name("qrshare-viewer".into()).spawn(move || {
            let cb = Cb { vm, obj: cb };
            worker(
                &cb,
                id9,
                password,
                SignalingConfig { custom_server_url: server },
                device_name,
                initial_config,
                &stop_c,
                &sender_c,
                en,
            );
            *sender_c.lock().unwrap() = None;
        });
        Self { stop, sender, input_seq: AtomicU32::new(1) }
    }

    fn next_seq(&self) -> u32 {
        self.input_seq.fetch_add(1, Ordering::Relaxed)
    }

    pub fn mouse_move(&self, x: u16, y: u16) {
        self.send_unreliable(&build_mouse_move(x, y));
    }

    pub fn mouse_button(&self, button: u8, down: bool, x: u16, y: u16) {
        // A move first so the click always lands where the finger/cursor is.
        self.send_unreliable(&build_mouse_move(x, y));
        let seq = self.next_seq();
        self.send_reliable_burst(&build_mouse_button(seq, button, down, x, y));
    }

    pub fn mouse_wheel(&self, dx: i16, dy: i16) {
        let seq = self.next_seq();
        self.send_reliable_burst(&build_mouse_wheel(seq, dx, dy));
    }

    pub fn key(&self, vk: u16, up: bool, extended: bool) {
        let seq = self.next_seq();
        self.send_reliable_burst(&build_key_event(seq, vk, 0, up, extended));
    }

    pub fn text(&self, t: &str) {
        // Keep each packet well under the UDP payload limit; split on char boundaries.
        let mut start = 0;
        while start < t.len() {
            let mut end = (start + 900).min(t.len());
            while end > start && !t.is_char_boundary(end) {
                end -= 1;
            }
            let seq = self.next_seq();
            self.send_reliable_burst(&build_text_input(seq, &t[start..end]));
            start = end;
        }
    }

    pub fn config(&self, monitor: i8, max_width: u16, fps: u8, kbps: u16) {
        self.send_reliable_burst(&build_set_config(monitor, max_width, fps, kbps));
    }

    pub fn special(&self, action: u8) {
        let seq = self.next_seq();
        self.send_reliable_burst(&build_special_action(seq, action));
    }

    pub fn push_clipboard(&self, txt: &str) {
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
    initial_config: (i8, u16, u8, u16),
    stop: &Arc<AtomicBool>,
    sender: &Arc<Mutex<Option<ActiveSender>>>,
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

    // Two LAN attempts: the first broadcast is sometimes eaten while Wi-Fi power-save wakes up.
    let mut answer_opt = send_lan_offer(&target_id9, &password, &lan_offer);
    if answer_opt.is_none() && !stop.load(Ordering::Relaxed) {
        answer_opt = send_lan_offer(&target_id9, &password, &lan_offer);
    }
    let mut my_symmetric_nat = false;

    if answer_opt.is_none() && !stop.load(Ordering::Relaxed) {
        cb.status(STATE_CONNECTING, tr("Đang mở đường qua Internet...", "Opening a path over the Internet..."));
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
        if let Err(e) = publish_wan_offer(&sig_cfg, &target_id9, &password, &wan_offer) {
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
        answer_opt = wait_for_wan_answer(&sig_cfg, &target_id9, &password, &session_id, since, stop, Duration::from_secs(15));
    }

    if stop.load(Ordering::Relaxed) {
        return;
    }

    let answer = match answer_opt {
        Some(a) if a.accepted => a,
        Some(a) => {
            cb.status(
                STATE_ERROR,
                a.reason.as_deref().unwrap_or(tr("Máy tính từ chối kết nối.", "The PC rejected the connection.")),
            );
            return;
        }
        None => {
            cb.status(
                STATE_ERROR,
                tr(
                    "Không tìm thấy máy hoặc sai mật khẩu. Kiểm tra máy tính đã mở QR Share, tab Điều khiển.",
                    "PC not found or wrong password. Check that QR Share is open on the PC (Remote tab).",
                ),
            );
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
        Err(e) => {
            cb.status(STATE_ERROR, &e.to_string());
            return;
        }
    };

    if let Ok(send_sock) = udp_sock.try_clone() {
        *sender.lock().unwrap() = Some(ActiveSender { sock: send_sock, peer: peer.clone(), cipher: Arc::clone(&cipher) });
    }

    let (mon, mw, fps, kbps) = initial_config;
    if let Ok(wire) = cipher.encrypt_packet(&build_set_config(mon, mw, fps, kbps)) {
        let _ = peer.send(&udp_sock, &wire);
        let _ = peer.send(&udp_sock, &wire);
    }

    let link_str = if en { peer.link_type.label_en() } else { peer.link_type.label() };
    let is_local = matches!(peer.peer_addr.ip(), IpAddr::V4(v4) if v4.is_private() || v4.is_loopback());
    cb.connected(&answer.host_name, link_str, is_local);

    let _ = udp_sock.set_read_timeout(Some(Duration::from_millis(80)));
    let mut buf = [0u8; 4096];
    let mut reassembler = VideoReassembler::new();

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
            cb.status(STATE_DISCONNECTED, tr("Mất kết nối với máy tính (quá thời gian chờ).", "Lost connection to the PC (timeout)."));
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
                        cb.frame(&frame.data, frame.width as i32, frame.height as i32, frame.is_keyframe);
                        frames_in_sec += 1;
                    }
                }
            }
            OP_SERVER_INFO if plain.len() > 1 => {
                if let Ok(json) = std::str::from_utf8(&plain[1..]) {
                    cb.text("onServerInfo", json);
                }
            }
            OP_PONG if plain.len() >= 9 => {
                let sent_us = u64::from_le_bytes([plain[1], plain[2], plain[3], plain[4], plain[5], plain[6], plain[7], plain[8]]);
                let now_us = clock_start.elapsed().as_micros() as u64;
                if now_us >= sent_us {
                    last_ping_ms = (((now_us - sent_us) as f64) / 1000.0).round().max(1.0) as u32;
                }
            }
            OP_CLIPBOARD_HOST if plain.len() > 1 => {
                if let Ok(txt) = std::str::from_utf8(&plain[1..]) {
                    cb.text("onClipboard", txt);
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

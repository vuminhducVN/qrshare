use super::capture::{enumerate_monitors, monitor_infos, CaptureStatus, MonitorRect, ScreenCapturer};
use super::color::bgra_to_nv12;
use super::crypto::{
    b64_decode, b64_encode, decrypt_signaling_blob, encrypt_signaling_blob, signaling_key,
    EphemeralKeypair, SessionCipher,
};
use super::h264::H264Encoder;
use super::input;
use super::protocol::*;
use super::signaling::{
    derive_relay_token, now_unix_sec, poll_wan_offers, publish_wan_answer, stream_wan_offers,
    ConnectionAnswer, ConnectionOffer, SignalingConfig, LAN_DISCOVERY_PORT, LAN_DISCOVERY_PORT_END,
};
use super::stun::{discover_lan_ipv4, probe_public_nat};
use super::transport::{establish_udp_peer, send_video_frame_udp, PeerChannel, RelayConfig};
use super::upnp::try_upnp_map_udp;
use anyhow::Result;
use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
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
    seen_sessions: HashSet<String>,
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
    let Some(sock) = bound else { return };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(400)));
    let mut buf = [0u8; 4096];

    while !shutdown.load(Ordering::Relaxed) {
        let (n, src) = match sock.recv_from(&mut buf) {
            Ok(v) => v,
            Err(_) => continue,
        };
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

        let key = signaling_key(&my_id, &my_pass);
        let plain = match decrypt_signaling_blob(&key, blob) {
            Some(p) => p,
            None => continue,
        };
        let offer: ConnectionOffer = match serde_json::from_slice(&plain) {
            Ok(o) => o,
            Err(_) => continue,
        };

        if let Some(answer) = accept_offer_and_spawn(&shared, offer, true) {
            if let Ok(ans_bytes) = serde_json::to_vec(&answer) {
                if let Ok(enc_ans) = encrypt_signaling_blob(&key, &ans_bytes) {
                    let mut resp = Vec::with_capacity(6 + enc_ans.len());
                    resp.extend_from_slice(b"VDANS1");
                    resp.extend_from_slice(enc_ans.as_bytes());
                    let _ = sock.send_to(&resp, src);
                }
            }
        }
    }
}

fn wan_signaling_loop(shared: Arc<Mutex<HostShared>>, shutdown: Arc<AtomicBool>) {
    let mut since = now_unix_sec().saturating_sub(2);
    let mut backoff_sec = 2u64;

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
            let key = signaling_key(&cur_id, &cur_pass);
            if let Some(plain) = decrypt_signaling_blob(&key, &blob) {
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
    let (host_udp_port, relay_ep_str) = {
        let mut g = shared.lock().ok()?;
        if g.seen_sessions.contains(&offer.session_id) {
            return None;
        }
        g.seen_sessions.insert(offer.session_id.clone());
        if g.seen_sessions.len() > 64 {
            g.seen_sessions.clear();
            g.seen_sessions.insert(offer.session_id.clone());
        }
        if let Some(old_stop) = g.active_session_stop.take() {
            old_stop.store(true, Ordering::SeqCst);
        }
        g.status.status_text = format!("Đang kết nối P2P với {}...", offer.viewer_name);
        (g.host_udp_port, g.sig_cfg.relay_udp_endpoint())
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
        if let Some(IpAddr::V4(lan_v4)) = lan_addrs.first().map(|a| a.ip()) {
            if let Some(upnp) = try_upnp_map_udp(local_port, lan_v4) {
                if upnp.is_public {
                    let s = format!("{}:{}", upnp.external_ip, upnp.external_port);
                    push_log(shared, format!("UPnP ({}) opened P2P port: {}", upnp.gateway_name, s));
                    if !my_endpoints.contains(&s) {
                        my_endpoints.insert(0, s);
                    }
                } else {
                    push_log(
                        shared,
                        format!(
                            "Double NAT detected via {} (internal WAN: {})",
                            upnp.gateway_name, upnp.external_ip
                        ),
                    );
                }
            }
        }

        if let Ok(probe) = probe_public_nat(&udp_sock) {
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
            );
        })
        .ok();

    Some(answer)
}

#[derive(Clone, Copy)]
struct StreamConfig {
    monitor_idx: i32,
    max_width: u32,
    target_fps: u32,
    bitrate_kbps: u32,
}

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
) {
    push_log(&shared, format!("Incoming request from '{}' -> punching P2P UDP...", viewer_name));

    let (udp_sock, peer) = match establish_udp_peer(
        udp_sock,
        &cipher,
        &candidates,
        true,
        my_symmetric_nat,
        peer_symmetric_nat,
        relay_cfg,
        Duration::from_secs(16),
    ) {
        Ok(v) => v,
        Err(e) => {
            push_log(&shared, format!("P2P connection failed: {}", e));
            if let Ok(mut g) = shared.lock() {
                g.status.connected = false;
                g.status.status_text = "Sẵn sàng nhận kết nối qua ID & Mật khẩu".to_string();
            }
            return;
        }
    };

    push_log(
        &shared,
        format!("Connected {} with '{}' ({})", peer.link_type.label(), viewer_name, peer.peer_addr),
    );

    unsafe {
        timeBeginPeriod(1);
    }

    let cfg_state = Arc::new(Mutex::new(StreamConfig {
        monitor_idx: 0,
        max_width: 1920,
        target_fps: 30,
        bitrate_kbps: 7000,
    }));
    let config_dirty = Arc::new(AtomicBool::new(false));
    let force_keyframe = Arc::new(AtomicBool::new(true));
    let active_monitor_rect = Arc::new(Mutex::new(enumerate_monitors()[0]));

    let recv_sock = match udp_sock.try_clone() {
        Ok(s) => s,
        Err(_) => {
            unsafe { timeEndPeriod(1); }
            return;
        }
    };
    let _ = recv_sock.set_read_timeout(Some(Duration::from_millis(120)));

    let recv_thread = {
        let stop_r = Arc::clone(&stop);
        let cipher_r = Arc::clone(&cipher);
        let cfg_r = Arc::clone(&cfg_state);
        let cfg_dirty_r = Arc::clone(&config_dirty);
        let fkf_r = Arc::clone(&force_keyframe);
        let mon_r = Arc::clone(&active_monitor_rect);
        let sh_r = Arc::clone(&shared);
        let peer_r = peer.clone();
        thread::Builder::new()
            .name("qrshare-host-input".into())
            .spawn(move || {
                host_input_receive_loop(
                    recv_sock,
                    peer_r,
                    cipher_r,
                    stop_r,
                    cfg_r,
                    cfg_dirty_r,
                    fkf_r,
                    mon_r,
                    sh_r,
                );
            })
            .ok()
    };

    let res = host_video_stream_loop(
        &shared,
        &udp_sock,
        &peer,
        &cipher,
        &host_name,
        &viewer_name,
        &stop,
        &cfg_state,
        &config_dirty,
        &force_keyframe,
        &active_monitor_rect,
    );

    stop.store(true, Ordering::SeqCst);
    if let Ok(pkt) = cipher.encrypt_packet(&[OP_DISCONNECT]) {
        let _ = peer.send(&udp_sock, &pkt);
    }
    if let Some(t) = recv_thread {
        let _ = t.join();
    }
    unsafe {
        timeEndPeriod(1);
    }

    if let Err(e) = res {
        push_log(&shared, format!("Session ended: {}", e));
    } else {
        push_log(&shared, format!("Closed session with '{}'", viewer_name));
    }

    if let Ok(mut g) = shared.lock() {
        g.status.connected = false;
        g.status.fps = 0;
        g.status.kbps = 0;
        g.status.viewer_name.clear();
        g.status.status_text = "Sẵn sàng nhận kết nối qua ID & Mật khẩu".to_string();
    }
}

#[allow(clippy::too_many_arguments)]
fn host_video_stream_loop(
    shared: &Arc<Mutex<HostShared>>,
    udp_sock: &UdpSocket,
    peer: &PeerChannel,
    cipher: &SessionCipher,
    host_name: &str,
    viewer_name: &str,
    stop: &Arc<AtomicBool>,
    cfg_state: &Arc<Mutex<StreamConfig>>,
    config_dirty: &Arc<AtomicBool>,
    force_keyframe: &Arc<AtomicBool>,
    active_monitor_rect: &Arc<Mutex<MonitorRect>>,
) -> Result<()> {
    let mut cfg = *cfg_state.lock().unwrap();
    let mut capturer = ScreenCapturer::new(cfg.monitor_idx)?;
    *active_monitor_rect.lock().unwrap() = capturer.monitor();

    let (mut enc_w, mut enc_h) = compute_encode_dims(capturer.width(), capturer.height(), cfg.max_width as usize);
    let mut encoder = H264Encoder::new(enc_w as u32, enc_h as u32, cfg.target_fps, cfg.bitrate_kbps * 1000)?;
    let enc_name = encoder.name.clone();

    push_log(
        shared,
        format!(
            "Streaming {}x{} @ {} FPS ({} kbps) via {} ({})",
            enc_w,
            enc_h,
            cfg.target_fps,
            cfg.bitrate_kbps,
            enc_name,
            if capturer.is_dxgi() { "DXGI-GPU" } else { "GDI" }
        ),
    );

    if let Ok(mut g) = shared.lock() {
        g.status.connected = true;
        g.status.viewer_name = viewer_name.to_string();
        g.status.link_label = peer.link_type.label().to_string();
        g.status.encoder_name = enc_name.clone();
        g.status.status_text = format!("Đang điều khiển bởi {} ({})", viewer_name, peer.link_type.label());
    }

    send_server_info(udp_sock, peer, cipher, host_name, &enc_name, cfg.monitor_idx);

    let mut nv12_buf = Vec::new();
    let mut frame_id: u32 = 1;
    let mut last_frame_sent = Instant::now() - Duration::from_secs(1);
    let mut stats_start = Instant::now();
    let mut frames_in_sec = 0u32;
    let mut bytes_in_sec = 0usize;
    let mut idle_since = Instant::now();
    let mut pending_crisp_refresh = false;

    while !stop.load(Ordering::Relaxed) {
        if config_dirty.swap(false, Ordering::SeqCst) {
            let new_cfg = *cfg_state.lock().unwrap();
            let mon_changed = new_cfg.monitor_idx != cfg.monitor_idx;
            cfg = new_cfg;
            if mon_changed {
                if let Ok(new_cap) = ScreenCapturer::new(cfg.monitor_idx) {
                    capturer = new_cap;
                    *active_monitor_rect.lock().unwrap() = capturer.monitor();
                }
            }
            let (nw, nh) = compute_encode_dims(capturer.width(), capturer.height(), cfg.max_width as usize);
            enc_w = nw;
            enc_h = nh;
            if let Ok(new_enc) = H264Encoder::new(enc_w as u32, enc_h as u32, cfg.target_fps, cfg.bitrate_kbps * 1000) {
                encoder = new_enc;
                force_keyframe.store(true, Ordering::SeqCst);
                send_server_info(udp_sock, peer, cipher, host_name, &encoder.name, cfg.monitor_idx);
            }
        }

        let interval = Duration::from_micros(1_000_000 / cfg.target_fps.max(10) as u64);
        let elapsed = last_frame_sent.elapsed();
        if elapsed < interval {
            let rem = interval - elapsed;
            if rem > Duration::from_millis(1) {
                thread::sleep(rem - Duration::from_millis(1));
            }
        }

        let want_kf = force_keyframe.swap(false, Ordering::SeqCst);
        let crisp_settle = pending_crisp_refresh && idle_since.elapsed() >= Duration::from_millis(260);
        let heartbeat = idle_since.elapsed() >= Duration::from_millis(850);
        let status = capturer.capture(1, want_kf || crisp_settle || heartbeat)?;

        if matches!(status, CaptureStatus::Unchanged) && !want_kf && !crisp_settle && !heartbeat {
            if stats_start.elapsed() >= Duration::from_secs(1) {
                update_host_stats(shared, frames_in_sec, bytes_in_sec);
                frames_in_sec = 0;
                bytes_in_sec = 0;
                stats_start = Instant::now();
            }
            continue;
        }
        if matches!(status, CaptureStatus::Updated) && !crisp_settle && !heartbeat {
            pending_crisp_refresh = true;
        } else if crisp_settle {
            pending_crisp_refresh = false;
        }

        let src_w = capturer.width();
        let src_h = capturer.height();
        bgra_to_nv12(
            capturer.frame_bgra(),
            src_w * 4,
            src_w,
            src_h,
            enc_w,
            enc_h,
            &mut nv12_buf,
        );

        if let Some(encoded) = encoder.encode_nv12(&nv12_buf, want_kf)? {
            let sent = send_video_frame_udp(
                udp_sock,
                peer,
                cipher,
                frame_id,
                encoded.is_keyframe,
                enc_w as u16,
                enc_h as u16,
                &encoded.data,
            )?;
            frame_id = frame_id.wrapping_add(1).max(1);
            frames_in_sec += 1;
            bytes_in_sec += sent;
            idle_since = Instant::now();
        }
        last_frame_sent = Instant::now();

        if stats_start.elapsed() >= Duration::from_secs(1) {
            update_host_stats(shared, frames_in_sec, bytes_in_sec);
            frames_in_sec = 0;
            bytes_in_sec = 0;
            stats_start = Instant::now();
        }
    }

    Ok(())
}

fn update_host_stats(shared: &Arc<Mutex<HostShared>>, fps: u32, bytes_in_sec: usize) {
    if let Ok(mut g) = shared.lock() {
        g.status.fps = fps;
        g.status.kbps = ((bytes_in_sec * 8) / 1000) as u32;
    }
}

fn send_server_info(
    udp_sock: &UdpSocket,
    peer: &PeerChannel,
    cipher: &SessionCipher,
    host_name: &str,
    encoder_name: &str,
    active_monitor: i32,
) {
    let info = ServerInfoMsg {
        host_name: host_name.to_string(),
        encoder_name: encoder_name.to_string(),
        active_monitor,
        monitors: monitor_infos(),
    };
    if let Ok(json) = serde_json::to_string(&info) {
        let plain = build_text_msg(OP_SERVER_INFO, &json);
        if let Ok(wire) = cipher.encrypt_packet(&plain) {
            let _ = peer.send(udp_sock, &wire);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn host_input_receive_loop(
    sock: UdpSocket,
    peer: PeerChannel,
    cipher: Arc<SessionCipher>,
    stop: Arc<AtomicBool>,
    cfg_state: Arc<Mutex<StreamConfig>>,
    config_dirty: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    active_monitor_rect: Arc<Mutex<MonitorRect>>,
    _shared: Arc<Mutex<HostShared>>,
) {
    let mut buf = [0u8; 4096];
    let mut seen_input_seqs: VecDeque<u32> = VecDeque::with_capacity(256);
    let mut held_vks: HashSet<u16> = HashSet::new();
    let mut held_buttons: HashSet<u8> = HashSet::new();
    let mut last_packet_at = Instant::now();
    let mut last_keepalive_sent = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        if last_packet_at.elapsed() > Duration::from_secs(12) {
            stop.store(true, Ordering::SeqCst);
            break;
        }
        if last_keepalive_sent.elapsed() > Duration::from_secs(2) {
            if let Ok(pkt) = cipher.encrypt_packet(&[OP_KEEPALIVE]) {
                let _ = peer.send(&sock, &pkt);
            }
            last_keepalive_sent = Instant::now();
        }

        let (n, src) = match sock.recv_from(&mut buf) {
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
        last_packet_at = Instant::now();

        match plain[0] {
            OP_MOUSE_MOVE if plain.len() >= 5 => {
                let x = u16::from_le_bytes([plain[1], plain[2]]);
                let y = u16::from_le_bytes([plain[3], plain[4]]);
                let mon = *active_monitor_rect.lock().unwrap();
                input::move_mouse(x, y, mon);
            }
            OP_MOUSE_BUTTON if plain.len() >= 11 => {
                let seq = u32::from_le_bytes([plain[1], plain[2], plain[3], plain[4]]);
                if is_duplicate_seq(&mut seen_input_seqs, seq) {
                    continue;
                }
                let btn = plain[5];
                let down = plain[6] != 0;
                let x = u16::from_le_bytes([plain[7], plain[8]]);
                let y = u16::from_le_bytes([plain[9], plain[10]]);
                let mon = *active_monitor_rect.lock().unwrap();
                if down {
                    held_buttons.insert(btn);
                } else {
                    held_buttons.remove(&btn);
                }
                input::mouse_button(btn, down, x, y, mon);
            }
            OP_MOUSE_WHEEL if plain.len() >= 9 => {
                let seq = u32::from_le_bytes([plain[1], plain[2], plain[3], plain[4]]);
                if is_duplicate_seq(&mut seen_input_seqs, seq) {
                    continue;
                }
                let dx = i16::from_le_bytes([plain[5], plain[6]]);
                let dy = i16::from_le_bytes([plain[7], plain[8]]);
                input::mouse_wheel(dx, dy);
            }
            OP_KEY_EVENT if plain.len() >= 10 => {
                let seq = u32::from_le_bytes([plain[1], plain[2], plain[3], plain[4]]);
                if is_duplicate_seq(&mut seen_input_seqs, seq) {
                    continue;
                }
                let vk = u16::from_le_bytes([plain[5], plain[6]]);
                let scan = u16::from_le_bytes([plain[7], plain[8]]);
                let flags = plain[9];
                let is_up = (flags & KEY_FLAG_UP) != 0;
                if is_up {
                    held_vks.remove(&vk);
                } else {
                    held_vks.insert(vk);
                }
                input::key_event(vk, scan, is_up, (flags & KEY_FLAG_EXTENDED) != 0);
            }
            OP_TEXT_INPUT if plain.len() > 5 => {
                let seq = u32::from_le_bytes([plain[1], plain[2], plain[3], plain[4]]);
                if is_duplicate_seq(&mut seen_input_seqs, seq) {
                    continue;
                }
                if let Ok(txt) = std::str::from_utf8(&plain[5..]) {
                    input::type_unicode_text(txt);
                }
            }
            OP_SET_CONFIG if plain.len() >= 7 => {
                let mon_idx = (plain[1] as i8) as i32;
                let max_w = u16::from_le_bytes([plain[2], plain[3]]) as u32;
                let fps = (plain[4] as u32).clamp(15, 60);
                let kbps = (u16::from_le_bytes([plain[5], plain[6]]) as u32).clamp(800, 15000);
                if let Ok(mut c) = cfg_state.lock() {
                    c.monitor_idx = mon_idx.max(0);
                    c.max_width = max_w.clamp(640, 3840);
                    c.target_fps = fps;
                    c.bitrate_kbps = kbps;
                }
                config_dirty.store(true, Ordering::SeqCst);
            }
            OP_REQUEST_KEYFRAME => {
                force_keyframe.store(true, Ordering::SeqCst);
            }
            OP_PING if plain.len() >= 9 => {
                let ts = u64::from_le_bytes([
                    plain[1], plain[2], plain[3], plain[4], plain[5], plain[6], plain[7], plain[8],
                ]);
                let pong = build_ping_or_pong(OP_PONG, ts);
                if let Ok(wire) = cipher.encrypt_packet(&pong) {
                    let _ = peer.send(&sock, &wire);
                }
            }
            OP_CLIPBOARD_CLIENT => {
                if plain.len() > 1 {
                    if let Ok(txt) = std::str::from_utf8(&plain[1..]) {
                        input::set_clipboard_text(txt);
                    }
                } else if let Some(host_txt) = input::get_clipboard_text() {
                    let msg = build_text_msg(OP_CLIPBOARD_HOST, &host_txt);
                    if let Ok(wire) = cipher.encrypt_packet(&msg) {
                        let _ = peer.send(&sock, &wire);
                    }
                }
            }
            OP_SPECIAL_ACTION if plain.len() >= 6 => {
                let seq = u32::from_le_bytes([plain[1], plain[2], plain[3], plain[4]]);
                if is_duplicate_seq(&mut seen_input_seqs, seq) {
                    continue;
                }
                match plain[5] {
                    ACTION_TASK_MANAGER => input::send_key_combo(&[0x11, 0x10, 0x1B]),
                    ACTION_SHOW_DESKTOP => input::send_key_combo(&[0x5B, 0x44]),
                    ACTION_ALT_TAB => input::send_key_combo(&[0x12, 0x09]),
                    ACTION_WIN_KEY => input::send_key_combo(&[0x5B]),
                    ACTION_LOCK_HOST => unsafe {
                        let _ = LockWorkStation();
                        stop.store(true, Ordering::SeqCst);
                    },
                    _ => {}
                }
            }
            OP_DISCONNECT => {
                stop.store(true, Ordering::SeqCst);
                break;
            }
            _ => {}
        }
    }

    let mon = *active_monitor_rect.lock().unwrap();
    for btn in held_buttons {
        input::mouse_button(btn, false, 32768, 32768, mon);
    }
    for vk in held_vks {
        input::key_event(vk, 0, true, false);
    }
}

fn is_duplicate_seq(ring: &mut VecDeque<u32>, seq: u32) -> bool {
    if ring.contains(&seq) {
        return true;
    }
    ring.push_back(seq);
    if ring.len() > 256 {
        ring.pop_front();
    }
    false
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

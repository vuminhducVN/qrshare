use crate::remote::capture::ScreenCapturer;
use crate::remote::color::{bgra_to_nv12, nv12_to_color_image};
use crate::remote::crypto::{random_id9, random_pass6, EphemeralKeypair};
use crate::remote::h264::{H264Decoder, H264Encoder};
use crate::remote::host::HostController;
use crate::remote::protocol::*;
use crate::remote::signaling::derive_relay_token;
use crate::remote::transport::{
    establish_udp_peer, send_video_frame_udp, tune_udp_socket, LinkType, RelayConfig,
    VideoReassembler, RELAY_HEADER_LEN, RELAY_MAGIC,
};
use crate::remote::viewer::ViewerSession;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};

fn bench_preset(label: &str, target_w: usize, target_h: usize, fps: u32, bitrate_bps: u32, frames: usize) {
    let mut cap = ScreenCapturer::new(0).expect("ScreenCapturer init");
    cap.capture(50, true).expect("Initial capture");
    let sw = cap.width();
    let sh = cap.height();
    let ew = target_w.min(sw) & !1;
    let eh = ((sh * ew / sw).min(target_h)) & !1;

    let mut encoder = H264Encoder::new(ew as u32, eh as u32, fps, bitrate_bps).expect("H264Encoder");
    let mut decoder = H264Decoder::new(ew as u32, eh as u32).expect("H264Decoder");

    let mut nv12 = Vec::new();
    let mut enc_ok = 0usize;
    let mut dec_ok = 0usize;
    let mut total_bytes = 0usize;
    let mut host_total_ms = 0.0f64;
    let mut viewer_total_ms = 0.0f64;

    for i in 0..frames {
        let th = Instant::now();
        let _ = cap.capture(0, true);
        bgra_to_nv12(cap.frame_bgra(), sw * 4, sw, sh, ew, eh, &mut nv12);
        let enc_opt = encoder.encode_nv12(&nv12, i == 0 || i % 30 == 0).expect("encode_nv12");
        host_total_ms += th.elapsed().as_secs_f64() * 1000.0;

        if let Some(enc) = enc_opt {
            enc_ok += 1;
            total_bytes += enc.data.len();

            let tv = Instant::now();
            if let Some(dec) = decoder.decode(&enc.data, ew, eh).expect("decode") {
                let img = nv12_to_color_image(&dec.data, dec.stride, dec.uv_offset_rows, dec.width, dec.height, true);
                assert_eq!(img.pixels.len(), ew * eh);
                dec_ok += 1;
            }
            viewer_total_ms += tv.elapsed().as_secs_f64() * 1000.0;
        }
    }

    let host_avg = host_total_ms / frames as f64;
    let viewer_avg = viewer_total_ms / enc_ok.max(1) as f64;
    let avg_kb = (total_bytes as f64 / enc_ok.max(1) as f64) / 1024.0;
    println!(
        "[STRESS GPU] {:<14} | {}x{} @ {}fps | enc={}/{} dec={}/{} | Host={:.2}ms (~{:.0}fps) | Viewer+CAS={:.2}ms (~{:.0}fps) | avg={:.1}KB/f (~{:.2}Mbps) | '{}'",
        label,
        ew,
        eh,
        fps,
        enc_ok,
        frames,
        dec_ok,
        frames,
        host_avg,
        1000.0 / host_avg.max(0.1),
        viewer_avg,
        1000.0 / viewer_avg.max(0.1),
        avg_kb,
        avg_kb * 8.0 * fps as f64 / 1024.0,
        encoder.name
    );

    assert!(enc_ok >= frames - 5, "{}: too few encoded frames ({}/{})", label, enc_ok, frames);
    assert!(dec_ok >= frames - 6, "{}: too few decoded frames ({}/{})", label, dec_ok, frames);
}

#[test]
fn stress_01_gpu_h264_multi_preset_sustained() {
    unsafe { timeBeginPeriod(1); }
    bench_preset("1080p30 Sharp", 1920, 1080, 30, 7_000_000, 60);
    bench_preset("1080p60 Smooth", 1920, 1080, 60, 9_500_000, 60);
    bench_preset("720p30 4G", 1280, 720, 30, 3_200_000, 60);
    unsafe { timeEndPeriod(1); }
}

/// Consumer NVIDIA cards allow about 8 encoders at once; a leak shows after a few reconnects.
#[test]
fn stress_06_forty_encoders_in_a_row_stay_on_the_same_gpu() {
    let nv12 = vec![128u8; 1280 * 720 * 3 / 2];
    let mut names = Vec::new();
    for _ in 0..40 {
        let mut e = H264Encoder::new(1280, 720, 30, 3_000_000).unwrap();
        assert!(e.encode_nv12(&nv12, true).is_ok());
        names.push(e.name.clone());
    }
    names.dedup();
    println!("[STRESS ENCODER] 40 in a row: {:?}", names);
    assert_eq!(names.len(), 1);
}

/// 4K noise is the slowest thing to encode: no picture may get lost or block the encoder.
#[test]
fn stress_07_slow_4k_pictures_never_stall_the_encoder() {
    let mut e = H264Encoder::new(3840, 2160, 30, 20_000_000).unwrap();
    e.patience = Duration::from_millis(1); // every picture comes late, as on a busy GPU
    let mut seed = 1u32;
    let mut noise = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 24) as u8
    };
    let pics: Vec<Vec<u8>> = (0..3).map(|_| (0..3840 * 2160 * 3 / 2).map(|_| noise()).collect()).collect();
    let (mut out, mut slowest, mut late) = (0, 0, 0);
    for i in 0..90 {
        let t = Instant::now();
        let now = e.encode_nv12(&pics[i % 3], i % 10 == 0).unwrap_or_else(|err| panic!("picture {}: {}", i, err));
        slowest = slowest.max(t.elapsed().as_millis());
        while e.take_late().is_some() {
            out += 1;
            late += 1;
        }
        out += now.is_some() as i32;
    }
    println!("[STRESS 4K] {} of 90 pictures, {} came late, slowest {} ms, {}", out, late, slowest, e.name);
    assert!(out >= 88 && late > 10);
}

/// Changing the quality throws the encoder away at any moment, also in the middle of a picture.
#[test]
fn stress_08_dropping_a_busy_encoder_does_not_crash() {
    let nv12 = vec![90u8; 3840 * 2160 * 3 / 2];
    for i in 0..25 {
        let mut e = H264Encoder::new(3840, 2160, 30, 20_000_000).unwrap();
        e.patience = Duration::from_millis(1);
        for _ in 0..1 + i % 4 {
            let _ = e.encode_nv12(&nv12, true).unwrap();
        }
    }
    println!("[STRESS DROP] 25 busy encoders closed");
}

#[test]
fn stress_02_video_reassembler_packet_loss_and_reorder() {
    let mut reasm = VideoReassembler::new();
    let mut completed = 0usize;
    let mut kf_requests = 0usize;
    let mut seed: u64 = 0xDEADBEEF_CAFEBABE;
    let mut next_rand = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    for fid in 1u32..=200 {
        let is_kf = fid == 1 || fid % 15 == 0;
        let payload_len = if is_kf { 22_000 } else { 5_400 };
        let payload: Vec<u8> = (0..payload_len).map(|i| ((fid as usize + i) % 251) as u8).collect();
        let frag_count = ((payload.len() + VIDEO_FRAG_CHUNK - 1) / VIDEO_FRAG_CHUNK) as u16;
        let flags = if is_kf { VIDEO_FLAG_KEYFRAME } else { 0 };

        std::thread::sleep(Duration::from_millis(3)); // recovery is time based
        // Build shuffled fragment indices + 1 duplicate
        let mut order: Vec<u16> = (0..frag_count).collect();
        for i in (1..order.len()).rev() {
            let j = (next_rand() as usize) % (i + 1);
            order.swap(i, j);
        }
        if !order.is_empty() {
            order.push(order[0]); // duplicate fragment
        }

        // Drop 1 fragment on ~15% of non-keyframes to simulate WAN packet loss!
        let drop_one = !is_kf && (fid % 7 == 0);
        let mut dropped = false;

        for idx in order {
            if drop_one && !dropped && idx == frag_count / 2 {
                dropped = true;
                continue;
            }
            let start = idx as usize * VIDEO_FRAG_CHUNK;
            let end = (start + VIDEO_FRAG_CHUNK).min(payload.len());
            let hdr = VideoFragmentHeader {
                frame_id: fid,
                flags,
                frag_idx: idx,
                frag_count,
                width: 1920,
                height: 1080,
            };
            let (done_opt, ask_kf) = reasm.push_fragment(hdr, &payload[start..end]);
            if ask_kf {
                kf_requests += 1;
            }
            if let Some(frame) = done_opt {
                assert_eq!(frame.frame_id, fid);
                assert_eq!(frame.data, payload, "Reassembled bytes corrupted on frame {}", fid);
                completed += 1;
            }
        }
    }

    println!(
        "[STRESS REASSEMBLER] 200 frames (reorder+dups+15% loss): completed={}, keyframe_recoveries={}, last_frame={}",
        completed,
        kf_requests,
        reasm.last_frame_id()
    );
    assert!(completed >= 50, "Expected healthy recovery after packet loss, got {}", completed);
    assert!(kf_requests >= 1, "Expected keyframe recovery requests on dropped P-frames");
    assert!(reasm.last_frame_id() >= 195, "Expected stream to recover through end of burst");
}

#[test]
fn stress_03_concurrent_8_rooms_e2ee_udp_relay() {
    let relay_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    tune_udp_socket(&relay_sock);
    let relay_addr = relay_sock.local_addr().unwrap();
    relay_sock.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_r = Arc::clone(&stop);

    let relay_thread = std::thread::spawn(move || {
        let mut rooms: HashMap<[u8; 8], (Option<SocketAddr>, Option<SocketAddr>)> = HashMap::new();
        let mut buf = [0u8; 2048];
        while !stop_r.load(Ordering::Relaxed) {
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

    let t0 = Instant::now();
    let mut handles = Vec::new();
    for room_idx in 0..8usize {
        handles.push(std::thread::spawn(move || {
            let sid = format!("stress-room-{}", room_idx);
            let token = derive_relay_token(&sid);
            let host_kp = EphemeralKeypair::generate();
            let viewer_kp = EphemeralKeypair::generate();
            let host_cipher = host_kp.derive_session_cipher(&viewer_kp.public, sid.as_bytes(), true);
            let viewer_cipher = viewer_kp.derive_session_cipher(&host_kp.public, sid.as_bytes(), false);

            let host_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            let viewer_sock = UdpSocket::bind("127.0.0.1:0").unwrap();

            let th = std::thread::spawn(move || {
                establish_udp_peer(
                    host_sock,
                    &host_cipher,
                    &[],
                    true,
                    true,
                    true,
                    Some(RelayConfig { relay_addr, token, is_host: true }),
                    Duration::from_secs(4),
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
                Duration::from_secs(4),
            )
            .unwrap();
            let (host_sock, ch_h, host_cipher) = th.join().unwrap().unwrap();
            assert_eq!(ch_v.link_type, LinkType::Relay);
            assert_eq!(ch_h.link_type, LinkType::Relay);

            viewer_sock.set_read_timeout(Some(Duration::from_millis(600))).unwrap();
            let mut reasm = VideoReassembler::new();
            let mut buf = [0u8; 2048];

            for f in 1u32..=10 {
                let data: Vec<u8> = (0..4500).map(|i| ((room_idx * 31 + f as usize * 17 + i) % 251) as u8).collect();
                send_video_frame_udp(&host_sock, &ch_h, &host_cipher, f, f == 1, 1280, 720, &data).unwrap();

                let mut got = None;
                for _ in 0..24 {
                    if let Ok((n, _)) = viewer_sock.recv_from(&mut buf) {
                        if let Some((_, plain)) = viewer_cipher.decrypt_packet(&buf[..n]) {
                            if let Some((hdr, chunk)) = VideoFragmentHeader::parse(&plain) {
                                let (done, _) = reasm.push_fragment(hdr, chunk);
                                if done.is_some() {
                                    got = done;
                                    break;
                                }
                            }
                        }
                    }
                }
                let frame = got.expect("frame over relay");
                assert_eq!(frame.data, data, "Room {} frame {} cross-talk/corruption", room_idx, f);
            }
        }));
    }

    for h in handles {
        h.join().expect("room worker passed");
    }
    stop.store(true, Ordering::SeqCst);
    let _ = relay_thread.join();
    println!("[STRESS RELAY] 8 concurrent E2EE rooms x 10 fragmented frames (80 frames total) passed in {:.1}ms", t0.elapsed().as_secs_f64() * 1000.0);
}

#[test]
fn stress_04_high_rate_encrypted_input_3000_events() {
    let host_kp = EphemeralKeypair::generate();
    let viewer_kp = EphemeralKeypair::generate();
    let host_cipher = host_kp.derive_session_cipher(&viewer_kp.public, b"stress-3k", true);
    let viewer_cipher = viewer_kp.derive_session_cipher(&host_kp.public, b"stress-3k", false);

    let host_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let viewer_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    tune_udp_socket(&host_sock);
    tune_udp_socket(&viewer_sock);
    let host_addr = host_sock.local_addr().unwrap();
    host_sock.set_read_timeout(Some(Duration::from_millis(300))).unwrap();

    let t0 = Instant::now();
    let mut seq = 1u32;

    for i in 0..2000u32 {
        let pkt = build_mouse_move(((i * 97) % 65536) as u16, ((i * 193) % 65536) as u16);
        viewer_sock.send_to(&viewer_cipher.encrypt_packet(&pkt).unwrap(), host_addr).unwrap();
    }
    for i in 0..300u32 {
        let pkt = build_mouse_button(seq, (i % 5) as u8, i % 2 == 0, 1000, 2000);
        seq += 1;
        for _ in 0..2 {
            viewer_sock.send_to(&viewer_cipher.encrypt_packet(&pkt).unwrap(), host_addr).unwrap();
        }
    }
    let mut expected_wheel: i64 = 0;
    for i in 0..300i32 {
        let dy: i16 = if i % 2 == 0 { 120 } else { -120 };
        expected_wheel += dy as i64;
        let pkt = build_mouse_wheel(seq, 0, dy);
        seq += 1;
        for _ in 0..2 {
            viewer_sock.send_to(&viewer_cipher.encrypt_packet(&pkt).unwrap(), host_addr).unwrap();
        }
    }
    for _ in 0..100 {
        for &vk in &[0x11u16, 0x10u16, 0x43u16] {
            let p_dn = build_key_event(seq, vk, 0, false, false);
            seq += 1;
            for _ in 0..2 {
                viewer_sock.send_to(&viewer_cipher.encrypt_packet(&p_dn).unwrap(), host_addr).unwrap();
            }
        }
        for &vk in &[0x43u16, 0x10u16, 0x11u16] {
            let p_up = build_key_event(seq, vk, 0, true, false);
            seq += 1;
            for _ in 0..2 {
                viewer_sock.send_to(&viewer_cipher.encrypt_packet(&p_up).unwrap(), host_addr).unwrap();
            }
        }
    }
    // Leave Ctrl+Shift+C held at abrupt disconnect
    for &vk in &[0x11u16, 0x10u16, 0x43u16] {
        let p_dn = build_key_event(seq, vk, 0, false, false);
        seq += 1;
        for _ in 0..2 {
            viewer_sock.send_to(&viewer_cipher.encrypt_packet(&p_dn).unwrap(), host_addr).unwrap();
        }
    }

    let mut seen: VecDeque<u32> = VecDeque::with_capacity(256);
    let mut moves = 0usize;
    let mut buttons = 0usize;
    let mut wheels = 0usize;
    let mut wheel_sum: i64 = 0;
    let mut keys = 0usize;
    let mut held: HashSet<u16> = HashSet::new();
    let mut buf = [0u8; 2048];

    while let Ok((n, _)) = host_sock.recv_from(&mut buf) {
        let (_, plain) = host_cipher.decrypt_packet(&buf[..n]).expect("valid AEAD");
        match plain[0] {
            OP_MOUSE_MOVE => moves += 1,
            OP_MOUSE_BUTTON => {
                let s = u32::from_le_bytes([plain[1], plain[2], plain[3], plain[4]]);
                if !seen.contains(&s) {
                    seen.push_back(s);
                    if seen.len() > 256 { seen.pop_front(); }
                    buttons += 1;
                }
            }
            OP_MOUSE_WHEEL => {
                let s = u32::from_le_bytes([plain[1], plain[2], plain[3], plain[4]]);
                if !seen.contains(&s) {
                    seen.push_back(s);
                    if seen.len() > 256 { seen.pop_front(); }
                    wheels += 1;
                    wheel_sum += i16::from_le_bytes([plain[7], plain[8]]) as i64;
                }
            }
            OP_KEY_EVENT => {
                let s = u32::from_le_bytes([plain[1], plain[2], plain[3], plain[4]]);
                if !seen.contains(&s) {
                    seen.push_back(s);
                    if seen.len() > 256 { seen.pop_front(); }
                    keys += 1;
                    let vk = u16::from_le_bytes([plain[5], plain[6]]);
                    if (plain[9] & KEY_FLAG_UP) != 0 {
                        held.remove(&vk);
                    } else {
                        held.insert(vk);
                    }
                }
            }
            _ => {}
        }
    }

    println!(
        "[STRESS INPUT] {:.1}ms | moves={} clicks={} wheels={} (sum={}) keys={} held_caught={:?}",
        t0.elapsed().as_secs_f64() * 1000.0,
        moves,
        buttons,
        wheels,
        wheel_sum,
        keys,
        held
    );
    assert_eq!(moves, 2000);
    assert_eq!(buttons, 300);
    assert_eq!(wheels, 300);
    assert_eq!(wheel_sum, expected_wheel);
    assert_eq!(keys, 603);
    assert!(held.contains(&0x11) && held.contains(&0x10) && held.contains(&0x43));
}

#[test]
fn stress_05_live_e2e_p2p_rapid_preset_switching_and_cas_toggle() {
    let id9 = random_id9();
    let pass = random_pass6();
    let host = HostController::start(id9.clone(), pass.clone(), "http://127.0.0.1:1".to_string(), 0);
    std::thread::sleep(Duration::from_millis(120));

    let viewer = ViewerSession::connect(
        id9,
        pass,
        "http://127.0.0.1:1".to_string(),
        Some((0, 1920, 30, 7000)),
        true,
        false,
        eframe::egui::Context::default(),
    );

    let deadline = Instant::now() + Duration::from_secs(12);
    let mut frames = 0usize;
    let mut dims_seen: Vec<(usize, usize)> = Vec::new();
    let mut stage = 0u8;

    while Instant::now() < deadline && frames < 24 {
        if let Some(frame) = viewer.take_latest_frame() {
            frames += 1;
            let d = (frame.width, frame.height);
            if dims_seen.last().copied() != Some(d) {
                dims_seen.push(d);
            }
            if frames == 5 && stage == 0 {
                viewer.send_config(0, 1280, 30, 3200);
                viewer.set_sharpen(false);
                stage = 1;
            } else if frames == 12 && stage == 1 {
                viewer.send_config(0, 1920, 60, 9500);
                viewer.set_sharpen(true);
                stage = 2;
            } else if frames == 18 && stage == 2 {
                viewer.request_keyframe();
                stage = 3;
            }
        }
        std::thread::sleep(Duration::from_millis(12));
    }

    let tel = viewer.telemetry();
    let snap = host.snapshot();
    println!(
        "[STRESS LIVE E2E] frames={} dims_transitions={:?} link='{}' enc='{}' ping={}ms host_connected={}",
        frames, dims_seen, tel.link_label, tel.encoder_name, tel.ping_ms, snap.connected
    );

    viewer.disconnect();
    host.disconnect_active_viewer();
    drop(viewer);
    drop(host);

    assert!(frames >= 20, "Expected >=20 live frames across preset switches, got {}", frames);
    assert!(dims_seen.len() >= 2, "Expected resolution switch transitions, got {:?}", dims_seen);
}

/// How sharp does small text arrive? QRS_TEXT=<3840x2160 raw BGRA> QRS_OUT=<folder>
/// cargo test --release text_sharpness -- --ignored --nocapture
#[test]
#[ignore]
fn text_sharpness_per_quality() {
    let src = std::fs::read(std::env::var("QRS_TEXT").unwrap()).unwrap();
    let out = std::env::var("QRS_OUT").unwrap();
    for (w, kbps) in [(1920usize, 7000u32), (2560, 10500), (2560, 14000), (3840, 14000), (3840, 20000)] {
        let h = w * 9 / 16 & !1;
        let mut nv = Vec::new();
        let t = Instant::now();
        for _ in 0..5 {
            bgra_to_nv12(&src, 3840 * 4, 3840, 2160, w, h, &mut nv);
        }
        let conv = t.elapsed().as_secs_f64() * 200.0;
        let mut enc = H264Encoder::new(w as u32, h as u32, 30, kbps * 1000).unwrap();
        let mut dec = H264Decoder::new(w as u32, h as u32).unwrap();
        let mut line = String::new();
        let mut enc_ms = 0.0;
        for i in 0..24 {
            let t = Instant::now();
            let e = enc.encode_nv12(&nv, i == 0).unwrap().unwrap();
            enc_ms += t.elapsed().as_secs_f64() * 1000.0;
            let Some(d) = dec.decode(&e.data, w, h).unwrap() else { continue };
            let mut se = 0f64;
            for y in 0..h * 7 / 10 {
                for x in 0..w {
                    let a = nv[y * w + x] as f64 - d.data[y * d.stride + x] as f64;
                    se += a * a;
                }
            }
            let psnr = 10.0 * (255.0f64 * 255.0 / (se / (w * (h * 7 / 10)) as f64).max(1e-9)).log10();
            if [0, 1, 2, 4, 8, 16, 23].contains(&i) {
                line += &format!(" #{}:{:.1}dB/{}KB", i, psnr, e.data.len() / 1024);
            }
            if i == 1 || i == 23 {
                let img = nv12_to_color_image(&d.data, d.stride, d.uv_offset_rows, w, h, false);
                let mut ppm = format!("P6 {} {} 255\n", w, h).into_bytes();
                ppm.extend(img.pixels.iter().flat_map(|p| [p.r(), p.g(), p.b()]));
                std::fs::write(format!("{}/q_{}_{}_{}.ppm", out, w, kbps, i), ppm).unwrap();
            }
        }
        println!("[TEXT] {}x{} {} kbps | convert {:.1} ms, encode {:.1} ms |{}", w, h, kbps, conv, enc_ms / 24.0, line);
    }
}

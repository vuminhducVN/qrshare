//! Stress tests that simulate what really breaks in the field: packet loss, delay,
//! dropped uploads, quick reconnects, big clipboards.
use crate::remote::crypto::{random_id9, random_pass6, EphemeralKeypair};
use crate::remote::host::HostController;
use crate::remote::input;
use crate::remote::protocol::*;
use crate::remote::transport::{
    recv_wait, send_frame_fragments, test_loss, tune_udp_socket, PeerChannel, SentCache, SentFrame, VideoReassembler,
};
use crate::remote::viewer::{Trouble, ViewerSession, ViewerState};
use std::collections::BinaryHeap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn hit(&mut self, permille: u64) -> bool {
        self.next() % 1000 < permille
    }
}

/// UDP middle-man: every packet is delayed by `delay` and dropped with `loss_permille`.
pub(crate) fn lossy_proxy(a: SocketAddr, b: SocketAddr, loss_permille: u64, delay: Duration, stop: Arc<AtomicBool>) -> SocketAddr {
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    tune_udp_socket(&sock);
    let addr = sock.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut q: BinaryHeap<std::cmp::Reverse<(Instant, u64, SocketAddr, Vec<u8>)>> = BinaryHeap::new();
        let mut n = 0u64;
        let mut buf = [0u8; 4096];
        while !stop.load(Ordering::Relaxed) {
            if let Some((len, src)) = recv_wait(&sock, &mut buf, Duration::from_millis(1)) {
                let dst = if src == a { b } else { a };
                if !rng.hit(loss_permille) {
                    n += 1;
                    q.push(std::cmp::Reverse((Instant::now() + delay, n, dst, buf[..len].to_vec())));
                }
            }
            while let Some(std::cmp::Reverse(top)) = q.peek() {
                if top.0 > Instant::now() {
                    break;
                }
                let std::cmp::Reverse((_, _, dst, data)) = q.pop().unwrap();
                let _ = sock.send_to(&data, dst);
            }
        }
    });
    addr
}

struct NetResult {
    shown: u32,
    worst_freeze_ms: u128,
    kf: u32,
    resent: u32,
}

/// 10 seconds of 30 fps video over a bad line, through the same building blocks the app uses.
/// `resend` = false behaves like a version 2.0 host.
fn video_over(loss: u64, delay_ms: u64, resend: bool) -> NetResult {
    let hk = EphemeralKeypair::generate();
    let vk = EphemeralKeypair::generate();
    let hc = hk.derive_session_cipher(&vk.public, b"net", true);
    let vc = vk.derive_session_cipher(&hk.public, b"net", false);
    let hs = UdpSocket::bind("127.0.0.1:0").unwrap();
    let vs = UdpSocket::bind("127.0.0.1:0").unwrap();
    tune_udp_socket(&hs);
    tune_udp_socket(&vs);
    let stop = Arc::new(AtomicBool::new(false));
    let px = lossy_proxy(hs.local_addr().unwrap(), vs.local_addr().unwrap(), loss, Duration::from_millis(delay_ms), stop.clone());
    let (hp, vp) = (PeerChannel::direct(px), PeerChannel::direct(px));
    let stop_h = stop.clone();
    let host = std::thread::spawn(move || {
        let mut cache = SentCache::default();
        let (mut want_kf, mut kf, mut resent) = (true, 0, 0);
        let mut buf = [0u8; 4096];
        for fid in 1..=330u32 {
            let t = Instant::now();
            if fid <= 300 {
                let is_keyframe = std::mem::take(&mut want_kf);
                kf += is_keyframe as u32;
                let data = vec![(fid % 251) as u8; if is_keyframe { 110_000 } else { 19_000 }];
                let f = Arc::new(SentFrame { frame_id: fid, is_keyframe, width: 1920, height: 1080, data });
                cache.add(f.clone());
                send_frame_fragments(&hs, &hp, &hc, &f, None, Some(40_000_000)).unwrap();
            }
            while let Some(left) = Duration::from_millis(33).checked_sub(t.elapsed()) {
                let Some((n, _)) = recv_wait(&hs, &mut buf, left) else { continue };
                let Some((_, p)) = hc.decrypt_packet(&buf[..n]) else { continue };
                match p[0] {
                    OP_REQUEST_KEYFRAME => want_kf = true,
                    OP_NACK => {
                        let (id, mut list) = parse_nack(&p).unwrap();
                        if let Some(f) = cache.get(id) {
                            if list.is_empty() {
                                list = (0..f.frag_count() as u16).collect();
                            }
                            resent += list.len() as u32;
                            send_frame_fragments(&hs, &hp, &hc, &f, Some(&list), None).unwrap();
                        }
                    }
                    _ => {}
                }
            }
        }
        stop_h.store(true, Ordering::SeqCst);
        (kf, resent)
    });
    let mut r = VideoReassembler::new();
    r.set_retransmit(resend);
    r.set_rtt_ms(delay_ms as u32 * 2);
    let (mut shown, mut last, mut worst, mut last_id) = (0u32, Instant::now(), 0u128, 0u32);
    let mut buf = [0u8; 4096];
    let ask = |p: &[u8]| {
        let _ = vp.send(&vs, &vc.encrypt_packet(p).unwrap());
    };
    while !stop.load(Ordering::Relaxed) {
        for n in r.take_nacks() {
            ask(&n);
        }
        let mut kf = r.poll_stuck();
        if let Some((n, _)) = recv_wait(&vs, &mut buf, Duration::from_millis(5)) {
            let Some((_, p)) = vc.decrypt_packet(&buf[..n]) else { continue };
            if let Some((h, c)) = VideoFragmentHeader::parse(&p) {
                let (mut f, k) = r.push_fragment(h, c);
                kf |= k;
                while let Some(done) = f {
                    assert!(done.frame_id > last_id, "frames must come out in order");
                    assert!(done.is_keyframe || done.frame_id == last_id + 1, "a hole before a P-frame shows garbage");
                    assert!(done.data.iter().all(|b| *b == (done.frame_id % 251) as u8));
                    last_id = done.frame_id;
                    shown += 1;
                    worst = worst.max(last.elapsed().as_millis());
                    last = Instant::now();
                    f = r.pop_ready();
                }
            }
        }
        if kf {
            ask(&build_request_keyframe(0));
        }
    }
    let (kf, resent) = host.join().unwrap();
    NetResult { shown, worst_freeze_ms: worst, kf, resent }
}

#[test]
fn net_01_video_on_bad_network() {
    let _one = NET.lock().unwrap_or_else(|e| e.into_inner());
    crate::precise_timers(); // as in the app
    // loss (per mille), one-way delay, at least shown, longest freeze allowed
    for (loss, delay, min_shown, max_freeze) in [(0u64, 5u64, 300, 120), (10, 20, 297, 300), (30, 25, 295, 400), (80, 30, 280, 700), (150, 40, 220, 1500)] {
        let r = video_over(loss, delay, true);
        println!(
            "[NET VIDEO] loss={:>4.1}% rtt={:>2}ms -> shown {}/300, worst freeze {} ms, keyframes {}, fragments resent {}",
            loss as f32 / 10.0, delay * 2, r.shown, r.worst_freeze_ms, r.kf, r.resent
        );
        assert!(r.shown >= min_shown && r.worst_freeze_ms <= max_freeze, "loss {} per mille", loss);
    }
    let r = video_over(10, 20, false);
    println!("[NET VIDEO] loss= 1.0% with a 2.0 host (cannot resend) -> shown {}/300, worst freeze {} ms", r.shown, r.worst_freeze_ms);
    assert!(r.shown >= 48, "not worse than before");
}

static NET: std::sync::Mutex<()> = std::sync::Mutex::new(());
const NOWHERE: &str = "http://127.0.0.1:1";

fn open_viewer(id9: &str, pass: &str) -> ViewerSession {
    ViewerSession::connect(id9.into(), pass.into(), NOWHERE.into(), Some((0, 1280, 30, 3200)), false, false, eframe::egui::Context::default())
}

fn wait_for(limit_ms: u64, mut ok: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(limit_ms) {
        if ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    ok()
}

#[test]
fn net_02_quick_reconnects() {
    let _one = NET.lock().unwrap_or_else(|e| e.into_inner());
    let (id9, pass) = (random_id9(), random_pass6());
    let host = HostController::start(id9.clone(), pass.clone(), NOWHERE.into(), 0);
    std::thread::sleep(Duration::from_millis(150));
    let mut slowest = 0;
    for i in 0..15 {
        let t = Instant::now();
        let v = open_viewer(&id9, &pass);
        assert!(wait_for(6000, || v.telemetry().state == ViewerState::Connected), "#{} {:?}", i, v.telemetry());
        assert!(wait_for(4000, || v.take_latest_frame().is_some()), "#{} connected but no picture", i);
        slowest = slowest.max(t.elapsed().as_millis());
        std::thread::sleep(Duration::from_millis(150));
        assert!(host.snapshot().connected, "#{} the previous session overwrote the status", i);
        if i % 2 == 0 {
            std::mem::forget(v); // window killed / network cut: no goodbye packet
        } else {
            v.disconnect();
        }
    }
    println!("[RECONNECT] 15 times in a row ok, slowest to first picture {} ms", slowest);
}

/// A request the phone sent before it changed networks arrives after the newer one.
#[test]
fn net_08_late_request_does_not_kill_the_running_session() {
    use crate::remote::crypto::b64_encode;
    use crate::remote::signaling::{now_unix_sec, send_lan_offer, ConnectionOffer, OfferReply};
    let _one = NET.lock().unwrap_or_else(|e| e.into_inner());
    let (id9, pass) = (random_id9(), random_pass6());
    let host = HostController::start(id9.clone(), pass.clone(), NOWHERE.into(), 0);
    std::thread::sleep(Duration::from_millis(150));
    let v = open_viewer(&id9, &pass);
    assert!(wait_for(6000, || v.take_latest_frame().is_some()));
    let offer = |name: &str, age: u64| ConnectionOffer {
        session_id: format!("s{}_{}", now_unix_sec() - age, random_id9()),
        viewer_name: name.into(),
        viewer_pub_b64: b64_encode(&EphemeralKeypair::generate().public),
        viewer_endpoints: vec!["127.0.0.1:9".into()],
        viewer_symmetric_nat: false,
        timestamp_sec: now_unix_sec() - age,
    };
    let me = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "QRShare-Viewer".into());
    assert!(matches!(send_lan_offer(&id9, &pass, &offer(&me, 9)), OfferReply::Nothing));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(v.telemetry().state, ViewerState::Connected);
    assert!(host.snapshot().connected);
    // Somebody else with the password still takes over.
    assert!(matches!(send_lan_offer(&id9, &pass, &offer("another phone", 9)), OfferReply::Answer(_)));
    assert!(wait_for(3000, || v.telemetry().state == ViewerState::Disconnected));
}

#[test]
fn net_03_wrong_password_is_reported_at_once_and_guessing_is_blocked() {
    let _one = NET.lock().unwrap_or_else(|e| e.into_inner());
    let (id9, pass) = (random_id9(), "482913".to_string());
    let _host = HostController::start(id9.clone(), pass.clone(), NOWHERE.into(), 0);
    std::thread::sleep(Duration::from_millis(150));
    let t = Instant::now();
    let v = open_viewer(&id9, "000000");
    assert!(wait_for(3000, || v.telemetry().state == ViewerState::Error));
    println!("[PASSWORD] wrong password reported after {} ms", t.elapsed().as_millis());
    assert_eq!(v.telemetry().trouble, Trouble::WrongPassword);
    let v = open_viewer(&id9, &pass);
    assert!(wait_for(4000, || v.telemetry().state == ViewerState::Connected), "a typo must not lock anyone out");
    v.disconnect();
    let mut locked = 0;
    for n in 1..=12 {
        let v = open_viewer(&id9, &format!("{:06}", n));
        assert!(wait_for(3000, || v.telemetry().state == ViewerState::Error));
        locked += (v.telemetry().trouble == Trouble::LockedOut) as u32;
    }
    println!("[PASSWORD] 12 guesses in a row, {} refused without checking", locked);
    assert!(locked >= 6);
}

/// The complete app path (host + viewer) with packets thrown away in both directions.
#[test]
fn net_04_typing_clicking_and_clipboard_with_loss() {
    let _one = NET.lock().unwrap_or_else(|e| e.into_inner());
    let (id9, pass) = (random_id9(), random_pass6());
    let _host = HostController::start(id9.clone(), pass.clone(), NOWHERE.into(), 0);
    std::thread::sleep(Duration::from_millis(150));
    for loss in [0u32, 50, 200] {
        input::test_sink::LOG.lock().unwrap().clear();
        test_loss::PERMILLE.store(0, Ordering::SeqCst);
        let v = open_viewer(&id9, &pass);
        assert!(wait_for(6000, || v.take_latest_frame().is_some()), "{:?}", v.telemetry());
        std::thread::sleep(Duration::from_millis(400)); // both sides know each other's features
        test_loss::PERMILLE.store(loss, Ordering::SeqCst);

        let t = Instant::now();
        for i in 0..400u32 {
            let vk = 0x41 + (i % 26) as u16;
            v.send_key_event(vk, 0x1E, false, false);
            v.send_key_event(vk, 0x1E, true, false);
            if i % 10 == 0 {
                v.send_mouse_button(MOUSE_LEFT, true, 100, 100);
                v.send_mouse_button(MOUSE_LEFT, false, 100, 100);
                std::thread::sleep(Duration::from_millis(4));
            }
        }
        for u in "Tiếng Việt 😀".encode_utf16() {
            v.send_utf16_unit(u);
        }
        let text = format!("loss {} — {}", loss, "Đoạn văn bản dài có dấu. ".repeat(2000));
        input::fake_clip::put(0, &text);
        assert!(wait_for(15000, || input::fake_clip::BOARDS.lock().unwrap()[1].1 == text), "clipboard to host, loss {}", loss);
        let back = format!("back {} {}", loss, "ngược lại ".repeat(3000));
        input::fake_clip::put(1, &back);
        assert!(wait_for(15000, || input::fake_clip::BOARDS.lock().unwrap()[0].1 == back), "clipboard to viewer, loss {}", loss);

        let log = input::test_sink::LOG.lock().unwrap().clone();
        let keys: Vec<(u16, bool)> = log
            .iter()
            .filter(|l| l.starts_with("key") && !l.contains("vk=00"))
            .map(|l| (u16::from_str_radix(&l[7..9], 16).unwrap(), l.ends_with("fl=2")))
            .collect();
        let want: Vec<(u16, bool)> = (0..400u32).flat_map(|i| [(0x41 + (i % 26) as u16, false), (0x41 + (i % 26) as u16, true)]).collect();
        assert_eq!(keys, want, "every key exactly once and in order, loss {}", loss);
        let units: Vec<u16> = log.iter().filter(|l| l.contains("vk=00") && l.ends_with("fl=4")).map(|l| u16::from_str_radix(l.split("sc=").nth(1).unwrap().split(' ').next().unwrap(), 16).unwrap()).collect();
        assert_eq!(String::from_utf16(&units).unwrap(), "Tiếng Việt 😀");
        assert_eq!(log.iter().filter(|l| l.starts_with("mouse") && l.ends_with("fl=C003")).count(), 40);
        println!("[INPUT] loss {:>4.1}%: 800 key events, 80 clicks, Vietnamese text and 2 long clipboards all correct in {} ms", loss as f32 / 10.0, t.elapsed().as_millis());
        test_loss::PERMILLE.store(0, Ordering::SeqCst);
        v.disconnect();
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn net_05_keys_do_not_stay_pressed_when_the_viewer_vanishes() {
    let _one = NET.lock().unwrap_or_else(|e| e.into_inner());
    let (id9, pass) = (random_id9(), random_pass6());
    let _host = HostController::start(id9.clone(), pass.clone(), NOWHERE.into(), 0);
    std::thread::sleep(Duration::from_millis(150));
    let v = open_viewer(&id9, &pass);
    assert!(wait_for(6000, || v.take_latest_frame().is_some()));
    input::test_sink::LOG.lock().unwrap().clear();
    v.send_key_event(0xA2, 0x1D, false, false);
    v.send_mouse_button(MOUSE_LEFT, true, 5, 5);
    std::thread::sleep(Duration::from_millis(300));
    v.disconnect();
    assert!(wait_for(3000, || {
        let l = input::test_sink::LOG.lock().unwrap();
        l.iter().any(|x| x == "key vk=A2 sc=1D fl=2") && l.iter().any(|x| x.starts_with("mouse") && x.ends_with("fl=C005"))
    }));
}

pub(crate) fn http_state() -> (crate::S, u16, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("qrs_test_{}", random_id9()));
    std::fs::create_dir_all(&dir).unwrap();
    let (st, port) = crate::test_state(dir.clone());
    (st, port, dir)
}

fn post_chunk(port: u16, tok: &str, id: &str, name: &str, off: u64, total: u64, body: &[u8], cut_at: Option<usize>) -> Option<String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(s, "POST /{}/up?u={}&o={}&t={} HTTP/1.1\r\nHost: x\r\nX-Name: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", tok, id, off, total, name, body.len()).ok()?;
    match cut_at {
        Some(n) => {
            s.write_all(&body[..n]).ok()?;
            s.flush().ok()?;
            std::thread::sleep(Duration::from_millis(50));
            drop(s);
            None
        }
        None => {
            s.write_all(body).ok()?;
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            Some(out)
        }
    }
}

#[test]
fn net_06_uploads_survive_a_bad_phone_connection() {
    let (st, port, dir) = http_state();
    let tok = st.lock().unwrap().token.clone();
    let body: Vec<u8> = (0..3_000_000u32).map(|i| (i % 249) as u8).collect();
    let total = body.len() as u64;
    let done = |r: &Option<String>| r.as_deref().unwrap_or("").contains("\"done\":true");

    // Dropped in the middle, then sent again.
    post_chunk(port, &tok, "abc123", "phim.mp4", 0, total, &body, Some(1_200_000));
    assert!(wait_for(3000, || st.lock().unwrap().ups["abc123"].got() == 0), "half a chunk must not count");
    let r = post_chunk(port, &tok, "abc123", "phim.mp4", 0, total, &body, None);
    assert!(done(&r), "{:?}", r);
    assert_eq!(std::fs::read(dir.join("phim.mp4")).unwrap(), body);

    // 12 files with the same name, three chunks each, out of order, every first try dropped.
    let hs: Vec<_> = (0..12)
        .map(|n| {
            let (tok, body) = (tok.clone(), body.clone());
            std::thread::spawn(move || {
                let id = format!("multi{}", n);
                let mut ok = false;
                for c in [2usize, 0, 1] {
                    let part = &body[c * 1_000_000..(c + 1) * 1_000_000];
                    post_chunk(port, &tok, &id, "%E1%BA%A3nh%20c%C6%B0%E1%BB%9Bi.jpg", (c * 1_000_000) as u64, 3_000_000, part, Some(300_000 + n * 1000));
                    let r = post_chunk(port, &tok, &id, "%E1%BA%A3nh%20c%C6%B0%E1%BB%9Bi.jpg", (c * 1_000_000) as u64, 3_000_000, part, None);
                    ok |= r.unwrap_or_default().contains("\"done\":true");
                }
                assert!(ok);
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let same = std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("ảnh cưới")).collect::<Vec<_>>();
    assert_eq!(same.len(), 12);
    assert!(same.iter().all(|e| std::fs::read(e.path()).unwrap() == body));

    // Empty file, nasty name, folder changed while uploading, cancel.
    assert!(done(&post_chunk(port, &tok, "empty", "..%2F..%2Frong.txt", 0, 0, &[], None)));
    assert!(dir.join("rong.txt").exists());
    post_chunk(port, &tok, "moved", "a.bin", 0, 20, &[1; 10], None);
    let other = dir.join("noi khac");
    st.lock().unwrap().recv_dir = other.clone();
    assert!(done(&post_chunk(port, &tok, "moved", "a.bin", 10, 20, &[2; 10], None)));
    assert!(dir.join("a.bin").exists());
    post_chunk(port, &tok, "stop", "b.bin", 0, 20, &[1; 10], None);
    crate::remove_upload(&st, "stop");
    let r = post_chunk(port, &tok, "stop", "b.bin", 10, 20, &[1; 10], None).unwrap();
    assert!(r.starts_with("HTTP/1.1 410"), "{}", r);
    assert!(wait_for(2000, || std::fs::read_dir(&other).map(|d| d.count()).unwrap_or(0) == 0), "leftovers of a cancelled upload");
    println!("[UPLOAD] dropped chunks, 12 parallel files, odd names, folder change and cancel ok");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn net_07_config_file_survives_two_writers() {
    use crate::remote::config::RemoteConfig;
    let id = RemoteConfig::load_or_create().my_id9;
    let hs: Vec<_> = (0..4)
        .map(|n| {
            let id = id.clone();
            std::thread::spawn(move || {
                for i in 0..150 {
                    let mut c = RemoteConfig::load_or_create();
                    assert_eq!(c.my_id9, id, "this PC's ID changed");
                    c.record_peer(&format!("{:09}", n * 1000 + i), "PC");
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
}

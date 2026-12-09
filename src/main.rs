#![windows_subsystem = "windows"]

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::UdpSocket;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod zipstream;

use serde_json::json;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::IconExtWindows;
use tao::window::WindowBuilder;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use wry::{DragDropEvent, WebViewBuilder};

const APP_HTML: &str = include_str!("../ui/app.html");
const PHONE_HTML: &str = include_str!("../ui/phone.html");
const GONE_HTML: &str = "<!DOCTYPE html><html lang=vi><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'><body style='font-family:system-ui;text-align:center;padding:60px 20px;color:#1d1d1f'><h2>Link không còn dùng được</h2><p style='color:#86868b'>Quét lại mã QR mới trên máy tính.</p><h2 style='margin-top:40px'>This link has expired</h2><p style='color:#86868b'>Scan the new QR code on the computer.</p></body></html>";
const NO_WIN: u32 = 0x0800_0000;
const API: &str = "https://qrshare.site/api";
const CF_URL: &str = "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe";

enum UserEvent {
    Pick(&'static str),
    Js(String),
}

enum Tun {
    Off,
    Downloading,
    Starting,
    On(String),
    Err(String),
}

struct Item {
    id: u32,
    path: PathBuf,
    name: String,
    size: u64,
    dir: bool,
}

struct Up {
    name: String,
    total: u64,
    got: u64,
    done: bool,
    part: PathBuf,
    fin: Option<PathBuf>,
    offs: HashSet<u64>,
}

struct St {
    token: String,
    admin: String,
    port: u16,
    pc: String,
    items: Vec<Item>,
    next_id: u32,
    recv_dir: PathBuf,
    ups: HashMap<String, Up>,
    ups_order: Vec<String>,
    tun: Tun,
    tun_gen: u64,
    tun_child: Option<Child>,
    clients: HashMap<String, Instant>,
    lang: String,
}

type S = Arc<Mutex<St>>;
type Px = Arc<Mutex<EventLoopProxy<UserEvent>>>;

fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("QRShare")
}

fn default_recv() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    home.join("Downloads").join("QR Share")
}

fn rand_str(n: usize) -> String {
    const A: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789";
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("rng");
    b.iter().map(|x| A[*x as usize % A.len()] as char).collect()
}

/// Every child process (cloudflared, WebView2) dies with us, even on crash.
fn kill_children_on_exit() {
    use windows_sys::Win32::System::JobObjects::*;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        AssignProcessToJobObject(job, GetCurrentProcess());
    }
}

fn main() {
    let dd = data_dir();
    let _ = fs::create_dir_all(&dd);
    kill_children_on_exit();
    std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", dd.join("wv2"));

    let token = fs::read_to_string(dd.join("token.txt"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| s.len() >= 10 && s.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| {
            let t = rand_str(12);
            let _ = fs::write(dd.join("token.txt"), &t);
            t
        });
    let recv_dir = fs::read_to_string(dd.join("recv.txt"))
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(default_recv);

    let (server, port) = bind();
    let admin = rand_str(32);
    #[cfg(feature = "devtest")]
    let _ = fs::write(dd.join("devtest_admin.txt"), format!("{}:{}", port, admin));
    let st: S = Arc::new(Mutex::new(St {
        token,
        admin: admin.clone(),
        port,
        pc: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into()),
        items: vec![],
        next_id: 1,
        recv_dir,
        ups: HashMap::new(),
        ups_order: vec![],
        tun: Tun::Off,
        tun_gen: 0,
        tun_child: None,
        clients: HashMap::new(),
        lang: "vi".into(),
    }));

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    {
        let st = st.clone();
        let px: Px = Arc::new(Mutex::new(proxy.clone()));
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                let st = st.clone();
                let px = px.clone();
                std::thread::spawn(move || handle(&st, &px, req));
            }
        });
    }

    let window = WindowBuilder::new()
        .with_title("QR Share")
        .with_inner_size(LogicalSize::new(880.0, 580.0))
        .with_min_inner_size(LogicalSize::new(740.0, 500.0))
        .with_window_icon(tao::window::Icon::from_resource(1, None).ok())
        .build(&event_loop)
        .expect("window");

    let url = format!("http://127.0.0.1:{}/a/{}/", port, admin);
    let st2 = st.clone();
    let px2 = proxy.clone();
    let webview = WebViewBuilder::new()
        .with_url(&url)
        .with_drag_drop_handler(move |e| {
            match e {
                DragDropEvent::Enter { .. } => {
                    let _ = px2.send_event(UserEvent::Js("dragHL(true)".into()));
                }
                DragDropEvent::Leave => {
                    let _ = px2.send_event(UserEvent::Js("dragHL(false)".into()));
                }
                DragDropEvent::Drop { paths, .. } => {
                    add_paths(&st2, paths);
                    let _ = px2.send_event(UserEvent::Js("dragHL(false);showSend();refresh()".into()));
                }
                _ => {}
            }
            true
        })
        .build(&window)
        .expect("webview");

    event_loop.run(move |event, _, cf| {
        *cf = ControlFlow::Wait;
        match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                tunnel_stop(&st);
                *cf = ControlFlow::Exit;
            }
            Event::UserEvent(UserEvent::Js(s)) => {
                let _ = webview.evaluate_script(&s);
            }
            Event::UserEvent(UserEvent::Pick(kind)) => {
                let en = st.lock().unwrap().lang == "en";
                let tr = |vi: &'static str, e: &'static str| if en { e } else { vi };
                match kind {
                    "files" => {
                        if let Some(v) = rfd::FileDialog::new().set_title(tr("Chọn file để gửi", "Choose files to send")).set_parent(&window).pick_files() {
                            add_paths(&st, v);
                        }
                    }
                    "dir" => {
                        if let Some(p) = rfd::FileDialog::new().set_title(tr("Chọn thư mục để gửi", "Choose a folder to send")).set_parent(&window).pick_folder() {
                            add_paths(&st, vec![p]);
                        }
                    }
                    "recv" => {
                        if let Some(p) = rfd::FileDialog::new().set_title(tr("Chọn nơi lưu file nhận", "Choose where to save received files")).set_parent(&window).pick_folder() {
                            let _ = fs::write(data_dir().join("recv.txt"), p.to_string_lossy().as_bytes());
                            st.lock().unwrap().recv_dir = p;
                        }
                    }
                    _ => {}
                }
                let _ = webview.evaluate_script("refresh()");
            }
            _ => {}
        }
    });
}

fn bind() -> (Server, u16) {
    for p in 8686..8700u16 {
        if let Ok(s) = Server::http(("0.0.0.0", p)) {
            return (s, p);
        }
    }
    let s = Server::http(("0.0.0.0", 0)).expect("bind");
    let p = s.server_addr().to_ip().map(|a| a.port()).unwrap_or(0);
    (s, p)
}

fn add_paths(st: &S, paths: Vec<PathBuf>) {
    for p in paths {
        let Ok(md) = fs::metadata(&p) else { continue };
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string_lossy().to_string());
        let id = {
            let mut s = st.lock().unwrap();
            if s.items.iter().any(|i| i.path == p) {
                continue;
            }
            let id = s.next_id;
            s.next_id += 1;
            s.items.push(Item { id, path: p.clone(), name, size: if md.is_dir() { 0 } else { md.len() }, dir: md.is_dir() });
            id
        };
        if md.is_dir() {
            let st = st.clone();
            std::thread::spawn(move || {
                let size = dir_size(&p);
                if let Some(i) = st.lock().unwrap().items.iter_mut().find(|i| i.id == id) {
                    i.size = size;
                }
            });
        }
    }
}

fn dir_size(p: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(p) else { return 0 };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(_) => e.metadata().map(|m| m.len()).unwrap_or(0),
            Err(_) => 0,
        })
        .sum()
}

fn lan_ip() -> Option<String> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    let ip = s.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        None
    } else {
        Some(ip.to_string())
    }
}

fn qr_svg(text: &str) -> String {
    match qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::M) {
        Ok(c) => c
            .render::<qrcode::render::svg::Color>()
            .quiet_zone(false)
            .min_dimensions(220, 220)
            .dark_color(qrcode::render::svg::Color("#1d1d1f"))
            .light_color(qrcode::render::svg::Color("#ffffff"))
            .build(),
        Err(_) => String::new(),
    }
}

// ---------- HTTP helpers ----------

fn hdr(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

fn send(req: Request, code: u16, ctype: &str, body: String) {
    let r = Response::from_string(body)
        .with_status_code(code)
        .with_header(hdr("Content-Type", ctype))
        .with_header(hdr("Cache-Control", "no-store"));
    let _ = req.respond(r);
}

fn send_json(req: Request, v: serde_json::Value) {
    send(req, 200, "application/json; charset=utf-8", v.to_string());
}

fn header_val(req: &Request, name: &'static str) -> Option<String> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str().to_string())
}

fn pct_decode(s: &str, plus: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|x| u8::from_str_radix(x, 16).ok());
                if let Some(v) = h {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            b'+' if plus => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn pct_encode(s: &str) -> String {
    let mut o = String::new();
    for c in s.bytes() {
        if c.is_ascii_alphanumeric() || b"-._~".contains(&c) {
            o.push(c as char);
        } else {
            o.push_str(&format!("%{:02X}", c));
        }
    }
    o
}

fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter_map(|kv| kv.split_once('=').or(Some((kv, ""))))
        .filter(|(k, _)| !k.is_empty())
        .map(|(k, v)| (pct_decode(k, true), pct_decode(v, true)))
        .collect()
}

fn html_esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Admin pages: only from this PC, never through the Cloudflare tunnel.
fn is_local(req: &Request, port: u16) -> bool {
    let loop_ip = req.remote_addr().map(|a| a.ip().is_loopback()).unwrap_or(false);
    let proxied = req.headers().iter().any(|h| h.field.equiv("Cf-Ray") || h.field.equiv("Cf-Connecting-Ip") || h.field.equiv("X-Forwarded-For"));
    let host_ok = header_val(req, "Host").map(|h| h == format!("127.0.0.1:{}", port)).unwrap_or(false);
    loop_ip && !proxied && host_ok
}

fn client_ip(req: &Request) -> String {
    header_val(req, "Cf-Connecting-Ip").unwrap_or_else(|| req.remote_addr().map(|a| a.ip().to_string()).unwrap_or_default())
}

// ---------- routing ----------

fn handle(st: &S, px: &Px, req: Request) {
    let raw = req.url().to_string();
    let (path, query) = match raw.split_once('?') {
        Some((a, b)) => (a.to_string(), b.to_string()),
        None => (raw.clone(), String::new()),
    };
    let q = parse_query(&query);
    let segs: Vec<String> = path.split('/').filter(|s| !s.is_empty()).map(|s| s.to_string()).collect();
    let (token, admin, port) = {
        let s = st.lock().unwrap();
        (s.token.clone(), s.admin.clone(), s.port)
    };
    if segs.len() >= 2 && segs[0] == "a" && segs[1] == admin && is_local(&req, port) {
        return admin_route(st, px, req, &segs[2..], &q);
    }
    if segs.len() == 1 && segs[0] == "__ping" {
        return send(req, 200, "text/plain", "qrshare".into());
    }
    if !segs.is_empty() && segs[0] == token {
        if segs.len() == 1 && !path.ends_with('/') {
            let r = Response::empty(302).with_header(hdr("Location", &format!("/{}/", token)));
            let _ = req.respond(r);
            return;
        }
        return phone_route(st, req, &segs[1..], &q);
    }
    send(req, 404, "text/html; charset=utf-8", GONE_HTML.into());
}

fn phone_route(st: &S, req: Request, segs: &[String], q: &HashMap<String, String>) {
    let segs: Vec<&str> = segs.iter().map(|s| s.as_str()).collect();
    match segs.as_slice() {
        [] => {
            let pc = st.lock().unwrap().pc.clone();
            send(req, 200, "text/html; charset=utf-8", PHONE_HTML.replace("__PC__", &html_esc(&pc)));
        }
        ["api", "list"] => {
            let ip = client_ip(&req);
            let v = {
                let mut s = st.lock().unwrap();
                s.clients.insert(ip, Instant::now());
                let items: Vec<_> = s.items.iter().map(|i| json!({"id": i.id, "name": if i.dir { format!("{}.zip", i.name) } else { i.name.clone() }, "size": i.size, "dir": i.dir})).collect();
                json!({"pc": s.pc, "items": items})
            };
            send_json(req, v);
        }
        ["f", id, ..] => {
            let id: u32 = id.parse().unwrap_or(0);
            let it = st.lock().unwrap().items.iter().find(|i| i.id == id).map(|i| (i.path.clone(), i.name.clone(), i.dir));
            match it {
                Some((p, n, true)) => serve_zip(req, p, n),
                Some((p, n, false)) => serve_file(req, &p, &n),
                None => send(req, 404, "text/plain; charset=utf-8", "File đã bị gỡ khỏi danh sách / File was removed from the list".into()),
            }
        }
        ["up"] => upload(st, req, q),
        _ => send(req, 404, "text/plain", "not found".into()),
    }
}

fn disposition(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' }).collect();
    format!("attachment; filename=\"{}\"; filename*=UTF-8''{}", ascii, pct_encode(name))
}

fn parse_range(h: Option<String>, len: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(h) = h else { return Ok(None) };
    let Some(r) = h.trim().strip_prefix("bytes=") else { return Ok(None) };
    let r = r.split(',').next().unwrap_or("").trim();
    let (a, b) = r.split_once('-').ok_or(())?;
    if len == 0 {
        return Err(());
    }
    let (s, e) = if a.is_empty() {
        let n: u64 = b.parse().map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        (len.saturating_sub(n), len - 1)
    } else {
        let s: u64 = a.parse().map_err(|_| ())?;
        let e: u64 = if b.is_empty() { len - 1 } else { b.parse::<u64>().map_err(|_| ())?.min(len - 1) };
        (s, e)
    };
    if s > e || s >= len {
        return Err(());
    }
    Ok(Some((s, e)))
}

fn serve_file(req: Request, path: &Path, name: &str) {
    let Ok(mut f) = File::open(path) else {
        return send(req, 404, "text/plain; charset=utf-8", "Không mở được file trên máy tính / Cannot open the file on the computer".into());
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut headers = vec![
        hdr("Content-Type", "application/octet-stream"),
        hdr("Content-Disposition", &disposition(name)),
        hdr("Accept-Ranges", "bytes"),
        hdr("Cache-Control", "no-store"),
    ];
    let (start, count, code) = match parse_range(header_val(&req, "Range"), len) {
        Ok(None) => (0, len, 200),
        Ok(Some((s, e))) => {
            headers.push(hdr("Content-Range", &format!("bytes {}-{}/{}", s, e, len)));
            (s, e - s + 1, 206)
        }
        Err(()) => {
            let r = Response::empty(416).with_header(hdr("Content-Range", &format!("bytes */{}", len)));
            let _ = req.respond(r);
            return;
        }
    };
    if f.seek(SeekFrom::Start(start)).is_err() {
        return send(req, 500, "text/plain", "seek".into());
    }
    let reader = BufReader::with_capacity(1 << 20, f.take(count));
    let _ = req.respond(Response::new(StatusCode(code), headers, reader, Some(count as usize), None));
}

fn serve_zip(req: Request, dir: PathBuf, name: String) {
    let Ok((r, w)) = io::pipe() else {
        return send(req, 500, "text/plain", "pipe".into());
    };
    let zname = name.clone();
    std::thread::spawn(move || {
        let name = zname;
        let mut z = zipstream::ZipStream::new(io::BufWriter::with_capacity(1 << 20, w));
        if zip_walk(&dir, &name, &mut z).is_ok() {
            let _ = z.finish();
        }
    });
    let headers = vec![
        hdr("Content-Type", "application/zip"),
        hdr("Content-Disposition", &disposition(&format!("{}.zip", name))),
        hdr("Cache-Control", "no-store"),
    ];
    let _ = req.respond(Response::new(StatusCode(200), headers, BufReader::with_capacity(1 << 20, r), None, None));
}

fn zip_walk<W: Write>(dir: &Path, prefix: &str, z: &mut zipstream::ZipStream<W>) -> io::Result<()> {
    let mut ents: Vec<_> = fs::read_dir(dir)?.flatten().collect();
    ents.sort_by_key(|e| e.file_name());
    z.add_dir(prefix)?;
    for e in ents {
        let p = e.path();
        let rel = format!("{}/{}", prefix, e.file_name().to_string_lossy());
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            zip_walk(&p, &rel, z)?;
        } else if let Ok(f) = File::open(&p) {
            z.add_file(&rel, f)?;
        }
    }
    Ok(())
}

fn sanitize(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = base.chars().filter(|c| !c.is_control() && !"<>:\"/\\|?*".contains(*c)).collect();
    s = s.trim().trim_end_matches(['.', ' ']).to_string();
    if s.chars().count() > 150 {
        s = s.chars().rev().take(150).collect::<Vec<_>>().into_iter().rev().collect();
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "LPT1", "LPT2", "LPT3"];
    if s.is_empty() {
        s = "file".into();
    } else if reserved.contains(&stem.as_str()) {
        s = format!("_{}", s);
    }
    s
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for i in 1.. {
        let p = dir.join(format!("{} ({}){}", stem, i, ext));
        if !p.exists() {
            return p;
        }
    }
    unreachable!()
}

fn upload(st: &S, mut req: Request, q: &HashMap<String, String>) {
    if req.method() != &Method::Post {
        return send(req, 405, "text/plain", "POST".into());
    }
    let id = q.get("u").cloned().unwrap_or_default();
    let off: Option<u64> = q.get("o").and_then(|v| v.parse().ok());
    let total: Option<u64> = q.get("t").and_then(|v| v.parse().ok());
    let (Some(off), Some(total)) = (off, total) else {
        return send(req, 400, "text/plain", "bad params".into());
    };
    if id.is_empty() || id.len() > 40 || !id.chars().all(|c| c.is_ascii_alphanumeric()) || off > total {
        return send(req, 400, "text/plain", "bad params".into());
    }
    let name = sanitize(&pct_decode(&header_val(&req, "X-Name").unwrap_or_default(), false));
    let ip = client_ip(&req);
    let (part, recv_dir) = {
        let mut s = st.lock().unwrap();
        s.clients.insert(ip, Instant::now());
        let rd = s.recv_dir.clone();
        if !s.ups.contains_key(&id) {
            let part = rd.join(format!(".{}.qrpart", id));
            s.ups.insert(id.clone(), Up { name, total, got: 0, done: false, part, fin: None, offs: HashSet::new() });
            s.ups_order.push(id.clone());
        }
        let up = s.ups.get(&id).unwrap();
        if up.done {
            drop(s);
            return send_json(req, json!({"ok": true, "done": true}));
        }
        (up.part.clone(), rd)
    };
    let res: io::Result<u64> = (|| {
        fs::create_dir_all(&recv_dir)?;
        let mut f = OpenOptions::new().write(true).create(true).truncate(false).open(&part)?;
        f.seek(SeekFrom::Start(off))?;
        let mut buf = vec![0u8; 1 << 20];
        let mut n = 0u64;
        let r = req.as_reader();
        loop {
            let k = r.read(&mut buf)?;
            if k == 0 {
                break;
            }
            f.write_all(&buf[..k])?;
            n += k as u64;
        }
        Ok(n)
    })();
    let n = match res {
        Ok(n) => n,
        Err(e) => return send(req, 500, "text/plain; charset=utf-8", format!("write_error: {}", e)),
    };
    let done = {
        let mut s = st.lock().unwrap();
        let up = s.ups.get_mut(&id).unwrap();
        if up.offs.insert(off) {
            up.got += n;
        }
        if up.got >= up.total && !up.done {
            let fin = unique_path(&recv_dir, &up.name);
            match fs::rename(&up.part, &fin) {
                Ok(_) => {
                    up.done = true;
                    up.fin = Some(fin);
                }
                Err(e) => {
                    drop(s);
                    return send(req, 500, "text/plain; charset=utf-8", format!("save_error: {}", e));
                }
            }
        }
        up.done
    };
    send_json(req, json!({"ok": true, "done": done}));
}

fn admin_route(st: &S, px: &Px, req: Request, segs: &[String], q: &HashMap<String, String>) {
    let segs: Vec<&str> = segs.iter().map(|s| s.as_str()).collect();
    match segs.as_slice() {
        [] => return send(req, 200, "text/html; charset=utf-8", APP_HTML.into()),
        ["state"] => return send_json(req, state_json(st)),
        _ => {}
    }
    if req.method() != &Method::Post {
        return send(req, 405, "text/plain", "POST".into());
    }
    match segs.as_slice() {
        ["pick"] => {
            let k: &'static str = match q.get("kind").map(|s| s.as_str()) {
                Some("dir") => "dir",
                Some("recv") => "recv",
                _ => "files",
            };
            let _ = px.lock().unwrap().send_event(UserEvent::Pick(k));
        }
        ["remove"] => {
            let id: u32 = q.get("id").and_then(|v| v.parse().ok()).unwrap_or(0);
            st.lock().unwrap().items.retain(|i| i.id != id);
        }
        ["clear"] => st.lock().unwrap().items.clear(),
        ["lang"] => st.lock().unwrap().lang = if q.get("v").map(|v| v == "en").unwrap_or(false) { "en".into() } else { "vi".into() },
        #[cfg(feature = "devtest")]
        ["devadd"] => add_paths(st, vec![PathBuf::from(q.get("p").cloned().unwrap_or_default())]),
        ["clearups"] => {
            let mut s = st.lock().unwrap();
            let done: Vec<String> = s.ups.iter().filter(|(_, u)| u.done).map(|(k, _)| k.clone()).collect();
            for k in done {
                s.ups.remove(&k);
            }
            let St { ups, ups_order, .. } = &mut *s;
            ups_order.retain(|k| ups.contains_key(k));
        }
        ["newlink"] => {
            let t = rand_str(12);
            let _ = fs::write(data_dir().join("token.txt"), &t);
            let mut s = st.lock().unwrap();
            s.token = t;
            s.clients.clear();
        }
        ["tunnel"] => {
            if q.get("on").map(|v| v == "1").unwrap_or(false) {
                tunnel_start(st);
            } else {
                tunnel_stop(st);
            }
        }
        ["open"] => {
            let s = st.lock().unwrap();
            match q.get("id").and_then(|id| s.ups.get(id)).and_then(|u| u.fin.clone()) {
                Some(f) => {
                    let _ = Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", f.display())).spawn();
                }
                None => {
                    let _ = fs::create_dir_all(&s.recv_dir);
                    let _ = Command::new("explorer.exe").arg(&s.recv_dir).spawn();
                }
            }
        }
        _ => return send(req, 404, "text/plain", "not found".into()),
    }
    send_json(req, json!({"ok": true}));
}

fn state_json(st: &S) -> serde_json::Value {
    let ip = lan_ip();
    let mut s = st.lock().unwrap();
    let lan = ip.map(|ip| format!("http://{}:{}/{}/", ip, s.port, s.token));
    let (tun, net, msg) = match &s.tun {
        Tun::Off => ("off", None, String::new()),
        Tun::Downloading => ("dl", None, String::new()),
        Tun::Starting => ("starting", None, String::new()),
        Tun::On(u) => ("on", Some(format!("{}/{}/", u, s.token)), String::new()),
        Tun::Err(m) => ("err", None, m.clone()),
    };
    s.clients.retain(|_, t| t.elapsed() < Duration::from_secs(10));
    let items: Vec<_> = s.items.iter().map(|i| json!({"id": i.id, "name": i.name, "size": i.size, "dir": i.dir})).collect();
    let ups: Vec<_> = s
        .ups_order
        .iter()
        .rev()
        .filter_map(|k| s.ups.get(k).map(|u| json!({"id": k, "name": u.fin.as_ref().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or(u.name.clone()), "total": u.total, "got": u.got, "done": u.done})))
        .collect();
    json!({
        "lan": lan, "lanQr": lan.as_deref().map(qr_svg),
        "tun": tun, "net": net, "netQr": net.as_deref().map(qr_svg), "tunMsg": msg,
        "items": items, "ups": ups,
        "recvDir": s.recv_dir.display().to_string(),
        "clients": s.clients.len(), "pc": s.pc,
    })
}

// ---------- Cloudflare quick tunnel (outside network) ----------

fn set_tun(st: &S, gen: u64, t: Tun) -> bool {
    let mut s = st.lock().unwrap();
    if s.tun_gen != gen {
        return false;
    }
    s.tun = t;
    true
}

fn ensure_cloudflared(st: &S, gen: u64) -> Result<PathBuf, String> {
    let mut cands = vec![data_dir().join("cloudflared.exe")];
    if let Some(d) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())) {
        cands.insert(0, d.join("cloudflared.exe"));
    }
    if let Some(p) = cands.iter().find(|p| p.metadata().map(|m| m.len() > 1_000_000).unwrap_or(false)) {
        return Ok(p.clone());
    }
    set_tun(st, gen, Tun::Downloading);
    let dst = data_dir().join("cloudflared.exe");
    let tmp = data_dir().join("cloudflared.download");
    let ok = Command::new("curl.exe")
        .args(["-L", "--fail", "--silent", "--retry", "2", "-o"])
        .arg(&tmp)
        .arg(CF_URL)
        .creation_flags(NO_WIN)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok || tmp.metadata().map(|m| m.len() < 1_000_000).unwrap_or(true) {
        let _ = fs::remove_file(&tmp);
        return Err("dl_fail".into());
    }
    fs::rename(&tmp, &dst).map_err(|_| "save_fail".to_string())?;
    Ok(dst)
}

fn find_url(line: &str) -> Option<String> {
    let i = line.find("https://")?;
    let rest = &line[i..];
    let end = rest.find(|c: char| c.is_whitespace() || c == '|').unwrap_or(rest.len());
    let u = rest[..end].trim_end_matches('/');
    (u.ends_with(".trycloudflare.com") && !u.starts_with("https://api.")).then(|| u.to_string())
}

/// Show the QR only once the public link really answers,
/// so a phone never caches "domain not found".
fn announce(st: &S, gen: u64, url: String) {
    let st = st.clone();
    std::thread::spawn(move || {
        for _ in 0..40 {
            if st.lock().unwrap().tun_gen != gen {
                return;
            }
            if probe(&url) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1500));
        }
        set_tun(&st, gen, Tun::On(url));
    });
}

fn api_post(path: &str, body: &serde_json::Value) -> Option<(u16, serde_json::Value)> {
    let out = Command::new("curl.exe")
        .args(["-s", "--max-time", "25", "-X", "POST", "-H", "content-type: application/json", "-w", "\n%{http_code}", "-d"])
        .arg(body.to_string())
        .arg(format!("{}/{}", API, path))
        .creation_flags(NO_WIN)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let (json, code) = text.rsplit_once('\n')?;
    Some((code.trim().parse().ok()?, serde_json::from_str(json).ok()?))
}

/// Returns (public url, tunnel token) for this PC's fixed link.
fn fixed_link(port: u16) -> Option<(String, String)> {
    let f = data_dir().join("device.json");
    let saved: Option<serde_json::Value> = fs::read_to_string(&f).ok().and_then(|s| serde_json::from_str(&s).ok());
    if let Some(d) = &saved {
        match api_post("token", &json!({"id": d["id"], "secret": d["secret"], "port": port})) {
            Some((200, v)) => return Some((v["url"].as_str()?.to_string(), v["token"].as_str()?.to_string())),
            Some((410, _)) => {
                let _ = fs::remove_file(&f);
            }
            _ => return None,
        }
    }
    match api_post("register", &json!({"port": port})) {
        Some((200, v)) => {
            let _ = fs::write(&f, json!({"id": v["id"], "secret": v["secret"]}).to_string());
            Some((v["url"].as_str()?.to_string(), v["token"].as_str()?.to_string()))
        }
        _ => None,
    }
}

fn probe(base: &str) -> bool {
    Command::new("curl.exe")
        .args(["-s", "--max-time", "6", "--doh-url", "https://1.1.1.1/dns-query"])
        .arg(format!("{}/__ping", base))
        .creation_flags(NO_WIN)
        .output()
        .map(|o| o.stdout == b"qrshare")
        .unwrap_or(false)
}

fn tunnel_start(st: &S) {
    let (gen, port) = {
        let mut s = st.lock().unwrap();
        if matches!(s.tun, Tun::On(_) | Tun::Starting | Tun::Downloading) {
            return;
        }
        s.tun_gen += 1;
        s.tun = Tun::Starting;
        (s.tun_gen, s.port)
    };
    let st = st.clone();
    std::thread::spawn(move || {
        let exe = match ensure_cloudflared(&st, gen) {
            Ok(p) => p,
            Err(e) => {
                set_tun(&st, gen, Tun::Err(e));
                return;
            }
        };
        // Fixed link <sub>.qrshare.site; if the server is unreachable, fall back to a quick link.
        let fixed = fixed_link(port);
        for _ in 0..3 {
            if !set_tun(&st, gen, Tun::Starting) {
                return;
            }
            let mut cmd = Command::new(&exe);
            cmd.args(["tunnel", "--no-autoupdate", "--protocol", "http2"]);
            match &fixed {
                Some((_, tok)) => {
                    cmd.arg("run").env("TUNNEL_TOKEN", tok);
                }
                None => {
                    cmd.args(["--url", &format!("http://127.0.0.1:{}", port)]);
                }
            }
            let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).creation_flags(NO_WIN).spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(e) => {
                    let _ = e;
                    set_tun(&st, gen, Tun::Err("run_fail".into()));
                    return;
                }
            };
            let err = child.stderr.take().unwrap();
            {
                let mut s = st.lock().unwrap();
                if s.tun_gen != gen {
                    let _ = child.kill();
                    return;
                }
                s.tun_child = Some(child);
            }
            if let Some((url, _)) = &fixed {
                announce(&st, gen, url.clone());
            }
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                if fixed.is_none() {
                    if let Some(u) = find_url(&line) {
                        announce(&st, gen, u);
                    }
                }
            }
            {
                let mut s = st.lock().unwrap();
                if s.tun_gen != gen {
                    return;
                }
                if let Some(mut c) = s.tun_child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        set_tun(&st, gen, Tun::Err("lost".into()));
    });
}

fn tunnel_stop(st: &S) {
    let mut s = st.lock().unwrap();
    s.tun_gen += 1;
    s.tun = Tun::Off;
    if let Some(mut c) = s.tun_child.take() {
        let _ = c.kill();
    }
}

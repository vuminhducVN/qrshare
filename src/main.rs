#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

mod admin;
mod app_ui;
mod icons;
mod remote;
#[cfg(test)]
mod stress_tests;
#[cfg(test)]
mod stress_net;
mod theme;
#[cfg(feature = "devtest")]
mod ui_script;
mod zipstream;

use remote::config::RemoteConfig;
use remote::crypto::random_pass6;
use remote::host::HostController;
use remote::protocol::{format_id9, normalize_id9};
use remote::viewer_win::ViewerLaunchPayload;
use serde_json::json;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const PHONE_HTML: &str = include_str!("../ui/phone.html");
const GONE_HTML: &str = "<!DOCTYPE html><html lang=vi><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'><body style='font-family:system-ui;text-align:center;padding:60px 20px;color:#1d1d1f'><h2>Link không còn dùng được</h2><p style='color:#86868b'>Quét lại mã QR mới trên máy tính.</p><h2 style='margin-top:40px'>This link has expired</h2><p style='color:#86868b'>Scan the new QR code on the computer.</p></body></html>";
const NO_WIN: u32 = 0x0800_0000;
const API: &str = "https://qrshare.site/api";
const CF_URL: &str = "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe";

pub(crate) enum Tun {
    Off,
    Downloading,
    Starting,
    On(String),
    Err(String),
}

pub(crate) struct Item {
    pub(crate) id: u32,
    pub(crate) path: PathBuf,
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) dir: bool,
}

pub(crate) struct Up {
    pub(crate) name: String,
    pub(crate) total: u64,
    pub(crate) done: bool,
    pub(crate) part: PathBuf,
    pub(crate) fin: Option<PathBuf>,
    /// Chunk offset -> bytes received so far (a chunk that is sent again starts over).
    pub(crate) chunks: HashMap<u64, u64>,
    pub(crate) finished: HashSet<u64>,
    pub(crate) last_at: Instant,
    /// (when, bytes) a few seconds back, for the speed display.
    pub(crate) mark: (Instant, u64),
    pub(crate) prev_mark: (Instant, u64),
}

impl Up {
    pub(crate) fn got(&self) -> u64 {
        self.chunks.values().sum::<u64>().min(self.total)
    }

    pub(crate) fn speed(&self) -> u64 {
        let dt = self.prev_mark.0.elapsed().as_secs_f64().max(0.3);
        (self.got().saturating_sub(self.prev_mark.1) as f64 / dt) as u64
    }

    fn touch(&mut self) {
        self.last_at = Instant::now();
        if self.mark.0.elapsed() >= Duration::from_secs(2) {
            self.prev_mark = self.mark;
            self.mark = (Instant::now(), self.got());
        }
    }
}

pub(crate) struct RemoteState {
    pub(crate) cfg: RemoteConfig,
    pub(crate) cfg_mtime: Option<SystemTime>,
    pub(crate) password: String,
    pub(crate) host: Option<HostController>,
    pub(crate) manually_stopped: bool,
}

impl RemoteState {
    fn new() -> Self {
        let mut cfg = RemoteConfig::load_or_create();
        if cfg.run_as_admin {
            admin::keep_task(&mut cfg);
        }
        let cfg_mtime = RemoteConfig::mtime();
        let password = cfg.active_password();
        let has_fixed = cfg
            .fixed_password
            .as_ref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        let host = if cfg.auto_host || has_fixed {
            Some(HostController::start(
                cfg.my_id9.clone(),
                password.clone(),
                cfg.custom_server_url.clone(),
                cfg.host_udp_port,
            ))
        } else {
            None
        };
        Self {
            cfg,
            cfg_mtime,
            password,
            host,
            manually_stopped: false,
        }
    }

    pub(crate) fn ensure_host_started(&mut self) {
        if self.host.is_none() {
            self.host = Some(HostController::start(
                self.cfg.my_id9.clone(),
                self.password.clone(),
                self.cfg.custom_server_url.clone(),
                self.cfg.host_udp_port,
            ));
        }
    }

    pub(crate) fn stop_host(&mut self) {
        if let Some(h) = self.host.take() {
            h.disconnect_active_viewer();
            drop(h);
        }
    }

    pub(crate) fn sync_from_disk_if_newer(&mut self) {
        let mt = RemoteConfig::mtime();
        if mt.is_some() && mt != self.cfg_mtime {
            let Some(disk) = RemoteConfig::load() else { return };
            self.cfg.recent_peers = disk.recent_peers;
            self.cfg.default_preset = disk.default_preset;
            self.cfg.sharpen_text = disk.sharpen_text;
            self.cfg_mtime = mt;
        }
    }

    /// Hands changed password / server settings to the running host.
    pub(crate) fn push_to_host(&self) {
        if let Some(h) = &self.host {
            h.update_credentials(self.password.clone(), self.cfg.custom_server_url.clone(), self.cfg.host_udp_port);
        }
    }

    pub(crate) fn save_cfg(&mut self) {
        self.cfg.save();
        self.cfg_mtime = RemoteConfig::mtime();
    }
}

pub(crate) struct St {
    pub(crate) token: String,
    pub(crate) admin: String,
    pub(crate) port: u16,
    pub(crate) pc: String,
    pub(crate) items: Vec<Item>,
    pub(crate) next_id: u32,
    pub(crate) recv_dir: PathBuf,
    pub(crate) ups: HashMap<String, Up>,
    pub(crate) ups_order: Vec<String>,
    pub(crate) cancelled: HashSet<String>,
    pub(crate) tun: Tun,
    pub(crate) tun_gen: u64,
    pub(crate) tun_child: Option<Child>,
    pub(crate) clients: HashMap<String, Instant>,
    pub(crate) lang: String,
    pub(crate) remote: RemoteState,
}

pub(crate) type S = Arc<Mutex<St>>;

pub(crate) fn data_dir() -> PathBuf {
    #[cfg(test)]
    return std::env::temp_dir().join("qrshare_test_data");
    #[cfg(not(test))]
    app_data_dir()
}

#[cfg(not(test))]
fn app_data_dir() -> PathBuf {
    #[cfg(feature = "devtest")]
    if let Some(d) = std::env::var_os("QRS_DATA") {
        return PathBuf::from(d);
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("QRShare")
}

fn default_recv() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join("Downloads").join("QR Share")
}

fn rand_str(n: usize) -> String {
    const A: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789";
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("rng");
    b.iter().map(|x| A[*x as usize % A.len()] as char).collect()
}

/// Every child process (cloudflared, remote viewer) dies with us, even on crash.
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

/// False if QR Share is already open; its window is brought to the front instead.
fn become_only_instance() -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::{GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE};
    #[cfg(feature = "devtest")]
    if std::env::var_os("QRS_DATA").is_some() {
        return true;
    }
    let wait = if std::env::args().any(|a| a == "--restarted") { 40 } else { 1 };
    for n in 0..wait {
        unsafe {
            let handle = CreateMutexW(None, false, w!("Local\\QRShareMainWindow"));
            // "Access denied" = the open copy runs with administrator rights and this one does not.
            let taken = match &handle {
                Ok(_) => GetLastError() == ERROR_ALREADY_EXISTS,
                Err(e) => e.code() == ERROR_ACCESS_DENIED.to_hresult(),
            };
            if !taken {
                return true; // the handle stays open until we exit
            }
            if let Ok(h) = handle {
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
            if n + 1 < wait {
                std::thread::sleep(Duration::from_millis(150)); // the old, non-admin copy is still closing
                continue;
            }
            // The class name keeps an Explorer window of the "QR Share" folder out of this.
            if let Ok(w) = FindWindowW(w!("Window Class"), w!("QR Share")) {
                let _ = ShowWindow(w, SW_RESTORE);
                let _ = SetForegroundWindow(w);
            }
        }
    }
    false
}

pub(crate) fn is_elevated() -> bool {
    static YES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *YES.get_or_init(|| unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() })
}

/// Asks Windows for administrator rights. True = the new copy is starting, close this one.
pub(crate) fn restart_as_admin() -> bool {
    use windows::core::{w, HSTRING};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let Ok(exe) = std::env::current_exe() else { return false };
    let r = unsafe { ShellExecuteW(None, w!("runas"), &HSTRING::from(exe.as_os_str()), w!("--restarted --tab remote"), None, SW_SHOWNORMAL) };
    r.0 as isize > 32
}

/// 1 ms timers, also while the window is minimised or covered: Windows 11 otherwise drops to 15 ms
/// steps and the shared screen stutters exactly when somebody else is using this PC.
pub(crate) fn precise_timers() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
    };
    let st = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    unsafe {
        let _ = SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling, &st as *const _ as *const _, std::mem::size_of_val(&st) as u32);
        windows::Win32::Media::timeBeginPeriod(1);
    }
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("QR Share gặp lỗi không mong muốn:\r\n\r\n{}", info);
        let dd = data_dir();
        let _ = fs::create_dir_all(&dd);
        let _ = fs::write(dd.join("crash.log"), &msg);
        remote::viewer_win::show_error_box("QR Share — Lỗi khởi chạy", &msg);
    }));
}

fn main() {
    install_panic_hook();

    // Subprocess mode: launch native GPU H.264 Remote Viewer window from this exact single .exe!
    if std::env::args().any(|a| a == "--remote-viewer") {
        remote::viewer_win::run_viewer_from_stdin();
        return;
    }

    if admin::hand_over() {
        return;
    }

    let dd = data_dir();
    let _ = fs::create_dir_all(&dd);
    // A second copy would show another password for the same ID and fight over the ports.
    if !become_only_instance() {
        return;
    }
    kill_children_on_exit();
    precise_timers();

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

    {
        let dir = recv_dir.clone();
        std::thread::spawn(move || sweep_old_parts(&dir));
    }

    let (server, port) = bind();
    let admin = rand_str(32);
    #[cfg(feature = "devtest")]
    let _ = fs::write(dd.join("devtest_admin.txt"), format!("{}:{}", port, admin));
    let st: S = Arc::new(Mutex::new(St {
        token,
        admin,
        port,
        pc: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into()),
        items: vec![],
        next_id: 1,
        recv_dir,
        ups: HashMap::new(),
        ups_order: vec![],
        cancelled: HashSet::new(),
        tun: Tun::Off,
        tun_gen: 0,
        tun_child: None,
        clients: HashMap::new(),
        lang: "vi".into(),
        remote: RemoteState::new(),
    }));

    {
        let st = st.clone();
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                let st = st.clone();
                std::thread::spawn(move || handle(&st, req));
            }
        });
    }

    app_ui::run_main_window(st.clone());

    tunnel_stop(&st);
    st.lock().unwrap().remote.stop_host();
}

#[cfg(test)]
pub(crate) fn test_state(recv_dir: PathBuf) -> (S, u16) {
    let server = Server::http(("127.0.0.1", 0)).unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let st: S = Arc::new(Mutex::new(St {
        token: rand_str(12),
        admin: rand_str(32),
        port,
        pc: "TEST".into(),
        items: vec![],
        next_id: 1,
        recv_dir,
        ups: HashMap::new(),
        ups_order: vec![],
        cancelled: HashSet::new(),
        tun: Tun::Off,
        tun_gen: 0,
        tun_child: None,
        clients: HashMap::new(),
        lang: "vi".into(),
        remote: RemoteState::new(),
    }));
    let s2 = st.clone();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let st = s2.clone();
            std::thread::spawn(move || handle(&st, req));
        }
    });
    (st, port)
}

fn bind() -> (Server, u16) {
    // Test runs stay inside this PC, so Windows Firewall has nothing to ask.
    let host = if cfg!(feature = "devtest") && std::env::var_os("QRS_LOOPBACK").is_some() { "127.0.0.1" } else { "0.0.0.0" };
    for p in 8686..8700u16 {
        if let Ok(s) = Server::http((host, p)) {
            return (s, p);
        }
    }
    let s = Server::http((host, 0)).expect("bind");
    let p = s.server_addr().to_ip().map(|a| a.port()).unwrap_or(0);
    (s, p)
}

pub(crate) fn add_paths(st: &S, paths: Vec<PathBuf>) {
    for p in paths {
        let Ok(md) = fs::metadata(&p) else { continue };
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| p.to_string_lossy().to_string());
        let id = {
            let mut s = st.lock().unwrap();
            if s.items.iter().any(|i| i.path == p) {
                continue;
            }
            let id = s.next_id;
            s.next_id += 1;
            s.items.push(Item {
                id,
                path: p.clone(),
                name,
                size: if md.is_dir() { 0 } else { md.len() },
                dir: md.is_dir(),
            });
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

pub(crate) fn new_share_link(st: &S) {
    let t = rand_str(12);
    let _ = fs::write(data_dir().join("token.txt"), &t);
    let mut s = st.lock().unwrap();
    s.token = t;
    s.clients.clear();
}

pub(crate) fn clear_done_uploads(st: &S) {
    let mut s = st.lock().unwrap();
    let done: Vec<String> = s
        .ups
        .iter()
        .filter(|(_, u)| u.done)
        .map(|(k, _)| k.clone())
        .collect();
    for k in done {
        s.ups.remove(&k);
    }
    let St { ups, ups_order, .. } = &mut *s;
    ups_order.retain(|k| ups.contains_key(k));
}

pub(crate) fn open_recv_target(st: &S, id: Option<&str>) {
    let s = st.lock().unwrap();
    match id.and_then(|k| s.ups.get(k)).and_then(|u| u.fin.clone()) {
        Some(f) => {
            let _ = Command::new("explorer.exe")
                .raw_arg(format!("/select,\"{}\"", f.display()))
                .spawn();
        }
        None => {
            let _ = fs::create_dir_all(&s.recv_dir);
            let _ = Command::new("explorer.exe").arg(&s.recv_dir).spawn();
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

/// The address a phone on the same Wi-Fi can reach (never a VPN or virtual switch if avoidable).
pub(crate) fn lan_ip() -> Option<String> {
    remote::stun::local_ipv4s().first().map(|ip| ip.to_string())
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

fn read_json_body(req: &mut Request) -> serde_json::Value {
    let mut body = String::new();
    let _ = req.as_reader().take(64 * 1024).read_to_string(&mut body);
    serde_json::from_str(&body).unwrap_or(serde_json::Value::Null)
}

fn header_val(req: &Request, name: &'static str) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str().to_string())
}

fn pct_decode(s: &str, plus: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|x| u8::from_str_radix(x, 16).ok());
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
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Local control API: strictly from 127.0.0.1, never through Cloudflare tunnel.
fn is_local(req: &Request, port: u16) -> bool {
    let loop_ip = req.remote_addr().map(|a| a.ip().is_loopback()).unwrap_or(false);
    let proxied = req.headers().iter().any(|h| {
        h.field.equiv("Cf-Ray") || h.field.equiv("Cf-Connecting-Ip") || h.field.equiv("X-Forwarded-For")
    });
    let host_ok = header_val(req, "Host")
        .map(|h| h == format!("127.0.0.1:{}", port))
        .unwrap_or(false);
    loop_ip && !proxied && host_ok
}

fn client_ip(req: &Request) -> String {
    header_val(req, "Cf-Connecting-Ip")
        .unwrap_or_else(|| req.remote_addr().map(|a| a.ip().to_string()).unwrap_or_default())
}

// ---------- routing ----------

fn handle(st: &S, req: Request) {
    let raw = req.url().to_string();
    let (path, query) = match raw.split_once('?') {
        Some((a, b)) => (a.to_string(), b.to_string()),
        None => (raw.clone(), String::new()),
    };
    let q = parse_query(&query);
    let segs: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    let (token, admin, port) = {
        let s = st.lock().unwrap();
        (s.token.clone(), s.admin.clone(), s.port)
    };
    if segs.len() >= 2 && segs[0] == "a" && segs[1] == admin && is_local(&req, port) {
        return admin_route(st, req, &segs[2..], &q);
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
                let items: Vec<_> = s
                    .items
                    .iter()
                    .map(|i| {
                        json!({
                            "id": i.id,
                            "name": if i.dir { format!("{}.zip", i.name) } else { i.name.clone() },
                            "size": i.size,
                            "dir": i.dir
                        })
                    })
                    .collect();
                json!({"pc": s.pc, "items": items})
            };
            send_json(req, v);
        }
        ["f", id, ..] => {
            let id: u32 = id.parse().unwrap_or(0);
            let it = st
                .lock()
                .unwrap()
                .items
                .iter()
                .find(|i| i.id == id)
                .map(|i| (i.path.clone(), i.name.clone(), i.dir));
            match it {
                Some((p, n, true)) => serve_zip(req, p, n),
                Some((p, n, false)) => serve_file(req, &p, &n),
                None => send(
                    req,
                    404,
                    "text/plain; charset=utf-8",
                    "File đã bị gỡ khỏi danh sách / File was removed from the list".into(),
                ),
            }
        }
        ["up"] => upload(st, req, q),
        _ => send(req, 404, "text/plain", "not found".into()),
    }
}

fn disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' })
        .collect();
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
        let e: u64 = if b.is_empty() {
            len - 1
        } else {
            b.parse::<u64>().map_err(|_| ())?.min(len - 1)
        };
        (s, e)
    };
    if s > e || s >= len {
        return Err(());
    }
    Ok(Some((s, e)))
}

fn serve_file(req: Request, path: &Path, name: &str) {
    let Ok(mut f) = File::open(path) else {
        return send(
            req,
            404,
            "text/plain; charset=utf-8",
            "Không mở được file trên máy tính / Cannot open the file on the computer".into(),
        );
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
    let mut s: String = base
        .chars()
        .filter(|c| !c.is_control() && !"<>:\"/\\|?*".contains(*c))
        .collect();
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
    let part = {
        let mut s = st.lock().unwrap();
        s.clients.insert(ip, Instant::now());
        if s.cancelled.contains(&id) {
            drop(s);
            return send(req, 410, "text/plain; charset=utf-8", "Máy tính đã huỷ file này / Cancelled on the computer".into());
        }
        if !s.ups.contains_key(&id) {
            let part = s.recv_dir.join(format!(".{}.qrpart", id));
            let now = Instant::now();
            s.ups.insert(
                id.clone(),
                Up {
                    name,
                    total,
                    done: false,
                    part,
                    fin: None,
                    chunks: HashMap::new(),
                    finished: HashSet::new(),
                    last_at: now,
                    mark: (now, 0),
                    prev_mark: (now, 0),
                },
            );
            s.ups_order.push(id.clone());
        }
        let up = s.ups.get_mut(&id).unwrap();
        if up.done || up.finished.contains(&off) {
            let done = up.done;
            drop(s);
            let _ = io::copy(req.as_reader(), &mut io::sink());
            return send_json(req, json!({"ok": true, "done": done}));
        }
        up.chunks.insert(off, 0);
        up.part.clone()
    };
    let expected = req.body_length().map(|n| n as u64);
    let res: io::Result<u64> = (|| {
        if let Some(d) = part.parent() {
            fs::create_dir_all(d)?;
        }
        let mut f = OpenOptions::new().write(true).create(true).truncate(false).open(&part)?;
        f.seek(SeekFrom::Start(off))?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut n = 0u64;
        loop {
            let k = req.as_reader().read(&mut buf)?;
            if k == 0 {
                break;
            }
            if off + n + k as u64 > total {
                return Err(io::Error::other("more data than announced"));
            }
            f.write_all(&buf[..k])?;
            n += k as u64;
            let mut s = st.lock().unwrap();
            match s.ups.get_mut(&id) {
                Some(up) => {
                    up.chunks.insert(off, n);
                    up.touch();
                }
                None => return Err(io::Error::other("cancelled")),
            }
        }
        // A dropped connection just looks like the end of the data. Counting it as a finished
        // chunk left the file stuck forever.
        if expected.is_some_and(|e| e != n) {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection dropped"));
        }
        Ok(n)
    })();
    if let Err(e) = res {
        if let Some(up) = st.lock().unwrap().ups.get_mut(&id) {
            up.chunks.remove(&off);
        }
        return send(req, 500, "text/plain; charset=utf-8", write_error_text(&e));
    }
    let done = {
        let mut s = st.lock().unwrap();
        let Some(up) = s.ups.get_mut(&id) else {
            drop(s);
            let _ = fs::remove_file(&part);
            return send(req, 410, "text/plain", "cancelled".into());
        };
        up.finished.insert(off);
        let complete = up.finished.iter().filter_map(|o| up.chunks.get(o)).sum::<u64>() >= up.total;
        if complete && !up.done {
            // Next to the .qrpart file, even if the target folder was changed meanwhile.
            let dir = up.part.parent().map(|p| p.to_path_buf()).unwrap_or_default();
            let fin = unique_path(&dir, &up.name);
            match fs::rename(&up.part, &fin) {
                Ok(_) => {
                    up.done = true;
                    up.fin = Some(fin);
                }
                Err(e) => {
                    up.finished.remove(&off);
                    drop(s);
                    return send(req, 500, "text/plain; charset=utf-8", write_error_text(&e));
                }
            }
        }
        up.done
    };
    send_json(req, json!({"ok": true, "done": done}));
}

fn write_error_text(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(112) | Some(39) => "Ổ đĩa máy tính đã đầy / The computer's disk is full".into(),
        Some(5) => "Máy tính không cho ghi vào thư mục này / No permission to write to that folder".into(),
        _ => e.to_string(),
    }
}

/// Cancels an unfinished upload; the phone gets a clear answer on its next chunk.
pub(crate) fn remove_upload(st: &S, id: &str) {
    let mut s = st.lock().unwrap();
    if let Some(u) = s.ups.remove(id) {
        s.cancelled.insert(id.to_string());
        s.ups_order.retain(|k| k != id);
        drop(s);
        if !u.done {
            std::thread::spawn(move || {
                // A chunk being written keeps the file open for a moment.
                for _ in 0..20 {
                    if fs::remove_file(&u.part).is_ok() || !u.part.exists() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            });
        }
    }
}

/// Leftovers of uploads that never finished (app closed, phone gone) from before yesterday.
fn sweep_old_parts(dir: &Path) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > 86_400);
        if name.starts_with('.') && name.ends_with(".qrpart") && old {
            let _ = fs::remove_file(e.path());
        }
    }
}

pub(crate) fn spawn_remote_viewer(payload: ViewerLaunchPayload) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let json = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    let mut child = Command::new(exe)
        .arg("--remote-viewer")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(json.as_bytes());
    }
    Ok(())
}

fn admin_route(st: &S, mut req: Request, segs: &[String], q: &HashMap<String, String>) {
    let segs: Vec<&str> = segs.iter().map(|s| s.as_str()).collect();
    if segs.as_slice() == ["state"] {
        return send_json(req, state_json(st));
    }
    if req.method() != &Method::Post {
        return send(req, 405, "text/plain", "POST".into());
    }
    match segs.as_slice() {
        ["remove"] => {
            let id: u32 = q.get("id").and_then(|v| v.parse().ok()).unwrap_or(0);
            st.lock().unwrap().items.retain(|i| i.id != id);
        }
        ["cancelup"] => remove_upload(st, q.get("id").map(|s| s.as_str()).unwrap_or("")),
        ["clear"] => st.lock().unwrap().items.clear(),
        ["lang"] => {
            st.lock().unwrap().lang = if q.get("v").map(|v| v == "en").unwrap_or(false) {
                "en".into()
            } else {
                "vi".into()
            };
        }
        #[cfg(feature = "devtest")]
        ["devadd"] => add_paths(st, vec![PathBuf::from(q.get("p").cloned().unwrap_or_default())]),
        ["clearups"] => clear_done_uploads(st),
        ["newlink"] => new_share_link(st),
        ["tunnel"] => {
            if q.get("on").map(|v| v == "1").unwrap_or(false) {
                tunnel_start(st);
            } else {
                tunnel_stop(st);
            }
        }
        ["open"] => open_recv_target(st, q.get("id").map(|s| s.as_str())),
        ["remote", "enable"] => {
            let mut s = st.lock().unwrap();
            if !s.remote.manually_stopped {
                s.remote.ensure_host_started();
            }
        }
        ["remote", "toggle"] => {
            let on = q.get("on").map(|v| v == "1").unwrap_or(false);
            let mut s = st.lock().unwrap();
            if on {
                s.remote.manually_stopped = false;
                s.remote.ensure_host_started();
            } else {
                s.remote.manually_stopped = true;
                s.remote.stop_host();
            }
        }
        ["remote", "newpass"] => {
            let mut s = st.lock().unwrap();
            s.remote.password = random_pass6();
            s.remote.cfg.fixed_password = None;
            s.remote.save_cfg();
            let pass = s.remote.password.clone();
            let url = s.remote.cfg.custom_server_url.clone();
            let udp = s.remote.cfg.host_udp_port;
            if let Some(ref h) = s.remote.host {
                h.update_credentials(pass, url, udp);
            }
        }
        ["remote", "disconnect"] => {
            let s = st.lock().unwrap();
            if let Some(ref h) = s.remote.host {
                h.disconnect_active_viewer();
            }
        }
        ["remote", "preset"] => {
            let v: u8 = q.get("v").and_then(|x| x.parse().ok()).unwrap_or(0).min(5);
            let mut s = st.lock().unwrap();
            s.remote.cfg.default_preset = v;
            s.remote.save_cfg();
        }
        ["remote", "remove_peer"] => {
            let id = normalize_id9(q.get("id").map(|v| v.as_str()).unwrap_or(""));
            let mut s = st.lock().unwrap();
            s.remote.cfg.remove_peer(&id);
            s.remote.cfg_mtime = RemoteConfig::mtime();
        }
        ["remote", "smartpaste"] => {
            let clip = remote::input::get_clipboard_text().unwrap_or_default();
            let (id, pass) = remote::parse_smart_credentials(&clip);
            return send_json(
                req,
                json!({
                    "ok": true,
                    "id9": id.as_deref().map(format_id9),
                    "password": pass
                }),
            );
        }
        ["remote", "settings"] => {
            let body = read_json_body(&mut req);
            let mut s = st.lock().unwrap();
            let use_fixed = body["useFixedPass"].as_bool().unwrap_or(false);
            let fixed_val = body["fixedPassword"].as_str().unwrap_or("").trim().to_string();
            if use_fixed && fixed_val.len() >= 4 {
                s.remote.cfg.fixed_password = Some(fixed_val.clone());
                s.remote.password = fixed_val;
            } else {
                s.remote.cfg.fixed_password = None;
                if s.remote.password.trim().is_empty() {
                    s.remote.password = random_pass6();
                }
            }
            if let Some(srv) = body["customServerUrl"].as_str() {
                s.remote.cfg.custom_server_url = srv.trim().to_string();
            }
            if let Some(p) = body["hostUdpPort"].as_u64() {
                s.remote.cfg.host_udp_port = p as u16;
            } else if let Some(ps) = body["hostUdpPort"].as_str() {
                s.remote.cfg.host_udp_port = ps.trim().parse::<u16>().unwrap_or(0);
            }
            if let Some(sh) = body["sharpenText"].as_bool() {
                s.remote.cfg.sharpen_text = sh;
            }
            if let Some(ah) = body["autoHost"].as_bool() {
                s.remote.cfg.auto_host = ah;
            }
            s.remote.save_cfg();
            let pass = s.remote.password.clone();
            let url = s.remote.cfg.custom_server_url.clone();
            let udp = s.remote.cfg.host_udp_port;
            if let Some(ref h) = s.remote.host {
                h.update_credentials(pass, url, udp);
            }
        }
        ["remote", "connect"] => {
            let body = read_json_body(&mut req);
            let id9 = normalize_id9(body["id9"].as_str().unwrap_or(""));
            let password = body["password"].as_str().unwrap_or("").trim().to_string();
            if id9.len() != 9 || password.is_empty() {
                return send_json(req, json!({"ok": false, "error": "invalid_creds"}));
            }
            let payload = {
                let mut s = st.lock().unwrap();
                let preset = body["preset"]
                    .as_u64()
                    .map(|p| (p as u8).min(5))
                    .unwrap_or(s.remote.cfg.default_preset);
                if preset != s.remote.cfg.default_preset {
                    s.remote.cfg.default_preset = preset;
                    s.remote.save_cfg();
                }
                ViewerLaunchPayload {
                    id9,
                    password,
                    custom_server_url: s.remote.cfg.custom_server_url.clone(),
                    preset,
                    sharpen_text: s.remote.cfg.sharpen_text,
                    lang: s.lang.clone(),
                }
            };
            match spawn_remote_viewer(payload) {
                Ok(()) => return send_json(req, json!({"ok": true})),
                Err(e) => return send_json(req, json!({"ok": false, "error": e})),
            }
        }
        _ => return send(req, 404, "text/plain", "not found".into()),
    }
    send_json(req, json!({"ok": true}));
}

fn state_json(st: &S) -> serde_json::Value {
    let ip = lan_ip();
    let mut s = st.lock().unwrap();
    s.remote.sync_from_disk_if_newer();
    let lan = ip.map(|ip| format!("http://{}:{}/{}/", ip, s.port, s.token));
    let (tun, net, msg) = match &s.tun {
        Tun::Off => ("off", None, String::new()),
        Tun::Downloading => ("dl", None, String::new()),
        Tun::Starting => ("starting", None, String::new()),
        Tun::On(u) => ("on", Some(format!("{}/{}/", u, s.token)), String::new()),
        Tun::Err(m) => ("err", None, m.clone()),
    };
    s.clients.retain(|_, t| t.elapsed() < Duration::from_secs(10));
    let items: Vec<_> = s
        .items
        .iter()
        .map(|i| json!({"id": i.id, "name": i.name, "size": i.size, "dir": i.dir}))
        .collect();
    let ups: Vec<_> = s
        .ups_order
        .iter()
        .rev()
        .filter_map(|k| {
            s.ups.get(k).map(|u| {
                json!({
                    "id": k,
                    "name": u.fin.as_ref().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or(u.name.clone()),
                    "total": u.total,
                    "got": u.got(),
                    "done": u.done
                })
            })
        })
        .collect();

    let host_on = s.remote.host.is_some();
    let snap = s
        .remote
        .host
        .as_ref()
        .map(|h| h.snapshot())
        .unwrap_or_default();
    let recent: Vec<_> = s
        .remote
        .cfg
        .recent_peers
        .iter()
        .map(|p| {
            json!({
                "id9": p.id9,
                "id9Fmt": format_id9(&p.id9),
                "label": p.label,
            })
        })
        .collect();
    let fixed_pw = s.remote.cfg.fixed_password.clone().unwrap_or_default();
    let remote_val = json!({
        "id9": s.remote.cfg.my_id9,
        "id9Fmt": format_id9(&s.remote.cfg.my_id9),
        "password": s.remote.password,
        "hasFixedPass": !fixed_pw.trim().is_empty(),
        "fixedPassword": fixed_pw,
        "customServerUrl": s.remote.cfg.custom_server_url,
        "hostUdpPort": s.remote.cfg.host_udp_port,
        "defaultPreset": s.remote.cfg.default_preset,
        "sharpenText": s.remote.cfg.sharpen_text,
        "autoHost": s.remote.cfg.auto_host,
        "hostOn": host_on,
        "connected": host_on && snap.connected,
        "viewerName": snap.viewer_name,
        "linkLabel": snap.link_label,
        "encoderName": snap.encoder_name,
        "fps": snap.fps,
        "kbps": snap.kbps,
        "statusText": snap.status_text,
        "logs": snap.logs,
        "recentPeers": recent,
    });

    json!({
        "lan": lan,
        "tun": tun, "net": net, "tunMsg": msg,
        "items": items, "ups": ups,
        "recvDir": s.recv_dir.display().to_string(),
        "clients": s.clients.len(), "pc": s.pc,
        "remote": remote_val,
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
    if let Some(d) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
    {
        cands.insert(0, d.join("cloudflared.exe"));
    }
    if let Some(p) = cands
        .iter()
        .find(|p| p.metadata().map(|m| m.len() > 1_000_000).unwrap_or(false))
    {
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
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '|')
        .unwrap_or(rest.len());
    let u = rest[..end].trim_end_matches('/');
    (u.ends_with(".trycloudflare.com") && !u.starts_with("https://api.")).then(|| u.to_string())
}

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
        .args([
            "-s",
            "--max-time",
            "25",
            "-X",
            "POST",
            "-H",
            "content-type: application/json",
            "-w",
            "\n%{http_code}",
            "-d",
        ])
        .arg(body.to_string())
        .arg(format!("{}/{}", API, path))
        .creation_flags(NO_WIN)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let (json, code) = text.rsplit_once('\n')?;
    Some((code.trim().parse().ok()?, serde_json::from_str(json).ok()?))
}

fn fixed_link(port: u16) -> Option<(String, String)> {
    let f = data_dir().join("device.json");
    let saved: Option<serde_json::Value> = fs::read_to_string(&f)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    if let Some(d) = &saved {
        match api_post("token", &json!({"id": d["id"], "secret": d["secret"], "port": port})) {
            Some((200, v)) => {
                return Some((v["url"].as_str()?.to_string(), v["token"].as_str()?.to_string()))
            }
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

pub(crate) fn tunnel_start(st: &S) {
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
            let child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .creation_flags(NO_WIN)
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(_) => {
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

pub(crate) fn tunnel_stop(st: &S) {
    let mut s = st.lock().unwrap();
    s.tun_gen += 1;
    s.tun = Tun::Off;
    if let Some(mut c) = s.tun_child.take() {
        let _ = c.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::remote;
    use super::remote::crypto::{random_id9, random_pass6, EphemeralKeypair};
    use super::remote::protocol::*;
    use std::collections::{HashSet, VecDeque};
    use std::net::UdpSocket;
    use std::time::{Duration, Instant};
    use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};

    #[test]
    fn smart_paste_credentials_parser_works() {
        for s in ["QR Share ID: 362 099 574 | Mật khẩu: 135249", "ID 362099574 MẬT KHẨU: 135249", "ID: 362-099-574, password: 135249"] {
            assert_eq!(remote::parse_smart_credentials(s), (Some("362099574".to_string()), Some("135249".to_string())), "{}", s);
        }
        assert_eq!(
            remote::parse_smart_credentials("QR Share Remote ID: 362 099 574 | Pass: 135249"),
            (Some("362099574".to_string()), Some("135249".to_string()))
        );
        assert_eq!(
            remote::parse_smart_credentials("VoltDesk ID: 362 099 574 | Pass: 135249"),
            (Some("362099574".to_string()), Some("135249".to_string()))
        );
        assert_eq!(
            remote::parse_smart_credentials("362 099 574\nmyPass99"),
            (Some("362099574".to_string()), Some("myPass99".to_string()))
        );
        assert_eq!(
            remote::parse_smart_credentials("362099574 / 761946"),
            (Some("362099574".to_string()), Some("761946".to_string()))
        );
        assert_eq!(
            remote::parse_smart_credentials("362 099 574"),
            (Some("362099574".to_string()), None)
        );
        assert_eq!(
            remote::parse_smart_credentials("135249"),
            (None, Some("135249".to_string()))
        );
    }

    #[test]
    fn dxgi_h264_hardware_encode_decode_benchmark() {
        unsafe {
            timeBeginPeriod(1);
        }
        let mut cap = remote::capture::ScreenCapturer::new(0).expect("ScreenCapturer init");
        cap.capture(50, true).expect("Initial capture");
        let sw = cap.width();
        let sh = cap.height();
        let ew = 1920usize.min(sw) & !1;
        let eh = ((sh * ew / sw).min(1080)) & !1;

        let mut encoder = remote::h264::H264Encoder::new(ew as u32, eh as u32, 30, 7_000_000).expect("H264Encoder init");
        let mut decoder = remote::h264::H264Decoder::new(ew as u32, eh as u32).expect("H264Decoder init");
        let mut nv12 = Vec::new();
        let mut encoded_frames = 0usize;
        let mut decoded_frames = 0usize;
        let mut last_pixels = 0usize;

        for i in 0..20 {
            let _ = cap.capture(0, true);
            remote::color::bgra_to_nv12(cap.frame_bgra(), sw * 4, sw, sh, ew, eh, &mut nv12);
            if let Some(enc) = encoder.encode_nv12(&nv12, i == 0).expect("encode_nv12") {
                encoded_frames += 1;
                if let Some(dec) = decoder.decode(&enc.data, ew, eh).expect("decode") {
                    let img = remote::color::nv12_to_color_image(
                        &dec.data,
                        dec.stride,
                        dec.uv_offset_rows,
                        dec.width,
                        dec.height,
                        true,
                    );
                    last_pixels = img.pixels.len();
                    decoded_frames += 1;
                }
            }
        }
        unsafe {
            timeEndPeriod(1);
        }
        println!("H.264 GPU Benchmark ({}x{} via '{}'): enc={}/20, dec={}/20", ew, eh, encoder.name, encoded_frames, decoded_frames);
        assert!(encoded_frames >= 15);
        assert!(decoded_frames >= 15);
        assert_eq!(last_pixels, ew * eh);
    }

    #[test]
    fn stress_test_encrypted_input_dedup_and_anti_stuck() {
        let host_kp = EphemeralKeypair::generate();
        let viewer_kp = EphemeralKeypair::generate();
        let host_cipher = host_kp.derive_session_cipher(&viewer_kp.public, b"stress-input", true);
        let viewer_cipher = viewer_kp.derive_session_cipher(&host_kp.public, b"stress-input", false);

        let host_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let viewer_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        remote::transport::tune_udp_socket(&host_sock);
        remote::transport::tune_udp_socket(&viewer_sock);
        let host_addr = host_sock.local_addr().unwrap();
        host_sock.set_read_timeout(Some(Duration::from_millis(250))).unwrap();

        let mut seq = 1u32;
        for i in 0..200u32 {
            let wire = viewer_cipher
                .encrypt_packet(&build_mouse_move(((i * 131) % 65536) as u16, ((i * 257) % 65536) as u16))
                .unwrap();
            viewer_sock.send_to(&wire, host_addr).unwrap();
        }
        for i in 0..40u32 {
            let pkt = build_mouse_button(seq, (i % 5) as u8, (i % 2) == 0, 1000, 2000);
            seq += 1;
            viewer_sock.send_to(&viewer_cipher.encrypt_packet(&pkt).unwrap(), host_addr).unwrap();
            viewer_sock.send_to(&viewer_cipher.encrypt_packet(&pkt).unwrap(), host_addr).unwrap();
        }
        for &vk in &[0x11u16, 0x43u16] {
            let pkt = build_key_event(seq, vk, 0, false, false);
            seq += 1;
            viewer_sock.send_to(&viewer_cipher.encrypt_packet(&pkt).unwrap(), host_addr).unwrap();
            viewer_sock.send_to(&viewer_cipher.encrypt_packet(&pkt).unwrap(), host_addr).unwrap();
        }

        let mut seen: VecDeque<u32> = VecDeque::with_capacity(256);
        let mut moves = 0usize;
        let mut buttons = 0usize;
        let mut held_vks: HashSet<u16> = HashSet::new();
        let mut buf = [0u8; 2048];

        while let Ok((n, _)) = host_sock.recv_from(&mut buf) {
            let (_, plain) = host_cipher.decrypt_packet(&buf[..n]).expect("valid AEAD");
            match plain[0] {
                OP_MOUSE_MOVE => moves += 1,
                OP_MOUSE_BUTTON => {
                    let s = u32::from_le_bytes([plain[1], plain[2], plain[3], plain[4]]);
                    if !seen.contains(&s) {
                        seen.push_back(s);
                        buttons += 1;
                    }
                }
                OP_KEY_EVENT => {
                    let s = u32::from_le_bytes([plain[1], plain[2], plain[3], plain[4]]);
                    if !seen.contains(&s) {
                        seen.push_back(s);
                        let vk = u16::from_le_bytes([plain[5], plain[6]]);
                        if (plain[9] & KEY_FLAG_UP) != 0 {
                            held_vks.remove(&vk);
                        } else {
                            held_vks.insert(vk);
                        }
                    }
                }
                _ => {}
            }
        }
        assert_eq!(moves, 200);
        assert_eq!(buttons, 40);
        assert!(held_vks.contains(&0x11) && held_vks.contains(&0x43));
    }

    #[test]
    fn e2e_host_viewer_p2p_h264_streaming_works() {
        let id9 = random_id9();
        let pass = random_pass6();

        let host = remote::host::HostController::start(
            id9.clone(),
            pass.clone(),
            "http://127.0.0.1:1".to_string(),
            0,
        );
        std::thread::sleep(Duration::from_millis(150));

        let viewer = remote::viewer::ViewerSession::connect(
            id9,
            pass,
            "http://127.0.0.1:1".to_string(),
            Some((0, 1920, 30, 7000)),
            true,
            false,
            eframe::egui::Context::default(),
        );

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut received_frames = 0usize;
        let mut last_dims = (0usize, 0usize);
        let mut switched_720 = false;

        while Instant::now() < deadline && received_frames < 8 {
            if let Some(frame) = viewer.take_latest_frame() {
                received_frames += 1;
                last_dims = (frame.width, frame.height);
                if received_frames == 3 && !switched_720 {
                    viewer.send_config(0, 1280, 30, 3200);
                    switched_720 = true;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let vtel = viewer.telemetry();
        let hsnap = host.snapshot();
        println!(
            "E2E Remote P2P Test: link='{}', encoder='{}', frames={}, last_dims={}x{}, host_connected={}",
            vtel.link_label, vtel.encoder_name, received_frames, last_dims.0, last_dims.1, hsnap.connected
        );

        viewer.disconnect();
        host.disconnect_active_viewer();
        drop(viewer);
        drop(host);

        assert!(received_frames >= 5, "got {} frames (status: {})", received_frames, vtel.status_message);
        assert!(last_dims.0 >= 640 && last_dims.1 >= 360);
    }

    /// Manual device test: runs a real host for a phone/emulator to connect to.
    /// QRS_TEST_ID=123456789 QRS_TEST_PASS=xxxx QRS_TEST_SECS=120 cargo test --release manual_host_for_device -- --ignored --nocapture
    #[test]
    #[ignore]
    fn manual_host_for_device() {
        let id9 = std::env::var("QRS_TEST_ID").unwrap_or_else(|_| random_id9());
        let pass = std::env::var("QRS_TEST_PASS").unwrap_or_else(|_| random_pass6());
        let secs: u64 = std::env::var("QRS_TEST_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(120);
        println!("[HOST] id={} pass={} for {}s", id9, pass, secs);
        let host = remote::host::HostController::start(id9, pass, String::new(), 0);
        let end = Instant::now() + Duration::from_secs(secs);
        let mut last = String::new();
        while Instant::now() < end {
            let s = host.snapshot();
            let line = format!(
                "connected={} viewer='{}' link='{}' enc='{}' fps={} kbps={} status='{}'",
                s.connected, s.viewer_name, s.link_label, s.encoder_name, s.fps, s.kbps, s.status_text
            );
            if line != last {
                println!("[HOST] {}", line);
                last = line;
            }
            std::thread::sleep(Duration::from_millis(1000));
        }
        for l in host.snapshot().logs {
            println!("[HOST LOG] {}", l);
        }
    }
}

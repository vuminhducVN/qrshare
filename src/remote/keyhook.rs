//! Keyboard capture for the viewer window (WH_KEYBOARD_LL).
//!
//! The UI toolkit only reports "logical" keys: `:`, `?`, `|`, the numpad, the menu key, Win, Alt+Tab
//! and anything typed through a Vietnamese input method never reached the other PC. Here every key
//! goes over raw (virtual key + scan code) while the viewer window has the keyboard.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{LazyLock, Mutex};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, PostMessageW, SetWindowsHookExW, HC_ACTION,
    KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_UP, MSG, WH_KEYBOARD_LL, WM_CLOSE,
};

/// Marks key events injected by QR Share itself, so controlling this very PC cannot loop.
pub const OWN_INPUT: usize = 0x5152_5348;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeyMsg {
    Key { vk: u16, scan: u16, up: bool, ext: bool },
    /// UTF-16 unit typed by an input method (Unikey, EVKey...).
    Unit(u16),
}

static WINDOW: AtomicIsize = AtomicIsize::new(0);
static CAPTURE: AtomicBool = AtomicBool::new(false);
static SYSTEM_KEYS: AtomicBool = AtomicBool::new(false);
static OUT: Mutex<Option<Sender<KeyMsg>>> = Mutex::new(None);

/// Keys currently held on the remote side: vk -> (scan, ext).
static HELD: LazyLock<Mutex<HashMap<u16, (u16, bool)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Installs the hook on its own thread. Returns false if Windows refuses.
pub fn install(window: isize, on_key: impl Fn(KeyMsg) + Send + 'static) -> bool {
    WINDOW.store(window, Ordering::SeqCst);
    let (tx, rx) = channel::<KeyMsg>();
    *OUT.lock().unwrap() = Some(tx);
    std::thread::spawn(move || {
        while let Ok(m) = rx.recv() {
            on_key(m);
        }
    });
    let (ok_tx, ok_rx) = channel();
    std::thread::spawn(move || unsafe {
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(proc), None, 0);
        let _ = ok_tx.send(hook.is_ok());
        if hook.is_err() {
            return;
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
    });
    ok_rx.recv().unwrap_or(false)
}

/// `on`: the remote screen has the keyboard. `system_keys`: also take Win, Alt+Tab, Alt+F4 (full screen).
pub fn set_capture(on: bool, system_keys: bool) {
    SYSTEM_KEYS.store(system_keys, Ordering::Relaxed);
    if CAPTURE.swap(on, Ordering::Relaxed) && !on {
        if let Ok(mut held) = HELD.lock() {
            release_all(&mut held); // nothing may stay pressed on the other PC
        }
    }
}

fn emit(m: KeyMsg) {
    if let Ok(g) = OUT.lock() {
        if let Some(tx) = g.as_ref() {
            let _ = tx.send(m);
        }
    }
}

fn release_all(held: &mut HashMap<u16, (u16, bool)>) {
    for (vk, (scan, ext)) in held.drain() {
        emit(KeyMsg::Key { vk, scan, up: true, ext });
    }
}

#[derive(Debug, PartialEq)]
enum Verdict {
    /// Belongs to this PC.
    Pass,
    /// Went to the remote PC.
    Eat,
    LocalAltTab,
    CloseWindow,
}

fn decide(vk: u16, scan: u16, up: bool, ext: bool, system: bool, held: &mut HashMap<u16, (u16, bool)>, out: &mut dyn FnMut(KeyMsg)) -> Verdict {
    const VK_PACKET: u16 = 0xE7;
    if vk == VK_PACKET {
        if !up {
            out(KeyMsg::Unit(scan));
        }
        return Verdict::Eat;
    }
    if up {
        return match held.remove(&vk) {
            Some((scan, ext)) => {
                out(KeyMsg::Key { vk, scan, up: true, ext });
                Verdict::Eat
            }
            // Pressed before we took over: this PC must see the release.
            None => Verdict::Pass,
        };
    }
    let alt = held.contains_key(&0xA4) || held.contains_key(&0xA5) || held.contains_key(&0x12);
    match vk {
        0x7A if held.is_empty() => return Verdict::Pass, // F11 toggles our full screen
        0x5B | 0x5C if !system => return Verdict::Pass,
        0x09 if alt && !system => return Verdict::LocalAltTab,
        0x73 if alt && !system => return Verdict::CloseWindow,
        _ => {}
    }
    if scan > 0xFF {
        return Verdict::Eat; // phantom Ctrl that Windows adds in front of AltGr
    }
    let ext = ext && vk != 0xA1; // Windows wrongly flags the right Shift as extended
    held.insert(vk, (scan, ext));
    out(KeyMsg::Key { vk, scan, up: false, ext });
    Verdict::Eat
}

unsafe extern "system" fn proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        let hwnd = HWND(WINDOW.load(Ordering::Relaxed) as *mut _);
        // Test keys carry a mark, so they can be tried without taking the user's keyboard focus.
        let marked = cfg!(feature = "devtest") && k.dwExtraInfo == 0x7E57;
        let mine = CAPTURE.load(Ordering::Relaxed) && (marked || GetForegroundWindow() == hwnd);
        #[cfg(feature = "devtest")]
        crate::ui_script::log(&format!("hook vk={:02X} fl={:X} capture={} mine={} fg={:?}", k.vkCode, k.flags.0, CAPTURE.load(Ordering::Relaxed), mine, GetForegroundWindow()));
        if k.dwExtraInfo != OWN_INPUT {
            let verdict = match HELD.lock() {
                Ok(mut held) if mine => {
                    let up = k.flags.contains(LLKHF_UP);
                    let ext = k.flags.contains(LLKHF_EXTENDED);
                    let system = SYSTEM_KEYS.load(Ordering::Relaxed);
                    let v = decide(k.vkCode as u16, k.scanCode as u16, up, ext, system, &mut held, &mut emit);
                    if matches!(v, Verdict::LocalAltTab | Verdict::CloseWindow) {
                        release_all(&mut held);
                    }
                    v
                }
                Ok(mut held) => {
                    release_all(&mut held);
                    Verdict::Pass
                }
                Err(_) => Verdict::Pass,
            };
            match verdict {
                Verdict::Pass => {}
                Verdict::Eat => return LRESULT(1),
                Verdict::LocalAltTab => {
                    // Alt was kept from this PC, so replay it together with Tab.
                    let key = |vk: u16, up: bool| INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(vk),
                                wScan: 0,
                                dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                                time: 0,
                                dwExtraInfo: OWN_INPUT,
                            },
                        },
                    };
                    SendInput(&[key(0xA4, false), key(0x09, false), key(0x09, true)], std::mem::size_of::<INPUT>() as i32);
                    return LRESULT(1);
                }
                Verdict::CloseWindow => {
                    let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(seq: &[(u16, u16, bool)], system: bool) -> (Vec<KeyMsg>, Vec<Verdict>) {
        let (mut held, mut out, mut v) = (HashMap::new(), Vec::new(), Vec::new());
        for &(vk, scan, up) in seq {
            v.push(decide(vk, scan, up, false, system, &mut held, &mut |m| out.push(m)));
        }
        (out, v)
    }

    #[test]
    fn shifted_symbols_and_unikey_text_are_sent() {
        // Shift + ; = ':'   Shift + / = '?'   Shift + \ = '|'
        for (vk, sc) in [(0xBAu16, 0x27u16), (0xBF, 0x35), (0xDC, 0x2B)] {
            let (out, v) = run(&[(0xA0, 0x2A, false), (vk, sc, false), (vk, sc, true), (0xA0, 0x2A, true)], false);
            assert_eq!(out.len(), 4);
            assert!(v.iter().all(|x| *x == Verdict::Eat));
        }
        let (out, _) = run(&[(0xE7, 'ệ' as u16, false), (0xE7, 'ệ' as u16, true)], false);
        assert_eq!(out, vec![KeyMsg::Unit('ệ' as u16)]);
    }

    #[test]
    fn system_keys_stay_here_in_a_window_and_go_over_in_full_screen() {
        assert_eq!(run(&[(0x5B, 0x5B, false)], false).1, vec![Verdict::Pass]);
        assert_eq!(run(&[(0x5B, 0x5B, false)], true).1, vec![Verdict::Eat]);
        assert_eq!(run(&[(0xA4, 0x38, false), (0x09, 0x0F, false)], false).1[1], Verdict::LocalAltTab);
        assert_eq!(run(&[(0xA4, 0x38, false), (0x09, 0x0F, false)], true).1[1], Verdict::Eat);
        assert_eq!(run(&[(0xA4, 0x38, false), (0x73, 0x3E, false)], false).1[1], Verdict::CloseWindow);
        assert_eq!(run(&[(0x7A, 0x57, false)], true).1, vec![Verdict::Pass]);
        assert_eq!(run(&[(0x41, 0x1E, true)], true).1, vec![Verdict::Pass], "release of a key we never took");
    }
}

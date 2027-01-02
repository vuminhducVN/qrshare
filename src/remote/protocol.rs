use serde::{Deserialize, Serialize};

/// Safe UDP payload size per packet (avoids IP fragmentation on PPPoE/4G/VPN).
#[allow(dead_code)]
pub const MAX_UDP_PAYLOAD: usize = 1200;
/// Maximum video fragment bytes per UDP packet (leaves headroom for AEAD tag + headers).
pub const VIDEO_FRAG_CHUNK: usize = 1120;

// Encrypted wire packet opcodes (first byte of decrypted payload)
pub const OP_VIDEO_FRAG: u8 = 0x01;
pub const OP_SERVER_INFO: u8 = 0x02;
pub const OP_CLIPBOARD_HOST: u8 = 0x03;
pub const OP_PONG: u8 = 0x04;
pub const OP_DISCONNECT: u8 = 0x05;

pub const OP_MOUSE_MOVE: u8 = 0x10;
pub const OP_MOUSE_BUTTON: u8 = 0x11;
pub const OP_MOUSE_WHEEL: u8 = 0x12;
pub const OP_KEY_EVENT: u8 = 0x13;
pub const OP_SET_CONFIG: u8 = 0x14;
pub const OP_REQUEST_KEYFRAME: u8 = 0x15;
pub const OP_PING: u8 = 0x16;
pub const OP_CLIPBOARD_CLIENT: u8 = 0x17;
pub const OP_SPECIAL_ACTION: u8 = 0x18;
pub const OP_KEEPALIVE: u8 = 0x19;
/// Unicode text typed on the viewer (e.g. Android soft keyboard, Vietnamese): [op, seq u32 LE, utf8...]
pub const OP_TEXT_INPUT: u8 = 0x1A;
/// Viewer -> host: resend lost video fragments. [op, frame u32, count u16, idx u16...]; count 0 = whole frame.
pub const OP_NACK: u8 = 0x1B;
/// Both ways, ordered + acked: one piece of a clipboard text (see `reliable.rs`).
pub const OP_CLIP_CHUNK: u8 = 0x1C;
/// Both ways: [op, next_expected u32, seq u32].
pub const OP_ACK: u8 = 0x1D;
/// Viewer -> host: [op, VIEWER_CAP_* flags].
pub const OP_VIEWER_CAPS: u8 = 0x1E;
/// Host -> viewer: [op, CURSOR_*]. Only sent to viewers with VIEWER_CAP_CURSOR.
pub const OP_CURSOR: u8 = 0x1F;

/// Host features, announced in `ServerInfoMsg::caps`. 0 = version 2.0.
pub const HOST_CAP_ACK: u32 = 1;
pub const HOST_CAP_NACK: u32 = 2;
pub const HOST_CAP_CLIP: u32 = 4;
pub const HOST_CAP_CURSOR: u32 = 8;
pub const HOST_CAPS: u32 = HOST_CAP_ACK | HOST_CAP_NACK | HOST_CAP_CLIP | HOST_CAP_CURSOR;

/// Understands OP_ACK / OP_CLIP_CHUNK and repeats unacked input.
pub const VIEWER_CAP_RELIABLE: u8 = 1;
/// Shows the pointer itself, so the host must not paint it into the video.
pub const VIEWER_CAP_CURSOR: u8 = 2;
/// Wants the host clipboard pushed whenever it changes.
pub const VIEWER_CAP_CLIP: u8 = 4;

pub const CURSOR_ARROW: u8 = 0;
pub const CURSOR_TEXT: u8 = 1;
pub const CURSOR_HAND: u8 = 2;
pub const CURSOR_WAIT: u8 = 3;
pub const CURSOR_PROGRESS: u8 = 4;
pub const CURSOR_CROSS: u8 = 5;
pub const CURSOR_SIZE_NWSE: u8 = 6;
pub const CURSOR_SIZE_NESW: u8 = 7;
pub const CURSOR_SIZE_WE: u8 = 8;
pub const CURSOR_SIZE_NS: u8 = 9;
pub const CURSOR_SIZE_ALL: u8 = 10;
pub const CURSOR_NO: u8 = 11;
pub const CURSOR_HELP: u8 = 12;
/// The pointer is painted in the video (custom shape, or the host user is moving the mouse).
pub const CURSOR_IN_VIDEO: u8 = 255;

/// Highest wire sequence number of the mouse moves applied so far.
#[derive(Default)]
pub struct MouseGuard(pub u64);

// Special actions
pub const ACTION_TASK_MANAGER: u8 = 1;
pub const ACTION_SHOW_DESKTOP: u8 = 2;
pub const ACTION_ALT_TAB: u8 = 3;
pub const ACTION_WIN_KEY: u8 = 4;
pub const ACTION_LOCK_HOST: u8 = 5;

// Mouse buttons
pub const MOUSE_LEFT: u8 = 0;
pub const MOUSE_RIGHT: u8 = 1;
pub const MOUSE_MIDDLE: u8 = 2;
pub const MOUSE_X1: u8 = 3;
pub const MOUSE_X2: u8 = 4;

// Video flags
pub const VIDEO_FLAG_KEYFRAME: u8 = 0x01;

// Key flags
pub const KEY_FLAG_UP: u8 = 0x01;
pub const KEY_FLAG_EXTENDED: u8 = 0x02;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: i32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerInfoMsg {
    pub host_name: String,
    pub encoder_name: String,
    pub active_monitor: i32,
    pub monitors: Vec<MonitorInfo>,
    #[serde(default)]
    pub caps: u32,
    /// The host shows its lock screen or a UAC prompt, which can only be clicked on the spot.
    #[serde(default)]
    pub blocked: bool,
    /// The window in front runs with more rights than QR Share: Windows drops all clicks and keys.
    #[serde(default)]
    pub needs_admin: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct VideoFragmentHeader {
    pub frame_id: u32,
    pub flags: u8,
    pub frag_idx: u16,
    pub frag_count: u16,
    pub width: u16,
    pub height: u16,
}

impl VideoFragmentHeader {
    pub const SIZE: usize = 14; // 1 (op) + 4 + 1 + 2 + 2 + 2 + 2

    pub fn write_into(&self, dst: &mut Vec<u8>) {
        dst.push(OP_VIDEO_FRAG);
        dst.extend_from_slice(&self.frame_id.to_le_bytes());
        dst.push(self.flags);
        dst.extend_from_slice(&self.frag_idx.to_le_bytes());
        dst.extend_from_slice(&self.frag_count.to_le_bytes());
        dst.extend_from_slice(&self.width.to_le_bytes());
        dst.extend_from_slice(&self.height.to_le_bytes());
    }

    pub fn parse(buf: &[u8]) -> Option<(Self, &[u8])> {
        if buf.len() < Self::SIZE || buf[0] != OP_VIDEO_FRAG {
            return None;
        }
        let frame_id = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
        let flags = buf[5];
        let frag_idx = u16::from_le_bytes([buf[6], buf[7]]);
        let frag_count = u16::from_le_bytes([buf[8], buf[9]]);
        let width = u16::from_le_bytes([buf[10], buf[11]]);
        let height = u16::from_le_bytes([buf[12], buf[13]]);
        Some((
            Self {
                frame_id,
                flags,
                frag_idx,
                frag_count,
                width,
                height,
            },
            &buf[Self::SIZE..],
        ))
    }
}

pub fn build_mouse_move(x_norm: u16, y_norm: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(5);
    b.push(OP_MOUSE_MOVE);
    b.extend_from_slice(&x_norm.to_le_bytes());
    b.extend_from_slice(&y_norm.to_le_bytes());
    b
}

pub fn build_mouse_button(seq: u32, button: u8, is_down: bool, x_norm: u16, y_norm: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(11);
    b.push(OP_MOUSE_BUTTON);
    b.extend_from_slice(&seq.to_le_bytes());
    b.push(button);
    b.push(if is_down { 1 } else { 0 });
    b.extend_from_slice(&x_norm.to_le_bytes());
    b.extend_from_slice(&y_norm.to_le_bytes());
    b
}

pub fn build_mouse_wheel(seq: u32, dx: i16, dy: i16) -> Vec<u8> {
    let mut b = Vec::with_capacity(9);
    b.push(OP_MOUSE_WHEEL);
    b.extend_from_slice(&seq.to_le_bytes());
    b.extend_from_slice(&dx.to_le_bytes());
    b.extend_from_slice(&dy.to_le_bytes());
    b
}

pub fn build_key_event(seq: u32, vk: u16, scan: u16, is_up: bool, is_extended: bool) -> Vec<u8> {
    let mut b = Vec::with_capacity(10);
    b.push(OP_KEY_EVENT);
    b.extend_from_slice(&seq.to_le_bytes());
    b.extend_from_slice(&vk.to_le_bytes());
    b.extend_from_slice(&scan.to_le_bytes());
    let mut flags = 0u8;
    if is_up {
        flags |= KEY_FLAG_UP;
    }
    if is_extended {
        flags |= KEY_FLAG_EXTENDED;
    }
    b.push(flags);
    b
}

pub fn build_set_config(monitor_idx: i8, max_width: u16, target_fps: u8, bitrate_kbps: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(7);
    b.push(OP_SET_CONFIG);
    b.push(monitor_idx as u8);
    b.extend_from_slice(&max_width.to_le_bytes());
    b.push(target_fps);
    b.extend_from_slice(&bitrate_kbps.to_le_bytes());
    b
}

pub fn build_ping_or_pong(op: u8, timestamp_us: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(9);
    b.push(op);
    b.extend_from_slice(&timestamp_us.to_le_bytes());
    b
}

pub fn build_request_keyframe(last_ok_frame: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(5);
    b.push(OP_REQUEST_KEYFRAME);
    b.extend_from_slice(&last_ok_frame.to_le_bytes());
    b
}

/// Automatic quality: on the same network send the full picture, small text needs every pixel;
/// over the Internet stay at 1080p. `screen_width` = what the viewer can make use of.
pub fn auto_quality(same_network: bool, screen_width: u16) -> (u16, u8, u16) {
    match screen_width {
        w if same_network && w > 2560 => (3840, 30, 20000),
        w if same_network && w > 1920 => (2560, 30, 14000),
        _ => (1920, 30, 7000),
    }
}

/// `missing` empty = the whole frame.
pub fn build_nack(frame_id: u32, missing: &[u16]) -> Vec<u8> {
    let mut b = Vec::with_capacity(7 + missing.len() * 2);
    b.push(OP_NACK);
    b.extend_from_slice(&frame_id.to_le_bytes());
    b.extend_from_slice(&(missing.len() as u16).to_le_bytes());
    for m in missing {
        b.extend_from_slice(&m.to_le_bytes());
    }
    b
}

pub fn parse_nack(p: &[u8]) -> Option<(u32, Vec<u16>)> {
    if p.len() < 7 || p[0] != OP_NACK {
        return None;
    }
    let frame = u32::from_le_bytes([p[1], p[2], p[3], p[4]]);
    let n = u16::from_le_bytes([p[5], p[6]]) as usize;
    let list = p[7..].chunks_exact(2).take(n).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    Some((frame, list))
}

pub fn build_special_action(seq: u32, action: u8) -> Vec<u8> {
    let mut b = Vec::with_capacity(6);
    b.push(OP_SPECIAL_ACTION);
    b.extend_from_slice(&seq.to_le_bytes());
    b.push(action);
    b
}

#[allow(dead_code)]
pub fn build_text_input(seq: u32, text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut b = Vec::with_capacity(5 + bytes.len());
    b.push(OP_TEXT_INPUT);
    b.extend_from_slice(&seq.to_le_bytes());
    b.extend_from_slice(bytes);
    b
}

pub fn build_text_msg(op: u8, text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut b = Vec::with_capacity(1 + bytes.len());
    b.push(op);
    b.extend_from_slice(bytes);
    b
}

pub fn format_id9(raw: &str) -> String {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).take(9).collect();
    if digits.len() == 9 {
        format!("{} {} {}", &digits[0..3], &digits[3..6], &digits[6..9])
    } else {
        digits
    }
}

pub fn normalize_id9(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_digit()).take(9).collect()
}

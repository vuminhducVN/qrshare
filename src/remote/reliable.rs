//! Small ordered + acknowledged message channel on top of the encrypted UDP session.
//!
//! Every message carries a u32 sequence number right after its opcode. The receiver delivers in
//! order exactly once and acks each packet; the sender repeats whatever is not acked yet. So a key
//! release can neither get lost nor overtake its key press.
use super::protocol::{MouseGuard, OP_ACK};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

const WINDOW: usize = 64;
const GIVE_UP: Duration = Duration::from_secs(5);
const MAX_QUEUE: usize = 4096;

struct Pending {
    data: Vec<u8>,
    first: Instant,
    last: Instant,
    tries: u32,
}

struct Inner {
    next_seq: u32,
    queue: VecDeque<(u32, Vec<u8>)>,
    flying: BTreeMap<u32, Pending>,
    /// Peer speaks the ack protocol. Older versions do not: fall back to sending everything twice.
    acked: bool,
}

type SendFn = Box<dyn Fn(&[u8]) + Send + Sync>;

pub struct ReliableTx {
    inner: Mutex<Inner>,
    cv: Condvar,
    rtt_ms: AtomicU32,
    send: SendFn,
}

impl ReliableTx {
    pub fn start(send: SendFn) -> Arc<Self> {
        let me = Arc::new(Self {
            inner: Mutex::new(Inner { next_seq: 1, queue: VecDeque::new(), flying: BTreeMap::new(), acked: false }),
            cv: Condvar::new(),
            rtt_ms: AtomicU32::new(40),
            send,
        });
        let weak = Arc::downgrade(&me);
        let _ = std::thread::Builder::new().name("qrshare-reliable".into()).spawn(move || Self::pump(weak));
        me
    }

    pub fn set_acked(&self, on: bool) {
        if let Ok(mut g) = self.inner.lock() {
            g.acked = on;
        }
    }

    pub fn set_rtt(&self, ms: u32) {
        self.rtt_ms.store(ms.clamp(1, 2000), Ordering::Relaxed);
    }

    /// `build` receives the sequence number and returns the complete plaintext packet.
    pub fn push(&self, build: impl FnOnce(u32) -> Vec<u8>) {
        let Ok(mut g) = self.inner.lock() else { return };
        let seq = g.next_seq;
        g.next_seq = g.next_seq.wrapping_add(1).max(1);
        let data = build(seq);
        if !g.acked {
            (self.send)(&data);
            (self.send)(&data);
            return;
        }
        if g.queue.len() >= MAX_QUEUE {
            return;
        }
        g.queue.push_back((seq, data));
        self.launch(&mut g);
        self.cv.notify_one();
    }

    /// Messages the peer has not confirmed yet, -1 if it does not confirm at all. For the diagnostic log.
    #[allow(dead_code)] // only the Android app keeps such a log
    pub fn unconfirmed(&self) -> i32 {
        self.inner.lock().map_or(-1, |g| if g.acked { (g.queue.len() + g.flying.len()) as i32 } else { -1 })
    }

    pub fn on_ack(&self, next_expected: u32, seq: u32) {
        if let Ok(mut g) = self.inner.lock() {
            g.flying.remove(&seq);
            g.flying = g.flying.split_off(&next_expected);
            self.launch(&mut g);
        }
    }

    fn launch(&self, g: &mut Inner) {
        while g.flying.len() < WINDOW {
            let Some((seq, data)) = g.queue.pop_front() else { break };
            (self.send)(&data);
            let now = Instant::now();
            g.flying.insert(seq, Pending { data, first: now, last: now, tries: 0 });
        }
    }

    fn pump(weak: Weak<Self>) {
        loop {
            let Some(me) = weak.upgrade() else { return };
            let Ok(mut g) = me.inner.lock() else { return };
            let now = Instant::now();
            let rto = Duration::from_millis((me.rtt_ms.load(Ordering::Relaxed) as u64 * 3 / 2 + 12).max(25));
            g.flying.retain(|_, p| now - p.first < GIVE_UP);
            for p in g.flying.values_mut() {
                if now - p.last >= rto * (1 + p.tries.min(4)) {
                    (me.send)(&p.data);
                    p.last = now;
                    p.tries += 1;
                }
            }
            me.launch(&mut g);
            let nap = if g.flying.is_empty() { Duration::from_millis(400) } else { Duration::from_millis(8) };
            let _ = me.cv.wait_timeout(g, nap);
        }
    }
}

/// Receiver half: exactly-once, in-order delivery.
pub struct InOrder {
    next: u32,
    held: BTreeMap<u32, Vec<u8>>,
    gap_since: Option<Instant>,
    /// How long to wait for a missing message before moving on.
    pub max_gap: Duration,
}

impl InOrder {
    pub fn new(max_gap: Duration) -> Self {
        Self { next: 1, held: BTreeMap::new(), gap_since: None, max_gap }
    }

    pub fn push(&mut self, pkt: &[u8]) -> Option<[u8; 9]> {
        let seq = u32::from_le_bytes(pkt.get(1..5)?.try_into().ok()?);
        if seq >= self.next && self.held.len() < MAX_QUEUE {
            self.held.entry(seq).or_insert_with(|| pkt.to_vec());
        }
        let mut next = self.next;
        while self.held.contains_key(&next) {
            next += 1;
        }
        let mut ack = [0u8; 9];
        ack[0] = OP_ACK;
        ack[1..5].copy_from_slice(&next.to_le_bytes());
        ack[5..9].copy_from_slice(&seq.to_le_bytes());
        Some(ack)
    }

    pub fn pop(&mut self) -> Option<Vec<u8>> {
        let (&first, _) = self.held.first_key_value()?;
        if first != self.next {
            let since = *self.gap_since.get_or_insert_with(Instant::now);
            if since.elapsed() < self.max_gap {
                return None;
            }
        }
        self.gap_since = None;
        self.next = first + 1;
        self.held.remove(&first)
    }
}

pub fn parse_ack(p: &[u8]) -> Option<(u32, u32)> {
    if p.len() < 9 || p[0] != OP_ACK {
        return None;
    }
    Some((u32::from_le_bytes(p[1..5].try_into().ok()?), u32::from_le_bytes(p[5..9].try_into().ok()?)))
}

impl MouseGuard {
    /// Mouse moves are fire-and-forget; drop the ones that arrive late or are replayed.
    pub fn fresh(&mut self, wire_seq: u64) -> bool {
        if wire_seq <= self.0 {
            return false;
        }
        self.0 = wire_seq;
        true
    }
}

const CLIP_CHUNK: usize = 1000;
pub const CLIP_MAX: usize = 256 * 1024;

/// Splits a clipboard text into `[op, seq, xfer u16, idx u16, total u16, bytes...]` messages.
pub fn push_clipboard(tx: &ReliableTx, xfer: u16, text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() > CLIP_MAX {
        return false;
    }
    let total = bytes.len().div_ceil(CLIP_CHUNK) as u16;
    for (idx, part) in bytes.chunks(CLIP_CHUNK).enumerate() {
        tx.push(|seq| {
            let mut b = Vec::with_capacity(11 + part.len());
            b.push(super::protocol::OP_CLIP_CHUNK);
            b.extend_from_slice(&seq.to_le_bytes());
            b.extend_from_slice(&xfer.to_le_bytes());
            b.extend_from_slice(&(idx as u16).to_le_bytes());
            b.extend_from_slice(&total.to_le_bytes());
            b.extend_from_slice(part);
            b
        });
    }
    true
}

#[derive(Default)]
pub struct ClipAssembler {
    xfer: u16,
    want: u16,
    data: Vec<u8>,
}

impl ClipAssembler {
    /// Messages come in order, so chunks only have to be appended.
    pub fn push(&mut self, p: &[u8]) -> Option<String> {
        if p.len() < 12 {
            return None;
        }
        let u = |i: usize| u16::from_le_bytes([p[i], p[i + 1]]);
        let (xfer, idx, total) = (u(5), u(7), u(9));
        if idx == 0 {
            self.xfer = xfer;
            self.want = 0;
            self.data.clear();
        }
        if xfer != self.xfer || idx != self.want || self.data.len() + p.len() > CLIP_MAX + CLIP_CHUNK {
            return None;
        }
        self.data.extend_from_slice(&p[11..]);
        self.want += 1;
        if self.want < total {
            return None;
        }
        String::from_utf8(std::mem::take(&mut self.data)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivers_everything_in_order_over_a_terrible_link() {
        let (to_rx, from_tx) = std::sync::mpsc::channel::<Vec<u8>>();
        let rng = Mutex::new(crate::stress_net::Rng(77));
        let tx = ReliableTx::start(Box::new(move |d| {
            if !rng.lock().unwrap().hit(300) {
                let _ = to_rx.send(d.to_vec());
            }
        }));
        tx.set_acked(true);
        tx.set_rtt(5);
        let text: String = "Tiếng Việt có dấu, 'copy' dài. ".repeat(1500);
        for i in 0..500u32 {
            tx.push(|s| super::super::protocol::build_key_event(s, (i % 200) as u16, 0, i % 2 == 1, false));
        }
        assert!(push_clipboard(&tx, 9, &text));
        let mut rx = InOrder::new(Duration::from_secs(5));
        let mut asm = ClipAssembler::default();
        let mut ack_rng = crate::stress_net::Rng(5);
        let (mut keys, mut clip) = (Vec::new(), None);
        let end = Instant::now() + Duration::from_secs(20);
        while clip.is_none() && Instant::now() < end {
            if let Ok(p) = from_tx.recv_timeout(Duration::from_millis(5)) {
                let ack = rx.push(&p).unwrap();
                if !ack_rng.hit(300) {
                    let (n, s) = parse_ack(&ack).unwrap();
                    tx.on_ack(n, s);
                }
            }
            while let Some(m) = rx.pop() {
                if m[0] == super::super::protocol::OP_CLIP_CHUNK {
                    clip = clip.or(asm.push(&m));
                } else {
                    keys.push(u16::from_le_bytes([m[5], m[6]]));
                }
            }
        }
        assert_eq!(keys, (0..500u32).map(|i| (i % 200) as u16).collect::<Vec<_>>());
        assert_eq!(clip.as_deref(), Some(text.as_str()));
    }

    #[test]
    fn old_peer_without_acks_still_gets_past_a_lost_message() {
        let mut rx = InOrder::new(Duration::from_millis(30));
        let k = |s| super::super::protocol::build_key_event(s, s as u16, 0, false, false);
        rx.push(&k(1));
        rx.push(&k(1));
        rx.push(&k(3));
        assert!(rx.pop().is_some());
        assert!(rx.pop().is_none(), "waits for #2 first");
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(rx.pop().map(|p| p[5]), Some(3));
        rx.push(&k(2));
        assert!(rx.pop().is_none(), "too late, must not run out of order");
    }
}

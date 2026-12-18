use anyhow::{anyhow, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use x25519_dalek::{PublicKey, StaticSecret};

/// Wire magic for authenticated P2P UDP session packets: [Magic:2][SenderFlag:1][Seq:8][Ciphertext+Tag]
pub const DATA_MAGIC: [u8; 2] = [0x56, 0x44]; // "VD"
pub const PUNCH_MAGIC: [u8; 4] = [0x56, 0x44, 0x50, 0x48]; // "VDPH"

pub struct EphemeralKeypair {
    secret: StaticSecret,
    pub public: [u8; 32],
}

impl EphemeralKeypair {
    pub fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(OsRng);
        let public = PublicKey::from(&secret).to_bytes();
        Self { secret, public }
    }

    pub fn derive_session_cipher(&self, peer_public: &[u8; 32], session_salt: &[u8], is_host: bool) -> SessionCipher {
        let shared = self.secret.diffie_hellman(&PublicKey::from(*peer_public));
        let mut hasher = Sha256::new();
        hasher.update(b"voltdesk-aead-v1:");
        hasher.update(shared.as_bytes());
        hasher.update(session_salt);
        let key_bytes = hasher.finalize();

        let mut punch_hasher = Sha256::new();
        punch_hasher.update(b"voltdesk-punch-v1:");
        punch_hasher.update(shared.as_bytes());
        punch_hasher.update(session_salt);
        let punch_full = punch_hasher.finalize();
        let mut punch_token = [0u8; 16];
        punch_token.copy_from_slice(&punch_full[0..16]);

        SessionCipher {
            cipher: ChaCha20Poly1305::new(Key::from_slice(&key_bytes)),
            send_seq: AtomicU64::new(1),
            sender_dir: if is_host { 1 } else { 2 },
            punch_token,
        }
    }
}

pub struct SessionCipher {
    cipher: ChaCha20Poly1305,
    send_seq: AtomicU64,
    sender_dir: u8,
    pub punch_token: [u8; 16],
}

impl SessionCipher {
    pub fn build_punch_packet(&self) -> [u8; 20] {
        let mut pkt = [0u8; 20];
        pkt[0..4].copy_from_slice(&PUNCH_MAGIC);
        pkt[4..20].copy_from_slice(&self.punch_token);
        pkt
    }

    pub fn is_valid_punch(&self, buf: &[u8]) -> bool {
        if buf.len() != 20 || buf[0..4] != PUNCH_MAGIC {
            return false;
        }
        constant_time_eq(&buf[4..20], &self.punch_token)
    }

    pub fn encrypt_packet(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let seq = self.send_seq.fetch_add(1, Ordering::Relaxed);
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[0] = self.sender_dir;
        nonce_bytes[4..12].copy_from_slice(&seq.to_le_bytes());

        let ct = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), plaintext)
            .map_err(|_| anyhow!("AEAD encrypt failed"))?;

        let mut out = Vec::with_capacity(11 + ct.len());
        out.extend_from_slice(&DATA_MAGIC);
        out.push(self.sender_dir);
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&ct);
        Ok(out)
    }

    pub fn decrypt_packet(&self, packet: &[u8]) -> Option<(u64, Vec<u8>)> {
        if packet.len() < 11 + 16 || packet[0..2] != DATA_MAGIC {
            return None;
        }
        let dir = packet[2];
        if dir == self.sender_dir || (dir != 1 && dir != 2) {
            return None;
        }
        let seq = u64::from_le_bytes([
            packet[3], packet[4], packet[5], packet[6], packet[7], packet[8], packet[9], packet[10],
        ]);
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[0] = dir;
        nonce_bytes[4..12].copy_from_slice(&seq.to_le_bytes());

        let plain = self
            .cipher
            .decrypt(Nonce::from_slice(&nonce_bytes), &packet[11..])
            .ok()?;
        Some((seq, plain))
    }
}

/// Derives an authenticated encryption key from (9-digit ID + password) for signaling messages.
pub fn signaling_key(id9: &str, password: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"voltdesk-sig-key-v1:");
    h.update(id9.as_bytes());
    h.update(b":");
    h.update(password.trim().as_bytes());
    let out = h.finalize();
    let mut k = [0u8; 32];
    k.copy_from_slice(&out);
    k
}

/// Derives an opaque rendezvous topic name from 9-digit ID (never leaks raw ID directly).
pub fn signaling_topic(id9: &str, suffix: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"voltdesk-topic-v2:");
    h.update(id9.as_bytes());
    h.update(b":");
    h.update(suffix.as_bytes());
    let digest = h.finalize();
    format!("vd2_{}", &URL_SAFE_NO_PAD.encode(digest)[0..22])
}

pub fn encrypt_signaling_blob(key: &[u8; 32], plaintext: &[u8]) -> Result<String> {
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plaintext)
        .map_err(|_| anyhow!("signaling encrypt failed"))?;
    let mut blob = Vec::with_capacity(12 + ct.len());
    blob.extend_from_slice(&nonce_bytes);
    blob.extend_from_slice(&ct);
    Ok(URL_SAFE_NO_PAD.encode(blob))
}

pub fn decrypt_signaling_blob(key: &[u8; 32], b64: &str) -> Option<Vec<u8>> {
    let raw = URL_SAFE_NO_PAD.decode(b64.trim()).ok()?;
    if raw.len() < 12 + 16 {
        return None;
    }
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    cipher
        .decrypt(Nonce::from_slice(&raw[0..12]), &raw[12..])
        .ok()
}

pub fn random_id9() -> String {
    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let n = u64::from_le_bytes(b) % 900_000_000 + 100_000_000;
    format!("{:09}", n)
}

pub fn random_pass6() -> String {
    let mut b = [0u8; 4];
    OsRng.fill_bytes(&mut b);
    let n = u32::from_le_bytes(b) % 900_000 + 100_000;
    format!("{:06}", n)
}

pub fn b64_encode(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s.trim()).ok()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

//! Minimal streaming ZIP writer: stored (no compression), zip64, UTF-8 names.
//! Never seeks, so it can write straight into an HTTP response.
use std::io::{self, Write};

struct Entry { name: Vec<u8>, crc: u32, size: u64, offset: u64, dir: bool }

pub struct ZipStream<W: Write> { w: W, pos: u64, entries: Vec<Entry> }

const FLAGS: u16 = 0x0808; // data descriptor + UTF-8
const TIME: u16 = 0;
const DATE: u16 = (46 << 9) | (1 << 5) | 1; // 2026-01-01

impl<W: Write> ZipStream<W> {
    pub fn new(w: W) -> Self { ZipStream { w, pos: 0, entries: vec![] } }

    fn put(&mut self, b: &[u8]) -> io::Result<()> { self.w.write_all(b)?; self.pos += b.len() as u64; Ok(()) }

    fn local_header(&mut self, name: &[u8]) -> io::Result<u64> {
        let off = self.pos;
        let mut h = Vec::with_capacity(50 + name.len());
        h.extend_from_slice(&0x04034b50u32.to_le_bytes());
        h.extend_from_slice(&45u16.to_le_bytes());
        h.extend_from_slice(&FLAGS.to_le_bytes());
        h.extend_from_slice(&0u16.to_le_bytes());
        h.extend_from_slice(&TIME.to_le_bytes());
        h.extend_from_slice(&DATE.to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        h.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        h.extend_from_slice(&(name.len() as u16).to_le_bytes());
        h.extend_from_slice(&20u16.to_le_bytes());
        h.extend_from_slice(name);
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&16u16.to_le_bytes());
        h.extend_from_slice(&[0u8; 16]);
        self.put(&h)?;
        Ok(off)
    }

    fn descriptor(&mut self, crc: u32, size: u64) -> io::Result<()> {
        let mut d = Vec::with_capacity(24);
        d.extend_from_slice(&0x08074b50u32.to_le_bytes());
        d.extend_from_slice(&crc.to_le_bytes());
        d.extend_from_slice(&size.to_le_bytes());
        d.extend_from_slice(&size.to_le_bytes());
        self.put(&d)
    }

    pub fn add_dir(&mut self, name: &str) -> io::Result<()> {
        let name = format!("{}/", name.trim_end_matches('/')).into_bytes();
        let offset = self.local_header(&name)?;
        self.descriptor(0, 0)?;
        self.entries.push(Entry { name, crc: 0, size: 0, offset, dir: true });
        Ok(())
    }

    pub fn add_file<R: io::Read>(&mut self, name: &str, mut r: R) -> io::Result<()> {
        let name = name.as_bytes().to_vec();
        let offset = self.local_header(&name)?;
        let mut h = crc32fast::Hasher::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut size = 0u64;
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 { break; }
            h.update(&buf[..n]);
            self.put(&buf[..n])?;
            size += n as u64;
        }
        let crc = h.finalize();
        self.descriptor(crc, size)?;
        self.entries.push(Entry { name, crc, size, offset, dir: false });
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<()> {
        let cd_start = self.pos;
        let entries = std::mem::take(&mut self.entries);
        for e in &entries {
            let mut c = Vec::with_capacity(80 + e.name.len());
            c.extend_from_slice(&0x02014b50u32.to_le_bytes());
            c.extend_from_slice(&45u16.to_le_bytes());
            c.extend_from_slice(&45u16.to_le_bytes());
            c.extend_from_slice(&FLAGS.to_le_bytes());
            c.extend_from_slice(&0u16.to_le_bytes());
            c.extend_from_slice(&TIME.to_le_bytes());
            c.extend_from_slice(&DATE.to_le_bytes());
            c.extend_from_slice(&e.crc.to_le_bytes());
            c.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            c.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            c.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            c.extend_from_slice(&28u16.to_le_bytes());
            c.extend_from_slice(&0u16.to_le_bytes());
            c.extend_from_slice(&0u16.to_le_bytes());
            c.extend_from_slice(&0u16.to_le_bytes());
            c.extend_from_slice(&(if e.dir { 0x10u32 } else { 0 }).to_le_bytes());
            c.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            c.extend_from_slice(&e.name);
            c.extend_from_slice(&1u16.to_le_bytes());
            c.extend_from_slice(&24u16.to_le_bytes());
            c.extend_from_slice(&e.size.to_le_bytes());
            c.extend_from_slice(&e.size.to_le_bytes());
            c.extend_from_slice(&e.offset.to_le_bytes());
            self.put(&c)?;
        }
        let cd_size = self.pos - cd_start;
        let z64 = self.pos;
        let n = entries.len() as u64;
        let mut t = Vec::with_capacity(100);
        t.extend_from_slice(&0x06064b50u32.to_le_bytes());
        t.extend_from_slice(&44u64.to_le_bytes());
        t.extend_from_slice(&45u16.to_le_bytes());
        t.extend_from_slice(&45u16.to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(&n.to_le_bytes());
        t.extend_from_slice(&n.to_le_bytes());
        t.extend_from_slice(&cd_size.to_le_bytes());
        t.extend_from_slice(&cd_start.to_le_bytes());
        t.extend_from_slice(&0x07064b50u32.to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(&z64.to_le_bytes());
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(&0x06054b50u32.to_le_bytes());
        t.extend_from_slice(&0u16.to_le_bytes());
        t.extend_from_slice(&0u16.to_le_bytes());
        t.extend_from_slice(&0xFFFFu16.to_le_bytes());
        t.extend_from_slice(&0xFFFFu16.to_le_bytes());
        t.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        t.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        t.extend_from_slice(&0u16.to_le_bytes());
        self.put(&t)?;
        self.w.flush()
    }
}

# QR Share 2.1

Move files between your phone and Windows PC with one QR code — and remotely control Windows PCs at 30–60 FPS over P2P UDP with hardware H.264 GPU encoding. Single standalone `.exe`, zero installation.

**Download:** [qrshare.site](https://qrshare.site/en/) · [Releases](https://github.com/vuminhducVN/qrshare/releases)

*[Tiếng Việt bên dưới](#tiếng-việt)*

## Features

### Phone ↔ PC File Sharing (QR Code)
- **Same Wi-Fi** – files go straight over your local network, as fast as your Wi-Fi allows.
- **Anywhere** – each PC gets its own fixed link like `https://abc123.qrshare.site`, so a phone on 4G can connect too (via Cloudflare Tunnel). Falls back to a temporary `trycloudflare.com` link if the link server is unreachable.
- **Both ways** – PC → phone (files and whole folders, streamed as `.zip`) and phone → PC.
- **Big files** – resumable downloads (HTTP Range); uploads are sent in 16 MB chunks with automatic retry, so they pass Cloudflare's 100 MB request limit.
- **Private** – every link carries a secret token; "New link" revokes the old one. Files are never stored on a server.

### PC ↔ PC Remote Desktop (H.264 GPU + P2P UDP)
- **9-digit ID + Password** – instant connection on the same LAN (`< 3 ms`) or over the Internet with automatic UPnP, Dual-STUN, and Birthday-Attack NAT traversal.
- **Hardware H.264 GPU 30–60 FPS** – DXGI 1.2 Desktop Duplication + Windows Media Foundation H.264 Hardware Encoder/Decoder (NVIDIA NVENC / Intel QuickSync / AMD AMF) with Contrast-Adaptive Text Sharpening (CAS) and presets from 720p (4G) up to 4K Native.
- **End-to-End Encrypted (E2EE)** – fresh `X25519` key exchange per session + `ChaCha20-Poly1305` AEAD for all video frames, mouse, keyboard, and clipboard traffic.
- **Holds up on bad networks** – lost video packets are sent again, input and clipboard are ordered and acknowledged, the bitrate adapts, and a dropped line reconnects by itself.
- **Full remote controls** – multi-monitor switching, 2-way clipboard sync, Smart Paste credentials, recent PCs list, system shortcuts (`Win`, `Alt+Tab`, `Task Manager`, `Lock Host`), `F11` full screen with a floating toolbar that never moves the picture, raw keyboard capture (all symbols, input methods, `Win`/`Alt+Tab` in full screen), fixed password (unattended access), and optional custom signaling/UDP relay server (100% wire-compatible with VoltDesk 1.0 & `voltdesk-server`).
- **Single `.exe`, zero dependencies** – ~6.3 MB pure native Rust executable (no WebView2 or external runtime required), Vietnamese and English UI.

## How it works

```
QRShare.exe (Rust — single executable, zero WebView2 dependency)
 ├─ Main window: Pure native Rust UI (eframe / egui), src/app_ui.rs (Send / Receive / Remote tabs)
 ├─ File Sharing HTTP server on 0.0.0.0:8686 (tiny_http)
 │    /<token>/          phone page (ui/phone.html)
 │    /<token>/f/<id>/   download (Range, folders zipped on the fly)
 │    /<token>/up        chunked upload
 │    /a/<admin>/...     local-only control API (127.0.0.1, never through tunnel)
 ├─ Remote Desktop Host (src/remote/host.rs)
 │    DXGI 1.2 → NV12 → Media Foundation H.264 GPU → ChaCha20-Poly1305 → P2P UDP
 │    LAN UDP discovery (19555–19558) + encrypted WAN streaming signaling + optional custom relay
 ├─ Remote Desktop Viewer (`QRShare.exe --remote-viewer`, src/remote/viewer_win.rs)
 │    Native GPU OpenGL/egui window launched with credentials piped via stdin
 └─ cloudflared (downloaded on first use) for the "Anywhere" file sharing link

server/ (Cloudflare Worker + D1)
 ├─ serves the website (site/)
 └─ /api/register, /api/token: creates one Cloudflare Tunnel + DNS record per PC.
    The Cloudflare API token lives only in the Worker, never in the app.
```

## Build

Requires Rust (MSVC toolchain) on Windows 10/11 (no WebView2 SDK/runtime required).

```powershell
cargo test --release -- --nocapture --test-threads=1
cargo build --release
```

The exe is at `target/release/qrshare.exe`.

### Self-host the link server (optional)

1. Add your domain to Cloudflare.
2. `cp server/wrangler.example.jsonc server/wrangler.jsonc` and fill in your account ID, D1 ID and domain.
3. `npx wrangler d1 create qrshare` then `npx wrangler d1 execute qrshare --remote --file server/schema.sql`
4. Create an API token with **Account › Cloudflare Tunnel › Edit** and **Zone › DNS › Edit** (your domain only), then:
   `npx wrangler secret put CF_API_TOKEN` and `npx wrangler secret put ZONE_ID`
5. `npx wrangler deploy` and change `API` in `src/main.rs` to your domain.

## License

MIT. Bundled fonts: Be Vietnam Pro (OFL) and Lucide icons (ISC), licences in `res/fonts/`.

---

## Tiếng Việt

Chuyển file giữa điện thoại và máy tính Windows bằng 1 mã QR — nay tích hợp thêm **Điều khiển máy tính từ xa H.264 GPU + P2P UDP** mượt 30–60 FPS ngay trong 1 file `.exe` duy nhất. Không cần cài đặt.

**Tải về:** [qrshare.site](https://qrshare.site)

### Chia sẻ file điện thoại ↔ máy tính
- **Cùng Wi-Fi:** file đi thẳng trong mạng nhà, nhanh nhất.
- **Ngoài mạng:** mỗi máy có link cố định dạng `xxxxxx.qrshare.site`, điện thoại dùng 4G vẫn vào được.
- **Hai chiều:** máy gửi sang điện thoại (cả thư mục, tải về dạng .zip) và điện thoại gửi lên máy.
- **File to:** tải dở tải tiếp được, gửi lên chia khúc 16MB tự gửi lại khi rớt mạng.
- **Riêng tư:** mỗi link có mã bí mật, bấm "Đổi link" là link cũ hết dùng. File không lưu trên máy chủ nào.

### Điều khiển máy tính từ xa (tích hợp từ VoltDesk)
- **ID 9 số + Mật khẩu:** tự tìm máy cùng LAN (`< 3 ms`) hoặc tự xuyên NAT qua Internet (UPnP + Dual-STUN + Birthday-Attack P2P UDP), không cần mở cổng thủ công.
- **H.264 GPU 30–60 FPS & Sắc nét chữ (CAS):** lấy hình trực tiếp từ GPU (DXGI 1.2) + nén/giải mã phần cứng (NVIDIA NVENC / Intel QuickSync / AMD AMF), hỗ trợ các mức 720p (4G), 1080p 30/60 FPS, 2K và 4K Gốc.
- **Mã hóa đầu-cuối (E2EE):** trao đổi khóa `X25519` mới mỗi phiên + mã hóa toàn bộ video, chuột, phím, clipboard bằng `ChaCha20-Poly1305`.
- **Mạng yếu vẫn dùng được:** gói hình bị mất tự gửi lại, chuột, phím và clipboard luôn đủ và đúng thứ tự, tự giảm chất lượng khi mạng nghẽn, rớt mạng tự nối lại.
- **Đầy đủ tiện ích:** Dán nhanh (Smart Paste) tự tách ID & Mật khẩu, lưu máy gần đây, chọn đa màn hình, đồng bộ Clipboard 2 chiều, phím tắt hệ thống (`Win`, `Alt+Tab`, `Task Manager`, `Khóa máy chính`), toàn màn hình `F11` với thanh công cụ nổi không làm nhảy hình, mật khẩu cố định và tùy chọn nhập máy chủ Signaling/Relay riêng (tương thích 100% giao thức với VoltDesk 1.0 & `voltdesk-server`).
- **Gọn nhẹ & không phụ thuộc:** 1 file `QRShare.exe` duy nhất (~6,3 MB) thuần native Rust (`egui`), **không cần WebView2 hay cài đặt thêm bất kỳ runtime nào**, giao diện tiếng Việt và tiếng Anh.

Mã nguồn mở theo giấy phép MIT: ai muốn dùng, sửa, chia sẻ đều được.

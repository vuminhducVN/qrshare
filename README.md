# QR Share

Move files between your phone and Windows PC with one QR code. No cable, nothing to install on the phone.

**Download:** [qrshare.site](https://qrshare.site/en/) · [Releases](https://github.com/vuminhducVN/qrshare/releases)

*[Tiếng Việt bên dưới](#tiếng-việt)*

## Features

- **Same Wi-Fi** – files go straight over your local network, as fast as your Wi-Fi allows.
- **Anywhere** – each PC gets its own fixed link like `https://abc123.qrshare.site`, so a phone on 4G can connect too (via Cloudflare Tunnel). Falls back to a temporary `trycloudflare.com` link if the link server is unreachable.
- **Both ways** – PC → phone (files and whole folders, streamed as `.zip`) and phone → PC.
- **Big files** – resumable downloads (HTTP Range); uploads are sent in 16 MB chunks with automatic retry, so they pass Cloudflare's 100 MB request limit.
- **Private** – every link carries a secret token; "New link" revokes the old one. Files are never stored on a server.
- **Tiny** – a single 1.7 MB `.exe`, Vietnamese and English UI.

## How it works

```
QRShare.exe (Rust)
 ├─ window: WebView2 (tao + wry), UI in ui/app.html
 ├─ HTTP server on 0.0.0.0:8686 (tiny_http)
 │    /<token>/          phone page (ui/phone.html)
 │    /<token>/f/<id>/   download (Range, folders zipped on the fly)
 │    /<token>/up        chunked upload
 │    /a/<admin>/...     control API, only from 127.0.0.1 and never through the tunnel
 └─ cloudflared (downloaded on first use) for the "Anywhere" link

server/ (Cloudflare Worker + D1)
 ├─ serves the website (site/)
 └─ /api/register, /api/token: creates one Cloudflare Tunnel + DNS record per PC.
    The Cloudflare API token lives only in the Worker, never in the app.
```

## Build

Requires Rust (MSVC toolchain) on Windows 10/11 with WebView2.

```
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

MIT

---

## Tiếng Việt

Chuyển file giữa điện thoại và máy tính Windows bằng 1 mã QR. Không dây cáp, không cài gì trên điện thoại.

**Tải về:** [qrshare.site](https://qrshare.site)

- **Cùng Wi-Fi:** file đi thẳng trong mạng nhà, nhanh nhất.
- **Ngoài mạng:** mỗi máy có link cố định dạng `xxxxxx.qrshare.site`, điện thoại dùng 4G vẫn vào được.
- **Hai chiều:** máy gửi sang điện thoại (cả thư mục, tải về dạng .zip) và điện thoại gửi lên máy.
- **File to:** tải dở tải tiếp được, gửi lên chia khúc 16MB tự gửi lại khi rớt mạng.
- **Riêng tư:** mỗi link có mã bí mật, bấm "Đổi link" là link cũ hết dùng. File không lưu trên máy chủ nào.
- **Nhẹ:** 1 file exe 1,7MB, giao diện tiếng Việt và tiếng Anh.

Mã nguồn mở theo giấy phép MIT: ai muốn dùng, sửa, chia sẻ đều được.

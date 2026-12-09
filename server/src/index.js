// QR Share API: gives each PC a fixed public link <sub>.qrshare.site
// by creating a Cloudflare Tunnel for it. The API token never leaves this Worker.
const J = (o, s = 200) => new Response(JSON.stringify(o), { status: s, headers: { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' } });
const ALPHA = 'abcdefghijkmnpqrstuvwxyz23456789';
const rnd = (n) => Array.from(crypto.getRandomValues(new Uint8Array(n)), (b) => ALPHA[b % ALPHA.length]).join('');
async function sha(s) { const d = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(s)); return [...new Uint8Array(d)].map((b) => b.toString(16).padStart(2, '0')).join(''); }
const now = () => Math.floor(Date.now() / 1000);
const okPort = (p) => Number.isInteger(p) && p >= 1024 && p <= 65535;

const clean = (v) => String(v || '').replace(/[^!-~]/g, '');

async function cf(env, method, path, body) {
  const r = await fetch('https://api.cloudflare.com/client/v4' + path, {
    method,
    headers: { authorization: 'Bearer ' + clean(env.CF_API_TOKEN), 'content-type': 'application/json' },
    body: body ? JSON.stringify(body) : undefined,
  });
  const j = await r.json().catch(() => ({}));
  if (!j.success) throw new Error(path + ': ' + JSON.stringify(j.errors || r.status));
  return j.result;
}

async function setIngress(env, tunnelId, sub, port) {
  await cf(env, 'PUT', `/accounts/${env.ACCOUNT_ID}/cfd_tunnel/${tunnelId}/configurations`, {
    config: { ingress: [{ hostname: `${sub}.${env.ZONE}`, service: `http://127.0.0.1:${port}` }, { service: 'http_status:404' }] },
  });
}

async function tunnelToken(env, tunnelId) {
  return cf(env, 'GET', `/accounts/${env.ACCOUNT_ID}/cfd_tunnel/${tunnelId}/token`);
}

async function register(req, env) {
  const ip = req.headers.get('cf-connecting-ip') || '';
  const { port } = await req.json().catch(() => ({}));
  if (!okPort(port)) return J({ error: 'Cổng không hợp lệ' }, 400);
  const day = now() - 86400;
  const { n } = await env.DB.prepare('SELECT COUNT(*) n FROM devices WHERE ip = ? AND created > ?').bind(ip, day).first();
  if (n >= Number(env.REG_PER_IP_DAY)) return J({ error: 'Máy này tạo link quá nhiều lần hôm nay. Thử lại ngày mai.' }, 429);
  const { t } = await env.DB.prepare('SELECT COUNT(*) t FROM devices').first();
  if (t >= Number(env.MAX_TUNNELS)) return J({ error: 'Hệ thống link cố định đang đầy. Dùng tạm link nhanh.' }, 503);

  const sub = rnd(6), id = rnd(16), secret = rnd(32);
  const tun = await cf(env, 'POST', `/accounts/${env.ACCOUNT_ID}/cfd_tunnel`, { name: `qrshare-${sub}`, config_src: 'cloudflare' });
  try {
    await setIngress(env, tun.id, sub, port);
    await cf(env, 'POST', `/zones/${clean(env.ZONE_ID)}/dns_records`, { type: 'CNAME', name: sub, content: `${tun.id}.cfargotunnel.com`, proxied: true, comment: 'qrshare device ' + id });
  } catch (e) {
    await cf(env, 'DELETE', `/accounts/${env.ACCOUNT_ID}/cfd_tunnel/${tun.id}`).catch(() => {});
    throw e;
  }
  await env.DB.prepare('INSERT INTO devices (id, secret_hash, sub, tunnel_id, port, ip, created, last_seen) VALUES (?,?,?,?,?,?,?,?)')
    .bind(id, await sha(secret), sub, tun.id, port, ip, now(), now()).run();
  const token = tun.token || (await tunnelToken(env, tun.id));
  return J({ id, secret, url: `https://${sub}.${env.ZONE}`, token });
}

async function token(req, env) {
  const { id, secret, port } = await req.json().catch(() => ({}));
  if (typeof id !== 'string' || typeof secret !== 'string' || !okPort(port)) return J({ error: 'Thiếu thông tin' }, 400);
  const d = await env.DB.prepare('SELECT * FROM devices WHERE id = ?').bind(id).first();
  if (!d || d.secret_hash !== (await sha(secret))) return J({ error: 'gone' }, 410);
  if (d.port !== port) {
    await setIngress(env, d.tunnel_id, d.sub, port);
    await env.DB.prepare('UPDATE devices SET port = ? WHERE id = ?').bind(port, id).run();
  }
  await env.DB.prepare('UPDATE devices SET last_seen = ? WHERE id = ?').bind(now(), id).run();
  return J({ url: `https://${d.sub}.${env.ZONE}`, token: await tunnelToken(env, d.tunnel_id) });
}

// Daily: free links unused for 60 days.
async function cleanup(env) {
  const old = await env.DB.prepare('SELECT * FROM devices WHERE last_seen < ? LIMIT 50').bind(now() - 60 * 86400).all();
  for (const d of old.results) {
    try {
      const recs = await cf(env, 'GET', `/zones/${clean(env.ZONE_ID)}/dns_records?name=${d.sub}.${env.ZONE}`);
      for (const r of recs) await cf(env, 'DELETE', `/zones/${clean(env.ZONE_ID)}/dns_records/${r.id}`);
      await cf(env, 'DELETE', `/accounts/${env.ACCOUNT_ID}/cfd_tunnel/${d.tunnel_id}?cascade=true`);
      await env.DB.prepare('DELETE FROM devices WHERE id = ?').bind(d.id).run();
    } catch (e) { console.log('cleanup', d.sub, e.message); }
  }
}

export default {
  async fetch(req, env) {
    const u = new URL(req.url);
    try {
      if (req.method === 'POST' && u.pathname === '/api/register') return await register(req, env);
      if (req.method === 'POST' && u.pathname === '/api/token') return await token(req, env);
      if (u.pathname.startsWith('/api/')) return J({ error: 'not found' }, 404);
    } catch (e) {
      console.log('api error', e.message);
      return J({ error: 'Máy chủ lỗi, thử lại sau.' }, 502);
    }
    return env.ASSETS.fetch(req);
  },
  async scheduled(_ev, env) { await cleanup(env); },
};

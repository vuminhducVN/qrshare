CREATE TABLE IF NOT EXISTS devices (
  id TEXT PRIMARY KEY,
  secret_hash TEXT NOT NULL,
  sub TEXT NOT NULL UNIQUE,
  tunnel_id TEXT NOT NULL,
  port INTEGER NOT NULL,
  ip TEXT,
  created INTEGER NOT NULL,
  last_seen INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_devices_ip_created ON devices(ip, created);

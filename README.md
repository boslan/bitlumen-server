# bitlumen Server

Standalone Source Protocol v1.2 media server powered by `libtorrent-rasterbar` 2.0, Rust (`axum` + bundled SQLite), and minimal `ffmpeg` — with single-port HTTP + Direct-TLS HTTPS (`443` by default on VPS, `8090` for local/Docker), zero-config tracker search, on-the-fly audio HLS remuxing, and a built-in Web Control Panel.

## Installation

### 1. Linux & macOS (`x86_64` / `ARM64` — 1 command)

Open `https://bitlumen.org` or install directly on Ubuntu / Debian / macOS:

```bash
curl -fsSL https://bitlumen.org/install.sh | sh
```

- On **Linux**, `install.sh` sets up a hardened `systemd` unit and binds port `443` by default (override with `BITLUMEN_PORT=8090` if occupied).
- On **macOS**, `install.sh` installs a `launchd` background user agent (`~/Library/LaunchAgents/org.bitlumen.server.plist`, no `sudo` required) on port `8090` (`http://127.0.0.1:8090`).

### 2. Android TV & Box (`.apk`)

Download `BitLumen-universal.apk` (or per-ABI `BitLumen-arm64-v8a.apk` / `BitLumen-armeabi-v7a.apk`) from the releases page, press **Start**, and connect your TV player via `http://127.0.0.1:8090`.

### 3. Windows 10 / 11 64-bit

Run `BitLumen-Setup-amd64.exe` (NSIS installer with firewall rule) or the portable `.zip`. bitlumen runs in the system tray and serves Smart TVs on your home network over HTTPS.

### 4. Home / NAS (`Docker`)

```yaml
services:
  bitlumen:
    build:
      context: .
      dockerfile: Dockerfile
    container_name: bitlumen
    restart: unless-stopped
    network_mode: host
    volumes:
      - bitlumen_data:/data

volumes:
  bitlumen_data:
```

Open `http://<nas-ip>:8090` (or `https://<your-https-url>`) to configure HTTPS mode, port, TV pairing, torrents, and search indexers.

## HTTPS Modes

Configure directly in the Web Control Panel (**Server → Network & HTTPS**) or via environment variables:

1. **Coordinator (default)** — obtains a trusted wildcard certificate via `DIRECT_TLS_COORDINATOR_URL` (default `https://acme.bitlumen.org`, or your own self-hosted coordinator — see `https://bitlumen.org/coordinator/`) using DNS-01. Media traffic never passes through any coordinator.
2. **Custom HTTPS** — point your own domain at the server either behind Caddy/Nginx (`proxy` mode) or using `BITLUMEN_TLS_CERT` + `BITLUMEN_TLS_KEY`. Coordinators are completely disabled (`DIRECT_TLS_COORDINATOR_URL=off`).
3. **IP only (`http://IP:port`)** — plain HTTP for LAN, WireGuard VPN, or direct public IPv4 without DNS or certificates.

## Environment Variables

| Variable | Default | Purpose |
|---|---|---|
| `PORT` | `8090` (`443` in `install.sh`) | Single TCP port serving both HTTP and Direct-TLS HTTPS |
| `HOST` | `0.0.0.0` | Listen address |
| `DATA_DIR` | `/data` | SQLite database, `.torrent` blobs, and TLS certificates |
| `BITLUMEN_PASS` | *(empty on LAN)* | Owner password (Web Control Panel & pairing; enforced on public IPs) |
| `DIRECT_TLS_COORDINATOR_URL` | `https://acme.bitlumen.org` | Direct-TLS ACME DNS-01/EAB coordinator URL (`off` to disable) |
| `DIRECT_TLS_DOMAIN` | `d.bitlumen.org` | Direct-TLS base DNS zone |
| `BITLUMEN_TLS_CERT` / `BITLUMEN_TLS_KEY` | *(optional)* | Custom PEM certificate and private key paths |
| `BITLUMEN_ALLOWED_HOSTS` | *(optional)* | Additional allowed `Host` names for the Web Control Panel |
| `BITLUMEN_PUBLIC_IP` | *(auto)* | Override public IPv4 used for Direct-TLS addresses |
| `BITLUMEN_INDEXER_URL` / `BITLUMEN_INDEXER_KEY` | *(optional)* | Default Jackett / Prowlarr indexer URL and API key |
| `DB_PATH` | `<DATA_DIR>/bitlumen.sqlite` | SQLite database path override |
| `TRUST_PROXY` | `false` | Trust `X-Forwarded-For` behind a reverse proxy |
| `BITLUMEN_FFMPEG_DIR` | *(auto)* | Directory containing `ffmpeg` / `ffprobe` binaries |
| `BITLUMEN_PAIR_URL` / `BITLUMEN_BEACON_URL` | *(optional)* | Pairing UI base URL and discovery beacon endpoints |
| `ENGINE_PEER_PORT` | `6882` | libtorrent BitTorrent listen port (`1..=65535`) |
| `ENGINE_TICK_MS` | `100` | libtorrent session tick interval in ms (`10..=5000`) |
| `ENGINE_DIALS_PER_SEC` | `100` | Outgoing peer dials per second (`1..=10000`) |
| `ENGINE_DEADLINE_MB` | `16` | Reader deadline window span in MiB (`1..=1024`) |
| `ENGINE_MEM_TOTAL_MB` | *(auto)* | Total payload memory cap across torrents in MiB |

## Building from Source

- Portable Linux tarball (`glibc <= 2.31`): `scripts/package-tarball.sh --out /tmp/bitlumen-dist`
- Portable macOS tarball (`arm64` / `amd64`): `scripts/package-macos.sh --out /tmp/bitlumen-dist`
- Multi-arch Docker image: `docker build -t bitlumen:latest .`
- Windows amd64 binary & installer: `scripts/package-windows.sh`
- Android APKs: `scripts/build-android-libs.sh`

## License

MIT

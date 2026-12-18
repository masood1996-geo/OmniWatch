# Deployment

## Prerequisites

- Rust >= 1.89 (edition 2021; Docker builds use `rust:1.100-slim-bookworm`)
- Node.js >= 22 and npm 10+ (only for the Next.js dashboard build)
- Optional: Docker + Compose for containers; Python 3 only for `publish_hf.py`

## Local development (two terminals)

```bash
# terminal 1 — Rust API + sweep engine (http://localhost:4100)
cd omniwatch-server
cp .env.example .env        # optional; fill in keys you have
cargo run --bin omniwatch-server

# terminal 2 — Next dev server (http://localhost:3000)
cd omniwatch-client
npm install
echo "NEXT_PUBLIC_API_BASE=http://localhost:4100" > .env.local
npm run dev
```

`cargo run --bin sources` prints the adapter registry (class, missing key names, disabled
reasons) without network calls; `-- --live` runs one sweep and prints per-source health.

## Single-command build (repo root)

```bash
npm install
npm run build        # builds the client static export, then cargo build --release
npm start            # runs the Rust binary; serves API + built client on http://localhost:4100
```

`npm start` runs `cargo run --release`, which finds `omniwatch-client/out` (or `client/out`)
automatically, so the default relative API base works with no configuration. Build the
release binary first for production (`cargo build --release` in `omniwatch-server`) and run
`omniwatch-server` directly if you prefer no Cargo at runtime.

## Environment

All variables are optional. Without a key, a source is reported as `disabled` with the reason
in `/api/adapters` and the Sources panel — nothing is faked. Full list with comments:
`omniwatch-server/.env.example`.

Defaults include: `PORT=4100`, `REFRESH_INTERVAL_MINUTES=15`, `HISTORY_DB_PATH=./data/omniwatch.db`,
`HISTORY_RETENTION_DAYS=30`, `ADAPTER_TIMEOUT_MS=60000`, `RATE_LIMIT_PER_MIN=120`,
`CHAT_RATE_LIMIT_PER_MIN=10`, `OLLAMA_HOST=http://127.0.0.1:11434`, `OLLAMA_MODEL=gemma3:27b`.
`CORS_ORIGIN` defaults to `*` in development and deny-remote in production.
`OMNIWATCH_ENV` (or legacy `NODE_ENV`) selects production behavior.

Security-related variables: `ADMIN_API_KEY` (required to unlock `POST /api/sweep`, alert rule
writes, and key administration; in production those endpoints are locked when it is unset),
`REQUIRE_API_KEY`, `TRUST_PROXY=1` behind a reverse proxy, `HSTS=true` when serving HTTPS.
Issued API keys with the `admin` scope can also call admin endpoints. With
`REQUIRE_API_KEY=true`, the SSE stream accepts `?api_key=ow_...` because `EventSource` cannot
set headers.

## Docker

```bash
docker build -t omniwatch .
docker run --rm -p 7860:7860 --env-file omniwatch-server/.env \
  -v omniwatch-data:/app/server/data omniwatch
```

- Multi-stage build: Next static export → Rust release build (`cargo build --release --locked`)
  → Debian slim runtime as non-root `omniwatch` user.
- No source mutation during build; API base is a build arg (`NEXT_PUBLIC_API_BASE`, empty =
  same origin).
- Healthcheck hits `/api/health` with `curl` (installed in the runtime image).
- History DB lives in `/app/server/data`; mount a volume to persist it.
- `OMNIWATCH_ENV=production` is set in the image, so CSP is enabled, CORS denies remote origins
  unless `CORS_ORIGIN` is set, and admin endpoints are locked until `ADMIN_API_KEY` is provided.

Compose (recommended for self-hosting):

```bash
docker compose up --build -d
docker compose logs -f omniwatch
```

`docker-compose.yml` wires the env file, a named volume for the DB, and the healthcheck.

## Hugging Face Spaces (Docker SDK)

> **Constraints observed 2026-09-27 (verify current policy):**
> - Docker Spaces on free `cpu-basic` returned **402 Payment Required** ("hosting Gradio and
>   Docker Spaces on free cpu-basic requires a PRO subscription") when (re)creating.
> - A Space can be **paused with `errorMessage: "Flagged as abusive"`**; restart then returns
>   **503**. This is an account/Space moderation or billing state resolved only through Space
>   settings or Hugging Face support — not fixable in the repository.
> - Never upload `node_modules`/build output/target directories. `publish_hf.py` preflights for
>   `.env` files and excludes `node_modules`, `.next`, `out`, `dist` and `target`.
> - `publish_hf.py` prints the runtime stage after upload and exits non-zero when the Space
>   is not RUNNING.
>
> Alternatives if HF cannot host it: Docker Compose on a VPS, Fly.io/Render, or the GitHub
> release artifacts. The app is self-contained and needs one port plus a data volume.

1. Create a Docker Space; its README front-matter already contains `sdk: docker` and
   `app_port: 7860`.
2. **Never upload `.env`.** The publisher refuses to run when secrets would be included:

   ```bash
   python publish_hf.py --check   # exits 0 and lists .env files as excluded
   python publish_hf.py           # uploads (requires a HF token via browser login)
   ```

3. Configure keys in **Space → Settings → Variables and secrets** (they become container
   env vars). At minimum, set `ADMIN_API_KEY` for a public deployment.
4. Cloud IP caution: OpenSky may block hyperscaler ranges (use OAuth2 credentials or accept
   the disabled status), and Reddit/ReliefWeb may reject datacenter IPs.
5. The Docker build compiles Rust inside the Space builder; expect a longer first build than
   the Node image.

If the Space was ever published before this hardening, rotate any keys that may have been
uploaded — see the rotation checklist in `docs/AUDIT.md`.

## VPS (systemd sketch)

```ini
[Unit]
Description=OmniWatch
After=network.target

[Service]
WorkingDirectory=/opt/omniwatch
EnvironmentFile=/opt/omniwatch/omniwatch-server/.env
ExecStart=/opt/omniwatch/bin/omniwatch-server
Restart=always
User=omniwatch

[Install]
WantedBy=multi-user.target
```

Copy `omniwatch-server/target/release/omniwatch-server` to `/opt/omniwatch/bin/`, keep the
dashboard static export at `/opt/omniwatch/omniwatch-client/out` (or set `CLIENT_DIR`), and
point `HISTORY_DB_PATH` at a writable persistent directory. Put Caddy/nginx in front for TLS,
set `TRUST_PROXY=1`, set `CORS_ORIGIN` to your dashboard origin if it is served separately,
and optionally `HSTS=true`.

## Production on a VPS (Cloudflare tunnel)

`compose.prod.yml` binds the app to `127.0.0.1:7860` and publishes it through a
`cloudflared` tunnel (token in `.tunnel.env`, never committed; the image is pinned, so bump
it deliberately). `deploy.sh` fast-forwards `master`, rebuilds and restarts.

## Backups

The history DB (`omniwatch-data` volume) is the instance's long-term value. Back it up
nightly with the SQLite online-backup API (safe while the server writes):

```bash
apt-get install -y sqlite3
install -m 700 /opt/omniwatch/scripts/backup-db.sh /usr/local/sbin/omniwatch-backup.sh
echo '40 3 * * * root /usr/local/sbin/omniwatch-backup.sh >>/var/log/omniwatch-backup.log 2>&1' \
  > /etc/cron.d/omniwatch-backup
```

Snapshots land in `/var/backups/omniwatch` (14 days kept). Set `OMNIWATCH_RCLONE_REMOTE`
(ideally an `rclone crypt` remote) in the cron line to also copy each snapshot offsite.
Restore: stop the container, `gunzip` a snapshot over `omniwatch.db` in the volume
(delete any `-wal`/`-shm` files), start the container.

## Troubleshooting

| Symptom | Check |
|---|---|
| `/api/health` shows `totalSignals: 0` | Initial sweep may still be running (~60 s max with default adapter timeout); inspect `sourceHealth` reasons |
| Everything disabled | Missing keys; open Sources panel in the UI or `npm run sources` for exact reasons |
| Aircraft layer empty | OpenSky needs `OPENSKY_CLIENT_ID/SECRET` (or `OPENSKY_ALLOW_ANONYMOUS=true`) **and** `OPENSKY_BBOX`; cloud IPs are often blocked |
| Vessels empty | `AISSTREAM_API_KEY` missing or WebSocket blocked by egress rules |
| History empty after restart | `HISTORY_DB_PATH` must point at a writable, persistent volume |
| 429 on chat | Expected: `CHAT_RATE_LIMIT_PER_MIN` (default 10); `Retry-After` header is set |
| 429 on public reads | Per-key/per-IP bucket `RATE_LIMIT_PER_MIN`; check `TRUST_PROXY` behind a proxy |
| Admin endpoints 503 | Set `ADMIN_API_KEY` (locked intentionally in production without it) |
| Dashboard 404 / API-only page | Build the client (`npm run build`) or set `CLIENT_DIR` |
| `sweep` shows errors | Upstream outage/rate limit; `sourceHealth[].lastError` names the host and HTTP status, never secret URLs |

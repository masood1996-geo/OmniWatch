---
title: OmniWatch
emoji: 🌍
colorFrom: blue
colorTo: green
sdk: docker
app_port: 7860
pinned: false
---
<div align="center">

# OmniWatch

**Provenance-tracked OSINT situational awareness you can audit and self-host.**

Every signal carries its provider, license, fetch class (live/delayed/static/simulated/disabled),
event time vs fetch time, and a rules-based confidence score. When a source has no data, the UI
says so. Nothing is fabricated.

[![Rust](https://img.shields.io/badge/Server-Rust-Axum-000000?style=for-the-badge&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Next.js](https://img.shields.io/badge/Dashboard-Next.js%2016-000000?style=for-the-badge&logo=nextdotjs&logoColor=white)](https://nextjs.org/)
[![Rust tests](https://img.shields.io/badge/Rust%20tests-71%20(54%20unit%20%2B%2017%20API)-22c55e?style=for-the-badge)]()
[![Adapters](https://img.shields.io/badge/adapters-49-blueviolet?style=for-the-badge)]()
[![Layers](https://img.shields.io/badge/layers-39-0ea5e9?style=for-the-badge)]()
[![License](https://img.shields.io/badge/License-AGPL--3.0-green?style=for-the-badge)](LICENSE)

</div>

---

## What it is

- **Rust API server** (Axum + Tokio + SQLite): concurrent source sweeps with hard timeouts,
  SQLite history, SSE, alerting, API keys and live tracking in a single static binary.
- **49 source adapters** (count verified by the registry unit test and `npm run sources`):
  government hazard and economic feeds, marine/aircraft tracking, conflict and sanctions,
  cyber, health, SIGINT stations, and headline feeds.
- **39 toggleable map layers** in the Next.js dashboard across 8 tiers, with
  severity/time/source filters.
- **Provenance on every event** — `docs/DATA_INTEGRITY.md` defines the model and confidence
  rules; `provenance.timestampBasis` now states whether the timestamp is provider event time
  or fetch time.
- **Honest failure states** — disabled sources list the exact reason (missing key, retired
  API, blocked network) in `/api/adapters`, `/api/health`, and the Sources panel. Adapter
  errors are reported as errors rather than as healthy empty results.
- **History that survives restart** — SQLite-backed events/sweeps/health with retention and
  pagination (`/api/history`); the schema stays compatible with v2 databases.
- **Alerting that dedupes and retries** — stored rules (severity, keywords, bbox, sources,
  types) with webhook (Discord/Slack-compatible), Telegram, and SMTP channels. Failed
  deliveries retry with exponential backoff instead of being silently marked delivered.
- **A public API** — hashed API keys with enforced `read`/`admin` scopes, per-key rate
  limits, and an OpenAPI 3.1 spec (`docs/openapi.yaml`).

The server was converted from TypeScript/Express to Rust in v3.0.0. The audit, fixes and
migration notes are in [`docs/RUST_CONVERSION.md`](docs/RUST_CONVERSION.md). The dashboard
remains a Next.js static export that consumes the same HTTP/SSE contract.

Reference environment (2026-09-27, keys for AIS/Finnhub/FRED present): **32 live / 2 delayed /
15 disabled adapters**, 708 events, 100% with provenance. Full per-source evidence:
`docs/evidence/sweep-2026-09-27.md`. A 2026-12-15 Rust smoke run on a different host saw 49
adapters (32 live / 2 delayed / 15 disabled), 675 events, and 8 honest source errors.

## Quickstart (from a clean clone)

```bash
npm install                 # installs the dashboard client workspace
npm run build               # Next static export + cargo build --release
npm start                   # http://localhost:4100
```

`npm start` runs the Rust binary, which also serves the built dashboard, so relative API
calls just work. Keys are optional; without them, fewer layers have data but every status is
explained in the UI. Rust >= 1.89 (edition 2021) is required (dependencies pin that MSRV).

```bash
cp omniwatch-server/.env.example omniwatch-server/.env   # optional configuration
npm run dev                                              # Rust API server (cargo run)
npm run dev:client                                       # Next dev server on :3000
npm test                                                 # client vitest + cargo test
npm run typecheck && npm run lint                        # client checks
npm run lint:rust && npm run fmt:rust                    # Rust clippy -D warnings + rustfmt
npm run sources                                          # adapter status table (no network)
npm run sources -- --live                                # one real sweep, per-source health
```

Server-only development (from `omniwatch-server/`):

```bash
cargo run --bin omniwatch-server
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
cargo run --bin sources -- --live
```

### Docker

```bash
docker build -t omniwatch .
docker run --rm -p 7860:7860 --env-file omniwatch-server/.env -v omniwatch-data:/app/server/data omniwatch
# or
docker compose up --build -d
```

The image builds the dashboard with Node, compiles the Rust server in a separate stage, and
runs as a non-root user on `debian:bookworm-slim` with one binary. See `docs/DEPLOYMENT.md`
for Hugging Face Spaces, VPS, TLS, and troubleshooting.

## Provenance model (short version)

```jsonc
{
  "id": "usgs-us6000txyf",
  "source": "usgs",
  "title": "M 4.3 - Iceland region",
  "severity": "moderate",
  "coordinates": { "longitude": -17.22, "latitude": 68.92 },
  "sourceTimestamp": "2026-09-27T10:57:07.641Z",   // provider event time
  "fetchedAt": "2026-09-27T11:44:35.000Z",          // our fetch time
  "provenance": {
    "fetchClass": "live",
    "provider": "USGS Earthquake Hazards Program",
    "license": "Public domain (USGS)",
    "attribution": "USGS Earthquake Hazards Program",
    "confidence": 0.98,
    "timestampBasis": "source"                      // "fetch" when no provider time exists
  }
}
```

`fetchClass` meanings: `live` (fetched now), `delayed` (inherently lagged), `static`
(reference with `verifiedAsOf`, hidden by default), `simulated` (synthetic; alert tests only),
`disabled` (no data emitted; reason exposed). The dashboard's **LIVE/DELAYED ONLY** filter is
on by default.

## Source status (highlights)

| Adapter | Class | Notes |
|---|---|---|
| usgs, noaa-weather, noaa-swpc, safecast, gdacs volcanoes | live | Keyless agency feeds |
| adsb.lol military aircraft | live | Correct `/v2/mil` endpoint; **ODbL 1.0 attribution** |
| OpenSky flights | key-gated + bbox | OAuth2 client credentials (or opt-in anonymous) and `OPENSKY_BBOX` required; also drives live aircraft tracking |
| AISStream vessels | key-gated | One managed WebSocket, bounded 10-minute snapshot; never fabricated |
| GDELT | live | DOC 2.0 headlines (no geocoding); GEO API retired |
| CelesTrak satellites | delayed | Positions propagated from TLE elements with SGP4 |
| OSM military bases, PeeringDB data centers | live | ODbL/attribution displayed per event |
| Reddit | disabled without OAuth | `.json` endpoints return 403 since 2026-05-28 |
| FRED, FIRMS, OpenAQ, ACLED, EIA, Cloudflare, GFW, PatentsView, Reddit | key-gated | Reported as `disabled` with the missing key names until configured |

Full matrix: `docs/DATA_SOURCES.md`.

## API (see `docs/openapi.yaml`)

| Method | Path | Notes |
|---|---|---|
| GET | `/api/adapters` | Registry: fetch class, license, missing keys, disabled reasons |
| GET | `/api/events` | Filters: `source`, `severity`, `eventType`, `fetchClass`, `timeRange`, `hideNonLive`; invalid filter values return JSON 400 |
| GET | `/api/health` | Per-source health, circuit breaker state, SSE client count, runtime/version |
| GET | `/api/delta` | New / removed / escalated vs previous sweep |
| GET | `/api/history` | Paginated stored events (`cursor`, `limit`, filters) |
| GET | `/api/history/sweeps`, `/api/history/events/:id` | Sweep list and single stored event |
| GET | `/api/stream` | SSE sweep notifications with monotonic ids, keepalive, 200-frame replay ring (`Last-Event-ID`) |
| GET | `/api/live-tracking` | Aircraft/vessel snapshot + per-class status |
| POST | `/api/chat` | J.A.R.V.I.S (rate limited; offline fallback; `CHAT_ENABLED=false` disables) |
| POST | `/api/sweep` | Manual sweep (admin key when configured; locked in production without one) |
| GET/POST/PUT/DELETE | `/api/alert-rules` | Rules; reads are keyed when `REQUIRE_API_KEY`, writes require admin |
| POST | `/api/alert-rules/test` | Synthetic delivery test to configured channels (admin) |
| GET/POST/DELETE | `/api/admin/keys` | API key issuance (returned once), list, revoke (admin) |
| POST | `/api/client-errors` | Rate-limited dashboard error reports; GET is admin-only |

Admin endpoints accept `X-Admin-Key: <ADMIN_API_KEY>` (or `Bearer <ADMIN_API_KEY>`), and also
an issued API key with the `admin` scope. When `REQUIRE_API_KEY=true`, public reads require
`Authorization: Bearer ow_...` (and the SSE stream also accepts `?api_key=ow_...` because
`EventSource` cannot set headers). Invalid keys are rejected with JSON 401 and rate limited.

```bash
curl -s http://localhost:4100/api/events?severity=critical | jq '.count, .provenanceCounts'
curl -s -X POST http://localhost:4100/api/admin/keys \
     -H "X-Admin-Key: $ADMIN_API_KEY" -H 'Content-Type: application/json' \
     -d '{"name":"partner","scopes":["read"]}'
```

## Configuration

| Variable | Default | Purpose |
|---|---|---|
| `PORT` | `4100` | Server port |
| `OMNIWATCH_ENV` / `NODE_ENV` | `development` | `production` enables CSP/strict CORS/admin locks |
| `REFRESH_INTERVAL_MINUTES` | `15` | Sweep cadence (clamped to >= 1) |
| `HISTORY_DB_PATH` / `HISTORY_RETENTION_DAYS` | `omniwatch-server/data/omniwatch.db` (or `./data/...` for an installed binary) / `30` | Persistence; v2 databases are reused |
| `ADAPTER_TIMEOUT_MS` | `60000` | Hard per-adapter timeout |
| `ADMIN_API_KEY` | _unset_ | Locks sweep/alert/key admin endpoints |
| `CORS_ORIGIN` | dev `*`, prod deny-remote | Allowed origins |
| `RATE_LIMIT_PER_MIN` / `CHAT_RATE_LIMIT_PER_MIN` | `120` / `10` | Token buckets |
| `REQUIRE_API_KEY` / `TRUST_PROXY` / `HSTS` | `false` / `false` / `false` | Auth and proxy/TLS behavior |
| `OLLAMA_HOST` / `OLLAMA_MODEL` / `OLLAMA_API_KEY` | `http://127.0.0.1:11434` / `gemma3:27b` | Chat + correlation |
| `LLM_CORRELATION_ENABLED` / `CHAT_ENABLED` | `true` / `true` | LLM features |
| `OPENSKY_CLIENT_ID` / `OPENSKY_CLIENT_SECRET` / `OPENSKY_BBOX` | _unset_ | Live flights (bbox required) |
| `AISSTREAM_API_KEY` / `AISSTREAM_BBOXES` / `AIS_SNAPSHOT_TTL_MS` | _unset_ | Live vessels |
| `CARRIER_MMSIS` | _unset_ | Verified MMSI list for carrier tracking |
| `FIRMS_MAP_KEY`, `FRED_API_KEY`, `FINNHUB_API_KEY`, `EIA_API_KEY`, `ACLED_API_KEY`+`ACLED_EMAIL`, `CLOUDFLARE_API_TOKEN`, `GFW_API_KEY`, `OPENAQ_API_KEY`, `PATENTSVIEW_API_KEY`, `REDDIT_CLIENT_ID`+`REDDIT_CLIENT_SECRET` | _unset_ | Key-gated sources (each reports `disabled` until set) |
| `ALERT_WEBHOOK_URL` (`DISCORD_WEBHOOK_URL`), `TELEGRAM_BOT_TOKEN`+`TELEGRAM_CHAT_ID`, `SMTP_*`/`ALERT_EMAIL_TO` | _unset_ | Alert delivery channels |
| `CLIENT_DIR` | auto-detected | Static dashboard directory (defaults to `omniwatch-client/out` or `client/out`) |
| `RUST_LOG` | `info` | Rust tracing filter |

The full, commented list lives in `omniwatch-server/.env.example`.

## Screenshots

> Placeholder: add `docs/assets/dashboard.png` (map + provenance popup), `docs/assets/sources.png`
> (per-source health), and `docs/assets/alerts.png` (rule manager). A 60–90 s demo script is in
> `docs/PRODUCT.md`.

## Repository layout

| Path | Contents |
|---|---|
| `omniwatch-server/` | Rust crate (`src/`, `tests/`, `Cargo.toml`, `.env.example`) |
| `omniwatch-client/` | Next.js 16 static dashboard |
| `docs/` | Architecture, data sources/integrity, deployment, audit, `RUST_CONVERSION.md`, OpenAPI |
| `publish_hf.py` | Hugging Face Space publisher with secret preflight |

## License, attribution, and source offer

OmniWatch is **AGPL-3.0** (`LICENSE`). It is a derivative work of
[Crucix](https://github.com/calesthio/Crucix) by @calesthio (AGPL-3.0); see `NOTICE` for full
attribution. If you interact with an OmniWatch instance over a network, you are entitled to the
corresponding source of that version; this repository is the reference source and the dashboard
links to it.

Data belongs to its providers. Attribution and license labels travel with every event and are
shown in the UI. Third-party terms apply; this project ships no paid data.

## Disclaimer

Not an operational, safety-critical, or decision-making system. Upstream feeds can be delayed,
wrong, or unavailable. Check provenance before acting. See `SECURITY.md` for the vulnerability
disclosure process.

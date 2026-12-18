# Changelog

## 3.1.0 — 2026-12-18

### Data you can trust (Phase 0)

- **Data kinds.** Every adapter and row now has a `kind`: `signal` (discrete event), `track`
  (moving position), `reference` (static context layer) or `series` (periodic value). The
  policy lives in one table (`sources/registry.rs::data_policy`) and is exposed on
  `/api/adapters`. Reference rows never carry severity. The dashboard feed, counters and
  ticker show signals only; the map still shows every layer.
- **Freshness.** Rows whose provider time is older than their adapter's `maxAgeMs` are
  dropped at the sweep boundary and again at assembly (cached rows age too).
- **Safecast** now queries by capture time (last 24 h) instead of upload time, which had
  surfaced readings from 2000–2025 as live "critical" radiation.
- **WHO** Disease Outbreak News is ordered newest-first (items from ~2005 were shown).
- **GDACS** uses the provider's current-event list (`EVENTS4APP`, `iscurrent`), source id is
  now `gdacs` (was `gdacs-volcano`), metadata carries `fromDate`/`toDate`.
- **IODA** marks outages whose window has closed as "(ended)" and caps them at moderate.
- **AISStream** timestamps (Go `time.String()` format) are parsed to RFC 3339.
- **Honest health.** Open-circuit and never-succeeded sources count as failing;
  `/api/health` reports `status: degraded`, `failingSources[]` and `kindCounts`.
- **`/api/events`**: `kind`, `bbox`, `since`, `minConfidence`, `sort`, `limit`/`offset`
  (with `matched`, `nextOffset`), and a weak `ETag` with `304 Not Modified` revalidation.
- History rows store `kind` (automatic `ALTER TABLE` migration).

## 3.0.0 — 2026-12-15

### Rust rewrite of the API server

- Replaced the TypeScript/Express server with a Rust/Axum + Tokio crate
  (`omniwatch-server/Cargo.toml`): same HTTP/SSE contract, same SQLite schema. The Next.js
  dashboard is unchanged and served from the same binary.
- Ported all 49 adapters (grouped as natural, transport, strategic, economics, society),
  SGP4 satellite propagation (`sgp4`), OAuth token caches (OpenSky, Reddit, ACLED), AISStream
  websocket (`tokio-tungstenite`), Ollama chat/correlation over HTTP, SMTP via `lettre`,
  SQLite via `rusqlite` (bundled, WAL).
- Removed the TypeScript server sources, workspace entry and lockfile entries. Root
  `package.json` scripts now build/run/test both the client and the Rust server; `npm run
  sources` is a Rust CLI (`--live` runs a sweep).
- New Dockerfile: Node static export → Rust release build → Debian slim runtime, non-root,
  curl healthcheck. CI now runs rustfmt, clippy `-D warnings`, `cargo test` and a release
  build alongside the client checks.

### Fixed in the rewrite (full detail in `docs/RUST_CONVERSION.md`)

- Security: API-key scopes are enforced; admin-scoped issued keys work; SSE respects
  `REQUIRE_API_KEY`; secret-bearing URLs are stripped from error messages; admin and
  invalid-key attempts are rate limited; client error logs are sanitized; all API errors are
  JSON; API responses are no-store; request ids and HSTS option.
- Alerts: failed deliveries now retry with backoff (new `attempts`/`next_retry_at` columns,
  auto-migrated); rules are validated (bbox/keywords/channels); previously any delivery row
  was treated as delivered, silently losing alerts.
- Data: FRED critical severity branches fixed; adapters propagate errors instead of
  reporting healthy zero counts; `null` coords no longer become 0; timestamps are parsed
  safely; OpenSky requires a bbox and honours anonymous mode; adapters read injected config
  instead of `process.env`.
- Engine: concurrent sweeps are serialized (no stale success); per-adapter timeouts cancel
  work; LLM correlation backs off for 5 minutes after failures and only escalates known
  candidate ids from a compact projection; provenance gains `timestampBasis`.
- Live tracking: AIS position cache is bounded/pruned, heading 511 normalised, failed
  OpenSky refreshes no longer storm on every poll.
- SSE: real 200-frame replay ring with monotonic ids (`Last-Event-ID`), client cap guard;
  shutdown cancels streams and checkpoints the WAL.
- Config numbers are clamped; API-key last-used writes are throttled.

### API notes

- Additive: `/api/health` adds `success`, `runtime`, `version`, `memory.rss`; SSE `connected`
  carries `replay`/`replayed`; events carry `provenance.timestampBasis`.
- Stricter validation: invalid event filters, alert rules, scope names and API ids return
  JSON 400; malformed Bearer tokens return 401; unknown query filters are no longer silently
  ignored.
- New optional env vars: `OMNIWATCH_ENV`, `ADAPTER_TIMEOUT_MS`, `LLM_CORRELATION_ENABLED`,
  `CHAT_ENABLED`, `HSTS`, `KIWISDR_URL`, `CLIENT_DIR`, `RUST_LOG`.

## 2.0.0 — 2026-09-27

### Integrity (breaking changes to the event contract)

- Added `provenance` to every event: `fetchClass` (`live|delayed|static|simulated|disabled`),
  `fetchedAt`, `sourceTimestamp`, `provider`, `sourceId`, `license`, `attribution`,
  `confidence`, plus `statusNote`/`verifiedAsOf` where relevant.
- `coordinates` is now nullable; non-geolocated events (headlines, prediction markets) are
  never plotted at {0,0}.
- Removed all fabricated data: fake AIS chokepoint vessels, GDELT fallback events, fishing
  hotspot counts, EPA RadNet "Normal" readings, carrier positions, static WHO/KiwiSDR/
  Safecast/DeepState/Polymarket fallbacks, and the dead `radiation.ts` module.
- Converted curated static datasets to live queries: military bases (OSM Overpass), power
  plants (OSM, opt-in), data centers (PeeringDB); EIA/ACLED/Cloudflare/GFW are key-gated live.
- Replaced the index-aligned sweep arrays with a 49-adapter registry; per-source health and
  a circuit breaker with exponential backoff are exposed at `/api/health` and `/api/adapters`.
- Delta/dedupe now uses stable deterministic IDs and provider timestamps.
- Retired broken feeds with explicit reasons (Reddit `.json` 403, Reuters dead, TinyGS 404,
  Amtrak encrypted payload, GDELT GEO 404 → DOC 2.0 headlines).

### Sources

- OpenSky: OAuth2 client-credentials token cache, bounded bounding-box queries, anonymous
  mode opt-in only.
- AISStream: one managed reconnecting WebSocket with a bounded snapshot TTL; carriers track
  only configured, verified MMSIs.
- GDELT: DOC 2.0 with hash IDs and retries; no fallback events.
- NOAA: polygon centroid + 50-alert cap; NOAA SWPC parser updated to the new payload.
- Reddit: OAuth2-only (disabled without credentials).
- RSS: BBC World, The Guardian, Al Jazeera (verified live).
- Volcanoes via GDACS; internet outages via the current IODA outages API; data centers via
  PeeringDB; PeeringDB/OFAC retry with backoff.

### Product

- SQLite (better-sqlite3) `HistoryStore`: sweeps, events, source health, retention,
  pagination (`/api/history`), restart durability.
- Alert engine: stored rules, persisted dedupe (one alert per rule/event/channel), generic
  webhook (Discord/Slack compatible), Telegram, SMTP; local test endpoint.
- API keys: hashed storage, `read`/`admin` scopes, per-key rate limiting, admin issuance.
- OpenAPI 3.1 spec (`docs/openapi.yaml`).
- Frontend: components extracted, provenance badges + legend, default live/delayed-only
  filter, severity/time/source filters, stale-data banner, responsive <900px, runtime API
  base (`NEXT_PUBLIC_API_BASE`), marker cap; `flights`/`flight` bug fixed.

### Security

- `publish_hf.py --check` preflight refuses to upload non-template `.env` files and scans for
  hardcoded secrets.
- Server: configurable CORS, per-IP token-bucket rate limiting (stricter for chat),
  `ADMIN_API_KEY` guard, JSON 404 for unknown API routes, security headers, body limits,
  SSE client cap.
- `SECURITY.md` with disclosure process and scope.

### Build / DevX

- Root npm workspace with `install/build/start/dev/test/lint/typecheck/sources` scripts.
- Server scripts (`dev/build/start/typecheck/test/check:sources/verify:counts`); client
  `typecheck`/`test`.
- Multi-stage Dockerfile (non-root, no source mutation, healthcheck) + `docker-compose.yml`
  + `.dockerignore`.
- GitHub Actions CI: install, typecheck, lint, tests, build, integrity greps, secret preflight.
- `.env.example` replaces the stale `.env.template`.
- 60 server tests + 6 client tests; `typescript.ignoreBuildErrors` removed.

### Licensing

- Added `LICENSE` (full AGPL-3.0) and `NOTICE` with upstream Crucix attribution and the
  network-use source offer; UI ticker links to the source.

### Breaking API notes

- `/api/events` events include `provenance`; `coordinates` may be `null`; `/api/events`
  response now includes `refreshIntervalMs` and `provenanceCounts`.
- `/api/health` now includes `sourceHealth`, `totalSources`, `liveSources`,
  `disabledSources`, `errorSources`; `sweepDurationMs` is retained.
- `/api/live-tracking` adds `status` with per-class fetch class and notes.
- New routes: `/api/adapters`, `/api/history*`, `/api/alert-rules*`, `/api/admin/keys*`.

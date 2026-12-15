# Rust conversion (v3.0.0) — audit, rewrite and improvements

Date: 2026-12-15

The API server was rewritten from TypeScript/Express to **Rust/Axum**. The Next.js
dashboard is intentionally unchanged: it is a static export that consumes the same HTTP/SSE
contract, so the rewrite is drop-in for the UI. Converting a MapLibre/React UI to
Rust/WASM would add risk for no runtime benefit; the server is where the concurrency,
persistence, network I/O, security and reliability problems lived.

The old TypeScript server sources were removed from `omniwatch-server/src` (they remain in
git history; `docs/AUDIT.md` and `docs/FINAL_REPORT.md` describe the v2 TypeScript state).

## Result at a glance

| | v2 (TypeScript) | v3 (Rust) |
|---|---|---|
| HTTP | Express 5 | Axum 0.8 / hyper |
| Async runtime | Node event loop, `Promise.race` timeouts | Tokio, cancellable tasks |
| Database | better-sqlite3 | rusqlite (bundled SQLite), same schema |
| Realtime | `ws` + SSE `res.write` | tokio-tungstenite + Axum SSE |
| Email | nodemailer | lettre (rustls) |
| Satellite propagation | satellite.js | `sgp4` crate |
| LLM client | `ollama` npm SDK | direct `/api/chat` HTTP |
| Tests | 60 server (vitest) | 54 unit + 17 HTTP integration (cargo test) |
| Binary | Node + node_modules | one static binary, no runtime deps |
| Image | single container, non-root | multi-stage, non-root, curl healthcheck |

Verified locally on Windows with Rust 1.100: `cargo fmt --check`, `cargo clippy
--all-targets -- -D warnings`, `cargo test` (71 passing), release build, and a live smoke
run. The live smoke run (this machine's `.env`, `ADAPTER_TIMEOUT_MS=6000`) reported **49
adapters: 32 live, 2 delayed, 15 disabled**, 675 events, and served the built dashboard
(`GET /` 200, 61 kB) with `/api/health`, `/api/events`, `/api/delta`, `/api/history`,
`/api/live-tracking` all returning the expected shapes. Eight live sources honestly
reported errors (GDELT/mil-bases/CelesTrak/IODA/CCTV/Overpass timeouts under the artificial
6 s limit; Finnhub index quote not on the free tier; ReliefWeb HTTP 410). None returned
fabricated data.

## Flaws found in the TypeScript server (and what the rewrite does about them)

### Security

1. **API-key scopes were never enforced.** `resolveApiKey` stored `req.apiKeyScopes` but no
   handler ever read it, and the `admin` scope was dead: admin endpoints only accepted
   `ADMIN_API_KEY`. A `read` key could do everything a read key should and there was no way
   to use an issued `admin` key. → Rust checks scopes, accepts admin-scoped keys on admin
   endpoints, and limits `read` keys to reads. Issuing unknown scope names now returns 400
   (previously `["bogus"]` filtered down to an empty scope list and still issued a key).
2. **SSE bypassed `REQUIRE_API_KEY`.** `/api/stream` never ran `resolveApiKey`, so event
   counts/timestamps leaked to anonymous clients when API keys were required. → the stream
   route runs the auth + rate-limit middleware; because `EventSource` cannot set headers it
   also accepts `?api_key=ow_...` (documented).
3. **Secret-bearing upstream URLs could reach `/api/health` / logs.** FRED, FIRMS, Finnhub,
   EIA and others put keys in query strings; raw `fetch` rejections include the URL, and
   provider errors were persisted as `lastError` and exposed. → Rust uses
   `reqwest::Error::without_url()` and reports only the host; `npm run sources` never prints
   values. Only key *names* appear in adapter metadata.
4. **Admin auth was not rate limited** and the comparison short-circuited on length. →
   constant-time comparison; failed admin attempts consume a per-IP bucket; invalid
   `ow_` key attempts consume the general IP bucket.
5. **Client-error reports allowed log injection** (message/stack/URL logged verbatim with
   raw newlines) and full stacks were logged. → control characters are stripped,
   lengths bounded, stacks logged only at debug level, and the endpoint has its own 30/min
   per-IP bucket. Stored reports remain capped at 50.
6. **Default Express error handling** produced HTML error pages for malformed JSON, CORS
   failures and unexpected errors. → every API error (JSON parse, body too large, invalid
   query/path, rate limit, 404) is JSON `{success:false,error,...}`. Unknown API routes still
   return JSON 404.
7. **No `Cache-Control: no-store` on API data**, no request-id. → API responses get
   `Cache-Control: no-store` (except SSE which uses `no-cache`), `X-Request-Id`, the
   existing security headers, CSP in production plus `object-src 'none'; base-uri 'self';
   form-action 'self'`, optional HSTS.
8. **Empty `ADMIN_API_KEY` + non-production `NODE_ENV` left `POST /api/sweep` open.** This
   remains the documented development convenience, but production locks it (503), admin
   endpoints are 503 without a key, and issued admin-scoped keys work without
   `ADMIN_API_KEY`.

Residual and intentional: the production CSP still allows `'unsafe-inline'` scripts/styles
because the Next.js static export needs them; tightening that needs a nonce/hash pass in the
client build. No user accounts/multi-tenancy exist.

### Data integrity and correctness

1. **FRED severity branches were unreachable.** `UNRATE > 7` and `BAMLH0A0HYM2 > 8` were
   checked after their lower thresholds, so critical was never returned. → critical is
   checked first; unit test covers it.
2. **Failed alerts were never retried.** `alert_deliveries` stored an `error` row, and
   `wasDelivered` treated *any* row as delivered, permanently swallowing the alert after a
   transient webhook/SMTP failure. → only `status='sent'` suppresses delivery; failures get
   `attempts` and `next_retry_at` with exponential backoff (30 s → cap 1 h). Existing DBs are
   migrated with `ALTER TABLE ADD COLUMN`.
3. **Alert rules were unvalidated.** Bad bboxes, empty keywords, arbitrary channel ids (which
   silently delivered nowhere) and invalid names were stored. → typed serde parsing + bounds
   and channel validation return 400 `invalid_rule`.
4. **OpenSky was mislabeled and could storm upstream.** The adapter claimed `live` with
   credentials but no `OPENSKY_BBOX` (while its own note said bbox was required), and
   `allowAnonymous` could never work because the adapter finalizer disabled it for missing
   keys. Live tracking updated `lastAircraftFetch` only on success, so a failing upstream was
   retried on every `/api/live-tracking` poll. → the adapter is live only when
   (credentials OR anonymous) AND bbox; anonymous no longer requires keys; live refresh
   records attempts (success or failure), is single-flight and throttled to 15 s.
5. **Adapters that swallowed failures reported healthy zero counts.** FIRMS, OpenAQ,
   Finnhub, FRED, Yahoo Finance, Amtrak/DigiTraffic, Overpass infrastructure and others
   returned `[]` from `catch` blocks. → adapters return errors to the health tracker (partial
   multi-provider sources still return the successful subset). The smoke run shows honest
   `error` rows instead of silent zeros.
6. **Config was read inconsistently.** Several adapters used `process.env` directly while
   the registry decided enabled/disabled from a different `loadConfig()` object, and
   `.env`/tests could disagree. → one `Config` is injected through `AdapterCtx`; a test
   proves registry key detection uses that object, not ambient env.
7. **`Number(null) === 0` and unchecked coordinates.** Missing longitude/latitude became
   `0` in several adapters (Null-Island-style artifacts), NaN time values could throw
   `toISOString()` for a whole source, and many adapters never validated coordinate ranges.
   → `null` is never coerced to zero, `valid_coord` enforces ranges/finiteness, timestamp
   parsing is lenient but returns `None` instead of throwing.
8. **Event time vs fetch time was inferred implicitly.** `normalizeEvent` treated an absent
   `sourceTimestamp` as the event's timestamp, so adapters that accidentally used `now()`
   looked like provider-timed events. → adapters now state it explicitly, and provenance
   carries `timestampBasis: "source" | "fetch"`.
9. **Alert condition matching crashed on non-string metadata** (`description.toLowerCase`).
   → defensive string extraction.
10. **Sweep concurrency returned stale data as success.** If a sweep was already running,
    `run()` returned the previous result and `POST /api/sweep` answered `success:true`.
    → callers serialize on an async mutex and each gets a real sweep; adapter work is
    cancelled at the timeout instead of continuing in the background.
11. **LLM correlation hedged every sweep.** A failed Ollama call retried every sweep (up to
    20 s each), the full event metadata was sent (token bloat + prompt-injection surface),
    and any event id returned by the model was escalated. → 5-minute failure cooldown,
    compact candidate projection (id/title/type/severity/coords/time only, live/delayed
    only), ids must be in the candidate set, capped at 25, original severity preserved in
    `metadata.correlationOriginalSeverity`.
12. **Live tracking state leaks.** AIS positions were never pruned (TTL only filtered on
    read); `TrueHeading` 511 ("not available") became 511°; cached health reported latency 0
    and lost its note. → AIS map is capped (50k) and pruned (2 h) on insert, headings outside
    0–360 normalise to 0, cache hits keep an explanatory note.
13. **Config could busy-loop.** `REFRESH_INTERVAL_MINUTES=0` produced an interval of 0; a
    negative retention or limit was accepted. → all numeric env vars are clamped
    (refresh ≥ 1 min, retention ≥ 1 day, limits bounded); invalid booleans fall back safely.
14. **SSE replay was fake.** On reconnect with `Last-Event-ID`, the server re-sent only a
    summary of the latest sweep with a new id and `replay: false`; missed frames were lost.
    → a bounded 200-frame ring with monotonic ids replays every missed frame; the connected
    frame reports `replay` and `replayed`. Ring/broadcast are bounded and the client cap is
    counted with a drop guard.
15. **Shutdown could hang.** `server.close()` waits for open SSE responses and no DB
    checkpoint was done. → a cancellation token ends SSE handlers, graceful shutdown stops
    intervals and AIS sockets, and the SQLite WAL is checkpointed on exit.
16. **Write amplification:** every API-key request wrote `last_used_at`. → throttled to once
    per 60 s per key.
17. **Operation count limits:** `GET /api/history/sweeps?limit=1000000000` was unbounded;
    `GET /api/adapters` reported stale `disabledReason` for enabled adapters; `openapi.yaml`
    had drifted. → limits clamped (sweeps ≤ 200), enabled adapters never carry a disabled
    reason, spec updated.

### Lackings (product/engineering) and their status

- **No cross-source entity resolution** (the same quake/fire can appear from several
  adapters). Not attempted in this rewrite; still a roadmap item, now easier because IDs and
  normalization are centralized.
- **Alert-rule UI missing** (API only). Frontend unchanged.
- **Frontend structural gaps** (no clustering/virtualization, no shareable URL state, no
  i18n) remain; see `docs/ROADMAP.md`.
- **No metrics/tracing export** (Prometheus/OpenTelemetry). v3 has structured tracing logs
  with request ids and no query-string logging, but no metrics endpoint.
- **Alert state is per-instance** (in-memory cache + SQLite); multi-replica deployments need
  a shared queue/lock. Not changed.
- **Live-tracking remains a lazy GET that can trigger an upstream call** (now throttled and
  single-flight, and normally refreshed by the background loop).
- **Email delivery code has no automated test** (no SMTP in CI); webhook/Telegram are
  covered by formatting/unit tests only.

## Rust architecture

| Path | Responsibility |
|---|---|
| `src/main.rs` | Config load, tracing, initial/periodic sweep, live loop, graceful shutdown |
| `src/lib.rs` | Module exports, `create_app` |
| `src/app.rs` | `AppContext` wiring, sweep observer (history + SSE + alerts), client-dir discovery |
| `src/model.rs` | `OmniEvent`, provenance, severity/fetch class, normalization, `SweepResult` |
| `src/config.rs` | Validated env config (`OMNIWATCH_ENV` with `NODE_ENV` fallback) |
| `src/sources/registry.rs` | The 49-adapter catalogue and missing-key derivation |
| `src/sources/{natural,transport,strategic,economics,society}.rs` | Adapters, grouped by domain |
| `src/sources/health.rs`, `helpers.rs` | Per-source health/circuit breaker; time/geo/HTTP helpers |
| `src/pipeline/sweep.rs` | `JoinSet`-based parallel sweep, hard per-adapter timeouts, cache, observer |
| `src/pipeline/llm.rs`, `delta.rs` | Ollama chat/correlation and sweep delta |
| `src/live.rs` | Shared OAuth token caches, AISStream websocket manager, OpenSky live tracking |
| `src/store/history.rs`, `api_keys.rs` | SQLite history/pagination/retention; hashed API keys |
| `src/alerts/*` | Rule storage/validation/matching, delivery retry, webhook/Telegram/SMTP |
| `src/http/*` | Router, auth/rate-limit/admin middleware, handlers, SSE stream |
| `src/sse.rs`, `ratelimit.rs`, `error.rs` | Replay ring, token buckets, JSON errors |
| `src/bin/sources.rs` | `npm run sources` (`--live` performs one sweep and prints health) |

Design notes:

- Adapters are `AdapterMeta + Arc<dyn Fn(AdapterCtx) -> BoxFuture<...>>`, so tests build fake
  adapters with `static_adapter` and production uses the registry macro.
- The sweep spawns one Tokio task per adapter and joins on a `JoinSet`; a timeout drops the
  future (cancelling in-flight network work). Results are ordered by registry index.
- SQLite access is a short `std::sync::Mutex<Connection>` (never held across `.await`),
  WAL mode, `busy_timeout`, one transaction per sweep. The schema is byte-compatible with v2
  (`events`, `sweeps`, `source_health`, `api_keys`, `alert_rules`, `alert_deliveries`), so an
  existing `data/omniwatch.db` can be reused; only `alert_deliveries` gains two columns via
  an idempotent `ALTER TABLE`.
- `AppContext::build` installs a synchronous observer that persists the sweep, broadcasts
  the SSE frame, and spawns alert evaluation for newly seen events. Tests therefore see
  history immediately after `engine.run()`.

## API compatibility and intentional behavior changes

All existing routes and response shapes are kept. Additive/changed behavior:

- `provenance.timestampBasis` is added; `/api/health` adds `success`, `runtime`, `version`,
  `memory.rss`; SSE `connected` adds `replayed`.
- Malformed JSON/unknown `/api/*`/invalid query filters return JSON `4xx` with
  `{success:false,error,message}`; previously some were HTML or silently ignored.
- A malformed `Authorization: Bearer` value returns 401 `invalid_api_key`; invalid keys are
  rate limited by IP.
- Invalid alert rules (bad bbox, unknown channels, invalid scope names) return 400 instead
  of being stored/filtered.
- Issued API keys with `admin` scope can call admin endpoints; admin endpoints also accept
  the admin key as before.
- `NODE_ENV` is still read; `OMNIWATCH_ENV` takes precedence.
- New optional env vars: `ADAPTER_TIMEOUT_MS`, `LLM_CORRELATION_ENABLED`, `CHAT_ENABLED`,
  `HSTS`, `KIWISDR_URL`, `CLIENT_DIR`, `RUST_LOG`.
- `npm run build` now builds the dashboard and the Rust release binary; `npm start` runs the
  Rust server; `npm test` runs client vitest + `cargo test`; `npm run sources` runs the Rust
  registry/sweep CLI. The server is no longer an npm workspace (root `package-lock.json`
  updated).

## Migration

```bash
npm install                      # client workspace only
npm run build                    # Next static export + cargo release build
npm start                        # Rust API server on :4100 (from repo root)
npm test                         # client tests + Rust tests
cargo test --manifest-path omniwatch-server/Cargo.toml   # server only
npm run sources                  # registry table; add: npm run sources -- --live
```

Existing deployments: keep `omniwatch-server/.env` and the SQLite file (`data/omniwatch.db`).
The binary opens the v2 database, records new sweeps and auto-adds the alert retry columns.
Replace the Node process with the `omniwatch-server` binary, update the Docker image
(Dockerfile now builds Node client → Rust server → Debian slim runtime), and keep the data
volume at `/app/server/data`.

## Verification

```text
cargo fmt --check                                  → clean
cargo clippy --all-targets -- -D warnings          → clean
cargo test                                         → 54 unit + 17 integration passing
cargo run --bin sources                            → 49 adapters: {live:32, delayed:2, disabled:15} (this .env)
live server smoke (port 4123, temp DB)             → /api/health 200 operational,
                                                     /api/adapters 200 total=49,
                                                     /api/events 200 count=593 filtered,
                                                     /api/history 200, /api/live-tracking 200,
                                                     /api/nope 404 application/json,
                                                     / 200 text/html (61,592 bytes)
```

The live run used real upstreams; upstream availability is inherently variable. CI does not
call external providers (the adapter tests are parser/unit tests and the HTTP tests use
static fake adapters).

## Not done / caveats

- No Docker daemon was available on this host, so `docker build` was not executed. The
  Dockerfile's client and server steps were exercised separately (client `out` already
  exists and served by the Rust server; Rust release build succeeds).
- Windows `memory.rss` reports 0 (Linux reads `/proc/self/statm`).
- The dashboard remains Next.js; a Rust/WASM UI is out of scope for this pass.
- External provider contracts were ported from the v2 implementations verified 2026-09-27;
  the live smoke run confirmed the process but not every adapter (keys absent on this host
  for several). Parser fixes are unit-tested, not integration-tested against live APIs.
- No external security audit or `cargo audit` was run in this session.

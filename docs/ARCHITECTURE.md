# Architecture

```
                       ┌─────────────────────────────────────────────┐
                       │  omniwatch-client (Next.js 16, static)       │
                       │  MapLibre GL · layer panel · provenance UI   │
                       │  J.A.R.V.I.S chat · filters · stale banner   │
                       └───────────────┬─────────────────────────────┘
                                       │ HTTP (relative /api by default) + SSE
                                       ▼
┌───────────────────────────────────────────────────────────────────────────┐
│ omniwatch-server (Rust, Axum 0.8 + Tokio)                                  │
│                                                                           │
│  GET  /api/adapters        registry metadata (49 adapters, fetch classes) │
│  GET  /api/events          latest sweep, filters, provenance counts       │
│  GET  /api/health          per-source health, circuit breaker state       │
│  GET  /api/delta           new / removed / escalated vs previous sweep    │
│  GET  /api/history         paginated SQLite event + sweep history         │
│  GET  /api/stream          SSE sweep push (replay ring, event ids)        │
│  POST /api/chat            LLM chat, stricter rate limit, offline fallback│
│  POST /api/sweep           manual sweep (admin key in production)         │
│  GET  /api/live-tracking   aircraft/vessel snapshot + honest class status │
│  /api/alert-rules*         rules CRUD + channel test (admin for writes)   │
│  /api/admin/keys*          hashed API keys, scopes (admin)                │
│  /api/client-errors        rate-limited dashboard error reports           │
└──────────────┬────────────────────────────────────────────────────────────┘
               │
     ┌─────────┴──────────────┬───────────────────────┬────────────────────┐
     ▼                        ▼                       ▼                    ▼
 SweepEngine             HealthTracker            HistoryStore        AlertEngine
 49 adapters, per-       per-source state,        SQLite (rusqlite,   rules + persisted
 adapter cache by        consecutive failures,    WAL): sweeps,       dedupe + retry
 refreshMs, hard         exponential backoff      events, health,     backoff; webhook /
 timeouts (JoinSet)                               keys, alerts        Telegram / SMTP
     │
     ▼
 normalize_event() → EventProvenance → OmniEvent[] → SSE + store + alerts
```

The v3.0.0 rewrite moved the server from TypeScript/Express to Rust/Axum. The HTTP and SSE
contracts are unchanged for the dashboard; see `docs/RUST_CONVERSION.md` for the audit and
fix list.

## Module boundaries (`omniwatch-server/src`)

| Path | Responsibility |
|---|---|
| `main.rs` | Config load, tracing, initial/periodic sweep loop, live loop, graceful shutdown |
| `lib.rs` | Module exports and `create_app` |
| `app.rs` | `AppContext` wiring, sweep observer (history + SSE + alerts), static client discovery |
| `model.rs` | `OmniEvent`, provenance, severity/fetch class, normalization, sweep result |
| `config.rs` | Validated env config (one source of truth for defaults/clamps) |
| `sources/registry.rs` | 49-adapter catalogue with provenance/license/key metadata |
| `sources/{natural,transport,strategic,economics,society}.rs` | Adapter implementations |
| `sources/helpers.rs` | HTTP with sanitized errors, stable hashing, time/coordinate math |
| `sources/health.rs` | `HealthTracker`: statuses, failure counts, circuit breaker |
| `pipeline/sweep.rs` | `SweepEngine`: parallel adapters, cache, normalization, observer |
| `pipeline/delta.rs` | Pure diff logic (new/removed/escalated) |
| `pipeline/llm.rs` | Optional correlation + chat (Ollama HTTP), strict parsers, id validation |
| `live.rs` | Shared OAuth token caches, AISStream websocket, OpenSky live tracking |
| `store/history.rs` | SQLite persistence, retention, pagination, v2-compatible schema |
| `store/api_keys.rs` | Hashed API keys, scopes, revoke, throttled last-used writes |
| `alerts/*` | Rules, matching, validation, retry-aware delivery, webhook/Telegram/SMTP |
| `http/middleware.rs` | Auth, rate limit, admin/sweep guards, CORS, security headers, JSON bodies |
| `http/handlers.rs` | Route handlers |
| `http/mod.rs` | Router assembly (compression excludes SSE, body limit, fallbacks) |
| `sse.rs` | Replay ring, broadcast hub, client cap guard |
| `ratelimit.rs` | Token-bucket limiter keyed by API key or IP |
| `error.rs` | Uniform JSON errors |
| `bin/sources.rs` | Registry / per-source health CLI (`npm run sources`) |

## Sweep lifecycle

1. `SweepEngine::run()` serializes callers on an async mutex, then iterates the registry.
2. Disabled adapters are skipped (status `disabled`, reason recorded).
3. Open circuits are skipped until their backoff expiry (`3` consecutive failures → 30 s,
   doubling to a 30-minute cap).
4. Adapters within their `refresh_ms` window return cached normalized events (no upstream call);
   health records a cache note and `lastSuccessAt`.
5. Remaining adapters are spawned on a `JoinSet` under `ADAPTER_TIMEOUT_MS` (default 60 s).
   A timeout drops the future (cancelling network work); failures update health and never
   emit data.
6. `normalize_event` attaches provenance, `timestampBasis` and confidence.
7. Optional LLM correlation may escalate severity for known candidates with a recorded
   `metadata.correlation` and `correlationOriginalSeverity`; failures back off for 5 minutes.
8. The observer records the sweep in SQLite, broadcasts an SSE `sweep_complete` frame, and
   spawns alert evaluation for newly seen events.
9. `GET /api/delta` compares the current and previous sweep event sets.

## Frontend

`omniwatch-client/src/app/page.tsx` is a composition root; UI lives in `src/components/`
(`TopBar`, `FiltersBar`, `LayerPanel`, `StatusPanel`, `LiveFeed`, `JarvisChat`, `Ticker`,
`MapView`) with `src/lib/` for API access, layer definitions, formatting, and types.
The API base is `NEXT_PUBLIC_API_BASE` (empty = same origin); no host is hardcoded.
SSE is the primary update channel with a 60 s fallback poll; live positions poll at 15 s.

## Adding a source

1. Add an async function in the appropriate `sources/*.rs` module, returning
   `anyhow::Result<Vec<OmniEvent>>`.
2. Register it in `sources/registry.rs` with `AdapterMeta` (provider, license, attribution,
   confidence, fetch class, refresh interval, required env key names).
3. Use `AdapterCtx` for config/HTTP/clients; never read `process::env` in an adapter.
4. Propagate failures; return partial results only when some providers succeeded.
5. Add a parser unit test and run `cargo test`, `cargo clippy --all-targets -- -D warnings`,
   `cargo fmt --check`.

See `docs/DATA_INTEGRITY.md` → "Adding a source (30-minute checklist)".

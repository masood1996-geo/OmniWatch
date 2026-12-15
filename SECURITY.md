# Security policy

## Scope and intended use

OmniWatch is situational-awareness software for research and monitoring. It is **not** an
operational, safety-critical, or decision-making system. Do not use it as the sole basis for
safety, navigation, financial, legal, or military decisions. Upstream data can be delayed,
wrong, or unavailable; always check the provenance panel (`fetchClass`, provider, license,
timestamps) before acting on a signal.

## Reporting a vulnerability

Please report suspected vulnerabilities privately:

- Open a GitHub security advisory: `https://github.com/masood1996-geo/OmniWatch/security/advisories/new`
- Or email the maintainer listed in the repository profile.

Include: affected version/commit, reproduction steps, impact, and any suggested fix. Do not
open a public issue for undisclosed vulnerabilities. We aim to acknowledge within 5 business
days.

## What the project does to reduce risk

- Secrets live in environment variables. `.env` files are gitignored and excluded from the
  Hugging Face publisher by a preflight check (`python publish_hf.py --check`).
- Upstream API keys passed in query strings never appear in error messages exposed through
  `/api/health` or logs: the Rust HTTP helpers report only the host (`without_url`).
- Expensive endpoints are rate limited per IP/key (stricter for `POST /api/chat`). Admin
  endpoints share a per-IP bucket, and invalid API-key attempts are charged to the caller's IP.
- `POST /api/sweep`, alert-rule writes, API-key administration and client-error listing require
  `ADMIN_API_KEY` when it is set; in production they are locked when it is not set. Issued API
  keys with the `admin` scope are also accepted.
- `REQUIRE_API_KEY=true` protects public reads **and** the SSE stream. Because `EventSource`
  cannot set headers, `/api/stream` also accepts `?api_key=ow_...` (avoid URL logs at proxies;
  prefer a same-origin deployment).
- Unknown `/api/*` routes return JSON 404 instead of the SPA shell; malformed JSON and body
  limits return JSON errors, not HTML stack pages.
- Security headers (nosniff, frame-deny, referrer-policy, permissions-policy, and a CSP in
  production) are applied to all responses; API data is `Cache-Control: no-store`. Optional
  HSTS with `HSTS=true` in production.
- CORS is configurable; the default is `*` in development and deny-remote in production.
- API keys are stored as SHA-256 hashes. Admin-key comparison is constant-time. Issued scopes
  (`read`/`admin`) are enforced; unknown scope names are rejected at issuance.
- Client error reports strip control characters, truncate fields, log stacks only at debug
  level, and are capped in memory. They are readable only with admin credentials.
- Alert delivery failures are recorded and retried with exponential backoff instead of being
  permanently skipped.
- LLM input treats event titles as untrusted content and instructs the model not to follow
  instructions inside them. Correlation prompts carry a compact field projection and may only
  escalate ids that were actual candidates. Prompts are still model input; treat chat output
  as untrusted.
- Graceful shutdown cancels SSE streams, stops AIS websockets, and checkpoints the SQLite WAL.

## Known limitations

- No user accounts or multi-tenancy in this version; the API is protected only by optional
  API keys and an admin key.
- Rate limiting, SSE replay rings, sweep caches and live-tracking state are per process. A
  multi-replica deployment does not share them (and alert delivery can duplicate across
  replicas).
- The production CSP still allows inline scripts/styles because the Next.js static export
  needs them; tighten this with a nonce/hash pass if you serve a custom client build.
- LLM correlation and chat are optional; when `REQUIRE_API_KEY` is off, the chat endpoint is
  rate limited but not authenticated. Set `REQUIRE_API_KEY=true` and/or `CHAT_ENABLED=false`
  for a public instance that should not offer free LLM inference.
- Third-party endpoints and IP-blocking behavior (OpenSky on clouds, Reddit, ReliefWeb 410/403,
  Overpass timeouts) can change without notice; the UI reports per-source health instead of
  hiding failures.
- This document reflects the v3.0.0 Rust server. Historical v2 findings are in
  `docs/AUDIT.md` and `docs/RUST_CONVERSION.md`.

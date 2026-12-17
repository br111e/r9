# r9 — AI Router in Rust

Single-binary, 9router-compatible AI API router. Drop-in SQLite (`~/.9router`), multi-protocol translation, combos, quota & cost, CLI agent auto-config, and a pixel dashboard.

![r9 dashboard — cream theme](shot_cream.png)
![r9 dashboard — dark theme](shot_dark.png)
![r9 features tab](shot_features.png)

## Why

- **One static binary** (~7 MB), no Node runtime.
- **Drop-in** with 9router data: reads/writes `~/.9router/db/data.sqlite` (providerConnections, providerNodes, apiKeys, combos, kv, usageHistory).
- **Many protocols**: OpenAI chat completions (stream + non-stream), Anthropic `/v1/messages` (native SSE), OpenAI Responses, Gemini `generateContent`, plus auto-bridge.
- **Dashboard**: providers, combos, keys, quota, logs, bridge, security, CLI tools, playground.

## Quick start

```bash
cargo build --release
./target/release/r9 --host 127.0.0.1 --port 20128 --data-dir ~/.9router
```

Open `http://127.0.0.1:20128/` — log in with the password stored in `~/.9router` settings (bcrypt hash) or set a new one via `POST /api/settings`.

### CLI

```
r9 [--host 0.0.0.0] [--port 20128] [--data-dir ~/.9router] [--log-level info]
```

## Features

### Routing
- OpenAI-compatible providers with prefix routing (`xx/model`)
- Combos: `fallback` (priority) and `round-robin` (rotation)
- Automatic per-model cooldown (30–60s) and failover to the next candidate
- Models + combos exposed on `/v1/models`

### API compatibility
| Endpoint | Notes |
|---|---|
| `POST /v1/chat/completions` | stream + non-stream |
| `POST /v1/messages` | Anthropic native, SSE `message_start..message_stop`, `tool_use ↔ tool_calls` |
| `POST /v1/responses` | OpenAI Responses |
| `POST /v1beta/models/{model}:generateContent` | Gemini |
| `POST /bridge` | auto-detect format from body |
| `POST /v1/embeddings` | relay + cost tracking |
| `POST /v1/images/generations` | relay |
| `POST /v1/messages/count_tokens` | estimate |
| `POST /v1/responses/compact` | compacted responses call |
| `POST /v1/web/fetch` | fetch + extract title/text, private-IP SSRF guard |
| `GET /v1/models`, `GET /v1/models/{model}`, `GET /v1/models/info` | discovery |

Agent detection from `User-Agent` + response header `x-r9-bridge: <agent>-><format>`.

### Quota, pricing, analytics
- Per-API-key quota: requests / tokens / cost, period `day` | `month` | `total`; enforced with `429 quota_exceeded`
- Pricing per model (USD per 1M tokens) with `default` fallback; cost recorded on every request
- `GET /api/usage/stats` — totals, today, month, error rate, by provider/model/endpoint/key/status
- `GET /api/usage/chart?days=N`, `/api/usage/history`, `/api/usage/providers`, `/api/usage/request-details`

### Models pro
- Disable/enable models (`/api/models/disabled`)
- Aliases (`/api/models/alias`) resolved in routing and `/v1/models`
- Custom models (`/api/models/custom`)
- Test a model (`/api/models/test`), provider availability (`/api/models/availability`)
- Catalog summary from `~/.9router/model-catalog.json` (`/api/models/catalog`)

### CLI tools writer
`POST /api/cli-tools/{tool}` writes the provider config and can auto-create an API key; `DELETE` removes it. Backups written as `.r9bak`.

Supported: `claude-settings`, `codex-settings`, `opencode-settings`, `hermes-settings`, `cline-settings`, `copilot-settings`, `crush-settings`, `droid-settings`, `devin-settings`, `codex-profiles`, `hermes-profiles`, `kilo-settings`, `openclaw-settings`, `pi-settings`, `forge-settings`, `grok-build-settings`, `codewhale-settings`, `deepseek-tui-settings`, `jcode-settings`, `omp-settings`, `smelt-settings`, `cowork-settings`.

Base dir: `R9_CLI_HOME` (default `$HOME`).

### Settings & lab
- `GET/POST /api/settings` — change password (bcrypt), toggle `requireLogin`
- `GET /api/settings/database` — DB/WAL size + row counts
- Translator lab: `GET /api/translator/list`, `POST /api/translator/translate`
- Provider nodes CRUD, combo presets, `/api/version`, `/api/tags`, `/api/init`

### Performance & control (v0.3.0)
- **Response cache**: in-memory LRU + TTL for non-stream chat (OpenAI / Anthropic / Responses / Gemini share one cached OpenAI response). Header `x-r9-cache: hit|miss`. Toggle via dashboard or `GET/POST /api/cache` (`enabled`, `ttl_secs`, `max_entries`), clear via `POST /api/cache/clear`. Off by default (`R9_CACHE=1` or dashboard).
- **Rate limit per API key**: sliding 60s window, `GET/POST /api/ratelimit`, `DELETE /api/ratelimit/{key_id}` → `429 rate_limit_error` with `retry_after`.
- **Metrics**: `GET /api/metrics` — uptime, RSS, DB size, request/error counts, EMA latency (global + per provider), cache hit stats, RPM limits.
- **Model discovery**: `GET /api/providers/{id}/models` fetches the upstream model list.
- **Session on /v1**: session tokens used as bearer token are validated (TTL + password hash) before bypassing API-key checks.

### Security hardening
- Admin sessions: TTL 12h (`R9_SESSION_TTL_SECS`), bound to password hash (password change kills all sessions), `POST /api/logout` revokes token
- Login rate limit: 5 failures → 2-minute lock (per IP + global)
- Constant-time API key / session comparison
- Headers: CSP, `X-Frame-Options: DENY`, `nosniff`, `Referrer-Policy`, COOP, Permissions-Policy; `no-store` on `/api` and `/v1`
- Settings password change requires a valid session even when `requireLogin` is off
- `/v1/*` denies with `401` when no API key exists (override `R9_ALLOW_OPEN=1`)
- `/v1/web/fetch` SSRF guard: URL normalization, private/loopback/link-local/CGNAT/IPv6 checks, DNS resolution check
- CORS same-origin by default; allowlist via `R9_CORS_ORIGINS`
- Body limit 8 MB, request timeout 900s, upstream redirects max 3
- Provider `baseUrl` must be `http(s)://`; name/prefix sanitized

### Dashboard
Tabs: Dashboard · Providers · Combos · API keys · Quota · Logs · Bridge · Security · CLI tools · Features · Metrics · Playground.
Themes: cream (birds) ↔ dark (stars), persisted in `localStorage`; pixel `9R` logo.

![security tab](shot_security.png)
![quota tab](shot_quota.png)

## Environment variables

| Var | Default | Meaning |
|---|---|---|
| `R9_SESSION_TTL_SECS` | `43200` | admin session TTL |
| `R9_CORS_ORIGINS` | *(empty)* | comma-separated CORS allowlist |
| `R9_CLI_HOME` | `$HOME` | base dir for CLI tool configs |
| `R9_CACHE` | `0` | set `1` to enable response cache at startup |
| `R9_CACHE_TTL_SECS` | `60` | cache TTL (1–86400) |
| `R9_CACHE_MAX` | `256` | max cached responses (1–10000) |
| `R9_ALLOW_OPEN` | *(unset)* | `1` allows `/v1` with zero API keys (insecure) |

## Performance notes
- SQLite: WAL, `synchronous=NORMAL`, `temp_store=MEMORY`, `mmap_size=256MB`, indexes on `timestamp`/`model`/`provider`
- Metadata snapshot cache 3s (invalidated on writes), usage summary cache 2s
- HTTP client: keep-alive pool 64/host, TCP nodelay, 60s keepalive
- Hot path: API key lookup uses the snapshot `Arc` + constant-time compare without cloning the whole key list
- Benchmark (local mock, 16 threads, 600 req): relay 259 rps → **2,934 rps** with response cache on (11.3×), p95 14.8 → 10.9 ms

## Layout

```
src/main.rs      CLI entry
src/state.rs     AppState, sessions, login limiter
src/db.rs        SQLite compat layer, caches, analytics
src/routing.rs   combos, failover, cooldown, aliases
src/translate.rs OpenAI ↔ Anthropic / Responses / Gemini
src/routes.rs    core HTTP handlers, auth, security middleware
src/fast.rs      response cache, per-key RPM limit, metrics, model discovery
src/pro.rs       quota/pricing, analytics, models pro, settings,
                 translator lab, CLI tools, provider nodes, v1 extras
ui/index.html    dashboard (embedded)
```

## License

MIT

# Management API — Spec

Status: **Implemented** (metrics in §5.11 not yet) · Applies to: conduit 0.1.x · Last updated: 2026-11-17

## 1. Summary

Today a running `conduit` instance can only be managed by editing its TOML file and
relying on the `hot-reload` file watcher ([src/config_watcher.rs](../src/config_watcher.rs)).
There is no way to ask a running instance what it is doing (which services exist,
whether a client is connected) or to change it without file access.

This spec adds an optional, local **HTTP/JSON management API** to both server and
client modes, so that operators and tooling can:

- inspect the instance (health, version, effective config, per-service status);
- add, replace and remove services at runtime;
- trigger a config reload;
- (phase 2) scrape metrics.

**The API is per process.** Each conduit process, whether server or client, runs
its own API, enabled in its own config (`[server.api]` or `[client.api]`). An API
only manages the process it runs in: the server's API can't change a client's
services, nor the other way round. A tunnel therefore needs a service on both ends:
call `PUT /v1/services/{name}` on the server and on the client, with the same name
and token.

## 2. Goals and non-goals

**Goals**

- Manage services at runtime on both server and client, reusing the existing
  `ConfigChange` hot-reload path so there is one code path for applying changes.
- Expose live state that is currently invisible (control channel connected or not).
- Safe by default: off unless configured, binds to loopback, requires a token,
  never returns secrets.
- Build-time optional (Cargo feature) so `embedded` / `minimal` builds stay small.

**Non-goals**

- No web UI.
- No remote/fleet management of many instances (one API per process).
- No changes to the client↔server wire protocol in [src/protocol.rs](../src/protocol.rs);
  the API does not let a server manage its clients' configs.
- Changing transport settings (`[server.transport]`, `bind_addr`, `remote_addr`, …)
  at runtime is out of scope for v1. Those already require a full restart.

## 3. Configuration

A new optional `api` table under `[server]` or `[client]`:

```toml
[server.api]
bind_addr = "127.0.0.1:7070"       # Required to enable the API. Default: disabled
token = "change-me"                # Required. Bearer token for all endpoints except /health
persist = false                    # Optional. Write service changes back to the config file. Default: false
```

```toml
[client.api]
bind_addr = "127.0.0.1:7071"
token = "change-me"
```

Rules:

- The API listens on TCP only. Unix sockets are not supported.
- `token` is a `MaskedString` (never logged, never returned by the API).
- Starting with a non-loopback `bind_addr` logs a warning; it is allowed (e.g. for
  containers) but the operator owns network exposure.
- The `api` field always exists in `ServerConfig` / `ClientConfig`. A build
  without the `api` feature refuses a config that sets `[*.api]`, with an error
  saying the feature is missing.
- Changing `[*.api]` does **not** restart the tunnels. The token and `persist` take
  effect on the next request. A new `bind_addr` moves the listener. Removing the
  table stops the API.

New Cargo feature:

```toml
api = ["dep:axum", "dep:serde_json", "dep:toml_edit"]   # in `default`, not in `embedded`
```

The API is built on [`axum`](https://docs.rs/axum) (already on Tokio + hyper, which
conduit uses). It adds binary size, which is why the feature stays out of `embedded`.

## 4. Protocol conventions

- Transport: HTTP/1.1, plain text (TLS termination is left to a reverse proxy if
  remote exposure is required).
- Base path: `/v1`.
- Request and response bodies: `application/json; charset=utf-8`.
- Auth: `Authorization: Bearer <token>` on every endpoint except `GET /v1/health`,
  `GET /v1/apidoc` and `GET /v1/openapi.yaml`.
  Compared in constant time. Missing/wrong token → `401`.
- Times (`started_at`, `since`, `next_retry_at`, `first_seen`, `last_seen`) are
  Unix time in whole seconds, as JSON integers.
- Service names in paths are the TOML table keys (`[server.services.<name>]`),
  URL-encoded. Names must be non-empty and ≤ 255 bytes.
- Secrets (`token`, `pkcs12_password`, `local_private_key`, the API token) are never
  returned. Where present they are reported as `"token_set": true`.

### Error format

All non-2xx responses use:

```json
{
  "error": {
    "code": "service_not_found",
    "message": "No service named 'ssh'"
  }
}
```

| HTTP | `code`                 | When                                                        |
|------|------------------------|-------------------------------------------------------------|
| 400  | `invalid_request`      | Malformed JSON, unknown fields, failed validation           |
| 401  | `unauthorized`         | Missing or wrong bearer token                               |
| 404  | `service_not_found`    | Named service does not exist                                |
| 404  | `not_found`            | Unknown route                                               |
| 409  | `conflict`             | `If-Match` revision mismatch (see §6)                       |
| 409  | `bind_addr_in_use`     | Server: another service already uses that `bind_addr`       |
| 500  | `persist_failed`       | Change applied in memory but writing the config file failed |
| 503  | `restarting`           | Instance is restarting after a general config change        |

## 5. Endpoints

| Method | Path                              | Mode    | Purpose                                 |
|--------|-----------------------------------|---------|-----------------------------------------|
| GET    | `/v1/health`                      | both    | Liveness (no auth)                      |
| GET    | `/v1/info`                        | both    | Version, mode, uptime, transport        |
| GET    | `/v1/config`                      | both    | Effective config, secrets masked        |
| POST   | `/v1/reload`                      | both    | Re-read the config file now             |
| GET    | `/v1/services`                    | both    | List services with live status          |
| GET    | `/v1/services/{name}`             | both    | One service with live status            |
| PUT    | `/v1/services/{name}`             | both    | Create or replace a service             |
| DELETE | `/v1/services/{name}`             | both    | Remove a service                        |
| POST   | `/v1/services/{name}/reconnect`   | both    | Drop the control channel, force reconnect |
| GET    | `/v1/rejected`                    | server  | Recent failed control-channel handshakes |
| GET    | `/v1/metrics`                     | both    | Prometheus metrics (**phase 2**)        |
| GET    | `/v1/apidoc`                      | both    | Interactive API docs (no auth)          |
| GET    | `/v1/openapi.yaml`                | both    | OpenAPI 3.1 document (no auth)          |

There is no `PATCH`: updates always send the full service with `PUT`.

### 5.1 `GET /v1/health`

No auth. `200` while the instance is running, `503` while restarting.

```json
{ "status": "ok" }
```

### 5.2 `GET /v1/info`

```json
{
  "version": "0.5.0",
  "mode": "server",
  "started_at": 1794902400,
  "uptime_secs": 3600,
  "config_path": "/etc/conduit/server.toml",
  "config_revision": 7,
  "persist": false,
  "transport": "noise",
  "bind_addr": "0.0.0.0:2333",
  "features": ["server", "client", "tls", "noise", "websocket", "hot-reload", "api"]
}
```

- `mode`: `"server"` or `"client"`.
- Server reports `bind_addr`; client reports `remote_addr` instead.
- `config_revision`: see §6.
- `persist`: whether service changes are written to the config file (§7). Tools
  can use it to tell whether a change will survive a restart.

### 5.3 `GET /v1/config`

Returns the effective config of the running mode (defaults filled in, per-service
tokens resolved from `default_token`) as JSON mirroring the TOML structure, with
every secret replaced by a `*_set` boolean:

```json
{
  "bind_addr": "0.0.0.0:2333",
  "default_token_set": true,
  "heartbeat_interval": 30,
  "transport": {
    "type": "tls",
    "tcp": { "nodelay": true, "keepalive_secs": 20, "keepalive_interval": 8, "proxy": null },
    "tls": { "pkcs12": "identity.pfx", "pkcs12_password_set": true }
  },
  "services": { "...": "same shape as GET /services items' config" }
}
```

### 5.4 `POST /v1/reload`

Reads the config file and applies the diff exactly like the file watcher does
(`calculate_events`): service-only diffs are applied live, anything else restarts
the instance. Works even when built without `hot-reload`.

Response `200`:

```json
{
  "restarted": false,
  "services_added": ["web"],
  "services_removed": [],
  "services_updated": ["ssh"],
  "config_revision": 8
}
```

Invalid file → `400 invalid_request` with the parse/validation error in `message`;
the running config is left unchanged (same as the watcher today).

### 5.5 `GET /v1/services`

```json
{
  "services": [
    {
      "name": "ssh",
      "config": { "type": "tcp", "bind_addr": "0.0.0.0:2222", "nodelay": null, "token_set": true },
      "status": {
        "state": "connected",
        "since": 1794902472,
        "peer_addr": "203.0.113.5:51834"
      }
    }
  ]
}
```

Sorted by `name`. `config` shape depends on mode:

| Mode   | Fields                                                                 |
|--------|------------------------------------------------------------------------|
| server | `type`, `bind_addr`, `nodelay`, `token_set`                            |
| client | `type`, `local_addr`, `nodelay`, `retry_interval`, `token_set`         |

`status.state`:

| Mode   | Values                                                                                  |
|--------|-----------------------------------------------------------------------------------------|
| server | `waiting` (no client control channel) · `connected` (control channel up)                |
| client | `connecting` · `connected` · `retrying` (with `last_error`, `next_retry_at`)            |

`peer_addr` is server-only. Phase 2 adds `active_connections`, `bytes_in`, `bytes_out`.

### 5.6 `GET /v1/services/{name}`

Single item of the list above. `404 service_not_found` if absent.

### 5.7 `PUT /v1/services/{name}`

Create or replace a service. Body is the service's TOML table as JSON; the name comes
from the path. Unknown fields → `400`.

Server:

```json
{ "type": "tcp", "bind_addr": "0.0.0.0:2222", "token": "s3cret", "nodelay": true }
```

Client:

```json
{ "type": "tcp", "local_addr": "127.0.0.1:22", "token": "s3cret", "retry_interval": 1 }
```

Behaviour:

- Validated with the same rules as `Config::validate_*_config` (e.g. falls back to
  `default_token`; `400` if neither is set).
- Server: `409 bind_addr_in_use` if another service has the same `bind_addr`.
- Applied by sending `ConfigChange::{Server,Client}Change(Add(cfg))` to the running
  instance. Note the existing semantics: on the server, re-adding a service drops
  its current control channel (`remove1`), and on the client it replaces the
  control channel handle — so **replacing a service disconnects it briefly**. If the
  submitted config equals the current one, nothing is sent and nothing reconnects.
- If `persist = true`, the change is written to the config file (§7).

Responses: `201` (created) or `200` (replaced), body = the service object as in §5.6.
Supports `If-Match` (§6).

### 5.8 `DELETE /v1/services/{name}`

Sends `ConfigChange::{Server,Client}Change(Delete(name))`. Server drops the control
channel and stops listening on the service's `bind_addr`; client shuts the control
channel down. `204` on success, `404` if absent. Persists if `persist = true`.

### 5.9 `POST /v1/services/{name}/reconnect`

Server: drop the service's control channel so the client must re-handshake.
Client: shut down and recreate the control channel immediately (skips backoff).
`202` with no body. Useful after rotating a token on both sides.

### 5.10 `GET /v1/rejected` (server only)

Lists recent control-channel handshakes the server refused, to debug name or token
mismatches between client and server configs. Calling it on a client returns `404`.

```json
{
  "rejected": [
    {
      "reason": "unknown_service",
      "service_digest": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
      "service_name": null,
      "peer_addr": "203.0.113.5:51834",
      "count": 42,
      "first_seen": 1794902403,
      "last_seen": 1794904870
    },
    {
      "reason": "auth_failed",
      "service_digest": "…",
      "service_name": "ssh",
      "peer_addr": "198.51.100.7:40022",
      "count": 3,
      "first_seen": 1794904200,
      "last_seen": 1794904205
    }
  ]
}
```

- `reason`:
  - `unknown_service`: the server sent `Ack::ServiceNotExist`.
  - `auth_failed`: the server sent `Ack::AuthFailed`.

  Both come from `do_control_channel_handshake` in [src/server.rs](../src/server.rs).
- **The server never learns the name of an unknown service.** The client sends only
  `SHA256(name)` in `ControlChannelHello`. So `service_name` is `null` for
  `unknown_service`. To find out which name was meant, hash the candidates
  (`printf %s ssh | sha256sum`) and compare.
- Entries are grouped by `(reason, service_digest, peer IP)`. They are kept in a
  bounded in-memory table (256 entries, least recently seen evicted) and sorted by
  `last_seen` descending. Nothing is persisted, and a restart clears the table.
- Query params: `?reason=unknown_service|auth_failed`, `?limit=N` (default 100).
- `DELETE /v1/rejected` clears the table and returns `204`.

### 5.11 `GET /v1/metrics` (phase 2)

`text/plain; version=0.0.4` Prometheus exposition. Initial metric set:

```
conduit_up 1
conduit_services{mode="server"} 3
conduit_control_channel_connected{service="ssh"} 1
conduit_data_connections_active{service="ssh"} 2
conduit_data_connections_total{service="ssh"} 120
conduit_bytes_total{service="ssh",direction="in"} 1048576
conduit_bytes_total{service="ssh",direction="out"} 524288
conduit_control_channel_reconnects_total{service="ssh"} 4
```

Requires adding counters to the data-channel copy paths in
[src/server.rs](../src/server.rs) and [src/client.rs](../src/client.rs); not
tracked today.

### 5.12 `GET /v1/apidoc` and `GET /v1/openapi.yaml`

`/v1/openapi.yaml` serves the OpenAPI 3.1 document of this API,
[src/api/openapi.yaml](../src/api/openapi.yaml), as `application/yaml`. It is built into
the binary.

`/v1/apidoc` serves an HTML page that renders that document with
[Stoplight Elements](https://github.com/stoplightio/elements), with a "Try it"
panel that can call the API. Enter the API token under Auth in that panel.

- Neither endpoint needs a token: they hold no runtime data or secrets.
- The page loads Stoplight Elements 9.0.29 from `unpkg.com`, so **the browser
  viewing it needs internet access**. The conduit binary does not bundle it,
  because the bundle is about 2.4 MB.
- Keep the document in sync with the handlers when the API changes. A unit test
  in [src/api/mod.rs](../src/api/mod.rs) checks that the routes and the documented paths
  match, but not the request and response shapes.

## 6. Concurrency and revisions

The file watcher, `POST /reload` and service `PUT`/`DELETE` can all change config.
To keep them consistent:

- A single `ConfigManager` task owns the "current config" (today this is the `old`
  value private to `config_watcher`). The file watcher and the API both submit
  requests to it; it computes the diff, emits `ConfigChange` events on the existing
  channel in [src/lib.rs](../src/lib.rs), and bumps `config_revision`.
- Every response that returns config includes header `ETag: "<config_revision>"`.
- Mutating endpoints accept `If-Match: "<revision>"`; on mismatch → `409 conflict`.
  Without `If-Match` the request is last-writer-wins.
- During a full restart (general change) mutating calls return `503 restarting`.

## 7. Persistence

`persist` defaults to `false`: by default, API changes live only in memory.
Writing to the file has to be switched on, for these reasons:

- The process needs write access to the config file **and its directory** (the
  atomic rename needs it). Hardened setups often don't allow that: systemd with
  `ProtectSystem=strict` or a non-root `User=`, or a read-only Kubernetes ConfigMap.
- When a tool such as Ansible, Nix or a ConfigMap owns the file, its next deploy
  would overwrite conduit's edits. The file watcher would then delete the services
  that were added through the API.
- Tokens sent through the API would be written to disk.

With `persist = false`, changes are lost on restart and on the next file reload,
including a reload caused by the watcher picking up an edit to the file. That suits
setups where an orchestrator re-applies its desired state through the API.

With `persist = true`, service changes are written back to the config file so they
survive a restart:

- At startup, check that both the config file and its directory are writable. If
  not, refuse to start with a clear error instead of failing on every later change
  with `500 persist_failed`.
- Edit the TOML with a format-preserving editor (e.g. `toml_edit`) so comments and
  ordering are kept; only the `[*.services.<name>]` table changes.
- Write atomically: temp file in the same dir + `rename`.
- The `ConfigManager` updates its own copy **before** writing, so the watcher's
  resulting file event yields an empty diff instead of a second apply.
- Secrets supplied via the API are written in plain text, as tokens are today.
- If the write fails, the in-memory change stays applied and the API returns
  `500 persist_failed`; the next file reload will revert it.

## 8. Security

- Off by default; enabled only by `[*.api]` with both `bind_addr` and `token`.
- Defaults to loopback; warns otherwise.
- Bearer token compared in constant time; failed auth logged at `warn` with
  remote address, rate-limited.
- No endpoint returns secrets. `Debug` output keeps using `MaskedString`.
- Request body limit 64 KiB (larger bodies get `413`).
- The API runs on the same Tokio runtime as the tunnels, in its own task.
- Not implemented yet: per-connection read timeouts. A slow client can hold an
  API connection open. That is acceptable on loopback but is another reason not to
  expose the API to untrusted networks.

## 9. Implementation

| Piece | Where |
|-------|-------|
| `ApiConfig`, validation | [src/config.rs](../src/config.rs) |
| Config manager: owns the current config, revision and instance; applies file changes and API commands through `calculate_events`; writes the file when `persist = true` | [src/manager.rs](../src/manager.rs) |
| File watcher, now only signals "file changed" | [src/config_watcher.rs](../src/config_watcher.rs) |
| Live per-service state and the rejected-handshake table. Each control channel has a unique id, so a replaced channel can't overwrite its successor's state | [src/status.rs](../src/status.rs) |
| Status updates, rejection recording, `Reconnect` changes | [src/server.rs](../src/server.rs), [src/client.rs](../src/client.rs) |
| Router, auth, handlers | [src/api/mod.rs](../src/api/mod.rs) |
| OpenAPI document and the Stoplight Elements page | [src/api/openapi.yaml](../src/api/openapi.yaml), [src/api/apidoc.html](../src/api/apidoc.html) |
| End-to-end test: a server and a client managed only through their APIs | [tests/api_test.rs](../tests/api_test.rs) |

## 10. Decisions

| Topic               | Decision                                                          |
|---------------------|-------------------------------------------------------------------|
| HTTP crate          | `axum`                                                            |
| Listener            | TCP only (`bind_addr` + bearer token); no Unix socket             |
| Partial updates     | No `PATCH`; `PUT` with the full service                           |
| Rejected handshakes | Exposed on the server via `GET /v1/rejected` (§5.10)          |
| `persist` default   | `false`; when `true`, writability is checked at startup (§7)      |

No open questions remain.

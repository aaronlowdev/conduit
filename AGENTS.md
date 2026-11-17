# AGENTS.md

Guidance for AI coding agents working in this repository. User-facing
documentation is in [README.md](README.md); the management API spec is in
[docs/apis.md](docs/apis.md).

## Project

conduit is a reverse proxy for NAT traversal, derived from rathole 0.5.0. One
binary runs as a **server** (public host) or a **client** (behind NAT); they hold
a control channel per service and open data channels to carry TCP or UDP traffic.
Rust, edition 2024, Tokio, stable toolchain ([rust-toolchain.toml](rust-toolchain.toml)).

## Commands

```sh
cargo build                                   # Default features
cargo test                                    # Unit + integration tests
cargo test --test api_test                    # One integration test file
cargo fmt --check
cargo clippy --all-targets                    # Must be warning-free
cargo build --no-default-features --features embedded   # Must still build
```

Before finishing a change, run `cargo fmt`, `cargo clippy --all-targets` and
`cargo test`. If the change touches `#[cfg(feature = ...)]` code, also build
with `--no-default-features --features embedded` and with the feature off.

[tests/integration_test.rs](tests/integration_test.rs) binds fixed ports on
`127.0.0.1` (2333–2335, 8080–8081), so don't run two copies of it at once.
New tests should pick free ports by binding `127.0.0.1:0`, as
[tests/api_test.rs](tests/api_test.rs) does.

## Layout

| Path | Role |
|------|------|
| [src/main.rs](src/main.rs) | Entry: parses CLI, sets up logging, Ctrl-C → shutdown broadcast |
| [src/lib.rs](src/lib.rs) | `run()`, `--genkey`, run-mode detection, `run_instance()` |
| [src/cli.rs](src/cli.rs) | clap CLI. Version strings come from [build.rs](build.rs) |
| [src/config.rs](src/config.rs) | TOML schema (serde) and validation |
| [src/config_watcher.rs](src/config_watcher.rs) | File watcher; diffs configs into `ConfigChange` events |
| [src/manager.rs](src/manager.rs) | Owns the running instance and config; applies reloads and API commands; persists API edits to the TOML file |
| [src/status.rs](src/status.rs) | `StatusStore`: live per-service state and rejected handshakes, read by the API |
| [src/server.rs](src/server.rs), [src/client.rs](src/client.rs) | Control and data channel logic for each side |
| [src/protocol.rs](src/protocol.rs) | Wire protocol (bincode). Changing it breaks compatibility between versions |
| [src/transport/](src/transport/) | `Transport` trait and `tcp`, `tls`, `noise`, `websocket` implementations |
| [src/api/](src/api/) | axum management API (`mod.rs`), its OpenAPI document and doc page, embedded with `include_str!` |
| [tests/](tests/) | Integration tests; configs in `tests/for_tcp`, `tests/for_udp`, `tests/config_test` |
| [examples/](examples/) | Example configs. Keep them valid: `test_example_config` in `config.rs` is meant to parse them |

## How changes flow

- Config changes from the file watcher, `POST /v1/reload` and API `PUT`/`DELETE`
  all go through the manager, which turns them into `ConfigChange` values sent to
  the running server or client. Keep one code path: don't apply service changes
  any other way.
- A change to anything other than `services` and `api` is a `General` change and
  restarts the instance.
- The manager holds a revision number; API writes check it against `If-Match`.
- With `api.persist = true`, API edits are written with `toml_edit` (keeping
  comments) to a temp file and renamed over the config.

## Conventions

- **Features.** Code for an optional feature is behind `#[cfg(feature = "...")]`.
  When a config asks for something that wasn't compiled in, fail with a clear
  error (see `helper::feature_not_compile` and `validate_api_config`). The
  `embedded` preset excludes `tls`, `websocket` and `api` and must stay that way.
- **Secrets.** Tokens, keys and passwords are `MaskedString`, which prints as
  `MASKED`. Never log them or return them from the API; the API reports
  `"token_set": true` instead.
- **Config schema.** Structs use `#[serde(deny_unknown_fields)]`. A new option
  needs a default (so old configs still parse), validation in `Config::validate_*`,
  a line in the README's configuration section, and, if the API exposes it, an
  update to `docs/apis.md` and `src/api/openapi.yaml`.
- **API.** Every route must be documented in `src/api/openapi.yaml`;
  `test_openapi_covers_routes` enforces it. Errors use the `{"error": {"code",
  "message"}}` shape listed in `docs/apis.md` §4.
- **Errors.** Use `anyhow` with `.with_context(...)` messages that say what failed.
- **Wire protocol.** Don't change [src/protocol.rs](src/protocol.rs) without being
  asked to; old clients and servers would stop interoperating.
- **Dependencies.** Prefer the standard library and existing crates. A new
  dependency that only one feature needs must be `optional = true` and listed in
  that feature.
- **Docs.** When behaviour a user can see changes, update README.md, and
  `docs/apis.md` for API changes.

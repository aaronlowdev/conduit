# conduit

A reverse proxy for NAT traversal.

conduit exposes services on a host behind a NAT or firewall (an SSH server, a web
app, a game server) through a server with a public IP. The client runs next to the
service and keeps a connection open to the server. The server listens on a public
port and forwards every connection on it through that tunnel to the service.

```
   visitor ──► server (public IP)  ◄═══ tunnel ═══  client (behind NAT) ──► local service
               bind_addr 0.0.0.0:5202                local_addr 127.0.0.1:80
```

conduit is derived from [rathole](https://github.com/rathole-org/rathole) 0.5.0.

## Features

- **TCP and UDP** services, many per tunnel.
- **Transports:** plain `tcp`, `tls`, `noise` (Noise Protocol, no certificates
  needed) and `websocket` (optionally over TLS), so the tunnel can get through
  proxies and CDNs.
- **Per-service tokens**, so a client can only open services it knows the token for.
- **Outbound proxy:** the client can reach the server through a SOCKS5 or HTTP proxy.
- **Hot reload:** edit the config file and services are added or removed without a
  restart.
- **Management API:** an optional HTTP/JSON API on each process to inspect status
  and add or remove services at runtime. See [docs/apis.md](docs/apis.md).
- **Small builds:** Cargo features let you leave out what you don't need, down to a
  binary for embedded devices.

## Build

On Linux, the `tls` feature needs the OpenSSL development headers (`libssl-dev` or `openssl-devel`).

```sh
cargo build --release
# The binary is target/release/conduit
```

### Cargo features

| Feature | Default | What it adds |
|---------|:-------:|--------------|
| `server` | yes | Running as a server |
| `client` | yes | Running as a client |
| `tls` | yes | The `tls` transport (native TLS: OpenSSL, Secure Transport or SChannel) |
| `noise` | yes | The `noise` transport and `--genkey` |
| `websocket` | yes | The `websocket` transport (pulls in `tls`) |
| `hot-reload` | yes | Applying config file changes while running |
| `api` | yes | The HTTP management API |
| `embedded` | no | A preset: `server`, `client`, `noise`, `hot-reload`. No TLS, so it cross-compiles easily |
| `console` | no | [tokio-console](https://github.com/tokio-rs/console) support. For debugging only |

```sh
# Only the client, with Noise
cargo build --release --no-default-features --features client,noise

# For embedded devices: smallest binary
cargo build --profile minimal --no-default-features --features embedded
```

`conduit -V` prints the version. `conduit --version` also prints the build
details, including the features the binary was built with.

## Quick start

On the server, which has a public IP, create `server.toml`:

```toml
[server]
bind_addr = "0.0.0.0:2333"        # Where clients connect

[server.services.my_nas_ssh]
token = "use_a_secret_that_only_you_know"
bind_addr = "0.0.0.0:5202"        # Where visitors connect
```

On the host behind the NAT, create `client.toml`:

```toml
[client]
remote_addr = "myserver.com:2333" # The server's bind_addr

[client.services.my_nas_ssh]
token = "use_a_secret_that_only_you_know" # Must match the server
local_addr = "127.0.0.1:22"       # The service to expose
```

Run each side:

```sh
conduit server.toml   # on the server
conduit client.toml   # on the host behind the NAT
```

Now `ssh -p 5202 user@myserver.com` reaches the SSH server behind the NAT.

A service needs the **same name and token** on both ends. The plain `tcp`
transport doesn't encrypt anything. Use `noise` or `tls` for traffic that crosses
the internet, unless the service encrypts on its own (as SSH does).

## Usage

```
conduit [--server | --client] <CONFIG>
conduit --genkey [x25519 | x448]
```

- conduit runs as a server if the config has only `[server]`, and as a client if
  it has only `[client]`. A file can hold both, in which case `--server` or
  `--client` picks one.
- `--genkey` prints a keypair for the `noise` transport. The default curve is x25519.
- Logging is set with `RUST_LOG`, for example `RUST_LOG=debug`. The default is `info`.
- `Ctrl-C` shuts down cleanly.

To run conduit as a systemd service, see [examples/systemd](examples/systemd).

## Configuration

The config file is TOML. Every option is listed below; the
[examples](#examples) show common setups.

### Client

```toml
[client]
remote_addr = "example.com:2333" # Required. The server's address
default_token = "secret"         # Optional. Token for services that don't set one
heartbeat_timeout = 40           # Optional. Seconds without a heartbeat before reconnecting. 0 disables. Default: 40
retry_interval = 1               # Optional. Seconds between reconnect attempts. Default: 1

[client.transport]               # Optional. Must match the server's transport
type = "tcp"                     # "tcp", "tls", "noise" or "websocket". Default: "tcp"

[client.services.service1]       # One table per service. The name must match the server's
type = "tcp"                     # Optional. "tcp" or "udp". Default: "tcp"
local_addr = "127.0.0.1:1081"    # Required. The service to forward to
token = "secret"                 # Required unless `default_token` is set
nodelay = true                   # Optional. Overrides `transport.tcp.nodelay` for this service
retry_interval = 1               # Optional. Overrides `client.retry_interval`
```

### Server

```toml
[server]
bind_addr = "0.0.0.0:2333"       # Required. Where clients connect
default_token = "secret"         # Optional. Token for services that don't set one
heartbeat_interval = 30          # Optional. Seconds between heartbeats. 0 disables. Default: 30

[server.transport]               # Optional. Same options as the client's
type = "tcp"

[server.services.service1]
type = "tcp"                     # Optional. "tcp" or "udp". Default: "tcp"
bind_addr = "0.0.0.0:8081"       # Required. Where visitors connect
token = "secret"                 # Required unless `default_token` is set
nodelay = true                   # Optional
```

Keep `heartbeat_interval` on the server below `heartbeat_timeout` on the client.

### Transports

The `transport` table looks the same under `[server]` and `[client]`
(`[server.transport]` or `[client.transport]`). Both ends must use the same type.

```toml
[client.transport.tcp]           # Options for the underlying TCP connection, for every type
nodelay = true                   # Default: true. Disable Nagle's algorithm
keepalive_secs = 20              # Default: 20. TCP keepalive idle time
keepalive_interval = 8           # Default: 8. TCP keepalive probe interval
proxy = "socks5://user:pass@127.0.0.1:1080" # Client only. "socks5://" or "http://". Default: none

[client.transport.tls]           # For type = "tls", or "websocket" with tls = true
trusted_root = "ca.crt"          # Client. CA certificate to trust. Default: the system's roots
hostname = "example.com"         # Client. Name to check the certificate against. Default: the host in remote_addr
pkcs12 = "identity.pfx"          # Server, required. Certificate and key
pkcs12_password = "password"     # Server, required

[client.transport.noise]         # For type = "noise"
pattern = "Noise_NK_25519_ChaChaPoly_BLAKE2s" # Default shown
local_private_key = "..."        # Base64. The server's private key with the NK pattern
remote_public_key = "..."        # Base64. The server's public key, on the client, with the NK pattern

[client.transport.websocket]     # For type = "websocket"
tls = true                       # Required. Wrap the WebSocket in TLS, configured by the `tls` table
```

**Noise** is the simplest way to encrypt the tunnel. Generate a keypair with
`conduit --genkey`, put the private key in the server's
`[server.transport.noise] local_private_key` and the public key in the client's
`[client.transport.noise] remote_public_key`. See
[examples/noise_nk](examples/noise_nk).

**TLS** needs a certificate on the server as a PKCS#12 file.
[examples/tls/create_self_signed_cert.sh](examples/tls/create_self_signed_cert.sh)
creates a self-signed one for testing.

### Management API

Add an `api` table to `[server]` or `[client]` to turn on the HTTP API for that
process:

```toml
[server.api]
bind_addr = "127.0.0.1:7070"     # Required. Keep it on loopback unless you secure the network
token = "change-me"              # Required. Sent as `Authorization: Bearer change-me`
persist = false                  # Optional. Write API changes back to this config file. Default: false
```

Each process manages only its own services, so a new tunnel needs a
`PUT /v1/services/{name}` call on both the server and the client.
`GET /v1/apidoc` serves interactive documentation of every endpoint. The full
reference is [docs/apis.md](docs/apis.md), and
[examples/api](examples/api/README.md) walks through it with curl.

### Hot reload

With the `hot-reload` feature, conduit watches the config file:

- Adding, removing or changing a service applies that change only. Other services
  keep running.
- Changing the `api` table moves or stops the API without touching the tunnels.
- Any other change, such as the transport, `bind_addr` or `remote_addr`,
  restarts the instance.

`POST /v1/reload` on the management API re-reads the file on demand.

## Examples

| Directory | Shows |
|-----------|-------|
| [examples/minimal](examples/minimal) | The smallest working server and client |
| [examples/unified](examples/unified) | Server and client in one file, picked with `--server` / `--client` |
| [examples/udp](examples/udp) | Forwarding a UDP service |
| [examples/noise_nk](examples/noise_nk) | Encrypting the tunnel with Noise |
| [examples/tls](examples/tls) | Encrypting the tunnel with TLS and a self-signed certificate |
| [examples/use_proxy](examples/use_proxy) | A client that reaches the server through a SOCKS5 or HTTP proxy |
| [examples/iperf3](examples/iperf3) | Benchmarking a tunnel with iperf3 |
| [examples/api](examples/api) | The management API |
| [examples/systemd](examples/systemd) | systemd units for running as a service |

The example tokens and keys are public. Replace them before using a config for
anything real.

## Security notes

- Tokens authenticate each service, but plain `tcp` sends them, and the traffic,
  unencrypted. Use `noise` or `tls` across untrusted networks.
- Store config files with mode `600`. They contain tokens and keys.
- The management API speaks plain HTTP. Keep it on loopback, or put it behind a
  reverse proxy with TLS. It never returns secrets.

## Development

```sh
cargo test                   # Unit and integration tests
cargo fmt
cargo clippy --all-targets
```

See [AGENTS.md](AGENTS.md) for the code layout and conventions.

## License

Apache-2.0. See [LICENSE](LICENSE).

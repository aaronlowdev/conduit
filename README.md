# conduit

A reverse proxy for NAT traversal.

## Features

- command line: `conduit [--server|--client] <CONFIG>`, `conduit --genkey [x25519|x448]`
- TOML configuration (see `examples/`)
- transports: `tcp`, `tls`, `noise`, `websocket`
- TCP and UDP services, proxies, and config hot-reload
- HTTP management API (see `docs/apis.md`)
- cargo features: `server`, `client`, `tls`, `noise`, `websocket`, `hot-reload`, `api`, `embedded`, `console`

## Build

```sh
cargo build --release
```

## Usage

```sh
# On the server, which has a public IP
conduit examples/minimal/server.toml

# On the host behind the NAT
conduit examples/minimal/client.toml
```

## License

Apache-2.0.

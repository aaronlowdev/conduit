## Management API

`server.toml` and `client.toml` run a server and a client, each with its own
management API. The full reference is [docs/apis.md](../../docs/apis.md).

| Process | API address | Token |
|---------|-------------|-------|
| Server | `127.0.0.1:7070` | `change-me` |
| Client | `127.0.0.1:7071` | `change-me` |

Change both tokens before using these files for anything real.

### Run it

```sh
conduit examples/api/server.toml
conduit examples/api/client.toml
```

### Try it

Open <http://127.0.0.1:7070/v1/apidoc> in a browser for interactive docs of every
endpoint. Enter the token `change-me` in the "Try it" panel to call the API from
there. The page loads its viewer from unpkg.com, so the browser needs internet
access.

Or use curl:

```sh
S=http://127.0.0.1:7070
C=http://127.0.0.1:7071
AUTH="Authorization: Bearer change-me"

# Health needs no token
curl $S/v1/health

# Version, mode and config revision
curl -H "$AUTH" $S/v1/info

# Services and whether their tunnel is up
curl -H "$AUTH" $S/v1/services
curl -H "$AUTH" $C/v1/services
```

Expose a local SSH server on the server's port 5222. A tunnel needs the service
on **both** ends, with the same name:

```sh
curl -X PUT -H "$AUTH" $S/v1/services/ssh -d '{"bind_addr": "0.0.0.0:5222"}'
curl -X PUT -H "$AUTH" $C/v1/services/ssh -d '{"local_addr": "127.0.0.1:22"}'

# Wait for "state": "connected"
curl -H "$AUTH" $S/v1/services/ssh
```

The server has `persist = true`, so `[server.services.ssh]` is now also in
`server.toml`. The client has `persist = false`, so its `ssh` service is gone
after a restart.

Other calls:

```sh
# Force the tunnel to reconnect, e.g. after changing the token on both ends
curl -X POST -H "$AUTH" $S/v1/services/ssh/reconnect

# Handshakes the server refused: unknown service names or wrong tokens
curl -H "$AUTH" $S/v1/rejected

# Re-read the config file now
curl -X POST -H "$AUTH" $S/v1/reload

# Remove the service from both ends
curl -X DELETE -H "$AUTH" $S/v1/services/ssh
curl -X DELETE -H "$AUTH" $C/v1/services/ssh
```

To guard against overwriting someone else's change, send the revision from the
`ETag` header of a previous response. If the config changed since then, the API
answers `409 conflict`:

```sh
curl -X DELETE -H "$AUTH" -H 'If-Match: "3"' $S/v1/services/ssh
```

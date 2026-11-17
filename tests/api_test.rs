//! End-to-end test of the management API: a server and a client are managed
//! only through their APIs.
#![cfg(all(feature = "api", feature = "server", feature = "client"))]

use std::future::Future;
use std::net::TcpListener as StdTcpListener;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::time;

#[allow(dead_code)]
mod common;

const API_TOKEN: &str = "api-secret";
const SERVICE_TOKEN: &str = "service-secret";

fn free_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Http {
    status: u16,
    headers: String,
    body: Value,
}

/// A minimal HTTP/1.1 client: one request per connection
async fn http(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<Http> {
    let mut conn = TcpStream::connect(("127.0.0.1", port)).await?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if let Some(t) = token {
        req += &format!("Authorization: Bearer {t}\r\n");
    }
    for (k, v) in extra_headers {
        req += &format!("{k}: {v}\r\n");
    }
    let body = body.unwrap_or("");
    req += &format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    conn.write_all(req.as_bytes()).await?;

    let mut raw = String::new();
    conn.read_to_string(&mut raw).await?;
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = if body.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(body)?
    };
    Ok(Http {
        status,
        headers: head.to_lowercase(),
        body,
    })
}

async fn get(port: u16, path: &str) -> Result<Http> {
    http(port, "GET", path, Some(API_TOKEN), &[], None).await
}

/// Poll `f` until it returns true, for up to 10s
async fn eventually<F, Fut>(what: &str, mut f: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..100 {
        if f().await {
            return Ok(());
        }
        time::sleep(Duration::from_millis(100)).await;
    }
    bail!("Timed out waiting for {what}")
}

async fn service_state(port: u16, name: &str) -> String {
    match get(port, &format!("/v1/services/{name}")).await {
        Ok(r) => r.body["status"]["state"].as_str().unwrap_or("").to_string(),
        Err(_) => String::new(),
    }
}

async fn echo_works(port: u16) -> bool {
    let Ok(Ok(mut c)) = time::timeout(
        Duration::from_secs(1),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    else {
        return false;
    };
    let mut buf = [0u8; 5];
    c.write_all(b"hello").await.is_ok()
        && matches!(
            time::timeout(Duration::from_secs(1), c.read_exact(&mut buf)).await,
            Ok(Ok(_))
        )
        && &buf == b"hello"
}

#[tokio::test]
async fn api() -> Result<()> {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("conduit-api-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;

    let (echo, server, server_api, client_api, exposed) = (
        free_port(),
        free_port(),
        free_port(),
        free_port(),
        free_port(),
    );

    tokio::spawn(common::tcp::echo_server(format!("127.0.0.1:{echo}")));

    let server_cfg = dir.join("server.toml");
    std::fs::write(
        &server_cfg,
        format!(
            r#"# Server under test
[server]
bind_addr = "127.0.0.1:{server}"
default_token = "{SERVICE_TOKEN}"

[server.api]
bind_addr = "127.0.0.1:{server_api}"
token = "{API_TOKEN}"
persist = true

[server.services]
"#
        ),
    )?;
    let client_cfg = dir.join("client.toml");
    std::fs::write(
        &client_cfg,
        format!(
            r#"[client]
remote_addr = "127.0.0.1:{server}"
default_token = "{SERVICE_TOKEN}"

[client.api]
bind_addr = "127.0.0.1:{client_api}"
token = "{API_TOKEN}"

[client.services]
"#
        ),
    )?;

    let (shutdown_tx, _) = broadcast::channel(1);
    let (path, rx) = (
        server_cfg.to_str().unwrap().to_string(),
        shutdown_tx.subscribe(),
    );
    let server_task = tokio::spawn(async move { common::run_conduit_server(&path, rx).await });
    let (path, rx) = (
        client_cfg.to_str().unwrap().to_string(),
        shutdown_tx.subscribe(),
    );
    let client_task = tokio::spawn(async move { common::run_conduit_client(&path, rx).await });

    // Health needs no token, everything else does
    eventually("the server API", || async {
        http(server_api, "GET", "/v1/health", None, &[], None)
            .await
            .is_ok_and(|r| r.status == 200)
    })
    .await?;
    eventually("the client API", || async {
        get(client_api, "/v1/health")
            .await
            .is_ok_and(|r| r.status == 200)
    })
    .await?;
    let r = http(server_api, "GET", "/v1/services", None, &[], None).await?;
    assert_eq!(r.status, 401);
    assert_eq!(r.body["error"]["code"], "unauthorized");
    let r = http(server_api, "GET", "/v1/services", Some("wrong"), &[], None).await?;
    assert_eq!(r.status, 401);

    let r = get(server_api, "/v1/info").await?;
    assert_eq!(r.status, 200);
    assert_eq!(r.body["mode"], "server");
    assert_eq!(r.body["persist"], true);
    let revision = r.body["config_revision"].as_u64().unwrap();
    assert!(r.headers.contains(&format!("etag: \"{revision}\"")));
    assert_eq!(get(client_api, "/v1/info").await?.body["mode"], "client");

    // Add a service on both ends
    let body = format!(r#"{{"bind_addr": "127.0.0.1:{exposed}"}}"#);
    let r = http(
        server_api,
        "PUT",
        "/v1/services/echo",
        Some(API_TOKEN),
        &[],
        Some(&body),
    )
    .await?;
    assert_eq!(r.status, 201, "{:?}", r.body);
    assert_eq!(r.body["config"]["token_set"], true);
    assert_eq!(r.body["status"]["state"], "waiting");

    let body = format!(r#"{{"local_addr": "127.0.0.1:{echo}"}}"#);
    let r = http(
        client_api,
        "PUT",
        "/v1/services/echo",
        Some(API_TOKEN),
        &[],
        Some(&body),
    )
    .await?;
    assert_eq!(r.status, 201, "{:?}", r.body);

    eventually("the server to see the client", || async {
        service_state(server_api, "echo").await == "connected"
    })
    .await?;
    eventually("the client to connect", || async {
        service_state(client_api, "echo").await == "connected"
    })
    .await?;
    eventually("traffic through the tunnel", || echo_works(exposed)).await?;
    let r = get(server_api, "/v1/services/echo").await?;
    assert!(r.body["status"]["peer_addr"].is_string());

    // The change is saved, with the comments kept and no API secrets leaked
    let saved = std::fs::read_to_string(&server_cfg)?;
    assert!(saved.contains("# Server under test"));
    assert!(saved.contains("[server.services.echo]"));
    let r = get(server_api, "/v1/config").await?;
    let text = r.body.to_string();
    assert!(!text.contains(API_TOKEN) && !text.contains(SERVICE_TOKEN));

    // Same config again: nothing changes
    let body = format!(r#"{{"bind_addr": "127.0.0.1:{exposed}"}}"#);
    let r = http(
        server_api,
        "PUT",
        "/v1/services/echo",
        Some(API_TOKEN),
        &[],
        Some(&body),
    )
    .await?;
    assert_eq!(r.status, 200);

    // Validation
    let r = http(
        server_api,
        "PUT",
        "/v1/services/other",
        Some(API_TOKEN),
        &[],
        Some(&body),
    )
    .await?;
    assert_eq!(r.status, 409);
    assert_eq!(r.body["error"]["code"], "bind_addr_in_use");
    let r = http(
        server_api,
        "PUT",
        "/v1/services/other",
        Some(API_TOKEN),
        &[],
        Some(r#"{"bind_addr": "127.0.0.1:1", "name": "x"}"#),
    )
    .await?;
    assert_eq!(r.status, 400);
    assert_eq!(r.body["error"]["code"], "invalid_request");
    let r = http(
        server_api,
        "DELETE",
        "/v1/services/echo",
        Some(API_TOKEN),
        &[("If-Match", "\"1\"")],
        None,
    )
    .await?;
    assert_eq!(r.status, 409);
    assert_eq!(r.body["error"]["code"], "conflict");
    assert_eq!(get(server_api, "/v1/services/nope").await?.status, 404);

    // A service only the client knows about is rejected by the server
    let body = format!(r#"{{"local_addr": "127.0.0.1:{echo}"}}"#);
    let r = http(
        client_api,
        "PUT",
        "/v1/services/ghost",
        Some(API_TOKEN),
        &[],
        Some(&body),
    )
    .await?;
    assert_eq!(r.status, 201);
    eventually("the rejected handshake", || async {
        get(server_api, "/v1/rejected?reason=unknown_service")
            .await
            .is_ok_and(|r| r.body["rejected"].as_array().is_some_and(|a| !a.is_empty()))
    })
    .await?;
    let r = get(server_api, "/v1/rejected").await?;
    let first = &r.body["rejected"][0];
    // sha256("ghost")
    assert_eq!(
        first["service_digest"],
        "ead6ef03d61ee60c533d6d450c50a1e559a8a37f6b796a4094cd0dac6b744428"
    );
    assert_eq!(first["service_name"], Value::Null);
    eventually("the client to report the failure", || async {
        service_state(client_api, "ghost").await == "retrying"
    })
    .await?;
    assert_eq!(get(client_api, "/v1/rejected").await?.status, 404);

    // Reconnect
    let r = http(
        server_api,
        "POST",
        "/v1/services/echo/reconnect",
        Some(API_TOKEN),
        &[],
        None,
    )
    .await?;
    assert_eq!(r.status, 202);
    eventually("traffic after reconnect", || echo_works(exposed)).await?;

    // Delete: the exposed port closes and the file is updated
    let r = http(
        server_api,
        "DELETE",
        "/v1/services/echo",
        Some(API_TOKEN),
        &[],
        None,
    )
    .await?;
    assert_eq!(r.status, 204);
    eventually("the exposed port to close", || async {
        TcpStream::connect(("127.0.0.1", exposed)).await.is_err()
    })
    .await?;
    assert!(!std::fs::read_to_string(&server_cfg)?.contains("[server.services.echo]"));

    // Reload picks up a manual edit of the file
    let edited = std::fs::read_to_string(&server_cfg)?
        + "\n[server.services.manual]\nbind_addr = \"127.0.0.1:1\"\n";
    std::fs::write(&server_cfg, edited)?;
    let r = http(server_api, "POST", "/v1/reload", Some(API_TOKEN), &[], None).await?;
    assert_eq!(r.status, 200);
    assert_eq!(r.body["restarted"], false);
    // The watcher may have applied it first
    eventually("the manual service", || async {
        get(server_api, "/v1/services/manual")
            .await
            .is_ok_and(|r| r.status == 200)
    })
    .await?;

    shutdown_tx.send(true)?;
    server_task.await??;
    client_task.await??;
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

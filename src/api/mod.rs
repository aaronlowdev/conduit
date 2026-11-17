//! The HTTP management API. See `docs/apis.md` for the spec.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use tracing::{error, info, warn};

use crate::RunMode;
use crate::config::{
    ApiConfig, ClientConfig, ClientServiceConfig, ServerConfig, ServerServiceConfig,
    TransportConfig,
};
use crate::manager::{Command, ErrorKind, ManagerError, Shared, Snapshot, UpsertOutcome};
use crate::status::{RejectReason, ServiceState, ServiceStatus};

const BODY_LIMIT: usize = 64 * 1024;
const MAX_NAME_LEN: usize = 255;
const DEFAULT_REJECTED_LIMIT: usize = 100;

/// The OpenAPI document, served at `/v1/openapi.yaml`
const OPENAPI: &str = include_str!("openapi.yaml");
/// Stoplight Elements page rendering `OPENAPI`, served at `/v1/apidoc`
const APIDOC: &str = include_str!("apidoc.html");

type ApiResult = std::result::Result<Response, ApiError>;

/// Start the API server. Dropping or firing the returned sender stops it.
pub async fn start(bind_addr: &str, shared: Arc<Shared>) -> Result<oneshot::Sender<()>> {
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("Failed to listen at `api.bind_addr` {}", bind_addr))?;
    let local = listener.local_addr()?;
    if !local.ip().is_loopback() {
        warn!(
            "The management API listens at {}, which is not a loopback address. \
             Make sure it is not reachable from untrusted networks",
            local
        );
    }
    info!("Management API listening at {}", local);

    let app = router(shared).into_make_service_with_connect_info::<SocketAddr>();
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let ret = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await;
        if let Err(e) = ret {
            error!("Management API failed: {:#}", e);
        }
        info!("Management API at {} stopped", local);
    });
    Ok(stop_tx)
}

fn router(shared: Arc<Shared>) -> Router {
    let authed = Router::new()
        .route("/v1/info", get(info))
        .route("/v1/config", get(config))
        .route("/v1/reload", post(reload))
        .route("/v1/services", get(list_services))
        .route(
            "/v1/services/{name}",
            get(get_service).put(put_service).delete(delete_service),
        )
        .route("/v1/services/{name}/reconnect", post(reconnect))
        .route("/v1/rejected", get(list_rejected).delete(clear_rejected))
        .route_layer(middleware::from_fn_with_state(shared.clone(), auth));

    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/apidoc", get(apidoc))
        .route("/v1/openapi.yaml", get(openapi))
        .merge(authed)
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(shared)
}

// ---------------------------------------------------------------------------
// Errors

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> ApiError {
        ApiError {
            status,
            code,
            message: message.into(),
        }
    }

    fn invalid(message: impl Into<String>) -> ApiError {
        ApiError::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    fn not_found() -> ApiError {
        ApiError::new(StatusCode::NOT_FOUND, "not_found", "No such endpoint")
    }

    fn service_not_found(name: &str) -> ApiError {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "service_not_found",
            format!("No service named '{}'", name),
        )
    }
}

impl From<ManagerError> for ApiError {
    fn from(e: ManagerError) -> ApiError {
        let (status, code) = match e.kind {
            ErrorKind::InvalidRequest => (StatusCode::BAD_REQUEST, "invalid_request"),
            ErrorKind::ServiceNotFound => (StatusCode::NOT_FOUND, "service_not_found"),
            ErrorKind::Conflict => (StatusCode::CONFLICT, "conflict"),
            ErrorKind::BindAddrInUse => (StatusCode::CONFLICT, "bind_addr_in_use"),
            ErrorKind::PersistFailed => (StatusCode::INTERNAL_SERVER_ERROR, "persist_failed"),
            ErrorKind::Restarting => (StatusCode::SERVICE_UNAVAILABLE, "restarting"),
        };
        ApiError::new(status, code, e.message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({ "error": { "code": self.code, "message": self.message } });
        (self.status, Json(body)).into_response()
    }
}

async fn not_found() -> ApiError {
    ApiError::not_found()
}

// ---------------------------------------------------------------------------
// Auth

/// Compare without leaking how many leading bytes match
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
}

static LAST_AUTH_WARNING: AtomicU64 = AtomicU64::new(0);
static SUPPRESSED_AUTH_WARNINGS: AtomicU64 = AtomicU64::new(0);
const AUTH_WARNING_INTERVAL_SECS: u64 = 10;

/// Log failed auth at most once per `AUTH_WARNING_INTERVAL_SECS`
fn warn_auth_failed(peer: Option<SocketAddr>) {
    let now = unix_secs(SystemTime::now());
    let last = LAST_AUTH_WARNING.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= AUTH_WARNING_INTERVAL_SECS
        && LAST_AUTH_WARNING
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        let suppressed = SUPPRESSED_AUTH_WARNINGS.swap(0, Ordering::Relaxed);
        let peer = peer.map_or_else(|| "unknown".to_string(), |p| p.to_string());
        warn!(
            "Rejected a management API request from {} with a missing or wrong token \
             ({} similar requests not logged)",
            peer, suppressed
        );
    } else {
        SUPPRESSED_AUTH_WARNINGS.fetch_add(1, Ordering::Relaxed);
    }
}

async fn auth(State(s): State<Arc<Shared>>, req: Request, next: Next) -> Response {
    let snapshot = s.snapshot();
    let ok = match (snapshot.api(), bearer_token(req.headers())) {
        (Some(api), Some(given)) => ct_eq(api.token.as_bytes(), given.as_bytes()),
        _ => false,
    };
    if !ok {
        let peer = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0);
        warn_auth_failed(peer);
        return ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Missing or wrong bearer token",
        )
        .into_response();
    }
    next.run(req).await
}

// ---------------------------------------------------------------------------
// Helpers

/// Seconds since the Unix epoch. All times in the API use this
fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn mode_str(mode: RunMode) -> &'static str {
    match mode {
        RunMode::Client => "client",
        _ => "server",
    }
}

/// A JSON response carrying the config revision as its ETag
fn with_etag(status: StatusCode, revision: u64, body: Value) -> Response {
    let mut res = (status, Json(body)).into_response();
    if let Ok(v) = HeaderValue::from_str(&format!("\"{}\"", revision)) {
        res.headers_mut().insert(header::ETAG, v);
    }
    res
}

/// `If-Match: "7"` → `Some(7)`. A missing header or `*` matches any revision.
fn if_match(headers: &HeaderMap) -> Result<Option<u64>, ApiError> {
    let Some(v) = headers.get(header::IF_MATCH) else {
        return Ok(None);
    };
    let v = v
        .to_str()
        .map_err(|_| ApiError::invalid("Invalid If-Match header"))?
        .trim();
    if v == "*" {
        return Ok(None);
    }
    let v = v.strip_prefix("W/").unwrap_or(v).trim_matches('"');
    v.parse()
        .map(Some)
        .map_err(|_| ApiError::invalid("If-Match must be a config revision such as \"7\""))
}

fn check_name(name: &str) -> Result<(), ApiError> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(ApiError::invalid(format!(
            "A service name must be 1 to {} bytes long",
            MAX_NAME_LEN
        )));
    }
    Ok(())
}

fn to_value<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

fn server_service_json(c: &ServerServiceConfig) -> Value {
    json!({
        "type": to_value(&c.service_type),
        "bind_addr": c.bind_addr,
        "nodelay": c.nodelay,
        "token_set": c.token.is_some(),
    })
}

fn client_service_json(c: &ClientServiceConfig) -> Value {
    json!({
        "type": to_value(&c.service_type),
        "local_addr": c.local_addr,
        "nodelay": c.nodelay,
        "retry_interval": c.retry_interval,
        "token_set": c.token.is_some(),
    })
}

fn transport_json(t: &TransportConfig) -> Value {
    // A proxy URL may carry a password
    let proxy = t.tcp.proxy.as_ref().map(|u| {
        let mut u = u.clone();
        let _ = u.set_password(None);
        u.to_string()
    });
    let mut v = json!({
        "type": to_value(&t.transport_type),
        "tcp": {
            "nodelay": t.tcp.nodelay,
            "keepalive_secs": t.tcp.keepalive_secs,
            "keepalive_interval": t.tcp.keepalive_interval,
            "proxy": proxy,
            "proxy_password_set": t.tcp.proxy.as_ref().is_some_and(|u| u.password().is_some()),
        },
    });
    if let Some(tls) = &t.tls {
        v["tls"] = json!({
            "hostname": tls.hostname,
            "trusted_root": tls.trusted_root,
            "pkcs12": tls.pkcs12,
            "pkcs12_password_set": tls.pkcs12_password.is_some(),
        });
    }
    if let Some(noise) = &t.noise {
        v["noise"] = json!({
            "pattern": noise.pattern,
            "local_private_key_set": noise.local_private_key.is_some(),
            "remote_public_key": noise.remote_public_key,
        });
    }
    if let Some(ws) = &t.websocket {
        v["websocket"] = json!({ "tls": ws.tls });
    }
    v
}

fn api_json(api: Option<&ApiConfig>) -> Value {
    match api {
        Some(a) => json!({ "bind_addr": a.bind_addr, "persist": a.persist, "token_set": true }),
        None => Value::Null,
    }
}

fn server_config_json(c: &ServerConfig) -> Value {
    let services: Map<String, Value> = c
        .services
        .iter()
        .map(|(k, v)| (k.clone(), server_service_json(v)))
        .collect();
    json!({
        "bind_addr": c.bind_addr,
        "default_token_set": c.default_token.is_some(),
        "heartbeat_interval": c.heartbeat_interval,
        "transport": transport_json(&c.transport),
        "api": api_json(c.api.as_ref()),
        "services": services,
    })
}

fn client_config_json(c: &ClientConfig) -> Value {
    let services: Map<String, Value> = c
        .services
        .iter()
        .map(|(k, v)| (k.clone(), client_service_json(v)))
        .collect();
    json!({
        "remote_addr": c.remote_addr,
        "default_token_set": c.default_token.is_some(),
        "heartbeat_timeout": c.heartbeat_timeout,
        "retry_interval": c.retry_interval,
        "transport": transport_json(&c.transport),
        "api": api_json(c.api.as_ref()),
        "services": services,
    })
}

fn status_json(mode: RunMode, s: Option<ServiceStatus>) -> Value {
    let Some(s) = s else {
        // Not tracked: no control channel (server) or not started yet (client)
        let state = match mode {
            RunMode::Client => ServiceState::Connecting,
            _ => ServiceState::Waiting,
        };
        let mut v = json!({ "state": state.as_str(), "since": null });
        if mode == RunMode::Server {
            v["peer_addr"] = Value::Null;
        }
        return v;
    };
    let mut v = json!({ "state": s.state.as_str(), "since": unix_secs(s.since) });
    match mode {
        RunMode::Client => {
            if s.state == ServiceState::Retrying {
                v["last_error"] = json!(s.last_error);
                v["next_retry_at"] = json!(s.next_retry_at.map(unix_secs));
            }
        }
        _ => v["peer_addr"] = json!(s.peer_addr.map(|a| a.to_string())),
    }
    v
}

/// The `{name, config, status}` object of a service, if it exists
fn service_json(s: &Shared, snapshot: &Snapshot, name: &str) -> Option<Value> {
    let config = match snapshot.mode {
        RunMode::Client => {
            client_service_json(snapshot.config.client.as_ref()?.services.get(name)?)
        }
        _ => server_service_json(snapshot.config.server.as_ref()?.services.get(name)?),
    };
    Some(json!({
        "name": name,
        "config": config,
        "status": status_json(snapshot.mode, s.status.get(name)),
    }))
}

fn service_names(snapshot: &Snapshot) -> Vec<String> {
    let mut names: Vec<String> = match snapshot.mode {
        RunMode::Client => snapshot
            .config
            .client
            .as_ref()
            .map(|c| c.services.keys().cloned().collect())
            .unwrap_or_default(),
        _ => snapshot
            .config
            .server
            .as_ref()
            .map(|c| c.services.keys().cloned().collect())
            .unwrap_or_default(),
    };
    names.sort();
    names
}

fn features() -> Vec<&'static str> {
    let all = [
        ("server", cfg!(feature = "server")),
        ("client", cfg!(feature = "client")),
        ("tls", cfg!(feature = "tls")),
        ("noise", cfg!(feature = "noise")),
        ("websocket", cfg!(feature = "websocket")),
        ("hot-reload", cfg!(feature = "hot-reload")),
        ("api", cfg!(feature = "api")),
        ("console", cfg!(feature = "console")),
    ];
    all.iter().filter(|(_, on)| *on).map(|(f, _)| *f).collect()
}

// ---------------------------------------------------------------------------
// Handlers

async fn apidoc() -> Response {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], APIDOC).into_response()
}

async fn openapi() -> Response {
    (
        [(header::CONTENT_TYPE, "application/yaml; charset=utf-8")],
        OPENAPI,
    )
        .into_response()
}

async fn health(State(s): State<Arc<Shared>>) -> Response {
    if s.is_restarting() {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "restarting" })),
        )
            .into_response()
    } else {
        Json(json!({ "status": "ok" })).into_response()
    }
}

async fn info(State(s): State<Arc<Shared>>) -> Response {
    let snapshot = s.snapshot();
    let now = SystemTime::now();
    let mut v = json!({
        "version": crate::cli::VERSION,
        "mode": mode_str(snapshot.mode),
        "started_at": unix_secs(s.started_at),
        "uptime_secs": now.duration_since(s.started_at).unwrap_or(Duration::ZERO).as_secs(),
        "config_path": s.config_path.display().to_string(),
        "config_revision": snapshot.revision,
        "persist": snapshot.api().is_some_and(|a| a.persist),
        "features": features(),
    });
    match snapshot.mode {
        RunMode::Client => {
            if let Some(c) = &snapshot.config.client {
                v["transport"] = to_value(&c.transport.transport_type);
                v["remote_addr"] = json!(c.remote_addr);
            }
        }
        _ => {
            if let Some(c) = &snapshot.config.server {
                v["transport"] = to_value(&c.transport.transport_type);
                v["bind_addr"] = json!(c.bind_addr);
            }
        }
    }
    with_etag(StatusCode::OK, snapshot.revision, v)
}

async fn config(State(s): State<Arc<Shared>>) -> Response {
    let snapshot = s.snapshot();
    let v = match snapshot.mode {
        RunMode::Client => snapshot.config.client.as_ref().map(client_config_json),
        _ => snapshot.config.server.as_ref().map(server_config_json),
    };
    with_etag(StatusCode::OK, snapshot.revision, v.unwrap_or(Value::Null))
}

async fn reload(State(s): State<Arc<Shared>>) -> ApiResult {
    let summary = s.request(|reply| Command::Reload { reply }).await?;
    let v = json!({
        "restarted": summary.restarted,
        "services_added": summary.services_added,
        "services_removed": summary.services_removed,
        "services_updated": summary.services_updated,
        "config_revision": summary.config_revision,
    });
    Ok(with_etag(StatusCode::OK, summary.config_revision, v))
}

async fn list_services(State(s): State<Arc<Shared>>) -> Response {
    let snapshot = s.snapshot();
    let services: Vec<Value> = service_names(&snapshot)
        .iter()
        .filter_map(|n| service_json(&s, &snapshot, n))
        .collect();
    with_etag(
        StatusCode::OK,
        snapshot.revision,
        json!({ "services": services }),
    )
}

async fn get_service(State(s): State<Arc<Shared>>, Path(name): Path<String>) -> ApiResult {
    let snapshot = s.snapshot();
    let v = service_json(&s, &snapshot, &name).ok_or_else(|| ApiError::service_not_found(&name))?;
    Ok(with_etag(StatusCode::OK, snapshot.revision, v))
}

async fn put_service(
    State(s): State<Arc<Shared>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    check_name(&name)?;
    let if_match = if_match(&headers)?;
    let bad_body = |e: serde_json::Error| ApiError::invalid(format!("Invalid service: {}", e));

    let outcome = match s.snapshot().mode {
        RunMode::Client => {
            let cfg: ClientServiceConfig = serde_json::from_slice(&body).map_err(bad_body)?;
            s.request(|reply| Command::UpsertClientService {
                name: name.clone(),
                cfg,
                if_match,
                reply,
            })
            .await?
        }
        _ => {
            let cfg: ServerServiceConfig = serde_json::from_slice(&body).map_err(bad_body)?;
            s.request(|reply| Command::UpsertServerService {
                name: name.clone(),
                cfg,
                if_match,
                reply,
            })
            .await?
        }
    };

    let snapshot = s.snapshot();
    let v = service_json(&s, &snapshot, &name).ok_or_else(|| ApiError::service_not_found(&name))?;
    let status = match outcome {
        UpsertOutcome::Created => StatusCode::CREATED,
        UpsertOutcome::Replaced | UpsertOutcome::Unchanged => StatusCode::OK,
    };
    Ok(with_etag(status, snapshot.revision, v))
}

async fn delete_service(
    State(s): State<Arc<Shared>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let if_match = if_match(&headers)?;
    s.request(|reply| Command::DeleteService {
        name,
        if_match,
        reply,
    })
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn reconnect(State(s): State<Arc<Shared>>, Path(name): Path<String>) -> ApiResult {
    s.request(|reply| Command::Reconnect { name, reply })
        .await?;
    Ok(StatusCode::ACCEPTED.into_response())
}

async fn list_rejected(
    State(s): State<Arc<Shared>>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    if s.snapshot().mode != RunMode::Server {
        return Err(ApiError::not_found());
    }
    let reason = match q.get("reason") {
        None => None,
        Some(r) => Some(RejectReason::parse(r).ok_or_else(|| {
            ApiError::invalid("`reason` must be `unknown_service` or `auth_failed`")
        })?),
    };
    let limit = match q.get("limit") {
        None => DEFAULT_REJECTED_LIMIT,
        Some(l) => l
            .parse()
            .map_err(|_| ApiError::invalid("`limit` must be a non-negative integer"))?,
    };

    let rejected: Vec<Value> = s
        .status
        .rejections()
        .into_iter()
        .filter(|r| reason.is_none_or(|reason| r.reason == reason))
        .take(limit)
        .map(|r| {
            json!({
                "reason": r.reason.as_str(),
                "service_digest": hex::encode(r.service_digest),
                "service_name": r.service_name,
                "peer_addr": r.peer_addr.to_string(),
                "count": r.count,
                "first_seen": unix_secs(r.first_seen),
                "last_seen": unix_secs(r.last_seen),
            })
        })
        .collect();
    Ok(Json(json!({ "rejected": rejected })).into_response())
}

async fn clear_rejected(State(s): State<Arc<Shared>>) -> ApiResult {
    if s.snapshot().mode != RunMode::Server {
        return Err(ApiError::not_found());
    }
    s.status.clear_rejections();
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unix_secs() {
        assert_eq!(unix_secs(UNIX_EPOCH), 0);
        assert_eq!(
            unix_secs(UNIX_EPOCH + Duration::from_millis(1_794_873_600_999)),
            1_794_873_600
        );
    }

    #[test]
    fn test_openapi_covers_routes() {
        let routes = [
            "/v1/health",
            "/v1/apidoc",
            "/v1/openapi.yaml",
            "/v1/info",
            "/v1/config",
            "/v1/reload",
            "/v1/services",
            "/v1/services/{name}",
            "/v1/services/{name}/reconnect",
            "/v1/rejected",
        ];
        let documented: Vec<&str> = OPENAPI
            .lines()
            .filter_map(|l| l.strip_prefix("  /v1/"))
            .map(|l| l.trim_end_matches(':'))
            .collect();
        for r in routes {
            assert!(
                documented.contains(&r.trim_start_matches("/v1/")),
                "{} is not documented",
                r
            );
        }
        assert_eq!(documented.len(), routes.len(), "{:?}", documented);
    }

    #[test]
    fn test_ct_eq() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    #[test]
    fn test_if_match() {
        let mut h = HeaderMap::new();
        assert_eq!(if_match(&h).unwrap(), None);
        h.insert(header::IF_MATCH, HeaderValue::from_static("\"7\""));
        assert_eq!(if_match(&h).unwrap(), Some(7));
        h.insert(header::IF_MATCH, HeaderValue::from_static("W/\"8\""));
        assert_eq!(if_match(&h).unwrap(), Some(8));
        h.insert(header::IF_MATCH, HeaderValue::from_static("*"));
        assert_eq!(if_match(&h).unwrap(), None);
        h.insert(header::IF_MATCH, HeaderValue::from_static("abc"));
        assert!(if_match(&h).is_err());
    }
}

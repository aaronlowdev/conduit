//! Live runtime state of the running instance, read by the management API.
//!
//! Every control channel gets a unique id. A task only updates (or clears) the
//! entry of its service while the entry still carries its own id, so a stale
//! control channel that is still winding down can't overwrite the state of the
//! one that replaced it.

// Most of the state is only read by the management API, and each mode only
// writes part of it
#![cfg_attr(
    not(all(feature = "api", feature = "server", feature = "client")),
    allow(dead_code)
)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::protocol::Digest;

/// Max number of entries kept in the rejected-handshake table
pub const REJECTED_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    /// Server: no control channel from a client
    Waiting,
    /// Client: connecting / handshaking
    Connecting,
    /// Both: the control channel is up
    Connected,
    /// Client: the last attempt failed, waiting for the next one
    Retrying,
}

impl ServiceState {
    pub fn as_str(&self) -> &'static str {
        match self {
            ServiceState::Waiting => "waiting",
            ServiceState::Connecting => "connecting",
            ServiceState::Connected => "connected",
            ServiceState::Retrying => "retrying",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ServiceStatus {
    id: u64,
    pub state: ServiceState,
    pub since: SystemTime,
    /// Server: address of the client's control channel
    pub peer_addr: Option<SocketAddr>,
    /// Client, `retrying` only
    pub last_error: Option<String>,
    /// Client, `retrying` only
    pub next_retry_at: Option<SystemTime>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    UnknownService,
    AuthFailed,
}

impl RejectReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            RejectReason::UnknownService => "unknown_service",
            RejectReason::AuthFailed => "auth_failed",
        }
    }

    pub fn parse(s: &str) -> Option<RejectReason> {
        match s {
            "unknown_service" => Some(RejectReason::UnknownService),
            "auth_failed" => Some(RejectReason::AuthFailed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Rejection {
    pub reason: RejectReason,
    pub service_digest: Digest,
    pub service_name: Option<String>,
    pub peer_addr: SocketAddr,
    pub count: u64,
    pub first_seen: SystemTime,
    pub last_seen: SystemTime,
}

#[derive(Default)]
struct Inner {
    services: HashMap<String, ServiceStatus>,
    rejected: Vec<Rejection>,
}

#[derive(Default)]
pub struct StatusStore {
    inner: Mutex<Inner>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

impl StatusStore {
    pub fn new() -> StatusStore {
        Default::default()
    }

    /// A process-wide unique id for a control channel
    pub fn next_id() -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // The data stays consistent even if a holder panicked
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, name: &str) -> Option<ServiceStatus> {
        self.lock().services.get(name).cloned()
    }

    /// Start tracking a control channel `id` for `name`, replacing any previous one
    pub fn begin(&self, name: &str, id: u64, state: ServiceState, peer_addr: Option<SocketAddr>) {
        self.lock().services.insert(
            name.to_string(),
            ServiceStatus {
                id,
                state,
                since: SystemTime::now(),
                peer_addr,
                last_error: None,
                next_retry_at: None,
            },
        );
    }

    /// Update the state of `name` if it is still owned by control channel `id`
    pub fn update(
        &self,
        name: &str,
        id: u64,
        state: ServiceState,
        last_error: Option<String>,
        next_retry_at: Option<SystemTime>,
    ) {
        if let Some(s) = self.lock().services.get_mut(name)
            && s.id == id
        {
            if s.state != state {
                s.since = SystemTime::now();
            }
            s.state = state;
            s.last_error = last_error;
            s.next_retry_at = next_retry_at;
        }
    }

    /// Stop tracking `name` if it is still owned by control channel `id`
    pub fn end(&self, name: &str, id: u64) {
        let mut g = self.lock();
        if g.services.get(name).is_some_and(|s| s.id == id) {
            g.services.remove(name);
        }
    }

    /// Stop tracking `name`, whoever owns it
    pub fn remove(&self, name: &str) {
        self.lock().services.remove(name);
    }

    /// Forget all service states. Called when the instance restarts
    pub fn reset_services(&self) {
        self.lock().services.clear();
    }

    pub fn record_rejection(
        &self,
        reason: RejectReason,
        service_digest: Digest,
        service_name: Option<String>,
        peer_addr: SocketAddr,
    ) {
        let now = SystemTime::now();
        let mut g = self.lock();
        let rejected = &mut g.rejected;
        if let Some(r) = rejected.iter_mut().find(|r| {
            r.reason == reason
                && r.service_digest == service_digest
                && r.peer_addr.ip() == peer_addr.ip()
        }) {
            r.count += 1;
            r.last_seen = now;
            r.peer_addr = peer_addr;
            if service_name.is_some() {
                r.service_name = service_name;
            }
            return;
        }

        if rejected.len() >= REJECTED_CAPACITY
            && let Some((i, _)) = rejected.iter().enumerate().min_by_key(|(_, r)| r.last_seen)
        {
            rejected.swap_remove(i);
        }
        rejected.push(Rejection {
            reason,
            service_digest,
            service_name,
            peer_addr,
            count: 1,
            first_seen: now,
            last_seen: now,
        });
    }

    /// Rejections, most recently seen first
    pub fn rejections(&self) -> Vec<Rejection> {
        let mut v = self.lock().rejected.clone();
        v.sort_by_key(|r| std::cmp::Reverse(r.last_seen));
        v
    }

    pub fn clear_rejections(&self) {
        self.lock().rejected.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stale_owner_is_ignored() {
        let s = StatusStore::new();
        let (old, new) = (StatusStore::next_id(), StatusStore::next_id());
        s.begin("a", old, ServiceState::Connected, None);
        s.begin("a", new, ServiceState::Connecting, None);

        // The replaced control channel can neither update nor clear the entry
        s.update("a", old, ServiceState::Retrying, Some("x".into()), None);
        s.end("a", old);
        assert_eq!(s.get("a").unwrap().state, ServiceState::Connecting);

        s.update("a", new, ServiceState::Connected, None, None);
        assert_eq!(s.get("a").unwrap().state, ServiceState::Connected);
        s.end("a", new);
        assert!(s.get("a").is_none());
    }

    #[test]
    fn test_rejections_are_grouped_and_bounded() {
        let s = StatusStore::new();
        let peer: SocketAddr = "1.2.3.4:1000".parse().unwrap();
        let other_port: SocketAddr = "1.2.3.4:2000".parse().unwrap();
        s.record_rejection(RejectReason::UnknownService, [1; 32], None, peer);
        s.record_rejection(RejectReason::UnknownService, [1; 32], None, other_port);
        s.record_rejection(RejectReason::AuthFailed, [1; 32], Some("a".into()), peer);

        let v = s.rejections();
        assert_eq!(v.len(), 2);
        let unknown = v
            .iter()
            .find(|r| r.reason == RejectReason::UnknownService)
            .unwrap();
        assert_eq!(unknown.count, 2);
        assert_eq!(unknown.peer_addr, other_port);

        for i in 0..(REJECTED_CAPACITY * 2) {
            let peer = SocketAddr::from(([10, 0, (i / 256) as u8, (i % 256) as u8], 1));
            s.record_rejection(RejectReason::UnknownService, [2; 32], None, peer);
        }
        assert_eq!(s.rejections().len(), REJECTED_CAPACITY);

        s.clear_rejections();
        assert!(s.rejections().is_empty());
    }
}

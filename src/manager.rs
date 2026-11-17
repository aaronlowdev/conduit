//! The config manager owns the current config, its revision and the running
//! instance. Config changes come from two producers: the config file watcher and
//! the management API. Both go through the same diff (`calculate_events`), so
//! a change is applied the same way whatever its source. See `docs/apis.md`.

// Commands are only sent by the management API
#![cfg_attr(not(feature = "api"), allow(dead_code))]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, error, info};

use crate::config::{ApiConfig, ClientServiceConfig, Config, ServerServiceConfig};
use crate::config_watcher::{
    ClientServiceChange, ConfigChange, ServerServiceChange, calculate_events, watch_config_file,
};
use crate::status::StatusStore;
use crate::{Cli, RunMode, determine_run_mode, run_instance};

/// The config as currently applied
pub struct Snapshot {
    pub config: Config,
    pub revision: u64,
    pub mode: RunMode,
}

impl Snapshot {
    pub fn api(&self) -> Option<&ApiConfig> {
        api_config(&self.config, self.mode)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    InvalidRequest,
    ServiceNotFound,
    Conflict,
    BindAddrInUse,
    PersistFailed,
    Restarting,
}

#[derive(Debug, Clone)]
pub struct ManagerError {
    pub kind: ErrorKind,
    pub message: String,
}

impl ManagerError {
    fn new(kind: ErrorKind, message: impl Into<String>) -> ManagerError {
        ManagerError {
            kind,
            message: message.into(),
        }
    }

    fn invalid(message: impl Into<String>) -> ManagerError {
        ManagerError::new(ErrorKind::InvalidRequest, message)
    }

    fn not_found(name: &str) -> ManagerError {
        ManagerError::new(
            ErrorKind::ServiceNotFound,
            format!("No service named '{}'", name),
        )
    }
}

type Reply<T> = oneshot::Sender<Result<T, ManagerError>>;

#[derive(Debug, Default, Clone)]
pub struct ReloadSummary {
    pub restarted: bool,
    pub services_added: Vec<String>,
    pub services_removed: Vec<String>,
    pub services_updated: Vec<String>,
    pub config_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertOutcome {
    Created,
    Replaced,
    Unchanged,
}

pub enum Command {
    Reload {
        reply: Reply<ReloadSummary>,
    },
    UpsertServerService {
        name: String,
        cfg: ServerServiceConfig,
        if_match: Option<u64>,
        reply: Reply<UpsertOutcome>,
    },
    UpsertClientService {
        name: String,
        cfg: ClientServiceConfig,
        if_match: Option<u64>,
        reply: Reply<UpsertOutcome>,
    },
    DeleteService {
        name: String,
        if_match: Option<u64>,
        reply: Reply<()>,
    },
    Reconnect {
        name: String,
        reply: Reply<()>,
    },
}

/// State shared between the manager and the management API
pub struct Shared {
    snapshot: RwLock<Arc<Snapshot>>,
    restarting: AtomicBool,
    cmd_tx: mpsc::Sender<Command>,
    pub status: Arc<StatusStore>,
    pub config_path: PathBuf,
    pub started_at: SystemTime,
}

impl Shared {
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_restarting(&self) -> bool {
        self.restarting.load(Ordering::SeqCst)
    }

    /// Send a command to the manager and wait for its reply
    pub async fn request<T>(
        &self,
        make: impl FnOnce(Reply<T>) -> Command,
    ) -> Result<T, ManagerError> {
        if self.is_restarting() {
            return Err(restarting());
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx.send(make(tx)).await.map_err(|_| restarting())?;
        rx.await.map_err(|_| restarting())?
    }
}

fn restarting() -> ManagerError {
    ManagerError::new(
        ErrorKind::Restarting,
        "The instance is restarting or shutting down",
    )
}

pub fn api_config(config: &Config, mode: RunMode) -> Option<&ApiConfig> {
    match mode {
        RunMode::Server => config.server.as_ref()?.api.as_ref(),
        RunMode::Client => config.client.as_ref()?.api.as_ref(),
        RunMode::Undetermine => None,
    }
}

fn run_mode(config: &Config, args: &Cli) -> Result<RunMode> {
    match determine_run_mode(config, args) {
        RunMode::Undetermine => Err(anyhow!("Cannot determine running as a server or a client")),
        m => Ok(m),
    }
}

fn section(mode: RunMode) -> &'static str {
    match mode {
        RunMode::Client => "client",
        _ => "server",
    }
}

/// With `persist = true`, both the config file and its directory must be
/// writable: changes are written to a temporary file which is then renamed.
fn check_persist(config: &Config, mode: RunMode, path: &Path) -> Result<()> {
    if !api_config(config, mode).is_some_and(|a| a.persist) {
        return Ok(());
    }
    let hint = "`api.persist = true` needs write access to the config file and its directory";
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .with_context(|| format!("{}: {:?} is not writable", hint, path))?;
    let probe = tmp_path(path);
    std::fs::File::create(&probe)
        .with_context(|| format!("{}: cannot create {:?}", hint, probe))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

fn tmp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(".{}.tmp", name))
}

/// Names of services added, removed and changed between two service maps
fn diff_names<V: PartialEq>(
    old: Option<&HashMap<String, V>>,
    new: Option<&HashMap<String, V>>,
    summary: &mut ReloadSummary,
) {
    let empty = HashMap::new();
    let old = old.unwrap_or(&empty);
    let new = new.unwrap_or(&empty);
    for (name, cfg) in new {
        match old.get(name) {
            None => summary.services_added.push(name.clone()),
            Some(o) if o != cfg => summary.services_updated.push(name.clone()),
            _ => {}
        }
    }
    for name in old.keys() {
        if !new.contains_key(name) {
            summary.services_removed.push(name.clone());
        }
    }
    summary.services_added.sort();
    summary.services_removed.sort();
    summary.services_updated.sort();
}

struct Manager {
    args: Cli,
    path: PathBuf,
    shared: Arc<Shared>,
    current: Config,
    mode: RunMode,
    revision: u64,
    // (The join handle of the instance, The service update channel sender)
    instance: Option<(JoinHandle<()>, mpsc::Sender<ConfigChange>)>,
    // Owns the instance
    instance_shutdown: broadcast::Sender<bool>,
    // (bind_addr, shutdown signal) of the running API server
    #[cfg(feature = "api")]
    api: Option<(String, oneshot::Sender<()>)>,
}

/// Run conduit with the config at `args.config_path` until `shutdown_rx` fires
pub async fn run(args: Cli, mut shutdown_rx: broadcast::Receiver<bool>) -> Result<()> {
    let path = args.config_path.clone().expect("config path is required");
    let config = Config::from_file(&path).await?;
    let mode = run_mode(&config, &args)?;
    check_persist(&config, mode, &path)?;

    let mut file_rx = watch_config_file(&path, shutdown_rx.resubscribe());
    let (cmd_tx, mut cmd_rx) = mpsc::channel(64);
    let shared = Arc::new(Shared {
        snapshot: RwLock::new(Arc::new(Snapshot {
            config: config.clone(),
            revision: 1,
            mode,
        })),
        restarting: AtomicBool::new(false),
        cmd_tx,
        status: Arc::new(StatusStore::new()),
        config_path: path.clone(),
        started_at: SystemTime::now(),
    });

    let (instance_shutdown, _) = broadcast::channel(1);
    let mut m = Manager {
        args,
        path,
        shared,
        current: config,
        mode,
        revision: 1,
        instance: None,
        instance_shutdown,
        #[cfg(feature = "api")]
        api: None,
    };

    debug!("{:?}", m.current);
    m.start_instance();
    if let Err(e) = m.sync_api().await {
        m.stop().await;
        return Err(e);
    }

    loop {
        tokio::select! {
            Some(()) = file_rx.recv() => {
                info!("Rescan the configuration");
                if let Err(e) = m.reload().await {
                    error!("The changed configuration is invalid. Ignored: {}", e.message);
                }
            },
            Some(cmd) = cmd_rx.recv() => m.handle(cmd).await,
            _ = shutdown_rx.recv() => break,
        }
    }

    m.stop().await;
    Ok(())
}

impl Manager {
    fn start_instance(&mut self) {
        let (service_update_tx, service_update_rx) = mpsc::channel(1024);
        self.shared.status.reset_services();
        let handle = tokio::spawn(run_instance(
            self.current.clone(),
            self.mode,
            self.instance_shutdown.subscribe(),
            service_update_rx,
            self.shared.status.clone(),
        ));
        self.instance = Some((handle, service_update_tx));
    }

    async fn stop_instance(&mut self) {
        if let Some((handle, _)) = self.instance.take() {
            let _ = self.instance_shutdown.send(true);
            if let Err(e) = handle.await {
                error!("The instance exited abnormally: {}", e);
            }
        }
    }

    async fn stop(&mut self) {
        #[cfg(feature = "api")]
        if let Some((_, stop)) = self.api.take() {
            let _ = stop.send(());
        }
        self.stop_instance().await;
    }

    /// Start, stop or move the API server to match the current config.
    /// The token and `persist` are read from the snapshot on every request,
    /// so only a change of `bind_addr` needs a new listener.
    async fn sync_api(&mut self) -> Result<()> {
        #[cfg(feature = "api")]
        {
            let desired = api_config(&self.current, self.mode).map(|a| a.bind_addr.clone());
            let running = self.api.as_ref().map(|(addr, _)| addr.clone());
            if desired == running {
                return Ok(());
            }
            if let Some((_, stop)) = self.api.take() {
                let _ = stop.send(());
            }
            if let Some(addr) = desired {
                let stop = crate::api::start(&addr, self.shared.clone()).await?;
                self.api = Some((addr, stop));
            }
        }
        Ok(())
    }

    fn publish(&self) {
        let snapshot = Arc::new(Snapshot {
            config: self.current.clone(),
            revision: self.revision,
            mode: self.mode,
        });
        *self
            .shared
            .snapshot
            .write()
            .unwrap_or_else(|e| e.into_inner()) = snapshot;
    }

    async fn send(&self, change: ConfigChange) {
        if let Some((_, tx)) = &self.instance {
            let _ = tx.send(change).await;
        }
    }

    async fn reload(&mut self) -> Result<ReloadSummary, ManagerError> {
        let new = Config::from_file(&self.path)
            .await
            .map_err(|e| ManagerError::invalid(format!("{:#}", e)))?;
        self.apply(new).await
    }

    /// Apply a new config, restarting the instance only when needed
    async fn apply(&mut self, new: Config) -> Result<ReloadSummary, ManagerError> {
        let mut summary = ReloadSummary {
            config_revision: self.revision,
            ..Default::default()
        };
        let Some(events) = calculate_events(&self.current, &new) else {
            return Ok(summary);
        };

        let mode =
            run_mode(&new, &self.args).map_err(|e| ManagerError::invalid(format!("{:#}", e)))?;
        check_persist(&new, mode, &self.path)
            .map_err(|e| ManagerError::invalid(format!("{:#}", e)))?;

        match mode {
            RunMode::Client => diff_names(
                self.current.client.as_ref().map(|c| &c.services),
                new.client.as_ref().map(|c| &c.services),
                &mut summary,
            ),
            _ => diff_names(
                self.current.server.as_ref().map(|c| &c.services),
                new.server.as_ref().map(|c| &c.services),
                &mut summary,
            ),
        }

        let general =
            mode != self.mode || events.iter().any(|e| matches!(e, ConfigChange::General(_)));

        if general {
            info!("General configuration change detected. Restarting...");
            self.shared.restarting.store(true, Ordering::SeqCst);
            self.stop_instance().await;
            self.current = new;
            self.mode = mode;
            self.revision += 1;
            self.start_instance();
            self.shared.restarting.store(false, Ordering::SeqCst);
            summary.restarted = true;
        } else {
            self.current = new;
            self.revision += 1;
            for e in events {
                info!("Service change detected. {:?}", e);
                self.send(e).await;
            }
        }
        self.publish();

        if let Err(e) = self.sync_api().await {
            error!("Failed to reconfigure the management API: {:#}", e);
        }

        summary.config_revision = self.revision;
        Ok(summary)
    }

    async fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Reload { reply } => {
                let _ = reply.send(self.reload().await);
            }
            Command::UpsertServerService {
                name,
                cfg,
                if_match,
                reply,
            } => {
                let _ = reply.send(self.upsert_server(name, cfg, if_match).await);
            }
            Command::UpsertClientService {
                name,
                cfg,
                if_match,
                reply,
            } => {
                let _ = reply.send(self.upsert_client(name, cfg, if_match).await);
            }
            Command::DeleteService {
                name,
                if_match,
                reply,
            } => {
                let _ = reply.send(self.delete(name, if_match).await);
            }
            Command::Reconnect { name, reply } => {
                let _ = reply.send(self.reconnect(name).await);
            }
        }
    }

    fn check_mode(&self, mode: RunMode) -> Result<(), ManagerError> {
        if self.mode != mode {
            return Err(ManagerError::invalid(format!(
                "Running as a {}",
                section(self.mode)
            )));
        }
        Ok(())
    }

    fn check_revision(&self, if_match: Option<u64>) -> Result<(), ManagerError> {
        match if_match {
            Some(r) if r != self.revision => Err(ManagerError::new(
                ErrorKind::Conflict,
                format!(
                    "The config revision is {}, not {}. Fetch it again and retry",
                    self.revision, r
                ),
            )),
            _ => Ok(()),
        }
    }

    async fn upsert_server(
        &mut self,
        name: String,
        raw: ServerServiceConfig,
        if_match: Option<u64>,
    ) -> Result<UpsertOutcome, ManagerError> {
        self.check_mode(RunMode::Server)?;
        self.check_revision(if_match)?;

        let server = self.current.server.as_mut().expect("running as a server");
        let mut cfg = raw.clone();
        cfg.name = name.clone();
        if cfg.bind_addr.is_empty() {
            return Err(ManagerError::invalid("`bind_addr` must not be empty"));
        }
        if cfg.token.is_none() {
            cfg.token = server.default_token.clone();
        }
        if cfg.token.is_none() {
            return Err(ManagerError::invalid(format!(
                "The token of service {} is not set, and there is no `default_token`",
                name
            )));
        }
        if let Some((other, _)) = server
            .services
            .iter()
            .find(|(n, s)| **n != name && s.bind_addr == cfg.bind_addr)
        {
            return Err(ManagerError::new(
                ErrorKind::BindAddrInUse,
                format!("Service '{}' already uses {}", other, cfg.bind_addr),
            ));
        }

        let outcome = match server.services.get(&name) {
            Some(old) if *old == cfg => return Ok(UpsertOutcome::Unchanged),
            Some(_) => UpsertOutcome::Replaced,
            None => UpsertOutcome::Created,
        };
        server.services.insert(name.clone(), cfg.clone());
        self.revision += 1;
        self.publish();
        info!("Service {} set through the API", name);
        self.send(ConfigChange::ServerChange(ServerServiceChange::Add(cfg)))
            .await;
        self.persist(&name, Some(toml_of(&raw)?))?;
        Ok(outcome)
    }

    async fn upsert_client(
        &mut self,
        name: String,
        raw: ClientServiceConfig,
        if_match: Option<u64>,
    ) -> Result<UpsertOutcome, ManagerError> {
        self.check_mode(RunMode::Client)?;
        self.check_revision(if_match)?;

        let client = self.current.client.as_mut().expect("running as a client");
        let mut cfg = raw.clone();
        cfg.name = name.clone();
        if cfg.local_addr.is_empty() {
            return Err(ManagerError::invalid("`local_addr` must not be empty"));
        }
        if cfg.token.is_none() {
            cfg.token = client.default_token.clone();
        }
        if cfg.token.is_none() {
            return Err(ManagerError::invalid(format!(
                "The token of service {} is not set, and there is no `default_token`",
                name
            )));
        }
        if cfg.retry_interval.is_none() {
            cfg.retry_interval = Some(client.retry_interval);
        }

        let outcome = match client.services.get(&name) {
            Some(old) if *old == cfg => return Ok(UpsertOutcome::Unchanged),
            Some(_) => UpsertOutcome::Replaced,
            None => UpsertOutcome::Created,
        };
        client.services.insert(name.clone(), cfg.clone());
        self.revision += 1;
        self.publish();
        info!("Service {} set through the API", name);
        self.send(ConfigChange::ClientChange(ClientServiceChange::Add(cfg)))
            .await;
        self.persist(&name, Some(toml_of(&raw)?))?;
        Ok(outcome)
    }

    async fn delete(&mut self, name: String, if_match: Option<u64>) -> Result<(), ManagerError> {
        let removed = match self.mode {
            RunMode::Client => self
                .current
                .client
                .as_ref()
                .is_some_and(|c| c.services.contains_key(&name)),
            _ => self
                .current
                .server
                .as_ref()
                .is_some_and(|c| c.services.contains_key(&name)),
        };
        if !removed {
            return Err(ManagerError::not_found(&name));
        }
        self.check_revision(if_match)?;

        let change = match self.mode {
            RunMode::Client => {
                if let Some(c) = self.current.client.as_mut() {
                    c.services.remove(&name);
                }
                ConfigChange::ClientChange(ClientServiceChange::Delete(name.clone()))
            }
            _ => {
                if let Some(c) = self.current.server.as_mut() {
                    c.services.remove(&name);
                }
                ConfigChange::ServerChange(ServerServiceChange::Delete(name.clone()))
            }
        };
        self.revision += 1;
        self.publish();
        info!("Service {} deleted through the API", name);
        self.send(change).await;
        self.persist(&name, None)
    }

    async fn reconnect(&mut self, name: String) -> Result<(), ManagerError> {
        let change = match self.mode {
            RunMode::Client => {
                let cfg = self
                    .current
                    .client
                    .as_ref()
                    .and_then(|c| c.services.get(&name))
                    .ok_or_else(|| ManagerError::not_found(&name))?;
                ConfigChange::ClientChange(ClientServiceChange::Reconnect(cfg.clone()))
            }
            _ => {
                if !self
                    .current
                    .server
                    .as_ref()
                    .is_some_and(|c| c.services.contains_key(&name))
                {
                    return Err(ManagerError::not_found(&name));
                }
                ConfigChange::ServerChange(ServerServiceChange::Reconnect(name.clone()))
            }
        };
        info!("Service {} reconnecting on API request", name);
        self.send(change).await;
        Ok(())
    }

    /// Write `[<section>.services.<name>]` to the config file if `persist` is on.
    /// `None` removes the service.
    fn persist(&self, name: &str, value: Option<String>) -> Result<(), ManagerError> {
        if !api_config(&self.current, self.mode).is_some_and(|a| a.persist) {
            return Ok(());
        }
        #[cfg(feature = "api")]
        write_service(&self.path, section(self.mode), name, value.as_deref()).map_err(|e| {
            error!("Failed to write the config file: {:#}", e);
            ManagerError::new(
                ErrorKind::PersistFailed,
                format!(
                    "The change is applied but not saved to the config file: {:#}",
                    e
                ),
            )
        })?;
        #[cfg(not(feature = "api"))]
        let _ = (name, value);
        Ok(())
    }
}

/// The service config as it is written to the file: only the fields the user set
fn toml_of<T: serde::Serialize>(cfg: &T) -> Result<String, ManagerError> {
    toml::to_string(cfg).map_err(|e| ManagerError::invalid(format!("{:#}", e)))
}

#[cfg(feature = "api")]
fn write_service(path: &Path, section: &str, name: &str, value: Option<&str>) -> Result<()> {
    use toml_edit::{DocumentMut, Item, Table};

    let text = std::fs::read_to_string(path)?;
    let mut doc: DocumentMut = text.parse().context("Failed to parse the config file")?;
    let sec = doc
        .get_mut(section)
        .and_then(Item::as_table_mut)
        .ok_or_else(|| anyhow!("`[{}]` is not a table", section))?;
    if !sec.contains_key("services") {
        let mut t = Table::new();
        t.set_implicit(true);
        sec.insert("services", Item::Table(t));
    }
    let services = sec
        .get_mut("services")
        .and_then(Item::as_table_mut)
        .ok_or_else(|| anyhow!("`{}.services` is not a table", section))?;

    match value {
        None => {
            services.remove(name);
        }
        Some(v) => {
            let new: DocumentMut = v.parse()?;
            let new = new.as_table();
            match services.get_mut(name).and_then(Item::as_table_mut) {
                // Update in place to keep comments and key order
                Some(existing) => {
                    let stale: Vec<String> = existing
                        .iter()
                        .map(|(k, _)| k.to_string())
                        .filter(|k| !new.contains_key(k))
                        .collect();
                    for k in stale {
                        existing.remove(&k);
                    }
                    for (k, item) in new.iter() {
                        match existing.get_mut(k).and_then(Item::as_value_mut) {
                            // Keep the comment after the value
                            Some(old) => {
                                let decor = old.decor().clone();
                                let mut value = item.as_value().cloned().unwrap();
                                *value.decor_mut() = decor;
                                *old = value;
                            }
                            None => {
                                existing.insert(k, item.clone());
                            }
                        }
                    }
                }
                None => {
                    let mut t = Table::new();
                    for (k, item) in new.iter() {
                        t.insert(k, item.clone());
                    }
                    services.insert(name, Item::Table(t));
                }
            }
        }
    }

    write_atomically(path, doc.to_string().as_bytes())
}

/// Write to a temporary file with the original permissions, then rename it
#[cfg(feature = "api")]
fn write_atomically(path: &Path, content: &[u8]) -> Result<()> {
    use std::io::Write;

    let tmp = tmp_path(path);
    let mut f =
        std::fs::File::create(&tmp).with_context(|| format!("Failed to create {:?}", tmp))?;
    if let Ok(meta) = std::fs::metadata(path) {
        std::fs::set_permissions(&tmp, meta.permissions())?;
    }
    f.write_all(content)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path).with_context(|| format!("Failed to replace {:?}", path))?;
    Ok(())
}

#[cfg(all(test, feature = "api"))]
mod tests {
    use super::*;

    #[test]
    fn test_write_service_keeps_comments() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("conduit-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("server.toml");
        std::fs::write(
            &path,
            r#"# top comment
[server]
bind_addr = "0.0.0.0:2333" # listen here
default_token = "t"

# ssh
[server.services.ssh]
bind_addr = "0.0.0.0:2222" # ssh port
nodelay = true
"#,
        )?;

        // Replace: `nodelay` dropped, `bind_addr` changed, comments kept
        let cfg = ServerServiceConfig {
            bind_addr: "0.0.0.0:2223".into(),
            ..Default::default()
        };
        write_service(&path, "server", "ssh", Some(&toml::to_string(&cfg)?))?;
        // Create
        let cfg = ServerServiceConfig {
            bind_addr: "0.0.0.0:8080".into(),
            token: Some("w".into()),
            ..Default::default()
        };
        write_service(&path, "server", "web", Some(&toml::to_string(&cfg)?))?;

        let s = std::fs::read_to_string(&path)?;
        assert!(s.contains("# top comment"));
        assert!(s.contains("# listen here"));
        assert!(s.contains("# ssh\n[server.services.ssh]"));
        assert!(s.contains("bind_addr = \"0.0.0.0:2223\" # ssh port"));
        assert!(!s.contains("nodelay"));
        assert!(s.contains("[server.services.web]"));

        let parsed: Config = toml::from_str(&s)?;
        let services = &parsed.server.unwrap().services;
        assert_eq!(services["web"].token.as_deref(), Some("w"));
        assert_eq!(services["ssh"].bind_addr, "0.0.0.0:2223");

        // Delete
        write_service(&path, "server", "ssh", None)?;
        let parsed: Config = toml::from_str(&std::fs::read_to_string(&path)?)?;
        assert!(!parsed.server.unwrap().services.contains_key("ssh"));
        assert!(!tmp_path(&path).exists());

        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn test_diff_names() {
        let old: HashMap<String, u32> = [("a".into(), 1), ("b".into(), 1)].into();
        let new: HashMap<String, u32> = [("b".into(), 2), ("c".into(), 1)].into();
        let mut s = ReloadSummary::default();
        diff_names(Some(&old), Some(&new), &mut s);
        assert_eq!(s.services_added, vec!["c"]);
        assert_eq!(s.services_removed, vec!["a"]);
        assert_eq!(s.services_updated, vec!["b"]);
    }
}

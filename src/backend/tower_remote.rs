//! Sessions on a host's Tower daemon, behind [`crate::tower::FLAG`].
//!
//! With the flag set and an SSH host opted in, its new sessions run under the Tower
//! installed there. Under pooled-localhost (`[launcher] pooled`) this
//! machine is such a host too: its link runs the same CLI through a local
//! login shell instead of ssh, so the dashboard here and one reaching this
//! machine over ssh share one daemon and see each other's sessions. When Tower is disabled for a host, sessions an earlier run started there
//! stay listed and operable, but no daemon is started and nothing new runs
//! on Tower. The dashboard speaks Tower's protocol on the daemon's own
//! socket, forwarded over the host's shared ssh connection like
//! `miao-server`'s (reached directly under pooled-localhost): one connection
//! follows the session records and opens, stops and tags sessions. Daemons
//! predating `requests.concurrent.v1` pause events while handling a call. Only
//! an attach window runs `tower-cli attach`. Nothing here starts a daemon
//! except [`TowerLink::ready`], which settles which Tower the host runs first,
//! and starts the one this dashboard carries only when none of it is running
//! (see [`DEPLOY_REL`]). The socket's path comes from the daemon's report, or
//! for a daemon that predates it, from the login shell's environment.
//!
//! On opted-in SSH hosts, Tower is the sole daemon. Its subscription supplies
//! host readiness and reconnect events. Pooled localhost and SSH hosts using
//! the legacy backend can also follow an existing Tower alongside their pool.

pub(crate) const LAUNCH_OPTIONS: &str = "session.launch-options.v1";
const ATTENTION_RAISE: &str = "sessions.attention-raise.v1";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Overrides {
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct Inventory {
    harnesses: Vec<Entry>,
}

#[derive(Debug, serde::Deserialize)]
struct Entry {
    harness: String,
    #[serde(flatten)]
    catalog: Catalog,
}

impl Inventory {
    pub(crate) fn get(&self, agent: crate::agent::AgentKind) -> Option<&Catalog> {
        let id = crate::tower::harness(agent)?.id();
        self.harnesses
            .iter()
            .find(|entry| entry.harness == id)
            .map(|entry| &entry.catalog)
    }
}

struct CachedInventory {
    generation: u64,
    fetched: tokio::time::Instant,
    inventory: Arc<Inventory>,
}

#[derive(Debug, Default, Clone, serde::Deserialize)]
pub(crate) struct Catalog {
    pub models: Vec<Model>,
    #[serde(default)]
    pub default_efforts: Vec<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct Model {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub efforts: Vec<String>,
}

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use tokio::process::Command;
use tower_client::{Connection, Error};
use tower_protocol::AgentRecord;

use super::{
    AttachPlan, ConnLog, KillOutcome, LaunchPlan, OpenSpec, REMOTE_OUTPUT_CAP, ResumePlan,
    capped_output, host_text_safe, login_shell_quote_arg, login_shell_safe, ssh_common_opts,
};
use crate::state::{self, HostId, LauncherState, SessionFlags, SessionKey};

/// Tower's command-line client, found on the host's login `PATH`.
const CLI: &str = "tower-cli";

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// How many times a new forward's local socket is looked for.
const FORWARD_ATTEMPTS: u32 = 8;
const RETRY_INITIAL: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// A stream that lasted this long was healthy, so its loss retries promptly.
const HEALTHY: Duration = Duration::from_secs(30);
/// How often a host is asked again, with the flag unset, after its Tower
/// was found absent or idle.
const RETRY_DORMANT: Duration = Duration::from_secs(600);

/// How a link reaches its host's shell.
enum Via {
    /// The host's shared SSH connection.
    Ssh { target: String, opts: Vec<String> },
    /// `/bin/sh` on this machine: pooled-localhost.
    Local,
}

struct HostSshSetup {
    options: Vec<String>,
    reconnect: super::ssh::Reconnect,
    prepared: bool,
}

/// One host's Tower: its live sessions, and how to reach its CLI.
pub(crate) struct TowerLink {
    pub(super) enabled: bool,
    host: HostId,
    via: Via,
    clipboard: Option<super::tower_clipboard::Grant>,
    /// Live sessions by Tower id.
    rows: Mutex<HashMap<String, TowerRow>>,
    /// Shared with the host's row filter. An exit or new reservation settles
    /// an optimistic kill even when Tower reuses the id for a resumed session.
    pub(super) presumed_dead: Arc<Mutex<HashMap<SessionKey, Instant>>>,
    /// The event stream has delivered its first snapshot and is still up.
    mirrored: AtomicBool,
    snapshot_epoch: AtomicU64,
    dirty: Arc<AtomicBool>,
    log: Arc<ConnLog>,
    task: OnceLock<tokio::task::AbortHandle>,
    stopped: AtomicBool,
    /// Present only when Tower owns the SSH host's connection lifecycle.
    ssh_setup: OnceLock<tokio::sync::Mutex<HostSshSetup>>,
    version: Mutex<Option<String>>,
    capabilities: Mutex<Vec<String>>,
    inventory: tokio::sync::Mutex<Option<CachedInventory>>,
    /// The build whose deploy last failed, and when, so a host that refuses
    /// it is not sent tens of megabytes on every reconnect.
    refused: Mutex<Option<(String, Instant)>>,
    /// The host's `tower-cli`, once [`Self::ready`] found its Tower running.
    cli: Mutex<Option<String>>,
    /// Held while [`Self::ready`] inspects or starts the host's Tower, so a
    /// launch waits for an upload already under way instead of racing it.
    preparing: tokio::sync::Mutex<()>,
    /// The daemon's socket on the host, once known.
    socket: Mutex<Option<String>>,
    /// Serializes connection setup and teardown for this host's forward.
    endpoint: tokio::sync::Mutex<Option<Endpoint>>,
    #[cfg(test)]
    probe_socket: OnceLock<PathBuf>,
    generation: AtomicU64,
    // A reply from a retired endpoint may complete after its replacement.
    latency: Mutex<(u64, Option<Duration>)>,
    next_row_lifetime: AtomicU64,
}

/// Keep the last host count beside the displayed bit. A hook or tag event
/// may repeat that count while an attach or detach report is in flight.
struct TowerRow {
    state: LauncherState,
    reservation: super::Reservation,
    attach_count: u32,
    revision: u64,
    /// Changes on removal, an ended record, or a fresh subscription snapshot.
    lifetime: u64,
}

/// The local socket a link connects to: the daemon's own under
/// pooled-localhost, or a forward of it.
struct Endpoint {
    connection: Option<Arc<Connection>>,
    local: PathBuf,
    remote: String,
    generation: u64,
    /// The `-N` child that asked for the forward; see
    /// [`super::forward_unix_socket`].
    _forward: Option<tokio::process::Child>,
    _owner: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// A retired link can still be cancelling its SSH forward as its replacement
/// starts. Hold the pathname until cancellation completes so retirement cannot
/// unlink the replacement's socket.
fn forward_owner(local: &Path) -> Arc<tokio::sync::Mutex<()>> {
    type SocketOwners = HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>;
    static OWNERS: LazyLock<Mutex<SocketOwners>> = LazyLock::new(Mutex::default);
    let mut owners = OWNERS.lock().unwrap();
    if let Some(owner) = owners.get(local).and_then(Weak::upgrade) {
        return owner;
    }
    owners.retain(|_, owner| owner.strong_count() > 0);
    let owner = Arc::new(tokio::sync::Mutex::new(()));
    owners.insert(local.to_owned(), Arc::downgrade(&owner));
    owner
}

/// Why a CLI call failed. `unreachable` means the command may never have
/// reached Tower.
#[derive(Debug)]
struct Failure {
    unreachable: bool,
    /// Structured details for a request refused by the daemon or its negotiated capabilities.
    data: Option<tower_protocol::ErrorData>,
    message: String,
}

impl std::error::Error for Failure {}

impl Failure {
    fn call(method: &str, error: Error) -> Self {
        if let Error::Rpc(rpc) = error {
            return Self {
                unreachable: false,
                message: format!("{}: {}", rpc.data.code, rpc.message),
                data: Some(rpc.data),
            };
        }
        Self::other(format!("`{method}` failed: {error}"))
    }

    fn other(message: impl Into<String>) -> Self {
        Self {
            unreachable: false,
            data: None,
            message: message.into(),
        }
    }

    fn unreachable(message: impl Into<String>) -> Self {
        Self {
            unreachable: true,
            ..Self::other(message)
        }
    }

    fn existing_id(&self) -> Option<&str> {
        let data = self.data.as_ref()?;
        match (data.code.as_str(), data.details.get("id")) {
            ("already_managed", Some(tower_protocol::Value::String(id))) if !id.is_empty() => {
                Some(id)
            }
            _ => None,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl TowerLink {
    pub(crate) fn new(
        host: HostId,
        target: &str,
        ssh_options: &[String],
        enabled: bool,
        clipboard: bool,
        dirty: Arc<AtomicBool>,
        log: Arc<ConnLog>,
    ) -> Arc<Self> {
        Self::with(
            host,
            Via::Ssh {
                target: target.to_string(),
                opts: ssh_common_opts(&state::ssh_control_path(target), ssh_options),
            },
            enabled,
            clipboard,
            dirty,
            log,
        )
    }

    /// The link for this machine's own Tower, under pooled-localhost.
    pub(crate) fn local(host: HostId, dirty: Arc<AtomicBool>, log: Arc<ConnLog>) -> Arc<Self> {
        Self::with(host, Via::Local, crate::tower::enabled(), false, dirty, log)
    }

    fn with(
        host: HostId,
        via: Via,
        enabled: bool,
        clipboard: bool,
        dirty: Arc<AtomicBool>,
        log: Arc<ConnLog>,
    ) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            host,
            via,
            clipboard: (enabled && clipboard).then(Default::default),
            rows: Mutex::default(),
            presumed_dead: Arc::default(),
            mirrored: AtomicBool::new(false),
            snapshot_epoch: AtomicU64::new(0),
            dirty,
            log,
            task: OnceLock::new(),
            stopped: AtomicBool::new(false),
            refused: Mutex::default(),
            ssh_setup: OnceLock::new(),
            version: Mutex::default(),
            capabilities: Mutex::default(),
            inventory: Default::default(),
            cli: Mutex::default(),
            preparing: tokio::sync::Mutex::default(),
            socket: Mutex::default(),
            endpoint: tokio::sync::Mutex::default(),
            #[cfg(test)]
            probe_socket: OnceLock::new(),
            generation: AtomicU64::new(0),
            latency: Mutex::default(),
            next_row_lifetime: AtomicU64::new(0),
        })
    }

    /// Start following the host's sessions until [`Self::stop`].
    pub(crate) fn start(self: &Arc<Self>) {
        let task = tokio::spawn(follow(Arc::downgrade(self)));
        let _ = self.task.set(task.abort_handle());
    }

    /// Own an SSH host using Tower as its sole source of host and session state.
    pub(super) fn start_host(
        self: &Arc<Self>,
        shared: super::ConnectionShared,
        options: Vec<String>,
        fresh: bool,
    ) {
        let _ = self.ssh_setup.set(tokio::sync::Mutex::new(HostSshSetup {
            options,
            reconnect: super::ssh::Reconnect::new(fresh),
            prepared: false,
        }));
        let task = tokio::spawn(follow_host(self.clone(), shared));
        let _ = self.task.set(task.abort_handle());
    }

    pub(crate) fn version(&self) -> Option<String> {
        self.version.lock().unwrap().clone()
    }

    pub(crate) fn supports(&self, capability: &str) -> bool {
        self.capabilities
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == capability)
    }

    /// A host operation on the same negotiated connection as the subscription.
    pub(crate) async fn request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        self.ready().await.map_err(anyhow::Error::msg)?;
        self.rpc(method, params).await.map_err(|failure| {
            let message = format!("{method} on {}: {failure}", self.host);
            anyhow::Error::new(failure).context(message)
        })
    }

    pub(super) fn error_code(error: &anyhow::Error) -> Option<&str> {
        Some(
            error
                .downcast_ref::<Failure>()?
                .data
                .as_ref()?
                .code
                .as_str(),
        )
    }

    pub(crate) fn stop(self: &Arc<Self>) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(task) = self.task.get() {
            task.abort();
        }
        if let Some(grant) = &self.clipboard {
            grant.retire();
        }
        self.forget();
        self.lost();
        self.rows.lock().unwrap().clear();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let link = self.clone();
            runtime.spawn(async move {
                let mut slot = link.endpoint.lock().await;
                link.clear_endpoint(&mut slot).await;
            });
        }
    }

    pub(crate) fn rows(&self) -> Vec<LauncherState> {
        self.rows
            .lock()
            .unwrap()
            .values()
            .map(|row| row.state.clone())
            .collect()
    }

    /// Whether the host's sessions are known: the stream is up and has
    /// delivered its snapshot.
    pub(super) fn latency(&self) -> Option<Duration> {
        self.latency.lock().unwrap().1
    }

    pub(crate) fn reported(&self) -> bool {
        self.mirrored.load(Ordering::Acquire)
    }

    pub(super) fn snapshot_epoch(&self) -> Option<u64> {
        self.reported()
            .then(|| self.snapshot_epoch.load(Ordering::Relaxed))
    }

    pub(super) fn reservation(&self, key: &SessionKey, token: &str) -> Option<super::Reservation> {
        let rows = self.rows.lock().unwrap();
        let row = rows.get(token)?;
        (row.state.key() == *key).then_some(row.reservation)
    }

    pub(super) fn binding_presence(&self, token: &str) -> super::BindingPresence {
        let rows = self.rows.lock().unwrap();
        if !self.reported() {
            return super::BindingPresence::Unknown;
        }
        rows.get(token)
            .map_or(super::BindingPresence::Missing, |row| {
                super::BindingPresence::Present(row.state.status.clone())
            })
    }

    pub(super) fn confirmed_open(&self, id: &str) -> Option<super::PublishedOpen> {
        let rows = self.rows.lock().unwrap();
        if !self.reported() {
            return None;
        }
        rows.get(id).map(|row| super::PublishedOpen {
            key: row.state.key(),
            tower_lifetime: Some(row.lifetime),
        })
    }

    /// The Tower id of the session `key` names.
    pub(crate) fn id(&self, key: &SessionKey) -> Option<String> {
        self.rows
            .lock()
            .unwrap()
            .iter()
            .find(|(_, row)| &row.state.key() == key)
            .map(|(id, _)| id.clone())
    }

    pub(super) fn reports_gone(&self, key: &SessionKey) -> bool {
        let rows = self.rows.lock().unwrap();
        self.reported() && !rows.values().any(|row| &row.state.key() == key)
    }

    pub(super) fn presume_attached(&self, key: &SessionKey, attached: bool) {
        let mut rows = self.rows.lock().unwrap();
        if let Some(row) = rows.values_mut().find(|r| &r.state.key() == key)
            && row.state.attached != Some(attached)
        {
            row.state.attached = Some(attached);
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Whether `name`, a row's pool session, is one of this Tower's.
    pub(crate) fn owns(&self, name: &str) -> bool {
        let rows = self.rows.lock().unwrap();
        self.reported() && rows.contains_key(name)
    }

    /// The argv for a window attached to session `id`.
    pub(crate) fn attach_argv(&self, id: &str) -> Vec<String> {
        let command = remote_command(self.cli().as_deref(), &cli_args(&["attach", id]));
        match &self.via {
            Via::Ssh { target, opts } => {
                if let Some(grant) = &self.clipboard
                    && self.supports("clipboard.images.v1")
                {
                    match grant.argv(&self.host, id, target, opts) {
                        Ok(argv) => return argv,
                        Err(error) => self
                            .log
                            .error(format!("Tower clipboard unavailable: {error}")),
                    }
                }
                let mut argv = vec!["ssh".to_string(), "-t".to_string()];
                argv.extend(opts.iter().cloned());
                argv.extend([target.clone(), command]);
                argv
            }
            // The wrapper signals this PID when the pane closes. Keep it
            // through the login-shell chain all the way to tower-cli.
            Via::Local => vec!["/bin/sh".into(), "-c".into(), format!("exec {command}")],
        }
    }

    /// Reserve a session for `spec`; it starts when its window attaches, so
    /// the agent meets the real terminal.
    pub(crate) async fn open(&self, spec: OpenSpec) -> anyhow::Result<LaunchPlan> {
        self.open_with_options(spec, Overrides::default()).await
    }

    fn current_inventory(&self, cache: &Option<CachedInventory>) -> Option<Arc<Inventory>> {
        let cached = cache.as_ref()?;
        (cached.generation == self.generation.load(Ordering::Relaxed)
            && cached.fetched.elapsed() < Duration::from_secs(300))
        .then(|| cached.inventory.clone())
    }

    /// A warm launcher can paint every row immediately, even before the next tick.
    pub(crate) fn cached_inventory(&self) -> Option<Arc<Inventory>> {
        let cache = self.inventory.try_lock().ok()?;
        self.current_inventory(&cache)
    }

    /// One read for the whole host. Only inventory readers take this lock.
    pub(crate) async fn launch_inventory(&self) -> anyhow::Result<Arc<Inventory>> {
        let mut cache = self.inventory.lock().await;
        if let Some(current) = self.current_inventory(&cache) {
            return Ok(current);
        }
        self.ready().await.map_err(anyhow::Error::msg)?;
        let (generation, data) = self
            .rpc_with_generation("session.launch_options", serde_json::json!({}))
            .await?;
        anyhow::ensure!(
            generation == self.generation.load(Ordering::Relaxed) && self.supports(LAUNCH_OPTIONS),
            "Tower launch options came from a retired connection"
        );
        let inventory = Arc::new(serde_json::from_value::<Inventory>(data)?);
        *cache = Some(CachedInventory {
            generation,
            fetched: tokio::time::Instant::now(),
            inventory: inventory.clone(),
        });
        Ok(inventory)
    }

    pub(crate) async fn open_with_options(
        &self,
        spec: OpenSpec,
        options: Overrides,
    ) -> anyhow::Result<LaunchPlan> {
        self.reserve(&spec, options)
            .await
            .map_err(|e| anyhow::anyhow!("Tower on {}: {e}", self.host))
    }

    async fn reserve(&self, spec: &OpenSpec, options: Overrides) -> Result<LaunchPlan, Failure> {
        self.ready().await.map_err(Failure::unreachable)?;
        let harness = crate::tower::harness(spec.agent)
            .ok_or_else(|| Failure::other(crate::agent::UNKNOWN_AGENT_REFUSAL))?;
        let args = spec
            .worktree
            .as_deref()
            .and_then(|name| spec.agent.worktree_args(Some(name)))
            .unwrap_or_default();
        let mut params = serde_json::json!({
            "harness": harness.id(),
            "cwd": spec.cwd,
            "args": args,
            "resume": spec.resume.as_ref().map(|(id, fork)| serde_json::json!({
                "native_session_id": id,
                "fork": fork,
            })),
            "terminal": {"defer": true},
        });
        let start = Instant::now();
        if harness == tower_agents::Harness::Codex {
            params["mode"] = "app-server".into();
        }
        if let Some(model) = options.model {
            params["model"] = model.into();
        }
        if let Some(effort) = options.effort {
            params["effort"] = effort.into();
        }
        let opened = self.rpc("session.open", params).await?;
        tracing::debug!(
            elapsed_us = start.elapsed().as_micros() as u64,
            "Tower session.open confirmed"
        );
        let id = opened
            .get("id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| Failure::other("session.open returned no session id"))?
            .to_string();
        self.log.info(format!("Tower reserved session {id}"));
        if self.forget_kill(&id) {
            self.dirty.store(true, Ordering::Relaxed);
        }
        Ok(LaunchPlan::AttachRemote {
            argv: self.attach_argv(&id),
            session_name: id,
        })
    }

    pub(super) async fn resume(&self, spec: OpenSpec) -> anyhow::Result<ResumePlan> {
        let failure = match self.reserve(&spec, Overrides::default()).await {
            Ok(plan) => return Ok(ResumePlan::Open(plan)),
            Err(failure) => failure,
        };
        let (Some(id), Some((native, false))) = (failure.existing_id(), &spec.resume) else {
            anyhow::bail!("Tower on {}: {failure}", self.host);
        };
        // The subscription can lag a reservation or a daemon restart. Verify
        // the ID from the refusal on the same host before opening a window.
        let session = format!("Tower on {}: session {id}", self.host);
        let value = self
            .rpc("agent.get", serde_json::json!({"id":id}))
            .await
            .map_err(|error| anyhow::anyhow!("{session} could not be verified: {error}"))?;
        let record: AgentRecord = serde_json::from_value(value)
            .map_err(|error| anyhow::anyhow!("{session} has an unreadable record: {error}"))?;
        anyhow::ensure!(
            record.id == id
                && record.native_session_id.as_ref() == Some(native)
                && crate::tower::harness(spec.agent)
                    .is_some_and(|harness| record.harness == harness.id()),
            "{session} has a different conversation identity"
        );
        let ended = matches!(record.status.as_str(), "exited" | "lost");
        if record.ownership == "registered" {
            if ended {
                anyhow::bail!(
                    "{session} has an ended external registration ({}). Retry after Tower expires it.",
                    record.status
                );
            }
            anyhow::bail!(
                "{session} is registered externally ({}). Continue in its original terminal or close that session before retrying.",
                record.status
            );
        }
        anyhow::ensure!(
            record.ownership == "owned",
            "{session} is not owned by Tower"
        );
        if ended {
            anyhow::ensure!(
                record.caps.resume,
                "{session} is {} and its backend cannot resume it. Inspect it with tower-cli get {id}.",
                record.status
            );
            anyhow::bail!(
                "{session} is now {}. Retry resuming the conversation.",
                record.status
            );
        }
        anyhow::ensure!(
            record.protocol.as_deref() == Some("terminal")
                && record
                    .pool_session
                    .as_deref()
                    .is_some_and(|pool| !pool.is_empty())
                && record.caps.attach,
            "{session} has no attachable Tower terminal"
        );
        anyhow::ensure!(
            spec.agent != crate::agent::AgentKind::Codex
                || record.mode.as_deref() == Some("app-server"),
            "{session} has a different Codex mode. Open its existing terminal to continue."
        );
        anyhow::ensure!(
            !self
                .presumed_dead
                .lock()
                .unwrap()
                .contains_key(&SessionKey::from_launcher_pid(launcher_key(id))),
            "{session} is closing"
        );
        Ok(ResumePlan::Running {
            session_name: id.to_owned(),
            attach: AttachPlan {
                argv: self.attach_argv(id),
            },
        })
    }

    pub(crate) async fn kill(&self, id: &str) -> KillOutcome {
        match self
            .rpc("session.kill", serde_json::json!({"id": id}))
            .await
        {
            Ok(_) => KillOutcome::Signalled,
            Err(failure) if failure.unreachable => KillOutcome::Unreachable,
            Err(failure)
                if failure
                    .data
                    .as_ref()
                    .is_some_and(|data| data.code == "not_found") =>
            {
                KillOutcome::AlreadyGone
            }
            Err(failure) => KillOutcome::Failed(failure.message),
        }
    }

    pub(crate) async fn set_flags(&self, id: &str, flags: SessionFlags) -> bool {
        let pin = crate::tower::PINNED;
        let (add, remove): (&[&str], &[&str]) = if flags.pinned {
            (&[pin], &[])
        } else {
            (&[], &[pin])
        };
        let tagged = self
            .rpc(
                "session.tags.patch",
                serde_json::json!({"id": id, "add": add, "remove": remove}),
            )
            .await
            .inspect_err(|failure| {
                self.log
                    .error(format!("Tower could not tag {id}: {failure}"))
            })
            .is_ok();
        // A pin write carries the follow-up the row already shows, which a
        // Tower that cannot raise attention has raised itself.
        let raised = || {
            self.rows
                .lock()
                .unwrap()
                .get(id)
                .and_then(|row| row.state.flags)
                .is_some_and(|served| served.follow_up)
        };
        let (method, verb) = if flags.follow_up {
            ("session.attention.raise", "raise")
        } else {
            ("session.attention.clear", "clear")
        };
        let attended = (flags.follow_up && !self.supports(ATTENTION_RAISE) && raised())
            || self
                .rpc(method, serde_json::json!({"id": id}))
                .await
                .inspect_err(|failure| {
                    self.log.error(format!(
                        "Tower could not {verb} {id}'s attention: {failure}"
                    ))
                })
                .is_ok();
        tagged && attended
    }

    /// Repeat an unsent request once. After delivery, only idempotent
    /// methods can be retried: session.open reserves a new session.
    async fn rpc(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, Failure> {
        self.rpc_with_generation(method, params)
            .await
            .map(|(_, reply)| reply)
    }

    async fn rpc_with_generation(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<(u64, serde_json::Value), Failure> {
        let idempotent = matches!(
            method,
            "session.launch_options"
                | "agent.get"
                | "session.kill"
                | "session.tags.patch"
                | "session.attention.clear"
                | "session.attention.raise"
        );
        let mut retried = false;
        loop {
            let (generation, connection) = match self.connection().await {
                Ok(connected) => connected,
                Err(failure) if failure.unreachable && !retried => {
                    retried = true;
                    continue;
                }
                Err(failure) => return Err(failure),
            };
            let required = match method {
                "session.launch_options" => Some(LAUNCH_OPTIONS),
                // Check the actual connection on every attempt. An older daemon
                // would otherwise ignore unknown fields after a reconnect.
                "session.open"
                    if params.get("model").is_some() || params.get("effort").is_some() =>
                {
                    Some(LAUNCH_OPTIONS)
                }
                "host.recent_dirs" | "host.record_recent_dir" | "host.forget_recent_dir" => {
                    Some(tower_protocol::HOST_RECENT_DIRS_CAPABILITY)
                }
                "conversation.list" if params.get("mode").is_some_and(|mode| !mode.is_null()) => {
                    Some(tower_protocol::ConversationListParams::MODE_CAPABILITY)
                }
                "checkout.resolve" => Some(tower_protocol::CHECKOUT_RESOLVE_CAPABILITY),
                "session.attention.raise" => Some(ATTENTION_RAISE),
                "vcs.prepare" | "vcs.execute"
                    if params.pointer("/auth/kind").and_then(|v| v.as_str())
                        == Some("ssh_agent") =>
                {
                    Some("vcs.ssh-agent.v1")
                }
                _ => None,
            };
            if let Some(capability) = required
                && !connection
                    .capabilities()
                    .iter()
                    .any(|name| name == capability)
            {
                return Err(Failure {
                    data: Some(tower_protocol::ErrorData {
                        code: "unsupported_capability".into(),
                        details: Default::default(),
                    }),
                    ..Failure::other(format!(
                        "Tower on {} does not support {capability}; upgrade Tower to use {method}",
                        self.host
                    ))
                });
            }
            // Hold the connection through the call: the follower releasing
            // this endpoint (a lagged subscription, say) must not cut off a
            // request already on a healthy socket.
            let started = Instant::now();
            match connection.handle().call(method, &params).await {
                Ok(result) => {
                    if method == "host.metrics" {
                        let mut sample = self.latency.lock().unwrap();
                        if sample.0 != generation {
                            return Err(Failure::unreachable(
                                "Tower metrics came from a retired connection",
                            ));
                        }
                        sample.1 = Some(started.elapsed());
                    }
                    return serde_json::to_value(result)
                        .map(|value| (generation, value))
                        .map_err(|e| {
                            Failure::other(format!("`{method}` answered unreadably: {e}"))
                        });
                }
                Err(error @ (Error::NotSent(_) | Error::Disconnected(_))) => {
                    self.release(generation).await;
                    if !retried && (matches!(error, Error::NotSent(_)) || idempotent) {
                        retried = true;
                        continue;
                    }
                    return Err(Failure::unreachable(format!("`{method}` failed: {error}")));
                }
                Err(error) => return Err(Failure::call(method, error)),
            }
        }
    }

    async fn connection(&self) -> Result<(u64, Arc<Connection>), Failure> {
        let mut slot = self.endpoint.lock().await;
        if self.stopped.load(Ordering::Acquire) {
            return Err(Failure::unreachable("Tower link has stopped"));
        }
        if slot.is_none() {
            *slot = Some(self.open_endpoint().await?);
        }
        let endpoint = slot.as_mut().expect("endpoint just opened");
        if let Some(connection) = &endpoint.connection {
            return Ok((endpoint.generation, connection.clone()));
        }
        match Connection::connect_at(&endpoint.local, Default::default()).await {
            Ok(connection) => {
                *self.capabilities.lock().unwrap() = connection.capabilities().to_vec();
                let connection = Arc::new(connection);
                endpoint.connection = Some(connection.clone());
                Ok((endpoint.generation, connection))
            }
            Err(error) => {
                self.clear_endpoint(&mut slot).await;
                Err(match error {
                    Error::NotSent(_) | Error::Disconnected(_) => {
                        Failure::unreachable(format!("cannot reach Tower's socket: {error}"))
                    }
                    other => Failure::call("hello", other),
                })
            }
        }
    }

    async fn open_endpoint(&self) -> Result<Endpoint, Failure> {
        let remote = self.socket_path().await.map_err(Failure::unreachable)?;
        let (local, forward, owner) = match &self.via {
            Via::Local => (PathBuf::from(&remote), None, None),
            Via::Ssh { target, opts } => {
                let local = state::tower_forward_sock(&self.host.0);
                let owner = forward_owner(&local).lock_owned().await;
                let forward =
                    super::forward_unix_socket(opts, target, &local, &remote, "tower-forward")
                        .await
                        .ok_or_else(|| Failure::unreachable("could not forward Tower's socket"))?;
                // The master binds the local socket shortly after the request.
                for delay in super::connect_retry_delays(FORWARD_ATTEMPTS) {
                    if local.exists() {
                        break;
                    }
                    tokio::time::sleep(delay).await;
                }
                (local, Some(forward), Some(owner))
            }
        };
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        *self.latency.lock().unwrap() = (generation, None);
        Ok(Endpoint {
            connection: None,
            local,
            remote,
            generation,
            _forward: forward,
            _owner: owner,
        })
    }

    async fn release(&self, generation: u64) {
        let mut slot = self.endpoint.lock().await;
        if slot
            .as_ref()
            .is_some_and(|endpoint| endpoint.generation == generation)
        {
            self.clear_endpoint(&mut slot).await;
        }
    }

    // Keep the slot locked through cancellation: every generation forwards
    // onto the same local path, so an old cancel must finish before rebinding.
    async fn clear_endpoint(&self, slot: &mut Option<Endpoint>) {
        *self.latency.lock().unwrap() = (0, None);
        self.socket.lock().unwrap().take();
        self.capabilities.lock().unwrap().clear();
        if let Some(mut endpoint) = slot.take() {
            endpoint.connection.take();
            let cancel = self.cancel(&endpoint);
            if let Some(cancel) = cancel {
                cancel.await;
            }
        }
    }

    /// Cancelling `endpoint`'s forward, when it has one.
    fn cancel(&self, endpoint: &Endpoint) -> Option<impl Future<Output = ()> + use<>> {
        let Via::Ssh { target, opts } = &self.via else {
            return None;
        };
        let (opts, target) = (opts.clone(), target.clone());
        let (local, remote) = (endpoint.local.clone(), endpoint.remote.clone());
        Some(async move {
            super::cancel_unix_forward(&opts, &target, &local, &remote).await;
            let _ = std::fs::remove_file(&local);
        })
    }

    /// The daemon's socket on the host: as it last reported, or as the
    /// login shell's environment places it.
    async fn socket_path(&self) -> Result<String, String> {
        if let Some(socket) = self.socket.lock().unwrap().clone() {
            return Ok(socket);
        }
        let socket = self.probe().await?.socket();
        Ok(self.socket.lock().unwrap().get_or_insert(socket).clone())
    }

    /// The host's `tower-cli`, once its Tower is known to be running.
    fn cli(&self) -> Option<String> {
        self.cli.lock().unwrap().clone()
    }

    /// Settle which Tower the host runs, starting this dashboard's when none
    /// of it is: find a working `tower-cli` (login `PATH`, then
    /// [`DEPLOY_REL`]), uploading this dashboard's build when there is none;
    /// ask it about the daemon; use a daemon that speaks this build's
    /// protocol; upload and start this build's when no daemon runs. Anything
    /// else is left to the user. The terminal pool is the daemon's business:
    /// it starts the one beside its own binary. Returns the CLI to use.
    pub(crate) async fn ready(&self) -> Result<String, String> {
        let _preparing = self.preparing.lock().await;
        if self.stopped.load(Ordering::Acquire) {
            return Err("Tower link has stopped".into());
        }
        if let Some(cli) = self.cli() {
            return Ok(cli);
        }
        self.prepare_host_ssh(false).await?;
        let cli = self.prepare().await?;
        self.log.info(format!("using Tower through {cli}"));
        *self.cli.lock().unwrap() = Some(cli.clone());
        Ok(cli)
    }

    /// Forget the CLI [`Self::ready`] settled, so the next call looks again.
    fn forget(&self) {
        self.cli.lock().unwrap().take();
        self.version.lock().unwrap().take();
    }

    /// A picker opened on a cold host must honor the same socket permissions,
    /// changed options and pending master reset as the first Tower connection.
    async fn prepare_host_ssh(&self, initial_only: bool) -> Result<(), String> {
        if let (Some(setup), Via::Ssh { target, .. }) = (self.ssh_setup.get(), &self.via) {
            let mut setup = setup.lock().await;
            if !initial_only || !setup.prepared {
                let HostSshSetup {
                    options, reconnect, ..
                } = &mut *setup;
                super::prepare_ssh(&self.host, target, options, reconnect, &self.log).await?;
                setup.prepared = true;
            }
        }
        Ok(())
    }

    pub(super) async fn picker_shell_command(&self, line: String) -> anyhow::Result<Command> {
        self.prepare_host_ssh(true)
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(self.shell_command(line))
    }

    async fn prepare(&self) -> Result<String, String> {
        let probe = self.probe().await?;
        let bundles = Bundles::for_platform(&probe.platform);
        let deployed = format!("{}/{DEPLOY_REL}/current/{CLI}", probe.home);
        let (cli, installed) = match &probe.cli {
            Some(cli) => (cli.clone(), false),
            None => {
                self.install(&bundles, &probe.current)
                    .await
                    .map_err(|reason| format!("the host has no working {CLI}, and {reason}"))?;
                (deployed.clone(), true)
            }
        };
        match self.status(&cli).await {
            Ok(info) => compatible(&info).map(|()| cli),
            Err(reason) if probe.daemon => Err(format!(
                "a Tower daemon is running, but `{cli} daemon status` failed \
                 ({reason}); this needs manual care on the host"
            )),
            Err(_) => {
                if !installed {
                    self.install(&bundles, &probe.current)
                        .await
                        .map_err(|reason| {
                            format!("Tower is not running on the host, and {reason}")
                        })?;
                }
                self.launch(&deployed).await?;
                Ok(deployed)
            }
        }
    }

    /// What the host has: its platform, the deployed build, a working CLI,
    /// and whether a Tower daemon runs under this account.
    async fn probe(&self) -> Result<Probe, String> {
        let (status, stdout, stderr) = self.shell(login_shell_safe(&probe_script()), None).await?;
        if !status.success() {
            return Err(format!("probing the host failed: {}", stderr.trim()));
        }
        let probe = Probe::parse(&stdout)
            .ok_or_else(|| "probing the host printed no report".to_string())?;
        self.socket.lock().unwrap().get_or_insert(probe.socket());
        Ok(probe)
    }

    /// The daemon's report, through `cli`, without starting it.
    async fn status(&self, cli: &str) -> Result<tower_protocol::DaemonInfo, String> {
        let mut command = self.shell_command(remote_command(
            Some(cli),
            &cli_args(&["--json", "daemon", "status"]),
        ));
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("could not run {}: {error}", self.runner()))?;
        let (status, stdout, stderr) =
            tokio::time::timeout(RPC_TIMEOUT, capped_output(child, REMOTE_OUTPUT_CAP))
                .await
                .map_err(|_| format!("`{CLI} daemon status` timed out"))?
                .map_err(|error| format!("{} failed: {error}", self.runner()))?;
        if !status.success() {
            let message = host_text_safe(stderr.trim());
            return Err(if message.is_empty() {
                format!("rc={:?}", status.code())
            } else {
                message
            });
        }
        let info: tower_protocol::DaemonInfo = json_in(&stdout)
            .and_then(|value| serde_json::from_value(value).ok())
            .ok_or_else(|| format!("`{CLI} daemon status` printed no report"))?;
        if let Some(socket) = &info.socket {
            *self.socket.lock().unwrap() = Some(socket.clone());
        }
        *self.version.lock().unwrap() = Some(info.version.clone());
        Ok(info)
    }

    /// Start the deployed daemon, detached, from the login shell so its
    /// sessions get that environment, and wait until it answers.
    async fn launch(&self, cli: &str) -> Result<(), String> {
        self.log.info("starting Tower on the host");
        let line = format!(
            "{} {}",
            login_shell_safe(&launch_script()),
            login_shell_quote_arg(LAUNCH_COMMAND)
        );
        let (status, _, stderr) = self.shell(line, None).await?;
        if !status.success() {
            return Err(format!(
                "starting Tower failed: {}",
                host_text_safe(stderr.trim())
            ));
        }
        let deadline = Instant::now() + LAUNCH_TIMEOUT;
        loop {
            let last = match self.status(cli).await {
                Ok(info) => return compatible(&info),
                Err(reason) => reason,
            };
            if Instant::now() >= deadline {
                return Err(format!(
                    "Tower did not come up within {}s: {last}",
                    LAUNCH_TIMEOUT.as_secs()
                ));
            }
            tokio::time::sleep(LAUNCH_POLL).await;
        }
    }

    /// Make the deployed build this dashboard's, uploading it unless
    /// `current` already names it.
    async fn install(&self, bundles: &Bundles, current: &str) -> Result<(), String> {
        if bundles.0.is_empty() {
            return Err("this dashboard carries no Tower for the host".into());
        }
        if bundles.0.iter().any(|(_, digest, _)| digest == current) {
            return Ok(());
        }
        let key: String = bundles
            .0
            .iter()
            .map(|(_, digest, _)| digest.as_str())
            .collect();
        if let Some((refused, at)) = &*self.refused.lock().unwrap()
            && *refused == key
            && at.elapsed() < DEPLOY_COOLDOWN
        {
            return Err("the last deploy of its Tower failed; retrying later".into());
        }
        let mut reasons = Vec::new();
        for (target, digest, bundle) in &bundles.0 {
            self.log
                .info(format!("deploying Tower {digest} for {target}"));
            match self.upload(digest, bundle).await {
                Ok(()) => {
                    self.log.info(format!("deployed Tower {digest} ({target})"));
                    return Ok(());
                }
                Err(reason) => reasons.push(format!("{target}: {reason}")),
            }
        }
        *self.refused.lock().unwrap() = Some((key, Instant::now()));
        Err(format!(
            "deploying its Tower failed: {}",
            reasons.join("; ")
        ))
    }

    async fn upload(
        &self,
        digest: &str,
        bundle: &'static crate::server_payload::TowerPayload,
    ) -> Result<(), String> {
        let binaries = tokio::task::spawn_blocking(move || bundle.decompress())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        for (i, (binary, bytes)) in binaries.into_iter().enumerate() {
            let (status, _, stderr) = self
                .shell(
                    login_shell_safe(&stage_script(digest, binary, i == 0)),
                    Some(bytes),
                )
                .await?;
            if !status.success() {
                return Err(format!("sending {binary}: {}", stderr.trim()));
            }
        }
        let (status, _, stderr) = self
            .shell(login_shell_safe(&publish_script(digest)), None)
            .await?;
        if !status.success() {
            return Err(format!("the host cannot run it: {}", stderr.trim()));
        }
        Ok(())
    }

    /// Hand `line` to the host's shell, feeding it `stdin`.
    async fn shell(
        &self,
        line: String,
        stdin: Option<Vec<u8>>,
    ) -> Result<(std::process::ExitStatus, String, String), String> {
        let mut child = self
            .shell_command(line)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("could not run {}: {error}", self.runner()))?;
        // Written from a task while the output drains: one task doing both
        // deadlocks once a pipe fills.
        let writer = match (child.stdin.take(), stdin) {
            (Some(mut pipe), Some(bytes)) => Some(tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                pipe.write_all(&bytes).await?;
                pipe.shutdown().await
            })),
            _ => None,
        };
        let output = tokio::time::timeout(DEPLOY_TIMEOUT, capped_output(child, REMOTE_OUTPUT_CAP))
            .await
            .map_err(|_| format!("timed out after {}s", DEPLOY_TIMEOUT.as_secs()))?
            .map_err(|error| format!("{} failed: {error}", self.runner()))?;
        if let Some(writer) = writer
            && output.0.success()
            && !matches!(writer.await, Ok(Ok(())))
        {
            return Err("the upload was cut short".into());
        }
        Ok(output)
    }

    /// A command handing `line` to the host's shell.
    fn shell_command(&self, line: String) -> Command {
        let mut command = match &self.via {
            Via::Ssh { target, opts } => {
                let mut command = Command::new("ssh");
                command.args(opts).arg("-T").arg(target).arg(line);
                command
            }
            Via::Local => {
                let mut command = Command::new("/bin/sh");
                command.arg("-c").arg(line);
                command
            }
        };
        #[cfg(test)]
        if let Some(socket) = self.probe_socket.get() {
            command.env("TOWER_SOCKET", socket);
        }
        command.kill_on_drop(true);
        command
    }

    /// What runs the host's commands, for error messages.
    fn runner(&self) -> &'static str {
        match self.via {
            Via::Ssh { .. } => "ssh",
            Via::Local => "the shell",
        }
    }

    /// Fold one event into the rows.
    fn apply(&self, event: Event, since: &mut HashMap<String, u64>) {
        let mut rows = self.rows.lock().unwrap();
        match event {
            Event::Snapshot(records) => {
                rows.clear();
                for record in records {
                    if let Some(row) = self.row(record, since, None) {
                        rows.insert(row.0, row.1);
                    }
                }
                self.presumed_dead.lock().unwrap().retain(|key, _| {
                    !is_tower_key(key) || rows.values().any(|row| row.state.key() == *key)
                });
                // A full refresh on a live stream isn't a reconnect.
                if !self.reported() {
                    self.snapshot_epoch.fetch_add(1, Ordering::Relaxed);
                    self.mirrored.store(true, Ordering::Release);
                }
            }
            Event::Removed(id) => {
                rows.remove(&id);
                since.remove(&id);
                self.forget_kill(&id);
            }
            Event::Record(record) => {
                let id = record.id.clone();
                let previous = rows.get(&id);
                if previous.is_some_and(|old| record.revision < old.revision) {
                    return;
                }
                if let Some((id, mut row)) =
                    self.row(*record, since, previous.map(|row| row.lifetime))
                {
                    if let Some(old) = previous
                        && old.attach_count == row.attach_count
                    {
                        row.state.attached = old.state.attached;
                    }
                    rows.insert(id, row);
                } else {
                    rows.remove(&id);
                    self.forget_kill(&id);
                }
            }
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn forget_kill(&self, id: &str) -> bool {
        self.presumed_dead
            .lock()
            .unwrap()
            .remove(&SessionKey::from_launcher_pid(launcher_key(id)))
            .is_some()
    }

    /// The row for a record, or `None` for one the dashboard does not list:
    /// an ended session, or one Tower observes but does not run.
    fn row(
        &self,
        record: AgentRecord,
        since: &mut HashMap<String, u64>,
        lifetime: Option<u64>,
    ) -> Option<(String, TowerRow)> {
        if record.ownership != "owned" || matches!(record.status.as_str(), "exited" | "lost") {
            since.remove(&record.id);
            return None;
        }
        let (id, attach_count, revision) =
            (record.id.clone(), record.attach_count, record.revision);
        let reservation = super::Reservation::Tower {
            generation: record.generation,
            registered_at: record.registered_at,
        };
        // The record's paths are already relative to the host's home.
        let mut row = crate::tower::row(record, "", since);
        row.launcher_pid = launcher_key(&id);
        row.pool_session = Some(id.clone());
        row.attached = Some(attach_count > 0);
        row.host = self.host.clone();
        Some((
            id,
            TowerRow {
                state: row,
                reservation,
                attach_count,
                revision,
                lifetime: lifetime
                    .unwrap_or_else(|| self.next_row_lifetime.fetch_add(1, Ordering::Relaxed)),
            },
        ))
    }

    fn lost(&self) {
        // Keep the display rows. Only a new snapshot can establish presence
        // or absence after losing the subscription.
        let _rows = self.rows.lock().unwrap();
        if self.mirrored.swap(false, Ordering::Release) {
            self.dirty.store(true, Ordering::Relaxed);
        }
    }
}

/// Whether `key` names a Tower session; see [`launcher_key`].
pub(crate) fn is_tower_key(key: &SessionKey) -> bool {
    key.as_str()
        .parse::<u32>()
        .is_ok_and(|pid| pid >= 0x8000_0000)
}

/// A stand-in launcher pid for a Tower session, which the dashboard keys
/// rows by. The high bit keeps it clear of every real pid, so it cannot
/// collide with a `miao-server` row on the same host.
fn launcher_key(id: &str) -> u32 {
    // FNV-1a: stable across builds, unlike the standard library's hasher.
    let hash = id.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    0x8000_0000 | hash
}

/// The CLI's arguments. With the flag unset the dashboard only follows
/// sessions Tower already runs, so it must never start a daemon.
/// The CLI never starts a daemon: [`TowerLink::ready`] decides whether one
/// may be started, and which build.
fn cli_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    std::iter::once("--no-start")
        .chain(args.iter().copied())
        .collect()
}

/// The remote command running `cli args` in the account's login shell, where
/// a user's `PATH` and environment are complete. Before [`TowerLink::ready`]
/// settles a CLI, as when Tower is not enabled for the host, the deployed
/// build wins over one on `PATH`.
fn remote_command(cli: Option<&str>, args: &[&str]) -> String {
    let program = cli.map_or_else(|| "\"$CM_TOWER_CLI\"".to_string(), login_shell_quote_arg);
    let command = std::iter::once(format!("exec {program}"))
        .chain(args.iter().map(|arg| login_shell_quote_arg(arg)))
        .collect::<Vec<_>>()
        .join(" ");
    let script = match cli {
        Some(_) => "exec \"${SHELL:-/bin/sh}\" -l -c \"$0\"".to_string(),
        None => format!(
            "c=\"$HOME/{DEPLOY_REL}/current/{CLI}\"; [ -x \"$c\" ] || c={CLI}; \
             export CM_TOWER_CLI=\"$c\"; exec \"${{SHELL:-/bin/sh}}\" -l -c \"$0\""
        ),
    };
    format!(
        "{} {}",
        login_shell_safe(&script),
        login_shell_quote_arg(&command)
    )
}

// =============================================================================
// Deploying the Tower this dashboard carries
// =============================================================================

/// Where deployed Tower builds live on a host, relative to `$HOME`: one
/// directory per build, named by its digest, and `current` linking to the one
/// in use. A build is never replaced in place, so a daemon already running
/// from an older one keeps its files.
const DEPLOY_REL: &str = ".cache/captain-miao/tower";

const DEPLOY_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a failed deploy of one build is not retried.
const DEPLOY_COOLDOWN: Duration = Duration::from_secs(300);

/// How long a Tower this dashboard started has to answer.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(15);
const LAUNCH_POLL: Duration = Duration::from_millis(250);

/// What a host reports, one `key=value` line each: its platform, `$HOME`,
/// the build `current` names, the first `tower-cli` that runs (login `PATH`,
/// then the deployed one), whether this account runs a Tower daemon, and the
/// login shell's `TOWER_SOCKET` and `XDG_STATE_HOME`, which place the
/// daemon's socket. A `PATH` entry may be a wrapper around a build that is gone, so a
/// CLI counts only when `--version` succeeds. The process pattern brackets a
/// letter so it never matches this script's own command line.
fn probe_script() -> String {
    format!(
        "echo platform=$(uname -sm); echo home=$HOME; \
         echo current=$(readlink \"$HOME/{DEPLOY_REL}/current\" 2>/dev/null); \
         cli=; for c in \"$(\"${{SHELL:-/bin/sh}}\" -l -c \"command -v {CLI}\" </dev/null 2>/dev/null | tail -n 1)\" \
           \"$HOME/{DEPLOY_REL}/current/{CLI}\"; do \
           case \"$c\" in /*) ;; *) continue;; esac; \
           if [ -x \"$c\" ] && \"$c\" --version </dev/null >/dev/null 2>&1; then cli=$c; break; fi; \
         done; echo cli=$cli; \
         u=$(id -u); \
         pgrep -u \"$u\" -f \"^[^ ]*[t]ower( |$)\" >/dev/null 2>&1 && echo daemon=1; \
         \"${{SHELL:-/bin/sh}}\" -l -c env </dev/null 2>/dev/null \
           | sed -n -e \"s/^TOWER_SOCKET=/tower_socket=/p\" -e \"s/^XDG_STATE_HOME=/state_home=/p\"; \
         true"
    )
}

/// What [`probe_script`] reported.
#[derive(Debug, Default, PartialEq)]
struct Probe {
    platform: String,
    home: String,
    current: String,
    cli: Option<String>,
    daemon: bool,
    tower_socket: Option<String>,
    state_home: Option<String>,
}

impl Probe {
    /// The report in `output`, skipping anything a login script printed.
    fn parse(output: &str) -> Option<Self> {
        let mut probe = Self::default();
        let mut seen = false;
        for line in output.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().to_string();
            match key {
                "platform" => {
                    seen = true;
                    probe.platform = value;
                }
                "home" => probe.home = value,
                "current" => probe.current = value,
                "cli" => probe.cli = Some(value).filter(|cli| !cli.is_empty()),
                "daemon" => probe.daemon = value == "1",
                "tower_socket" => probe.tower_socket = Some(value),
                "state_home" => probe.state_home = Some(value),
                _ => {}
            }
        }
        (seen && !probe.home.is_empty()).then_some(probe)
    }

    /// Where Tower puts its daemon's socket in that environment, as
    /// `tower_pal::Paths::discover` does: `TOWER_SOCKET`, else under the
    /// state directory. A relative value is ignored, as Tower ignores it.
    /// Retain this fallback until all hosts report the socket in daemon status.
    fn socket(&self) -> String {
        let absolute = |value: &Option<String>| value.clone().filter(|v| v.starts_with('/'));
        absolute(&self.tower_socket).unwrap_or_else(|| {
            let state =
                absolute(&self.state_home).unwrap_or_else(|| format!("{}/.local/state", self.home));
            format!("{state}/tower/run/towerd.sock")
        })
    }
}

/// The Tower builds this dashboard carries for a platform, best first.
struct Bundles(
    Vec<(
        &'static str,
        String,
        &'static crate::server_payload::TowerPayload,
    )>,
);

impl Bundles {
    fn for_platform(platform: &str) -> Self {
        Self(
            crate::server_payload::target_candidates(platform)
                .iter()
                .filter_map(|target| {
                    crate::server_payload::tower_bundle(target)
                        .map(|(digest, bundle)| (*target, digest, bundle))
                })
                .collect(),
        )
    }
}

/// Whether a running daemon is one this dashboard can drive: it speaks this
/// build's protocol major.
fn compatible(info: &tower_protocol::DaemonInfo) -> Result<(), String> {
    let theirs = info.protocol_version.major;
    let ours = tower_protocol::PROTOCOL_VERSION.major;
    if theirs != ours {
        return Err(format!(
            "the host's Tower {} speaks protocol {theirs}, not {ours}; \
             this needs manual care on the host",
            info.version
        ));
    }
    Ok(())
}

/// The deployed build's daemon, detaching itself. It starts the terminal
/// pool beside its own binary when a session first needs one. Runs in the
/// login shell with `CM_TOWER_DIR` naming the build.
const LAUNCH_COMMAND: &str = "exec \"$CM_TOWER_DIR/tower\" run --detach";

/// Run [`LAUNCH_COMMAND`], passed as `$0`, in the account's login shell.
fn launch_script() -> String {
    format!(
        "set -e; export CM_TOWER_DIR=\"$HOME/{DEPLOY_REL}/current\"; \
         exec \"${{SHELL:-/bin/sh}}\" -l -c \"$0\" </dev/null"
    )
}

/// Stream one binary into the build's staging directory. The first binary
/// clears whatever an interrupted attempt left there.
fn stage_script(digest: &str, binary: &str, first: bool) -> String {
    let clear = if first { "rm -rf \"$d\"; " } else { "" };
    format!(
        "set -e; d=\"$HOME/{DEPLOY_REL}/{digest}.incoming\"; {clear}mkdir -p \"$d\"; \
         cat > \"$d/{binary}\"; chmod 0755 \"$d/{binary}\""
    )
}

/// Check the host can run the staged build, publish it, point `current` at
/// it, and remove builds no process runs from.
fn publish_script(digest: &str) -> String {
    format!(
        "set -e; r=\"$HOME/{DEPLOY_REL}\"; d=\"$r/{digest}\"; \
         \"$d.incoming/{CLI}\" --version; \
         rm -rf \"$d\"; mv \"$d.incoming\" \"$d\"; ln -sfn {digest} \"$r/current\"; \
         for o in \"$r\"/*; do \
           case \"$o\" in \"$d\"|\"$r/current\") continue;; esac; \
           if ls -l /proc/[0-9]*/exe 2>/dev/null | grep -qF \"$o/\"; then continue; fi; \
           rm -rf \"$o\"; \
         done"
    )
}

/// The JSON value in `output`, skipping anything a login script printed
/// before it.
fn json_in(output: &str) -> Option<serde_json::Value> {
    let start = output.find(['{', '['])?;
    serde_json::Deserializer::from_str(&output[start..])
        .into_iter()
        .next()?
        .ok()
}

enum Event {
    Snapshot(Vec<AgentRecord>),
    Record(Box<AgentRecord>),
    Removed(String),
}

/// One event notification, as JSON, or `None` for one that is not a
/// session event.
fn event(line: &[u8]) -> Option<Event> {
    #[derive(serde::Deserialize)]
    struct Line {
        method: String,
        params: serde_json::Value,
    }
    let Line { method, params } = serde_json::from_slice(line).ok()?;
    if method == "snapshot" {
        #[derive(serde::Deserialize)]
        struct Snapshot {
            agents: Vec<AgentRecord>,
        }
        return Some(Event::Snapshot(
            serde_json::from_value::<Snapshot>(params).ok()?.agents,
        ));
    }
    #[derive(serde::Deserialize)]
    struct Params {
        id: String,
        #[serde(default)]
        record: Option<AgentRecord>,
    }
    let Params { id, record } = serde_json::from_value(params).ok()?;
    match record {
        _ if method == "agent.removed" => Some(Event::Removed(id)),
        Some(record) => Some(Event::Record(Box::new(record))),
        None => None,
    }
}

/// Follow the host's session records for as long as the link lives,
/// re-subscribing after each loss.
async fn follow(link: std::sync::Weak<TowerLink>) {
    let mut backoff = RETRY_INITIAL;
    loop {
        let Some(this) = link.upgrade() else { return };
        let started = Instant::now();
        // With the flag unset, a host without Tower or without a running
        // daemon is the normal case, not worth a line in the log.
        let enabled = this.enabled;
        if enabled {
            this.log.info("following Tower sessions on its socket");
        }
        let previous_epoch = this.snapshot_epoch.load(Ordering::Relaxed);
        let outcome = match enabled {
            true => match this.ready().await {
                Ok(_) => follow_once(&this).await,
                Err(reason) => Err(reason),
            },
            false => follow_once(&this).await,
        };
        // The daemon may be gone with the stream; look again before reuse.
        this.forget();
        let was_up = this.snapshot_epoch.load(Ordering::Relaxed) != previous_epoch;
        if enabled || was_up {
            match outcome {
                Ok(()) => this.log.error("the Tower event stream ended"),
                Err(reason) => this.log.error(format!("Tower: {reason}")),
            }
        }
        // The dormant interval is for hosts without Tower. A reported
        // session can still have a command waiting after several failed dials.
        let retry = enabled || was_up || !this.rows.lock().unwrap().is_empty();
        drop(this);
        if started.elapsed() >= HEALTHY {
            backoff = RETRY_INITIAL;
        }
        let wait = if retry { backoff } else { RETRY_DORMANT };
        tokio::time::sleep(wait).await;
        backoff = (backoff * 2).min(RETRY_MAX);
    }
}

/// Drive the dashboard's connection state from Tower's actual subscription.
async fn follow_host(link: Arc<TowerLink>, shared: super::ConnectionShared) {
    use super::{ConnState, forwards, recovery};

    let _forwards = forwards::Lifetime(shared.forwards.clone());
    let mut recovery_events = recovery::subscribe(true);
    let mut backoff = RETRY_INITIAL;
    let mut was_connected = false;
    let store = |state| {
        *shared.conn.lock().unwrap() = state;
        shared.dirty.store(true, Ordering::Relaxed);
    };
    loop {
        if matches!(*shared.conn.lock().unwrap(), ConnState::Disconnected) {
            store(ConnState::Connecting);
        }
        let mut connected_at = None;
        let mut forward_setup = tokio::task::JoinSet::new();
        let mut wake_retry = false;
        let result = async {
            link.ready().await?;
            let (generation, connection) =
                link.connection().await.map_err(|failure| failure.message)?;
            let serving = follow_events(&link, &connection, || {
                if was_connected {
                    shared.reconnect_epoch.fetch_add(1, Ordering::Relaxed);
                }
                was_connected = true;
                connected_at = Some(Instant::now());
                shared.recovery_active.store(false, Ordering::Relaxed);
                shared.log.info("connected to Tower");
                store(ConnState::Connected);
                if let Some(manager) = shared.forwards.clone() {
                    forward_setup.spawn(async move { manager.connected().await });
                }
            });
            let outcome = recovery::watch_connection(
                serving,
                &mut recovery_events,
                &shared.recovery_active,
                || async {
                    let handle = connection.handle();
                    matches!(
                        tokio::time::timeout(
                            recovery::PROBE_TIMEOUT,
                            handle.call("daemon.info", &serde_json::json!({}))
                        )
                        .await,
                        Ok(Ok(_))
                    )
                },
            )
            .await;
            link.lost();
            drop(connection);
            link.release(generation).await;
            match outcome {
                recovery::Outcome::Finished(result) => result,
                recovery::Outcome::EndedDuringProbe(result) => {
                    wake_retry = true;
                    result
                }
                recovery::Outcome::Stalled => {
                    wake_retry = true;
                    Err("wake/network check failed".into())
                }
            }
        }
        .await;
        link.forget();
        *shared.latency.lock().unwrap() = None;
        shared.vitals.invalidate();
        let reason = result
            .err()
            .unwrap_or_else(|| "the event stream ended".into());
        shared.log.error(format!("Tower: {reason}"));
        store(if connected_at.is_some() {
            ConnState::Disconnected
        } else {
            ConnState::Failed(format!("Tower: {reason}"))
        });
        forward_setup.shutdown().await;
        if let Some(manager) = &shared.forwards {
            manager.disconnected().await;
        }
        if connected_at.is_some_and(|start| start.elapsed() >= HEALTHY) {
            backoff = RETRY_INITIAL;
        }
        if wake_retry || recovery::retry_delay(backoff, &mut recovery_events).await {
            shared.recovery_active.store(true, Ordering::Relaxed);
            backoff = RETRY_INITIAL;
        } else {
            backoff = (backoff * 2).min(RETRY_MAX);
        }
    }
}

/// Subscribe to the host's session records and fold them into the rows
/// until the connection fails.
async fn follow_once(link: &TowerLink) -> Result<(), String> {
    let (generation, connection) = link.connection().await.map_err(|failure| failure.message)?;
    let result = follow_events(link, &connection, || {}).await;
    link.lost();
    drop(connection);
    link.release(generation).await;
    result
}

async fn follow_events(
    link: &TowerLink,
    connection: &Connection,
    connected: impl FnOnce(),
) -> Result<(), String> {
    let (subscribed, mut events) = connection
        .subscribe(&tower_protocol::SubscribeParams {
            topics: vec!["agents".into()],
            approval_id: None,
        })
        .await
        .map_err(|error| format!("subscribing failed: {error}"))?;
    let mut since = HashMap::new();
    link.apply(Event::Snapshot(subscribed.agents), &mut since);
    connected();
    loop {
        let notification = events
            .next()
            .await
            .map_err(|error| format!("the event stream failed: {error}"))?;
        let line = serde_json::to_vec(&notification).map_err(|e| e.to_string())?;
        if let Some(event) = event(&line) {
            link.apply(event, &mut since);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, status: &str, ownership: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "display_name": null, "node": "local", "harness": "claude",
            "mode": null, "ownership": ownership, "trust": "strong",
            "native_session_id": "c-1", "pid": 7, "pid_start_time": 1,
            "cwd": "~/work", "status": status, "status_detail": {"last_prompt": "hi"},
            "caps": {"attach": true, "kill": true, "message": "none",
                     "message_reason": null, "wake_when_idle": false,
                     "reply_path": false, "steer": false},
            "pool_session": "p", "attach_count": 1, "sources": [],
            "registered_at": 1, "updated_at": 2000, "last_seen": 1,
            "revision": 1, "tags": [], "needs_attention": true, "sync_state": "synced",
        })
    }

    fn line(method: &str, params: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"method": method, "params": params})).unwrap()
    }

    /// A stand-in Tower daemon on a private socket. It answers `hello`,
    /// `subscribe` (with `snapshot`, then pushes `pushed`), `session.open`
    /// (`ag-new`) and acknowledges other calls, except: `session.kill`
    /// refuses with `not_found`, and the first call named in `hangup` on a
    /// connection that has already answered a call closes that connection
    /// unanswered. Every method it receives is recorded.
    struct MockTower {
        socket: std::path::PathBuf,
        calls: Arc<Mutex<Vec<serde_json::Value>>>,
        replies: Arc<Mutex<HashMap<&'static str, serde_json::Value>>>,
        delayed_open: Arc<Mutex<Option<DelayedOpen>>>,
        snapshots: Arc<tokio::sync::Semaphore>,
        _dir: tempfile::TempDir,
    }

    struct DelayedOpen {
        event: serde_json::Value,
        release: tokio::sync::oneshot::Receiver<()>,
    }

    impl MockTower {
        fn start(
            snapshot: Vec<serde_json::Value>,
            pushed: Vec<serde_json::Value>,
            hangup: &'static [&'static str],
        ) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("towerd.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let calls = Arc::new(Mutex::new(Vec::new()));
            let replies = Arc::new(Mutex::new(HashMap::new()));
            let responses = replies.clone();
            let delayed_open = Arc::new(Mutex::new(None::<DelayedOpen>));
            let snapshots = Arc::new(tokio::sync::Semaphore::new(1));
            let delay = delayed_open.clone();
            let permits = snapshots.clone();
            let recorded = calls.clone();
            let hung = Arc::new(Mutex::new(std::collections::HashSet::new()));
            tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (snapshot, pushed) = (snapshot.clone(), pushed.clone());
                    let (delay, permits) = (delay.clone(), permits.clone());
                    let (recorded, hung) = (recorded.clone(), hung.clone());
                    let responses = responses.clone();
                    tokio::spawn(async move {
                        let mut reader = tokio::io::BufReader::new(stream);
                        let mut answered = 0;
                        while let Ok(Some(frame)) =
                            tower_protocol::framing::read_frame(&mut reader).await
                        {
                            let request: serde_json::Value =
                                serde_json::from_slice(&frame).unwrap();
                            let method = request["method"].as_str().unwrap().to_string();
                            recorded.lock().unwrap().push(request.clone());
                            if answered > 0
                                && hangup.contains(&method.as_str())
                                && hung.lock().unwrap().insert(method.clone())
                            {
                                return;
                            }
                            let _snapshot = if method == "subscribe" {
                                Some(permits.acquire().await.unwrap())
                            } else {
                                None
                            };
                            if method == "session.open" {
                                let held = delay.lock().unwrap().take();
                                if let Some(DelayedOpen { event, release }) = held {
                                    tower_protocol::framing::write_frame(reader.get_mut(), &event)
                                        .await
                                        .unwrap();
                                    release.await.unwrap();
                                }
                            }
                            let body = match method.as_str() {
                                "hello" => serde_json::json!({"result": {
                                    "protocol_version": tower_protocol::PROTOCOL_VERSION,
                                    "capabilities": [],
                                }}),
                                "subscribe" => serde_json::json!({"result": {
                                    "subscription_id": "s", "cursor": 1, "agents": snapshot,
                                }}),
                                "session.open" => serde_json::json!({"result": {
                                    "id": "ag-new", "mode": null,
                                }}),
                                "session.kill" => serde_json::json!({"error": {
                                    "code": -32000, "message": "Session not found",
                                    "data": {"code": "not_found"},
                                }}),
                                _ => serde_json::json!({"result": {}}),
                            };
                            let mut reply = responses
                                .lock()
                                .unwrap()
                                .get(method.as_str())
                                .cloned()
                                .unwrap_or(body);
                            reply["jsonrpc"] = "2.0".into();
                            reply["id"] = request["id"].clone();
                            let write = reader.get_mut();
                            tower_protocol::framing::write_frame(write, &reply)
                                .await
                                .unwrap();
                            if method == "fixture.close_after_reply" {
                                return;
                            }
                            answered += 1;
                            if method == "subscribe" {
                                for event in &pushed {
                                    tower_protocol::framing::write_frame(write, event)
                                        .await
                                        .unwrap();
                                }
                            }
                        }
                    });
                }
            });
            Self {
                socket,
                calls,
                replies,
                delayed_open,
                snapshots,
                _dir: dir,
            }
        }

        /// A local link that reaches this daemon, its Tower already settled.
        fn link(&self) -> Arc<TowerLink> {
            let link = TowerLink::with(
                HostId("desk".into()),
                Via::Local,
                false,
                false,
                Arc::default(),
                Arc::default(),
            );
            link.probe_socket.set(self.socket.clone()).unwrap();
            *link.socket.lock().unwrap() = Some(self.socket.to_string_lossy().into_owned());
            *link.cli.lock().unwrap() = Some("tower-cli".into());
            link
        }

        fn calls(&self, method: &str) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request["method"] == method)
                .count()
        }
    }

    /// Wait, within a watchdog well past any real delay, for `done`.
    async fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(40);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn ssh_tower_vitals_and_reviewed_git_share_only_the_tower_socket() {
        use super::super::{Backend, RemoteBackend, Transport, VitalsView, vcs::Prepared};
        use serde_json::json;
        let tower = MockTower::start(vec![], vec![], &[]);
        let checkout = json!({"id":"checkout_1","path":"~/proj","system":"git","branch":"main","head":"ab12",
            "dirty":true,"conflicts":false,"locked":false,"prunable":false,"available":true,
            "tracking_ref":"origin/main","ahead":2,"behind":0,"observed_at":1,"revision":1});
        let plan = json!({"plan_id":"reviewed-id","checkout_id":"checkout_1","operation":"push","state":"prepared",
            "review":{"remote":"example:repo","branch":"refs/heads/main","target":"ab12","commit_count":3,
                "commits":[{"oid":"ab12","time":"2026-12-03T10:04:05+08:00","author":"A","subject":"Newest"}]}});
        let mut done = plan.clone();
        done["state"] = json!("completed");
        tower.replies.lock().unwrap().extend([
            ("hello", json!({"result":{"protocol_version":tower_protocol::PROTOCOL_VERSION,
                "capabilities":[tower_protocol::CHECKOUT_RESOLVE_CAPABILITY]}})),
            ("checkout.resolve", json!({"result":checkout})),
            ("vcs.prepare", json!({"result":plan})), ("vcs.execute",json!({"result":done})),
            ("host.metrics",json!({"result":{"sampled_at":1,"cpu_percent":3.5,
                "memory":{"used_bytes":3,"total_bytes":4},"disk":{"used_bytes":20,"available_bytes":80}}})),
        ]);
        let (mut remote, _, mut legacy) = RemoteBackend::build(
            &Transport::Ssh {
                target: "fixture.invalid".into(),
                local_sock: PathBuf::new(),
                options: vec!["-F".into(), "/dev/null".into(), "-oForwardAgent=no".into()],
                forwards: vec![],
                clipboard: false,
                tower: true,
            },
            HostId("fixture".into()),
        );
        let mut link = tower.link();
        Arc::get_mut(&mut link).unwrap().enabled = true;
        Arc::get_mut(&mut remote).unwrap().tower = Some(link);
        let timeout = Duration::from_secs(3);
        let cwd = "~/proj/subdir".to_string();
        let snap = remote
            .vcs_status_within(timeout, cwd.clone(), true)
            .await
            .unwrap();
        assert!(snap.dirty);
        assert_eq!(snap.ahead, 2);
        assert_eq!(snap.upstream.as_deref(), Some("origin/main"));
        let Prepared::Tower(p) = remote.prepare_push_within(timeout, cwd).await.unwrap() else {
            panic!("legacy plan")
        };
        assert_eq!(p.target, "ab12");
        let outgoing = p.outgoing.as_ref().unwrap();
        assert_eq!(outgoing.total, 3);
        assert_eq!(
            outgoing.commits,
            [cm_core::vcs::VcsCommit {
                time: "2026-12-03 10:04:05 +0800".into(),
                author: "A".into(),
                subject: "Newest".into(),
            }]
        );
        assert_eq!(tower.calls("vcs.execute"), 0);
        assert_eq!(
            remote.execute_tower_vcs(timeout, p).await.unwrap(),
            "Git push completed"
        );
        let execute = tower
            .calls
            .lock()
            .unwrap()
            .iter()
            .find(|c| c["method"] == "vcs.execute")
            .unwrap()
            .clone();
        assert_eq!(
            execute["params"],
            json!({"plan_id":"reviewed-id","auth":{"kind":"host"}})
        );
        *remote.conn.lock().unwrap() = super::super::ConnState::Connected;
        let backend = Backend::Remote(remote);
        backend.poll_vitals_paced(Duration::ZERO, timeout);
        until("Tower host metrics", || {
            matches!(backend.vitals(), Some(VitalsView::Reading(_)))
        })
        .await;
        let Some(VitalsView::Reading(v)) = backend.vitals() else {
            unreachable!()
        };
        assert_eq!(v.cpu_percent, Some(3.5));
        assert_eq!(v.mem_percent(), Some(75.0));
        assert_eq!(v.disk_percent(), Some(20.0));
        assert!(backend.latency().is_some());
        let Backend::Remote(b) = &backend else {
            unreachable!()
        };
        let link = b.ssh_tower().unwrap();
        link.release(link.generation.load(Ordering::Relaxed)).await;
        assert!(backend.latency().is_none());
        assert!(legacy.try_recv().is_err());
    }

    #[tokio::test]
    async fn tower_upstream_checks_run_at_most_once_a_minute_per_checkout() {
        use super::super::{RemoteBackend, Transport};
        use cm_core::vcs::RemoteCheck;
        use serde_json::json;
        let tower = MockTower::start(vec![], vec![], &[]);
        let checkout = |head: &str| {
            json!({"result":{"id":"checkout_1","path":"~/proj","system":"git","branch":"main",
                "head":head,"dirty":false,"conflicts":false,"locked":false,"prunable":false,
                "available":true,"tracking_ref":"origin/main","ahead":0,"behind":0,
                "observed_at":1,"revision":1}})
        };
        tower.replies.lock().unwrap().extend([
            (
                "hello",
                json!({"result":{"protocol_version":tower_protocol::PROTOCOL_VERSION,
                "capabilities":[tower_protocol::CHECKOUT_RESOLVE_CAPABILITY, "vcs.remote.v1"]}}),
            ),
            ("checkout.resolve", checkout("ab12")),
            (
                "vcs.remote",
                json!({"result":{"checkout_id":"checkout_1","reference":"refs/heads/main",
                "oid":"cd34","ahead":1,"behind":3,"checked_at":4_000_000_000_000u64}}),
            ),
        ]);
        let (mut remote, _, _) = RemoteBackend::build(
            &Transport::Ssh {
                target: "fixture.invalid".into(),
                local_sock: PathBuf::new(),
                options: vec!["-F".into(), "/dev/null".into(), "-oForwardAgent=no".into()],
                forwards: vec![],
                clipboard: false,
                tower: true,
            },
            HostId("fixture".into()),
        );
        let mut link = tower.link();
        Arc::get_mut(&mut link).unwrap().enabled = true;
        Arc::get_mut(&mut remote).unwrap().tower = Some(link);
        let timeout = Duration::from_secs(3);
        let status = |refresh| remote.vcs_status_within(timeout, "~/proj".into(), refresh);

        let local = status(false).await.unwrap();
        assert_eq!(local.remote_check, RemoteCheck::NotChecked);
        assert_eq!(tower.calls("vcs.remote"), 0);
        for _ in 0..2 {
            let snap = status(true).await.unwrap();
            assert_eq!((snap.ahead, snap.behind), (1, 3));
            assert_eq!(
                snap.remote_check,
                RemoteCheck::Checked { at: 4_000_000_000 }
            );
        }
        let quiet = status(false).await.unwrap();
        assert_eq!(
            quiet.remote_check,
            RemoteCheck::Checked { at: 4_000_000_000 }
        );
        assert_eq!(tower.calls("vcs.remote"), 1);

        // Counts measured from another HEAD no longer apply, and the
        // cooldown still holds.
        tower
            .replies
            .lock()
            .unwrap()
            .insert("checkout.resolve", checkout("ef56"));
        let moved = status(true).await.unwrap();
        assert_eq!(
            (moved.ahead, moved.remote_check),
            (0, RemoteCheck::NotChecked)
        );
        assert_eq!(tower.calls("vcs.remote"), 1);
    }

    #[tokio::test]
    async fn tower_history_uses_per_harness_limits_and_only_app_server_codex() {
        use crate::agent::AgentKind;
        use serde_json::json;

        let tower = MockTower::start(vec![], vec![], &[]);
        let row = |harness, id, updated_at| {
            json!({
                "protocol": "terminal", "harness": harness, "native_session_id": id,
                "cwd": "~/project", "updated_at": updated_at, "fork": true,
                "display_name": "title", "first_prompt": "seed", "git_branch": "main"
            })
        };
        tower.replies.lock().unwrap().extend([
            ("hello", json!({"result":{
                "protocol_version": tower_protocol::PROTOCOL_VERSION,
                "capabilities": [tower_protocol::ConversationListParams::MODE_CAPABILITY,
                                 tower_protocol::ConversationListParams::DETAILS_CAPABILITY]
            }})),
            ("conversation.list", json!({"result": {
                "conversations":[row("codex", "thread", 3000), row("claude-code", "chat", 2000)],
                "errors":[], "truncated":false
            }}))
        ]);
        let (rows, errors) = tower.link().resume_candidates(3).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[0].agent, rows[0].session_id.as_str()),
            (AgentKind::Codex, "thread")
        );
        assert_eq!(
            (rows[1].agent, rows[1].session_id.as_str()),
            (AgentKind::Claude, "chat")
        );
        assert_eq!(
            rows[0].mtime,
            std::time::UNIX_EPOCH + Duration::from_secs(3)
        );
        assert_eq!(rows[1].first_prompt.as_deref(), Some("seed"));
        assert_eq!(rows[1].git_branch.as_deref(), Some("main"));
        let calls = tower.calls.lock().unwrap();
        for &agent in AgentKind::ALL {
            let harness = crate::tower::harness(agent).unwrap();
            let query = calls
                .iter()
                .find(|r| {
                    r["method"] == "conversation.list" && r["params"]["harness"] == harness.id()
                })
                .unwrap();
            assert_eq!(
                query["params"]["mode"].as_str(),
                (agent == AgentKind::Codex).then_some("app-server")
            );
            assert_eq!(query["params"]["limit"], 3);
            assert_eq!(query["params"]["include_details"], true);
        }
    }

    /// Exercise the dashboard's actual SSH backend in a child with private roots.
    /// Its SSH stub serves Tower discovery, forwarding and plain-shell picker commands.
    #[tokio::test]
    async fn ssh_tower_owns_connections_and_reconnects_without_a_legacy_daemon() {
        use crate::backend::{
            Backend, BindingPresence, BindingSource, ConnState, RemoteBackend, Transport,
        };

        const CHILD: &str = "CM_TEST_TOWER_ONLY_SSH";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::Builder::new()
                .prefix("cm-tower-")
                .tempdir_in("/tmp")
                .unwrap();
            let bin = dir.path().join("bin");
            executable(
                &bin.join("ssh"),
                r#"
printf '%s\n' "$*" >> "$HOME/ssh.log"
case " $* " in
  *miao-server*) echo legacy >> "$HOME/unexpected"; exit 99;;
  *' -O cancel '*) exit 0;;
  *' -N '*)
    for arg; do
      if [ "$prev" = "-L" ]; then ln -s "${arg#*:}" "${arg%%:*}" || exit 1; fi
      prev="$arg"
    done
    exit 0;;
  *'echo platform='*) printf 'platform=fixture\nhome=%s\ncli=/fixture/tower-cli\ndaemon=1\ntower_socket=%s/socket\n' "$HOME" "$HOME";;
  *tower-cli*status*) cat "$HOME/status";;
  *' true ') exit 0;;
  *' fixture /bin/sh -c '*' complete '|*' fixture /bin/sh -c '*' check ')
    for cmd; do :; done
    exec /bin/sh -c "$cmd";;
  *) echo unexpected >> "$HOME/unexpected"; exit 89;;
esac
"#,
            );
            let mut paths = vec![bin];
            paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
            let child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "backend::tower_remote::tests::ssh_tower_owns_connections_and_reconnects_without_a_legacy_daemon", "--nocapture"])
                .env_clear()
                .env(CHILD, "1")
                .env("PATH", std::env::join_paths(paths).unwrap())
                .env("HOME", dir.path())
                .env("XDG_CONFIG_HOME", dir.path().join("config"))
                .env("XDG_STATE_HOME", dir.path().join("state"))
                .env("XDG_RUNTIME_DIR", dir.path().join("run"))
                .env(crate::tower::FLAG, "1")
                .kill_on_drop(true)
                .output().await.unwrap();
            assert!(
                child.status.success(),
                "isolated Tower-only SSH failed:\n{}\n{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }

        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let tower = MockTower::start(vec![record("ag-live", "idle", "owned")], vec![], &[]);
        std::os::unix::fs::symlink(&tower.socket, home.join("socket")).unwrap();
        let mut status = info(tower_protocol::PROTOCOL_VERSION.major);
        status.socket = Some(home.join("socket").to_string_lossy().into_owned());
        std::fs::write(home.join("status"), serde_json::to_vec(&status).unwrap()).unwrap();
        tower
            .snapshots
            .forget_permits(tower.snapshots.available_permits());
        let remote = RemoteBackend::connect(
            Transport::Ssh {
                target: "fixture".into(),
                local_sock: home.join("legacy.sock"),
                options: vec![],
                forwards: vec![],
                clipboard: false,
                tower: true,
            },
            HostId("fixture".into()),
        );
        let backend = Backend::Remote(remote.clone());
        let link = remote.ssh_tower().unwrap();
        until("Tower subscription request", || {
            tower.calls("subscribe") == 1
        })
        .await;
        assert!(backend.awaiting_sessions());
        assert!(!remote.conn_state().is_connected());
        assert!(
            backend.can_query_directories(),
            "a cold Tower connection accepts picker input"
        );
        // This Tower advertises no picker capabilities and its first snapshot
        // is still pending. Both filesystem queries go straight over SSH.
        std::fs::create_dir(home.join(".system-config")).unwrap();
        assert_eq!(
            remote.complete_workdir("~/.sys".into()).await.unwrap(),
            ["~/.system-config/"]
        );
        assert!(
            remote
                .check_workdir("~/.system-config".into())
                .await
                .unwrap()
        );
        assert_eq!(tower.calls("host.complete_path"), 0);
        assert_eq!(tower.calls("host.check_dir"), 0);
        tower.snapshots.add_permits(1);
        until("Tower snapshot connecting the host", || {
            remote.conn_state().is_connected()
        })
        .await;
        assert!(!backend.awaiting_sessions());
        assert_eq!(
            backend.daemon_version().as_deref(),
            Some(status.version.as_str())
        );
        assert!(backend.upgrade_offer().is_none());
        let (source, _open) = backend.open_session_with_source(OpenSpec {
            agent: crate::agent::AgentKind::Codex,
            cwd: "~/work".into(),
            resume: None,
            worktree: None,
        });
        assert_eq!(source, BindingSource::Tower);
        assert!(matches!(
            backend.binding_presence(source, "ag-live"),
            BindingPresence::Present(_)
        ));
        assert_eq!(
            backend.binding_presence(BindingSource::MiaoServer, "ag-live"),
            BindingPresence::Unknown
        );
        assert_eq!(
            backend.binding_presence(source, "missing"),
            BindingPresence::Missing
        );
        assert!(backend.attach_plan("old-pool", false).is_err());
        assert!(
            backend
                .attach_plan("ag-live", false)
                .unwrap()
                .argv
                .last()
                .unwrap()
                .contains("tower-cli")
        );
        assert!(!home.join("legacy.sock").exists());

        assert!(remote.recent_workdirs().await.unwrap().is_empty());
        assert!(
            link.request(
                "conversation.list",
                serde_json::json!({"mode":"app-server"})
            )
            .await
            .is_err()
        );
        assert_eq!(tower.calls("host.recent_dirs"), 0);
        assert_eq!(tower.calls("conversation.list"), 0);
        tower.replies.lock().unwrap().insert("hello", serde_json::json!({"result":{
            "protocol_version":tower_protocol::PROTOCOL_VERSION, "capabilities":[tower_protocol::HOST_RECENT_DIRS_CAPABILITY]
        }}));
        tower
            .snapshots
            .forget_permits(tower.snapshots.available_permits());
        link.request("fixture.close_after_reply", serde_json::json!({}))
            .await
            .unwrap();
        until("a fresh subscription after loss", || {
            tower.calls("subscribe") == 2
        })
        .await;
        assert_eq!(
            backend.binding_presence(source, "ag-live"),
            BindingPresence::Unknown
        );
        tower.snapshots.add_permits(1);
        until("reconnect epoch after the new snapshot", || {
            remote.reconnect_epoch() == 1
        })
        .await;
        tower.replies.lock().unwrap().insert(
            "host.recent_dirs",
            serde_json::json!({"result":{"cwds":["~/project"]}}),
        );
        assert_eq!(remote.recent_workdirs().await.unwrap(), ["~/project"]);
        assert_eq!(tower.calls("host.recent_dirs"), 1);

        remote.retire();
        assert_eq!(remote.conn_state(), ConnState::Disconnected);
        assert!(
            link.request("daemon.info", serde_json::json!({}))
                .await
                .is_err()
        );
        until("forward retirement", || {
            !state::tower_forward_sock("fixture").exists()
        })
        .await;
        assert!(
            !home.join("unexpected").exists(),
            "{}",
            std::fs::read_to_string(home.join("ssh.log")).unwrap()
        );
    }

    #[tokio::test]
    async fn launch_overrides_require_a_capable_connection_and_use_catalog_ids() {
        use serde_json::json;
        let agent = crate::agent::AgentKind::Codex;
        let spec = || OpenSpec {
            agent,
            cwd: "~/src".into(),
            resume: None,
            worktree: None,
        };
        let options = Overrides {
            model: Some("model-1".into()),
            effort: Some("high".into()),
        };
        let legacy = MockTower::start(vec![], vec![], &[]);
        assert!(
            legacy
                .link()
                .open_with_options(spec(), options.clone())
                .await
                .is_err()
        );
        assert_eq!(legacy.calls("session.open"), 0);
        let tower = MockTower::start(vec![], vec![], &[]);
        tower.replies.lock().unwrap().extend([
            ("hello",json!({"result":{"protocol_version":tower_protocol::PROTOCOL_VERSION,"capabilities":[LAUNCH_OPTIONS]}})),
            ("session.launch_options",json!({"result":{"harnesses":[
                {"harness":"codex","models":[{"id":"model-1","label":"Example","efforts":["high"]}]},
                {"harness":"claude-code","models":[]}
            ]}})),
        ]);
        let link = tower.link();
        let (first, second) = tokio::join!(link.launch_inventory(), link.launch_inventory());
        let inventory = first.unwrap();
        assert!(Arc::ptr_eq(&inventory, &second.unwrap()));
        assert_eq!(inventory.get(agent).unwrap().models[0].id, "model-1");
        assert!(inventory.get(crate::agent::AgentKind::Claude).is_some());
        assert!(inventory.get(crate::agent::AgentKind::Pi).is_none());
        assert!(link.cached_inventory().is_some());
        assert_eq!(tower.calls("session.launch_options"), 1);
        link.inventory.lock().await.as_mut().unwrap().fetched -= Duration::from_secs(301);
        assert!(link.cached_inventory().is_none());
        link.launch_inventory().await.unwrap();
        assert_eq!(tower.calls("session.launch_options"), 2);
        let (generation, _) = link.connection().await.unwrap();
        link.release(generation).await;
        link.connection().await.unwrap();
        assert!(link.cached_inventory().is_none());
        link.launch_inventory().await.unwrap();
        assert_eq!(tower.calls("session.launch_options"), 3);
        link.open_with_options(spec(), options).await.unwrap();
        let calls = tower.calls.lock().unwrap();
        let params =
            |method: &str| &calls.iter().find(|c| c["method"] == method).unwrap()["params"];
        assert_eq!(params("session.launch_options"), &json!({}));
        assert_eq!(params("session.open")["mode"], "app-server");
        let opened = params("session.open");
        assert_eq!(opened["model"], "model-1");
        assert_eq!(opened["effort"], "high");
    }

    #[tokio::test]
    async fn the_socket_feeds_the_rows_and_answers_calls() {
        let tower = MockTower::start(
            vec![record("ag-1", "idle", "owned")],
            vec![serde_json::json!({"jsonrpc": "2.0", "method": "agent.hook",
                "params": {"seq": 2, "id": "ag-2", "record": record("ag-2", "working", "owned")}})],
            &[],
        );
        let link = tower.link();
        let follower = tokio::spawn({
            let link = link.clone();
            async move { follow_once(&link).await }
        });
        until("the snapshot and the pushed record", || {
            link.reported() && link.rows().len() == 2
        })
        .await;

        let spec = OpenSpec {
            agent: crate::agent::AgentKind::Claude,
            cwd: "~/work".into(),
            resume: None,
            worktree: None,
        };
        let reused = SessionKey::from_launcher_pid(launcher_key("ag-new"));
        link.presumed_dead
            .lock()
            .unwrap()
            .insert(reused.clone(), Instant::now());
        match link.open(spec).await.unwrap() {
            LaunchPlan::AttachRemote { session_name, .. } => assert_eq!(session_name, "ag-new"),
            LaunchPlan::SpawnLocal { .. } => panic!("a Tower session attaches"),
        }
        assert!(!link.presumed_dead.lock().unwrap().contains_key(&reused));
        assert!(
            tower
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r["method"] == "session.open")
                .all(|r| r["params"].get("mode").is_none())
        );
        assert!(matches!(link.kill("ag-9").await, KillOutcome::AlreadyGone));
        assert!(
            link.set_flags("ag-1", SessionFlags::default()).await,
            "tagging and acknowledging succeed"
        );
        // The mock advertises no concurrency capability.
        assert_eq!(tower.calls("hello"), 1);
        follower.abort();
    }

    #[tokio::test]
    async fn plain_resume_recovers_only_the_matching_live_tower_terminal() {
        // Lose the first verification reply. Only the read may be repeated.
        let tower = MockTower::start(vec![], vec![], &["agent.get"]);
        let link = tower.link();
        let spec = OpenSpec {
            agent: crate::agent::AgentKind::Codex,
            cwd: "~/work".into(),
            resume: Some(("c-1".into(), false)),
            worktree: None,
        };
        let mut owner = record("ag-existing", "idle", "owned");
        owner["harness"] = "codex".into();
        owner["mode"] = "app-server".into();
        owner["protocol"] = "terminal".into();
        tower.replies.lock().unwrap().extend([
            (
                "session.open",
                serde_json::json!({"error": {
                    "code":-32000,"message":"Conversation already registered",
                    "data":{"code":"already_managed","id":"ag-existing"}
                }}),
            ),
            ("agent.get", serde_json::json!({"result":owner})),
        ]);

        let plan = link.resume(spec.clone()).await.unwrap();
        let ResumePlan::Running {
            session_name,
            attach,
        } = plan
        else {
            panic!("an already running terminal reuses its binding")
        };
        assert_eq!(session_name, "ag-existing");
        assert_eq!(attach.argv, link.attach_argv("ag-existing"));
        let calls = tower.calls.lock().unwrap().clone();
        assert_eq!(calls[2]["method"], "agent.get");
        assert_eq!(calls[2]["params"]["id"], "ag-existing");
        assert_eq!(tower.calls("session.open"), 1);

        // Restarts and forks must retain the daemon's refusal.
        let mut fork = spec.clone();
        fork.resume.as_mut().unwrap().1 = true;
        for attempt in [link.open(spec.clone()).await, link.open(fork).await] {
            assert!(
                attempt
                    .err()
                    .expect("open must refuse")
                    .to_string()
                    .contains("already_managed")
            );
        }
        assert_eq!(tower.calls("agent.get"), 2);

        let refuses = async |record: serde_json::Value, reason: &str| {
            tower
                .replies
                .lock()
                .unwrap()
                .insert("agent.get", serde_json::json!({"result":record}));
            let error = link
                .resume(spec.clone())
                .await
                .err()
                .expect("unsafe attach")
                .to_string();
            assert!(
                error.contains(reason) && error.contains("ag-existing"),
                "{reason}: {error}"
            );
        };
        for (field, value, reason) in [
            ("/ownership", "registered".into(), "external"),
            ("/id", "ag-other".into(), "identity"),
            ("/native_session_id", "different-thread".into(), "identity"),
            ("/harness", "claude".into(), "identity"),
            ("/status", "exited".into(), "tower-cli get ag-existing"),
            ("/protocol", "api".into(), "terminal"),
            ("/mode", "native".into(), "mode"),
            ("/caps/attach", false.into(), "attach"),
            ("/pool_session", serde_json::Value::Null, "terminal"),
        ] {
            let mut other = owner.clone();
            *other.pointer_mut(field).unwrap() = value;
            refuses(other, reason).await;
        }
        let mut ended = owner.clone();
        ended["status"] = "exited".into();
        ended["caps"]["resume"] = true.into();
        refuses(ended.clone(), "Retry resuming").await;
        ended["ownership"] = "registered".into();
        ended["status"] = "lost".into();
        refuses(ended, "expires").await;
        let stopping = SessionKey::from_launcher_pid(launcher_key("ag-existing"));
        link.presumed_dead
            .lock()
            .unwrap()
            .insert(stopping.clone(), Instant::now());
        refuses(owner, "closing").await;
        assert!(link.presumed_dead.lock().unwrap().contains_key(&stopping));
    }

    #[tokio::test]
    async fn daemon_codex_opens_and_continuations_always_select_app_server() {
        let tower = MockTower::start(vec![], vec![], &[]);
        let link = tower.link();
        for resume in [None, Some(false), Some(true)] {
            link.open(OpenSpec {
                agent: crate::agent::AgentKind::Codex,
                cwd: "~/work".into(),
                resume: resume.map(|fork| ("saved-thread".into(), fork)),
                worktree: None,
            })
            .await
            .unwrap();
        }
        let calls = tower.calls.lock().unwrap();
        let opens: Vec<_> = calls
            .iter()
            .filter(|call| call["method"] == "session.open")
            .map(|call| &call["params"])
            .collect();
        assert_eq!(opens.len(), 3);
        assert!(
            opens
                .iter()
                .all(|p| p["mode"] == "app-server" && p["harness"] == "codex")
        );
        assert!(opens[0]["resume"].is_null());
        for (params, fork) in opens[1..].iter().zip([false, true]) {
            assert_eq!(
                params["resume"],
                serde_json::json!({"native_session_id":"saved-thread", "fork":fork})
            );
        }
    }

    #[tokio::test]
    async fn a_dead_connection_is_replaced_and_only_safe_calls_repeat() {
        let tower = MockTower::start(vec![], vec![], &["session.kill", "session.open"]);
        let link = tower.link();
        link.rpc("session.attention.clear", serde_json::json!({"id": "ag-1"}))
            .await
            .unwrap();
        // The connection dies under a call that is safe to repeat: it is
        // repeated once on a new connection.
        assert!(matches!(link.kill("ag-1").await, KillOutcome::AlreadyGone));
        assert_eq!(tower.calls("session.kill"), 2);
        // One that reserves a session is not repeated.
        let failure = link
            .rpc("session.open", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(failure.unreachable, "{failure}");
        assert_eq!(tower.calls("session.open"), 1);
        // The next call reconnects.
        link.rpc("session.open", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(tower.calls("hello"), 3);
    }

    #[tokio::test]
    async fn an_event_updates_rows_before_the_open_reply() {
        let tower = MockTower::start(vec![], vec![], &[]);
        let link = tower.link();
        let follower = tokio::spawn({
            let link = link.clone();
            async move { follow_once(&link).await }
        });
        until("subscription snapshot", || link.reported()).await;
        let (release, wait) = tokio::sync::oneshot::channel();
        let event = serde_json::json!({"jsonrpc":"2.0","method":"agent.changed","params":{
            "id":"ag-pending","seq":2,"record":record("ag-pending","working","owned")}});
        *tower.delayed_open.lock().unwrap() = Some(DelayedOpen {
            event,
            release: wait,
        });
        let open = tokio::spawn({
            let link = link.clone();
            async move { link.rpc("session.open", serde_json::json!({})).await }
        });
        until("row delivered while session.open awaits its reply", || {
            link.owns("ag-pending")
        })
        .await;
        assert_eq!(tower.calls("hello"), 1);
        release.send(()).unwrap();
        assert_eq!(open.await.unwrap().unwrap()["id"], "ag-new");
        follower.abort();
    }

    #[tokio::test]
    async fn an_unsent_open_reconnects_and_reserves_once() {
        let tower = MockTower::start(vec![], vec![], &[]);
        let link = tower.link();
        let (_, first) = link.connection().await.unwrap();
        link.rpc("fixture.close_after_reply", serde_json::json!({}))
            .await
            .unwrap();
        first.closed().await;
        link.rpc("session.open", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(tower.calls("session.open"), 1);
        assert_eq!(tower.calls("hello"), 2);
    }

    #[tokio::test]
    async fn a_released_endpoint_lets_a_call_in_flight_finish() {
        let tower = MockTower::start(vec![], vec![], &[]);
        let link = tower.link();
        let (generation, connection) = link.connection().await.unwrap();
        drop(connection);
        let (release, wait) = tokio::sync::oneshot::channel();
        let event = serde_json::json!({"jsonrpc":"2.0","method":"agent.changed","params":{
            "id":"ag-pending","seq":2,"record":record("ag-pending","working","owned")}});
        *tower.delayed_open.lock().unwrap() = Some(DelayedOpen {
            event,
            release: wait,
        });
        let open = tokio::spawn({
            let link = link.clone();
            async move { link.rpc("session.open", serde_json::json!({})).await }
        });
        until("session.open reaching the daemon", || {
            tower.calls("session.open") == 1
        })
        .await;
        // What the follower does when its subscription ends on a live socket.
        link.release(generation).await;
        release.send(()).unwrap();
        assert_eq!(open.await.unwrap().unwrap()["id"], "ag-new");
        assert_eq!(tower.calls("session.open"), 1);
    }

    #[tokio::test]
    async fn follower_keeps_display_rows_until_the_replacement_snapshot() {
        let tower = MockTower::start(vec![record("ag-1", "idle", "owned")], vec![], &[]);
        let link = tower.link();
        link.start();
        until("first snapshot", || link.owns("ag-1")).await;
        let hold = tower.snapshots.acquire().await.unwrap();
        link.rpc("fixture.close_after_reply", serde_json::json!({}))
            .await
            .unwrap();
        until("reconnected follower awaiting snapshot", || {
            tower.calls("subscribe") == 2
        })
        .await;
        assert!(!link.reported());
        assert_eq!(link.rows().len(), 1);
        assert!(!link.owns("ag-1"));
        assert!(link.confirmed_open("ag-1").is_none());
        assert_eq!(
            link.binding_presence("ag-1"),
            super::super::BindingPresence::Unknown
        );
        drop(hold);
        until("replacement snapshot", || link.owns("ag-1")).await;
        assert_eq!(tower.calls("hello"), 2);
        link.stop();
    }

    #[test]
    fn tower_reconnect_distinguishes_a_resumed_worker_from_a_refreshed_row() {
        let tower = link();
        let refresh = |generation: u64| {
            let mut row = record("ag-1", "idle", "owned");
            row["generation"] = generation.into();
            tower.apply(
                Event::Snapshot(vec![serde_json::from_value(row).unwrap()]),
                &mut HashMap::new(),
            );
        };
        refresh(1);
        let key = tower.rows()[0].key();
        let original = tower.reservation(&key, "ag-1").unwrap();
        refresh(1);
        assert_eq!(tower.snapshot_epoch(), Some(1));
        tower.lost();
        assert_eq!(tower.snapshot_epoch(), None);
        refresh(1);
        assert_eq!(tower.snapshot_epoch(), Some(2));
        assert_eq!(tower.reservation(&key, "ag-1"), Some(original));
        tower.lost();
        refresh(2);
        assert_ne!(tower.reservation(&key, "ag-1").unwrap(), original);
    }

    #[test]
    fn dashboard_keeps_the_attach_window_while_only_tower_reconnects() {
        use crate::app::App;
        use crate::backend::{Backend, ConnState, RemoteBackend, Transport};
        use crate::terminal::WindowId;

        let (remote, _, _) = RemoteBackend::build_with(
            &Transport::LocalSocket(Default::default()),
            HostId("box".into()),
            true,
        );
        let link = remote.tower.clone().unwrap();
        let snapshot = || {
            Event::Snapshot(vec![
                serde_json::from_value(record("ag-1", "idle", "owned")).unwrap(),
            ])
        };
        link.apply(snapshot(), &mut HashMap::new());
        remote.simulate_link_for_tests(ConnState::Connected, true);
        let mut app = App::new();
        app.capabilities.floating_sessions = true;
        app.backends.push(Backend::Remote(remote));
        let previous = link.rows();
        let window = WindowId::from(777u64);
        app.record_window_binding(link.host.clone(), "ag-1".into(), window.clone(), "attach");

        link.lost();
        assert!(app.reap_departed_windows(&previous).is_empty());
        link.apply(snapshot(), &mut HashMap::new());
        assert_eq!(
            app.window_id_for_session(&link.rows()[0]),
            Some(window.clone())
        );

        link.apply(Event::Removed("ag-1".into()), &mut HashMap::new());
        assert_eq!(app.reap_departed_windows(&previous), vec![window]);
    }

    #[tokio::test]
    async fn dashboard_flag_writes_reach_the_tower_that_owns_the_row() {
        use crate::app::{App, Cursor, SessionFlag};
        use crate::backend::{Backend, ConnState, RemoteBackend, Transport};

        let tower = MockTower::start(vec![], vec![], &[]);
        let link = tower.link();
        let event = line(
            "snapshot",
            serde_json::json!({
                "subscription_id": "s", "cursor": 1, "agents": [record("ag-1", "idle", "owned")],
            }),
        );
        link.apply(super::event(&event).unwrap(), &mut HashMap::new());

        let (mut remote, _, legacy_requests) = RemoteBackend::build(
            &Transport::LocalSocket(Default::default()),
            link.host.clone(),
        );
        Arc::get_mut(&mut remote).unwrap().tower = Some(link.clone());
        remote.simulate_link_for_tests(ConnState::Connected, true);
        let mut app = App::new();
        app.backends.push(Backend::Remote(remote.clone()));
        app.sessions = link.rows();
        app.mark_dirty(Cursor::Top);
        let key = app.selected_key().unwrap();
        app.update_flags(key, Cursor::HoldIndex, |flags| flags.follow_up = true);
        app.toggle_session_flag(app.selected_key().unwrap(), SessionFlag::FollowUp);

        until("dashboard attention acknowledgement", || {
            !legacy_requests.is_empty() || tower.calls("session.attention.clear") > 0
        })
        .await;
        assert!(legacy_requests.is_empty());
        assert_eq!(tower.calls("session.tags.patch"), 1);
        assert_eq!(tower.calls("session.attention.clear"), 1);

        let stale = link.rows()[0].key();
        link.apply(Event::Removed("ag-1".into()), &mut HashMap::new());
        assert!(
            !remote
                .set_session_flags(stale, SessionFlags::default())
                .await
        );
        assert!(legacy_requests.is_empty());
    }

    #[tokio::test]
    async fn a_follow_up_mark_raises_tower_attention_and_survives_its_next_push() {
        use crate::app::{App, Cursor, SessionFlag};
        use crate::backend::{Backend, ConnState, RemoteBackend, Transport};

        async fn settle(app: &mut App, what: &str) {
            let deadline = Instant::now() + Duration::from_secs(40);
            while !app.poll_operations() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        let tower = MockTower::start(vec![], vec![], &[]);
        tower.replies.lock().unwrap().insert(
            "hello",
            serde_json::json!({"result": {
                "protocol_version": tower_protocol::PROTOCOL_VERSION,
                "capabilities": [ATTENTION_RAISE],
            }}),
        );
        let link = tower.link();
        let mut served = record("ag-1", "idle", "owned");
        served["needs_attention"] = false.into();
        link.apply(
            Event::Snapshot(vec![serde_json::from_value(served.clone()).unwrap()]),
            &mut HashMap::new(),
        );

        let (mut remote, _, legacy_requests) = RemoteBackend::build(
            &Transport::LocalSocket(Default::default()),
            link.host.clone(),
        );
        Arc::get_mut(&mut remote).unwrap().tower = Some(link.clone());
        remote.simulate_link_for_tests(ConnState::Connected, true);
        let mut app = App::new();
        app.capabilities.floating_sessions = true;
        app.backends.push(Backend::Remote(remote.clone()));
        app.reload_sessions();
        app.mark_dirty(Cursor::Top);
        let key = app.selected_key().unwrap();
        assert!(!app.flags_of(&key).follow_up);

        app.toggle_session_flag(app.selected_key().unwrap(), SessionFlag::FollowUp);
        settle(&mut app, "dashboard follow-up mark").await;
        assert!(legacy_requests.is_empty());
        assert_eq!(tower.calls("session.attention.raise"), 1);
        assert_eq!(tower.calls("session.attention.clear"), 0);
        let raised = tower
            .calls
            .lock()
            .unwrap()
            .iter()
            .find(|request| request["method"] == "session.attention.raise")
            .cloned()
            .unwrap();
        assert_eq!(raised["params"], serde_json::json!({"id": "ag-1"}));

        served["needs_attention"] = true.into();
        served["revision"] = 2.into();
        link.apply(
            Event::Record(Box::new(serde_json::from_value(served).unwrap())),
            &mut HashMap::new(),
        );
        app.reload_sessions();
        assert!(app.flags_of(&key).follow_up, "Tower's push keeps the mark");

        app.toggle_session_flag(app.selected_key().unwrap(), SessionFlag::FollowUp);
        settle(&mut app, "dashboard follow-up clear").await;
        assert_eq!(tower.calls("session.attention.clear"), 1);
        assert_eq!(tower.calls("session.attention.raise"), 1);
    }

    #[tokio::test]
    async fn a_tower_that_cannot_raise_attention_refuses_a_new_follow_up() {
        let tower = MockTower::start(vec![], vec![], &[]);
        let link = tower.link();
        let mut served = record("ag-1", "idle", "owned");
        served["needs_attention"] = false.into();
        link.apply(
            Event::Snapshot(vec![serde_json::from_value(served).unwrap()]),
            &mut HashMap::new(),
        );
        let follow_up = SessionFlags {
            pinned: true,
            follow_up: true,
        };
        assert!(!link.set_flags("ag-1", follow_up).await);
        assert_eq!(tower.calls("session.attention.raise"), 0);

        link.apply(
            Event::Snapshot(vec![
                serde_json::from_value(record("ag-1", "idle", "owned")).unwrap(),
            ]),
            &mut HashMap::new(),
        );
        assert!(
            link.set_flags("ag-1", follow_up).await,
            "pinning a row Tower raised itself"
        );
        assert_eq!(tower.calls("session.attention.raise"), 0);
        assert_eq!(tower.calls("session.tags.patch"), 2);
    }

    #[tokio::test]
    async fn an_absent_daemon_is_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let link = TowerLink::local(HostId("desk".into()), Arc::default(), Arc::default());
        link.probe_socket
            .set(dir.path().join("absent.sock"))
            .unwrap();
        *link.socket.lock().unwrap() = Some(
            dir.path()
                .join("absent.sock")
                .to_string_lossy()
                .into_owned(),
        );
        assert!(matches!(link.kill("ag-1").await, KillOutcome::Unreachable));
        // A failed connection forgets the socket; name it again.
        *link.socket.lock().unwrap() = Some(
            dir.path()
                .join("absent.sock")
                .to_string_lossy()
                .into_owned(),
        );
        assert!(follow_once(&link).await.is_err());
    }

    fn link() -> Arc<TowerLink> {
        TowerLink::new(
            HostId("box".into()),
            "box",
            &[],
            false,
            false,
            Arc::default(),
            Arc::default(),
        )
    }

    #[test]
    fn only_new_attachment_evidence_settles_a_tower_detach() {
        let link = link();
        let mut since = HashMap::new();
        let mut push = |id, revision, count, status| {
            let mut data = record(id, status, "owned");
            data["revision"] = serde_json::json!(revision);
            data["attach_count"] = serde_json::json!(count);
            link.apply(
                Event::Record(Box::new(serde_json::from_value(data).unwrap())),
                &mut since,
            );
        };
        push("ag-1", 10, 2, "working");
        let row = link.rows().pop().unwrap();
        link.presume_attached(&row.key(), false);
        let attached = || {
            link.rows()
                .into_iter()
                .find(|r| r.key() == row.key())
                .unwrap()
                .attached
        };
        push("ag-2", 20, 1, "idle");
        push("ag-1", 12, 2, "idle");
        push("ag-1", 11, 3, "working");
        assert_eq!(attached(), Some(false));

        // One of two terminals actually detached. The remaining holder wins.
        push("ag-1", 13, 1, "idle");
        assert_eq!(attached(), Some(true));
        push("ag-1", 14, 0, "idle");
        assert_eq!(attached(), Some(false));
    }

    #[test]
    fn only_the_owning_backend_can_confirm_session_removal() {
        use crate::backend::{ConnState, RemoteBackend, Transport};

        let (remote, _, _) = RemoteBackend::build_with(
            &Transport::LocalSocket(Default::default()),
            HostId("desk".into()),
            true,
        );
        let tower = remote.tower.as_ref().unwrap();
        let legacy_key = SessionKey::from_launcher_pid(42);
        let tower_key = SessionKey::from_launcher_pid(launcher_key("ag-1"));
        remote.simulate_link_for_tests(ConnState::Connected, true);
        assert!(
            remote.reports_gone(&legacy_key),
            "miao-server has an empty snapshot"
        );
        assert!(!remote.reports_gone(&tower_key), "Tower has never reported");

        let mut since = HashMap::new();
        let active = serde_json::from_value(record("ag-1", "working", "owned")).unwrap();
        tower.apply(Event::Snapshot(vec![active]), &mut since);
        remote.presume_dead(&tower_key);
        assert!(
            !remote.reports_gone(&tower_key),
            "Tower still reports the hidden row"
        );
        remote.simulate_link_for_tests(ConnState::Disconnected, false);
        assert!(
            !remote.reports_gone(&legacy_key),
            "the miao-server mirror is stale"
        );
        tower.apply(Event::Removed("ag-1".into()), &mut since);
        assert!(remote.reports_gone(&tower_key), "Tower reported removal");
        tower.lost();
        assert!(
            !remote.reports_gone(&tower_key),
            "the Tower mirror is stale"
        );
    }

    #[test]
    fn a_tower_exit_releases_the_kill_before_a_resume_reuses_its_id() {
        use crate::backend::{RemoteBackend, Transport};
        let (remote, _, _) = RemoteBackend::build_with(
            &Transport::LocalSocket(Default::default()),
            HostId("desk".into()),
            true,
        );
        let link = remote.tower.as_ref().unwrap();
        let mut since = HashMap::new();
        let mut report = |status| {
            let row = serde_json::from_value(record("ag-1", status, "owned")).unwrap();
            link.apply(Event::Record(Box::new(row)), &mut since);
        };
        link.apply(Event::Snapshot(vec![]), &mut HashMap::new());
        report("working");
        let opening = link.confirmed_open("ag-1").unwrap();
        report("idle");
        assert_eq!(link.confirmed_open("ag-1"), Some(opening.clone()));
        let key = remote.list_sessions()[0].key();
        remote.presume_dead(&key);
        assert!(remote.list_sessions().is_empty());
        report("exited");
        report("idle");
        assert_eq!(remote.list_sessions()[0].key(), key);
        assert_ne!(link.confirmed_open("ag-1"), Some(opening));
    }

    #[test]
    fn events_keep_the_hosts_running_sessions() {
        let link = link();
        let mut since = HashMap::new();
        let mut feed = |bytes: Vec<u8>| link.apply(event(&bytes).unwrap(), &mut since);
        feed(line(
            "snapshot",
            serde_json::json!({"subscription_id": "s", "cursor": 1, "agents": [
                record("ag-1", "idle", "owned"),
                record("ag-2", "exited", "owned"),
                record("ag-3", "idle", "registered"),
            ]}),
        ));
        assert!(link.reported());
        let rows = link.rows();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.binding_token(), Some("ag-1"));
        assert_eq!(row.host, HostId("box".into()));
        assert_eq!(row.cwd, "~/work");
        assert_eq!(row.attached, Some(true));
        assert!(row.flags.is_some_and(|flags| flags.follow_up));
        assert_eq!(link.id(&row.key()).as_deref(), Some("ag-1"));
        assert!(link.owns("ag-1") && !link.owns("ag-2"));

        feed(line(
            "agent.hook",
            serde_json::json!({"seq": 2, "id": "ag-4", "record": record("ag-4", "working", "owned")}),
        ));
        assert_eq!(link.rows().len(), 2);
        feed(line(
            "agent.exit",
            serde_json::json!({"seq": 3, "id": "ag-4", "record": record("ag-4", "exited", "owned")}),
        ));
        feed(line(
            "agent.removed",
            serde_json::json!({"seq": 4, "id": "ag-1"}),
        ));
        assert!(link.rows().is_empty());
        assert!(event(b"Welcome to the host\n").is_none());
    }

    #[test]
    fn the_cli_never_starts_a_daemon() {
        assert_eq!(cli_args(&["events"]), ["--no-start", "events"]);
    }

    #[test]
    fn tower_keys_never_collide_with_a_real_pid() {
        let key = launcher_key("ag-1");
        assert!(is_tower_key(&SessionKey::from_launcher_pid(key)));
        assert!(!is_tower_key(&SessionKey::from_launcher_pid(4_194_304)));
        assert_eq!(key, launcher_key("ag-1"));
        assert_ne!(key, launcher_key("ag-2"));
    }

    fn executable(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Run `script` as ssh would hand it to the host's login shell.
    fn on_host(
        home: &std::path::Path,
        bin: &std::path::Path,
        script: &str,
        stdin: &[u8],
    ) -> std::process::Output {
        use std::io::Write;
        // Keep the simulated account's login PATH private. A developer may
        // already have tower-cli installed alongside the test toolchain.
        let shell = bin.join("login");
        executable(
            &shell,
            r#"export PATH="${0%/*}"; [ "$1" = -l ] && [ "$2" = -c ] && exec /bin/sh -c "$3""#,
        );
        let path = std::env::var("PATH").unwrap();
        if !bin.join("env").exists() {
            let env = std::env::split_paths(&path)
                .map(|dir| dir.join("env"))
                .find(|exe| exe.is_file())
                .expect("env in the test toolchain");
            std::os::unix::fs::symlink(std::path::absolute(env).unwrap(), bin.join("env")).unwrap();
        }
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .env("HOME", home)
            .env("SHELL", &shell)
            .env("PATH", format!("{}:{path}", bin.display()))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        child.wait_with_output().unwrap()
    }

    #[test]
    fn the_cli_runs_in_the_login_shell_with_its_arguments_intact() {
        let dir = tempfile::tempdir().unwrap();
        let (home, bin) = (dir.path().join("home"), dir.path().join("bin"));
        std::fs::create_dir_all(&home).unwrap();
        // A CLI on PATH that prints each argument on its own line.
        executable(&bin.join("tower-cli"), r#"for arg; do echo "$arg"; done"#);
        let params = r#"{"cwd":"~/it's \ $HOME"}"#;
        let run = || {
            on_host(
                &home,
                &bin,
                &remote_command(None, &["rpc", "session.open", params]),
                b"",
            )
        };
        let out = run();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("rpc\nsession.open\n{params}\n"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // A deployed build wins over the one on PATH.
        executable(
            &home.join(DEPLOY_REL).join("current/tower-cli"),
            r#"echo deployed "$1""#,
        );
        assert_eq!(String::from_utf8_lossy(&run().stdout), "deployed rpc\n");
        // A CLI the link settled on runs as named, whatever else is there.
        let settled = dir.path().join("it's here/tower-cli");
        executable(&settled, r#"echo settled "$1""#);
        let out = on_host(
            &home,
            &bin,
            &remote_command(Some(settled.to_str().unwrap()), &["rpc"]),
            b"",
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "settled rpc\n");
        assert_eq!(
            json_in("motd\n{\"id\":\"ag-1\"}\n"),
            Some(serde_json::json!({"id": "ag-1"}))
        );
    }

    /// Pooled-localhost attaches to this machine's Tower the way ssh attaches
    /// to a host's: the same CLI through the account's login shell.
    #[test]
    fn a_local_link_runs_the_cli_in_this_machines_login_shell() {
        let dir = tempfile::tempdir().unwrap();
        let (home, bin) = (dir.path().join("home"), dir.path().join("bin"));
        std::fs::create_dir_all(&home).unwrap();
        executable(&bin.join("tower-cli"), r#"for arg; do echo "$arg"; done"#);
        let shell = bin.join("login");
        executable(
            &shell,
            r#"[ "$1" = -l ] && [ "$2" = -c ] && exec /bin/sh -c "$3""#,
        );
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let link = TowerLink::local(HostId("desk".into()), Arc::default(), Arc::default());

        let argv = link.attach_argv("ag-1");
        assert_eq!(argv[..2], ["/bin/sh", "-c"]);
        let out = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env("HOME", &home)
            .env("SHELL", &shell)
            .env("PATH", &path)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            cli_args(&["attach", "ag-1"]).join("\n") + "\n"
        );
    }

    #[test]
    fn a_deploy_publishes_a_new_build_beside_the_ones_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let (home, bin) = (dir.path().join("home"), dir.path().join("bin"));
        let root = home.join(DEPLOY_REL);
        std::fs::create_dir_all(root.join("old")).unwrap();
        std::fs::create_dir_all(root.join("gone.incoming")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let stage = |digest: &str, binary: &str, first: bool, body: &str| {
            let out = on_host(
                &home,
                &bin,
                &login_shell_safe(&stage_script(digest, binary, first)),
                format!("#!/bin/sh\n{body}\n").as_bytes(),
            );
            assert!(out.status.success(), "{out:?}");
        };
        stage("d1", "tower-cli", true, "echo tower-cli 0.1.0");
        stage("d1", "tower", false, "exit 0");
        assert_eq!(probe(&home, &bin).current, "");
        let out = on_host(&home, &bin, &login_shell_safe(&publish_script("d1")), b"");
        assert!(out.status.success(), "{out:?}");
        assert!(root.join("d1/tower-cli").is_file() && root.join("d1/tower").is_file());
        assert!(!root.join("d1.incoming").exists());
        // Builds no process runs from are removed; `current` names the new one.
        assert!(!root.join("old").exists() && !root.join("gone.incoming").exists());
        assert_eq!(probe(&home, &bin).current, "d1");

        // A build the host cannot run is never published.
        stage("d2", "tower-cli", true, "exit 1");
        let out = on_host(&home, &bin, &login_shell_safe(&publish_script("d2")), b"");
        assert!(!out.status.success());
        assert!(!root.join("d2").exists());
        assert_eq!(probe(&home, &bin).current, "d1");
    }

    fn probe(home: &std::path::Path, bin: &std::path::Path) -> Probe {
        let out = on_host(home, bin, &login_shell_safe(&probe_script()), b"");
        assert!(out.status.success(), "{out:?}");
        Probe::parse(&String::from_utf8_lossy(&out.stdout)).expect("a probe report")
    }

    /// The socket is placed from the login shell's environment, as Tower
    /// places it: `TOWER_SOCKET` first, then the state directory.
    #[test]
    fn the_probe_places_the_socket_as_tower_would() {
        let dir = tempfile::tempdir().unwrap();
        let (home, bin) = (dir.path().join("home"), dir.path().join("bin"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let expected = match std::env::var("XDG_STATE_HOME") {
            Ok(state) if state.starts_with('/') => format!("{state}/tower/run/towerd.sock"),
            _ => format!("{}/.local/state/tower/run/towerd.sock", home.display()),
        };
        assert_eq!(probe(&home, &bin).socket(), expected);

        let named =
            Probe::parse("platform=Linux\nhome=/h\ntower_socket=/run/t.sock\nstate_home=/s\n")
                .unwrap();
        assert_eq!(named.socket(), "/run/t.sock");
        let relative = Probe::parse("platform=Linux\nhome=/h\nstate_home=s\n").unwrap();
        assert_eq!(relative.socket(), "/h/.local/state/tower/run/towerd.sock");
    }

    /// A `PATH` wrapper around a build that is gone is no CLI, so the
    /// deployed one is found instead; a working one on `PATH` comes first.
    #[test]
    fn the_probe_finds_a_cli_that_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (home, bin) = (dir.path().join("home"), dir.path().join("bin"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let found = probe(&home, &bin);
        assert_eq!(found.cli, None);
        assert_eq!(found.home, home.to_str().unwrap());
        assert!(!found.platform.is_empty());

        executable(&bin.join("tower-cli"), "exit 127");
        assert_eq!(probe(&home, &bin).cli, None);
        let deployed = home.join(DEPLOY_REL).join("current/tower-cli");
        executable(&deployed, "exit 0");
        assert_eq!(
            probe(&home, &bin).cli.as_deref(),
            deployed.to_str(),
            "the deployed CLI stands in for a broken one on PATH"
        );
        executable(&bin.join("tower-cli"), "exit 0");
        assert_eq!(
            probe(&home, &bin).cli.as_deref(),
            bin.join("tower-cli").to_str()
        );
    }

    /// The probe sees this account's Tower daemon by its program name.
    #[test]
    fn the_probe_sees_a_running_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let (home, bin) = (dir.path().join("home"), dir.path().join("bin"));
        std::fs::create_dir_all(&home).unwrap();
        let build = dir.path().join("build");
        // A process whose command line names a deployed build's daemon.
        let mut running: Vec<_> = ["tower"]
            .into_iter()
            .map(|name| {
                std::process::Command::new("bash")
                    .args(["-c", r#"exec -a "$0" bash -c "sleep 30; true""#])
                    .arg(build.join(name))
                    .spawn()
                    .unwrap()
            })
            .collect();
        // They are seen once `exec` has renamed them; allow far longer.
        let deadline = Instant::now() + Duration::from_secs(10);
        let found = loop {
            let found = probe(&home, &bin);
            if found.daemon || Instant::now() >= deadline {
                break found;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        for child in &mut running {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(found.daemon, "the probe never saw the daemon: {found:?}");
    }

    #[test]
    fn a_probe_report_survives_a_chatty_login() {
        let probe = Probe::parse(
            "Welcome\nplatform=Linux x86_64\nhome=/h\ncurrent=\ncli=/h/bin/tower-cli\ndaemon=1\n\
             state_home=/h/state\n",
        )
        .unwrap();
        assert_eq!(
            probe,
            Probe {
                platform: "Linux x86_64".into(),
                home: "/h".into(),
                current: String::new(),
                cli: Some("/h/bin/tower-cli".into()),
                daemon: true,
                tower_socket: None,
                state_home: Some("/h/state".into()),
            }
        );
        assert_eq!(probe.socket(), "/h/state/tower/run/towerd.sock");
        assert!(Probe::parse("motd only\n").is_none());
    }

    fn info(protocol: u16) -> tower_protocol::DaemonInfo {
        serde_json::from_value(serde_json::json!({
            "version": "0.1.0",
            "protocol_version": {"major": protocol, "minor": 0},
            "pid": 7, "host_id": "h", "node_name": "n", "mode": "local",
            "pool": {"running": false, "proto_version": null},
            "allgather": {"connected": false, "policy_revision": null},
            "startup": "detached",
        }))
        .unwrap()
    }

    /// A daemon on this build's protocol is used whether or not its pool
    /// has started yet.
    #[test]
    fn only_a_daemon_speaking_this_builds_protocol_is_used() {
        let ours = tower_protocol::PROTOCOL_VERSION.major;
        assert!(compatible(&info(ours)).is_ok());
        let error = compatible(&info(ours + 1)).unwrap_err();
        assert!(
            error.contains("speaks protocol") && error.contains("manual care"),
            "{error}"
        );
    }

    /// Only the deployed daemon starts, in the login shell, asked to detach.
    #[test]
    fn a_launch_starts_the_deployed_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let (home, bin) = (dir.path().join("home"), dir.path().join("bin"));
        let current = home.join(DEPLOY_REL).join("current");
        let log = dir.path().join("log");
        for name in ["tower-terminal-pool", "tower"] {
            // A pool there is the daemon's to start, never the launch's.
            executable(
                &current.join(name),
                &format!(r#"echo "{name} $*" >> "{}""#, log.display()),
            );
        }
        let line = format!(
            "{} {}",
            login_shell_safe(&launch_script()),
            login_shell_quote_arg(LAUNCH_COMMAND)
        );
        let out = on_host(&home, &bin, &line, b"");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "tower run --detach\n"
        );
    }
}

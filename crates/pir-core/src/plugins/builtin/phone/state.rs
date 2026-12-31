//! Remote-only phone transport state. The old embedded HTTP/WS server was
//! removed; the plugin now always talks to the central `pir-phone-server`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use serde_json::Value as JsonValue;
use tokio::sync::mpsc;

use crate::extensions::ExtensionHandle;

use super::remote::{CatalogProvider, RemoteRuntime};
use super::session::{BridgeConfig, HostCommands, PoolConfig, SessionBridge, SessionPool};

pub const STATUS_KEY: &str = "pi-phone";
pub const COMMAND_NAMES: [&str; 4] = ["phone-start", "phone-stop", "phone-status", "phone-token"];

/// The environment variable a pool child reads its agent directory from.
#[doc(hidden)]
pub const AGENT_DIR_ENV: &str = "PIR_AGENT_DIR";
/// The environment variable the pool reads its child executable from.
#[doc(hidden)]
pub const POOL_EXECUTABLE_ENV: &str = "PI_PHONE_SESSION_POOL_EXECUTABLE";

/// Apply one owner-published environment entry to a pool config.
///
/// Two names are not plain child environment in `PoolConfig`: the executable
/// lives in `executable`, and the agent dir is published to children as
/// `PIR_AGENT_DIR` (which is also what this module reads from the process
/// environment when the owner publishes nothing).
fn command_env_override(config: &mut PoolConfig, key: &str, value: &str) {
    if key == POOL_EXECUTABLE_ENV {
        if !value.trim().is_empty() {
            config.executable = value.into();
        }
        return;
    }
    config.env.push((key.to_owned(), value.to_owned()));
}

/// Explicit `-e`/`--extension` specifications recovered from a parent argv.
///
/// The pool child is a separate `pir --mode rpc` invocation, so it does not
/// inherit the parent's extension specs. clap accepts five spellings on the
/// parent command line — `-e SPEC`, `-e=SPEC`, `-eSPEC`, `--extension SPEC`
/// and `--extension=SPEC` — and every one of them must reach the child; a
/// spelling this function did not recognise would silently drop a builtin
/// (that is how the phone once lost `/mode`). `builtin:phone` is the bridge
/// that belongs to this process and is never forwarded; the parent answers
/// its session-listing command for pool children. Unrelated arguments
/// (`rpc`, `--model`, ...) are ignored, and a spec given twice is forwarded
/// twice, which clap resolves harmlessly.
fn forwarded_extension_args(argv: &[std::ffi::OsString]) -> Vec<String> {
    let mut forwarded = Vec::new();
    let is_wanted = |spec: &str| !spec.trim().is_empty() && spec.trim() != "builtin:phone";
    let mut index = 0;
    while index < argv.len() {
        let flag = argv[index].to_string_lossy().to_string();
        let mut inline = None;
        if (flag == "-e" || flag == "--extension") && index + 1 < argv.len() {
            let spec = argv[index + 1].to_string_lossy().to_string();
            index += 2;
            if is_wanted(&spec) {
                forwarded.push(flag);
                forwarded.push(spec);
            }
            continue;
        }
        if let Some(spec) = flag.strip_prefix("--extension=") {
            inline = Some(spec.to_string());
        } else if let Some(spec) = flag.strip_prefix("-e=") {
            inline = Some(spec.to_string());
        } else if let Some(spec) = flag.strip_prefix("-e") {
            // `-eSPEC` (clap takes the rest of the token as the value).
            inline = Some(spec.to_string());
        }
        if let Some(spec) = inline {
            if is_wanted(&spec) {
                forwarded.push(flag);
            }
        }
        index += 1;
    }
    forwarded
}

pub fn status_line(running: bool) -> String {
    if running {
        "📱 ● phone on".to_owned()
    } else {
        "📱 ○ phone off".to_owned()
    }
}

/// The bridge handle shared with event producers and the remote link.
#[derive(Clone)]
pub struct BridgeRuntime {
    pub bridge: SessionBridge,
    pub host_tx: mpsc::Sender<JsonValue>,
}

/// Most recent live-session publications, used by the remote link's boot
/// frames and `/api/health`-style status surfaces.
#[derive(Default)]
pub struct HostPublishedState {
    status: Option<JsonValue>,
    catalog: Option<JsonValue>,
    snapshot: Option<JsonValue>,
}

pub type PhonePoolCell = Arc<StdMutex<Option<Arc<SessionPool>>>>;

pub struct PhoneState {
    lifecycle: tokio::sync::Mutex<()>,
    runtime: StdMutex<Option<ExtensionHandle>>,
    host_commands: Arc<StdMutex<Option<Arc<dyn HostCommands>>>>,
    bridge: Arc<StdMutex<Option<BridgeRuntime>>>,
    host_published: Arc<StdMutex<HostPublishedState>>,
    remote: StdMutex<Option<RemoteRuntime>>,
    pool: PhonePoolCell,
    /// Canonical directories the phone may browse and spawn inside. Published
    /// from the `--workspace` configuration when the remote link starts, and
    /// read by [`super::LivePhoneHost`] on every file-picker/spawn command.
    workspace_roots: Arc<StdMutex<Vec<PathBuf>>>,
    /// Child-process environment this phone owns, applied to every spawned
    /// pool child (see [`PhoneState::set_pool_child_env`]).
    pool_child_env: StdMutex<Vec<(String, String)>>,
}

impl PhoneState {
    pub fn from_env() -> Self {
        Self {
            lifecycle: tokio::sync::Mutex::new(()),
            runtime: StdMutex::new(None),
            host_commands: Arc::new(StdMutex::new(None)),
            bridge: Arc::new(StdMutex::new(None)),
            host_published: Arc::new(StdMutex::new(HostPublishedState::default())),
            remote: StdMutex::new(None),
            pool: Arc::new(StdMutex::new(None)),
            workspace_roots: Arc::new(StdMutex::new(Vec::new())),
            pool_child_env: StdMutex::new(Vec::new()),
        }
    }

    pub fn pool_cell(&self) -> PhonePoolCell {
        Arc::clone(&self.pool)
    }

    /// The shared root cell [`super::LivePhoneHost`] reads on every browse or
    /// spawn command.
    pub fn workspace_roots_cell(&self) -> Arc<StdMutex<Vec<PathBuf>>> {
        Arc::clone(&self.workspace_roots)
    }

    /// Publish the canonical workspace roots the phone is confined to.
    pub fn set_workspace_roots(&self, roots: Vec<PathBuf>) {
        *self
            .workspace_roots
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = roots;
    }

    pub fn workspace_roots(&self) -> Vec<PathBuf> {
        self.workspace_roots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Publish one environment entry for the pool child processes this phone
    /// spawns.
    ///
    /// The pool children are separate processes, so their environment is the
    /// only way to tell them which agent directory to use — and the process
    /// environment cannot carry it: a phone embedded in another host (or a
    /// test suite sharing one binary) would re-point every other session's
    /// children too. Entries set here are applied ONLY to the children this
    /// phone spawns, so each owner is isolated. Must be called before the pool
    /// is created (`ensure_pool`), which happens on the first `phone-start`.
    #[doc(hidden)]
    pub fn set_pool_child_env(&self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        let value = value.into();
        let mut entries = self
            .pool_child_env
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match entries.iter_mut().find(|(existing, _)| *existing == key) {
            Some((_, slot)) => *slot = value,
            None => entries.push((key, value)),
        }
    }

    pub fn pool(&self) -> Option<Arc<SessionPool>> {
        self.pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Create the pool lazily; its child events feed the same SessionBridge
    /// the parent session uses.
    pub fn ensure_pool(&self) -> Result<Arc<SessionPool>, String> {
        if let Some(pool) = self.pool() {
            return Ok(pool);
        }
        let mut pool_config = PoolConfig::default();
        // A pool child is a separate `pir --mode rpc` invocation, so it does
        // not inherit the parent's explicit `-e` specs. Without forwarding
        // them, a session created from the phone loses the TUI builtins
        // (mode/plan/foreman/todo/subagent) and its command list has no
        // `/mode` — the phone then "supports" a mode page for a session the
        // plugin cannot control. Every clap spelling (`-e SPEC`, `-e=SPEC`,
        // `-eSPEC`, `--extension SPEC`, `--extension=SPEC`) is recognised by
        // `forwarded_extension_args`, which also drops the phone bridge
        // itself, since that belongs to this process.
        let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
        pool_config.args.extend(forwarded_extension_args(&argv));
        if let Ok(executable) = std::env::var("PI_PHONE_SESSION_POOL_EXECUTABLE") {
            if !executable.trim().is_empty() {
                pool_config.executable = executable.into();
            }
        }
        // A host (or a test) that published its child environment wins over
        // the process-wide defaults: `env` entries are applied to every
        // spawned child, which is how an owner passes its own
        // `PIR_AGENT_DIR`/executable without touching the process
        // environment that every other session in the process shares.
        for (key, value) in self
            .pool_child_env
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            command_env_override(&mut pool_config, key, value);
        }
        let (pool, mut events) = SessionPool::new(pool_config);
        let pool = Arc::new(pool);
        let bridge = self
            .bridge
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|runtime| runtime.bridge.clone());
        *self.pool.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&pool));
        if let Some(bridge) = bridge {
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    bridge.dispatch_host_event(event.into_value());
                }
            });
        }
        Ok(pool)
    }

    pub fn set_host_commands(&self, host: Arc<dyn HostCommands>) {
        *self
            .host_commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(host);
    }

    pub fn host_commands(&self) -> Option<Arc<dyn HostCommands>> {
        self.host_commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_host_status(&self, status: JsonValue) {
        self.host_published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status = Some(status);
    }

    pub fn set_host_catalog(&self, catalog: JsonValue) {
        self.host_published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .catalog = Some(catalog);
    }

    pub fn set_host_snapshot(&self, snapshot: JsonValue) {
        self.host_published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot = Some(snapshot);
    }

    pub fn host_status(&self) -> Option<JsonValue> {
        self.host_published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status
            .clone()
    }

    pub fn host_catalog(&self) -> Option<JsonValue> {
        self.host_published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .catalog
            .clone()
    }

    pub fn host_snapshot(&self) -> Option<JsonValue> {
        self.host_published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot
            .clone()
    }

    pub fn attach_runtime(&self, js: Option<ExtensionHandle>) {
        let text = status_line(self.is_running());
        *self.runtime.lock().unwrap_or_else(PoisonError::into_inner) = js.clone();
        if let Some(js) = js {
            spawn_status_publish(js, text);
        }
    }

    pub fn sync_status(&self) {
        let js = self
            .runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(js) = js {
            spawn_status_publish(js, status_line(self.is_running()));
        }
    }

    pub fn forward_host_event(&self, event: JsonValue) -> bool {
        let sender = self
            .bridge
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|runtime| runtime.host_tx.clone());
        let Some(sender) = sender else {
            return false;
        };
        sender.try_send(event).is_ok()
    }

    pub fn has_bridge(&self) -> bool {
        self.bridge
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Live "needs input" flag for one session, read from the bridge's
    /// pending-dialog tracker (false while no bridge is attached).
    pub fn pending_ui_request(&self, session_id: &str) -> bool {
        self.bridge
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|runtime| runtime.bridge.pending_ui_request(session_id))
    }

    /// Summary of the dialog-class UI request waiting on `session_id`, read
    /// from the bridge's pending-dialog tracker (None while none is waiting).
    pub fn pending_ui_request_info(&self, session_id: &str) -> Option<JsonValue> {
        self.bridge
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|runtime| runtime.bridge.pending_ui_request_info(session_id))
    }

    pub fn is_running(&self) -> bool {
        self.remote
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    pub fn is_remote(&self) -> bool {
        self.is_running()
    }

    pub fn remote_info(&self) -> Option<(String, bool, String)> {
        let remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
        remote.as_ref().map(|remote| {
            (
                remote.server_url.clone(),
                remote.status.is_connected(),
                remote.device_id.clone(),
            )
        })
    }

    pub async fn start_remote_command(&self, args: &str) -> Result<String, String> {
        let _lifecycle = self.lifecycle.lock().await;
        if self.is_running() {
            return Err(
                "Pi Phone is already connected to a central server; run /phone-stop first."
                    .to_owned(),
            );
        }
        let config = super::remote::parse_remote_config(args)?;
        // The roots are exactly the workspaces advertised in the hello frame:
        // the picker, `session-spawn`, and the advertised list cannot drift.
        let cwd = std::env::current_dir().ok();
        self.set_workspace_roots(super::remote::workspace_roots(&config, cwd.as_deref()));
        let host = self.host_commands().ok_or_else(|| {
            "the live phone host is not installed; this session cannot connect to a server"
                .to_owned()
        })?;
        let (bridge, host_tx) = SessionBridge::start(BridgeConfig::default(), host);
        // The remote link reads this cell on every connection attempt, so a
        // reconnect advertises the pool sessions from the current catalog.
        let published = Arc::clone(&self.host_published);
        let catalog: CatalogProvider = Arc::new(move || {
            published
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .catalog
                .clone()
        });
        let runtime = RemoteRuntime::spawn(config, bridge.clone(), catalog);
        let text = runtime.status.status_text();
        *self.bridge.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(BridgeRuntime { bridge, host_tx });
        *self.remote.lock().unwrap_or_else(PoisonError::into_inner) = Some(runtime);
        self.ensure_pool()?;
        self.sync_status();
        Ok(text)
    }

    pub async fn stop_remote_command(&self) -> Result<String, String> {
        let remote = self
            .remote
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(remote) = remote else {
            return Err("Pi Phone is not connected to a central server.".to_owned());
        };
        remote.stop().await;
        let pool = self
            .pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(pool) = pool {
            pool.shutdown().await;
        }
        *self.bridge.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.sync_status();
        Ok("Pi Phone disconnected from the central server.".to_owned())
    }

    pub async fn status_command(&self) -> Result<String, String> {
        let remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
        match remote.as_ref() {
            Some(remote) => Ok(remote.status.status_text()),
            None => Ok(
                "Pi Phone is not connected. Run /phone-start <ws(s)://server> <device-token>."
                    .to_owned(),
            ),
        }
    }

    pub async fn token_command(&self) -> Result<String, String> {
        let remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
        match remote.as_ref() {
            Some(remote) => Ok(format!(
                "Pi Phone server device token ({}): {}",
                remote.device_id, remote.token
            )),
            None => Ok("No phone server device token is configured.".to_owned()),
        }
    }

    pub async fn shutdown(&self) {
        let _lifecycle = self.lifecycle.lock().await;
        let remote = self
            .remote
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(remote) = remote {
            remote.stop().await;
            *self.bridge.lock().unwrap_or_else(PoisonError::into_inner) = None;
            self.sync_status();
        }
        let pool = self
            .pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(pool) = pool {
            pool.shutdown().await;
        }
    }
}

fn spawn_status_publish(js: ExtensionHandle, text: String) {
    let key = serde_json::to_string(STATUS_KEY).unwrap_or_else(|_| "\"pi-phone\"".to_owned());
    let text = serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".to_owned());
    let code = format!("__pir_host.setStatus({key}, {text}); JSON.stringify(true);");
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let _ = js.eval_json(&code).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::forwarded_extension_args;

    fn argv(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn forwarded_extension_args_accepts_every_clap_spelling() {
        // (argv, expected forwarded args). Unrelated tokens must not leak
        // through; the phone bridge is always dropped (the parent answers its
        // phone-only commands for child sessions).
        let cases: &[(&[&str], &[&str])] = &[
            (&["-e", "builtin:mode"], &["-e", "builtin:mode"]),
            (
                &["--extension", "builtin:mode"],
                &["--extension", "builtin:mode"],
            ),
            (&["--extension=builtin:mode"], &["--extension=builtin:mode"]),
            (&["-e=builtin:mode"], &["-e=builtin:mode"]),
            (&["-ebuiltin:mode"], &["-ebuiltin:mode"]),
            (&["-e", "builtin:phone"], &[]),
            (
                &["rpc", "-e", "builtin:mode", "--model", "m"],
                &["-e", "builtin:mode"],
            ),
            (
                &["--extension", "builtin:phone", "--extension=builtin:todo"],
                &["--extension=builtin:todo"],
            ),
        ];
        for (input, expected) in cases {
            let got = forwarded_extension_args(&argv(input));
            let expected: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(got, expected, "argv: {input:?}");
        }
    }
}

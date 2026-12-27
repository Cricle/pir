use super::*;

/// A command parsed from a phone client, ready for the host.
#[derive(Debug, Clone, PartialEq)]
pub enum PhoneCommand {
    /// Send a user prompt. `streaming_behavior` is `steer` or `followUp`.
    Prompt {
        message: String,
        images: Vec<Value>,
        streaming_behavior: Option<String>,
    },
    Abort,
    SetModel {
        provider: String,
        model_id: String,
    },
    SetThinkingLevel {
        level: String,
    },
    Compact {
        custom_instructions: Option<String>,
    },
    /// `local-command:"reload"` and rpc `reload` both land here.
    Reload,
    /// `get_session_stats` (`stats` is accepted as an alias).
    GetSessionStats,
    /// `phone_get_tree` (`tree` is accepted as an alias).
    PhoneGetTree,
    Fork {
        entry_id: Option<String>,
    },
    /// `phone_list_sessions` (`session_list` is accepted as an alias).
    PhoneListSessions {
        include_subagents: bool,
    },
    NewSession {
        parent_session: Option<String>,
    },
    SwitchSession {
        session_path: String,
    },
    SetSessionName {
        name: String,
    },
    /// Explicit resync request; the host answers with a snapshot.
    Refresh,
    /// Page older history; the host answers with an `earlier-messages` event.
    LoadEarlierMessages {
        before: Option<usize>,
        count: Option<usize>,
    },
    /// Spawn a parallel `pir --mode rpc` session.
    SessionSpawn {
        session_file: Option<String>,
        /// Working directory chosen from the phone; defaults to the pool cwd.
        cwd: Option<String>,
    },
    /// Bind the client to an existing session.
    SessionSelect {
        session_id: String,
    },
    /// Create a new parent (mirrored CLI) session.
    SessionParentNew,
    /// Anything else the host may know (pi RPC passthrough).
    Raw {
        command: Value,
    },
}

impl PhoneCommand {
    /// Wire name used in a `response` envelope, matching the client's handler.
    pub fn wire_name(&self) -> &str {
        match self {
            Self::Prompt { .. } => "prompt",
            Self::Abort => "abort",
            Self::SetModel { .. } => "set_model",
            Self::SetThinkingLevel { .. } => "set_thinking_level",
            Self::Compact { .. } => "compact",
            Self::Reload => "reload",
            Self::GetSessionStats => "get_session_stats",
            Self::PhoneGetTree => "phone_get_tree",
            Self::Fork { .. } => "fork",
            Self::PhoneListSessions { .. } => "phone_list_sessions",
            Self::NewSession { .. } => "new_session",
            Self::SwitchSession { .. } => "switch_session",
            Self::SetSessionName { .. } => "set_session_name",
            Self::Refresh => "refresh",
            Self::LoadEarlierMessages { .. } => "load_earlier_messages",
            Self::SessionSpawn { .. } => "session-spawn",
            Self::SessionSelect { .. } => "session-select",
            Self::SessionParentNew => "session-parent-new",
            Self::Raw { command } => match command.get("type").and_then(Value::as_str) {
                Some("slash-command") => "slash_command",
                Some(name) => name,
                None => "unknown",
            },
        }
    }

    /// Whether the phone client expects a `response` envelope for this command.
    /// Lifecycle commands are acknowledged with snapshots/catalog frames in the
    /// JS reference; the bridge only replies with data if the host supplies it.
    pub fn expects_response(&self) -> bool {
        !matches!(
            self,
            Self::Refresh
                | Self::LoadEarlierMessages { .. }
                | Self::SessionSpawn { .. }
                | Self::SessionSelect { .. }
                | Self::SessionParentNew
        )
    }
}

/// A command forwarded to [`HostCommands`], with the originating client and
/// the client's active session (for routing to the parent or a pool child).
#[derive(Debug, Clone)]
pub struct ForwardedCommand {
    pub command: PhoneCommand,
    /// Original parsed client envelope. Pool children need the raw RPC shape
    /// because their `--mode rpc` protocol is broader than the typed enum.
    pub raw: Value,
    /// Correlation id echoed in the response envelope (`cli-N` if the client
    /// did not send one).
    pub request_id: Option<String>,
    /// [`BridgeSubscriber::id`] of the originating WebSocket.
    pub client_id: u64,
    /// The client's selected session (`parent-session` or `active-session-N`),
    /// updated when the client sends `session-select`.
    pub active_session_id: Option<String>,
}

/// The host's reply to one command.
#[derive(Debug, Clone, Default)]
pub struct HostReply {
    /// Value placed under `payload.data` in the `response` envelope.
    pub data: Option<Value>,
    /// Envelopes to broadcast to every client before the response (for
    /// example `session-spawned` or a fresh `catalog`).
    pub broadcast: Vec<Value>,
}

impl HostReply {
    pub fn data(value: Value) -> Self {
        Self {
            data: Some(value),
            broadcast: Vec::new(),
        }
    }

    pub fn broadcast_event(value: Value) -> Self {
        Self {
            data: None,
            broadcast: vec![value],
        }
    }

    #[must_use]
    pub fn with_broadcast(mut self, value: Value) -> Self {
        self.broadcast.push(value);
        self
    }
}

/// Boxed future returned by [`HostCommands::dispatch`]. The host owns any
/// session/state borrows it needs; the future must be `'static` so the bridge
/// can await it from a WebSocket task.
pub type HostFuture = Pin<Box<dyn Future<Output = Result<HostReply, String>> + Send + 'static>>;

/// The seam the server lane implements: route phone commands to the live CLI
/// session or to a [`SessionPool`] child.
///
/// The host is expected to be the same object that feeds host events into the
/// bridge. For the parent mirror that means adapting the in-process
/// `ExtensionContext`/command context exactly as the JS `PhoneParentSessionWorker`
/// does (`sendUserMessage`, `abort`, `compact`, `setModel`, `setThinkingLevel`,
/// `commandCtx.reload`, stats/tree/list helpers). Parallel sessions are routed
/// through [`SessionPool::request`] / [`SessionPool::send_command`].
pub trait HostCommands: Send + Sync + 'static {
    fn dispatch(&self, command: ForwardedCommand) -> HostFuture;
}

/// Adapter for closures/async blocks, handy in tests and small hosts.
pub struct FnHostCommands<F>(pub F);

impl<F, Fut> HostCommands for FnHostCommands<F>
where
    F: Fn(ForwardedCommand) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<HostReply, String>> + Send + 'static,
{
    fn dispatch(&self, command: ForwardedCommand) -> HostFuture {
        Box::pin((self.0)(command))
    }
}

/// Parse a phone client line into a [`PhoneCommand`].
///
/// Accepts the client's `{kind:...}` envelopes. A bare `{type:...}` command
/// object is also accepted so the server lane and tests can drive the seam
/// without wrapping it.
pub fn parse_client_message(value: &Value) -> Result<PhoneCommand, String> {
    match value.get("kind").and_then(Value::as_str) {
        None => parse_rpc_command(value),
        Some("rpc") => {
            let command = value
                .get("command")
                .ok_or_else(|| "rpc message is missing its command object".to_owned())?;
            parse_rpc_command(command)
        }
        Some("local-command") => parse_local_command(value.get("command")),
        Some("refresh") => Ok(PhoneCommand::Refresh),
        Some("load-earlier-messages") => Ok(PhoneCommand::LoadEarlierMessages {
            before: value
                .get("before")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok()),
            count: value
                .get("count")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok()),
        }),
        Some("session-select") => Ok(PhoneCommand::SessionSelect {
            session_id: value
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| "session-select requires sessionId".to_owned())?
                .to_owned(),
        }),
        Some("session-spawn") => Ok(PhoneCommand::SessionSpawn {
            session_file: value
                .get("sessionFile")
                .and_then(Value::as_str)
                .map(str::to_owned),
            cwd: value
                .get("workspace")
                .or_else(|| value.get("cwd"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_owned),
        }),
        Some("session-parent-new") => Ok(PhoneCommand::SessionParentNew),
        Some(other) => Err(format!("Unsupported client message kind: {other}")),
    }
}

pub(super) fn parse_local_command(command: Option<&Value>) -> Result<PhoneCommand, String> {
    match command {
        Some(Value::String(text)) if text == "reload" => Ok(PhoneCommand::Reload),
        Some(Value::Object(object)) => {
            if object.get("type").and_then(Value::as_str) == Some("reload") {
                Ok(PhoneCommand::Reload)
            } else {
                Ok(PhoneCommand::Raw {
                    command: Value::Object(object.clone()),
                })
            }
        }
        _ => Err("Unsupported local command.".to_owned()),
    }
}

pub(super) fn parse_rpc_command(value: &Value) -> Result<PhoneCommand, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "rpc command must be a JSON object".to_owned())?;
    let command_type = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "rpc command is missing its type".to_owned())?;

    match command_type {
        "prompt" => Ok(PhoneCommand::Prompt {
            message: object
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            images: object
                .get("images")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            streaming_behavior: match object.get("streamingBehavior").and_then(Value::as_str) {
                Some("steer") => Some("steer".to_owned()),
                Some("followUp") => Some("followUp".to_owned()),
                _ => None,
            },
        }),
        "abort" => Ok(PhoneCommand::Abort),
        "set_model" => Ok(PhoneCommand::SetModel {
            provider: object
                .get("provider")
                .and_then(Value::as_str)
                .ok_or_else(|| "set_model requires provider".to_owned())?
                .to_owned(),
            model_id: object
                .get("modelId")
                .and_then(Value::as_str)
                .ok_or_else(|| "set_model requires modelId".to_owned())?
                .to_owned(),
        }),
        "set_thinking_level" => Ok(PhoneCommand::SetThinkingLevel {
            level: object
                .get("level")
                .and_then(Value::as_str)
                .ok_or_else(|| "set_thinking_level requires level".to_owned())?
                .to_owned(),
        }),
        "compact" => Ok(PhoneCommand::Compact {
            custom_instructions: object
                .get("customInstructions")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        "reload" => Ok(PhoneCommand::Reload),
        "get_session_stats" | "stats" => Ok(PhoneCommand::GetSessionStats),
        "phone_get_tree" | "tree" => Ok(PhoneCommand::PhoneGetTree),
        "fork" => Ok(PhoneCommand::Fork {
            entry_id: object
                .get("entryId")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        "phone_list_sessions" | "session_list" => Ok(PhoneCommand::PhoneListSessions {
            include_subagents: object
                .get("includeSubagents")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        "new_session" => Ok(PhoneCommand::NewSession {
            parent_session: object
                .get("parentSession")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        "switch_session" => Ok(PhoneCommand::SwitchSession {
            session_path: object
                .get("sessionPath")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }),
        "set_session_name" => Ok(PhoneCommand::SetSessionName {
            name: object
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }),
        _ => Ok(PhoneCommand::Raw {
            command: Value::Object(object.clone()),
        }),
    }
}

pub(super) fn client_request_id(value: &Value) -> Option<String> {
    value
        .get("id")
        .and_then(Value::as_str)
        // The relay correlates `extension_ui_response` through the envelope's
        // `requestId` because the command `id` must keep addressing the
        // dialog inside the session.
        .or_else(|| value.get("requestId").and_then(Value::as_str))
        .or_else(|| {
            value
                .get("command")
                .and_then(|command| command.get("id"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned)
}

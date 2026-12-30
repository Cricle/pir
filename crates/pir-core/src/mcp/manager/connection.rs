use super::*;

impl ServerConnection {
    /// The current readiness, resolving the two lazy transitions:
    /// `Ready -> Stale` when the client was replaced or a
    /// `tools/list_changed` arrived since the recorded discovery, and
    /// `Failed -> Idle` once the failure backoff elapsed.
    pub(in crate::mcp) fn readiness(&self) -> ServerReadiness {
        let state = ServerReadiness::from_code(self.readiness.load(Ordering::SeqCst));
        match state {
            ServerReadiness::Ready if !self.ready_is_current() => {
                let _ = self.readiness.compare_exchange(
                    ServerReadiness::Ready.code(),
                    ServerReadiness::Stale.code(),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                ServerReadiness::Stale
            }
            ServerReadiness::Failed if !self.failure_backoff_active() => {
                let _ = self.readiness.compare_exchange(
                    ServerReadiness::Failed.code(),
                    ServerReadiness::Idle.code(),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                ServerReadiness::Idle
            }
            state => state,
        }
    }

    /// Whether the recorded discovery still matches the live client and the
    /// notification generation (the readiness cache key).
    pub(in crate::mcp) fn ready_is_current(&self) -> bool {
        if self.ready_client_instance.load(Ordering::SeqCst)
            != self.client_instance.load(Ordering::SeqCst)
        {
            return false;
        }
        let invalidation = self
            .ready_invalidation
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match invalidation.as_ref() {
            Some(invalidation) => {
                invalidation.tools_generation() == self.ready_generation.load(Ordering::SeqCst)
            }
            None => false,
        }
    }

    /// Whether the cached failure still suppresses retries.
    pub(in crate::mcp) fn failure_backoff_active(&self) -> bool {
        self.readiness_failure
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|failure| Instant::now() < failure.retry_after)
    }

    /// The cached failure while its backoff is active.
    pub(in crate::mcp) fn failure_backoff_error(&self) -> Option<McpError> {
        let failure = self
            .readiness_failure
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match failure.as_ref() {
            Some(failure) if Instant::now() < failure.retry_after => Some(failure.error.clone()),
            _ => None,
        }
    }

    /// Enter `Discovering`; the drop guard restores `Stale` when the
    /// discovery future is cancelled before it records `Ready`/`Failed`.
    pub(in crate::mcp) fn begin_discovery(&self) -> DiscoveryGuard<'_> {
        self.readiness
            .store(ServerReadiness::Discovering.code(), Ordering::SeqCst);
        DiscoveryGuard { connection: self }
    }

    /// Record a successful `tools/list`: the cache key becomes
    /// `(client instance, generation)` and the state `Ready`.
    pub(in crate::mcp) fn mark_ready(&self, client: &McpClient, generation: u64) {
        let invalidation = Arc::clone(client.discovery_invalidation());
        *self
            .ready_invalidation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(invalidation);
        self.ready_generation.store(generation, Ordering::SeqCst);
        self.ready_client_instance
            .store(client.instance_id(), Ordering::SeqCst);
        *self
            .readiness_failure
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.readiness
            .store(ServerReadiness::Ready.code(), Ordering::SeqCst);
    }

    /// Record a failed discovery and start its bounded retry backoff.
    pub(in crate::mcp) fn mark_failed(&self, error: McpError) {
        *self
            .ready_invalidation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .readiness_failure
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ReadinessFailure {
            error,
            retry_after: Instant::now() + READINESS_FAILURE_BACKOFF,
        });
        self.readiness
            .store(ServerReadiness::Failed.code(), Ordering::SeqCst);
    }

    /// Forget the cached readiness AND the failure backoff (connection
    /// dropped, reconnected, or disconnected by a config change).
    pub(in crate::mcp) fn reset_readiness(&self) {
        *self
            .ready_invalidation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .readiness_failure
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.readiness
            .store(ServerReadiness::Idle.code(), Ordering::SeqCst);
    }

    /// Mark this connection as detached from the manager (see
    /// [`ServerConnection::detached`]): it must never open another transport.
    /// [`McpManager::disconnect`] calls this under the `connections` map lock,
    /// before the removal, so no observer can obtain a fresh connection for
    /// the name while this object is still reconnectable; the shutdown paths
    /// ([`ServerConnection::shutdown`]) call it as the transport closes.
    pub(in crate::mcp) fn detach(&self) {
        self.detached.store(true, Ordering::SeqCst);
    }

    /// The live client, connecting lazily with HTTP retry backoff (upstream
    /// `getClient` / `open`).
    ///
    /// A DETACHED connection (see [`ServerConnection::detached`]) never
    /// reconnects: it is out of the manager's map, so a transport opened here
    /// would use the replaced or removed entry's config and no manager path
    /// (`McpManager::shutdown` included) could stop it. The check runs at
    /// entry — covering every reconnect, `call_tool`'s post-drop retry
    /// included — and again before each connect attempt and before its client
    /// is installed.
    ///
    /// The slot mutex is never held across the connect's retry/backoff waits
    /// or a `close()`: one caller takes the `connecting` token and performs
    /// the connect, while concurrent callers wait for `settled` and re-check
    /// the slot. Callers therefore observe the finished connect (or retry
    /// after a failure) instead of serializing behind an unreachable server,
    /// and `drop_client` / `disconnect` stay responsive.
    pub(in crate::mcp) async fn get_client(&self) -> Result<Arc<McpClient>, McpError> {
        loop {
            if self.detached.load(Ordering::SeqCst) || self.shutting_down.load(Ordering::SeqCst) {
                return Err(McpError::ConnectionClosed);
            }
            // Subscribe BEFORE inspecting the slot: a watch receiver observes
            // a version bump that happened after this point even if it only
            // awaits later, so a completion cannot be slept through.
            let mut settled = self.settled.subscribe();
            // Clone the live client out of the slot and release the slot lock
            // BEFORE probing its transport: `transport_is_closed` awaits the
            // client's own service lock, and holding the slot across that
            // await would stall `drop_client` (which needs the slot) for as
            // long as the service lock is busy.
            let installed = self.client.lock().await.clone();
            let dead = match installed.as_ref() {
                // A live transport: only return a client that is still the
                // installed one (a concurrent close may have taken this
                // session out of the slot while the probe ran); a replacement
                // is re-examined by the next loop iteration.
                Some(client) if !client.transport_is_closed().await => {
                    if self.slot_holds(client).await {
                        return Ok(Arc::clone(client));
                    }
                    continue;
                }
                // The transport dropped (server exit, closed HTTP stream):
                // release the dead session before reconnecting.
                Some(_) => true,
                None => false,
            };
            let closing = self.closing.load(Ordering::SeqCst);
            if dead {
                // The close runs outside the slot lock (the client bounds it by
                // `CLOSE_TIMEOUT`). Only the dead client this loop probed is
                // released: the identity check and the take share one slot
                // lock (`drop_client_if`), so a replacement installed by a
                // concurrent reconnect can never be torn down here.
                if let Some(client) = installed.as_ref() {
                    self.drop_client_if(client).await;
                }
                continue;
            }
            if closing {
                // A concurrent close owns the previous session; start no
                // connect over it and wait for the close to settle.
                let _ = settled.changed().await;
                continue;
            }
            if self
                .connecting
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                // Another caller owns the single-flight connect: wait for it
                // to settle, then re-check the installed client (or retry).
                let _ = settled.changed().await;
                continue;
            }
            let flight = ConnectFlight { connection: self };
            // Boxed as a `dyn Future + Send` so this extra future layer does
            // not deepen the caller's generator type (the RPC dispatch future
            // already sits close to rustc's auto-trait recursion limit); the
            // allocation happens once per actual connect, not per call.
            let connect: std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<Arc<McpClient>, McpError>> + Send + '_>,
            > = Box::pin(self.connect_single_flight());
            let result = connect.await;
            drop(flight);
            return result;
        }
    }

    /// Whether `client` is still the one installed in the slot. One short
    /// slot-lock acquisition, never held across an await: the transport probe
    /// and the close both run with the lock released (see
    /// [`ServerConnection::get_client`]).
    pub(in crate::mcp) async fn slot_holds(&self, client: &Arc<McpClient>) -> bool {
        self.client
            .lock()
            .await
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, client))
    }

    /// The connect body of [`ServerConnection::get_client`], run by the one
    /// caller holding the `connecting` token. Holds the slot mutex only to
    /// install the client; the retry delays and transport connects run
    /// without it.
    pub(in crate::mcp) async fn connect_single_flight(&self) -> Result<Arc<McpClient>, McpError> {
        if self.detached.load(Ordering::SeqCst) || self.shutting_down.load(Ordering::SeqCst) {
            return Err(McpError::ConnectionClosed);
        }
        // The epoch this connect runs under. `shutdown` bumps it before the
        // drain, so an install that started under an older epoch is refused
        // (see the install site): that closes the window where a transport was
        // already opening when the teardown began, which the flag alone misses
        // because the flag is only read before the attempt.
        let epoch = self.shutdown_epoch.load(Ordering::SeqCst);
        let entry = self.entry.read().await.clone();
        let retries: Vec<u64> = match &entry.config {
            McpServerConfig::Http(_) => CONNECT_RETRY_DELAYS_MS.to_vec(),
            McpServerConfig::Stdio(_) => Vec::new(),
        };
        // v1.8.0 `auto` for a stdio server (upstream runtime.ts:355-400): a
        // child process cannot be retried in place, so a server that *answered*
        // `initialize` with the stateless rejection is started once more with
        // that revision. Never after a timeout — such a server simply ignored
        // a request it does not know. A configured `protocol` is honored as
        // written and never flipped.
        let restart_protocol = match (&entry.config, entry.config.base().protocol) {
            (McpServerConfig::Stdio(_), None) => {
                Some(crate::config::mcp::McpProtocolMode::Stateless)
            }
            _ => None,
        };
        let mut override_protocol: Option<crate::config::mcp::McpProtocolMode> = None;
        let mut restarted = false;
        self.set_state(ConnectionState::Connecting);
        self.log
            .write_event(&entry.name, &format!("connecting ({})", source_of(&entry)));
        // The loop only exits through `break error`, so the failure it reports
        // is always the one that ended the last attempt — no sentinel state is
        // needed and nothing below has to re-establish "there was a failure".
        // The stateless restart cannot ride on `continue`ing a retry
        // iterator: a stdio server has no retries, so the iterator was spent
        // and the loop ran once, logged the retry, then fell through to
        // `Failed`. The restart is its own slot — reachable only from the
        // rejection arm, never from an ordinary transient failure.
        let mut restart_slot_available = restart_protocol.is_some();
        let mut attempt_index = 0usize;
        let error: McpError = loop {
            // Attempt N sleeps for `retries[N-1]`, exactly as
            // `once(0).chain(retries).enumerate()` did: the first attempt has no
            // delay, then one per entry.
            let delay = attempt_index
                .checked_sub(1)
                .and_then(|index| retries.get(index))
                .copied()
                .unwrap_or(0);
            let attempt = attempt_index;
            attempt_index += 1;
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            if self.detached.load(Ordering::SeqCst) || self.shutting_down.load(Ordering::SeqCst) {
                return Err(McpError::ConnectionClosed);
            }
            // Every attempt starts with no diagnostics of its own (upstream
            // `open()`: `this.stderrTail = undefined`).
            *self
                .stderr_tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            match self.connect_once(&entry, override_protocol).await {
                Ok(client) => {
                    let installed = {
                        let mut slot = self.client.lock().await;
                        // The epoch check closes the in-flight window: a
                        // teardown that began while this transport was opening
                        // bumped it, so the client is refused (and closed
                        // below) instead of reaching the state `Connected`.
                        let teardown_landed = self.shutdown_epoch.load(Ordering::SeqCst) != epoch;
                        if self.detached.load(Ordering::SeqCst)
                            || self.shutting_down.load(Ordering::SeqCst)
                            || teardown_landed
                        {
                            false
                        } else {
                            *slot = Some(client.clone());
                            // A new client invalidates every readiness record
                            // made against the previous one (reconnect).
                            self.client_instance
                                .store(client.instance_id(), Ordering::SeqCst);
                            self.set_state(ConnectionState::Connected);
                            true
                        }
                    };
                    if !installed {
                        // A disconnect/shutdown landed while the transport was
                        // opening: do not leave that child behind.
                        client.close().await;
                        return Err(McpError::ConnectionClosed);
                    }
                    self.log.write_event(&entry.name, "connected");
                    return Ok(client);
                }
                Err(error) => {
                    let transient = match &error {
                        McpError::Http { status, .. } => http::is_transient_status(*status),
                        McpError::ConnectionClosed => true,
                        // Only reset-class transport failures are transient;
                        // DNS/connect/timeout failures carry their cause and
                        // are not retried.
                        McpError::Transport(message) => {
                            http::is_transient_transport_message(message)
                        }
                        _ => false,
                    };
                    if !transient {
                        // A stateless rejection of `initialize` gets one
                        // restart with that revision before the failure is
                        // final (upstream's `restart` arm, runtime.ts:372-380).
                        let stateless_rejection = matches!(
                            (&entry.config, &error),
                            (McpServerConfig::Stdio(_), McpError::Server { code, .. })
                                if STATELESS_ERROR_CODES.contains(code)
                        );
                        if stateless_rejection && !restarted && restart_slot_available {
                            if let Some(protocol) = restart_protocol {
                                restarted = true;
                                restart_slot_available = false;
                                override_protocol = Some(protocol);
                                self.log.write_event(
                                    &entry.name,
                                    "initialize was rejected; retrying with the stateless revision",
                                );
                                continue;
                            }
                        }
                        break error;
                    }
                    // A transient failure keeps the retry ladder going while attempts
                    // remain: `retries.len() + 1` total, the first with no
                    // delay. The stateless slot is not a retry — it belongs to
                    // the rejection arm above, which still holds it.
                    if attempt_index > retries.len() {
                        break error;
                    }
                    // A stdio server has no retries, so a transient failure is
                    // final for it even while its restart slot is unspent.
                    if matches!(entry.config, McpServerConfig::Stdio(_)) {
                        break error;
                    }
                }
            }
        };
        // An OAuth or `auth: { provider }` server that rejected the (possibly
        // absent) bearer token needs a sign-in; the connection reports it as
        // such instead of the raw 401 (upstream `connectFailed` ->
        // `needsSignIn`/`markNeedsAuth`, runtime.ts:437-446). The remedy comes
        // off the config: `/mcp` for OAuth, `/login <provider>` for a
        // provider token (runtime.ts:77-80).
        if crate::mcp::oauth::has_sign_in_remedy(&entry.config)
            && crate::mcp::oauth::is_authorization_required(&error)
        {
            let sign_in =
                crate::mcp::oauth::sign_in_required_message_for(&entry.config, &entry.name);
            self.set_state(ConnectionState::NeedsAuth {
                message: sign_in.clone(),
            });
            self.log.write_event(&entry.name, &sign_in);
            return Err(match crate::mcp::oauth::auth_provider(&entry.config) {
                Some(provider) => McpError::ProviderLoginRequired {
                    server: entry.name.clone(),
                    provider: provider.to_owned(),
                },
                None => McpError::LoginRequired {
                    server: entry.name.clone(),
                },
            });
        }
        let stderr = self
            .stderr_tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // A server that died during `initialize` usually says why on stderr
        // (and always says it through its exit status, folded into the tail by
        // `connect_once`). The state message keeps the FIRST tail line inline
        // so a one-line consumer (`/mcp`, the startup warning) names the cause;
        // `mcp.log` keeps the whole bounded tail.
        let (message, log_message) = match stderr {
            Some(stderr) => {
                let tail = stderr_tail_chars(&stderr, STDERR_TAIL_CHARS);
                let first = tail
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or("")
                    .trim();
                let message = if first.is_empty() {
                    format!("MCP server \"{}\" failed to connect: {}", entry.name, error)
                } else {
                    format!(
                        "MCP server \"{}\" failed to connect: {} ({first})",
                        entry.name, error
                    )
                };
                (
                    message,
                    format!(
                        "MCP server \"{}\" failed to connect: {}\n{}",
                        entry.name, error, tail
                    ),
                )
            }
            None => {
                let message = format!("MCP server \"{}\" failed to connect: {}", entry.name, error);
                (message.clone(), message)
            }
        };
        self.set_state(ConnectionState::Failed {
            error: message.clone(),
        });
        self.log.write_event(&entry.name, &log_message);
        Err(error)
    }

    /// The current client, if one is connected (never connects; the
    /// notification drain must not start a server).
    pub(in crate::mcp) async fn current_client(&self) -> Option<Arc<McpClient>> {
        self.client.lock().await.clone()
    }

    pub(in crate::mcp) async fn connect_once(
        &self,
        entry: &McpServerEntry,
        override_protocol: Option<crate::config::mcp::McpProtocolMode>,
    ) -> Result<Arc<McpClient>, McpError> {
        let timeout = Duration::from_millis(entry.timeout_ms());
        let client = match &entry.config {
            McpServerConfig::Stdio(config) => {
                let options = stdio_options(config, &self.cwd, entry)?;
                // Spawn first, connect second: a handshake that fails still
                // leaves the server's stderr reachable for the failure
                // message (upstream runtime.ts `connectOnce`'s stderrTail).
                let connection =
                    crate::mcp::stdio::spawn(options, Some(Arc::clone(&self.log)), &entry.name)?;
                let tail = Arc::clone(&connection.stderr_tail);
                let exit_status = Arc::clone(&connection.exit_status);
                // v1.8.0 `protocol`: the entry's policy reaches the handshake.
                let client_options = McpClientOptions {
                    protocol: override_protocol
                        .unwrap_or_else(|| config.base.protocol.unwrap_or_default()),
                    ..McpClientOptions::default()
                };
                let result = McpClient::connect_stdio_spawned_with_options(
                    connection,
                    timeout,
                    client_options,
                )
                .await;
                let tail = {
                    let bytes = tail
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    String::from_utf8_lossy(&bytes).trim().to_string()
                };
                // A server that exited during `initialize` says why through
                // its exit status even when it wrote nothing to stderr; fold
                // it into the connect-failure tail so the startup warning and
                // `mcp.log` name the cause instead of "connection closed".
                let tail = match (
                    tail.is_empty(),
                    exit_status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone(),
                ) {
                    (true, Some(status)) => status,
                    (false, Some(status)) => format!("{tail}\n{status}"),
                    (_, None) => tail,
                };
                *self
                    .stderr_tail
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    (!tail.is_empty()).then_some(tail);
                result?
            }
            McpServerConfig::Http(config) => {
                let headers = resolve_headers(config, entry)?;
                // `auth: { provider }` sends that pi provider's current token
                // (upstream `modelRegistry.getApiKeyForProvider`); every other
                // server carries the stored OAuth bearer token, refreshed when
                // it is about to expire (upstream `createMcpAuthProvider`).
                let auth_token = match config.auth.as_ref() {
                    Some(auth) => self.provider_token(&auth.provider).await,
                    None => self.resolve_oauth_token(config, entry).await,
                };
                *self
                    .last_auth_token
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = auth_token.clone();
                // v1.8.0 `protocol`: the entry's policy reaches the handshake
                // on the HTTP transport too.
                let client_options = McpClientOptions {
                    protocol: config.base.protocol.unwrap_or_default(),
                    ..McpClientOptions::default()
                };
                McpClient::connect_http_with_auth_and_options(
                    config.url.clone(),
                    headers,
                    auth_token,
                    timeout,
                    client_options,
                )
                .await?
            }
        };
        Ok(Arc::new(client))
    }

    /// The current token of the pi provider a server's `auth` names, resolved
    /// through the normal credential chain
    /// ([`crate::ai::auth::resolve::resolve_provider_token`]: a stored OAuth
    /// credential with the flow's locked refresh, a stored api key, then the
    /// provider's `models.json` key and environment keys) on every call, so a
    /// provider refresh applies without MCP storing a copy (upstream
    /// `providerToken: async (provider) => modelRegistry?.getApiKeyForProvider(provider)`,
    /// runtime.ts:196-199).
    ///
    /// Resolution failures leave the connection without a token (the server's
    /// 401 then reports the provider sign-in) and are logged for diagnosis.
    pub(in crate::mcp) async fn provider_token(&self, provider: &str) -> Option<String> {
        match crate::ai::auth::resolve::resolve_provider_token(&self.agent_dir, provider).await {
            Ok(token) => token,
            Err(error) => {
                self.log.write_event(
                    &self.name,
                    &format!(
                        "could not resolve the {provider} provider token: {}",
                        error.user_message()
                    ),
                );
                None
            }
        }
    }

    /// Resolve the provider token again after the server rejected it with a
    /// 401, refreshing a stored OAuth credential even when it has not reached
    /// `expires` (the server can revoke it early). Returns the token to retry
    /// with, or `None` when the provider has nothing newer to offer — the user
    /// then has to sign in (upstream `authProvider` has no provider-token
    /// refresh path; this is the local equivalent of the OAuth `onUnauthorized`
    /// refresh, scoped to the provider credential).
    pub(in crate::mcp) async fn refresh_provider_token(
        &self,
        provider: &str,
        rejected: Option<&str>,
    ) -> Option<String> {
        match crate::ai::auth::resolve::refresh_provider_token_after_rejection(
            &self.agent_dir,
            provider,
            rejected,
        )
        .await
        {
            Ok(token) => token,
            Err(error) => {
                self.log.write_event(
                    &self.name,
                    &format!(
                        "could not refresh the {provider} provider token: {}",
                        error.user_message()
                    ),
                );
                None
            }
        }
    }

    /// The stored OAuth access token for an OAuth-capable HTTP server
    /// (upstream `usesOAuth` + `createMcpAuthProvider().token`). Servers with
    /// an `Authorization` header or an `auth` provider are left untouched;
    /// resolution failures fall through to the stored (or absent) token.
    pub(in crate::mcp) async fn resolve_oauth_token(
        &self,
        config: &crate::config::mcp::McpHttpServerConfig,
        entry: &McpServerEntry,
    ) -> Option<String> {
        let url = crate::mcp::oauth::oauth_server_url(&entry.config)?;
        let settings =
            crate::mcp::oauth::McpOAuthSettings::from_config(config, &entry.name).ok()?;
        let store = self.oauth.for_server(&entry.name, url);
        crate::mcp::oauth::resolve_access_token(&store, &settings, url).await
    }

    /// Refresh the OAuth tokens after a 401 (upstream transport
    /// `onUnauthorized` -> `refresh`). Returns whether a fresh token is now
    /// stored for the next connection.
    pub(in crate::mcp) async fn renew_oauth_token(&self) -> bool {
        let entry = self.entry.read().await.clone();
        let McpServerConfig::Http(config) = &entry.config else {
            return false;
        };
        let Some(url) = crate::mcp::oauth::oauth_server_url(&entry.config) else {
            return false;
        };
        let Ok(settings) = crate::mcp::oauth::McpOAuthSettings::from_config(config, &entry.name)
        else {
            return false;
        };
        let store = self.oauth.for_server(&entry.name, url);
        let stale = self
            .last_auth_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match crate::mcp::oauth::refresh_access_token(&store, &settings, url, stale.as_deref())
            .await
        {
            Ok(token) => {
                *self
                    .last_auth_token
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(token);
                true
            }
            Err(_) => false,
        }
    }

    /// Re-authorize after a SCOPE challenge (`insufficient_scope`).
    ///
    /// A token refresh cannot widen a grant (RFC 6749 §6: a refresh may only
    /// narrow the scope), so the plain [`Self::renew_oauth_token`] path is
    /// guaranteed to fail again on the same server answer. The step-up runs the
    /// authorization-code flow instead with the challenged scopes merged onto
    /// the granted ones (`step_up_scope`, upstream `stepUpScope`), which is
    /// what [`crate::mcp::oauth::sign_in`] does when handed a challenge whose
    /// `error` is `insufficient_scope` (it also skips the futile refresh).
    ///
    /// Headless by design: the prompt renders the authorization URL to the
    /// server's MCP log and opens the system browser, then waits for the
    /// loopback callback (there is no terminal to paste a redirect URL into —
    /// the same contract as the CLI's non-interactive prompt). The wait is
    /// bounded by [`STEP_UP_TIMEOUT`] and the caller's abort signal.
    /// Returns whether a fresh token is now stored.
    pub(in crate::mcp) async fn step_up_oauth_token(
        &self,
        challenge: &crate::mcp::oauth::OAuthChallenge,
        signal: Option<&pir_ai_types::AbortSignal>,
    ) -> bool {
        let entry = self.entry.read().await.clone();
        let McpServerConfig::Http(config) = &entry.config else {
            return false;
        };
        let Some(url) = crate::mcp::oauth::oauth_server_url(&entry.config) else {
            return false;
        };
        let Ok(settings) = crate::mcp::oauth::McpOAuthSettings::from_config(config, &entry.name)
        else {
            return false;
        };
        let store = self.oauth.for_server(&entry.name, url);
        // A scope challenge is what the transport classified this as; make it
        // explicit so `sign_in` merges the granted scope and skips the refresh
        // even when the server omitted the `error` parameter from its
        // `WWW-Authenticate` header.
        let mut challenge = challenge.clone();
        challenge.error = Some("insufficient_scope".to_owned());
        let escalated = if let Some(granted) = store.tokens().await.and_then(|tokens| tokens.scope)
        {
            crate::mcp::oauth::step_up_scope(Some(&granted), challenge.scope.as_deref())
                .or(challenge.scope.clone())
        } else {
            challenge.scope.clone()
        };
        self.log.write_event(
            &entry.name,
            &format!(
                "authorization requires more scope ({}); starting a step-up sign-in",
                escalated.as_deref().unwrap_or("unknown")
            ),
        );
        let prompt = StepUpSignInPrompt {
            log: Arc::clone(&self.log),
            server: entry.name.clone(),
        };
        let sign_in = crate::mcp::oauth::sign_in(
            &store,
            &settings,
            url,
            Some(&challenge),
            &prompt,
            STEP_UP_TIMEOUT,
        );
        let authorized = match signal {
            Some(signal) => tokio::select! {
                result = sign_in => result.is_ok(),
                () = signal.cancelled() => false,
            },
            None => sign_in.await.is_ok(),
        };
        if authorized {
            let token = store.tokens().await.map(|tokens| tokens.access_token);
            *self
                .last_auth_token
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = token;
        } else {
            self.log.write_event(
                &entry.name,
                "scope step-up sign-in did not complete; run `/mcp login` to authorize",
            );
        }
        authorized
    }

    /// Call one tool, retrying once on a dropped/expired session (upstream
    /// `withClient`).
    pub(in crate::mcp) async fn call_tool(
        &self,
        tool: &str,
        arguments: &JsonValue,
        signal: Option<&pir_ai_types::AbortSignal>,
    ) -> Result<CallToolResult, McpError> {
        for attempt in 0..2 {
            // Check before every dispatch (upstream `StreamableHttpTransport`
            // checks its per-request signal before each `authorizedFetch`
            // attempt, #10598): a call that was cancelled or timed out while
            // waiting here — for example on the shared OAuth refresh below —
            // must not be dispatched once that wait returns.
            if signal.is_some_and(pir_ai_types::AbortSignal::is_aborted) {
                return Err(McpError::Aborted);
            }
            let client = self.get_client().await?;
            // Re-check right before the request itself: connecting may have
            // taken as long as the explicit wait this gate exists for.
            if signal.is_some_and(pir_ai_types::AbortSignal::is_aborted) {
                return Err(McpError::Aborted);
            }
            match client.call_tool_with_signal(tool, arguments, signal).await {
                Ok(result) => return Ok(result),
                // The caller gave up mid-flight: the request was cancelled on
                // the server (`notifications/cancelled`) and must not be
                // retried on a fresh connection.
                Err(error @ McpError::Aborted) => return Err(error),
                // `SessionExpired` is kept for upstream parity
                // (`McpSessionExpiredError`); rmcp transparently recovers
                // expired sessions (`session_recovery_timeout`), so pir never
                // constructs it and this arm is exercised via
                // `ConnectionClosed`.
                Err(error @ McpError::SessionExpired) => {
                    // The server no longer knows the session (restart,
                    // deploy), so it did not run the request: retry once on a
                    // fresh connection.
                    self.drop_client_if(&client).await;
                    if attempt == 1 {
                        return Err(error);
                    }
                }
                // The response channel closed after the request was sent
                // (server exit, dropped transport). The request may already
                // have run server-side, so a retry could duplicate a
                // side-effecting tool: release the dead client (letting the
                // NEXT call reconnect) and report the original error.
                Err(error @ McpError::ConnectionClosed) => {
                    tracing::warn!(
                        server = %self.name,
                        tool,
                        "MCP connection closed mid-call; the tool result is unknown and the call is not retried"
                    );
                    self.drop_client_if(&client).await;
                    return Err(error);
                }
                // A 401/403 bearer challenge. An `auth: { provider }` server
                // sends a provider token, not an OAuth grant: a 401 re-reads
                // that provider's CURRENT token and retries once on a fresh
                // connection (the token is attached when the transport is
                // built), never starting an OAuth flow. A scope challenge
                // (`insufficient_scope`) cannot be satisfied by a refresh —
                // RFC 6749 §6 lets a refresh narrow scopes, never widen them —
                // so it re-authorizes through the step-up flow with the
                // challenged scopes merged onto the granted ones. Everything
                // else refreshes the stored tokens; without a usable refresh
                // token the server needs a fresh sign-in. Non-OAuth servers
                // keep their original error.
                Err(error) if crate::mcp::oauth::is_authorization_required(&error) => {
                    let (auth_provider, oauth_capable, server_name) = {
                        let entry = self.entry.read().await;
                        (
                            crate::mcp::oauth::auth_provider(&entry.config).map(str::to_owned),
                            crate::mcp::oauth::oauth_server_url(&entry.config).is_some(),
                            entry.name.clone(),
                        )
                    };
                    if let Some(provider) = auth_provider {
                        // Only a 401 is a stale/missing provider token; a 403
                        // scope challenge is the OAuth step-up case and must
                        // not be answered by re-reading a provider token.
                        if !crate::mcp::oauth::is_unauthorized(&error) {
                            return Err(error);
                        }
                        self.drop_client_if(&client).await;
                        if attempt == 1 {
                            // Upstream `markNeedsAuth` (runtime.ts:326): the
                            // provider's current token was already rejected, so
                            // the user must sign in to the provider.
                            let message = crate::mcp::oauth::sign_in_required_message_provider(
                                &server_name,
                                &provider,
                            );
                            self.set_state(ConnectionState::NeedsAuth {
                                message: message.clone(),
                            });
                            self.log.write_event(&server_name, &message);
                            return Err(McpError::ProviderLoginRequired {
                                server: server_name,
                                provider,
                            });
                        }
                        // Refresh the provider's credential BEFORE deciding the
                        // server needs a sign-in: a stored OAuth access token
                        // can be revoked while it still looks valid, and only a
                        // refresh can recover it. The re-resolution also picks
                        // up a `/login`/refresh that landed since the
                        // connection opened.
                        let rejected = self
                            .last_auth_token
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        match self
                            .refresh_provider_token(&provider, rejected.as_deref())
                            .await
                        {
                            Some(token) if Some(token.as_str()) != rejected.as_deref() => {
                                // Reconnect below reads the provider token
                                // again (now the refreshed credential); nothing
                                // is cached here.
                                self.log.write_event(
                                    &server_name,
                                    "the server rejected the provider token; refreshed it and reconnecting",
                                );
                                continue;
                            }
                            // No newer token: there is no OAuth refresh token,
                            // the refresh failed, or the provider returned the
                            // same value. Retrying cannot help, so the user
                            // must sign in to the provider.
                            _ => {
                                let message = crate::mcp::oauth::sign_in_required_message_provider(
                                    &server_name,
                                    &provider,
                                );
                                self.set_state(ConnectionState::NeedsAuth {
                                    message: message.clone(),
                                });
                                self.log.write_event(&server_name, &message);
                                return Err(McpError::ProviderLoginRequired {
                                    server: server_name,
                                    provider,
                                });
                            }
                        }
                    }
                    if !oauth_capable {
                        return Err(error);
                    }
                    let renewed = match authorization_challenge(&error) {
                        Some(challenge) if is_scope_challenge(&error, &challenge) => {
                            self.step_up_oauth_token(&challenge, signal).await
                        }
                        _ => self.renew_oauth_token().await,
                    };
                    if !renewed {
                        // Upstream `markNeedsAuth` (runtime.ts:326): a 401 the
                        // stored credentials cannot satisfy makes the state
                        // `needs-auth`, not `connected` with a stale error.
                        self.set_state(ConnectionState::NeedsAuth {
                            message: crate::mcp::oauth::sign_in_required_message(&server_name),
                        });
                        return Err(McpError::LoginRequired {
                            server: server_name,
                        });
                    }
                    self.drop_client_if(&client).await;
                    if attempt == 1 {
                        // The token was renewed but the retry still got a 401:
                        // the stored grant cannot satisfy the server. This is
                        // the same needs-auth terminal the `!renewed` branch
                        // above reports; falling out of the loop used to
                        // surface `ConnectionClosed` and leave the status
                        // "disconnected".
                        let message = crate::mcp::oauth::sign_in_required_message(&server_name);
                        self.set_state(ConnectionState::NeedsAuth {
                            message: message.clone(),
                        });
                        self.log.write_event(&server_name, &message);
                        return Err(McpError::LoginRequired {
                            server: server_name,
                        });
                    }
                }
                Err(other) => return Err(other),
            }
        }
        Err(McpError::ConnectionClosed)
    }

    /// Bump the settle generation, waking every caller waiting for a connect
    /// or close to finish (`watch` retains the bump until they observe it).
    pub(in crate::mcp) fn notify_settled(&self) {
        self.settled
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    /// Take `expected` out of the slot and close it only if it is still the
    /// installed client. Identity check and take happen under ONE slot-lock
    /// acquisition, so a replacement installed by a concurrent reconnect is
    /// never torn down by an older request's error path. A miss changes
    /// neither the slot nor the state and returns `false`.
    pub(in crate::mcp) async fn drop_client_if(&self, expected: &Arc<McpClient>) -> bool {
        let taken = {
            let mut slot = self.client.lock().await;
            if !slot
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, expected))
            {
                return false;
            }
            let taken = slot.take();
            if taken.is_some() {
                self.client_instance.store(0, Ordering::SeqCst);
                self.closing.store(true, Ordering::SeqCst);
            }
            self.set_state(ConnectionState::Disconnected { error: None });
            taken
        };
        let Some(client) = taken else {
            return false;
        };
        // The removed client's tool list is no longer authoritative; the
        // reconnect's discovery must list again (readiness invalidation). The
        // close runs outside the slot lock (bounded by `CLOSE_TIMEOUT`).
        self.reset_readiness();
        let _closing = ClosingGuard { connection: self };
        client.close().await;
        true
    }

    /// Take the live client out under the slot lock, mark the close in
    /// progress, and await `close()` — bounded by `CLOSE_TIMEOUT` inside the
    /// client — WITHOUT holding the slot lock. Callers re-check the slot
    /// while the close runs; the marker keeps them from starting the next
    /// connect over the still-closing session.
    pub(in crate::mcp) async fn drop_client(&self) {
        let taken = {
            let mut slot = self.client.lock().await;
            let taken = slot.take();
            if taken.is_some() {
                self.client_instance.store(0, Ordering::SeqCst);
                self.closing.store(true, Ordering::SeqCst);
            }
            self.set_state(ConnectionState::Disconnected { error: None });
            taken
        };
        let Some(client) = taken else {
            return;
        };
        // The previous client's tool list is no longer authoritative; the
        // reconnect's discovery must list again (readiness invalidation).
        self.reset_readiness();
        let _closing = ClosingGuard { connection: self };
        client.close().await;
    }

    /// Close the live client and mark the connection detached
    /// ([`ServerConnection::detached`]). [`McpManager::disconnect`] sets the
    /// flag itself, under the map lock (the ordering requirement lives
    /// there); this assignment covers `McpManager::shutdown`, whose drained
    /// connections are afterwards equally unreachable by every manager path,
    /// so a call still holding the `Arc` must not reopen a transport either.
    pub(in crate::mcp) async fn shutdown(&self) {
        self.detach();
        self.drop_client().await;
        self.reset_readiness();
        self.set_state(ConnectionState::Closed);
    }

    pub(in crate::mcp) fn set_state(&self, state: ConnectionState) {
        *self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.clone();
        // Mirror the transition for the synchronous `mcp_servers` prompt
        // section: one short std lock, never held across an await.
        self.mirror
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(self.name.clone(), state);
    }
}

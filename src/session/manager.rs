use super::*;

/// Converts the shared init error produced by the single-flight cache entry
/// back into a plain [`ConnectError`].
///
/// When several callers awaited the same failed connection attempt, only one
/// of them can take ownership of the error; the others receive a copy that
/// preserves the original message.
fn unwrap_shared_connect_error(error: Arc<ConnectError>) -> ConnectError {
    Arc::try_unwrap(error)
        .unwrap_or_else(|shared| ConnectError::from_shared_connection_error(&shared))
}

fn operation_command_flow(operation: SessionOperation) -> Result<CommandFlow, ConnectError> {
    match operation {
        SessionOperation::Command(command) => command.into_flow(),
        SessionOperation::Flow(flow) => flow.expand_multiline(),
    }
}

fn append_operation_steps(
    accumulated: &mut Vec<SessionOperationStepOutput>,
    mut attempt: SessionOperationOutput,
) {
    let offset = accumulated.len();
    for step in &mut attempt.steps {
        step.step_index += offset;
    }
    accumulated.extend(attempt.steps);
}

struct OperationAttemptError {
    error: SessionOperationExecutionError,
    client: Option<Arc<RwLock<SharedSshClient>>>,
}

struct RecordingScope<'client> {
    client: &'client mut SharedSshClient,
    previous: Option<SessionRecorder>,
}

impl Drop for RecordingScope<'_> {
    fn drop(&mut self) {
        self.client.recorder = self.previous.take();
    }
}

struct MaintenanceTaskGuard {
    inner: std::sync::Weak<ConnectionPoolInner>,
}

struct ConnectionIdleExpiry {
    idle_timeout: Duration,
}

impl<T> moka::Expiry<ConnectionCacheKey, CachedConnection<T>> for ConnectionIdleExpiry {
    fn expire_after_create(
        &self,
        _key: &ConnectionCacheKey,
        value: &CachedConnection<T>,
        _created_at: std::time::Instant,
    ) -> Option<Duration> {
        (!value.2).then_some(self.idle_timeout)
    }

    fn expire_after_read(
        &self,
        key: &ConnectionCacheKey,
        value: &CachedConnection<T>,
        read_at: std::time::Instant,
        _duration_until_expiry: Option<Duration>,
        _last_modified_at: std::time::Instant,
    ) -> Option<Duration> {
        self.expire_after_create(key, value, read_at)
    }

    fn expire_after_update(
        &self,
        key: &ConnectionCacheKey,
        value: &CachedConnection<T>,
        updated_at: std::time::Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        self.expire_after_create(key, value, updated_at)
    }
}

impl Drop for MaintenanceTaskGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            inner.maintenance_started.store(false, Ordering::SeqCst);
        }
    }
}

async fn invalidate_cache_client_if_current<T>(
    cache: &Cache<ConnectionCacheKey, CachedConnection<T>>,
    cache_key: &ConnectionCacheKey,
    failed_client: &Arc<T>,
) where
    T: Send + Sync + 'static,
{
    let failed_client = failed_client.clone();
    cache
        .entry_by_ref(cache_key)
        .and_compute_with(move |entry| {
            let should_remove = entry.as_ref().is_some_and(|entry| {
                let (_sender, current_client, _keep_alive) = entry.value();
                Arc::ptr_eq(current_client, &failed_client)
            });
            std::future::ready(if should_remove {
                moka::ops::compute::Op::Remove
            } else {
                moka::ops::compute::Op::Nop
            })
        })
        .await;
}

fn connection_cache_key(
    device_addr: &str,
    recorder: Option<&SessionRecorder>,
) -> ConnectionCacheKey {
    match recorder {
        Some(recorder) if recorder.shares_pool_by_level() => ConnectionCacheKey::Recorded {
            device_addr: device_addr.to_string(),
            level: recorder.level(),
        },
        Some(recorder) => ConnectionCacheKey::Recorder {
            device_addr: device_addr.to_string(),
            recorder_id: recorder.id(),
        },
        None => ConnectionCacheKey::Shared(device_addr.to_string()),
    }
}

fn limit_sender_to_one_command(pooled_sender: mpsc::Sender<CmdJob>) -> mpsc::Sender<CmdJob> {
    let (sender, mut receiver) = mpsc::channel::<CmdJob>(1);
    tokio::spawn(async move {
        if let Some(job) = receiver.recv().await
            && let Err(error) = pooled_sender.send(job).await
        {
            let _ = error
                .0
                .responder
                .send(Err(ConnectError::ConnectClosedError));
        }
    });
    sender
}

impl SshConnectionManager {
    /// Creates a new SSH connection manager with the default pool settings.
    pub fn new() -> Self {
        Self::with_pool_config(ConnectionPoolConfig::default())
    }

    /// Creates a new SSH connection manager with custom pool settings.
    ///
    /// Connection shutdown is owned by each connection's worker task: it
    /// gracefully closes the connection (running `before_disconnect` hooks
    /// and disconnecting SSH) once the last command sender is gone — i.e. the
    /// pool evicted its handle *and* no caller holds one. A connection that
    /// is still in use by a caller-held sender is therefore never closed
    /// underneath them by an idle eviction.
    pub fn with_pool_config(config: ConnectionPoolConfig) -> Self {
        let cache = Cache::builder()
            .max_capacity(config.max_connections)
            .expire_after(ConnectionIdleExpiry {
                idle_timeout: config.idle_timeout,
            })
            .build();

        // Pace pending-task maintenance well below the idle timeout so
        // evictions (and thus graceful shutdown) are observed promptly.
        let maintenance_period =
            (config.idle_timeout / 4).clamp(Duration::from_secs(1), Duration::from_secs(60));

        Self {
            inner: Arc::new(ConnectionPoolInner {
                live: Default::default(),
                cache,
                maintenance_started: AtomicBool::new(false),
                maintenance_period,
            }),
        }
    }

    /// Register an existing terminal outside the connection pool. Keep the returned guard alive.
    ///
    /// # Errors
    /// Returns [`live::LiveError::AlreadyAttached`] for a duplicate key or
    /// [`live::LiveError::Closed`] for a terminal that has stopped accepting requests.
    pub fn attach_live_session(
        &self,
        key: &str,
        session: live::LiveSharedSession,
    ) -> Result<live::Registration, live::LiveError> {
        if session.is_closed() {
            return Err(live::LiveError::Closed);
        }
        let mut sessions = self
            .inner
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sessions
            .get(key)
            .and_then(std::sync::Weak::upgrade)
            .is_some()
        {
            return Err(live::LiveError::AlreadyAttached);
        }
        let session = Arc::new(session);
        sessions.insert(key.to_owned(), Arc::downgrade(&session));
        Ok(live::Registration {
            key: key.to_owned(),
            session,
            pool: Arc::downgrade(&self.inner),
        })
    }

    /// Return a registered, open terminal without creating a new connection.
    #[must_use]
    pub fn lookup_live_session(&self, key: &str) -> Option<Arc<live::LiveSharedSession>> {
        self.inner
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)?
            .upgrade()
            .filter(|session| !session.is_closed())
    }

    /// Execute exclusively on the registered terminal, never on a pooled fallback.
    ///
    /// # Errors
    /// Returns [`ConnectError::LiveSession`] if the terminal is unavailable or cannot
    /// be taken over, or the underlying command error if execution fails.
    pub async fn execute_on_live_session(
        &self,
        key: &str,
        flow: CommandFlow,
    ) -> Result<CommandFlowOutput, ConnectError> {
        let session = self
            .lookup_live_session(key)
            .ok_or(live::LiveError::Closed)?;
        let mut lease = session.acquire_automation_lease().await?;
        lease.execute_flow(flow).await
    }

    /// Close all currently pooled connections for `request.user@addr:port`,
    /// including connections with session recording enabled.
    ///
    /// Waits for active operations and runs `before_disconnect` hooks before
    /// disconnecting the SSH transport. Caller-held command senders stop
    /// accepting jobs. Returns the number of closed connections; repeated
    /// calls return zero. A later request can establish a new connection.
    /// One-shot connections and new concurrent connections are not included.
    /// Once selected for shutdown, connections continue closing even if this
    /// future is cancelled (for example, by a timeout).
    pub async fn close_connection(
        &self,
        request: &ConnectionRequest,
    ) -> Result<usize, ConnectError> {
        self.close_cached_connections(Some(&request.device_addr()))
            .await
    }

    /// Close all currently pooled connections, including caller-held senders.
    ///
    /// Uses the same graceful shutdown behavior as [`Self::close_connection`]
    /// and returns the number of closed connections. Clones of this manager
    /// share the same pool. New concurrent connections are not included.
    pub async fn close_all(&self) -> Result<usize, ConnectError> {
        self.close_cached_connections(None).await
    }

    async fn close_cached_connections(
        &self,
        device_addr: Option<&str>,
    ) -> Result<usize, ConnectError> {
        // Process pending insertions so the iterator sees recently opened
        // connections too. Work on a snapshot to avoid closing replacements.
        self.inner.cache.run_pending_tasks().await;
        let connections: Vec<_> = self
            .inner
            .cache
            .iter()
            .filter(|(key, _)| device_addr.is_none_or(|addr| key.device_addr() == addr))
            .collect();
        let cache = self.inner.cache.clone();
        // The task owns the entire snapshot. Dropping its JoinHandle only
        // detaches it, so caller cancellation cannot abandon an invalidated
        // connection or interrupt cleanup hooks and transport shutdown.
        tokio::spawn(async move {
            let mut closed = 0;
            let mut first_error = None;
            for (key, (sender, client, _keep_alive)) in connections {
                invalidate_cache_client_if_current(&cache, &key, &client).await;
                let mut client = client.write().await;
                if !client.closed {
                    if let Err(error) = client.close().await {
                        first_error.get_or_insert(error);
                    }
                    closed += 1;
                }
                drop(client);
                sender.closed().await;
            }
            cache.run_pending_tasks().await;
            match first_error {
                Some(error) => {
                    warn!("Failed to close pooled SSH connections: {error}");
                    Err(error)
                }
                None => Ok(closed),
            }
        })
        .await
        .map_err(|error| {
            ConnectError::InternalServerError(format!("connection shutdown task failed: {error}"))
        })?
    }

    /// Ensures one pool maintenance task is running for this shared pool.
    ///
    /// The moka future cache has no background threads: expired entries are
    /// only evicted while the cache is being used. This task keeps evictions
    /// flowing during quiet periods so idle connections actually get closed.
    /// It holds only a weak pool reference, allowing the cache and its
    /// connections to be released as soon as the last manager clone is dropped.
    fn spawn_maintenance_if_needed(&self) {
        if self
            .inner
            .maintenance_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let inner = Arc::downgrade(&self.inner);
        let period = self.inner.maintenance_period;
        tokio::spawn(async move {
            let _guard = MaintenanceTaskGuard {
                inner: inner.clone(),
            };
            loop {
                tokio::time::sleep(period).await;
                let Some(inner) = inner.upgrade() else {
                    break;
                };
                inner.cache.run_pending_tasks().await;
            }
        });
    }

    /// Gets a cached SSH client using a structured request/context pair.
    pub async fn get_with_context(
        &self,
        request: ConnectionRequest,
        context: ExecutionContext,
    ) -> Result<mpsc::Sender<CmdJob>, ConnectError> {
        let connection_mode = context.connection_mode;
        self.get_client_with_request_and_recording(request, &context, None)
            .await
            .map(|(sender, _client)| match connection_mode {
                ConnectionMode::Pooled => sender,
                ConnectionMode::OneShot => limit_sender_to_one_command(sender),
            })
    }

    /// Execute a single command directly using a structured connection/context pair.
    pub async fn execute_command_with_context(
        &self,
        request: ConnectionRequest,
        command: Command,
        context: ExecutionContext,
    ) -> Result<Output, ConnectError> {
        self.execute_command_with_optional_recorder(request, command, context, None)
            .await
    }

    /// Execute a single command on the isolated connection bound to `recorder`.
    pub async fn execute_command_with_recorder_and_context(
        &self,
        request: ConnectionRequest,
        command: Command,
        context: ExecutionContext,
        recorder: SessionRecorder,
    ) -> Result<Output, ConnectError> {
        self.execute_command_with_optional_recorder(request, command, context, Some(recorder))
            .await
    }

    pub(super) async fn execute_command_with_optional_recorder(
        &self,
        request: ConnectionRequest,
        command: Command,
        context: ExecutionContext,
        recorder: Option<SessionRecorder>,
    ) -> Result<Output, ConnectError> {
        let flow = command.into_flow()?;
        if flow.steps.len() != 1 {
            let multiline_method = if recorder.is_some() {
                "execute_multiline_command_with_recorder_and_context"
            } else {
                "execute_multiline_command_with_context"
            };
            return Err(ConnectError::InvalidCommandFlow(format!(
                "multiline command produces multiple outputs; use {multiline_method}"
            )));
        }
        let result = self
            .execute_operation_with_optional_recorder(
                request,
                SessionOperation::from(flow),
                context,
                recorder,
            )
            .await
            .map_err(|err| err.into_parts().0)?;
        match result.steps.len() {
            1 => Ok(result
                .steps
                .into_iter()
                .next()
                .expect("single step output should exist")
                .into_output()),
            count => Err(ConnectError::InternalServerError(format!(
                "expected one output for command execution, got {count}"
            ))),
        }
    }

    /// Execute newline-separated command text using its configured multiline strategy.
    ///
    /// The result always retains one child output per concrete command. In
    /// [`MultilineMode::Whole`] mode the result therefore contains one step.
    pub async fn execute_multiline_command_with_context(
        &self,
        request: ConnectionRequest,
        command: Command,
        context: ExecutionContext,
    ) -> Result<SessionOperationOutput, SessionOperationExecutionError> {
        self.execute_operation_with_optional_recorder(
            request,
            SessionOperation::from(command),
            context,
            None,
        )
        .await
    }

    /// Execute newline-separated command text on the connection bound to
    /// `recorder`.
    pub async fn execute_multiline_command_with_recorder_and_context(
        &self,
        request: ConnectionRequest,
        command: Command,
        context: ExecutionContext,
        recorder: SessionRecorder,
    ) -> Result<SessionOperationOutput, SessionOperationExecutionError> {
        self.execute_operation_with_optional_recorder(
            request,
            SessionOperation::from(command),
            context,
            Some(recorder),
        )
        .await
    }

    /// Execute any supported session operation using a structured connection/context pair.
    ///
    /// Returns the generic operation-level result model so future operation kinds
    /// do not need to be flattened into the legacy command-flow shape. When the
    /// context enables retries, completed flow steps are retained and execution
    /// resumes from the first unfinished step after a transient disconnect.
    pub async fn execute_operation_with_context(
        &self,
        request: ConnectionRequest,
        operation: SessionOperation,
        context: ExecutionContext,
    ) -> Result<SessionOperationOutput, SessionOperationExecutionError> {
        self.execute_operation_with_optional_recorder(request, operation, context, None)
            .await
    }

    /// Execute a session operation on the isolated connection bound to
    /// `recorder`.
    pub async fn execute_operation_with_recorder_and_context(
        &self,
        request: ConnectionRequest,
        operation: SessionOperation,
        context: ExecutionContext,
        recorder: SessionRecorder,
    ) -> Result<SessionOperationOutput, SessionOperationExecutionError> {
        self.execute_operation_with_optional_recorder(request, operation, context, Some(recorder))
            .await
    }

    pub(super) async fn execute_operation_with_optional_recorder(
        &self,
        request: ConnectionRequest,
        operation: SessionOperation,
        context: ExecutionContext,
        recorder: Option<SessionRecorder>,
    ) -> Result<SessionOperationOutput, SessionOperationExecutionError> {
        context.retry_policy.validate().map_err(|error| {
            SessionOperationExecutionError::new(
                error,
                SessionOperationOutput {
                    success: false,
                    steps: Vec::new(),
                },
            )
        })?;
        let mut remaining_flow = operation_command_flow(operation).map_err(|error| {
            SessionOperationExecutionError::new(
                error,
                SessionOperationOutput {
                    success: false,
                    steps: Vec::new(),
                },
            )
        })?;
        let device_addr = request.device_addr();
        let cache_key = connection_cache_key(&device_addr, recorder.as_ref());
        let mut accumulated_steps = Vec::new();
        let mut retries_used = 0usize;

        loop {
            let result = self
                .execute_operation_once(
                    request.clone(),
                    SessionOperation::Flow(remaining_flow.clone()),
                    &context,
                    recorder.clone(),
                )
                .await;
            match result {
                Ok(output) => {
                    append_operation_steps(&mut accumulated_steps, output);
                    let success = accumulated_steps.iter().all(|step| step.success);
                    return Ok(SessionOperationOutput {
                        success,
                        steps: accumulated_steps,
                    });
                }
                Err(attempt_error) => {
                    let failed_client = attempt_error.client;
                    let (error, partial_output) = attempt_error.error.into_parts();
                    let completed = partial_output.steps.len();
                    append_operation_steps(&mut accumulated_steps, partial_output);

                    if completed > remaining_flow.steps.len() {
                        return Err(SessionOperationExecutionError::new(
                            ConnectError::InternalServerError(
                                "operation returned more partial steps than were pending"
                                    .to_string(),
                            ),
                            SessionOperationOutput {
                                success: false,
                                steps: accumulated_steps,
                            },
                        ));
                    }
                    remaining_flow.steps.drain(..completed);
                    if let Some(max_steps) = remaining_flow.max_steps.as_mut() {
                        *max_steps = max_steps.saturating_sub(completed);
                    }

                    if retries_used >= context.retry_policy.max_retries
                        || !context.retry_policy.retries_error(&error)
                    {
                        return Err(SessionOperationExecutionError::new(
                            error,
                            SessionOperationOutput {
                                success: false,
                                steps: accumulated_steps,
                            },
                        ));
                    }

                    retries_used += 1;
                    if context.connection_mode == ConnectionMode::Pooled
                        && let Some(failed_client) = failed_client
                    {
                        invalidate_cache_client_if_current(
                            &self.inner.cache,
                            &cache_key,
                            &failed_client,
                        )
                        .await;
                    }
                    let backoff = context.retry_policy.backoff_before_retry(retries_used);
                    debug!(
                        "Retrying operation for {} after attempt {} failed: {}; backoff={:?}",
                        device_addr, retries_used, error, backoff
                    );
                    if !backoff.is_zero() {
                        tokio::time::sleep(backoff).await;
                    }
                }
            }
        }
    }

    async fn execute_operation_once(
        &self,
        request: ConnectionRequest,
        operation: SessionOperation,
        context: &ExecutionContext,
        recorder: Option<SessionRecorder>,
    ) -> Result<SessionOperationOutput, OperationAttemptError> {
        let sys = context.sys.clone();
        let session_recorder = recorder
            .as_ref()
            .filter(|value| value.is_session_scoped())
            .cloned();
        let (_sender, client) = self
            .get_client_with_request_and_recording(request, context, recorder)
            .await
            .map_err(|error| OperationAttemptError {
                error: SessionOperationExecutionError::new(
                    error,
                    SessionOperationOutput {
                        success: false,
                        steps: Vec::new(),
                    },
                ),
                client: None,
            })?;

        let result = {
            let mut client_guard = client.write().await;
            if let Some(recorder) = session_recorder {
                let previous = client_guard.recorder.replace(recorder);
                let scope = RecordingScope {
                    client: &mut client_guard,
                    previous,
                };
                scope
                    .client
                    .execute_operation_detailed(&operation, sys.as_ref())
                    .await
            } else {
                client_guard
                    .execute_operation_detailed(&operation, sys.as_ref())
                    .await
            }
        };
        result.map_err(|error| {
            let (error, partial_output) = error.into_parts();
            OperationAttemptError {
                error: SessionOperationExecutionError::new(error, partial_output),
                client: Some(client),
            }
        })
    }

    /// Execute a multi-step command flow on one live connection.
    pub async fn execute_command_flow_with_context(
        &self,
        request: ConnectionRequest,
        flow: CommandFlow,
        context: ExecutionContext,
    ) -> Result<CommandFlowOutput, ConnectError> {
        self.execute_operation_with_optional_recorder(
            request,
            SessionOperation::from(flow),
            context,
            None,
        )
        .await
        .map(|output| output.into_command_flow_output())
        .map_err(|err| err.into_parts().0)
    }

    /// Execute a multi-step command flow on the isolated connection bound to
    /// `recorder`.
    pub async fn execute_command_flow_with_recorder_and_context(
        &self,
        request: ConnectionRequest,
        flow: CommandFlow,
        context: ExecutionContext,
        recorder: SessionRecorder,
    ) -> Result<CommandFlowOutput, ConnectError> {
        self.execute_operation_with_optional_recorder(
            request,
            SessionOperation::from(flow),
            context,
            Some(recorder),
        )
        .await
        .map(|output| output.into_command_flow_output())
        .map_err(|err| err.into_parts().0)
    }

    /// Execute a workflow with structured connection/context options.
    pub async fn execute_tx_workflow_with_context(
        &self,
        request: ConnectionRequest,
        workflow: TxWorkflow,
        context: ExecutionContext,
    ) -> Result<TxWorkflowResult, ConnectError> {
        self.execute_tx_workflow_with_optional_recorder(request, workflow, context, None)
            .await
    }

    /// Execute a transaction workflow on the isolated connection bound to
    /// `recorder`.
    pub async fn execute_tx_workflow_with_recorder_and_context(
        &self,
        request: ConnectionRequest,
        workflow: TxWorkflow,
        context: ExecutionContext,
        recorder: SessionRecorder,
    ) -> Result<TxWorkflowResult, ConnectError> {
        self.execute_tx_workflow_with_optional_recorder(request, workflow, context, Some(recorder))
            .await
    }

    async fn execute_tx_workflow_with_optional_recorder(
        &self,
        request: ConnectionRequest,
        workflow: TxWorkflow,
        context: ExecutionContext,
        recorder: Option<SessionRecorder>,
    ) -> Result<TxWorkflowResult, ConnectError> {
        let sys = context.sys.clone();
        let (_sender, client) = self
            .get_client_with_request_and_recording(request, &context, recorder)
            .await?;

        let mut client_guard = client.write().await;
        client_guard
            .execute_tx_workflow(&workflow, sys.as_ref())
            .await
    }

    /// Upload a local file to the remote host over SFTP using a structured request/context pair.
    pub async fn upload_file_with_context(
        &self,
        request: ConnectionRequest,
        upload: FileUploadRequest,
        context: ExecutionContext,
    ) -> Result<(), ConnectError> {
        self.upload_file_with_optional_recorder(request, upload, context, None)
            .await
    }

    /// Upload a local file on the isolated connection bound to `recorder`.
    pub async fn upload_file_with_recorder_and_context(
        &self,
        request: ConnectionRequest,
        upload: FileUploadRequest,
        context: ExecutionContext,
        recorder: SessionRecorder,
    ) -> Result<(), ConnectError> {
        self.upload_file_with_optional_recorder(request, upload, context, Some(recorder))
            .await
    }

    async fn upload_file_with_optional_recorder(
        &self,
        request: ConnectionRequest,
        upload: FileUploadRequest,
        context: ExecutionContext,
        recorder: Option<SessionRecorder>,
    ) -> Result<(), ConnectError> {
        let (_sender, client) = self
            .get_client_with_request_and_recording(request, &context, recorder)
            .await?;

        let mut client_guard = client.write().await;
        client_guard.upload_file(&upload).await
    }

    /// Execute a command directly over an SSH `exec` channel (without PTY) using a structured request/context pair.
    ///
    /// Prefer this for non-interactive Linux / Unix commands where protocol-level exit codes
    /// and separated `stdout` / `stderr` are desired without shell wrapping or prompt parsing.
    pub async fn exec_with_context(
        &self,
        request: ConnectionRequest,
        command: impl Into<String>,
        timeout: Option<Duration>,
        context: ExecutionContext,
    ) -> Result<ExecOutput, ConnectError> {
        self.exec_with_optional_recorder(request, command.into(), timeout, context, None)
            .await
    }

    /// Execute a command directly over an SSH `exec` channel on the isolated connection bound to `recorder`.
    pub async fn exec_with_recorder_and_context(
        &self,
        request: ConnectionRequest,
        command: impl Into<String>,
        timeout: Option<Duration>,
        context: ExecutionContext,
        recorder: SessionRecorder,
    ) -> Result<ExecOutput, ConnectError> {
        self.exec_with_optional_recorder(request, command.into(), timeout, context, Some(recorder))
            .await
    }

    async fn exec_with_optional_recorder(
        &self,
        request: ConnectionRequest,
        command: String,
        timeout: Option<Duration>,
        context: ExecutionContext,
        recorder: Option<SessionRecorder>,
    ) -> Result<ExecOutput, ConnectError> {
        client::exec::run_once(request, &command, timeout, context, recorder.as_ref()).await
    }

    /// Gets a cached SSH client with recording using a structured request/context pair.
    ///
    /// Uses full recording and retains the latest 4096 connection events.
    ///
    /// # Errors
    /// Returns an error if the connection or its recorder cannot be obtained.
    pub async fn get_with_recording_and_context(
        &self,
        request: ConnectionRequest,
        context: ExecutionContext,
    ) -> Result<(mpsc::Sender<CmdJob>, SessionRecorder), ConnectError> {
        self.get_with_recording_level_and_context(request, context, SessionRecordLevel::Full)
            .await
    }

    /// Gets a cached SSH client with recording using a structured request/context pair.
    /// The recorder retains the latest 4096 connection events. Use
    /// [`SessionRecorder::export_jsonl_with_range`] to detect gaps between exports.
    ///
    /// # Errors
    /// Returns an error if the connection or its recorder cannot be obtained.
    pub async fn get_with_recording_level_and_context(
        &self,
        request: ConnectionRequest,
        context: ExecutionContext,
        level: SessionRecordLevel,
    ) -> Result<(mpsc::Sender<CmdJob>, SessionRecorder), ConnectError> {
        let cache_key = ConnectionCacheKey::Recorded {
            device_addr: request.device_addr(),
            level,
        };
        let recorder = SessionRecorder::new_connection_owned(level, &request);
        let (sender, client) = self
            .get_client_with_cache_key(request, &context, Some(recorder), cache_key)
            .await?;
        let sender = match context.connection_mode {
            ConnectionMode::Pooled => sender,
            ConnectionMode::OneShot => limit_sender_to_one_command(sender),
        };
        let recorder = client.read().await.recorder().ok_or_else(|| {
            ConnectError::InternalServerError(
                "recorded connection was created without a recorder".to_string(),
            )
        })?;
        Ok((sender, recorder))
    }

    /// Gets a cached SSH client bound to a caller-provided recorder.
    ///
    /// Use this to attach a pre-configured recorder, e.g. one carrying a
    /// redactor ([`SessionRecorder::with_redactor`]) that scrubs secrets
    /// before events are stored.
    pub async fn get_with_recorder_and_context(
        &self,
        request: ConnectionRequest,
        context: ExecutionContext,
        recorder: SessionRecorder,
    ) -> Result<(mpsc::Sender<CmdJob>, SessionRecorder), ConnectError> {
        let connection_mode = context.connection_mode;
        let (sender, _client) = self
            .get_client_with_request_and_recording(request, &context, Some(recorder.clone()))
            .await?;
        let sender = match connection_mode {
            ConnectionMode::Pooled => sender,
            ConnectionMode::OneShot => limit_sender_to_one_command(sender),
        };
        Ok((sender, recorder))
    }

    /// Returns a healthy pooled connection, creating one when necessary.
    ///
    /// Concurrent callers for the same device share one connection attempt
    /// (single-flight) instead of racing to create duplicate connections.
    /// The pooled client is returned directly so callers never need a
    /// second cache lookup.
    async fn get_client_with_request_and_recording(
        &self,
        request: ConnectionRequest,
        context: &ExecutionContext,
        recorder: Option<SessionRecorder>,
    ) -> Result<(mpsc::Sender<CmdJob>, Arc<RwLock<SharedSshClient>>), ConnectError> {
        let device_addr = request.device_addr();
        let cache_key = connection_cache_key(&device_addr, recorder.as_ref());
        self.get_client_with_cache_key(request, context, recorder, cache_key)
            .await
    }

    async fn get_client_with_cache_key(
        &self,
        request: ConnectionRequest,
        context: &ExecutionContext,
        recorder: Option<SessionRecorder>,
        cache_key: ConnectionCacheKey,
    ) -> Result<(mpsc::Sender<CmdJob>, Arc<RwLock<SharedSshClient>>), ConnectError> {
        let device_addr = request.device_addr();
        let keep_alive_interval = context.effective_keep_alive_interval()?;
        let auth_digest = request.auth.fingerprint().await?;

        if context.connection_mode == ConnectionMode::OneShot {
            return Box::pin(Self::create_connection(
                request,
                context.clone(),
                auth_digest,
                recorder,
            ))
            .await;
        }

        self.spawn_maintenance_if_needed();

        // One retry: the first pass may find a stale or mismatched entry,
        // invalidate it, and create a fresh connection on the second pass.
        for _attempt in 0..2 {
            let entry = self
                .inner
                .cache
                .entry(cache_key.clone())
                .or_try_insert_with(async {
                    let (sender, client) = Box::pin(Self::create_connection(
                        request.clone(),
                        context.clone(),
                        auth_digest,
                        recorder.clone(),
                    ))
                    .await?;
                    Ok((sender, client, context.keep_alive))
                })
                .await
                .map_err(unwrap_shared_connect_error)?;

            let is_fresh = entry.is_fresh();
            let (sender, client, _keep_alive) = entry.into_value();

            if is_fresh {
                debug!("New connection for {} has been cached.", device_addr);
                return Ok((sender, client));
            }

            debug!("Cache hit: {}", device_addr);
            let reusable = {
                let client_guard = client.read().await;
                client_guard.is_connected()
                    && client_guard.keep_alive_interval == keep_alive_interval
                    && client_guard.matches_connection_params(
                        &auth_digest,
                        &request.enable_password,
                        &request.handler,
                        &context.security_options,
                        request.output_encoding,
                    )
            };

            if reusable {
                debug!("Cached connection params match, reusing: {}", device_addr);
                return Ok((sender, client));
            }

            debug!(
                "Cached connection {} is stale or params mismatch, recreating.",
                device_addr
            );
            // Eviction drops the pool's sender; the old connection's worker
            // closes it once the last sender is gone.
            invalidate_cache_client_if_current(&self.inner.cache, &cache_key, &client).await;
        }

        Err(ConnectError::InternalServerError(format!(
            "failed to establish a usable pooled connection for {device_addr}"
        )))
    }

    /// Establishes a new SSH connection and spawns its command worker.
    async fn create_connection(
        request: ConnectionRequest,
        context: ExecutionContext,
        auth_digest: [u8; 32],
        recorder: Option<SessionRecorder>,
    ) -> Result<(mpsc::Sender<CmdJob>, Arc<RwLock<SharedSshClient>>), ConnectError> {
        let device_addr = request.device_addr();
        debug!("Creating new connection for {}...", device_addr);
        let recorder = recorder.map(|value| {
            if value.is_session_scoped() {
                SessionRecorder::new_connection_owned(value.level(), &request)
            } else {
                value
            }
        });

        // `new` automatically detects prompt and ensures shell is ready.
        let keep_alive_interval = context.effective_keep_alive_interval()?;
        let ssh_client = SharedSshClient::new(
            request.user,
            request.addr,
            request.port,
            request.auth,
            auth_digest,
            request.enable_password,
            request.handler,
            context.security_options,
            request.output_encoding,
            context.connect_timeout,
            keep_alive_interval,
            recorder,
        )
        .await?;
        let shutdown = ssh_client.shutdown.clone();
        let client_arc = Arc::new(RwLock::new(ssh_client));

        let (tx, mut rx) = mpsc::channel::<CmdJob>(32);

        let client_clone = client_arc.clone();
        let worker_device_addr = device_addr;

        tokio::spawn(async move {
            loop {
                let job = tokio::select! {
                    biased;
                    _ = shutdown.notified() => break,
                    job = rx.recv() => job,
                };
                if let Some(job) = job {
                    if !client_clone.read().await.is_connected() {
                        let _ = job.responder.send(Err(ConnectError::ConnectClosedError));
                        break;
                    }
                    let res = match job.data.into_flow() {
                        Err(error) => Err(error),
                        Ok(flow) if flow.steps.len() != 1 => Err(ConnectError::InvalidCommandFlow(
                            "CmdJob supports one concrete command; use the multiline manager API"
                                .to_string(),
                        )),
                        Ok(mut flow) => {
                            let command = flow
                                .steps
                                .pop()
                                .expect("single-command flow should contain one step");
                            let Command {
                                mode,
                                command,
                                timeout,
                                dyn_params,
                                interaction,
                                ..
                            } = command;
                            let timeout = Duration::from_secs(timeout.unwrap_or(60));
                            let mut client_guard = client_clone.write().await;
                            if !client_guard.is_connected() {
                                Err(ConnectError::ConnectClosedError)
                            } else {
                                client_guard
                                    .write_with_mode_and_timeout_using_command(
                                        &command,
                                        &mode,
                                        job.sys.as_ref(),
                                        timeout,
                                        &dyn_params,
                                        &interaction,
                                    )
                                    .await
                            }
                        }
                    };

                    let _ = job.responder.send(res);
                } else {
                    // All senders are gone: the pool evicted its handle and
                    // no caller holds one. This is the single owner of
                    // connection shutdown — close gracefully so
                    // `before_disconnect` hooks run and the device-side VTY
                    // session is released instead of leaking.
                    debug!(
                        "Command channel closed for {}, closing connection and stopping worker.",
                        worker_device_addr
                    );
                    break;
                }
            }
            rx.close();
            if let Err(error) = client_clone.write().await.close().await {
                debug!("Error closing connection {}: {}", worker_device_addr, error);
            }
            while let Some(job) = rx.recv().await {
                let _ = job.responder.send(Err(ConnectError::ConnectClosedError));
            }
        });

        Ok((tx, client_arc))
    }
}

impl Default for SshConnectionManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn conditional_invalidation_preserves_replacement_client() {
        let cache = Cache::new(2);
        let (sender, _receiver) = mpsc::channel::<CmdJob>(1);
        let stale_client = Arc::new(1u8);
        let replacement_client = Arc::new(2u8);
        let device_addr = "admin@127.0.0.1:22".to_string();
        let cache_key = ConnectionCacheKey::Shared(device_addr);
        cache
            .insert(
                cache_key.clone(),
                (sender, replacement_client.clone(), false),
            )
            .await;

        invalidate_cache_client_if_current(&cache, &cache_key, &stale_client).await;
        let (_sender, current_client, _keep_alive) = cache
            .get(&cache_key)
            .await
            .expect("replacement must remain cached");
        assert!(Arc::ptr_eq(&current_client, &replacement_client));

        invalidate_cache_client_if_current(&cache, &cache_key, &replacement_client).await;
        assert!(cache.get(&cache_key).await.is_none());
    }
}

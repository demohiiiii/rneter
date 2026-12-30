use super::*;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock as StdRwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use zeroize::Zeroizing;

const RECORDER_BROADCAST_CAPACITY: usize = 256;
static NEXT_RECORDER_ID: AtomicU64 = AtomicU64::new(1);

/// Session recording granularity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, Default)]
pub enum SessionRecordLevel {
    /// Disable recording.
    Off,
    /// Record key events only.
    KeyEventsOnly,
    /// Record key events and raw chunks.
    #[default]
    Full,
}

/// A single recorded session event.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionRecordEntry {
    pub ts_ms: u128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SessionSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub event: SessionEvent,
}

impl SessionRecordEntry {
    /// Create an untagged event, compatible with the original JSONL format.
    #[must_use]
    pub fn new(ts_ms: u128, event: SessionEvent) -> Self {
        Self {
            ts_ms,
            source: None,
            run_id: None,
            event,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionSource {
    Interactive,
    Automated,
}

/// Options for normalizing JSONL recordings into stable fixtures.
#[derive(Debug, Clone, Copy)]
pub struct NormalizeOptions {
    /// Keep raw shell chunk events.
    pub keep_raw_chunks: bool,
    /// Keep prompt-changed events.
    pub keep_prompt_changed: bool,
    /// Keep state-changed events.
    pub keep_state_changed: bool,
}

impl Default for NormalizeOptions {
    fn default() -> Self {
        Self {
            keep_raw_chunks: false,
            keep_prompt_changed: false,
            keep_state_changed: true,
        }
    }
}

/// Supported recorded event types.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionEvent {
    ConnectionEstablished {
        device_addr: String,
        #[serde(alias = "prompt")]
        prompt_after: String,
        #[serde(alias = "state")]
        fsm_prompt_after: String,
    },
    ConnectionClosed {
        reason: String,
        #[serde(default)]
        prompt_before: Option<String>,
        #[serde(default)]
        fsm_prompt_before: Option<String>,
    },
    CommandOutput {
        command: String,
        mode: String,
        #[serde(default)]
        prompt_before: Option<String>,
        #[serde(default)]
        prompt_after: Option<String>,
        #[serde(default)]
        fsm_prompt_before: Option<String>,
        #[serde(default)]
        fsm_prompt_after: Option<String>,
        success: bool,
        #[serde(default)]
        exit_code: Option<i32>,
        content: String,
        all: String,
    },
    PromptChanged {
        prompt: String,
    },
    StateChanged {
        state: String,
    },
    HookStarted {
        trigger: String,
        hook_name: String,
        #[serde(default)]
        state: Option<String>,
    },
    HookSucceeded {
        trigger: String,
        hook_name: String,
        #[serde(default)]
        state: Option<String>,
        #[serde(default)]
        output_summary: Option<String>,
    },
    HookFailed {
        trigger: String,
        hook_name: String,
        #[serde(default)]
        state: Option<String>,
        error: String,
    },
    FileUploadStarted {
        local_path: String,
        remote_path: String,
    },
    FileUploadFinished {
        local_path: String,
        remote_path: String,
        success: bool,
        #[serde(default)]
        error: Option<String>,
    },
    /// Transaction block execution started.
    TxBlockStarted {
        block_name: String,
    },
    /// One forward step inside transaction block succeeded.
    TxStepSucceeded {
        block_name: String,
        step_index: usize,
        mode: String,
        operation_summary: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        operation_steps: Vec<SessionOperationStepOutput>,
    },
    /// One forward step inside transaction block failed.
    TxStepFailed {
        block_name: String,
        step_index: usize,
        mode: String,
        operation_summary: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        operation_steps: Vec<SessionOperationStepOutput>,
        reason: String,
    },
    /// Rollback phase started after forward failure.
    TxRollbackStarted {
        block_name: String,
    },
    /// One rollback operation succeeded.
    TxRollbackStepSucceeded {
        block_name: String,
        step_index: Option<usize>,
        mode: String,
        operation_summary: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        operation_steps: Vec<SessionOperationStepOutput>,
    },
    /// One rollback operation failed.
    TxRollbackStepFailed {
        block_name: String,
        step_index: Option<usize>,
        mode: String,
        operation_summary: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        operation_steps: Vec<SessionOperationStepOutput>,
        reason: String,
    },
    TxBlockFinished {
        block_name: String,
        committed: bool,
        rollback_attempted: bool,
        rollback_succeeded: bool,
    },
    /// Multi-block workflow execution started.
    TxWorkflowStarted {
        workflow_name: String,
        total_blocks: usize,
    },
    /// Multi-block workflow execution finished.
    TxWorkflowFinished {
        workflow_name: String,
        committed: bool,
        rollback_attempted: bool,
        rollback_succeeded: bool,
    },
    RawChunk {
        data: String,
    },
}

/// Transformation applied to every event before it is recorded.
pub type SessionEventRedactor = dyn Fn(SessionEvent) -> SessionEvent + Send + Sync;

/// Masks literal authentication values within individual strings or recorded events.
/// File-backed keys are never read. Secrets split across raw chunks require separate handling.
pub struct AuthenticationRedactor {
    secrets: Zeroizing<Vec<String>>,
}

impl AuthenticationRedactor {
    /// Collects non-empty authentication responses and the optional privilege password.
    #[must_use]
    pub fn new(auth: &SshAuthMethod, enable_password: Option<&str>) -> Self {
        let mut secrets = Zeroizing::new(Vec::new());
        let mut add = |secret: &str| {
            if !secret.is_empty() && !secrets.iter().any(|value| value == secret) {
                secrets.push(secret.to_owned());
            }
        };
        match auth {
            SshAuthMethod::Password(password) => add(password),
            SshAuthMethod::PrivateKey {
                key_data,
                passphrase,
            }
            | SshAuthMethod::PrivateKeyAllowVulnerableRsa {
                key_data,
                passphrase,
            } => {
                add(key_data);
                if let Some(value) = passphrase {
                    add(value);
                }
            }
            SshAuthMethod::PrivateKeyFile { passphrase, .. }
            | SshAuthMethod::PrivateKeyFileAllowVulnerableRsa { passphrase, .. } => {
                if let Some(value) = passphrase {
                    add(value);
                }
            }
            SshAuthMethod::KeyboardInteractive(responses) => {
                for (_, response) in responses {
                    add(response);
                }
            }
            #[cfg(not(target_os = "windows"))]
            SshAuthMethod::Agent => {}
        }
        if let Some(value) = enable_password {
            add(value);
        }
        secrets.sort_by_key(|value| std::cmp::Reverse(value.len()));
        Self { secrets }
    }

    /// Replaces complete occurrences, matching longer values first.
    pub fn redact(&self, text: &mut String) {
        for secret in self.secrets.iter() {
            if text.contains(secret) {
                *text = text.replace(secret, "***");
            }
        }
    }

    fn redact_value(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(text) => self.redact(text),
            serde_json::Value::Array(values) => {
                for item in values {
                    self.redact_value(item);
                }
            }
            serde_json::Value::Object(fields) => {
                for item in fields.values_mut() {
                    self.redact_value(item);
                }
            }
            _ => {}
        }
    }

    fn redact_event(&self, event: SessionEvent) -> Result<SessionEvent, ConnectError> {
        if self.secrets.is_empty() {
            return Ok(event);
        }
        let failure =
            |_| ConnectError::InternalServerError("failed to redact session event".into());
        let mut value = serde_json::to_value(event).map_err(failure)?;
        if let serde_json::Value::Object(fields) = &mut value {
            for (field, item) in fields {
                if field != "kind" {
                    self.redact_value(item);
                }
            }
        }
        serde_json::from_value(value).map_err(failure)
    }
}

/// In-memory session recorder.
#[derive(Clone)]
pub struct SessionRecorder {
    source: Option<SessionSource>,
    run_id: Option<String>,
    id: u64,
    level: SessionRecordLevel,
    scope: RecorderScope,
    entries: Arc<Mutex<RecordingHistory>>,
    subscribers: broadcast::Sender<SessionRecordEntry>,
    redactor: Arc<StdRwLock<Option<Arc<SessionEventRedactor>>>>,
    authentication: Option<Arc<AuthenticationRedactor>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecorderScope {
    Caller,
    Connection,
    Session,
}

const CONNECTION_HISTORY_LIMIT: usize = 4096;

#[derive(Default)]
struct RecordingHistory {
    offset: usize,
    events: std::collections::VecDeque<SessionRecordEntry>,
}

impl std::fmt::Debug for SessionRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let has_redactor = self
            .redactor
            .read()
            .map(|redactor| redactor.is_some())
            .unwrap_or(true);
        f.debug_struct("SessionRecorder")
            .field("level", &self.level)
            .field("id", &self.id)
            .field("scope", &self.scope)
            .field("has_redactor", &has_redactor)
            .finish_non_exhaustive()
    }
}

impl SessionRecorder {
    /// Create a recorder with the given level.
    #[must_use]
    pub fn new(level: SessionRecordLevel) -> Self {
        let (subscribers, _) = broadcast::channel(RECORDER_BROADCAST_CAPACITY);
        Self {
            id: NEXT_RECORDER_ID.fetch_add(1, Ordering::Relaxed),
            source: None,
            run_id: None,
            level,
            scope: RecorderScope::Caller,
            entries: Arc::default(),
            subscribers,
            redactor: Arc::new(StdRwLock::new(None)),
            authentication: None,
        }
    }

    /// Return the identifier generated by rneter for this recorder.
    ///
    /// Recorder identifiers are read-only and cannot be supplied by callers.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    #[must_use]
    pub fn with_source(mut self, source: SessionSource, run_id: Option<String>) -> Self {
        self.source = Some(source);
        self.run_id = run_id;
        self
    }

    /// Creates a recorder that masks authentication data before storage and broadcast.
    /// A custom [`Self::with_redactor`] can additionally mask application-specific data.
    #[must_use]
    pub fn for_authentication(
        level: SessionRecordLevel,
        auth: &SshAuthMethod,
        enable_password: Option<&str>,
    ) -> Self {
        Self {
            authentication: Some(Arc::new(AuthenticationRedactor::new(auth, enable_password))),
            ..Self::new(level)
        }
    }

    pub(crate) fn new_connection_owned(
        level: SessionRecordLevel,
        request: &ConnectionRequest,
    ) -> Self {
        Self {
            scope: RecorderScope::Connection,
            ..Self::for_authentication(level, &request.auth, request.enable_password.as_deref())
        }
    }

    pub(super) fn for_session(&self) -> Self {
        Self {
            scope: RecorderScope::Session,
            authentication: self.authentication.clone(),
            redactor: self.redactor.clone(),
            ..Self::new(self.level)
        }
    }

    pub(super) fn shares_pool_by_level(&self) -> bool {
        self.scope != RecorderScope::Caller
    }

    pub(super) fn is_session_scoped(&self) -> bool {
        self.scope == RecorderScope::Session
    }

    /// Attach a redactor applied to every event before it is stored or
    /// broadcast.
    ///
    /// Recordings capture command text and device output verbatim, which may
    /// include secrets typed into configuration commands (passwords, SNMP
    /// communities, keys). A redactor lets callers scrub or mask such values
    /// before they ever reach the in-memory log or exported JSONL.
    /// Clones represent the same recorder and share this policy.
    #[must_use]
    pub fn with_redactor(
        self,
        redactor: impl Fn(SessionEvent) -> SessionEvent + Send + Sync + 'static,
    ) -> Self {
        let mut guard = self
            .redactor
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(Arc::new(redactor));
        drop(guard);
        self
    }

    /// Current recording level.
    #[must_use]
    pub fn level(&self) -> SessionRecordLevel {
        self.level
    }

    /// Subscribe to future recorded events in real time.
    ///
    /// The returned receiver only yields events recorded after the subscription
    /// is created. Historical entries remain available via [`Self::entries`].
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<SessionRecordEntry> {
        self.subscribers.subscribe()
    }

    fn history(&self) -> Result<std::sync::MutexGuard<'_, RecordingHistory>, ConnectError> {
        self.entries.lock().map_err(|error| {
            ConnectError::InternalServerError(format!("record lock error: {error}"))
        })
    }

    /// Record a key-level event.
    ///
    /// # Errors
    /// Returns an error if authentication redaction fails or a recorder lock is poisoned.
    pub fn record_event(&self, event: SessionEvent) -> Result<(), ConnectError> {
        if self.level == SessionRecordLevel::Off {
            return Ok(());
        }
        let event = match &self.authentication {
            Some(redactor) => redactor.redact_event(event)?,
            None => event,
        };
        let redactor = self
            .redactor
            .read()
            .map_err(|e| ConnectError::InternalServerError(format!("redactor lock error: {e}")))?
            .clone();
        let event = match redactor {
            Some(redactor) => redactor(event),
            None => event,
        };
        let entry = SessionRecordEntry {
            source: self.source,
            run_id: self.run_id.clone(),
            ..SessionRecordEntry::new(now_ms(), event)
        };
        let mut guard = self.history()?;
        if self.scope == RecorderScope::Connection && guard.events.len() == CONNECTION_HISTORY_LIMIT
        {
            guard.events.pop_front();
            guard.offset += 1;
        }
        guard.events.push_back(entry.clone());
        drop(guard);

        // Best-effort fan-out: if nobody is listening, keep snapshot recording only.
        let _ = self.subscribers.send(entry);
        Ok(())
    }

    /// Record raw shell data chunk when enabled.
    ///
    /// # Errors
    /// Propagates any error from [`Self::record_event`].
    pub fn record_raw_chunk(&self, data: String) -> Result<(), ConnectError> {
        if self.level != SessionRecordLevel::Full {
            return Ok(());
        }
        self.record_event(SessionEvent::RawChunk { data })
    }

    /// Snapshot retained records. Manager-owned connection histories retain the latest 4096 events.
    ///
    /// # Errors
    /// Returns an error if the history lock is poisoned.
    pub fn entries(&self) -> Result<Vec<SessionRecordEntry>, ConnectError> {
        Ok(self.history()?.events.iter().cloned().collect())
    }

    /// Clears all recorded events and resets both positions to zero.
    ///
    /// # Errors
    /// Returns an error if the history lock is poisoned.
    pub fn clear(&self) -> Result<(), ConnectError> {
        let mut guard = self.history()?;
        guard.events.clear();
        guard.offset = 0;
        Ok(())
    }

    /// Export all retained records as JSONL.
    ///
    /// # Errors
    /// Returns an error if the history cannot be read or encoded.
    pub fn to_jsonl(&self) -> Result<String, ConnectError> {
        self.export_jsonl(0, |_| true)
    }

    /// Absolute offset of the first retained event. Advances on connection history eviction.
    ///
    /// # Errors
    /// Returns an error if the history lock is poisoned.
    pub fn earliest_position(&self) -> Result<usize, ConnectError> {
        Ok(self.history()?.offset)
    }

    /// Current entry offset for subsequent incremental exports. Reset it after [`Self::clear`].
    ///
    /// # Errors
    /// Returns an error if the history lock is poisoned.
    pub fn position(&self) -> Result<usize, ConnectError> {
        let history = self.history()?;
        Ok(history.offset + history.events.len())
    }

    /// Exports retained entries from an absolute offset, skipping any evicted events.
    /// Use [`Self::export_jsonl_with_range`] to detect gaps during concurrent recording.
    ///
    /// # Errors
    /// Returns an error if the history cannot be read or encoded.
    pub fn export_jsonl(
        &self,
        start: usize,
        include: impl FnMut(&SessionEvent) -> bool,
    ) -> Result<String, ConnectError> {
        self.export_jsonl_with_range(start, include)
            .map(|(_, jsonl)| jsonl)
    }

    /// Returns the full retained range and filtered JSONL from `start` in one snapshot.
    /// If `start < range.start`, events were evicted. Resume at `range.end` even
    /// when the filter excludes events. Reset the cursor after [`Self::clear`].
    /// The filter runs after releasing the history lock.
    ///
    /// # Errors
    /// Returns an error if the history cannot be read or encoded.
    pub fn export_jsonl_with_range(
        &self,
        start: usize,
        mut include: impl FnMut(&SessionEvent) -> bool,
    ) -> Result<(Range<usize>, String), ConnectError> {
        let (range, entries) = {
            let guard = self.history()?;
            let range = guard.offset..guard.offset + guard.events.len();
            let entries = guard
                .events
                .iter()
                .skip(start.saturating_sub(guard.offset))
                .cloned()
                .collect::<Vec<_>>();
            (range, entries)
        };
        let mut lines = Vec::new();
        for entry in entries {
            if !include(&entry.event) {
                continue;
            }
            let line = serde_json::to_string(&entry).map_err(|e| {
                ConnectError::InternalServerError(format!("record encode error: {e}"))
            })?;
            lines.push(line);
        }
        Ok((range, lines.join("\n")))
    }

    /// Restore recorder from JSONL lines.
    ///
    /// # Errors
    /// Returns an error if a nonblank line is invalid or the history lock is poisoned.
    pub fn from_jsonl(jsonl: &str) -> Result<Self, ConnectError> {
        let recorder = Self::new(SessionRecordLevel::Full);
        if jsonl.trim().is_empty() {
            return Ok(recorder);
        }

        let mut parsed = Vec::new();
        for line in jsonl.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let entry: SessionRecordEntry = serde_json::from_str(line).map_err(|e| {
                ConnectError::InternalServerError(format!("record decode error: {e}"))
            })?;
            parsed.push(entry);
        }

        recorder.history()?.events = parsed.into();

        Ok(recorder)
    }

    /// Normalize JSONL recording content into a stable fixture representation.
    ///
    /// This helper sorts events by timestamp and can filter out noisy events
    /// such as raw shell chunks.
    pub fn normalize_jsonl(jsonl: &str, options: NormalizeOptions) -> Result<String, ConnectError> {
        let recorder = Self::from_jsonl(jsonl)?;
        let mut indexed = recorder
            .entries()?
            .into_iter()
            .enumerate()
            .collect::<Vec<(usize, SessionRecordEntry)>>();

        indexed
            .sort_by(|(idx_a, a), (idx_b, b)| a.ts_ms.cmp(&b.ts_ms).then_with(|| idx_a.cmp(idx_b)));

        let filtered = indexed
            .into_iter()
            .filter_map(|(_, entry)| match &entry.event {
                SessionEvent::RawChunk { .. } if !options.keep_raw_chunks => None,
                SessionEvent::PromptChanged { .. } if !options.keep_prompt_changed => None,
                SessionEvent::StateChanged { .. } if !options.keep_state_changed => None,
                _ => Some(entry),
            })
            .collect::<Vec<_>>();

        let normalized = SessionRecorder::new(SessionRecordLevel::Full);
        let mut guard = normalized
            .entries
            .lock()
            .map_err(|e| ConnectError::InternalServerError(format!("record lock error: {e}")))?;
        guard.events = filtered.into();
        drop(guard);
        normalized.to_jsonl()
    }
}

impl Default for SessionRecorder {
    fn default() -> Self {
        Self::new(SessionRecordLevel::Full)
    }
}

/// Offline replayer backed by session recording data.
#[derive(Debug, Clone)]
pub struct SessionReplayer {
    entries: Vec<SessionRecordEntry>,
    cursor: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayContext {
    pub device_addr: String,
    pub prompt: String,
    pub fsm_prompt: String,
}

impl SessionReplayer {
    /// Build a replayer from a recorder snapshot.
    pub fn from_recorder(recorder: &SessionRecorder) -> Self {
        let entries = recorder.entries().unwrap_or_default();
        Self { entries, cursor: 0 }
    }

    /// Build a replayer from JSONL recording data.
    pub fn from_jsonl(jsonl: &str) -> Result<Self, ConnectError> {
        let recorder = SessionRecorder::from_jsonl(jsonl)?;
        Ok(Self::from_recorder(&recorder))
    }

    /// Returns initial connection context if present in recording.
    pub fn initial_context(&self) -> Option<ReplayContext> {
        for entry in &self.entries {
            if let SessionEvent::ConnectionEstablished {
                device_addr,
                prompt_after,
                fsm_prompt_after,
            } = &entry.event
            {
                return Some(ReplayContext {
                    device_addr: device_addr.clone(),
                    prompt: prompt_after.clone(),
                    fsm_prompt: fsm_prompt_after.clone(),
                });
            }
        }
        None
    }

    /// Replay the next recorded output for the given command.
    pub fn replay_next(&mut self, command: &str) -> Result<Output, ConnectError> {
        self.replay_next_internal(command, None)
    }

    /// Replay the next recorded output for a specific command and mode.
    pub fn replay_next_in_mode(
        &mut self,
        command: &str,
        mode: &str,
    ) -> Result<Output, ConnectError> {
        self.replay_next_internal(command, Some(mode))
    }

    /// Replay a script without SSH by consuming recorded command outputs.
    pub fn replay_script(&mut self, script: &[Command]) -> Result<Vec<Output>, ConnectError> {
        let mut outputs = Vec::with_capacity(script.len());
        for cmd in script {
            outputs.push(self.replay_next_in_mode(&cmd.command, &cmd.mode)?);
        }
        Ok(outputs)
    }

    fn replay_next_internal(
        &mut self,
        command: &str,
        mode: Option<&str>,
    ) -> Result<Output, ConnectError> {
        while self.cursor < self.entries.len() {
            let entry = &self.entries[self.cursor];
            self.cursor += 1;

            if let SessionEvent::CommandOutput {
                command: recorded_command,
                mode: recorded_mode,
                prompt_after,
                success,
                exit_code,
                content,
                all,
                ..
            } = &entry.event
            {
                let command_match = recorded_command == command;
                let mode_match = mode
                    .map(|expected| {
                        mode_candidates(expected)
                            .any(|candidate| candidate.eq_ignore_ascii_case(recorded_mode))
                    })
                    .unwrap_or(true);
                if !command_match || !mode_match {
                    continue;
                }
                return Ok(Output {
                    success: *success,
                    exit_code: *exit_code,
                    content: content.clone(),
                    all: all.clone(),
                    prompt: prompt_after.clone(),
                });
            }
        }

        let msg = if let Some(mode) = mode {
            format!("no replayable output found for command '{command}' in mode '{mode}'")
        } else {
            format!("no replayable output found for command '{command}'")
        };
        Err(ConnectError::ReplayMismatchError(msg))
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Duration, timeout};

    const NOISY_FIXTURE: &str = r#"{"ts_ms":3,"event":{"kind":"raw_chunk","data":"chunk-2"}}
{"ts_ms":1,"event":{"kind":"connection_established","device_addr":"admin@10.0.0.1:22","prompt_after":"router#","fsm_prompt_after":"enable"}}
{"ts_ms":2,"event":{"kind":"prompt_changed","prompt":"router#"}}
{"ts_ms":4,"event":{"kind":"state_changed","state":"config"}}
{"ts_ms":5,"event":{"kind":"command_output","command":"show version","mode":"Enable","success":true,"content":"ok","all":"show version\nok\nrouter#"}}
"#;

    #[test]
    fn connection_history_keeps_absolute_offsets_when_evicting_events() {
        let mut recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder.scope = RecorderScope::Connection;
        assert_eq!(recorder.earliest_position().unwrap(), 0);
        for index in 0..CONNECTION_HISTORY_LIMIT {
            recorder.record_raw_chunk(index.to_string()).unwrap();
        }
        let position = recorder.position().unwrap();
        recorder.record_raw_chunk("latest".into()).unwrap();
        assert_eq!(recorder.earliest_position().unwrap(), 1);
        assert_eq!(recorder.entries().unwrap().len(), CONNECTION_HISTORY_LIMIT);
        let export = recorder.export_jsonl(position, |_| true).unwrap();
        assert_eq!(export.lines().count(), 1);
        assert!(export.contains("latest"));
        recorder.clear().unwrap();
        assert_eq!(recorder.earliest_position().unwrap(), 0);
        assert_eq!(recorder.position().unwrap(), 0);
    }

    #[test]
    fn export_reports_eviction_and_resumes_after_writes_during_filtering() {
        let mut recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder.scope = RecorderScope::Connection;
        for index in 0..CONNECTION_HISTORY_LIMIT + 2 {
            recorder.record_raw_chunk(index.to_string()).unwrap();
        }
        let (range, jsonl) = recorder
            .export_jsonl_with_range(0, |event| {
                if matches!(event, SessionEvent::RawChunk { data } if data == "2") {
                    recorder.record_raw_chunk("next".into()).unwrap();
                }
                false
            })
            .unwrap();
        assert_eq!(range, 2..CONNECTION_HISTORY_LIMIT + 2);
        assert!(jsonl.is_empty());
        assert_eq!(recorder.earliest_position().unwrap(), 3);
        let next = recorder.export_jsonl(range.end, |_| true).unwrap();
        assert_eq!(next.lines().count(), 1);
        assert!(next.contains("next"));
    }

    #[test]
    fn caller_recorders_keep_history_beyond_the_connection_limit() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        for index in 0..=CONNECTION_HISTORY_LIMIT {
            recorder.record_raw_chunk(index.to_string()).unwrap();
        }
        assert_eq!(recorder.earliest_position().unwrap(), 0);
        assert_eq!(
            recorder.entries().unwrap().len(),
            CONNECTION_HISTORY_LIMIT + 1
        );
    }

    #[test]
    fn authentication_masks_events_before_storage_and_broadcast_without_changing_kind() {
        for auth in [
            SshAuthMethod::password("raw_chunk"),
            SshAuthMethod::private_key("raw_chunk", Some("raw".into())),
            SshAuthMethod::private_key_allow_vulnerable_rsa("raw_chunk", None),
            SshAuthMethod::private_key_file("unused", Some("raw_chunk".into())),
            SshAuthMethod::private_key_file_allow_vulnerable_rsa(
                "unused",
                Some("raw_chunk".into()),
            ),
            SshAuthMethod::keyboard_interactive(vec![("prompt".into(), "raw_chunk".into())]),
        ] {
            let recorder = SessionRecorder::for_authentication(
                SessionRecordLevel::Full,
                &auth,
                Some("privilege"),
            );
            let mut receiver = recorder.subscribe();
            recorder
                .record_raw_chunk("raw_chunk privilege".into())
                .expect("record");
            for entry in [
                receiver.try_recv().expect("broadcast"),
                recorder.entries().expect("snapshot").remove(0),
            ] {
                assert!(
                    matches!(entry.event, SessionEvent::RawChunk { data } if data == "*** ***")
                );
            }
        }
    }

    #[test]
    fn recording_source_is_optional_and_survives_jsonl_roundtrip() {
        let event = SessionEvent::StateChanged {
            state: "login".into(),
        };
        let legacy = SessionRecordEntry::new(1, event.clone());
        let line = serde_json::to_string(&legacy).unwrap();
        assert_eq!(
            line,
            r#"{"ts_ms":1,"event":{"kind":"state_changed","state":"login"}}"#
        );
        let recorder = SessionRecorder::from_jsonl(&line)
            .unwrap()
            .with_source(SessionSource::Automated, Some("run_1".into()));
        recorder.record_event(event).unwrap();
        let entries = SessionRecorder::from_jsonl(&recorder.to_jsonl().unwrap())
            .unwrap()
            .entries()
            .unwrap();
        assert_eq!(entries[0].source, None);
        assert_eq!(entries[0].run_id, None);
        assert_eq!(entries[1].source, Some(SessionSource::Automated));
        assert_eq!(entries[1].run_id.as_deref(), Some("run_1"));
    }

    #[test]
    fn recorder_jsonl_roundtrip() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder
            .record_event(SessionEvent::PromptChanged {
                prompt: "router#".to_string(),
            })
            .expect("record prompt");

        let jsonl = recorder.to_jsonl().expect("encode jsonl");
        let restored = SessionRecorder::from_jsonl(&jsonl).expect("decode jsonl");
        let entries = restored.entries().expect("entries");

        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].event,
            SessionEvent::PromptChanged { .. }
        ));
    }

    #[test]
    fn recorder_redactor_scrubs_events_before_storage_and_broadcast() {
        let recorder =
            SessionRecorder::new(SessionRecordLevel::Full).with_redactor(|event| match event {
                SessionEvent::CommandOutput {
                    command,
                    mode,
                    prompt_before,
                    prompt_after,
                    fsm_prompt_before,
                    fsm_prompt_after,
                    success,
                    exit_code,
                    content,
                    all,
                } => SessionEvent::CommandOutput {
                    command: command.replace("s3cret", "***"),
                    mode,
                    prompt_before,
                    prompt_after,
                    fsm_prompt_before,
                    fsm_prompt_after,
                    success,
                    exit_code,
                    content: content.replace("s3cret", "***"),
                    all: all.replace("s3cret", "***"),
                },
                other => other,
            });
        let mut subscription = recorder.subscribe();

        recorder
            .record_event(SessionEvent::CommandOutput {
                command: "username admin password s3cret".to_string(),
                mode: "config".to_string(),
                prompt_before: None,
                prompt_after: None,
                fsm_prompt_before: None,
                fsm_prompt_after: None,
                success: true,
                exit_code: None,
                content: "password s3cret accepted".to_string(),
                all: "username admin password s3cret\nrouter(config)#".to_string(),
            })
            .expect("record command output");

        let entries = recorder.entries().expect("entries");
        assert_eq!(entries.len(), 1);
        let jsonl = recorder.to_jsonl().expect("encode jsonl");
        assert!(!jsonl.contains("s3cret"), "stored jsonl leaked the secret");
        assert!(jsonl.contains("***"));

        // Broadcast subscribers must also only ever see redacted events.
        let broadcast_entry = subscription.try_recv().expect("broadcast entry");
        let encoded = serde_json::to_string(&broadcast_entry).expect("encode broadcast entry");
        assert!(!encoded.contains("s3cret"), "broadcast leaked the secret");
    }

    #[test]
    fn recorder_clones_share_the_same_redactor_policy() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        let clone_created_first = recorder.clone();
        let recorder = recorder.with_redactor(|event| match event {
            SessionEvent::RawChunk { data } => SessionEvent::RawChunk {
                data: data.replace("secret", "***"),
            },
            other => other,
        });

        clone_created_first
            .record_raw_chunk("secret".to_string())
            .expect("record through clone");
        assert!(!recorder.to_jsonl().expect("jsonl").contains("secret"));
    }

    #[test]
    fn replayer_returns_matching_command_output() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder
            .record_event(SessionEvent::CommandOutput {
                command: "show version".to_string(),
                mode: "enable".to_string(),
                prompt_before: Some("router#".to_string()),
                prompt_after: Some("router#".to_string()),
                fsm_prompt_before: Some("enable".to_string()),
                fsm_prompt_after: Some("enable".to_string()),
                success: true,
                exit_code: None,
                content: "ok".to_string(),
                all: "show version\nok\nrouter#".to_string(),
            })
            .expect("record command output");

        let mut replayer = SessionReplayer::from_recorder(&recorder);
        let output = replayer.replay_next("show version").expect("replay");

        assert!(output.success);
        assert_eq!(output.content, "ok");
    }

    #[test]
    fn replayer_supports_initial_context_for_offline_connection_tests() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder
            .record_event(SessionEvent::ConnectionEstablished {
                device_addr: "admin@192.168.1.1:22".to_string(),
                prompt_after: "router#".to_string(),
                fsm_prompt_after: "enable".to_string(),
            })
            .expect("record connect");

        let replayer = SessionReplayer::from_recorder(&recorder);
        let ctx = replayer.initial_context().expect("context");

        assert_eq!(ctx.device_addr, "admin@192.168.1.1:22");
        assert_eq!(ctx.prompt, "router#");
        assert_eq!(ctx.fsm_prompt, "enable");
    }

    #[test]
    fn replay_script_can_test_command_flow_without_ssh() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder
            .record_event(SessionEvent::CommandOutput {
                command: "terminal length 0".to_string(),
                mode: "enable".to_string(),
                prompt_before: Some("router#".to_string()),
                prompt_after: Some("router#".to_string()),
                fsm_prompt_before: Some("enable".to_string()),
                fsm_prompt_after: Some("enable".to_string()),
                success: true,
                exit_code: None,
                content: "".to_string(),
                all: "terminal length 0\nrouter#".to_string(),
            })
            .expect("record output 1");
        recorder
            .record_event(SessionEvent::CommandOutput {
                command: "show version".to_string(),
                mode: "enable".to_string(),
                prompt_before: Some("router#".to_string()),
                prompt_after: Some("router#".to_string()),
                fsm_prompt_before: Some("enable".to_string()),
                fsm_prompt_after: Some("enable".to_string()),
                success: true,
                exit_code: None,
                content: "Version 1.0".to_string(),
                all: "show version\nVersion 1.0\nrouter#".to_string(),
            })
            .expect("record output 2");

        let mut replayer = SessionReplayer::from_recorder(&recorder);
        let script = vec![
            Command {
                mode: "enable".to_string(),
                command: "terminal length 0".to_string(),
                timeout: None,
                ..Command::default()
            },
            Command {
                mode: "enable".to_string(),
                command: "show version".to_string(),
                timeout: None,
                ..Command::default()
            },
        ];
        let outputs = replayer.replay_script(&script).expect("replay script");
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[1].content, "Version 1.0");
    }

    #[test]
    fn replay_next_in_mode_detects_mismatch() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder
            .record_event(SessionEvent::CommandOutput {
                command: "show version".to_string(),
                mode: "enable".to_string(),
                prompt_before: Some("router#".to_string()),
                prompt_after: Some("router(config)#".to_string()),
                fsm_prompt_before: Some("enable".to_string()),
                fsm_prompt_after: Some("config".to_string()),
                success: true,
                exit_code: None,
                content: "ok".to_string(),
                all: "show version\nok\nrouter#".to_string(),
            })
            .expect("record output");

        let mut replayer = SessionReplayer::from_recorder(&recorder);
        let err = match replayer.replay_next_in_mode("show version", "config") {
            Ok(_) => panic!("mismatch mode should fail"),
            Err(err) => err,
        };
        assert!(matches!(err, ConnectError::ReplayMismatchError(_)));
    }

    #[test]
    fn replay_next_in_mode_accepts_recorded_resolved_mode() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder
            .record_event(SessionEvent::CommandOutput {
                command: "id".to_string(),
                mode: "root".to_string(),
                prompt_before: Some("root@host#".to_string()),
                prompt_after: Some("root@host#".to_string()),
                fsm_prompt_before: Some("root".to_string()),
                fsm_prompt_after: Some("root".to_string()),
                success: true,
                exit_code: Some(0),
                content: "uid=0(root)".to_string(),
                all: "id\nuid=0(root)\nroot@host#".to_string(),
            })
            .expect("record output");

        let mut replayer = SessionReplayer::from_recorder(&recorder);
        let output = replayer
            .replay_next_in_mode("id", "Root,User")
            .expect("resolved root mode should satisfy multi-mode replay");

        assert!(output.success);
        assert_eq!(output.content, "uid=0(root)");
    }

    #[test]
    fn key_events_only_skips_raw_chunks() {
        let recorder = SessionRecorder::new(SessionRecordLevel::KeyEventsOnly);

        recorder
            .record_raw_chunk("raw-shell-data".to_string())
            .expect("record raw");
        recorder
            .record_event(SessionEvent::PromptChanged {
                prompt: "router#".to_string(),
            })
            .expect("record prompt");

        let entries = recorder.entries().expect("entries");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].event,
            SessionEvent::PromptChanged { .. }
        ));
    }

    #[test]
    fn recorder_roundtrips_file_upload_events() {
        let recorder = SessionRecorder::new(SessionRecordLevel::KeyEventsOnly);
        recorder
            .record_event(SessionEvent::FileUploadStarted {
                local_path: "./backup.cfg".to_string(),
                remote_path: "/tmp/backup.cfg".to_string(),
            })
            .expect("record upload start");
        recorder
            .record_event(SessionEvent::FileUploadFinished {
                local_path: "./backup.cfg".to_string(),
                remote_path: "/tmp/backup.cfg".to_string(),
                success: true,
                error: None,
            })
            .expect("record upload finish");

        let jsonl = recorder.to_jsonl().expect("encode");
        let restored = SessionRecorder::from_jsonl(&jsonl).expect("decode");
        let entries = restored.entries().expect("entries");

        assert_eq!(entries.len(), 2);
        assert!(matches!(
            entries[0].event,
            SessionEvent::FileUploadStarted { .. }
        ));
        assert!(matches!(
            entries[1].event,
            SessionEvent::FileUploadFinished { .. }
        ));
    }

    #[tokio::test]
    async fn subscribe_receives_live_entries() {
        let recorder = SessionRecorder::new(SessionRecordLevel::KeyEventsOnly);
        let mut rx = recorder.subscribe();

        recorder
            .record_event(SessionEvent::TxWorkflowStarted {
                workflow_name: "policy-deploy".to_string(),
                total_blocks: 3,
            })
            .expect("record tx workflow start");

        let entry = timeout(Duration::from_millis(200), rx.recv())
            .await
            .expect("receive should complete")
            .expect("receive entry");

        assert!(matches!(
            entry.event,
            SessionEvent::TxWorkflowStarted {
                workflow_name,
                total_blocks: 3
            } if workflow_name == "policy-deploy"
        ));

        let snapshot = recorder.entries().expect("entries");
        assert_eq!(snapshot.len(), 1);
    }

    #[tokio::test]
    async fn off_level_subscription_stays_quiet() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Off);
        let mut rx = recorder.subscribe();

        recorder
            .record_event(SessionEvent::StateChanged {
                state: "enable".to_string(),
            })
            .expect("record state");

        assert!(
            timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err()
        );
    }

    #[test]
    fn off_level_records_nothing() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Off);

        recorder
            .record_event(SessionEvent::StateChanged {
                state: "enable".to_string(),
            })
            .expect("record state");
        recorder
            .record_raw_chunk("raw-shell-data".to_string())
            .expect("record raw");

        let entries = recorder.entries().expect("entries");
        assert!(entries.is_empty());
    }

    #[test]
    fn replay_next_returns_error_when_command_not_found() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder
            .record_event(SessionEvent::CommandOutput {
                command: "show clock".to_string(),
                mode: "enable".to_string(),
                prompt_before: Some("router#".to_string()),
                prompt_after: Some("router#".to_string()),
                fsm_prompt_before: Some("enable".to_string()),
                fsm_prompt_after: Some("enable".to_string()),
                success: true,
                exit_code: None,
                content: "12:00:00".to_string(),
                all: "show clock\n12:00:00\nrouter#".to_string(),
            })
            .expect("record command output");

        let mut replayer = SessionReplayer::from_recorder(&recorder);
        let err = match replayer.replay_next("show version") {
            Ok(_) => panic!("missing replay should fail"),
            Err(err) => err,
        };
        assert!(matches!(err, ConnectError::ReplayMismatchError(_)));
    }

    #[test]
    fn from_jsonl_accepts_empty_input() {
        let restored = SessionRecorder::from_jsonl("").expect("decode empty jsonl");
        let entries = restored.entries().expect("entries");
        assert!(entries.is_empty());
    }

    #[test]
    fn recorder_clear_removes_all_entries() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder
            .record_event(SessionEvent::StateChanged {
                state: "enable".to_string(),
            })
            .expect("record state");
        recorder.clear().expect("clear");
        let entries = recorder.entries().expect("entries");
        assert!(entries.is_empty());
    }

    #[test]
    fn from_jsonl_supports_legacy_connection_prompt_field() {
        let legacy = r#"{"ts_ms":1,"event":{"kind":"connection_established","device_addr":"u@h:22","prompt":"r#","state":"enable"}}"#;
        let replayer = SessionReplayer::from_jsonl(legacy).expect("parse legacy");
        let ctx = replayer.initial_context().expect("context");
        assert_eq!(ctx.prompt, "r#");
        assert_eq!(ctx.fsm_prompt, "enable");
    }

    #[test]
    fn command_default_has_no_timeout() {
        let cmd = Command::default();
        assert_eq!(cmd.timeout, None);
        assert!(cmd.mode.is_empty());
        assert!(cmd.command.is_empty());
        assert!(cmd.dyn_params.is_empty());
    }

    #[test]
    fn normalize_jsonl_filters_noise_and_sorts_by_timestamp() {
        let normalized =
            SessionRecorder::normalize_jsonl(NOISY_FIXTURE, NormalizeOptions::default())
                .expect("normalize");
        let restored = SessionRecorder::from_jsonl(&normalized).expect("restore normalized");
        let entries = restored.entries().expect("entries");

        assert_eq!(entries.len(), 3);
        assert!(matches!(
            entries[0].event,
            SessionEvent::ConnectionEstablished { .. }
        ));
        assert!(matches!(
            entries[1].event,
            SessionEvent::StateChanged { .. }
        ));
        assert!(matches!(
            entries[2].event,
            SessionEvent::CommandOutput { .. }
        ));
        assert!(entries[0].ts_ms <= entries[1].ts_ms && entries[1].ts_ms <= entries[2].ts_ms);
    }

    #[test]
    fn normalize_jsonl_can_keep_all_event_types() {
        let options = NormalizeOptions {
            keep_raw_chunks: true,
            keep_prompt_changed: true,
            keep_state_changed: true,
        };
        let normalized =
            SessionRecorder::normalize_jsonl(NOISY_FIXTURE, options).expect("normalize");
        let restored = SessionRecorder::from_jsonl(&normalized).expect("restore normalized");
        let entries = restored.entries().expect("entries");
        assert_eq!(entries.len(), 5);
    }

    #[test]
    fn normalize_keeps_hook_events_by_default() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder
            .record_event(SessionEvent::HookStarted {
                trigger: "after_connect".to_string(),
                hook_name: "disable-paging".to_string(),
                state: Some("enable".to_string()),
            })
            .expect("record hook started");

        let normalized = SessionRecorder::normalize_jsonl(
            &recorder.to_jsonl().expect("to jsonl"),
            NormalizeOptions::default(),
        )
        .expect("normalize");
        let restored = SessionRecorder::from_jsonl(&normalized).expect("restore normalized");
        let entries = restored.entries().expect("entries");

        assert_eq!(entries.len(), 1);
        assert!(matches!(entries[0].event, SessionEvent::HookStarted { .. }));
    }

    #[test]
    fn tx_events_are_jsonl_roundtrip_compatible() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder
            .record_event(SessionEvent::TxBlockStarted {
                block_name: "acl-update".to_string(),
            })
            .expect("record tx started");
        recorder
            .record_event(SessionEvent::TxBlockFinished {
                block_name: "acl-update".to_string(),
                committed: false,
                rollback_attempted: true,
                rollback_succeeded: true,
            })
            .expect("record tx finished");

        let jsonl = recorder.to_jsonl().expect("to jsonl");
        let restored = SessionRecorder::from_jsonl(&jsonl).expect("from jsonl");
        let entries = restored.entries().expect("entries");
        assert_eq!(entries.len(), 2);
        assert!(matches!(
            entries[0].event,
            SessionEvent::TxBlockStarted { .. }
        ));
        assert!(matches!(
            entries[1].event,
            SessionEvent::TxBlockFinished { .. }
        ));
    }

    #[test]
    fn replay_preserves_recorded_exit_code() {
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        recorder
            .record_event(SessionEvent::CommandOutput {
                command: "ls /missing".to_string(),
                mode: "user".to_string(),
                prompt_before: Some("user@host$".to_string()),
                prompt_after: Some("user@host$".to_string()),
                fsm_prompt_before: Some("user".to_string()),
                fsm_prompt_after: Some("user".to_string()),
                success: false,
                exit_code: Some(2),
                content: "ls: cannot access '/missing': No such file or directory".to_string(),
                all: "ls /missing\nls: cannot access '/missing': No such file or directory\nuser@host$"
                    .to_string(),
            })
            .expect("record command output");

        let mut replayer = SessionReplayer::from_recorder(&recorder);
        let output = replayer
            .replay_next_in_mode("ls /missing", "user")
            .expect("replay");

        assert!(!output.success);
        assert_eq!(output.exit_code, Some(2));
    }
}

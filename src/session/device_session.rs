use super::{
    Command, CommandFlow, CommandFlowOutput, ConnectionRequest, ExecutionContext, Output,
    SessionEvent, SessionOperationExecutionError, SessionOperationOutput, SessionRecordLevel,
    SessionRecorder, SshConnectionManager,
};
use crate::error::ConnectError;

/// A device request and execution context bound to one connection manager.
/// Pooled sessions can reconnect. In one-shot mode each operation opens a fresh connection.
pub struct DeviceSession {
    manager: SshConnectionManager,
    request: ConnectionRequest,
    context: ExecutionContext,
    recording: Option<SessionRecorder>,
}

impl SshConnectionManager {
    /// Establishes a connection, retrying only establishment under the context's retry policy.
    /// Subsequent commands use the existing operation retry policy independently.
    /// Pass `None` to disable recording. Recordings belong to this session across reconnects.
    ///
    /// # Errors
    /// Returns a policy validation or connection error if opening fails.
    pub async fn open_session(
        &self,
        request: ConnectionRequest,
        context: ExecutionContext,
        level: Option<SessionRecordLevel>,
    ) -> Result<DeviceSession, ConnectError> {
        let policy = context.retry_policy;
        policy.validate()?;
        let mut retries = 0;
        let recorder = loop {
            let result = match level {
                Some(level) => self
                    .get_with_recording_level_and_context(request.clone(), context.clone(), level)
                    .await
                    .map(|(_, recorder)| Some(recorder)),
                None => self
                    .get_with_context(request.clone(), context.clone())
                    .await
                    .map(|_| None),
            };
            match result {
                Ok(recorder) => break recorder,
                Err(error) if retries < policy.max_retries && policy.retries_error(&error) => {
                    retries += 1;
                    let delay = policy.backoff_before_retry(retries);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }
                Err(error) => return Err(error),
            }
        };
        let recording = recorder.map(|recorder| recorder.for_session());
        Ok(DeviceSession {
            manager: self.clone(),
            request,
            context,
            recording,
        })
    }
}

impl DeviceSession {
    /// Executes one structured command, preserving the manager's output and error types.
    ///
    /// # Errors
    /// Returns validation, connection or command execution errors.
    pub async fn execute_command(&self, command: Command) -> Result<Output, ConnectError> {
        self.manager
            .execute_command_with_optional_recorder(
                self.request.clone(),
                command,
                self.context.clone(),
                self.recording.clone(),
            )
            .await
    }

    /// Runs a command flow with the same connection and recording settings.
    ///
    /// # Errors
    /// Returns the underlying error. Use [`Self::execute_flow_detailed`] for completed steps.
    pub async fn execute_flow(&self, flow: CommandFlow) -> Result<CommandFlowOutput, ConnectError> {
        self.execute_flow_detailed(flow)
            .await
            .map(SessionOperationOutput::into_command_flow_output)
            .map_err(|error| error.into_parts().0)
    }

    /// Executes a flow and retains step results across attempts.
    ///
    /// # Errors
    /// Returns the underlying error together with all available partial output.
    pub async fn execute_flow_detailed(
        &self,
        flow: CommandFlow,
    ) -> Result<SessionOperationOutput, SessionOperationExecutionError> {
        self.manager
            .execute_operation_with_optional_recorder(
                self.request.clone(),
                flow.into(),
                self.context.clone(),
                self.recording.clone(),
            )
            .await
    }

    /// Exports selected events recorded since opening completed, excluding prior pooled history.
    ///
    /// # Errors
    /// Returns an error if the recording cannot be read or encoded.
    pub fn recording_jsonl(
        &self,
        include: impl FnMut(&SessionEvent) -> bool,
    ) -> Result<Option<String>, ConnectError> {
        self.recording
            .as_ref()
            .map(|recorder| recorder.export_jsonl(0, include))
            .transpose()
    }
}

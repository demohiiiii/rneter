use super::super::*;
use super::TextStreamDecoder;

const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(60);

pub(in crate::session) async fn run_once(
    request: ConnectionRequest,
    command: &str,
    timeout: Option<Duration>,
    context: ExecutionContext,
    recorder: Option<&SessionRecorder>,
) -> Result<ExecOutput, ConnectError> {
    let address = request.device_addr();
    let timeout = timeout.unwrap_or(DEFAULT_EXEC_TIMEOUT);
    let interval = context.effective_keep_alive_interval()?;
    let operation = async {
        let client = super::connection::connect_ssh_with_legacy_host_key_fallback(
            "connect exec",
            &address,
            &request.addr,
            request.port,
            &request.user,
            request.auth.to_transport().await?,
            &context.security_options,
            context.connect_timeout,
            interval,
        )
        .await?;
        let result = execute(
            &client,
            &address,
            command,
            request.output_encoding,
            recorder,
        )
        .await;
        let _ = client.disconnect().await;
        result
    };
    finish(operation, timeout, &address, command, recorder).await
}

impl SharedSshClient {
    /// Executes a command directly over an SSH `exec` channel without allocating a PTY.
    ///
    /// This bypasses interactive prompt detection and shell command wrapping, returning
    /// separate `stdout`/`stderr` streams and the protocol-level SSH `exit-status`.
    pub async fn exec(&mut self, command: impl AsRef<str>) -> Result<ExecOutput, ConnectError> {
        self.exec_with_timeout(command, DEFAULT_EXEC_TIMEOUT).await
    }

    /// Executes a command directly over an SSH `exec` channel with a custom timeout.
    pub async fn exec_with_timeout(
        &mut self,
        command: impl AsRef<str>,
        timeout: Duration,
    ) -> Result<ExecOutput, ConnectError> {
        if !self.is_connected() {
            return Err(ConnectError::ConnectClosedError);
        }

        let command = command.as_ref();

        let recorder = self.recorder.as_ref();
        let operation = execute(
            self.client
                .as_ref()
                .ok_or(ConnectError::ConnectClosedError)?,
            &self.device_addr,
            command,
            self.output_encoding,
            recorder,
        );
        finish(operation, timeout, &self.device_addr, command, recorder).await
    }
}

async fn execute(
    client: &Client,
    address: &str,
    command: &str,
    encoding: TextEncoding,
    recorder: Option<&SessionRecorder>,
) -> Result<ExecOutput, ConnectError> {
    let mut channel = client.get_channel().await.map_err(|error| {
        ConnectError::ssh2_stage("open exec channel", address.to_owned(), error)
    })?;

    channel.exec(true, command).await.map_err(|error| {
        ConnectError::InternalServerError(format!(
            "failed to send SSH exec request on {address}: {error}"
        ))
    })?;
    channel.eof().await?;

    let mut stdout_decoder = TextStreamDecoder::new(encoding);
    let mut stderr_decoder = TextStreamDecoder::new(encoding);
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut exit_code: Option<i32> = None;
    let mut signal: Option<String> = None;
    let mut request_accepted = false;

    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Success => {
                request_accepted = true;
            }
            ChannelMsg::Failure if !request_accepted => {
                return Err(ConnectError::InternalServerError(format!(
                    "remote SSH server rejected exec channel request on {address}"
                )));
            }
            ChannelMsg::Data { data } => {
                let decoded = stdout_decoder.decode(data.as_ref());
                if let Some(recorder) = recorder {
                    let _ = recorder.record_raw_chunk(decoded.clone());
                }
                stdout.push_str(&decoded);
            }
            ChannelMsg::ExtendedData { data, ext } => {
                if ext == 1 {
                    let decoded = stderr_decoder.decode(data.as_ref());
                    stderr.push_str(&decoded);
                }
            }
            ChannelMsg::ExitStatus { exit_status } => {
                exit_code = Some(exit_status as i32);
            }
            ChannelMsg::ExitSignal { signal_name, .. } => {
                signal = Some(format_signal_name(signal_name));
            }
            ChannelMsg::Close => break,
            _ => {}
        }
    }

    stdout.push_str(&stdout_decoder.finish());
    stderr.push_str(&stderr_decoder.finish());

    let success = signal.is_none() && exit_code == Some(0);
    Ok(ExecOutput {
        success,
        exit_code,
        stdout,
        stderr,
        signal,
    })
}

fn format_signal_name(signal: russh::Sig) -> String {
    match signal {
        russh::Sig::Custom(name) => name,
        signal => format!("{signal:?}"),
    }
}

async fn finish(
    operation: impl Future<Output = Result<ExecOutput, ConnectError>>,
    timeout: Duration,
    address: &str,
    command: &str,
    recorder: Option<&SessionRecorder>,
) -> Result<ExecOutput, ConnectError> {
    let result = match tokio::time::timeout(timeout, operation).await {
        Ok(outcome) => outcome,
        Err(_) => Err(ConnectError::ExecTimeout(format!(
            "SSH exec timed out after {timeout:?} on {address}"
        ))),
    };

    if let Some(recorder) = recorder {
        match &result {
            Ok(output) => {
                let combined = if output.stderr.is_empty() {
                    output.stdout.clone()
                } else if output.stdout.is_empty() {
                    output.stderr.clone()
                } else {
                    format!("{}\n{}", output.stdout, output.stderr)
                };
                let _ = recorder.record_event(SessionEvent::CommandOutput {
                    command: command.to_string(),
                    mode: "Exec".to_string(),
                    prompt_before: None,
                    prompt_after: None,
                    fsm_prompt_before: None,
                    fsm_prompt_after: None,
                    success: output.success,
                    exit_code: output.exit_code,
                    content: output.stdout.clone(),
                    all: combined,
                });
            }
            Err(err) => {
                let _ = recorder.record_event(SessionEvent::CommandOutput {
                    command: command.to_string(),
                    mode: "Exec".to_string(),
                    prompt_before: None,
                    prompt_after: None,
                    fsm_prompt_before: None,
                    fsm_prompt_after: None,
                    success: false,
                    exit_code: None,
                    content: String::new(),
                    all: err.to_string(),
                });
            }
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::format_signal_name;

    #[test]
    fn preserves_custom_exit_signal_name() {
        assert_eq!(format_signal_name(russh::Sig::TERM), "TERM");
        assert_eq!(
            format_signal_name(russh::Sig::Custom("RTMIN+4".into())),
            "RTMIN+4"
        );
    }
}

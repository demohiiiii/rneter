use super::client::TextStreamDecoder;
use super::interactive::{InteractiveShell, PtySize, TelnetShell};
use super::{
    Command, CommandFlow, CommandFlowOutput, DeviceHandler, Output, SessionOperation,
    SharedSshClient, TextEncoding, TxWorkflow, TxWorkflowResult,
};
use crate::error::ConnectError;
use bytes::Bytes;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, OwnedRwLockWriteGuard, RwLock, broadcast, mpsc, oneshot, watch};

/// Exclusive, ordered access to one open shell. Do not read or write it elsewhere.
/// `read` must be cancellation-safe: a pending read may be dropped whenever
/// input, a resize, or a change of owner arrives. Return `None` at EOF.
/// `write` must deliver the whole frame in order or report an error. Shutdown
/// may interrupt any operation; dropping the adapter must release its transport.
pub trait ShellIo: Send + 'static {
    fn read(&mut self) -> impl Future<Output = Option<Bytes>> + Send;
    fn write(&mut self, data: Bytes) -> impl Future<Output = Result<(), ConnectError>> + Send;
    fn resize(&mut self, size: PtySize) -> impl Future<Output = Result<(), ConnectError>> + Send;
    fn close(self) -> impl Future<Output = Result<(), ConnectError>> + Send;
}

macro_rules! impl_shell_io {
    ($shell:ty) => {
        impl ShellIo for $shell {
            async fn read(&mut self) -> Option<Bytes> {
                <$shell>::read(self).await
            }
            async fn write(&mut self, data: Bytes) -> Result<(), ConnectError> {
                <$shell>::write(self, data).await
            }
            async fn resize(&mut self, size: PtySize) -> Result<(), ConnectError> {
                <$shell>::resize(self, size).await
            }
            async fn close(self) -> Result<(), ConnectError> {
                <$shell>::close(self).await
            }
        }
    };
}

impl_shell_io!(InteractiveShell);
impl_shell_io!(TelnetShell);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LiveError {
    #[error("live session key already registered")]
    AlreadyAttached,
    #[error("automation owns the terminal")]
    AutomatedRunning,
    #[error("terminal has unsubmitted input")]
    DirtyInput,
    #[error("terminal is not at a recognized prompt")]
    PromptUnavailable,
    #[error("terminal closed")]
    Closed,
}

/// Removing a registration stops manager lookup without invalidating existing handles.
#[must_use = "dropping the registration immediately unregisters the terminal"]
pub struct Registration {
    pub(super) key: String,
    pub(super) session: Arc<LiveSharedSession>,
    pub(super) pool: std::sync::Weak<super::ConnectionPoolInner>,
}

impl std::ops::Deref for Registration {
    type Target = LiveSharedSession;

    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.live
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.key);
        }
    }
}

type Reply<T> = oneshot::Sender<Result<T, LiveError>>;

enum Request {
    Write(Bytes, Reply<()>),
    Resize(PtySize, Reply<()>),
    Acquire(
        bool,
        OwnedRwLockWriteGuard<()>,
        mpsc::Sender<Request>,
        Reply<AutomationLease>,
    ),
}

struct BeginCommand {
    consumed: u64,
    command: String,
    reply: Reply<()>,
}

pub(super) struct LiveClient {
    pub(super) private: Arc<AtomicBool>,
    pub(super) consumed: u64,
    begin: mpsc::Sender<BeginCommand>,
}

impl LiveClient {
    pub(super) async fn start_command(&self, command: String) -> Result<(), LiveError> {
        let (reply, result) = oneshot::channel();
        self.begin
            .send(BeginCommand {
                consumed: self.consumed,
                command,
                reply,
            })
            .await
            .map_err(|_| LiveError::Closed)?;
        result.await.map_err(|_| LiveError::Closed)?
    }
}

fn track_tail(tail: &mut String, text: &str) {
    if let Some(end) = text.rfind(['\r', '\n']) {
        tail.clear();
        tail.push_str(&text[end + 1..]);
    } else {
        tail.push_str(text);
    }
    if tail.len() > 4096 {
        tail.clear();
    }
}

impl SharedSshClient {
    pub(super) fn refresh_live_prompt(&mut self) -> Result<(), LiveError> {
        let Some(live) = &mut self.live else {
            return Ok(());
        };
        if !self.awaiting_prompt {
            for _ in 0..self.recv.len() {
                let Ok(text) = self.recv.try_recv() else {
                    break;
                };
                live.consumed += 1;
                track_tail(&mut self.prompt, &text);
            }
        }
        if self.awaiting_prompt
            || !self.recv.is_empty()
            || self.prompt.is_empty()
            || !self.handler.read_prompt(&self.prompt)
        {
            return Err(LiveError::PromptUnavailable);
        }
        self.handler.read(&self.prompt);
        Ok(())
    }
}

/// Handle to one shell shared by interactive input and exclusive automation.
#[derive(Clone)]
pub struct LiveSharedSession {
    requests: mpsc::Sender<Request>,
    control: Arc<RwLock<()>>,
    output: broadcast::WeakSender<Bytes>,
    dirty: Arc<AtomicBool>,
    position: Arc<Mutex<u64>>,
    stop: Arc<Notify>,
    terminated: watch::Receiver<()>,
}

impl LiveSharedSession {
    /// Take ownership of the shell and subscribe before any output can be lost.
    /// Slow receivers must resynchronize after [`broadcast::error::RecvError::Lagged`].
    ///
    /// # Panics
    /// Panics if called outside a Tokio runtime.
    pub fn start(
        shell: impl ShellIo,
        handler: DeviceHandler,
        encoding: TextEncoding,
    ) -> (Self, broadcast::Receiver<Bytes>) {
        let (requests, incoming) = mpsc::channel(32);
        let (output, first) = broadcast::channel(256);
        let (completion, terminated) = watch::channel(());
        let session = Self {
            requests,
            control: Arc::default(),
            output: output.downgrade(),
            dirty: Arc::default(),
            position: Arc::default(),
            stop: Arc::default(),
            terminated,
        };
        let actor = Terminal {
            shell,
            incoming,
            output,
            stop: session.stop.clone(),
            dirty: session.dirty.clone(),
            position: session.position.clone(),
            handler,
            encoding,
            decoder: TextStreamDecoder::new(encoding),
            tail: String::new(),
        };
        tokio::spawn(async move {
            actor.run().await;
            drop(completion);
        });
        (session, first)
    }

    /// Subscribe to new visible frames without replaying previous output.
    ///
    /// # Errors
    /// Returns [`LiveError::Closed`] when shutdown has begun.
    pub fn subscribe_output(&self) -> Result<broadcast::Receiver<Bytes>, LiveError> {
        if self.is_closed() {
            return Err(LiveError::Closed);
        }
        Ok(self.output.upgrade().ok_or(LiveError::Closed)?.subscribe())
    }

    /// Atomically capture the visible frame count and subscribe to subsequent frames.
    ///
    /// # Errors
    /// Returns [`LiveError::Closed`] when shutdown has begun.
    pub fn subscribe_at_tail(&self) -> Result<(u64, broadcast::Receiver<Bytes>), LiveError> {
        let position = self
            .position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok((*position, self.subscribe_output()?))
    }

    /// Number of visible frames published, excluding muted output.
    #[must_use]
    pub fn output_position(&self) -> u64 {
        *self
            .position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether manual input may still be pending on the command line.
    #[must_use]
    pub fn has_dirty_input(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    async fn request<T>(&self, build: impl FnOnce(Reply<T>) -> Request) -> Result<T, LiveError> {
        let (reply, result) = oneshot::channel();
        self.requests
            .send(build(reply))
            .await
            .map_err(|_| LiveError::Closed)?;
        result.await.map_err(|_| LiveError::Closed)?
    }

    /// Write a keyboard frame without buffering it for a later owner.
    ///
    /// # Errors
    /// Returns [`LiveError::AutomatedRunning`] during takeover or automation,
    /// or [`LiveError::Closed`] if the terminal cannot accept the frame.
    pub async fn write_interactive(&self, data: impl Into<Bytes>) -> Result<(), LiveError> {
        let _interactive = self
            .control
            .try_read()
            .map_err(|_| LiveError::AutomatedRunning)?;
        let data = data.into();
        self.request(|reply| Request::Write(data, reply)).await
    }

    /// Apply a window size, deferring only the latest size while automation runs.
    ///
    /// # Errors
    /// Returns [`LiveError::Closed`] if the terminal cannot accept the resize.
    pub async fn resize(&self, size: PtySize) -> Result<(), LiveError> {
        self.request(|reply| Request::Resize(size, reply)).await
    }

    /// Take exclusive control at a recognized prompt without sending Enter.
    ///
    /// # Errors
    /// Rejects busy, closed or dirty terminals and unrecognized prompts.
    pub async fn acquire_automation_lease(&self) -> Result<AutomationLease, LiveError> {
        self.acquire(false).await
    }

    /// With explicit user consent, discard pending input using Ctrl+C before takeover.
    ///
    /// # Errors
    /// Rejects busy or closed terminals and refuses takeover without a fresh prompt
    /// after clearing dirty input.
    pub async fn acquire_after_clear_line(&self) -> Result<AutomationLease, LiveError> {
        self.acquire(true).await
    }

    async fn acquire(&self, clear: bool) -> Result<AutomationLease, LiveError> {
        let control = self
            .control
            .clone()
            .try_write_owned()
            .map_err(|_| LiveError::AutomatedRunning)?;
        self.request(|reply| Request::Acquire(clear, control, self.requests.clone(), reply))
            .await
    }

    /// Stop the actor and wait for transport cleanup, bounded to one second.
    pub async fn close(&self) {
        self.stop.notify_one();
        self.closed().await;
    }

    /// Wait for the actor to finish cleanup without initiating shutdown.
    pub async fn closed(&self) {
        let _ = self.terminated.clone().changed().await;
    }

    /// Whether new requests are rejected. Cleanup may still be running.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.requests.is_closed()
    }
}

/// Exclusive writer that keeps its terminal alive. Drop it to return control.
/// Cancelling a command while awaiting a prompt closes the terminal instead.
#[must_use = "dropping the lease returns control to the interactive terminal"]
pub struct AutomationLease {
    _session: mpsc::Sender<Request>,
    _control: OwnedRwLockWriteGuard<()>,
    client: SharedSshClient,
    release: Option<oneshot::Sender<Option<(u64, String)>>>,
    muted: Arc<AtomicBool>,
}

impl AutomationLease {
    /// Attach a recorder with caller-supplied redaction. Raw PTY chunks are not recorded.
    pub fn record_with(&mut self, recorder: super::SessionRecorder) {
        self.client.recorder = Some(recorder);
    }

    /// Last confirmed device mode, without consuming unsolicited output.
    #[must_use]
    pub fn device_mode(&self) -> &str {
        self.client.handler.current_state()
    }

    /// Recheck the current mode after consuming pending output without probing the device.
    ///
    /// # Errors
    /// Returns [`LiveError::PromptUnavailable`] if the terminal is not at a known prompt.
    pub fn refresh_device_mode(&mut self) -> Result<&str, LiveError> {
        self.client.refresh_live_prompt()?;
        Ok(self.device_mode())
    }

    /// Mute the broadcast for the rest of this lease. Recording redaction is separate.
    pub fn suppress_output(&mut self) {
        self.muted.store(true, Ordering::Release);
    }

    /// Run one command, rechecking the device mode immediately before execution.
    ///
    /// # Errors
    /// Returns an error for multi-step input, unavailable prompts or transport failures.
    pub async fn execute_command(&mut self, command: Command) -> Result<Output, ConnectError> {
        let flow = command.into_flow()?;
        if flow.steps.len() != 1 {
            return Err(ConnectError::InvalidCommandFlow(
                "expected a single command".into(),
            ));
        }
        self.execute_flow(flow)
            .await?
            .outputs
            .pop()
            .ok_or(ConnectError::ConnectClosedError)
    }

    /// Run commands in order. Check the returned success flag for device errors.
    ///
    /// # Errors
    /// Returns validation, mode transition, timeout or transport errors.
    pub async fn execute_flow(
        &mut self,
        flow: CommandFlow,
    ) -> Result<CommandFlowOutput, ConnectError> {
        self.client
            .execute_operation_detailed(&SessionOperation::Flow(flow), None)
            .await
            .map(|output| output.into_command_flow_output())
            .map_err(|error| error.into_parts().0)
    }

    /// Keep the same terminal for all forward and rollback operations.
    ///
    /// # Errors
    /// Returns workflow errors. Inspect the result for commit and rollback outcomes.
    pub async fn execute_tx_workflow(
        &mut self,
        workflow: &TxWorkflow,
    ) -> Result<TxWorkflowResult, ConnectError> {
        self.client.execute_tx_workflow(workflow, None).await
    }
}

impl Drop for AutomationLease {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let prompt = self
                .client
                .live
                .as_ref()
                .filter(|_| self.client.is_connected())
                .map(|live| (live.consumed, std::mem::take(&mut self.client.prompt)));
            let _ = release.send(prompt);
        }
    }
}

struct Terminal<S> {
    shell: S,
    incoming: mpsc::Receiver<Request>,
    output: broadcast::Sender<Bytes>,
    stop: Arc<Notify>,
    dirty: Arc<AtomicBool>,
    position: Arc<Mutex<u64>>,
    handler: DeviceHandler,
    encoding: TextEncoding,
    decoder: TextStreamDecoder,
    tail: String,
}

impl<S: ShellIo> Terminal<S> {
    fn publish(&self, data: Bytes) {
        let mut position = self
            .position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *position += 1;
        let _ = self.output.send(data);
    }

    async fn run(mut self) {
        let stop = self.stop.clone();
        tokio::select! {
            biased;
            _ = stop.notified() => (),
            _ = self.interactive() => (),
        }
        self.incoming.close();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), self.shell.close()).await;
    }

    fn observe(&mut self, data: Bytes) {
        let text = self.decoder.decode(&data);
        track_tail(&mut self.tail, &text);
        self.publish(data);
    }

    async fn clear_line(&mut self) -> Result<(), ConnectError> {
        self.tail.clear();
        self.shell.write(Bytes::from_static(b"\x03")).await?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match tokio::time::timeout_at(deadline, self.shell.read()).await {
                Ok(Some(data)) => self.observe(data),
                Ok(None) => return Err(ConnectError::ConnectClosedError),
                Err(_) => return Ok(()),
            }
            if !self.tail.is_empty() && self.handler.read_prompt(&self.tail) {
                self.dirty.store(false, Ordering::Release);
                return Ok(());
            }
        }
    }

    async fn interactive(&mut self) -> Result<(), ConnectError> {
        loop {
            tokio::select! {
                data = self.shell.read() => {
                    let Some(data) = data else { return Ok(()) };
                    self.observe(data);
                }
                request = self.incoming.recv() => match request {
                    Some(Request::Write(data, reply)) => {
                        if reply.is_closed() { continue; }
                        if !data.is_empty() {
                            self.dirty.store(!matches!(data.last(), Some(b'\r' | b'\n' | 3 | 21)), Ordering::Release);
                            self.tail.clear();
                            self.shell.write(data).await?;
                        }
                        let _ = reply.send(Ok(()));
                    }
                    Some(Request::Resize(size, reply)) => {
                        self.shell.resize(size).await?;
                        let _ = reply.send(Ok(()));
                    }
                    Some(Request::Acquire(clear, control, session, reply)) => {
                        if reply.is_closed() {continue;}
                        if clear && self.dirty.load(Ordering::Acquire) { self.clear_line().await?; }
                        match self.resync_prompt() {
                            Err(error) => {
                                drop(control);
                                let _ = reply.send(Err(error));
                            }
                            Ok(()) => self.automated(control, session, reply).await?,
                        }
                    },
                    None => return Ok(()),
                }
            }
        }
    }

    fn resync_prompt(&mut self) -> Result<(), LiveError> {
        if self.dirty.load(Ordering::Acquire) {
            return Err(LiveError::DirtyInput);
        }
        if self.tail.is_empty() || !self.handler.read_prompt(&self.tail) {
            return Err(LiveError::PromptUnavailable);
        }
        self.handler.read(&self.tail);
        Ok(())
    }

    async fn automated(
        &mut self,
        control: OwnedRwLockWriteGuard<()>,
        session: mpsc::Sender<Request>,
        reply: Reply<AutomationLease>,
    ) -> Result<(), ConnectError> {
        let (release, mut released) = oneshot::channel();
        let (sender, mut writes) = mpsc::channel(8);
        let (begin, mut commands) = mpsc::channel(1);
        let (reads, recv) = mpsc::channel(256);
        let private = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(false));
        let client = SharedSshClient {
            client: None,
            live: Some(LiveClient {
                private: private.clone(),
                consumed: 0,
                begin,
            }),
            handler: self.handler.clone(),
            prompt: self.tail.clone(),
            device_addr: "live-pty".into(),
            sender,
            recv,
            deferred_terminal_hooks: Vec::new(),
            in_hook: false,
            auth_digest: [0; 32],
            enable_password_hash: None,
            security_options: Default::default(),
            output_encoding: self.encoding,
            keep_alive_interval: None,
            shutdown: self.stop.clone(),
            recorder: None,
            awaiting_prompt: false,
            closed: false,
        };
        let lease = AutomationLease {
            _session: session,
            _control: control,
            client,
            release: Some(release),
            muted: muted.clone(),
        };
        if reply.send(Ok(lease)).is_err() {
            return Ok(());
        }
        let mut resize = None;
        let mut observed = 0;
        loop {
            let full = reads.capacity() == 0;
            tokio::select! {
                biased;
                prompt = &mut released => {
                    let (consumed, prompt) = prompt.ok().flatten().ok_or(ConnectError::ConnectClosedError)?;
                    if observed == consumed {
                        self.tail = prompt;
                    }
                    if let Some(size) = resize {
                        self.shell.resize(size).await?;
                    }
                    return Ok(());
                }
                Some(request) = commands.recv() => {
                    if request.reply.is_closed() { continue; }
                    if request.consumed != observed {
                        let _ = request.reply.send(Err(LiveError::PromptUnavailable));
                        continue;
                    }
                    self.tail.clear();
                    self.shell.write(Bytes::from(request.command)).await?;
                    let _ = request.reply.send(Ok(()));
                }
                Some(data) = writes.recv() => self.shell.write(Bytes::from(data)).await?,
                request = self.incoming.recv() => match request {
                    Some(Request::Write(_, reply)) => { let _ = reply.send(Err(LiveError::AutomatedRunning)); }
                    Some(Request::Acquire(_, _, _, reply)) => { let _ = reply.send(Err(LiveError::AutomatedRunning)); }
                    Some(Request::Resize(size, reply)) => {
                        resize = Some(size);
                        let _ = reply.send(Ok(()));
                    }
                    None => return Err(ConnectError::ConnectClosedError),
                },
                data = self.shell.read(), if !full => {
                    let data = data.ok_or(ConnectError::ConnectClosedError)?;
                    let text = self.decoder.decode(&data);
                    let visible = !private.load(Ordering::Acquire) && !muted.load(Ordering::Acquire);
                    let position = visible.then(|| self.position.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
                    if !text.is_empty() {
                        track_tail(&mut self.tail, &text);
                        observed += 1;
                        let _ = reads.try_send(text);
                    }
                    if let Some(mut position) = position {
                        *position += 1;
                        let _ = self.output.send(data);
                    }
                }
                _ = reads.reserve(), if full => (),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    struct Script {
        incoming: mpsc::Receiver<Bytes>,
        writes: mpsc::Sender<Bytes>,
    }

    impl ShellIo for Script {
        async fn read(&mut self) -> Option<Bytes> {
            self.incoming.recv().await
        }
        async fn write(&mut self, data: Bytes) -> Result<(), ConnectError> {
            self.writes
                .send(data)
                .await
                .map_err(|_| ConnectError::ConnectClosedError)
        }
        async fn resize(&mut self, _: PtySize) -> Result<(), ConnectError> {
            Ok(())
        }
        async fn close(self) -> Result<(), ConnectError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn unsolicited_mode_changes_survive_handoff_and_drive_the_next_command() {
        let (send, incoming) = mpsc::channel(8);
        let (writes, mut received) = mpsc::channel(8);
        let (live, mut stream) = LiveSharedSession::start(
            Script { incoming, writes },
            crate::templates::cisco().unwrap(),
            TextEncoding::Utf8,
        );
        send.send("router>".into()).await.unwrap();
        stream.recv().await.unwrap();
        let lease = live.acquire_automation_lease().await.unwrap();
        send.send("\r\nrouter(config)#".into()).await.unwrap();
        stream.recv().await.unwrap();
        drop(lease);
        let mut lease = live.acquire_automation_lease().await.unwrap();
        assert_eq!(lease.device_mode(), "config");
        send.send("\r\nrouter".into()).await.unwrap();
        stream.recv().await.unwrap();
        let command = Command {
            mode: "Enable".into(),
            command: "show clock".into(),
            timeout: Some(2),
            ..Default::default()
        };
        assert!(matches!(
            lease.execute_command(command.clone()).await,
            Err(ConnectError::LiveSession(LiveError::PromptUnavailable))
        ));
        assert!(received.try_recv().is_err());
        send.send("#".into()).await.unwrap();
        stream.recv().await.unwrap();
        let drive = async {
            assert_eq!(received.recv().await.unwrap(), "show clock\n");
            send.send("show clock\r\n12:00\r\nrouter#".into())
                .await
                .unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(4), async {
            tokio::join!(lease.execute_command(command), drive)
        })
        .await
        .unwrap();
        assert!(result.unwrap().success);
        assert_eq!(lease.device_mode(), "enable");
        stream.recv().await.unwrap();
        send.send("\r\nrouter>".into()).await.unwrap();
        stream.recv().await.unwrap();
        assert!(matches!(
            lease
                .client
                .live
                .as_ref()
                .unwrap()
                .start_command("wrong\n".into())
                .await,
            Err(LiveError::PromptUnavailable)
        ));
        assert!(received.try_recv().is_err());
        assert_eq!(lease.refresh_device_mode().unwrap(), "login");
    }

    #[tokio::test]
    async fn lease_keeps_shell_alive_without_a_session_handle() {
        let (send, incoming) = mpsc::channel(8);
        let (writes, mut received) = mpsc::channel(8);
        let (live, mut stream) = LiveSharedSession::start(
            Script { incoming, writes },
            crate::templates::cisco().unwrap(),
            TextEncoding::Utf8,
        );
        send.send("router>".into()).await.unwrap();
        stream.recv().await.unwrap();
        let mut lease = live.acquire_automation_lease().await.unwrap();
        drop(live);
        tokio::task::yield_now().await;
        let drive = async {
            assert_eq!(received.recv().await.unwrap(), "show clock\n");
            send.send("show clock\r\nrouter>".into()).await.unwrap();
        };
        let command = Command {
            mode: "Login".into(),
            command: "show clock".into(),
            ..Default::default()
        };
        let (result, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(lease.execute_command(command), drive)
        })
        .await
        .unwrap();
        assert!(result.unwrap().success);
        drop(lease);
        timeout(Duration::from_secs(2), send.closed())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn close_waits_for_transport_cleanup_for_all_callers() {
        struct DelayedClose(oneshot::Sender<()>, oneshot::Receiver<()>);

        impl ShellIo for DelayedClose {
            async fn read(&mut self) -> Option<Bytes> {
                std::future::pending().await
            }
            async fn write(&mut self, _: Bytes) -> Result<(), ConnectError> {
                unreachable!()
            }
            async fn resize(&mut self, _: PtySize) -> Result<(), ConnectError> {
                unreachable!()
            }
            async fn close(self) -> Result<(), ConnectError> {
                self.0.send(()).unwrap();
                self.1.await.unwrap();
                Ok(())
            }
        }

        let (started, closing) = oneshot::channel();
        let (finish, gate) = oneshot::channel();
        let (live, _) = LiveSharedSession::start(
            DelayedClose(started, gate),
            crate::templates::cisco().unwrap(),
            TextEncoding::Utf8,
        );
        let mut close = std::pin::pin!(live.close());
        tokio::select! {
            () = &mut close => panic!("transport cleanup has not started"),
            result = closing => result.unwrap(),
        }
        assert!(live.is_closed());
        assert!(
            timeout(Duration::from_millis(10), &mut close)
                .await
                .is_err()
        );
        assert!(
            timeout(Duration::from_millis(10), live.closed())
                .await
                .is_err()
        );
        finish.send(()).unwrap();
        timeout(Duration::from_secs(1), async {
            tokio::join!(close, live.close(), live.closed())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn manager_preserves_live_session_failures() {
        let (send, incoming) = mpsc::channel(8);
        let (writes, mut received) = mpsc::channel(8);
        let (live, mut stream) = LiveSharedSession::start(
            Script { incoming, writes },
            crate::templates::cisco().unwrap(),
            TextEncoding::Utf8,
        );
        let manager = super::super::SshConnectionManager::new();
        let _registration = manager
            .attach_live_session("terminal", live.clone())
            .unwrap();
        let run = || manager.execute_on_live_session("terminal", CommandFlow::default());
        assert!(matches!(
            run().await,
            Err(ConnectError::LiveSession(LiveError::PromptUnavailable))
        ));
        send.send("router>".into()).await.unwrap();
        stream.recv().await.unwrap();
        let lease = live.acquire_automation_lease().await.unwrap();
        assert!(matches!(
            run().await,
            Err(ConnectError::LiveSession(LiveError::AutomatedRunning))
        ));
        drop(lease);
        live.write_interactive("show ip").await.unwrap();
        assert_eq!(received.recv().await.unwrap(), "show ip");
        assert!(matches!(
            run().await,
            Err(ConnectError::LiveSession(LiveError::DirtyInput))
        ));
        live.close().await;
        assert!(matches!(
            run().await,
            Err(ConnectError::LiveSession(LiveError::Closed))
        ));
        assert!(matches!(
            manager.attach_live_session("closed", live),
            Err(LiveError::Closed)
        ));
    }

    #[tokio::test]
    async fn explicit_clear_requires_a_fresh_prompt_and_never_submits_the_line() {
        let (send, incoming) = mpsc::channel(8);
        let (writes, mut received) = mpsc::channel(8);
        let (live, _output) = LiveSharedSession::start(
            Script { incoming, writes },
            crate::templates::cisco().unwrap(),
            TextEncoding::Utf8,
        );
        let manager = super::super::SshConnectionManager::new();
        let registration = manager
            .attach_live_session("terminal", live.clone())
            .unwrap();
        assert!(matches!(
            manager.attach_live_session("terminal", live.clone()),
            Err(LiveError::AlreadyAttached)
        ));
        assert!(manager.clone().lookup_live_session("terminal").is_some());
        drop(registration);
        assert!(manager.lookup_live_session("terminal").is_none());
        live.write_interactive("show ip").await.unwrap();
        assert_eq!(received.recv().await.unwrap(), "show ip");
        assert!(matches!(
            live.acquire_automation_lease().await,
            Err(LiveError::DirtyInput)
        ));
        let respond = async {
            assert_eq!(received.recv().await.unwrap(), "\x03");
            assert_eq!(
                live.write_interactive("late input\r").await,
                Err(LiveError::AutomatedRunning)
            );
            assert!(matches!(
                live.acquire_automation_lease().await,
                Err(LiveError::AutomatedRunning)
            ));
            send.send(Bytes::from_static(b"^C\r\nrouter>"))
                .await
                .unwrap();
        };
        let (lease, ()) = tokio::join!(live.acquire_after_clear_line(), respond);
        assert_eq!(lease.unwrap().device_mode(), "login");
        assert!(!live.has_dirty_input());
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn public_confirmation_keeps_output_and_private_response_stays_hidden() {
        use crate::session::{CommandInteraction, PromptResponseRule};

        let (send, incoming) = mpsc::channel(8);
        let (writes, mut received) = mpsc::channel(8);
        let (live, mut output) = LiveSharedSession::start(
            Script { incoming, writes },
            crate::templates::cisco().unwrap(),
            TextEncoding::Utf8,
        );
        send.send(Bytes::from_static(b"router>")).await.unwrap();
        output.recv().await.unwrap();
        let mut lease = live.acquire_automation_lease().await.unwrap();
        for (record, answer) in [(false, "private-answer"), (true, "yes")] {
            let command = Command {
                mode: "Login".into(),
                command: "check".into(),
                timeout: Some(2),
                interaction: CommandInteraction::default().push_prompt(
                    PromptResponseRule::new(vec!["Continue:$".into()], format!("{answer}\n"))
                        .with_record_input(record),
                ),
                ..Default::default()
            };
            let reply = async {
                assert_eq!(received.recv().await.unwrap(), "check\n");
                send.send(Bytes::from_static(b"check\r\nContinue:"))
                    .await
                    .unwrap();
                assert_eq!(received.recv().await.unwrap(), format!("{answer}\n"));
                send.send(Bytes::from(format!("{answer}\r\ncompleted\r\nrouter>")))
                    .await
                    .unwrap();
            };
            let (result, ()) = timeout(Duration::from_secs(4), async {
                tokio::join!(lease.execute_command(command), reply)
            })
            .await
            .unwrap();
            let result = result.unwrap();
            assert!(result.success);
            assert_eq!(result.content.contains("completed"), record);
            assert_eq!(result.all.contains(answer), record);
            assert_eq!(output.recv().await.unwrap(), "check\r\nContinue:");
            if record {
                assert_eq!(output.recv().await.unwrap(), "yes\r\ncompleted\r\nrouter>");
            }
            assert!(output.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn private_echo_that_looks_like_a_prompt_does_not_finish_the_command() {
        use crate::session::{
            CommandInteraction, PromptResponseRule, SessionRecordLevel, SessionRecorder,
        };

        let (send, incoming) = mpsc::channel(8);
        let (writes, mut received) = mpsc::channel(8);
        let (live, mut stream) = LiveSharedSession::start(
            Script { incoming, writes },
            crate::templates::cisco().unwrap(),
            TextEncoding::Utf8,
        );
        send.send(Bytes::from_static(b"router>")).await.unwrap();
        stream.recv().await.unwrap();
        let mut lease = live.acquire_automation_lease().await.unwrap();
        let recorder = SessionRecorder::new(SessionRecordLevel::Full);
        lease.record_with(recorder.clone());
        let command = Command {
            mode: "Login".into(),
            command: "check".into(),
            timeout: Some(2),
            interaction: CommandInteraction::default().push_prompt(PromptResponseRule::new(
                vec!["Continue:$".into()],
                "fixture#tail>\n".into(),
            )),
            ..Default::default()
        };
        let drive = async {
            assert_eq!(received.recv().await.unwrap(), "check\n");
            send.send(Bytes::from_static(b"check\r\nContinue:"))
                .await
                .unwrap();
            assert_eq!(received.recv().await.unwrap(), "fixture#tail>\n");
            for chunk in [
                "fixture#",
                "tail>",
                "\r\necho:fixture#",
                "tail>\r\ncompleted\r\nrouter>",
            ] {
                send.send(Bytes::from_static(chunk.as_bytes()))
                    .await
                    .unwrap();
                tokio::task::yield_now().await;
            }
        };
        let (result, ()) = timeout(Duration::from_secs(4), async {
            tokio::join!(lease.execute_command(command), drive)
        })
        .await
        .unwrap();
        let result = result.unwrap();
        assert_eq!(result.prompt.as_deref(), Some("router>"));
        assert!(result.success);
        assert!(!result.all.contains("fixture") && result.content.is_empty());
        assert_eq!(lease.device_mode(), "login");
        let recording = recorder.to_jsonl().unwrap();
        assert!(!recording.contains("fixture") && !recording.contains("tail>"));
        assert_eq!(stream.recv().await.unwrap(), "check\r\nContinue:");
        assert!(stream.try_recv().is_err());
    }

    #[tokio::test]
    async fn private_answer_prefix_does_not_hide_device_failure_or_skip_rollback() {
        use crate::session::{
            CommandInteraction, PromptResponseRule, RollbackPolicy, TxBlock, TxStep,
            TxStepExecutionState,
        };

        let (send, incoming) = mpsc::channel(8);
        let (writes, mut received) = mpsc::channel(8);
        let (live, mut stream) = LiveSharedSession::start(
            Script { incoming, writes },
            crate::templates::cisco().unwrap(),
            TextEncoding::Utf8,
        );
        send.send("router>".into()).await.unwrap();
        stream.recv().await.unwrap();
        let mut lease = live.acquire_automation_lease().await.unwrap();
        let command = |text: &str| Command {
            mode: "Login".into(),
            command: text.into(),
            timeout: Some(2),
            ..Default::default()
        };
        let mut check = command("check");
        check.interaction = CommandInteraction::default().push_prompt(PromptResponseRule::new(
            vec!["Continue:$".into()],
            "% Invalid input suffix\n".into(),
        ));
        let workflow = TxWorkflow {
            name: "check".into(),
            fail_fast: true,
            blocks: vec![TxBlock {
                name: "check".into(),
                fail_fast: true,
                rollback_policy: RollbackPolicy::PerStep,
                steps: vec![
                    TxStep {
                        run: command("first").into(),
                        rollback: Some(command("undo").into()),
                        rollback_on_failure: false,
                    },
                    TxStep {
                        run: check.into(),
                        rollback: None,
                        rollback_on_failure: false,
                    },
                ],
            }],
        };
        let drive = async {
            for (expected, response) in [
                ("first\n", "first\r\nrouter>"),
                ("check\n", "check\r\nContinue:"),
                ("% Invalid input suffix\n", "\r\n% Invalid input\r\nrouter>"),
                ("undo\n", "undo\r\nrouter>"),
            ] {
                assert_eq!(received.recv().await.unwrap(), expected);
                send.send(Bytes::from_static(response.as_bytes()))
                    .await
                    .unwrap();
            }
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(lease.execute_tx_workflow(&workflow), drive)
        })
        .await
        .unwrap();
        let result = result.unwrap();
        assert!(!result.committed);
        assert_eq!(
            result.block_results[0].step_results[1].execution_state,
            TxStepExecutionState::Failed
        );
        assert!(result.block_results[0].rollback_succeeded);
    }

    #[tokio::test]
    async fn slow_observer_and_split_private_echo_do_not_disrupt_command_flow() {
        timeout(Duration::from_secs(5), async {
            let (send, incoming) = mpsc::channel(8);
            let (writes, mut received) = mpsc::channel(8);
            let mut handler = crate::templates::cisco().unwrap();
            handler
                .dyn_param
                .insert("EnablePassword".into(), "fake-secret#suffix\n".into());
            let (live, mut stream) =
                LiveSharedSession::start(Script { incoming, writes }, handler, TextEncoding::Utf8);
            let mut slow = live.subscribe_output().unwrap();
            send.send(Bytes::from_static(b"router>")).await.unwrap();
            stream.recv().await.unwrap();
            let mut lease = live.acquire_automation_lease().await.unwrap();
            let recorder =
                super::super::SessionRecorder::new(super::super::SessionRecordLevel::Full);
            lease.record_with(recorder.clone());
            let drive = async {
                assert_eq!(received.recv().await.unwrap(), "enable\n");
                send.send(Bytes::from_static(b"enable\r\nPassword: "))
                    .await
                    .unwrap();
                assert_eq!(received.recv().await.unwrap(), "fake-secret#suffix\n");
                for chunk in ["\r\necho:fake-", "secret#", "suffix\r\nrouter#"] {
                    send.send(Bytes::from_static(chunk.as_bytes()))
                        .await
                        .unwrap();
                }
                assert_eq!(received.recv().await.unwrap(), "show version\n");
                for _ in 0..300 {
                    send.send(Bytes::from_static(b"line\r\n")).await.unwrap();
                }
                send.send(Bytes::from_static(b"router#")).await.unwrap();
            };
            let observe = async {
                let mut text = String::new();
                while !text.ends_with("router#") {
                    text.push_str(&String::from_utf8_lossy(&stream.recv().await.unwrap()));
                }
                assert!(!text.contains("fake-") && !text.contains("secret"));
                assert_eq!(text.matches("line").count(), 300);
            };
            let command = Command {
                mode: "Enable".into(),
                command: "show version".into(),
                ..Default::default()
            };
            let (result, (), ()) = tokio::join!(lease.execute_command(command), drive, observe);
            let result = result.unwrap();
            assert!(result.success);
            assert!(!result.all.contains("fake-secret"));
            let recording = recorder.to_jsonl().unwrap();
            assert!(!recording.contains("fake-") && !recording.contains("secret"));
            assert!(matches!(
                slow.recv().await,
                Err(broadcast::error::RecvError::Lagged(_))
            ));
            let pending = lease.execute_command(Command {
                mode: "Enable".into(),
                command: "pending".into(),
                ..Default::default()
            });
            tokio::select! {
                _ = pending => panic!("no prompt was sent"),
                data = received.recv() => assert_eq!(data.unwrap(), "pending\n"),
            }
            live.closed().await;
            drop(lease);
            assert_eq!(
                live.write_interactive("must-not-send").await,
                Err(LiveError::Closed)
            );
        })
        .await
        .unwrap();
    }
}

//! Unpooled SSH connections for interactive clients that own their terminal emulator.
//!
//! Authentication starts after host-key verification. Shell I/O preserves raw bytes
//! and does not execute template initialization or device probes.

mod host_keys;
mod logging;
mod telnet;

use std::collections::VecDeque;
use std::net::{Shutdown, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{Channel, ChannelMsg, Disconnect, MethodKind, cipher};
use zeroize::Zeroizing;

use super::security::LegacyHostKeyFallback;
use super::{ConnectionSecurityOptions, SecurityLevel};
use crate::error::ConnectError;

pub use host_keys::{HostIdentity, HostKeyStatus, KnownHosts};
pub use logging::{SessionLogOptions, SessionLogWriter, format_filename_timestamp};
pub use telnet::TelnetShell;

/// Outcome of attempting private-key file authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAuthOutcome {
    /// Server accepted the public key.
    Authenticated,
    /// Server rejected the public key.
    Rejected,
    /// Private key is encrypted and requires a passphrase (or the supplied passphrase was wrong).
    PassphraseRequired,
}

/// Parse a comma-separated `ProxyJump` specification (`user@host[:port],...`) into endpoints.
pub fn parse_jump_chain(spec: &str, default_user: &str) -> Result<Vec<SshEndpoint>, EndpointError> {
    let mut jumps = Vec::new();
    for raw in spec.split(',') {
        let item = raw.trim();
        if item.is_empty() || item.eq_ignore_ascii_case("none") {
            continue;
        }
        let mut endpoint: SshEndpoint = item.parse()?;
        if endpoint.user.is_empty() {
            endpoint.user = default_user.to_owned();
        }
        jumps.push(endpoint);
    }
    Ok(jumps)
}

/// SSH destination, with an empty username if none was supplied when parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshEndpoint {
    pub user: String,
    pub host: String,
    pub port: u16,
}

/// Invalid SSH destination syntax.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum EndpointError {
    #[error("invalid SSH host")]
    InvalidHost,
    #[error("invalid SSH port")]
    InvalidPort,
}

impl std::str::FromStr for SshEndpoint {
    type Err = EndpointError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let (user, address) = input.trim().rsplit_once('@').unwrap_or(("", input.trim()));
        let (host, port) = if let Some(address) = address.strip_prefix('[') {
            let (host, suffix) = address.split_once(']').ok_or(EndpointError::InvalidHost)?;
            let port = if suffix.is_empty() {
                None
            } else {
                Some(suffix.strip_prefix(':').ok_or(EndpointError::InvalidHost)?)
            };
            (host, port)
        } else if address.matches(':').count() == 1 {
            let (host, port) = address.split_once(':').ok_or(EndpointError::InvalidHost)?;
            (host, Some(port))
        } else {
            (address, None)
        };
        if host.is_empty() || host.contains(|c: char| c.is_whitespace() || c.is_control()) {
            return Err(EndpointError::InvalidHost);
        }
        let port = match port {
            Some(port) => port
                .parse::<u16>()
                .map_err(|_| EndpointError::InvalidPort)?,
            None => 22,
        };
        if port == 0 {
            return Err(EndpointError::InvalidPort);
        }
        Ok(Self {
            user: user.into(),
            host: host.into(),
            port,
        })
    }
}

/// Algorithm policy, independent of host-key verification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InteractiveAlgorithms {
    #[default]
    Modern,
    /// Retry with legacy algorithms only when a modern algorithm cannot be negotiated.
    ModernWithLegacyFallback,
    LegacyCompatible,
}

/// Connection timeouts and algorithm preferences for an interactive SSH session.
#[derive(Debug, Clone)]
pub struct InteractiveOptions {
    pub algorithms: InteractiveAlgorithms,
    pub connect_timeout: Duration,
    pub keepalive_interval: Option<Duration>,
}

impl Default for InteractiveOptions {
    fn default() -> Self {
        Self {
            algorithms: InteractiveAlgorithms::Modern,
            connect_timeout: Duration::from_secs(10),
            keepalive_interval: Some(Duration::from_secs(30)),
        }
    }
}

/// PTY dimensions in character cells and pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtySize {
    pub cols: u32,
    pub rows: u32,
    pub width: u32,
    pub height: u32,
}

struct HostKeyVerifier {
    endpoint: String,
    store: KnownHosts,
    identity: Arc<Mutex<Option<HostIdentity>>>,
}

impl client::Handler for HostKeyVerifier {
    type Error = ConnectError;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        let algorithm = key.algorithm().to_string();
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let store = self.store.clone();
        let endpoint = self.endpoint.clone();
        let identity =
            tokio::task::spawn_blocking(move || store.verify(&endpoint, algorithm, fingerprint))
                .await
                .map_err(|error| ConnectError::InternalServerError(error.to_string()))??;
        *self.identity.lock().expect("host-key verifier poisoned") = Some(identity);
        Ok(true)
    }
}

/// An SSH transport whose server identity has already been checked.
/// The caller can use the identity status to decide which credentials to offer.
pub struct InteractiveConnection {
    handle: client::Handle<HostKeyVerifier>,
    tunnels: Vec<client::Handle<HostKeyVerifier>>,
    endpoint: SshEndpoint,
    identity: HostIdentity,
    legacy: bool,
    request_timeout: Duration,
    known_hosts: KnownHosts,
}

fn build_client_config(
    legacy: bool,
    host_key: Option<LegacyHostKeyFallback>,
    keepalive_interval: Option<Duration>,
) -> Arc<client::Config> {
    let mut security = ConnectionSecurityOptions::balanced();
    if legacy {
        security.level = SecurityLevel::LegacyCompatible;
    }
    let mut preferred = host_key
        .and_then(|fallback| security.legacy_host_key_fallback_preferred(fallback))
        .unwrap_or_else(|| security.preferred());
    if legacy {
        preferred.cipher.to_mut().push(cipher::TRIPLE_DES_CBC);
    }
    Arc::new(client::Config {
        preferred,
        keepalive_interval,
        nodelay: true,
        ..Default::default()
    })
}

fn validate_endpoint(endpoint: &SshEndpoint) -> Result<String, ConnectError> {
    if endpoint.host.is_empty()
        || endpoint
            .host
            .contains(|c: char| c.is_whitespace() || c.is_control())
        || endpoint.port == 0
    {
        return Err(ConnectError::ConnectionEstablishmentFailed(
            "invalid SSH endpoint".into(),
        ));
    }
    Ok(endpoint_identity(endpoint))
}

fn endpoint_identity(endpoint: &SshEndpoint) -> String {
    if endpoint.host.contains(':') {
        format!("[{}]:{}", endpoint.host, endpoint.port)
    } else {
        format!("{}:{}", endpoint.host, endpoint.port)
    }
}

fn validate_options(options: &InteractiveOptions) -> Result<(), ConnectError> {
    if options
        .keepalive_interval
        .is_some_and(|interval| interval.is_zero())
    {
        return Err(ConnectError::InvalidKeepAliveConfig(
            "interactive keepalive interval must be greater than zero".into(),
        ));
    }
    Ok(())
}

struct HandshakeGuard(Option<TcpStream>);

impl Drop for HandshakeGuard {
    fn drop(&mut self) {
        if let Some(socket) = self.0.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

async fn connect_transport(
    endpoint: &SshEndpoint,
    config: Arc<client::Config>,
    handler: HostKeyVerifier,
) -> Result<client::Handle<HostKeyVerifier>, ConnectError> {
    let socket = tokio::net::TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .map_err(russh::Error::IO)?;
    if config.nodelay {
        socket.set_nodelay(true).map_err(russh::Error::IO)?;
    }
    let socket = socket.into_std().map_err(russh::Error::IO)?;
    let mut guard = HandshakeGuard(Some(socket.try_clone().map_err(russh::Error::IO)?));
    let stream = tokio::net::TcpStream::from_std(socket).map_err(russh::Error::IO)?;
    let handle = client::connect_stream(config, stream, handler).await?;
    guard.0 = None;
    Ok(handle)
}

impl InteractiveConnection {
    /// Establish and verify a transport before sending any authentication data.
    pub async fn connect(
        endpoint: SshEndpoint,
        store: KnownHosts,
        options: InteractiveOptions,
    ) -> Result<Self, ConnectError> {
        validate_options(&options)?;
        let address = validate_endpoint(&endpoint)?;
        let identity = Arc::new(Mutex::new(None));
        let started = Instant::now();
        let attempt = async |legacy, host_key: Option<LegacyHostKeyFallback>| {
            let config = build_client_config(legacy, host_key, options.keepalive_interval);
            let handler = HostKeyVerifier {
                endpoint: address.clone(),
                store: store.clone(),
                identity: identity.clone(),
            };
            let remaining = options.connect_timeout.saturating_sub(started.elapsed());
            tokio::time::timeout(remaining, connect_transport(&endpoint, config, handler))
                .await
                .map_err(|_| ConnectError::ConnectTimeout(address.clone()))?
        };
        let mut legacy = options.algorithms == InteractiveAlgorithms::LegacyCompatible;
        let mut result = attempt(legacy, None).await;
        if !legacy
            && options.algorithms == InteractiveAlgorithms::ModernWithLegacyFallback
            && matches!(
                &result,
                Err(ConnectError::RusshError(russh::Error::NoCommonAlgo { .. }))
            )
        {
            log::warn!(
                "{address} requires legacy SSH algorithms; retrying with host-key verification"
            );
            legacy = true;
            result = attempt(true, None).await;
        }
        if legacy
            && let Err(ConnectError::RusshError(ref error)) = result
            && let Some(fallback) = LegacyHostKeyFallback::for_error(error)
        {
            log::warn!("{address} requires {fallback:?} host-key negotiation");
            result = attempt(true, Some(fallback)).await;
        }
        let handle = result?;
        let identity = identity
            .lock()
            .expect("host-key verifier poisoned")
            .take()
            .ok_or(ConnectError::RusshError(russh::Error::UnknownKey))?;
        Ok(Self {
            handle,
            tunnels: Vec::new(),
            endpoint,
            identity,
            legacy,
            request_timeout: options.connect_timeout,
            known_hosts: store,
        })
    }

    /// Open a direct-tcpip tunnel through this authenticated jump connection and establish
    /// a verified SSH connection to `target`. Consumes this jump connection and keeps it alive
    /// until the resulting connection/shell is closed.
    pub async fn connect_via(
        self,
        endpoint: SshEndpoint,
        store: KnownHosts,
        options: InteractiveOptions,
    ) -> Result<Self, ConnectError> {
        self.require_trusted_host_key()?;
        validate_options(&options)?;
        let address = validate_endpoint(&endpoint)?;
        let identity = Arc::new(Mutex::new(None));
        let started = Instant::now();
        let jump_handle = self.handle;
        let mut tunnels = self.tunnels;
        let attempt = async |legacy, host_key: Option<LegacyHostKeyFallback>| {
            let remaining = options.connect_timeout.saturating_sub(started.elapsed());
            let channel = tokio::time::timeout(
                remaining,
                jump_handle.channel_open_direct_tcpip(
                    endpoint.host.as_str(),
                    u32::from(endpoint.port),
                    "127.0.0.1",
                    0,
                ),
            )
            .await
            .map_err(|_| ConnectError::ConnectTimeout(address.clone()))?
            .map_err(ConnectError::RusshError)?;
            let config = build_client_config(legacy, host_key, options.keepalive_interval);
            let handler = HostKeyVerifier {
                endpoint: address.clone(),
                store: store.clone(),
                identity: identity.clone(),
            };
            let remaining = options.connect_timeout.saturating_sub(started.elapsed());
            tokio::time::timeout(
                remaining,
                client::connect_stream(config, channel.into_stream(), handler),
            )
            .await
            .map_err(|_| ConnectError::ConnectTimeout(address.clone()))?
        };
        let mut legacy = options.algorithms == InteractiveAlgorithms::LegacyCompatible;
        let mut result = attempt(legacy, None).await;
        if !legacy
            && options.algorithms == InteractiveAlgorithms::ModernWithLegacyFallback
            && matches!(
                &result,
                Err(ConnectError::RusshError(russh::Error::NoCommonAlgo { .. }))
            )
        {
            legacy = true;
            result = attempt(true, None).await;
        }
        if legacy
            && let Err(ConnectError::RusshError(ref error)) = result
            && let Some(fallback) = LegacyHostKeyFallback::for_error(error)
        {
            result = attempt(true, Some(fallback)).await;
        }
        let handle = result?;
        let identity = identity
            .lock()
            .expect("host-key verifier poisoned")
            .take()
            .ok_or(ConnectError::RusshError(russh::Error::UnknownKey))?;
        tunnels.push(jump_handle);
        Ok(Self {
            handle,
            tunnels,
            endpoint,
            identity,
            legacy,
            request_timeout: options.connect_timeout,
            known_hosts: store,
        })
    }

    /// The verified host key and whether it was already recorded.
    pub fn host_identity(&self) -> &HostIdentity {
        &self.identity
    }

    /// Persist a first-use host key after the caller has accepted its fingerprint.
    pub fn accept_host_key(&mut self) -> Result<(), ConnectError> {
        if self.identity.status == HostKeyStatus::FirstUse {
            self.known_hosts.trust(
                &endpoint_identity(&self.endpoint),
                &self.identity.algorithm,
                &self.identity.fingerprint,
            )?;
            self.identity.status = HostKeyStatus::Known;
        }
        Ok(())
    }

    fn require_trusted_host_key(&self) -> Result<(), ConnectError> {
        if self.identity.status == HostKeyStatus::Known {
            Ok(())
        } else {
            Err(ConnectError::HostKeyNotTrusted(endpoint_identity(
                &self.endpoint,
            )))
        }
    }

    /// Whether the connection used the legacy-compatible preference list.
    pub fn uses_legacy_algorithms(&self) -> bool {
        self.legacy
    }

    /// Try authenticating through the local `ssh-agent` (`SSH_AUTH_SOCK`).
    /// Returns `Ok(false)` when no agent is running or no identity is accepted.
    pub async fn authenticate_agent(&mut self) -> Result<bool, ConnectError> {
        self.require_trusted_host_key()?;
        #[cfg(not(target_os = "windows"))]
        {
            let Ok(mut agent) = russh::keys::agent::client::AgentClient::connect_env().await else {
                return Ok(false);
            };
            let Ok(identities) = agent.request_identities().await else {
                return Ok(false);
            };
            let hash = self.handle.best_supported_rsa_hash().await?.flatten();
            let user = self.endpoint.user.as_str();
            for identity in identities {
                let key = match identity {
                    russh::keys::agent::AgentIdentity::PublicKey { key, .. } => key,
                    russh::keys::agent::AgentIdentity::Certificate { .. } => continue,
                };
                let alg = key.algorithm().is_rsa().then_some(hash).flatten();
                match self
                    .handle
                    .authenticate_publickey_with(user, key, alg, &mut agent)
                    .await
                {
                    Ok(AuthResult::Success) => return Ok(true),
                    Ok(AuthResult::Failure { .. }) | Err(_) => continue,
                }
            }
            Ok(false)
        }
        #[cfg(target_os = "windows")]
        {
            Ok(false)
        }
    }

    /// Try password authentication, then a keyboard-interactive password prompt.
    /// Other challenges require their own responses and are never given the password.
    pub async fn authenticate_password(&mut self, password: &str) -> Result<bool, ConnectError> {
        self.require_trusted_host_key()?;
        let user = self.endpoint.user.as_str();
        match self.handle.authenticate_password(user, password).await? {
            AuthResult::Success => return Ok(true),
            AuthResult::Failure {
                remaining_methods,
                partial_success,
            } if partial_success
                || !remaining_methods.contains(&MethodKind::KeyboardInteractive) =>
            {
                return Ok(false);
            }
            AuthResult::Failure { .. } => {}
        }
        let mut response = self
            .handle
            .authenticate_keyboard_interactive_start(user, None)
            .await?;
        let mut answered_password = false;
        for _ in 0..5 {
            let prompts = match response {
                KeyboardInteractiveAuthResponse::Success => return Ok(true),
                KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
                KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => prompts,
            };
            let answers = match prompts.as_slice() {
                [] => Vec::new(),
                [prompt]
                    if !answered_password && !prompt.echo && is_password_prompt(&prompt.prompt) =>
                {
                    answered_password = true;
                    vec![password.to_owned()]
                }
                _ => return Ok(false),
            };
            response = self
                .handle
                .authenticate_keyboard_interactive_respond(answers)
                .await?;
        }
        Ok(matches!(response, KeyboardInteractiveAuthResponse::Success))
    }

    /// Authenticate with a private key file using rneter's in-process key policy.
    pub async fn authenticate_key_file(&mut self, path: &Path) -> Result<bool, ConnectError> {
        match self
            .authenticate_key_file_with_passphrase(path, None)
            .await?
        {
            KeyAuthOutcome::Authenticated => Ok(true),
            KeyAuthOutcome::Rejected => Ok(false),
            KeyAuthOutcome::PassphraseRequired => Err(ConnectError::InvalidSshAuth(format!(
                "{}: private key is encrypted and requires a passphrase",
                path.display()
            ))),
        }
    }

    /// Authenticate with a private key file and optional passphrase.
    /// Returns [`KeyAuthOutcome::PassphraseRequired`] when the key is encrypted and needs
    /// a (different) passphrase.
    pub async fn authenticate_key_file_with_passphrase(
        &mut self,
        path: &Path,
        passphrase: Option<&str>,
    ) -> Result<KeyAuthOutcome, ConnectError> {
        self.require_trusted_host_key()?;
        let data = Zeroizing::new(tokio::fs::read_to_string(path).await.map_err(|error| {
            ConnectError::InvalidSshAuth(format!("{}: {error}", path.display()))
        })?);
        let key = match russh::keys::decode_secret_key(&data, passphrase) {
            Ok(key) => key,
            Err(russh::keys::Error::KeyIsEncrypted) => {
                return Ok(KeyAuthOutcome::PassphraseRequired);
            }
            Err(_) if passphrase.is_some() => {
                // Wrong passphrase fails decryption for encrypted keys.
                if matches!(
                    russh::keys::decode_secret_key(&data, None),
                    Err(russh::keys::Error::KeyIsEncrypted)
                ) {
                    return Ok(KeyAuthOutcome::PassphraseRequired);
                }
                return Err(ConnectError::InvalidSshAuth(format!(
                    "{}: failed to decode private key",
                    path.display()
                )));
            }
            Err(error) => {
                return Err(ConnectError::InvalidSshAuth(format!(
                    "{}: failed to decode private key: {error}",
                    path.display()
                )));
            }
        };
        if key.algorithm().is_rsa() {
            return Err(ConnectError::InvalidSshAuth(
                "interactive RSA private-key authentication is disabled by policy. Use Ed25519/ECDSA or ssh-agent"
                    .to_string(),
            ));
        }
        let hash = self.handle.best_supported_rsa_hash().await?.flatten();
        let accepted = self
            .handle
            .authenticate_publickey(
                self.endpoint.user.as_str(),
                PrivateKeyWithHashAlg::new(Arc::new(key), hash),
            )
            .await?
            .success();
        Ok(if accepted {
            KeyAuthOutcome::Authenticated
        } else {
            KeyAuthOutcome::Rejected
        })
    }

    /// Open a PTY and start the remote shell. Returns after the server accepts both requests.
    pub async fn open_shell(
        self,
        terminal: &str,
        size: PtySize,
    ) -> Result<InteractiveShell, ConnectError> {
        self.require_trusted_host_key()?;
        let target = format!("{}:{}", self.endpoint.host, self.endpoint.port);
        let tunnels = self.tunnels;
        let start = async {
            let mut channel = self.handle.channel_open_session().await?;
            let mut pending = VecDeque::new();
            channel
                .request_pty(
                    true,
                    terminal,
                    size.cols,
                    size.rows,
                    size.width,
                    size.height,
                    &[],
                )
                .await?;
            wait_for_request(&mut channel, "PTY request", &target, &mut pending).await?;
            channel.request_shell(true).await?;
            wait_for_request(&mut channel, "shell request", &target, &mut pending).await?;
            Ok(InteractiveShell {
                handle: self.handle,
                tunnels,
                channel,
                pending,
            })
        };
        tokio::time::timeout(self.request_timeout, start)
            .await
            .map_err(|_| {
                ConnectError::InitTimeout(format!("opening interactive shell for {target}"))
            })?
    }
}

fn is_password_prompt(prompt: &str) -> bool {
    let prompt = prompt.trim().trim_end_matches([':', '：']).trim_end();
    let prompt = prompt.to_ascii_lowercase();
    prompt == "password"
        || prompt == "密码"
        || prompt
            .strip_suffix(" password")
            .is_some_and(|account| account.ends_with("'s") && account.contains('@'))
}

async fn wait_for_request(
    channel: &mut Channel<client::Msg>,
    request: &'static str,
    target: &str,
    pending: &mut VecDeque<Bytes>,
) -> Result<(), ConnectError> {
    let mut buffered: usize = pending.iter().map(Bytes::len).sum();
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure) => {
                return Err(ConnectError::InteractiveRequestRejected(request));
            }
            Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                buffered = buffered.saturating_add(data.len());
                if buffered > 1 << 20 {
                    return Err(ConnectError::InitTimeout(format!(
                        "too much output before {request} acknowledgement"
                    )));
                }
                pending.push_back(data);
            }
            Some(ChannelMsg::Eof | ChannelMsg::Close) | None => {
                return Err(ConnectError::channel_disconnect_stage(request, target));
            }
            Some(_) => {}
        }
    }
}

/// A single remote shell with raw byte I/O and an independently sized PTY.
pub struct InteractiveShell {
    handle: client::Handle<HostKeyVerifier>,
    tunnels: Vec<client::Handle<HostKeyVerifier>>,
    channel: Channel<client::Msg>,
    pending: VecDeque<Bytes>,
}

impl InteractiveShell {
    /// Send terminal input without character encoding or newline conversion.
    pub async fn write(&self, bytes: impl Into<Bytes>) -> Result<(), ConnectError> {
        self.channel.data_bytes(bytes).await?;
        Ok(())
    }

    /// Read the next raw output packet. Returns `None` on EOF or close.
    pub async fn read(&mut self) -> Option<Bytes> {
        if let Some(data) = self.pending.pop_front() {
            return Some(data);
        }
        loop {
            match self.channel.wait().await? {
                ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                    return Some(data);
                }
                ChannelMsg::Eof | ChannelMsg::Close => return None,
                _ => {}
            }
        }
    }

    /// Inform the remote process that the terminal size changed.
    pub async fn resize(&self, size: PtySize) -> Result<(), ConnectError> {
        self.channel
            .window_change(size.cols, size.rows, size.width, size.height)
            .await?;
        Ok(())
    }

    /// Close the dedicated connection and any upstream jump-host tunnels.
    pub async fn close(self) -> Result<(), ConnectError> {
        let result = self
            .handle
            .disconnect(Disconnect::ByApplication, "", "en")
            .await;
        for tunnel in self.tunnels.into_iter().rev() {
            let _ = tunnel.disconnect(Disconnect::ByApplication, "", "en").await;
        }
        result?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::time::timeout;

    #[tokio::test]
    async fn cancelled_and_timed_out_handshakes_close_the_transport_after_identification() {
        let root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let wait = Duration::from_secs(5);
        for cancel in [true, false] {
            let endpoint = SshEndpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
                user: "fixture".into(),
            };
            let options = InteractiveOptions {
                connect_timeout: if cancel { wait } else { Duration::from_secs(1) },
                ..Default::default()
            };
            let opening = tokio::spawn(InteractiveConnection::connect(
                endpoint,
                KnownHosts::new(root.path().join("known_hosts")),
                options,
            ));
            let (peer, _) = timeout(wait, listener.accept()).await.unwrap().unwrap();
            let mut peer = BufReader::new(peer);
            peer.write_all(b"SSH-2.0-test\r\n").await.unwrap();
            let mut banner = String::new();
            timeout(wait, peer.read_line(&mut banner))
                .await
                .unwrap()
                .unwrap();
            assert!(banner.starts_with("SSH-2.0-"));
            timeout(wait, peer.read_u8()).await.unwrap().unwrap();
            if cancel {
                opening.abort();
                assert!(opening.await.is_err_and(|error| error.is_cancelled()));
            } else {
                assert!(matches!(
                    timeout(wait, opening).await.unwrap().unwrap(),
                    Err(ConnectError::ConnectTimeout(_))
                ));
            }
            timeout(wait, peer.read_to_end(&mut Vec::new()))
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[test]
    fn only_answers_password_challenges() {
        for prompt in ["Password: ", "admin@router's password:", "密码："] {
            assert!(is_password_prompt(prompt));
        }
        for prompt in ["One-time password:", "OTP:", "Token:", "New password:", ""] {
            assert!(!is_password_prompt(prompt));
        }
    }

    #[test]
    fn parses_proxy_jump_chains() {
        let chain = parse_jump_chain("bastion, ops@jump2:2222, none", "admin").unwrap();
        assert_eq!(
            chain,
            vec![
                SshEndpoint {
                    user: "admin".into(),
                    host: "bastion".into(),
                    port: 22
                },
                SshEndpoint {
                    user: "ops".into(),
                    host: "jump2".into(),
                    port: 2222
                },
            ]
        );
    }

    #[test]
    fn rejects_zero_keepalive_interval() {
        assert!(matches!(
            validate_options(&InteractiveOptions {
                keepalive_interval: Some(Duration::ZERO),
                ..InteractiveOptions::default()
            }),
            Err(ConnectError::InvalidKeepAliveConfig(_))
        ));
        assert!(validate_options(&InteractiveOptions::default()).is_ok());
    }

    #[test]
    fn formats_ipv6_host_key_identity_without_ambiguity() {
        let endpoint = SshEndpoint {
            user: "admin".into(),
            host: "2001:db8::1".into(),
            port: 2222,
        };
        assert_eq!(validate_endpoint(&endpoint).unwrap(), "[2001:db8::1]:2222");
    }
}

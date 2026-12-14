//! Minimal async Telnet interactive shell client (RFC 854 + NAWS + TTYPE).

use std::collections::VecDeque;
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::PtySize;
use crate::error::ConnectError;

const IAC: u8 = 255;
const DONT: u8 = 254;
const DO: u8 = 253;
const WONT: u8 = 252;
const WILL: u8 = 251;
const SB: u8 = 250;
const SE: u8 = 240;

const OPT_ECHO: u8 = 1;
const OPT_SGA: u8 = 3;
const OPT_TTYPE: u8 = 24;
const OPT_NAWS: u8 = 31;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseState {
    Data,
    Iac,
    Command(u8),
    Subneg,
    SubnegIac,
}

/// Interactive Telnet connection with PTY resize (NAWS) and terminal-type negotiation.
pub struct TelnetShell {
    stream: TcpStream,
    terminal: String,
    size: PtySize,
    naws_enabled: bool,
    state: ParseState,
    subneg: Vec<u8>,
    buf: Vec<u8>,
    pending: VecDeque<u8>,
    replies: Vec<u8>,
    reply_offset: usize,
    local_ttype: bool,
    local_sga: bool,
    remote_echo: bool,
    remote_sga: bool,
    refused_remote: [bool; 256],
    refused_local: [bool; 256],
}

impl TelnetShell {
    /// Connect to a Telnet server (`host:port`).
    pub async fn connect(
        host: &str,
        port: u16,
        terminal: &str,
        size: PtySize,
        timeout: Duration,
    ) -> Result<Self, ConnectError> {
        let address = format!("{host}:{port}");
        let stream = tokio::time::timeout(timeout, TcpStream::connect((host, port)))
            .await
            .map_err(|_| ConnectError::ConnectTimeout(address.clone()))?
            .map_err(|e| ConnectError::ConnectionEstablishmentFailed(format!("{address}: {e}")))?;
        let _ = stream.set_nodelay(true);
        Ok(Self {
            stream,
            terminal: terminal.to_owned(),
            size,
            naws_enabled: false,
            state: ParseState::Data,
            subneg: Vec::new(),
            buf: vec![0u8; 4096],
            pending: VecDeque::new(),
            replies: Vec::new(),
            reply_offset: 0,
            local_ttype: false,
            local_sga: false,
            remote_echo: false,
            remote_sga: false,
            refused_remote: [false; 256],
            refused_local: [false; 256],
        })
    }

    /// Write raw terminal input bytes, escaping literal `0xFF` (IAC).
    pub async fn write(&mut self, bytes: impl Into<Bytes>) -> Result<(), ConnectError> {
        self.flush_replies().await?;
        let bytes = bytes.into();
        if !bytes.contains(&IAC) {
            self.stream
                .write_all(&bytes)
                .await
                .map_err(|e| ConnectError::ConnectionEstablishmentFailed(e.to_string()))?;
            return Ok(());
        }
        let mut escaped = Vec::with_capacity(bytes.len() + 8);
        for &b in &bytes {
            escaped.push(b);
            if b == IAC {
                escaped.push(IAC);
            }
        }
        self.stream
            .write_all(&escaped)
            .await
            .map_err(|e| ConnectError::ConnectionEstablishmentFailed(e.to_string()))?;
        Ok(())
    }

    /// Send a Telnet NAWS subnegotiation if the peer agreed to NAWS.
    pub async fn resize(&mut self, size: PtySize) -> Result<(), ConnectError> {
        self.size = size;
        if self.naws_enabled {
            self.append_naws();
            self.flush_replies().await?;
        }
        Ok(())
    }

    fn append_naws(&mut self) {
        let cols = (self.size.cols.min(u16::MAX as u32) as u16).to_be_bytes();
        let rows = (self.size.rows.min(u16::MAX as u32) as u16).to_be_bytes();
        let mut pkt = Vec::with_capacity(14);
        pkt.extend_from_slice(&[IAC, SB, OPT_NAWS]);
        for b in [cols[0], cols[1], rows[0], rows[1]] {
            pkt.push(b);
            if b == IAC {
                pkt.push(IAC);
            }
        }
        pkt.extend_from_slice(&[IAC, SE]);
        self.replies.extend(pkt);
    }

    async fn flush_replies(&mut self) -> Result<(), ConnectError> {
        while self.reply_offset < self.replies.len() {
            self.stream
                .writable()
                .await
                .map_err(|error| ConnectError::ConnectionEstablishmentFailed(error.to_string()))?;
            match self.stream.try_write(&self.replies[self.reply_offset..]) {
                Ok(0) => {
                    return Err(ConnectError::ConnectionEstablishmentFailed(
                        "Telnet socket closed during negotiation".into(),
                    ));
                }
                Ok(written) => self.reply_offset += written,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(error) => {
                    return Err(ConnectError::ConnectionEstablishmentFailed(
                        error.to_string(),
                    ));
                }
            }
        }
        self.replies.clear();
        self.reply_offset = 0;
        Ok(())
    }

    /// Read the next chunk of payload bytes after processing Telnet IAC commands.
    pub async fn read(&mut self) -> Option<Bytes> {
        loop {
            self.flush_replies().await.ok()?;
            if !self.pending.is_empty() {
                let n = self.pending.len().min(4096);
                return Some(Bytes::from(self.pending.drain(..n).collect::<Vec<_>>()));
            }
            let n = match self.stream.read(&mut self.buf).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => n,
            };
            self.process_buffer(n);
        }
    }

    fn process_buffer(&mut self, count: usize) {
        let out = &mut self.pending;
        let replies = &mut self.replies;
        let mut send_naws_now = false;
        for &b in &self.buf[..count] {
            match self.state {
                ParseState::Data => {
                    if b == IAC {
                        self.state = ParseState::Iac;
                    } else {
                        out.push_back(b);
                    }
                }
                ParseState::Iac => match b {
                    IAC => {
                        out.push_back(IAC);
                        self.state = ParseState::Data;
                    }
                    DO | DONT | WILL | WONT => self.state = ParseState::Command(b),
                    SB => {
                        self.subneg.clear();
                        self.state = ParseState::Subneg;
                    }
                    _ => self.state = ParseState::Data,
                },
                ParseState::Command(cmd) => {
                    self.state = ParseState::Data;
                    match (cmd, b) {
                        (DO, OPT_NAWS | OPT_TTYPE | OPT_SGA) => {
                            let enabled = match b {
                                OPT_NAWS => &mut self.naws_enabled,
                                OPT_TTYPE => &mut self.local_ttype,
                                _ => &mut self.local_sga,
                            };
                            if !*enabled {
                                *enabled = true;
                                replies.extend_from_slice(&[IAC, WILL, b]);
                                send_naws_now |= b == OPT_NAWS;
                            }
                        }
                        (DONT, OPT_NAWS | OPT_TTYPE | OPT_SGA) => {
                            let enabled = match b {
                                OPT_NAWS => &mut self.naws_enabled,
                                OPT_TTYPE => &mut self.local_ttype,
                                _ => &mut self.local_sga,
                            };
                            if *enabled {
                                *enabled = false;
                                replies.extend_from_slice(&[IAC, WONT, b]);
                            }
                        }
                        (DO, opt) if !self.refused_local[opt as usize] => {
                            self.refused_local[opt as usize] = true;
                            replies.extend_from_slice(&[IAC, WONT, opt]);
                        }
                        (WILL, OPT_ECHO | OPT_SGA) => {
                            let enabled = if b == OPT_ECHO {
                                &mut self.remote_echo
                            } else {
                                &mut self.remote_sga
                            };
                            if !*enabled {
                                *enabled = true;
                                replies.extend_from_slice(&[IAC, DO, b]);
                            }
                        }
                        (WONT, OPT_ECHO) => self.remote_echo = false,
                        (WONT, OPT_SGA) => self.remote_sga = false,
                        (WILL, opt) if !self.refused_remote[opt as usize] => {
                            self.refused_remote[opt as usize] = true;
                            replies.extend_from_slice(&[IAC, DONT, opt]);
                        }
                        _ => {}
                    }
                }
                ParseState::Subneg => {
                    if b == IAC {
                        self.state = ParseState::SubnegIac;
                    } else if self.subneg.len() < 128 {
                        self.subneg.push(b);
                    }
                }
                ParseState::SubnegIac => match b {
                    SE => {
                        self.state = ParseState::Data;
                        if self.local_ttype && self.subneg.as_slice() == [OPT_TTYPE, 1] {
                            replies.extend_from_slice(&[IAC, SB, OPT_TTYPE, 0]);
                            replies.extend_from_slice(self.terminal.as_bytes());
                            replies.extend_from_slice(&[IAC, SE]);
                        }
                        self.subneg.clear();
                    }
                    IAC => {
                        if self.subneg.len() < 128 {
                            self.subneg.push(IAC);
                        }
                        self.state = ParseState::Subneg;
                    }
                    _ => {
                        self.state = ParseState::Data;
                        self.subneg.clear();
                    }
                },
            }
        }
        if send_naws_now && self.naws_enabled {
            self.append_naws();
        }
    }

    pub async fn close(mut self) -> Result<(), ConnectError> {
        let _ = self.stream.shutdown().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn connected_pair() -> (TelnetShell, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shell = TelnetShell::connect(
            "127.0.0.1",
            port,
            "xterm-256color",
            PtySize {
                cols: 100,
                rows: 30,
                width: 0,
                height: 0,
            },
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        (shell, listener.accept().await.unwrap().0)
    }

    fn feed(shell: &mut TelnetShell, input: &[u8]) {
        shell.buf[..input.len()].copy_from_slice(input);
        shell.process_buffer(input.len());
    }

    #[tokio::test]
    async fn negotiates_naws_and_streams_payload() {
        let (mut shell, mut peer) = connected_pair().await;
        peer.write_all(&[IAC, DO, OPT_NAWS, b'R']).await.unwrap();
        peer.shutdown().await.unwrap();
        assert_eq!(&shell.read().await.unwrap()[..], b"R");
        shell.close().await.unwrap();
        let mut reply = Vec::new();
        peer.read_to_end(&mut reply).await.unwrap();
        assert_eq!(
            reply,
            [
                IAC, WILL, OPT_NAWS, IAC, SB, OPT_NAWS, 0, 100, 0, 30, IAC, SE
            ]
        );
    }

    #[tokio::test]
    async fn does_not_send_naws_when_peer_disables_it_in_the_same_packet() {
        let (mut shell, _peer) = connected_pair().await;
        feed(
            &mut shell,
            &[IAC, DO, OPT_NAWS, IAC, DONT, OPT_NAWS, b'R', b'>'],
        );
        assert_eq!(shell.replies, [IAC, WILL, OPT_NAWS, IAC, WONT, OPT_NAWS]);
        assert_eq!(shell.pending, *b"R>");
    }

    #[tokio::test]
    async fn parses_negotiation_commands_split_across_reads() {
        let (mut shell, _peer) = connected_pair().await;
        for byte in [IAC, DO, OPT_NAWS, IAC, DO, OPT_NAWS, b'R', IAC, IAC] {
            feed(&mut shell, &[byte]);
        }
        assert_eq!(
            shell.replies,
            [
                IAC, WILL, OPT_NAWS, IAC, SB, OPT_NAWS, 0, 100, 0, 30, IAC, SE
            ]
        );
        assert_eq!(shell.pending, [b'R', IAC]);
    }

    #[tokio::test]
    async fn terminal_type_is_reported_only_while_enabled() {
        let (mut shell, _peer) = connected_pair().await;
        let request = [IAC, SB, OPT_TTYPE, 1, IAC, SE];
        feed(&mut shell, &request);
        assert!(shell.replies.is_empty());
        feed(&mut shell, &[IAC, DO, OPT_TTYPE]);
        for byte in request {
            feed(&mut shell, &[byte]);
        }
        feed(&mut shell, &[IAC, DONT, OPT_TTYPE]);
        feed(&mut shell, &request);
        assert_eq!(
            shell.replies,
            b"\xff\xfb\x18\xff\xfa\x18\x00xterm-256color\xff\xf0\xff\xfc\x18"
        );
    }
}

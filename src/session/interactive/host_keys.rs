use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::Duration;

use super::{InteractiveConnection, endpoint_identity};
use crate::error::ConnectError;

/// Whether an endpoint's exact public key was already recorded before this connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyStatus {
    Known,
    FirstUse,
}

/// Host identity obtained during the SSH handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostIdentity {
    pub status: HostKeyStatus,
    pub algorithm: String,
    pub fingerprint: String,
}

/// Result of comparing the accepted key against the store under its exclusive lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyAcceptance {
    /// This operation appended and synced the fingerprint.
    Pinned,
    /// The same key was already trusted, possibly by a concurrent caller.
    AlreadyKnown,
}

/// An exclusive first-use decision. Drop to release the lock without appending a key.
#[must_use]
pub struct PendingHostKey<'connection> {
    connection: &'connection mut InteractiveConnection,
    entry: Option<LockedEntry>,
}

impl InteractiveConnection {
    /// Wait up to the connection timeout for a first-use decision without writing a pin.
    /// Dropping the future cancels the wait. Keep the resulting guard short-lived.
    ///
    /// # Errors
    /// Returns a host-key error on a conflict, lock timeout or storage failure.
    pub async fn prepare_host_key_acceptance(
        &mut self,
    ) -> Result<PendingHostKey<'_>, ConnectError> {
        let entry = if self.identity.status == HostKeyStatus::FirstUse {
            self.known_hosts
                .inspect(
                    &endpoint_identity(&self.endpoint),
                    &self.identity,
                    true,
                    self.request_timeout,
                )
                .await?
        } else {
            None
        };
        Ok(PendingHostKey {
            connection: self,
            entry,
        })
    }
}

impl PendingHostKey<'_> {
    /// Commit the decision synchronously without waiting for another file lock.
    ///
    /// # Errors
    /// Returns a storage error if the fingerprint cannot be written or synced.
    pub fn commit(self) -> Result<HostKeyAcceptance, ConnectError> {
        let connection = self.connection;
        let Some(entry) = self.entry else {
            return Ok(HostKeyAcceptance::AlreadyKnown);
        };
        let outcome = entry
            .persist(
                &endpoint_identity(&connection.endpoint),
                &connection.identity.algorithm,
                &connection.identity.fingerprint,
            )
            .map_err(|source| connection.known_hosts.error(source))?;
        connection.identity.status = HostKeyStatus::Known;
        Ok(outcome)
    }
}

struct LockedEntry {
    file: File,
    matched: bool,
    needs_newline: bool,
}

impl LockedEntry {
    fn persist(
        mut self,
        endpoint: &str,
        algorithm: &str,
        fingerprint: &str,
    ) -> io::Result<HostKeyAcceptance> {
        if self.matched {
            return Ok(HostKeyAcceptance::AlreadyKnown);
        }
        self.file.seek(SeekFrom::End(0))?;
        let separator = if self.needs_newline { "\n" } else { "" };
        writeln!(self.file, "{separator}{endpoint} {algorithm} {fingerprint}")?;
        self.file.sync_data()?;
        Ok(HostKeyAcceptance::Pinned)
    }
}

/// A fingerprint store with trust on first use. Entries are `host:port algorithm SHA256:fingerprint`.
/// The path belongs to the caller, allowing an application to retain its existing trust records.
#[derive(Debug, Clone)]
pub struct KnownHosts {
    path: PathBuf,
}

impl KnownHosts {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub(super) async fn verify(
        &self,
        endpoint: &str,
        algorithm: String,
        fingerprint: String,
        timeout: Duration,
    ) -> Result<HostIdentity, ConnectError> {
        let mut identity = HostIdentity {
            status: HostKeyStatus::FirstUse,
            algorithm,
            fingerprint,
        };
        if self
            .inspect(endpoint, &identity, false, timeout)
            .await?
            .is_some_and(|entry| entry.matched)
        {
            identity.status = HostKeyStatus::Known;
        }
        Ok(identity)
    }

    fn error(&self, source: io::Error) -> ConnectError {
        ConnectError::HostKeyStore {
            path: self.path.clone(),
            source,
        }
    }

    fn open(&self, create: bool) -> io::Result<File> {
        if create
            && let Some(parent) = self
                .path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(create)
            .truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&self.path)
    }

    async fn inspect(
        &self,
        endpoint: &str,
        identity: &HostIdentity,
        create: bool,
        timeout: Duration,
    ) -> Result<Option<LockedEntry>, ConnectError> {
        tokio::time::timeout(timeout, async {
            loop {
                let store = self.clone();
                let endpoint = endpoint.to_owned();
                let identity = identity.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let file = match store.open(create) {
                        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => {
                            return Ok(None);
                        }
                        result => result.map_err(|source| store.error(source))?,
                    };
                    match file.try_lock() {
                        Ok(()) => store
                            .read_entry(file, &endpoint, &identity.algorithm, &identity.fingerprint)
                            .map(Some),
                        Err(TryLockError::WouldBlock) => {
                            Err(store.error(io::ErrorKind::WouldBlock.into()))
                        }
                        Err(TryLockError::Error(source)) => Err(store.error(source)),
                    }
                })
                .await
                .map_err(|_| self.error(io::Error::other("host key worker failed")))?;
                match result {
                    Err(ConnectError::HostKeyStore { source, .. })
                        if source.kind() == io::ErrorKind::WouldBlock =>
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    other => return other,
                }
            }
        })
        .await
        .map_err(|_| self.error(io::ErrorKind::TimedOut.into()))?
    }

    fn read_entry(
        &self,
        mut file: File,
        endpoint: &str,
        algorithm: &str,
        fingerprint: &str,
    ) -> Result<LockedEntry, ConnectError> {
        let mut text = String::new();
        file.read_to_string(&mut text)
            .map_err(|source| self.error(source))?;
        let mut expected = None;
        let mut matched = false;
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split_whitespace();
            let (Some(host), Some(kind), Some(saved)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(self.error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "malformed host-key record",
                )));
            };
            if host == endpoint {
                if kind == algorithm && saved == fingerprint {
                    matched = true;
                } else {
                    expected.get_or_insert_with(|| format!("{kind} {saved}"));
                }
            }
        }
        if let Some(expected) = expected {
            return Err(ConnectError::HostKeyChanged {
                endpoint: endpoint.to_string(),
                expected,
                received: format!("{algorithm} {fingerprint}"),
            });
        }
        Ok(LockedEntry {
            file,
            matched,
            needs_newline: !text.is_empty() && !text.ends_with('\n'),
        })
    }

    pub(super) fn trust(
        &self,
        endpoint: &str,
        algorithm: &str,
        fingerprint: &str,
    ) -> Result<(), ConnectError> {
        let file = self.open(true).map_err(|source| self.error(source))?;
        file.lock().map_err(|source| self.error(source))?;
        self.read_entry(file, endpoint, algorithm, fingerprint)?
            .persist(endpoint, algorithm, fingerprint)
            .map_err(|source| self.error(source))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn lock_timeout_leaves_the_store_unchanged_and_permits_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let store = KnownHosts::new(&path);
        let lock = store.open(true).unwrap();
        lock.lock().unwrap();
        let verify = |timeout| {
            store.verify(
                "device:22",
                "ssh-ed25519".into(),
                "SHA256:key".into(),
                timeout,
            )
        };
        assert!(matches!(
            verify(Duration::from_millis(50)).await,
            Err(ConnectError::HostKeyStore { source, .. }) if source.kind() == io::ErrorKind::TimedOut
        ));
        drop(lock);
        assert_eq!(verify(WAIT).await.unwrap().status, HostKeyStatus::FirstUse);
        assert!(fs::read(path).unwrap().is_empty());
    }

    #[tokio::test]
    async fn reads_existing_fingerprints_and_rejects_a_different_key_type() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        fs::write(&path, "device:22 ssh-ed25519 SHA256:trusted\n").unwrap();
        let store = KnownHosts::new(&path);
        assert_eq!(
            store
                .verify(
                    "device:22",
                    "ssh-ed25519".into(),
                    "SHA256:trusted".into(),
                    WAIT
                )
                .await
                .unwrap()
                .status,
            HostKeyStatus::Known,
        );
        assert!(matches!(
            store
                .verify("device:22", "ssh-rsa".into(), "SHA256:other".into(), WAIT)
                .await,
            Err(ConnectError::HostKeyChanged { .. })
        ));
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "device:22 ssh-ed25519 SHA256:trusted\n"
        );
    }

    #[test]
    fn concurrent_first_use_records_a_single_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = KnownHosts::new(dir.path().join("known_hosts"));
        let start = std::sync::Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let check = |key: String| {
                start.wait();
                store.trust("device:22", "ssh-ed25519", &key)
            };
            let first = scope.spawn(move || check("SHA256:first".into()));
            let second = scope.spawn(move || check("SHA256:second".into()));
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, Err(ConnectError::HostKeyChanged { .. })))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn damaged_fingerprint_file_stops_verification() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        fs::write(&path, [0xff]).unwrap();
        let store = KnownHosts::new(&path);
        assert!(matches!(
            store
                .verify("device:22", "ssh-ed25519".into(), "SHA256:key".into(), WAIT)
                .await,
            Err(ConnectError::HostKeyStore { .. })
        ));
        assert_eq!(fs::read(path).unwrap(), [0xff]);
    }

    #[tokio::test]
    async fn first_use_is_not_saved_until_explicitly_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let store = KnownHosts::new(&path);
        assert_eq!(
            store
                .verify("device:22", "ssh-ed25519".into(), "SHA256:key".into(), WAIT)
                .await
                .unwrap()
                .status,
            HostKeyStatus::FirstUse
        );
        assert!(!path.exists());
        store
            .trust("device:22", "ssh-ed25519", "SHA256:key")
            .unwrap();
        assert_eq!(
            store
                .verify("device:22", "ssh-ed25519".into(), "SHA256:key".into(), WAIT)
                .await
                .unwrap()
                .status,
            HostKeyStatus::Known
        );
    }

    #[test]
    fn conflicting_first_use_decisions_cannot_overwrite_a_trusted_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = KnownHosts::new(dir.path().join("known_hosts"));
        store
            .trust("device:22", "ssh-ed25519", "SHA256:first")
            .unwrap();
        assert!(matches!(
            store.trust("device:22", "ssh-ed25519", "SHA256:second"),
            Err(ConnectError::HostKeyChanged { .. })
        ));
    }

    #[tokio::test]
    async fn conflicting_duplicate_records_are_rejected_even_if_one_key_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        fs::write(
            &path,
            concat!(
                "device:22 ssh-ed25519 SHA256:trusted\n",
                "device:22 ssh-ed25519 SHA256:unexpected\n"
            ),
        )
        .unwrap();
        let store = KnownHosts::new(&path);

        assert!(matches!(
            store
                .verify(
                    "device:22",
                    "ssh-ed25519".into(),
                    "SHA256:trusted".into(),
                    WAIT
                )
                .await,
            Err(ConnectError::HostKeyChanged { .. })
        ));
        assert!(matches!(
            store.trust("device:22", "ssh-ed25519", "SHA256:trusted"),
            Err(ConnectError::HostKeyChanged { .. })
        ));
    }
}

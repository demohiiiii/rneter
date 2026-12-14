use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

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

    pub(super) fn verify(
        &self,
        endpoint: &str,
        algorithm: String,
        fingerprint: String,
    ) -> Result<HostIdentity, ConnectError> {
        let storage_error = |source| ConnectError::HostKeyStore {
            path: self.path.clone(),
            source,
        };
        if !self.path.exists() {
            return Ok(HostIdentity {
                status: HostKeyStatus::FirstUse,
                algorithm,
                fingerprint,
            });
        }
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(storage_error)?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path).map_err(storage_error)?;
        fs2::FileExt::lock_exclusive(&file).map_err(storage_error)?;
        let mut text = String::new();
        file.read_to_string(&mut text).map_err(storage_error)?;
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
                return Err(storage_error(io::Error::new(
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
        if matched {
            return Ok(HostIdentity {
                status: HostKeyStatus::Known,
                algorithm,
                fingerprint,
            });
        }
        Ok(HostIdentity {
            status: HostKeyStatus::FirstUse,
            algorithm,
            fingerprint,
        })
    }

    pub(super) fn trust(
        &self,
        endpoint: &str,
        algorithm: &str,
        fingerprint: &str,
    ) -> Result<(), ConnectError> {
        let storage_error = |source| ConnectError::HostKeyStore {
            path: self.path.clone(),
            source,
        };
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(storage_error)?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path).map_err(storage_error)?;
        fs2::FileExt::lock_exclusive(&file).map_err(storage_error)?;
        let mut text = String::new();
        file.read_to_string(&mut text).map_err(storage_error)?;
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
                return Err(storage_error(io::Error::new(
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
                endpoint: endpoint.to_owned(),
                expected,
                received: format!("{algorithm} {fingerprint}"),
            });
        }
        if matched {
            return Ok(());
        }
        file.seek(SeekFrom::End(0)).map_err(storage_error)?;
        let separator = if text.ends_with('\n') || text.is_empty() {
            ""
        } else {
            "\n"
        };
        writeln!(file, "{separator}{endpoint} {algorithm} {fingerprint}").map_err(storage_error)?;
        file.sync_data().map_err(storage_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_existing_fingerprints_and_rejects_a_different_key_type() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        fs::write(&path, "device:22 ssh-ed25519 SHA256:trusted\n").unwrap();
        let store = KnownHosts::new(&path);
        assert_eq!(
            store
                .verify("device:22", "ssh-ed25519".into(), "SHA256:trusted".into())
                .unwrap()
                .status,
            HostKeyStatus::Known,
        );
        assert!(matches!(
            store.verify("device:22", "ssh-rsa".into(), "SHA256:other".into()),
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
                store
                    .verify("device:22", "ssh-ed25519".into(), key.clone())
                    .and_then(|identity| {
                        store.trust("device:22", "ssh-ed25519", &key)?;
                        Ok(identity)
                    })
            };
            let first = scope.spawn(move || check("SHA256:first".into()));
            let second = scope.spawn(move || check("SHA256:second".into()));
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(
            results
                .iter()
                .filter(|r| r
                    .as_ref()
                    .is_ok_and(|id| id.status == HostKeyStatus::FirstUse))
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, Err(ConnectError::HostKeyChanged { .. })))
                .count(),
            1
        );
    }

    #[test]
    fn damaged_fingerprint_file_stops_verification() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        fs::write(&path, [0xff]).unwrap();
        let store = KnownHosts::new(&path);
        assert!(matches!(
            store.verify("device:22", "ssh-ed25519".into(), "SHA256:key".into()),
            Err(ConnectError::HostKeyStore { .. })
        ));
        assert_eq!(fs::read(path).unwrap(), [0xff]);
    }

    #[test]
    fn first_use_is_not_saved_until_explicitly_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let store = KnownHosts::new(&path);
        assert_eq!(
            store
                .verify("device:22", "ssh-ed25519".into(), "SHA256:key".into())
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
                .verify("device:22", "ssh-ed25519".into(), "SHA256:key".into())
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

    #[test]
    fn conflicting_duplicate_records_are_rejected_even_if_one_key_matches() {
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
            store.verify("device:22", "ssh-ed25519".into(), "SHA256:trusted".into()),
            Err(ConnectError::HostKeyChanged { .. })
        ));
        assert!(matches!(
            store.trust("device:22", "ssh-ed25519", "SHA256:trusted"),
            Err(ConnectError::HostKeyChanged { .. })
        ));
    }
}

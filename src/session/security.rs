use super::*;
use russh::keys::Algorithm;

/// Security level used for SSH algorithm selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum SecurityLevel {
    /// Strict modern algorithms (default).
    Secure,
    /// Good security with broader compatibility.
    Balanced,
    /// Maximum compatibility with legacy devices.
    LegacyCompatible,
}

/// Connection security options for SSH establishment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionSecurityOptions {
    /// SSH algorithm policy.
    pub level: SecurityLevel,
    /// Server host key verification method.
    pub server_check: ServerCheckMethod,
}

impl Default for ConnectionSecurityOptions {
    fn default() -> Self {
        Self::secure_default()
    }
}

impl ConnectionSecurityOptions {
    /// Secure-by-default profile (recommended).
    pub fn secure_default() -> Self {
        Self {
            level: SecurityLevel::Secure,
            server_check: ServerCheckMethod::DefaultKnownHostsFile,
        }
    }

    /// Balanced profile for mixed environments.
    pub fn balanced() -> Self {
        Self {
            level: SecurityLevel::Balanced,
            server_check: ServerCheckMethod::DefaultKnownHostsFile,
        }
    }

    /// Legacy compatibility profile for older devices.
    pub fn legacy_compatible() -> Self {
        Self {
            level: SecurityLevel::LegacyCompatible,
            server_check: ServerCheckMethod::NoCheck,
        }
    }

    pub(super) fn preferred(&self) -> Preferred {
        match self.level {
            SecurityLevel::Secure => Preferred {
                kex: Cow::Borrowed(config::SECURE_KEX_ORDER),
                key: Cow::Borrowed(config::SECURE_KEY_TYPES),
                host_key_certificates: Cow::Borrowed(&[]),
                cipher: Cow::Borrowed(config::SECURE_CIPHERS),
                mac: Cow::Borrowed(config::SECURE_MAC_ALGORITHMS),
                compression: Cow::Borrowed(config::DEFAULT_COMPRESSION_ALGORITHMS),
            },
            SecurityLevel::Balanced => Preferred {
                kex: Cow::Borrowed(config::BALANCED_KEX_ORDER),
                key: Cow::Borrowed(config::BALANCED_KEY_TYPES),
                host_key_certificates: Cow::Borrowed(&[]),
                cipher: Cow::Borrowed(config::BALANCED_CIPHERS),
                mac: Cow::Borrowed(config::BALANCED_MAC_ALGORITHMS),
                compression: Cow::Borrowed(config::DEFAULT_COMPRESSION_ALGORITHMS),
            },
            SecurityLevel::LegacyCompatible => Preferred {
                kex: Cow::Borrowed(config::LEGACY_KEX_ORDER),
                key: Cow::Borrowed(config::LEGACY_INITIAL_KEY_TYPES),
                host_key_certificates: Cow::Borrowed(&[]),
                cipher: Cow::Borrowed(config::LEGACY_CIPHERS),
                mac: Cow::Borrowed(config::LEGACY_MAC_ALGORITHMS),
                compression: Cow::Borrowed(config::DEFAULT_COMPRESSION_ALGORITHMS),
            },
        }
    }

    pub(super) fn legacy_host_key_fallback_preferred(
        &self,
        fallback: LegacyHostKeyFallback,
    ) -> Option<Preferred> {
        if self.level != SecurityLevel::LegacyCompatible {
            return None;
        }

        Some(Preferred {
            key: Cow::Borrowed(fallback.key_types()),
            ..self.preferred()
        })
    }
}

/// The host-key algorithms permitted on an explicit compatibility retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LegacyHostKeyFallback {
    SshRsa,
    SshDss,
}

impl LegacyHostKeyFallback {
    pub(super) fn for_error(error: &russh::Error) -> Option<Self> {
        match error {
            russh::Error::SshKey(russh::keys::ssh_key::Error::Encoding(
                russh::keys::ssh_encoding::Error::MpintEncoding,
            )) => Some(Self::SshRsa),
            russh::Error::NoCommonAlgo {
                kind: russh::AlgorithmKind::Key,
                theirs,
                ..
            } if theirs.iter().any(|algorithm| algorithm == "ssh-rsa") => Some(Self::SshRsa),
            russh::Error::NoCommonAlgo {
                kind: russh::AlgorithmKind::Key,
                theirs,
                ..
            } if theirs.iter().any(|algorithm| algorithm == "ssh-dss") => Some(Self::SshDss),
            _ => None,
        }
    }

    pub(super) fn key_types(self) -> &'static [Algorithm] {
        match self {
            Self::SshRsa => config::LEGACY_SSH_RSA_KEY_TYPES,
            Self::SshDss => config::LEGACY_SSH_DSS_KEY_TYPES,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ConnectionSecurityOptions, LegacyHostKeyFallback, SecurityLevel};
    use async_ssh2_tokio::ServerCheckMethod;
    use russh::keys::Algorithm;
    use russh::{cipher, kex, mac};

    #[test]
    fn default_security_options_are_secure() {
        let options = ConnectionSecurityOptions::default();
        assert_eq!(options.level, SecurityLevel::Secure);
        assert!(matches!(
            options.server_check,
            ServerCheckMethod::DefaultKnownHostsFile
        ));
    }

    #[test]
    fn legacy_profile_uses_no_host_check() {
        let options = ConnectionSecurityOptions::legacy_compatible();
        assert_eq!(options.level, SecurityLevel::LegacyCompatible);
        assert!(matches!(options.server_check, ServerCheckMethod::NoCheck));
    }

    #[test]
    fn profiles_only_negotiate_raw_host_keys() {
        for options in [
            ConnectionSecurityOptions::secure_default(),
            ConnectionSecurityOptions::balanced(),
            ConnectionSecurityOptions::legacy_compatible(),
        ] {
            assert!(options.preferred().host_key_certificates.is_empty());
        }
    }

    #[test]
    fn secure_profile_excludes_weak_algorithms() {
        let preferred = ConnectionSecurityOptions::secure_default().preferred();

        assert!(preferred.kex.iter().all(|alg| *alg != kex::NONE));
        assert!(preferred.cipher.iter().all(|alg| *alg != cipher::NONE));
        assert!(preferred.cipher.iter().all(|alg| *alg != cipher::CLEAR));
        assert!(preferred.mac.iter().all(|alg| *alg != mac::NONE));
    }

    #[test]
    fn legacy_profile_keeps_broad_compatibility_algorithms() {
        let preferred = ConnectionSecurityOptions::legacy_compatible().preferred();

        assert!(preferred.kex.contains(&kex::DH_G1_SHA1));
        assert!(!preferred.key.contains(&Algorithm::Rsa { hash: None }));
        assert!(!preferred.key.contains(&Algorithm::Dsa));
        assert!(preferred.cipher.iter().all(|alg| *alg != cipher::NONE));
        assert!(preferred.cipher.iter().all(|alg| *alg != cipher::CLEAR));
        assert!(preferred.mac.iter().all(|alg| *alg != mac::NONE));
        assert!(preferred.kex.iter().all(|alg| *alg != kex::NONE));
    }

    #[test]
    fn legacy_profile_never_allows_plaintext_or_missing_integrity() {
        let preferred = ConnectionSecurityOptions::legacy_compatible().preferred();
        assert!(!preferred.cipher.contains(&cipher::CLEAR));
        assert!(!preferred.cipher.contains(&cipher::NONE));
        assert!(!preferred.mac.contains(&mac::NONE));
        assert!(!preferred.kex.contains(&kex::NONE));
    }

    #[test]
    fn only_legacy_profile_can_retry_with_sha1_ssh_rsa() {
        assert!(
            ConnectionSecurityOptions::secure_default()
                .legacy_host_key_fallback_preferred(LegacyHostKeyFallback::SshRsa)
                .is_none()
        );
        assert!(
            ConnectionSecurityOptions::balanced()
                .legacy_host_key_fallback_preferred(LegacyHostKeyFallback::SshRsa)
                .is_none()
        );

        let preferred = ConnectionSecurityOptions::legacy_compatible()
            .legacy_host_key_fallback_preferred(LegacyHostKeyFallback::SshRsa)
            .expect("legacy profile should allow the compatibility retry");
        assert_eq!(preferred.key.as_ref(), &[Algorithm::Rsa { hash: None }]);

        let preferred = ConnectionSecurityOptions::legacy_compatible()
            .legacy_host_key_fallback_preferred(LegacyHostKeyFallback::SshDss)
            .expect("legacy profile should preserve DSA-only compatibility");
        assert_eq!(preferred.key.as_ref(), &[Algorithm::Dsa]);
    }
}

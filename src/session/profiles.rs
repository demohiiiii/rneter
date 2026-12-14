//! Connection profiles and confirmed template records at caller-selected paths.

use std::path::{Path, PathBuf};

fn validate_line_field(label: &str, value: &str) -> std::io::Result<()> {
    if value.contains(['\r', '\n']) || value.chars().any(char::is_control) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{label} must not contain a line break"),
        ));
    }
    Ok(())
}

fn with_path_lock<T>(
    path: &Path,
    operation: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    use fs2::FileExt;
    use std::fs::OpenOptions;
    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    if let Some(parent) = lock_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    lock.lock_exclusive()?;
    operation()
}

fn atomic_write(path: &Path, text: &str) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    use std::io::Write;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// A saved SSH connection description without credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionProfile {
    /// Display name, unique within the profile list.
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Explicit device template, or automatic recognition when absent.
    pub os: Option<String>,
    /// Enable legacy SSH algorithms for this profile.
    pub legacy: bool,
    /// Private key path, if this profile uses key authentication.
    pub key: Option<PathBuf>,
    /// Optional comma-separated ProxyJump chain (e.g. `user@bastion:22`).
    pub proxy_jump: Option<String>,
    /// Optional logical group / site / role (e.g. `核心`, `防火墙`).
    pub group: Option<String>,
}

impl ConnectionProfile {
    /// Format the endpoint as `user@host`, with a port when it differs from 22.
    pub fn default_name(&self) -> String {
        match self.port {
            22 => format!("{}@{}", self.user, self.host),
            port if self.host.contains(':') => format!("{}@[{}]:{port}", self.user, self.host),
            port => format!("{}@{}:{port}", self.user, self.host),
        }
    }

    /// Whether two profiles name the same account on the same SSH endpoint.
    pub fn same_target(&self, other: &ConnectionProfile) -> bool {
        (&self.host, self.port, &self.user) == (&other.host, other.port, &other.user)
    }
}

/// Insert or replace a profile for the same account, preserving its existing name and group.
pub fn upsert(list: &mut Vec<ConnectionProfile>, mut saved: ConnectionProfile) -> usize {
    if let Some(i) = list.iter().position(|s| s.same_target(&saved)) {
        saved.name = std::mem::take(&mut list[i].name);
        if saved.group.is_none() {
            saved.group = std::mem::take(&mut list[i].group);
        }
        list[i] = saved;
        return i;
    }
    let base = saved.name.clone();
    let mut n = 2;
    while list.iter().any(|s| s.name == saved.name) {
        saved.name = format!("{base} ({n})");
        n += 1;
    }
    list.push(saved);
    list.len() - 1
}

/// Read profiles in the section-based connection file format. A missing file is empty.
pub fn load(path: &Path) -> std::io::Result<Vec<ConnectionProfile>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut out: Vec<ConnectionProfile> = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push(ConnectionProfile {
                name: name.to_string(),
                host: String::new(),
                port: 22,
                user: String::new(),
                os: None,
                legacy: false,
                key: None,
                proxy_jump: None,
                group: None,
            });
            continue;
        }
        let (Some(s), Some((k, v))) = (out.last_mut(), line.split_once('=')) else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "host" => s.host = v.to_string(),
            "port" => s.port = v.parse().unwrap_or(22),
            "user" => s.user = v.to_string(),
            "os" if !v.is_empty() => s.os = Some(v.to_string()),
            "legacy" => s.legacy = v == "true",
            "key" if !v.is_empty() => s.key = Some(PathBuf::from(v)),
            "proxy_jump" if !v.is_empty() => s.proxy_jump = Some(v.to_string()),
            "group" if !v.is_empty() => s.group = Some(v.to_string()),
            _ => {}
        }
    }
    out.retain(|s| !s.host.is_empty() && !s.user.is_empty());
    Ok(out)
}

/// Save profiles to the caller-selected path.
pub fn store(path: &Path, list: &[ConnectionProfile]) -> std::io::Result<()> {
    for profile in list {
        if profile.name.is_empty()
            || profile.host.is_empty()
            || profile.user.is_empty()
            || profile.port == 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "profile name, endpoint, user, and nonzero port are required",
            ));
        }
        let key = profile
            .key
            .as_deref()
            .unwrap_or(Path::new(""))
            .to_string_lossy()
            .into_owned();
        for (label, value) in [
            ("profile name", profile.name.as_str()),
            ("host", profile.host.as_str()),
            ("user", profile.user.as_str()),
            ("template", profile.os.as_deref().unwrap_or("")),
            ("private-key path", key.as_str()),
            ("ProxyJump", profile.proxy_jump.as_deref().unwrap_or("")),
            ("group", profile.group.as_deref().unwrap_or("")),
        ] {
            validate_line_field(label, value)?;
        }
    }
    let mut out = String::new();
    for s in list {
        out.push_str(&format!(
            "[{}]\nhost = {}\nport = {}\nuser = {}\n",
            s.name, s.host, s.port, s.user
        ));
        if let Some(os) = &s.os {
            out.push_str(&format!("os = {os}\n"));
        }
        if s.legacy {
            out.push_str("legacy = true\n");
        }
        if let Some(key) = &s.key {
            out.push_str(&format!("key = {}\n", key.display()));
        }
        if let Some(proxy_jump) = &s.proxy_jump
            && !proxy_jump.trim().is_empty()
        {
            out.push_str(&format!("proxy_jump = {}\n", proxy_jump.trim()));
        }
        if let Some(group) = &s.group
            && !group.trim().is_empty()
        {
            out.push_str(&format!("group = {}\n", group.trim()));
        }
        out.push('\n');
    }
    with_path_lock(path, || atomic_write(path, &out))
}

/// Load a confirmed template for `host:port`.
pub fn load_device_template(path: &Path, host: &str, port: u16) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let key = format!("{host}:{port}");
    text.lines().find_map(|line| {
        let (k, template) = line.split_once(' ')?;
        (k == key).then(|| template.trim().to_string())
    })
}

/// Replace the confirmed template for `host:port`.
pub fn save_device_template(
    path: &Path,
    host: &str,
    port: u16,
    template: &str,
) -> std::io::Result<()> {
    if host.is_empty()
        || port == 0
        || template.is_empty()
        || template.chars().any(char::is_whitespace)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "device endpoint and a single-line template name are required",
        ));
    }
    validate_line_field("host", host)?;
    validate_line_field("template", template)?;
    with_path_lock(path, || {
        save_device_template_locked(path, host, port, template)
    })
}

fn save_device_template_locked(
    path: &Path,
    host: &str,
    port: u16,
    template: &str,
) -> std::io::Result<()> {
    let key = format!("{host}:{port}");
    let old = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let mut out: String = old
        .lines()
        .filter(|line| line.split_once(' ').is_none_or(|(k, _)| k != key))
        .map(|line| format!("{line}\n"))
        .collect();
    out.push_str(&format!("{key} {template}\n"));
    atomic_write(path, &out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_existing_connection_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections");
        let text = "[Core switch]\nhost = 10.0.0.1\nport = 2222\nuser = admin\nos = huawei\nlegacy = true\nkey = /tmp/test-key\n\n";
        std::fs::write(&path, text).unwrap();
        let mut list = load(&path).unwrap();
        let profile = list.first().unwrap();
        assert_eq!(profile.default_name(), "admin@10.0.0.1:2222");
        let replacement = ConnectionProfile {
            name: "new name".into(),
            ..profile.clone()
        };
        assert_eq!(upsert(&mut list, replacement), 0);
        store(&path, &list).unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }

    #[test]
    fn updates_confirmed_templates_by_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices");
        std::fs::write(&path, "10.0.0.1:22 huawei\n10.0.0.2:22 cisco_ios\n").unwrap();
        save_device_template(&path, "10.0.0.1", 22, "h3c_comware").unwrap();
        assert_eq!(
            load_device_template(&path, "10.0.0.1", 22).as_deref(),
            Some("h3c_comware")
        );
        assert_eq!(
            load_device_template(&path, "10.0.0.2", 22).as_deref(),
            Some("cisco_ios")
        );
        assert_eq!(load_device_template(&path, "10.0.0.1", 2222), None);
    }

    #[test]
    fn stores_and_preserves_group_and_proxy_jump() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections");
        let text = "[Core-SW1]\nhost = 10.0.0.1\nport = 22\nuser = admin\nproxy_jump = ops@10.0.0.254\ngroup = 核心机房\n\n";
        std::fs::write(&path, text).unwrap();
        let mut list = load(&path).unwrap();
        assert_eq!(list[0].group.as_deref(), Some("核心机房"));
        assert_eq!(list[0].proxy_jump.as_deref(), Some("ops@10.0.0.254"));
        let mut updated = list[0].clone();
        updated.group = None;
        upsert(&mut list, updated);
        assert_eq!(list[0].group.as_deref(), Some("核心机房"));
        store(&path, &list).unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }

    #[test]
    fn rejects_profile_line_injection_without_changing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections");
        let original = "[safe]\nhost = router\n";
        std::fs::write(&path, original).unwrap();
        let malicious = ConnectionProfile {
            name: "safe]\n[Injected".into(),
            host: "router".into(),
            port: 22,
            user: "admin".into(),
            os: None,
            legacy: false,
            key: None,
            proxy_jump: None,
            group: None,
        };
        assert_eq!(
            store(&path, &[malicious]).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn simultaneous_device_template_updates_preserve_each_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices");
        std::thread::scope(|scope| {
            for index in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    save_device_template(path, &format!("router-{index}"), 22, "linux").unwrap()
                });
            }
        });
        for index in 0..8 {
            assert_eq!(
                load_device_template(&path, &format!("router-{index}"), 22).as_deref(),
                Some("linux")
            );
        }
    }
}

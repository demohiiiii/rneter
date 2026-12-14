//! Session transcript log writer for interactive terminal sessions.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Formatting options for an interactive session transcript log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionLogOptions {
    /// Remove ANSI/VT escape sequences before writing.
    pub strip_ansi: bool,
    /// Prefix each new line with a UTC timestamp (`[YYYY-MM-DD HH:MM:SS] `).
    pub timestamps: bool,
}

impl Default for SessionLogOptions {
    fn default() -> Self {
        Self {
            strip_ansi: true,
            timestamps: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnsiState {
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
    Charset,
}

/// Streaming log writer that records raw or ANSI-stripped terminal output.
pub struct SessionLogWriter {
    path: PathBuf,
    writer: BufWriter<File>,
    options: SessionLogOptions,
    ansi: AnsiState,
    at_line_start: bool,
}

impl SessionLogWriter {
    /// Open or append to a session log file at `path`.
    pub fn open(path: impl Into<PathBuf>, options: SessionLogOptions) -> io::Result<Self> {
        let path = path.into();
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(dir)?;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        Ok(Self {
            path,
            writer: BufWriter::new(file),
            options,
            ansi: AnsiState::Normal,
            at_line_start: true,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write a marker line (e.g. session start/stop banner).
    pub fn write_marker(&mut self, text: &str) -> io::Result<()> {
        if text.chars().any(char::is_control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "session log markers must not contain control characters",
            ));
        }
        if !self.at_line_start {
            self.writer.write_all(b"\n")?;
        }
        let ts = format_utc_timestamp(SystemTime::now());
        writeln!(self.writer, "=== [{ts}] {text} ===")?;
        self.at_line_start = true;
        self.writer.flush()
    }

    /// Append a chunk of terminal output bytes.
    pub fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        if !self.options.strip_ansi && !self.options.timestamps {
            self.writer.write_all(bytes)?;
            if let Some(last) = bytes.last() {
                self.at_line_start = *last == b'\n';
            }
            return Ok(());
        }
        let mut out = Vec::with_capacity(bytes.len());
        for &b in bytes {
            if self.options.strip_ansi {
                match self.ansi {
                    AnsiState::Normal => {
                        if b == 0x1b {
                            self.ansi = AnsiState::Esc;
                            continue;
                        }
                        if b == 0x07 || b == 0x00 {
                            continue;
                        }
                    }
                    AnsiState::Esc => {
                        self.ansi = match b {
                            b'[' => AnsiState::Csi,
                            b']' | b'P' | b'_' | b'^' => AnsiState::Osc,
                            b'(' | b')' | b'*' | b'+' => AnsiState::Charset,
                            _ => AnsiState::Normal,
                        };
                        continue;
                    }
                    AnsiState::Charset => {
                        self.ansi = AnsiState::Normal;
                        continue;
                    }
                    AnsiState::Csi => {
                        if (0x40..=0x7e).contains(&b) {
                            self.ansi = AnsiState::Normal;
                        }
                        continue;
                    }
                    AnsiState::Osc => {
                        if b == 0x07 {
                            self.ansi = AnsiState::Normal;
                        } else if b == 0x1b {
                            self.ansi = AnsiState::OscEsc;
                        }
                        continue;
                    }
                    AnsiState::OscEsc => {
                        self.ansi = if b == b'\\' {
                            AnsiState::Normal
                        } else {
                            AnsiState::Osc
                        };
                        continue;
                    }
                }
            }
            if self.options.strip_ansi && b == b'\r' {
                continue;
            }
            if self.options.timestamps && self.at_line_start && b != b'\n' {
                let ts = format_utc_timestamp(SystemTime::now());
                out.extend_from_slice(b"[");
                out.extend_from_slice(ts.as_bytes());
                out.extend_from_slice(b"] ");
            }
            out.push(b);
            self.at_line_start = b == b'\n';
        }
        if !out.is_empty() {
            self.writer.write_all(&out)?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// Format a `SystemTime` as `YYYY-MM-DD HH:MM:SS` in UTC without external date crates.
pub fn format_utc_timestamp(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// Format a filename-safe UTC stamp `YYYYMMDD-HHMMSS`.
pub fn format_filename_timestamp(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_split_ansi_sequences_and_adds_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.log");
        let mut log = SessionLogWriter::open(
            &path,
            SessionLogOptions {
                strip_ansi: true,
                timestamps: true,
            },
        )
        .unwrap();
        log.write_chunk(b"\x1b[32mRouter#\x1b").unwrap();
        log.write_chunk(b"[0m show ver\r\n\x1b]0;title\x07OK\r\n")
            .unwrap();
        log.flush().unwrap();
        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = content.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with("] Router# show ver"), "{:?}", lines[0]);
        assert!(lines[1].ends_with("] OK"), "{:?}", lines[1]);
    }

    #[test]
    fn formats_known_epoch_timestamp() {
        let ts = format_utc_timestamp(UNIX_EPOCH);
        assert_eq!(ts, "1970-01-01 00:00:00");
    }

    #[test]
    fn raw_mode_preserves_crlf_and_places_marker_after_unterminated_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.log");
        let mut log = SessionLogWriter::open(
            &path,
            SessionLogOptions {
                strip_ansi: false,
                timestamps: false,
            },
        )
        .unwrap();
        log.write_chunk(b"first\r\nsecond").unwrap();
        log.write_marker("session stopped").unwrap();

        let content = fs::read(&path).unwrap();
        assert!(content.starts_with(b"first\r\nsecond\n=== ["));
        assert!(content.ends_with(b"] session stopped ===\n"));
    }

    #[test]
    fn strips_split_charset_escape_sequences() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.log");
        let mut log = SessionLogWriter::open(
            &path,
            SessionLogOptions {
                strip_ansi: true,
                timestamps: false,
            },
        )
        .unwrap();
        log.write_chunk(b"router\x1b(").unwrap();
        log.write_chunk(b"B#\r\nnext").unwrap();
        log.write_marker("done").unwrap();

        assert!(fs::read(path).unwrap().starts_with(b"router#\nnext\n=== ["));
    }

    #[test]
    fn rejects_control_characters_in_marker_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.log");
        let mut log = SessionLogWriter::open(&path, SessionLogOptions::default()).unwrap();

        assert_eq!(
            log.write_marker("session started\nforged marker")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(fs::read(path).unwrap(), b"");
    }

    #[cfg(unix)]
    #[test]
    fn restricts_existing_log_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.log");
        fs::write(&path, b"existing log").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let _log = SessionLogWriter::open(&path, SessionLogOptions::default()).unwrap();

        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

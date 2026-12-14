use super::{CommandExecutionStrategy, DeviceHandler, DeviceShellFlavor};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const EXIT_STATUS_SUFFIX: &str = ":__";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedCommand {
    pub command: String,
    pub exit_marker: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedCommandOutput {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub output: String,
}

fn next_exit_marker(prefix: &str) -> String {
    static SEED: OnceLock<u64> = OnceLock::new();
    static COUNTER: AtomicU64 = AtomicU64::new(1);

    let seed = *SEED.get_or_init(|| {
        let state = RandomState::new();
        let mut hasher = state.build_hasher();
        hasher.write_u32(std::process::id());
        hasher.finish()
    });
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = seed
        .wrapping_add(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .rotate_left(17)
        ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    format!("{prefix}{:08x}:", (mixed & 0xFFFF_FFFF) as u32)
}

fn has_unescaped_comment(command: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut at_word_start = true;

    for ch in command.chars() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            at_word_start = false;
            continue;
        }

        if escaped {
            escaped = false;
            at_word_start = false;
            continue;
        }

        if in_double {
            match ch {
                '\\' => escaped = true,
                '"' => in_double = false,
                _ => {}
            }
            at_word_start = false;
            continue;
        }

        match ch {
            '\\' => {
                escaped = true;
                at_word_start = false;
            }
            '\'' => {
                in_single = true;
                at_word_start = false;
            }
            '"' => {
                in_double = true;
                at_word_start = false;
            }
            '#' if at_word_start => return true,
            c if c.is_whitespace() || matches!(c, ';' | '(' | '|' | '&') => {
                at_word_start = true;
            }
            _ => {
                at_word_start = false;
            }
        }
    }

    false
}

fn ends_with_unquoted_operator(text: &str, operator: char) -> bool {
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    let mut last_unquoted = None;
    let mut at_word_start = true;
    for character in text.chars() {
        if single {
            if character == '\'' {
                single = false;
            }
            at_word_start = false;
            continue;
        }
        if escaped {
            escaped = false;
            at_word_start = false;
            continue;
        }
        if double {
            match character {
                '\\' => escaped = true,
                '"' => double = false,
                _ => {}
            }
            continue;
        }
        match character {
            '\\' => {
                escaped = true;
                at_word_start = false;
            }
            '\'' => {
                single = true;
                at_word_start = false;
            }
            '"' => {
                double = true;
                at_word_start = false;
            }
            '#' if at_word_start => return false,
            c if c.is_whitespace() => {
                last_unquoted = Some(c);
                at_word_start = true;
            }
            c => {
                last_unquoted = Some(c);
                at_word_start = false;
            }
        }
    }
    last_unquoted == Some(operator)
}

fn only_comments_or_whitespace(command: &str) -> bool {
    command.lines().all(|line| {
        let trimmed = line.trim();
        trimmed.is_empty() || trimmed.starts_with('#')
    })
}

fn ends_with_background_ampersand(trimmed: &str) -> bool {
    if !ends_with_unquoted_operator(trimmed, '&') {
        return false;
    }
    let before = trimmed.strip_suffix('&').unwrap_or(trimmed).trim_end();
    !matches!(before.chars().next_back(), Some('&' | '>' | '<'))
}

fn strip_trailing_single_semicolon(trimmed: &str) -> &str {
    if !ends_with_unquoted_operator(trimmed, ';') {
        return trimmed;
    }
    let before = trimmed.strip_suffix(';').unwrap_or(trimmed);
    if before.ends_with(';') {
        return trimmed;
    }
    before.trim_end()
}

fn needs_compound_wrapper(trimmed: &str) -> bool {
    trimmed.contains('\n')
        || trimmed.contains('\r')
        || has_unescaped_comment(trimmed)
        || ends_with_background_ampersand(trimmed)
}

impl DeviceHandler {
    /// Enable shell exit-status based command success parsing for interactive shells.
    #[cfg(test)]
    pub(crate) fn with_shell_exit_status_marker(
        mut self,
        marker: impl Into<String>,
        shell_flavor: DeviceShellFlavor,
    ) -> Self {
        self.command_execution = CommandExecutionStrategy::ShellExitStatus {
            marker: marker.into(),
            shell_flavor,
        };
        self
    }

    pub(crate) fn prepare_command_with_marker(
        &self,
        command: &str,
        capture_exit_status: bool,
    ) -> PreparedCommand {
        if !capture_exit_status {
            return PreparedCommand {
                command: command.to_string(),
                exit_marker: None,
            };
        }

        match &self.command_execution {
            CommandExecutionStrategy::PromptDriven => PreparedCommand {
                command: command.to_string(),
                exit_marker: None,
            },
            CommandExecutionStrategy::ShellExitStatus {
                marker,
                shell_flavor,
            } => {
                let dynamic_marker = next_exit_marker(marker);
                let trimmed = command.trim_end_matches([' ', '\t', '\r', '\n']);
                let status_expr = match shell_flavor {
                    DeviceShellFlavor::Posix => "\"$?\"",
                    DeviceShellFlavor::Fish => "\"$status\"",
                };

                let wrapped = if trimmed.is_empty() || only_comments_or_whitespace(trimmed) {
                    let noop = match shell_flavor {
                        DeviceShellFlavor::Posix => ":",
                        DeviceShellFlavor::Fish => "true",
                    };
                    format!(
                        r#"{noop}; printf '\n{}%s{}\n' {}"#,
                        dynamic_marker, EXIT_STATUS_SUFFIX, status_expr
                    )
                } else if needs_compound_wrapper(trimmed) {
                    match shell_flavor {
                        DeviceShellFlavor::Posix => format!(
                            "{{\n{trimmed}\n}}; printf '\\n{dynamic_marker}%s{EXIT_STATUS_SUFFIX}\\n' {status_expr}"
                        ),
                        DeviceShellFlavor::Fish => format!(
                            "begin\n{trimmed}\nend; printf '\\n{dynamic_marker}%s{EXIT_STATUS_SUFFIX}\\n' {status_expr}"
                        ),
                    }
                } else {
                    let core = strip_trailing_single_semicolon(trimmed);
                    format!(
                        r#"{core}; printf '\n{}%s{}\n' {}"#,
                        dynamic_marker, EXIT_STATUS_SUFFIX, status_expr
                    )
                };

                PreparedCommand {
                    command: wrapped,
                    exit_marker: Some(dynamic_marker),
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn prepare_command_for_execution(
        &self,
        command: &str,
        capture_exit_status: bool,
    ) -> String {
        self.prepare_command_with_marker(command, capture_exit_status)
            .command
    }

    pub(crate) fn finalize_command_output_with_marker(
        &self,
        output: &str,
        fallback_success: bool,
        capture_exit_status: bool,
        exit_marker: Option<&str>,
    ) -> ParsedCommandOutput {
        if !capture_exit_status {
            return ParsedCommandOutput {
                success: fallback_success,
                exit_code: None,
                output: output.to_string(),
            };
        }

        match &self.command_execution {
            CommandExecutionStrategy::PromptDriven => ParsedCommandOutput {
                success: fallback_success,
                exit_code: None,
                output: output.to_string(),
            },
            CommandExecutionStrategy::ShellExitStatus { marker, .. } => {
                let effective_marker = exit_marker.unwrap_or(marker.as_str());
                if let Some((exit_code, sanitized)) =
                    parse_shell_exit_status(output, effective_marker)
                {
                    ParsedCommandOutput {
                        success: exit_code == 0,
                        exit_code: Some(exit_code),
                        output: sanitized,
                    }
                } else {
                    ParsedCommandOutput {
                        success: fallback_success,
                        exit_code: None,
                        output: output.to_string(),
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn finalize_command_output(
        &self,
        output: &str,
        fallback_success: bool,
        capture_exit_status: bool,
    ) -> ParsedCommandOutput {
        self.finalize_command_output_with_marker(
            output,
            fallback_success,
            capture_exit_status,
            None,
        )
    }
}

fn parse_shell_exit_status(output: &str, marker: &str) -> Option<(i32, String)> {
    let mut exit_code = None;
    let mut sanitized = String::with_capacity(output.len());

    for segment in output.split_inclusive('\n') {
        let trimmed = segment.trim_end_matches(['\r', '\n']);
        if let Some(code_str) = trimmed
            .strip_prefix(marker)
            .and_then(|rest| rest.strip_suffix(EXIT_STATUS_SUFFIX))
            && let Ok(code) = code_str.parse::<i32>()
        {
            exit_code = Some(code);
            continue;
        }
        sanitized.push_str(segment);
    }

    if !output.ends_with('\n') {
        let trailing = output
            .rsplit('\n')
            .next()
            .filter(|line| !line.is_empty() && !sanitized.ends_with(line));
        if let Some(line) = trailing
            && let Some(code_str) = line
                .strip_prefix(marker)
                .and_then(|rest| rest.strip_suffix(EXIT_STATUS_SUFFIX))
        {
            if let Ok(code) = code_str.parse::<i32>() {
                exit_code = Some(code);
            } else {
                sanitized.push_str(line);
            }
        }
    }

    exit_code.map(|code| (code, sanitized))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::build_test_handler;

    #[test]
    fn shell_exit_status_wrapper_appends_unique_marker_printer() {
        let handler = build_test_handler()
            .with_shell_exit_status_marker("__MARK__:", DeviceShellFlavor::Posix);
        let first = handler.prepare_command_with_marker("echo hi", true);
        let second = handler.prepare_command_with_marker("echo hi", true);

        let marker1 = first.exit_marker.as_deref().expect("first marker");
        let marker2 = second.exit_marker.as_deref().expect("second marker");
        assert_ne!(marker1, marker2);
        assert!(marker1.starts_with("__MARK__:"));
        assert!(first.command.starts_with("echo hi; printf"));
        assert!(first.command.contains(&format!("{marker1}%s:__")));
        assert!(first.command.contains("\"$?\""));
    }

    #[test]
    fn shell_exit_status_wrapper_strips_trailing_single_semicolon_without_breaking_escaped() {
        let handler = build_test_handler()
            .with_shell_exit_status_marker("__MARK__:", DeviceShellFlavor::Posix);

        let semi = handler.prepare_command_with_marker("echo hi;  ", true);
        assert!(semi.command.starts_with("echo hi; printf"));
        assert!(!semi.command.contains(";;"));

        let escaped = handler.prepare_command_with_marker(r"find /tmp -exec echo {} \;", true);
        assert!(
            escaped
                .command
                .starts_with(r"find /tmp -exec echo {} \; ; printf")
                || escaped
                    .command
                    .starts_with(r"find /tmp -exec echo {} \;; printf")
        );
        assert!(escaped.command.contains(r"\;"));
        let quoted = handler.prepare_command_with_marker("echo ';'", true);
        assert!(quoted.command.starts_with("echo ';'; printf"));
    }

    #[test]
    fn shell_exit_status_wrapper_uses_compound_block_for_comments_multiline_and_background() {
        let handler = build_test_handler()
            .with_shell_exit_status_marker("__MARK__:", DeviceShellFlavor::Posix);

        let comment = handler.prepare_command_with_marker("echo hi # trailing comment", true);
        assert!(
            comment
                .command
                .starts_with("{\necho hi # trailing comment\n}; printf")
        );

        let multiline = handler.prepare_command_with_marker("cat <<'EOF'\nhello\nEOF", true);
        assert!(
            multiline
                .command
                .starts_with("{\ncat <<'EOF'\nhello\nEOF\n}; printf")
        );

        let background = handler.prepare_command_with_marker("sleep 1 &", true);
        assert!(background.command.starts_with("{\nsleep 1 &\n}; printf"));

        let comment_only = handler.prepare_command_with_marker("# no-op", true);
        assert!(comment_only.command.starts_with(":; printf"));

        // Quoted `#`, parameter length `${#var}`, and `&&` / `2>&1` remain simple single-line.
        let quoted_hash = handler.prepare_command_with_marker("echo \"a # b\" ${#HOME} 2>&1", true);
        assert!(
            quoted_hash
                .command
                .starts_with("echo \"a # b\" ${#HOME} 2>&1; printf")
        );
    }

    #[cfg(unix)]
    fn assert_shell_syntax(command: &str) {
        let output = std::process::Command::new("/bin/sh")
            .args(["-n", "-c", command])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{command:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn posix_wrappers_are_syntactically_valid_for_comments_and_heredocs() {
        let handler = build_test_handler()
            .with_shell_exit_status_marker("__MARK__:", DeviceShellFlavor::Posix);
        for command in [
            "# only comment",
            "echo x # trailing",
            "cat <<'EOF'\nhello\nEOF",
            "sleep 1 &",
            "echo ';'",
            "echo '&'",
        ] {
            let prepared = handler.prepare_command_with_marker(command, true);
            assert_shell_syntax(&prepared.command);
        }
    }

    #[test]
    fn shell_exit_status_wrapper_uses_fish_block_and_status_variable() {
        let handler = build_test_handler()
            .with_shell_exit_status_marker("__MARK__:", DeviceShellFlavor::Fish);

        let simple = handler.prepare_command_with_marker("echo hi", true);
        assert!(simple.command.starts_with("echo hi; printf"));
        assert!(simple.command.contains("\"$status\""));

        let commented = handler.prepare_command_with_marker("echo hi # fish comment", true);
        assert!(
            commented
                .command
                .starts_with("begin\necho hi # fish comment\nend; printf")
        );
        assert!(commented.command.contains("\"$status\""));
    }

    #[test]
    fn parse_shell_exit_status_extracts_code_and_removes_marker_line() {
        let parsed = parse_shell_exit_status("echo hi\nhi\n__MARK__:7:__\nuser@host$", "__MARK__:")
            .expect("parse exit status");

        assert_eq!(parsed.0, 7);
        assert_eq!(parsed.1, "echo hi\nhi\nuser@host$");
    }

    #[test]
    fn finalize_command_output_with_dynamic_marker_ignores_spoofed_static_marker_in_output() {
        let handler = build_test_handler()
            .with_shell_exit_status_marker("__MARK__:", DeviceShellFlavor::Posix);
        let prepared = handler.prepare_command_with_marker("cat log.txt", true);
        let dynamic_marker = prepared.exit_marker.as_deref().expect("dynamic marker");

        let raw =
            format!("cat log.txt\n__MARK__:0:__\nreal log line\n{dynamic_marker}2:__\nuser@host$");
        let parsed =
            handler.finalize_command_output_with_marker(&raw, true, true, Some(dynamic_marker));

        assert!(!parsed.success);
        assert_eq!(parsed.exit_code, Some(2));
        assert!(parsed.output.contains("__MARK__:0:__"));
        assert!(parsed.output.contains("real log line"));
        assert!(!parsed.output.contains(dynamic_marker));
    }

    #[test]
    fn finalize_command_output_uses_exit_code_over_fallback_success() {
        let handler = build_test_handler()
            .with_shell_exit_status_marker("__MARK__:", DeviceShellFlavor::Posix);
        let parsed =
            handler.finalize_command_output("cmd\nboom\n__MARK__:0:__\nuser@host$", false, true);

        assert!(parsed.success);
        assert_eq!(parsed.exit_code, Some(0));
        assert_eq!(parsed.output, "cmd\nboom\nuser@host$");
    }
}

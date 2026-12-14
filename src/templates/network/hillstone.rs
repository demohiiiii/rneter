//! Hillstone SG device template.

use crate::device::{DeviceHandler, DeviceHandlerConfig, input_rule, prompt_rule, transition_rule};
use crate::error::ConnectError;
use crate::session::{Command, HookAction, SessionHooks, SessionOperation};
use std::collections::HashMap;

/// Exports the underlying handler configuration for Hillstone devices.
pub fn hillstone_config() -> DeviceHandlerConfig {
    DeviceHandlerConfig {
        prompt: vec![
            prompt_rule("Enable", &[r"^[^()]+(?:\(M\))?#\s*$"]),
            prompt_rule("Config", &[r"^.+\(config.*\)\s*#\s*$"]),
        ],
        write: vec![input_rule(
            "Save",
            false,
            "y",
            true,
            &[
                r"Save configuration, are you sure\? \[y\]\/n: ",
                r"Save configuration for all VSYS, are you sure\? \[y\]\/n: ",
                r"Backup start configuration file, are you sure\? y\/\[n\]: ",
                r"Backup all start configuration files, are you sure\? y\/\[n\]: ",
                r"保存配置，请确认 \[y\]\/n: ",
                r"备份启动配置文件，请确认 y\/\[n\]: ",
                r"保存所有VSYS的配置，请确认 \[y\]\/n: ",
                r"备份所有启动配置文件，请确认 y\/\[n\]: ",
            ],
        )],
        more_regex: vec![r"\s*--More--\s*".to_string()],
        error_regex: vec![
            r"(?m)^\s*\^-{2,}.+".to_string(),
            r"(?m)^\s*\^\s*$".to_string(),
            r"(?m)^\s*%\s+.+".to_string(),
            r"(?m)^\s*Error:.+".to_string(),
            r"(?m)^\s*错误：.+".to_string(),
            r#"(?m)^[^"']*doesn't exist\b"#.to_string(),
            r#"(?m)^[^"']*does not exist\b"#.to_string(),
            r"Object group with given name exists with different type.".to_string(),
        ],
        edges: vec![
            transition_rule("Enable", "config", "Config", false, false),
            transition_rule("Config", "exit", "Enable", true, false),
        ],
        dyn_param: HashMap::new(),
        hooks: SessionHooks {
            after_connect: vec![HookAction::new(
                "disable-paging",
                SessionOperation::from(Command {
                    mode: "Enable".to_string(),
                    command: "terminal length 0".to_string(),
                    ..Command::default()
                }),
            )],
            ..SessionHooks::default()
        },
        ..Default::default()
    }
}

/// Returns a `DeviceHandler` configured for Hillstone devices.
pub fn hillstone() -> Result<DeviceHandler, ConnectError> {
    hillstone_config().build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ha_prompt_distinguishes_enable_and_config() {
        let mut handler = hillstone().unwrap();
        for (prompt, state) in [
            ("SG-6000# ", "enable"),
            ("SG-6000(M)# ", "enable"),
            ("SG-6000(M)(config)# ", "config"),
        ] {
            assert!(handler.read_prompt(prompt), "{prompt:?}");
            handler.read(prompt);
            assert_eq!(handler.current_state(), state);
        }
        assert!(!handler.read_prompt("SG-6000(M)# show version"));
    }

    #[test]
    fn hillstone_template_disables_paging_after_connect() {
        let config = hillstone_config();
        assert_eq!(config.hooks.after_connect.len(), 1);
        assert_eq!(config.hooks.after_connect[0].name, "disable-paging");
    }

    #[test]
    fn netdriver_error_samples_are_detected() {
        for output in [
            "\n           ^-----unrecognized keyword aa",
            "Error: Address as is not found",
            "Error: This name is used by another policy rule",
            "Error: Rule 9 is not found in this context",
            "Error: Maximum is smaller than minimum",
            "Error: This address entry is used by policy \"5\" and cannot be deleted",
            "Error: Service entity UDP-232 is used by Policy rule id 5",
            "Error:Start time is greater than end time!",
            "Error: Schedule Schedule_e796e021750334cb is in use by Policy id 5",
            "         ^-----无法识别的关键字: skdjf",
            "错误：此名称已经被其他的策略规则使用",
        ] {
            let mut handler = hillstone().expect("create Hillstone handler");
            handler.read(output);
            assert!(handler.error(), "output should be an error: {output:?}");
        }
    }

    #[test]
    fn show_config_lines_with_percent_or_caret_are_not_errors() {
        for line in [
            "  password cipher \"$1$ab^cd%ef\"",
            "  cpu-usage threshold 80%",
            "  description \"99.9% uptime ^ primary\"",
            "  banner login ^CWelcome^C",
            "  rule name \"allow_Error:log\"",
        ] {
            let mut handler = hillstone().expect("create Hillstone handler");
            handler.read(line);
            assert!(
                !handler.error(),
                "config line should not be an error: {line:?}"
            );
        }
    }
}

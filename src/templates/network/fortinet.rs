//! Fortinet FortiGate device template.

use crate::device::{DeviceHandler, DeviceHandlerConfig, prompt_rule, prompt_with_sys_rule};
use crate::error::ConnectError;
use std::collections::HashMap;

/// Exports the underlying handler configuration for Fortinet FortiGate devices.
pub fn fortinet_config() -> DeviceHandlerConfig {
    DeviceHandlerConfig {
        prompt: vec![prompt_rule(
            "Enable",
            &[r"^\S+(?:\s*\([^)\r\n]+\))?\s*[#$]\s*$"],
        )],
        prompt_with_sys: vec![prompt_with_sys_rule(
            "VDOMEnable",
            "VDOM",
            r"^\S+\s*\((?<VDOM>\S+)\)\s*[#$]\s*$",
        )],
        more_regex: vec![r"--More--".to_string()],
        error_regex: vec![
            r"Unknown action.*".to_string(),
            r"Command fail.*".to_string(),
        ],
        dyn_param: HashMap::new(),
        ..Default::default()
    }
}

/// Returns a `DeviceHandler` configured for Fortinet FortiGate devices.
pub fn fortinet() -> Result<DeviceHandler, ConnectError> {
    fortinet_config().build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netdriver_hash_and_dollar_prompt_variants_are_supported() {
        let mut handler = fortinet().expect("create Fortinet handler");

        for prompt in ["hostname #", "hostname $", "\r\nhostname # \r\n"] {
            handler.read(prompt);
            assert_eq!(handler.current_state(), "enable", "prompt: {prompt:?}");
        }
        for prompt in ["hostname (root) #", "hostname (root) $"] {
            handler.read(prompt);
            assert_eq!(handler.current_state(), "enable", "prompt: {prompt:?}");
            assert_eq!(handler.current_sys(), None, "prompt: {prompt:?}");
        }
    }

    #[test]
    fn nested_fortigate_prompts_default_to_enable() {
        let mut handler = fortinet().expect("create Fortinet handler");

        for prompt in [
            "FGT60F (address) #",
            "FGT60F (eee) #",
            "FGT60F (web server) #",
            "FGT60F (root) #",
        ] {
            handler.read(prompt);
            assert_eq!(handler.current_state(), "enable", "prompt: {prompt:?}");
            assert_eq!(handler.current_sys(), None, "prompt: {prompt:?}");
        }
    }

    #[test]
    fn explicit_vdom_mode_prefers_system_prompt_and_captures_vdom() {
        let mut handler = fortinet().expect("create Fortinet handler");
        let modes = ["VDOMEnable"];

        assert!(handler.requests_sys_prompt(&modes));
        handler.read("FGT60F (root) #");
        handler.reclassify_prompt(handler.requests_sys_prompt(&modes));

        assert_eq!(handler.current_state(), "vdomenable");
        assert_eq!(handler.current_sys(), Some("root"));
    }

    #[test]
    fn ordinary_mode_can_clear_a_previous_system_prompt_classification() {
        let mut handler = fortinet().expect("create Fortinet handler");

        handler.read_with_sys_preference("FGT60F (root) #", true);
        assert_eq!(handler.current_state(), "vdomenable");
        assert_eq!(handler.current_sys(), Some("root"));

        handler.reclassify_prompt(false);
        assert_eq!(handler.current_state(), "enable");
        assert_eq!(handler.current_sys(), None);
    }

    #[test]
    fn ordinary_enable_with_sys_context_remains_reachable() {
        let mut handler = fortinet().expect("create Fortinet handler");
        let sys = "root".to_string();
        let modes = ["Enable"];

        handler.read("FGT60F (root) #");
        let prefer_sys = handler.requests_sys_prompt(&modes);
        handler.reclassify_prompt(prefer_sys);

        assert_eq!(handler.current_state(), "enable");
        assert!(
            handler
                .trans_state_write_candidates(&modes, Some(&sys))
                .is_ok()
        );
    }
}

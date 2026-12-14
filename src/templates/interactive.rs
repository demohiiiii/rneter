//! Device recognition for existing interactive sessions. Observing a session never sends commands.

use std::collections::HashSet;

use super::{
    DetectConfidence, DetectFactSource, DetectSnapshot, available_detect_profiles,
    available_templates, by_name, detect_profile_by_name, score_builtin_templates,
    template_metadata,
};
use crate::device::{DeviceHandler, latest_terminal_fragment};
use crate::error::ConnectError;

const MAX_EVIDENCE: usize = 16 * 1024;
const PREFERRED: &[&str] = &[
    "cisco_ios",
    "huawei",
    "juniper_junos",
    "h3c_comware",
    "linux",
];

/// Device template currently used to interpret the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedDevice {
    pub template: String,
    pub vendor: String,
    pub confirmed: bool,
}

/// A device identification candidate and the evidence available to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSuggestion {
    pub template: String,
    pub vendor: String,
    /// Probe command whose output supplied evidence, empty for a prompt-only guess.
    pub command: String,
    /// Other vendors with matching prompts.
    pub others: Vec<String>,
    /// Suggested probe command for stronger evidence.
    pub hint: String,
}

/// Resolve a template's vendor, or return its name for unrecognized templates.
pub fn template_vendor(template: &str) -> String {
    template_metadata(template).map_or_else(|_| template.to_owned(), |metadata| metadata.vendor)
}

fn canonical(template: &str) -> String {
    template_metadata(template).map_or_else(|_| template.to_owned(), |metadata| metadata.name)
}

#[derive(Default)]
struct PassiveDetection {
    candidates: Vec<(String, DeviceHandler)>,
    snapshot: DetectSnapshot,
    commands: Vec<String>,
    capture: Option<(String, String)>,
    last_suggestion: Option<String>,
    rejected: HashSet<String>,
    pending: Option<DeviceSuggestion>,
}

impl PassiveDetection {
    fn new() -> Self {
        let candidates = available_templates()
            .iter()
            .filter_map(|&name| Some((name.to_owned(), by_name(name).ok()?)))
            .collect();
        let mut commands: Vec<String> = available_detect_profiles()
            .into_iter()
            .flat_map(|(_, profile)| profile.probes.into_iter().map(|probe| probe.command))
            .collect();
        commands.sort_unstable();
        commands.dedup();
        Self {
            candidates,
            commands,
            ..Self::default()
        }
    }

    fn choose(&mut self, line: &str) -> Option<(String, DeviceHandler)> {
        let matched: Vec<_> = self
            .candidates
            .iter_mut()
            .enumerate()
            .filter_map(|(index, (_, handler))| handler.read_prompt(line).then_some(index))
            .collect();
        if matched.is_empty() {
            return None;
        }
        let eligible: Vec<_> = matched
            .iter()
            .copied()
            .filter(|&index| !self.rejected.contains(&self.candidates[index].0))
            .collect();
        if eligible.is_empty() {
            return None;
        }
        self.snapshot.initial_prompt = latest_terminal_fragment(line).trim().to_owned();
        let report = score_builtin_templates(&self.snapshot);
        let best = eligible.into_iter().max_by_key(|&index| {
            let name = &self.candidates[index].0;
            let score = report
                .candidates
                .iter()
                .find(|c| c.template_name == *name)
                .map_or(0, |c| c.score);
            let rank = PREFERRED
                .iter()
                .position(|&preferred| preferred == name)
                .unwrap_or(PREFERRED.len());
            (score, std::cmp::Reverse(rank))
        })?;
        let name = self.candidates[best].0.clone();
        if !self.rejected.contains(&name) {
            let vendor = template_vendor(&name);
            let mut others = Vec::new();
            for index in matched.into_iter().filter(|&index| {
                index != best && !self.rejected.contains(&self.candidates[index].0)
            }) {
                let other = template_vendor(&self.candidates[index].0);
                if other != vendor && other != "Generic" && !others.contains(&other) {
                    others.push(other);
                    if others.len() == 3 {
                        break;
                    }
                }
            }
            let hint = detect_profile_by_name(&name)
                .and_then(|profile| profile.probes.into_iter().next())
                .map_or_else(String::new, |probe| probe.command);
            self.pending = Some(DeviceSuggestion {
                template: name.clone(),
                vendor,
                command: String::new(),
                others,
                hint,
            });
        }
        let chosen = self.candidates.swap_remove(best);
        self.candidates.clear();
        Some(chosen)
    }

    fn start_command(&mut self, command: &str) {
        let typed: Vec<_> = command
            .split('|')
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        self.capture = self
            .commands
            .iter()
            .find(|probe| {
                let mut words = probe.split_whitespace();
                typed.iter().all(|word| {
                    words.next().is_some_and(|full| {
                        full.starts_with(word) && (word.len() >= 2 || full.len() == word.len())
                    })
                }) && words.next().is_none()
            })
            .map(|probe| (probe.clone(), String::new()));
    }

    fn finish_command(&mut self) {
        let Some((command, output)) = self.capture.take() else {
            return;
        };
        self.snapshot.probe_outputs.insert(command, output);
        let report = score_builtin_templates(&self.snapshot);
        let Some(best) = report.candidates.iter().find(|candidate| {
            candidate.confidence != DetectConfidence::Low
                && !self.rejected.contains(&candidate.template_name)
        }) else {
            return;
        };
        if self.last_suggestion.as_ref() == Some(&best.template_name) {
            return;
        }
        let command = best
            .matched_facts
            .iter()
            .find(|fact| fact.source == DetectFactSource::ProbeOutput)
            .map_or_else(String::new, |fact| fact.command.clone());
        self.last_suggestion = Some(best.template_name.clone());
        self.pending = Some(DeviceSuggestion {
            template: best.template_name.clone(),
            vendor: template_vendor(&best.template_name),
            command,
            others: Vec::new(),
            hint: String::new(),
        });
    }
}

fn append_evidence(buffer: &mut String, text: &str) {
    let mut end = text.len().min(MAX_EVIDENCE.saturating_sub(buffer.len()));
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    buffer.push_str(&text[..end]);
}

/// Interprets device prompts, modes and command output for an interactive session.
/// The terminal client supplies text at command boundaries, including commands the user entered.
pub struct DeviceObserver {
    template: String,
    handler: Option<DeviceHandler>,
    detection: Option<PassiveDetection>,
    mode: String,
    last_prompt: String,
    failed: bool,
}

impl DeviceObserver {
    /// Start with a known template or recognize one from observed output when it is `None`.
    pub fn new(template: Option<&str>) -> Result<Self, ConnectError> {
        Ok(Self {
            template: template.map_or_else(String::new, canonical),
            handler: template.map(by_name).transpose()?,
            detection: template.is_none().then(PassiveDetection::new),
            mode: String::new(),
            last_prompt: String::new(),
            failed: false,
        })
    }

    pub fn device(&self) -> Option<ObservedDevice> {
        self.handler.as_ref()?;
        Some(ObservedDevice {
            template: self.template.clone(),
            vendor: template_vendor(&self.template),
            confirmed: self.detection.is_none(),
        })
    }

    /// Latest mode recognized by the device template, empty before recognition.
    pub fn mode(&self) -> &str {
        &self.mode
    }

    /// The template's current prompt, if it has recognized one.
    pub fn current_prompt(&self) -> Option<&str> {
        self.handler.as_ref()?.current_prompt()
    }

    /// Whether the terminal should treat `?` at a device prompt as inline help.
    pub fn has_inline_help(&self) -> bool {
        self.template != "linux"
    }

    /// Apply a confirmed template and interpret the last prompt with it.
    pub fn confirm(&mut self, template: &str) -> Result<(), ConnectError> {
        let mut handler = by_name(template)?;
        self.mode.clear();
        if !self.last_prompt.is_empty() && handler.read_prompt(&self.last_prompt) {
            handler.read(&self.last_prompt);
            self.mode = handler.current_state().to_string();
        }
        self.handler = Some(handler);
        self.template = canonical(template);
        self.detection = None;
        Ok(())
    }

    pub fn reject(&mut self, template: &str) {
        if let Some(detection) = &mut self.detection {
            let template = canonical(template);
            if detection
                .pending
                .as_ref()
                .is_some_and(|suggestion| suggestion.template == template)
            {
                detection.pending = None;
            }
            detection.rejected.insert(template);
        }
    }

    pub fn take_suggestion(&mut self) -> Option<DeviceSuggestion> {
        self.detection.as_mut()?.pending.take()
    }

    /// Supply a line of login output before the first prompt.
    pub fn observe_banner(&mut self, line: &str) {
        if let Some(detection) = &mut self.detection {
            append_evidence(&mut detection.snapshot.initial_output, line);
        }
    }

    /// Recognize a complete prompt or the current, still-unterminated output fragment.
    pub fn observe_prompt(&mut self, line: &str) -> bool {
        if self.handler.is_none() {
            let Some((name, handler)) = self
                .detection
                .as_mut()
                .and_then(|detection| detection.choose(line))
            else {
                return false;
            };
            self.template = name;
            self.handler = Some(handler);
        }
        let Some(handler) = &mut self.handler else {
            return false;
        };
        if !handler.read_prompt(line) {
            return false;
        }
        handler.read(line);
        self.mode = handler.current_state().to_string();
        self.last_prompt = line.to_owned();
        true
    }

    /// Start observing the result of a command already sent by the caller.
    pub fn start_command(&mut self, command: &str) {
        self.failed = false;
        if let Some(detection) = &mut self.detection {
            detection.start_command(command);
        }
    }

    pub fn observe_command_output(&mut self, line: &str) {
        if let Some(handler) = &mut self.handler {
            handler.read(line);
            self.failed |= handler.error();
        }
        if let Some((_, output)) = self
            .detection
            .as_mut()
            .and_then(|detection| detection.capture.as_mut())
        {
            append_evidence(output, line);
        }
    }

    /// Score any evidence collected from the command and report whether its output contained an error.
    pub fn finish_command(&mut self) -> bool {
        if let Some(detection) = &mut self.detection {
            detection.finish_command();
        }
        std::mem::take(&mut self.failed)
    }

    /// Whether `line` looks like a device pagination prompt (`--More--`, `---- More ----`, etc.).
    pub fn is_more_prompt(&self, line: &str) -> bool {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(handler) = &self.handler
            && handler.read_more(line)
        {
            return true;
        }
        generic_more_prompt(trimmed)
    }

    /// Command to temporarily disable terminal pagination for the active device template.
    pub fn disable_paging_command(&self) -> Option<&'static str> {
        disable_paging_for_template(&self.template)
    }
}

fn generic_more_prompt(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "--more--" | "-- more --" | "---- more ----" | "<--- more --->" | "more"
    ) || lower.starts_with("--more--")
        || lower.starts_with("---- more ----")
        || lower.starts_with("---(more")
}

/// Return the standard CLI command to disable pagination for a template name.
pub fn disable_paging_for_template(template: &str) -> Option<&'static str> {
    match canonical(template).as_str() {
        "cisco_ios" | "cisco_xe" | "cisco_nxos" | "arista_eos" | "ruijie_os" | "dell_os10"
        | "hillstone_stoneos" | "zte_zxros" | "maipu" | "dptech" | "venustech" => {
            Some("terminal length 0")
        }
        "cisco_asa" => Some("terminal pager 0"),
        "huawei" => Some("screen-length 0 temporary"),
        "h3c_comware" | "hp_comware" => Some("screen-length disable"),
        "juniper_junos" => Some("set cli screen-length 0"),
        "paloalto_panos" => Some("set cli pager off"),
        "aruba_aoscx" => Some("no page"),
        "checkpoint_gaia" => Some("set clienv rows 0"),
        _ => None,
    }
}

/// A vendor-aware command snippet for quick execution in an interactive terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceSnippet {
    pub name: &'static str,
    pub command: &'static str,
    pub category: &'static str,
}

/// Curated inspection and troubleshooting commands for a given device template.
pub fn template_snippets(template: Option<&str>) -> Vec<DeviceSnippet> {
    let key = template.map(canonical).unwrap_or_default();
    match key.as_str() {
        "huawei" => vec![
            DeviceSnippet {
                name: "查看版本信息",
                command: "display version",
                category: "基础",
            },
            DeviceSnippet {
                name: "查看接口状态摘要",
                command: "display ip interface brief",
                category: "接口",
            },
            DeviceSnippet {
                name: "查看物理接口摘要",
                command: "display interface brief",
                category: "接口",
            },
            DeviceSnippet {
                name: "查看当前运行配置",
                command: "display current-configuration",
                category: "配置",
            },
            DeviceSnippet {
                name: "查看路由表",
                command: "display ip routing-table",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 BGP 邻居",
                command: "display bgp peer",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 OSPF 邻居",
                command: "display ospf peer brief",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 ARP 表",
                command: "display arp all",
                category: "二层",
            },
            DeviceSnippet {
                name: "查看 MAC 地址表",
                command: "display mac-address",
                category: "二层",
            },
            DeviceSnippet {
                name: "查看 LLDP 邻居",
                command: "display lldp neighbor brief",
                category: "二层",
            },
            DeviceSnippet {
                name: "查看告警与日志",
                command: "display logbuffer",
                category: "排障",
            },
            DeviceSnippet {
                name: "临时关闭分页",
                command: "screen-length 0 temporary",
                category: "终端",
            },
        ],
        "h3c_comware" | "hp_comware" => vec![
            DeviceSnippet {
                name: "查看版本信息",
                command: "display version",
                category: "基础",
            },
            DeviceSnippet {
                name: "查看接口状态摘要",
                command: "display interface brief",
                category: "接口",
            },
            DeviceSnippet {
                name: "查看 IP 接口摘要",
                command: "display ip interface brief",
                category: "接口",
            },
            DeviceSnippet {
                name: "查看当前配置",
                command: "display current-configuration",
                category: "配置",
            },
            DeviceSnippet {
                name: "查看路由表",
                command: "display ip routing-table",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 BGP 邻居",
                command: "display bgp peer ipv4",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 OSPF 邻居",
                command: "display ospf peer",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 LLDP 邻居",
                command: "display lldp neighbor-information list",
                category: "二层",
            },
            DeviceSnippet {
                name: "查看日志缓冲",
                command: "display logbuffer",
                category: "排障",
            },
            DeviceSnippet {
                name: "关闭分页",
                command: "screen-length disable",
                category: "终端",
            },
        ],
        "juniper_junos" => vec![
            DeviceSnippet {
                name: "查看版本信息",
                command: "show version",
                category: "基础",
            },
            DeviceSnippet {
                name: "查看接口摘要",
                command: "show interfaces terse",
                category: "接口",
            },
            DeviceSnippet {
                name: "查看配置（set 格式）",
                command: "show configuration | display set",
                category: "配置",
            },
            DeviceSnippet {
                name: "查看路由表",
                command: "show route",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 BGP 摘要",
                command: "show bgp summary",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 OSPF 邻居",
                command: "show ospf neighbor",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 LLDP 邻居",
                command: "show lldp neighbors",
                category: "二层",
            },
            DeviceSnippet {
                name: "查看系统日志",
                command: "show log messages | last 50",
                category: "排障",
            },
            DeviceSnippet {
                name: "关闭分页",
                command: "set cli screen-length 0",
                category: "终端",
            },
        ],
        "fortinet" => vec![
            DeviceSnippet {
                name: "查看系统状态",
                command: "get system status",
                category: "基础",
            },
            DeviceSnippet {
                name: "查看接口状态",
                command: "get system interface physical",
                category: "接口",
            },
            DeviceSnippet {
                name: "查看路由表",
                command: "get router info routing-table all",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 BGP 摘要",
                command: "get router info bgp summary",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看会话统计",
                command: "get system session status",
                category: "排障",
            },
        ],
        "paloalto_panos" => vec![
            DeviceSnippet {
                name: "查看系统信息",
                command: "show system info",
                category: "基础",
            },
            DeviceSnippet {
                name: "查看接口状态",
                command: "show interface all",
                category: "接口",
            },
            DeviceSnippet {
                name: "查看路由表",
                command: "show routing route",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 BGP 摘要",
                command: "show routing protocol bgp summary",
                category: "路由",
            },
            DeviceSnippet {
                name: "关闭分页",
                command: "set cli pager off",
                category: "终端",
            },
        ],
        "linux" => vec![
            DeviceSnippet {
                name: "查看网络接口",
                command: "ip -br addr",
                category: "接口",
            },
            DeviceSnippet {
                name: "查看路由表",
                command: "ip route",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看监听端口",
                command: "ss -tulnp",
                category: "排障",
            },
            DeviceSnippet {
                name: "查看系统负载",
                command: "uptime && free -h && df -h",
                category: "基础",
            },
            DeviceSnippet {
                name: "查看邻居表",
                command: "ip neigh",
                category: "二层",
            },
        ],
        _ => vec![
            // Cisco IOS / XE / NX-OS / Arista / Ruijie / Hillstone / ZTE / Generic
            DeviceSnippet {
                name: "查看版本信息",
                command: "show version",
                category: "基础",
            },
            DeviceSnippet {
                name: "查看 IP 接口摘要",
                command: "show ip interface brief",
                category: "接口",
            },
            DeviceSnippet {
                name: "查看接口状态",
                command: "show interfaces status",
                category: "接口",
            },
            DeviceSnippet {
                name: "查看运行配置",
                command: "show running-config",
                category: "配置",
            },
            DeviceSnippet {
                name: "查看路由表",
                command: "show ip route",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 BGP 摘要",
                command: "show ip bgp summary",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 OSPF 邻居",
                command: "show ip ospf neighbor",
                category: "路由",
            },
            DeviceSnippet {
                name: "查看 ARP 表",
                command: "show arp",
                category: "二层",
            },
            DeviceSnippet {
                name: "查看 MAC 地址表",
                command: "show mac address-table",
                category: "二层",
            },
            DeviceSnippet {
                name: "查看 CDP/LLDP 邻居",
                command: "show cdp neighbors",
                category: "二层",
            },
            DeviceSnippet {
                name: "查看系统日志",
                command: "show logging",
                category: "排障",
            },
            DeviceSnippet {
                name: "临时关闭分页",
                command: "terminal length 0",
                category: "终端",
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_more_prompts_and_disable_paging_commands() {
        let huawei = DeviceObserver::new(Some("huawei")).unwrap();
        assert!(huawei.is_more_prompt("  ---- More ----"));
        assert_eq!(
            huawei.disable_paging_command(),
            Some("screen-length 0 temporary")
        );

        let cisco = DeviceObserver::new(Some("cisco_ios")).unwrap();
        assert!(cisco.is_more_prompt(" --More-- "));
        assert_eq!(cisco.disable_paging_command(), Some("terminal length 0"));

        let juniper = DeviceObserver::new(Some("juniper_junos")).unwrap();
        assert!(juniper.is_more_prompt("---(more 42%)---"));
        assert_eq!(
            juniper.disable_paging_command(),
            Some("set cli screen-length 0")
        );

        assert!(!template_snippets(Some("huawei")).is_empty());
        assert!(!template_snippets(None).is_empty());
    }

    #[test]
    fn rejected_prompt_suggestion_is_not_selected() {
        let mut observer = DeviceObserver::new(None).unwrap();
        observer.reject("cisco_ios");

        assert!(observer.observe_prompt("router# "));
        assert_ne!(observer.device().unwrap().template, "cisco_ios");
        assert_ne!(observer.take_suggestion().unwrap().template, "cisco_ios");
    }
}

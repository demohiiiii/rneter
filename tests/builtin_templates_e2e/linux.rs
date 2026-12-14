//! Virtual-device E2E tests for the `linux` template, including shell
//! exit-code capture.

use rneter::session::SshConnectionManager;
use rneter::testkit::{DevicePersona, ERROR_COMMAND, FakeSshDevice, FaultInjection};
use std::time::{Duration, Instant};

use crate::support;

#[tokio::test]
async fn linux_full_scenario() {
    support::run_full_scenario("linux").await;
}

#[tokio::test]
async fn linux_reports_shell_exit_codes() {
    let device = FakeSshDevice::spawn(DevicePersona::builtin("linux").expect("linux persona"))
        .await
        .expect("spawn linux device");
    let manager = SshConnectionManager::new();

    let output = manager
        .execute_command_with_context(
            device.connection_request().expect("request"),
            support::command("Root", "run e2e-check"),
            device.execution_context(),
        )
        .await
        .expect("exec as root");
    assert!(output.success, "output: {}", output.all);
    assert_eq!(output.exit_code, Some(0));

    let output = manager
        .execute_command_with_context(
            device.connection_request().expect("request"),
            support::command("Root", ERROR_COMMAND),
            device.execution_context(),
        )
        .await
        .expect("exec failing command as root");
    assert!(!output.success);
    assert_eq!(output.exit_code, Some(1));

    // The sudo password challenge was answered on the wire.
    assert!(
        device.received_commands().contains(&"sudo -i".to_string()),
        "device must see the sudo transition: {:?}",
        device.received_commands()
    );
}

#[tokio::test]
async fn linux_multi_mode_keeps_direct_root_session() {
    let mut persona = DevicePersona::builtin("linux").expect("linux persona");
    persona.initial_state = "root".to_string();
    let device = FakeSshDevice::spawn(persona)
        .await
        .expect("spawn root linux device");
    let manager = SshConnectionManager::new();

    let output = manager
        .execute_command_with_context(
            device.connection_request().expect("request"),
            support::command("Root,User", "run multi-mode-check"),
            device.execution_context(),
        )
        .await
        .expect("execute in accepted root mode");

    assert!(output.success, "output: {}", output.all);
    assert!(
        !device
            .received_commands()
            .iter()
            .any(|command| command == "exit"),
        "accepted root mode must not exit to user: {:?}",
        device.received_commands()
    );
}

#[tokio::test]
async fn linux_autodetected_from_virtual_device() {
    support::run_autodetect_scenario("linux").await;
}

#[tokio::test]
async fn linux_executes_trailing_semicolon_and_commented_commands_safely() {
    let mut persona = DevicePersona::builtin("linux").expect("linux persona");
    persona.canned_replies.push((
        "uname -a # kernel check".to_string(),
        "Linux e2e-node 6.8.0".to_string(),
    ));
    let device = FakeSshDevice::spawn(persona)
        .await
        .expect("spawn linux device");
    let manager = SshConnectionManager::new();

    // Trailing single semicolon must not produce `;; printf` syntax errors.
    let semi_output = manager
        .execute_command_with_context(
            device.connection_request().expect("request"),
            support::command("User", "uname -a;"),
            device.execution_context(),
        )
        .await
        .expect("exec trailing semicolon command");
    assert!(semi_output.success, "output: {}", semi_output.all);
    assert_eq!(semi_output.exit_code, Some(0));

    // Inline `#` comments use compound-block wrapping and preserve clean content.
    let comment_output = manager
        .execute_command_with_context(
            device.connection_request().expect("request"),
            support::command("User", "uname -a # kernel check"),
            device.execution_context(),
        )
        .await
        .expect("exec commented command");
    assert!(comment_output.success, "output: {}", comment_output.all);
    assert_eq!(comment_output.exit_code, Some(0));
    assert_eq!(comment_output.content, "Linux e2e-node 6.8.0");
    assert!(!comment_output.content.contains("__RNETER_EXIT_CODE__"));
}

#[tokio::test]
async fn linux_ssh_exec_channel_returns_protocol_exit_code_and_separated_streams() {
    let mut persona = DevicePersona::builtin("linux").expect("linux persona");
    persona
        .canned_replies
        .push(("uname -s".to_string(), "Linux".to_string()));
    let device = FakeSshDevice::spawn(persona)
        .await
        .expect("spawn linux device");
    let manager = SshConnectionManager::new();

    let ok = manager
        .exec_with_context(
            device.connection_request().expect("request"),
            "uname -s",
            None,
            device.execution_context(),
        )
        .await
        .expect("ssh exec ok");
    assert!(ok.success);
    assert_eq!(ok.exit_code, Some(0));
    assert_eq!(ok.stdout.trim(), "Linux");
    assert!(ok.stderr.is_empty());
    assert!(ok.signal.is_none());

    let err = manager
        .exec_with_context(
            device.connection_request().expect("request"),
            ERROR_COMMAND,
            None,
            device.execution_context(),
        )
        .await
        .expect("ssh exec failing command");
    assert!(!err.success);
    assert_eq!(err.exit_code, Some(1));
    assert!(err.stdout.is_empty());
    assert!(!err.stderr.trim().is_empty());
    assert!(err.signal.is_none());

    // Direct exec channel sends the raw command without shell marker wrapping.
    assert!(
        device.received_commands().contains(&"uname -s".to_string()),
        "received commands: {:?}",
        device.received_commands()
    );
}

#[tokio::test]
async fn linux_exec_does_not_require_an_interactive_shell() {
    let persona = DevicePersona::builtin("linux")
        .expect("linux persona")
        .with_faults(FaultInjection::new().with_rejected_shell(true));
    let device = FakeSshDevice::spawn(persona)
        .await
        .expect("spawn exec-only device");
    let output = SshConnectionManager::new()
        .exec_with_context(
            device.connection_request().expect("request"),
            "uname -s",
            None,
            device.execution_context(),
        )
        .await
        .expect("direct exec should work when shell is rejected");
    assert!(output.success);
    assert_eq!(output.exit_code, Some(0));
    assert!(device.received_commands().contains(&"uname -s".to_string()));
}

#[tokio::test]
async fn linux_exec_timeout_covers_the_entire_connection_and_request() {
    let device = FakeSshDevice::spawn(
        DevicePersona::builtin("linux")
            .expect("linux persona")
            .with_faults(FaultInjection::new().with_command_delay(Duration::from_millis(500))),
    )
    .await
    .expect("spawn delayed device");
    let timeout = Duration::from_millis(100);
    let started = Instant::now();
    let error = SshConnectionManager::new()
        .exec_with_context(
            device.connection_request().expect("request"),
            "uname -s",
            Some(timeout),
            device.execution_context(),
        )
        .await
        .expect_err("command should hit total deadline");
    assert!(matches!(error, rneter::error::ConnectError::ExecTimeout(_)));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn linux_venv_prompt_is_recognized_end_to_end() {
    let mut persona = DevicePersona::builtin("linux").expect("linux persona");
    persona.prompts.insert(
        "user".to_string(),
        "(venv) ubuntu@linux-host:~$ ".to_string(),
    );
    let device = FakeSshDevice::spawn(persona)
        .await
        .expect("spawn venv linux device");
    let manager = SshConnectionManager::new();

    let output = manager
        .execute_command_with_context(
            device.connection_request().expect("request"),
            support::command("User", "python --version"),
            device.execution_context(),
        )
        .await
        .expect("exec under venv prompt");
    assert!(output.success, "output: {}", output.all);
    assert_eq!(output.exit_code, Some(0));
}

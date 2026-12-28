//! Virtual-device E2E test for the `cisco_asa` template.

use crate::support;
use rneter::error::ConnectError;
use rneter::session::SshConnectionManager;
use rneter::testkit::{DevicePersona, FakeSshDevice};
use tokio::time::{Duration, timeout};

#[tokio::test]
async fn cisco_asa_full_scenario() {
    support::run_full_scenario("cisco_asa").await;
}

#[tokio::test]
async fn cisco_asa_autodetected_from_virtual_device() {
    support::run_autodetect_scenario("cisco_asa").await;
}

#[tokio::test]
async fn cisco_asa_handles_more_prompt() {
    support::run_pager_scenario("cisco_asa", "Login", "show pages", "<--- More --->").await;
}

#[tokio::test]
async fn login_needs_no_enable_and_missing_password_discards_the_prompt() {
    let mut persona = DevicePersona::builtin("cisco_asa").unwrap();
    persona.enable_password = None;
    let device = FakeSshDevice::spawn(persona).await.unwrap();
    let manager = SshConnectionManager::new();
    let session = timeout(
        Duration::from_secs(3),
        manager.open_session(
            device.connection_request().unwrap(),
            device.execution_context(),
            None,
        ),
    )
    .await
    .expect("login should not wait for enable")
    .unwrap();
    assert!(device.received_commands().is_empty());
    let login = support::command("Login", "show version");
    assert!(
        session
            .execute_command(login.clone())
            .await
            .unwrap()
            .success
    );
    let result = timeout(
        Duration::from_secs(3),
        session.execute_command(support::command("Enable", "show clock")),
    )
    .await
    .expect("missing password should fail at the prompt");
    assert!(
        matches!(result, Err(ConnectError::MissingEnablePassword)),
        "{result:?}"
    );
    assert!(session.execute_command(login).await.unwrap().success);
    assert_eq!(
        device.received_commands(),
        ["show version", "enable", "show version"]
    );
}

#[tokio::test]
async fn passwordless_enable_runs_deferred_paging_once() {
    let mut persona = DevicePersona::builtin("cisco_asa").unwrap();
    persona.enable_password = None;
    persona.challenges.clear();
    let device = FakeSshDevice::spawn(persona).await.unwrap();
    let manager = SshConnectionManager::new();
    let session = manager
        .open_session(
            device.connection_request().unwrap(),
            device.execution_context(),
            None,
        )
        .await
        .unwrap();
    assert!(device.received_commands().is_empty());
    for mode in ["Enable", "Login", "Enable"] {
        assert!(
            session
                .execute_command(support::command(mode, "show clock"))
                .await
                .unwrap()
                .success
        );
    }
    assert_eq!(
        device.received_commands(),
        [
            "enable",
            "terminal pager 0",
            "show clock",
            "disable",
            "show clock",
            "enable",
            "show clock"
        ]
    );
}

#[tokio::test]
async fn explicit_empty_enable_password_sends_one_return() {
    let mut persona = DevicePersona::builtin("cisco_asa").unwrap();
    persona.enable_password = Some(String::new());
    persona.challenges[0].response.clear();
    let device = FakeSshDevice::spawn(persona).await.unwrap();
    SshConnectionManager::new()
        .open_session(
            device.connection_request().unwrap(),
            device.execution_context(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        device.received_commands(),
        ["enable", "", "terminal pager 0"]
    );
}

#[tokio::test]
async fn privileged_prompt_needs_no_enable_password_for_paging() {
    let mut persona = DevicePersona::builtin("cisco_asa").unwrap();
    persona.enable_password = None;
    persona.initial_state = "enable".into();
    let device = FakeSshDevice::spawn(persona).await.unwrap();
    SshConnectionManager::new()
        .open_session(
            device.connection_request().unwrap(),
            device.execution_context(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(device.received_commands(), ["terminal pager 0"]);
}

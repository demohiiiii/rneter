![rneter — a workflow creates VLAN 42, fails to assign a port and runs the configured rollback](docs/rneter.svg)

<div align="center">

**Network device automation and interactive terminals in Rust**

[![crates.io](https://img.shields.io/crates/v/rneter?style=flat-square&color=087f69)](https://crates.io/crates/rneter)
[![docs.rs](https://img.shields.io/docsrs/rneter?style=flat-square)](https://docs.rs/rneter/)
[![CI](https://img.shields.io/github/actions/workflow/status/demohiiiii/rneter/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/demohiiiii/rneter/actions/workflows/ci.yml)
[![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-374151?style=flat-square)](Cargo.toml)
[![MIT license](https://img.shields.io/badge/license-MIT-374151?style=flat-square)](LICENSE)

[Quick start](#quick-start) · [Design](#design-and-influences) · [Comparison](#rneter-vs-netmiko-and-scrapli) · [User guide](docs/guide.md) · [API reference](https://docs.rs/rneter/) · [Examples](examples/) · [Changelog](CHANGELOG.md) · [简体中文](README_zh.md)

</div>

What happens if a switch accepts a new VLAN but rejects the port change? With `rneter`, each step can carry its own rollback command. The workflow tracks which steps succeeded, runs the configured compensation and reports whether it worked.

- **Automate a fleet.** Reuse SSH sessions, bound concurrency and inspect results per device.
- **Share a terminal.** Give automation exclusive access to an open shell, then return control to the operator without opening a second connection.
- **Test offline.** Reproduce a failed change with a virtual SSH device or replay a recorded session.

## Quick start

Reproduce the banner on a virtual Cisco IOS switch. `testkit` starts a loopback SSH server and scripts a failure when the workflow selects `Gi0/2`. No hardware or external credentials required. For a single read-only command, see the [basic example](docs/guide.md#quick-start).

```sh
cargo new rneter-demo
cd rneter-demo
cargo add rneter@0.6.0 --features testkit
cargo add tokio@1 --features macros,rt-multi-thread
```

Replace `src/main.rs` with:

```rust
use rneter::session::{Command, MANAGER, RollbackPolicy, TxBlock, TxStep, TxWorkflow};
use rneter::testkit::{DevicePersona, FakeSshDevice};

fn config(command: &str) -> Command {
    Command {
        mode: "Config".into(),
        command: command.into(),
        ..Default::default()
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let persona = DevicePersona::builtin("cisco_ios")?
        .with_canned_reply("interface Gi0/2", "Command rejected: port unavailable");
    let device = FakeSshDevice::spawn(persona).await?;
    let steps = [
        TxStep::new(config("vlan 42")).with_rollback(config("no vlan 42")),
        TxStep::new(config("interface Gi0/2")),
        TxStep::new(config("switchport access vlan 42")),
    ];
    let workflow = TxWorkflow {
        name: "access-port".into(),
        blocks: vec![TxBlock::from_steps("vlan", steps, RollbackPolicy::PerStep)?],
        fail_fast: true,
    };

    let result = MANAGER
        .execute_tx_workflow_with_context(
            device.connection_request()?,
            workflow,
            device.execution_context(),
        )
        .await?;
    let block = &result.block_results[0];
    assert!(!result.committed && block.rollback_succeeded);
    let commands = device.received_commands();
    assert!(commands.ends_with(&["interface Gi0/2".into(), "no vlan 42".into()]));
    println!(
        "Applied: {} | Rolled back: {}",
        block.executed_steps, block.rollback_steps
    );
    Ok(())
}
```

Run `cargo run`. The failure is intentional. The example checks the switch's command log, not just the client result:

```text
Applied: 1 | Rolled back: 1
```

The example assumes VLAN 42 did not exist before the workflow. Rollback runs commands you provide, not an atomic device restore. Check the original state and inspect rollback errors before retrying.

**Connecting to real devices?** Use `rneter = "0.6.0"` without `testkit`. Supply your own [connection request](docs/guide.md#quick-start), [authentication](docs/guide.md#ssh-authentication) and [host verification policy](docs/guide.md#connection-security). The virtual device's execution context is for tests only.

## Choose an API

| Task | Start with | Guide |
| --- | --- | --- |
| Run commands on a router or Linux host | `DeviceSession` | [Sessions and retries](docs/guide.md#reconnect-and-retry) |
| Answer prompts and confirmations | `CommandFlow` | [Interactive flows](docs/guide.md#custom-interactive-command-flows) |
| Hand an open terminal to automation | `LiveSharedSession` · `AutomationLease` | [Share a PTY](docs/guide.md#sharing-a-live-pty-with-automation) |
| Roll back a failed configuration change | `TxWorkflow` · `RollbackPolicy` | [Transactions](docs/guide.md#transaction-workflows) |
| Collect results from multiple devices | `SshConnectionManager` | [Fleet execution](docs/guide.md#fleet-execution) |
| Capture stdout, stderr and exit status without a PTY | `exec_with_context` | [Direct SSH exec](docs/guide.md#interactive-ssh-telnet-and-direct-exec) |
| Reproduce a session offline | `SessionRecorder` · `SessionReplayer` | [Recording and replay](docs/guide.md#session-recording-and-replay) |

An automation lease refuses to take over a terminal with unfinished input. If a command times out while waiting for a prompt, the session closes rather than passing an unknown shell state back to the operator.

## Device support

Each of the [26 built-in templates](src/templates/catalog.rs) has a matching [virtual device](docs/guide.md#testing-with-fake-devices-testkit). The template defines prompts, mode transitions and error patterns. You can also [define your own](docs/guide.md#template-and-state-machine-ecosystem).

| Platform | Examples |
| --- | --- |
| Routing and switching | Cisco IOS, IOS XE and NX-OS · Huawei VRP · H3C Comware · Junos · Arista EOS |
| Firewalls and appliances | Cisco ASA · FortiGate · PAN-OS · Check Point Gaia · Hillstone StoneOS |
| Linux | [User and root shells](docs/guide.md#linux-server-management), including `sudo` and `su` |

[Device modes and paging](docs/guide.md#supported-device-types) · [Template detection](docs/guide.md#template-autodetect) · [Virtual device CLI](examples/virtual_device.rs)

## Design and influences

The design draws on [Netmiko](https://github.com/ktbyers/netmiko), [Scrapli](https://github.com/carlmontanari/scrapli) and [OpenSecFlow/NetDriver](https://github.com/OpenSecFlow/netdriver). rneter separates two questions: **Which mode is the device in? If the next step fails, what should happen to the changes already applied?**

- **Device templates handle mode transitions.** On Cisco IOS, `DeviceHandler` recognizes `Router>` as `Login`. If a command requires `Config`, it sends `enable`, waits for `Router#`, sends `configure terminal`, then waits for `Router(config)#` before applying the change. If the device is already in `Config`, it skips those transitions. See [state machine design](docs/guide.md#design-rationale).
- **Workflows handle partial success.** A `TxStep` pairs a change with its undo command. A `TxBlock` sets the rollback policy, and `TxWorkflow` reports execution and rollback results for each block. The template knows how to enter configuration mode, but only the caller knows which changes are safe to undo. See [rollback policies](docs/guide.md#rollback-policies).

## rneter vs Netmiko and Scrapli

If you’ve used [Netmiko](https://github.com/ktbyers/netmiko/tree/v4.8.0) or [Scrapli](https://github.com/carlmontanari/scrapli/tree/v2.0.5/examples/cli), a single `show version` call may look familiar. All three libraries can send the command, wait for the prompt and return the output.

The difference becomes clearer when you ask **how to organize a task that takes several commands**.

- **Netmiko starts with a connection.** You connect to a device, inspect it, enter configuration mode and send a batch of commands. The script often follows the steps you would take at a terminal.
- **Scrapli starts with a platform definition and a set of inputs.** You can request configuration mode for one batch and operational mode for the next query. The library uses the platform definition to switch between them.
- **rneter starts with device state and a workflow.** Each step declares the mode it needs and can pair a change with an undo command. The state machine gets the device into the right mode. The workflow tracks which steps completed.

### Mechanism comparison

| Question | Netmiko | Scrapli | rneter |
| --- | --- | --- | --- |
| How do you describe a device? | Platform-specific connection classes | Built-in or custom YAML platform definitions | Templates for prompts, replies and transitions between modes |
| How do you switch modes? | Call helpers such as `enable()` or let a config method handle it | Set `requested_mode` when sending input | Declare the target state on the command and let the engine find a path |
| How do you answer prompts? | Send inputs in sequence and wait for expected prompts | Specify the prompt to wait for and the reply to send | Bind reply rules to a command and reuse them across flows |
| What comes back? | Processed command text by default | A result object with output and a failure flag | Command output plus per-step execution and rollback results for workflows |
| How do you investigate a failure? | Inspect the session log | Inspect a session recording and individual outputs | Replay recorded events or reproduce the failure on a virtual device |

### Same task, different approaches

**What if the device is already in configuration mode?**

With Netmiko, you typically pass a batch to `send_config_set()`, which checks whether it needs to enter configuration mode. With Scrapli, you can specify `requested_mode="configuration"` for the batch. Neither approach requires you to send `configure terminal` by hand every time.

In rneter, the target mode travels with the command. The same command requiring `Config` can run on a new connection or take over an operator’s [open terminal](docs/guide.md#sharing-a-live-pty-with-automation). A new connection might need to go from `Login` through `Enable`. A terminal already at `Router(config)#` can run the command immediately.

**What if the first step succeeds and the second fails?**

In the [quick start](#quick-start), the switch creates VLAN 42 but rejects `interface Gi0/2`. Stopping there still leaves the new VLAN on the switch.

- **Netmiko** can raise an exception when output matches a configured error pattern. The script checks which changes took effect and decides whether to remove VLAN 42.
- **Scrapli** stops sending the batch on an indicated failure by default. The application can inspect individual outputs and decide whether to send a cleanup command.
- **rneter** lets you attach `no vlan 42` to the step that creates the VLAN. With per-step rollback, the workflow runs the configured undo commands for completed steps in reverse order and reports whether recovery succeeded.

### Why this matters

For routine inventory collection, the command output may be all you need. When you build a configuration deployment service, operators also ask: **How far did the change get? What was undone? What still needs attention?** That’s why rneter tracks device state, execution steps and rollback results together.

The tradeoff is that custom platforms need state rules, and you must decide in advance which changes are safe to undo. If VLAN 42 already existed, for example, deleting it would be the wrong way to roll back this change.

## Development

From a checkout, run `cargo test --locked --all-features` to include the virtual SSH tests. To try a device from your own terminal, run `cargo run --example virtual_device --features testkit -- cisco_ios` and follow the printed SSH instructions.

[Report an issue](https://github.com/demohiiiii/rneter/issues) · [Contribute a change](https://github.com/demohiiiii/rneter/pulls) · [MIT license](LICENSE)

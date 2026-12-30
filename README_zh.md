![rneter 自动化工作流：创建 VLAN 42，端口分配失败，按预设策略回滚并删除新建的 VLAN](docs/rneter.svg)

<div align="center">

**用 Rust 构建网络设备自动化工具和交互式终端**

[![crates.io](https://img.shields.io/crates/v/rneter?style=flat-square&color=087f69)](https://crates.io/crates/rneter)
[![docs.rs](https://img.shields.io/docsrs/rneter?style=flat-square)](https://docs.rs/rneter/)
[![CI](https://img.shields.io/github/actions/workflow/status/demohiiiii/rneter/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/demohiiiii/rneter/actions/workflows/ci.yml)
[![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-374151?style=flat-square)](Cargo.toml)
[![MIT 许可证](https://img.shields.io/badge/license-MIT-374151?style=flat-square)](LICENSE)

[快速开始](#快速开始) · [设计思路](#设计思路与参考) · [三库对比](#与-netmiko-和-scrapli-的对比) · [使用指南](docs/guide_zh.md) · [API 文档](https://docs.rs/rneter/) · [示例](examples/) · [更新日志](CHANGELOG.md) · [English](README.md)

</div>

交换机已创建 VLAN，却拒绝了后续的端口配置，怎么办？用 `rneter`，你可以为每一步指定回滚命令。工作流会记录哪些步骤已成功，按策略执行补偿，并告诉你回滚是否成功。

- **批量巡检**：复用 SSH 会话，限制并发数，逐台查看执行结果。
- **共享终端**：自动化任务可以独占当前终端，完成后再把控制权交还给操作员，无需新建连接。
- **离线测试**：用虚拟 SSH 设备复现失败的变更，或在测试中回放已录制的会话。

## 快速开始

用虚拟 Cisco IOS 交换机复现页头中的工作流。`testkit` 在本机回环地址启动 SSH 服务，模拟设备拒绝进入 `Gi0/2` 接口的场景。无需真实设备或外部账号。只想先跑一条只读命令？请看[基础示例](docs/guide_zh.md#快速开始)。

```sh
cargo new rneter-demo
cd rneter-demo
cargo add rneter@0.6.0 --features testkit
cargo add tokio@1 --features macros,rt-multi-thread
```

将 `src/main.rs` 替换为：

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

运行 `cargo run`。第二步失败是刻意设计的，示例会检查虚拟交换机的命令记录，确认端口操作失败后紧接着执行了回滚命令：

```text
Applied: 1 | Rolled back: 1
```

示例假设 VLAN 42 之前不存在。回滚执行的是你提供的补偿命令，不能保证设备原子恢复。实际变更前应核实原有配置，重试前应检查回滚结果。

**连接真实设备时**，只需添加 `rneter = "0.6.0"`，无需开启 `testkit`。请自行配置[连接参数](docs/guide_zh.md#快速开始)、[认证方式](docs/guide_zh.md#ssh-认证方式)和[主机密钥验证策略](docs/guide_zh.md#连接安全)。虚拟设备的执行上下文仅用于测试。

## 按任务选择 API

| 我要做什么 | 从哪个 API 开始 | 使用指南 |
| --- | --- | --- |
| 在网络设备或 Linux 主机上执行命令 | `DeviceSession` | [会话与重试](docs/guide_zh.md#重连与重试) |
| 处理交互式提问和确认 | `CommandFlow` | [交互命令流程](docs/guide_zh.md#自定义交互命令流程) |
| 让自动化任务接管当前终端 | `LiveSharedSession` · `AutomationLease` | [共享 PTY](docs/guide_zh.md#人工与自动化共享同一-pty) |
| 在配置变更失败时回滚 | `TxWorkflow` · `RollbackPolicy` | [事务工作流](docs/guide_zh.md#事务工作流) |
| 从多台设备采集结果 | `SshConnectionManager` | [批量执行](docs/guide_zh.md#fleet-批量执行) |
| 不开 PTY，分别获取标准输出、错误和退出码 | `exec_with_context` | [SSH 直接执行](docs/guide_zh.md#交互式-sshtelnet-与直接-exec) |
| 离线复现一次会话 | `SessionRecorder` · `SessionReplayer` | [录制与回放](docs/guide_zh.md#会话录制与回放) |

如果终端里还有未提交的输入，自动化任务会拒绝接管。如果命令在等待提示符时超时，会话将关闭，避免操作员在状态不明的终端里继续输入。

## 设备支持

[26 个内置模板](src/templates/catalog.rs)都有对应的[虚拟设备](docs/guide_zh.md#虚拟设备测试能力testkit)。模板描述设备提示符、模式切换规则和错误特征。也可以[自定义模板](docs/guide_zh.md#模板与状态机生态)来适配新设备。

| 设备类型 | 代表平台 |
| --- | --- |
| 路由与交换 | Cisco IOS、IOS XE、NX-OS、华为 VRP、H3C Comware、Junos、Arista EOS |
| 防火墙与安全设备 | Cisco ASA、FortiGate、PAN-OS、Check Point Gaia、Hillstone StoneOS |
| Linux | [普通用户与 root 会话](docs/guide_zh.md#linux-主机管理)，支持 `sudo` 和 `su` |

[设备模式与分页](docs/guide_zh.md#支持的设备类型) · [模板自动识别](docs/guide_zh.md#模板自动识别) · [虚拟设备 CLI](examples/virtual_device.rs)

## 设计思路与参考

rneter 的设计参考了 [Netmiko](https://github.com/ktbyers/netmiko)、[Scrapli](https://github.com/carlmontanari/scrapli) 和 [OpenSecFlow/NetDriver](https://github.com/OpenSecFlow/netdriver)。它把设备操作拆成两个问题：**设备现在处于什么模式？如果下一步失败，已经执行的操作该怎么处理？**

- **设备模板负责切换模式。** 以 Cisco IOS 为例，看到 `Router>`，`DeviceHandler` 识别出当前是 `Login`。如果命令要求 `Config`，它会先发送 `enable`，确认 `Router#` 后再发送 `configure terminal`，等到 `Router(config)#` 才下发配置。如果已经在 `Config`，就不必重复切换。详见[状态机设计](docs/guide_zh.md#设计思路)。
- **工作流负责处理部分成功。** `TxStep` 把变更命令和对应的撤销命令放在一起。`TxBlock` 指定回滚策略，`TxWorkflow` 记录各块的执行和回滚结果。设备模板知道怎样进入配置模式，但只有调用方知道哪些变更可以安全撤销。详见[回滚策略](docs/guide_zh.md#回滚策略)。

## 与 Netmiko 和 Scrapli 的对比

如果你用过 [Netmiko](https://github.com/ktbyers/netmiko/tree/v4.8.0) 或 [Scrapli](https://github.com/carlmontanari/scrapli/tree/v2.0.5/examples/cli)，单看一条 `show version`，可能很难看出 rneter 有什么不同。三个库都能发出命令，等设备返回提示符，再把结果交给你。

区别在于，**当一项任务需要连续执行多条命令时，你会怎样组织这段程序？**

- **Netmiko 以设备连接为中心。** 你连上一台设备，在这个连接上查询状态、进入配置模式、下发一组命令。写出来的脚本往往很像你在终端里操作设备的过程。
- **Scrapli 以平台定义和输入为中心。** 你可以在发送命令时指定目标模式。比如这组命令需要配置模式，下一条查询需要操作模式，库会根据平台定义处理切换。
- **rneter 以设备状态和工作流为中心。** 你为每一步声明需要的模式，还可以把撤销操作和变更写在一起。执行时，状态机负责到达目标模式，工作流负责跟踪哪些步骤已经完成。

### 机制对照

| 维度 | Netmiko | Scrapli | rneter |
| --- | --- | --- | --- |
| 如何描述设备 | 不同平台的连接类 | 内置或自定义的 YAML 平台定义 | 包含提示符、应答规则和模式切换路径的设备模板 |
| 如何切换模式 | 调用 `enable()` 等方法，或交给配置方法处理 | 发送命令时指定 `requested_mode` | 为命令指定目标状态，状态机从当前位置寻找路径 |
| 如何处理交互 | 依次发送输入、等待预期提示 | 指定等待的提示和回复内容 | 将应答规则绑定到命令，在多个流程中复用 |
| 如何查看结果 | 默认返回处理后的命令文本 | 结果对象包含输出和失败标志 | 除命令输出外，工作流还记录每一步的执行和回滚结果 |
| 如何复现问题 | 查看会话日志 | 查看会话录制和逐条输出 | 回放录制事件，或用虚拟设备重现故障 |

### 同一任务，不同的处理思路

**下发配置前，设备可能已经处于配置模式。**

用 Netmiko 时，你通常会把一组配置交给 `send_config_set()`，由它检查是否需要进入配置模式。用 Scrapli 时，你可以给这组输入指定 `requested_mode="configuration"`。两种写法都不需要每次手动发送 `configure terminal`。

在 rneter 中，目标模式是命令本身的一部分。同一条要求 `Config` 的命令，既可以在新连接上执行，也可以接管操作员已经打开的[共享终端](docs/guide_zh.md#人工与自动化共享同一-pty)来执行。前者可能要从 `Login` 经过 `Enable`，后者看到 `Router(config)#` 就能直接执行。

**如果第一步成功，第二步失败呢？**

回到[快速开始](#快速开始)的例子：交换机创建了 VLAN 42，却拒绝了 `interface Gi0/2`。此时即使不再发送后续命令，VLAN 42 也已经留在设备上。

- **Netmiko** 可以根据配置的错误模式抛出异常。脚本捕获异常后，检查哪些变更已经生效，再决定是否删除 VLAN 42。
- **Scrapli** 默认在识别到失败时停止发送这组命令。程序可以检查逐条输出，判断是否需要补发清理命令。
- **rneter** 可以在创建 VLAN 这一步就写好 `no vlan 42`。如果采用逐步回滚策略，后续步骤失败时，工作流会按逆序执行已完成步骤对应的撤销命令，并单独报告回滚是否成功。

### 为什么这很重要

如果你只是定期采集设备信息，拿到命令输出往往就够了。如果你在做配置发布平台，操作员还会问：**改到了哪一步？哪些改动已经撤销？哪些还需要我处理？** 这正是 rneter 把设备状态、执行步骤和回滚结果放在一起的原因。

代价是你需要为自定义设备维护状态规则，也要事先想清楚哪些操作可以安全撤销。比如 VLAN 42 如果原本就存在，就不能把删除它当作这次变更的回滚操作。

## 参与开发

在仓库根目录运行 `cargo test --locked --all-features`，可执行包含虚拟 SSH 设备的测试。想用自己的终端连接虚拟设备，可以运行 `cargo run --example virtual_device --features testkit -- cisco_ios`，再按输出的 SSH 连接信息登录。

[反馈问题](https://github.com/demohiiiii/rneter/issues) · [贡献代码](https://github.com/demohiiiii/rneter/pulls) · [MIT 许可证](LICENSE)

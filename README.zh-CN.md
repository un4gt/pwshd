# pwshd

[English](README.md) · **简体中文**

**在 Windows 上复用 PowerShell 7 进程。** 命令行工具频繁调用 `git status` 这类短命令时，pwshd 让 PowerShell 常驻，省去反复启动的时间。每条命令仍会实际执行。

## 快速开始

准备好 Rust 稳定版和 Windows 编译工具链，将 Cargo 的 `bin` 目录加入 `PATH`，然后在 PowerShell 7 中运行以下命令。

```powershell
cargo install --git https://github.com/un4gt/pwshd.git --locked
pwshd -NoProfile -Command '$PID'
pwshd -NoProfile -Command '$PID'
pwshd stats --current
```

在刚启动且空闲的实例上，两次 PID 应该相同，统计中会出现 `Commands 2` 和 `Reuse 1`。保留单引号，让 `$PID` 在常驻进程中求值。从本地源码安装时，在仓库根目录运行 `cargo install --path . --locked`。

## 接入客户端

### 临时启动

`pwshd run <program> [args...]` 原样转发参数，只调整目标进程及其子进程的环境。通过 `PATH` 查找 PowerShell 的工具可以直接试用。固定使用原版 `pwsh.exe` 绝对路径的工具会绕过代理。

```powershell
pwshd run codex
pwshd run agy
pwshd run agy --continue
```

### 持久接入

**每个 Agent 只需安装一次，多个客户端可以共用同一个入口。** 用 `pwshd --help` 查看支持安装的 Agent。把 `pwshd.exe` 放在固定、可写且支持硬链接的目录（例如 NTFS 分区），再运行 `pwshd install <agent>`。

| 接入方式 | 示例 |
| --- | --- |
| 环境变量 | `pwshd install codex` 设置用户级 `CODEX_POWERSHELL_PATH`。重新打开终端和客户端后生效。 |
| 可执行文件路径 | `pwshd install agy` 输出 `shims\pwshd-agy.exe` 的完整路径。客户端里**只填路径**，无需引号或参数，ACP 参数由客户端传入。 |

以 [T3 Code](https://github.com/pingdotgg/t3code/blob/43dc7ddc9/docs/user/providers-antigravity.md) 为例，填入 **Settings → Providers → Antigravity → Binary path** 后，本机 CLI 会优先于托管版本。安装命令不会改动 T3 设置。

如果 `PATH` 中没有 [`agy.exe`](https://antigravity.google/docs/cli/reference/)，可用 `pwshd install agy 'D:\Tools\agy\agy.exe'` 指定。代理会记住 CLI 和 PowerShell 的绝对路径。

- **升级**时，先关闭客户端、停止旧服务，原地更新 pwshd 后重新运行 `pwshd install <agent>` 刷新硬链接。
- **卸载**时，先还原手动填写的路径，再运行 `pwshd uninstall <agent>`。只恢复或移除该 Agent 的配置，保留其他 Agent 和共用的 PowerShell 代理。

### 验证复用

让 Agent 在同一对话里先后执行两次 `Get-Variable -Name PID -ValueOnly`。保持会话打开，在另一个终端运行 `pwshd stats`，查看 `Shim`（通过代理执行的命令数）和 `Reuse`（复用次数）是否增加。直接运行 `pwshd -Command` 不会增加 `Shim`。

## 工作原理

```mermaid
flowchart LR
    C[命令行工具] --> S[pwsh.exe 代理]
    S -->|支持复用| P[pwshd 进程池]
    P --> W[PowerShell 7 常驻进程]
    S -->|回退| N[新建 PowerShell 进程]
```

代理与进程池通过本地命名管道双向校验身份。每条命令使用调用方的工作目录和环境变量，默认新建 PowerShell 运行空间（Runspace），执行期间实时返回输出。

- **复用**适用于 `-Command` 和 `-c`。交互启动、`-File`、`-EncodedCommand` 会调用原生 PowerShell。检测到命令需要读取输入或启动后台任务时也会回退。
- **每个实例**最多有 4 个常驻进程和 32 个排队请求。多余的普通进程空闲 60 秒后回收，最后一个保留 5 分钟。服务空闲 15 分钟后退出。
- **Antigravity** 由启动器管理进程池，按对话隔离，随 CLI 退出。沙箱内使用原生 PowerShell，暂不复用。

> [!IMPORTANT]
> 已加载的程序集和 .NET 静态状态可能跨命令保留。请勿让互不信任的脚本共用同一个进程池。

## 管理实例

安装本身不会启动常驻进程。普通终端与沙箱可能各有独立实例。

| 命令 | 用途 |
| --- | --- |
| `pwshd doctor` | 检查 PowerShell、CLI 路径、硬链接和配置。 |
| `pwshd status` / `pwshd stats` | 查看可见实例。`stats` 还显示复用和回退次数。 |
| `--current` / `--pid <PID>` | 两种查询均可按当前环境或表中的服务 PID 筛选。 |
| `pwshd start` / `pwshd restart` / `pwshd stop` | 预热、重启或停止当前服务。 |
| `pwshd stop --all` | 停止有权控制的空闲服务，保留运行中的 CLI 会话。 |

<details>
<summary>环境变量</summary>

| 变量 | 作用 |
| --- | --- |
| `PWSHD_REAL_PWSH` | 指定原版 PowerShell 7 可执行文件的绝对路径。 |
| `PWSHD_SESSION` | 用命名会话保留变量和函数，每个实例最多 3 个。 |
| `PWSHD_NO_PROFILE` | 常驻执行时跳过 Profile。 |
| `PWSHD_BYPASS` | 直接调用原生 PowerShell。 |
| `PWSHD_DEBUG` | 将回退原因写入标准错误。 |

后三项只要存在就会生效，设为 `0` 也一样。要关闭某一项，请移除对应变量，例如 `Remove-Item Env:PWSHD_DEBUG`。

</details>

<details>
<summary>构建与测试</summary>

```powershell
cargo build --release --locked
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

接入新 CLI 时，实现 [`Agent` trait](src/agents.rs)，在 `AGENTS` 中注册，并补充 `Context` 标签。可参考[已有实现](src/agents/)。

</details>

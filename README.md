# pwshd

**让 Windows 上的 Codex 和其他命令行工具复用 PowerShell 7 进程。**

一次 `git status` 可能很快，但每次都为它启动 `pwsh.exe`、加载 .NET 和初始化 PowerShell，等待时间就会累积。pwshd 用 Rust 实现一个轻量代理，把适合复用的命令交给常驻的 PowerShell 进程执行。每条命令仍会实际运行，结果不会被缓存。

适合频繁执行短命令的场景。第一次调用需要启动服务和 PowerShell，后续调用才能节省这部分时间。接入 Codex 无需修改客户端、提示词或全局 PATH。

[快速开始](#快速开始) · [工作原理](#工作原理) · [接入 Codex](#接入-codex) · [多实例管理](#多实例管理) · [会话与配置](#会话与配置) · [诊断与回退](#诊断与回退)

## 快速开始

需要 Windows 和 PowerShell 7。以下命令使用 PowerShell 语法。从源码构建还需要 Rust stable 和 Windows 编译工具链。

可以从 Git 安装到 Cargo 的 bin 目录。在已将该目录加入 PATH 的终端中运行以下命令。

```powershell
cargo install --git https://github.com/un4gt/pwshd.git --locked
pwshd --version
$pwshd = (Get-Command pwshd.exe).Source
```

本文的多实例查询需要 **v0.2.0 及以上版本**。要试用本地源码中的版本，可改在仓库根目录构建。

```powershell
cargo build --release --locked
$pwshd = (Resolve-Path .\target\release\pwshd.exe).Path
```

用同一终端连续执行两条命令，查看当前环境的复用次数。

```powershell
& $pwshd -NoProfile -Command '$PID'
& $pwshd -NoProfile -Command '$PID'
& $pwshd stats --current
```

在刚启动、没有其他任务的服务上，两行 PID 应该相同，`stats` 应包含 `Commands 2` 和 `Reuse 1`。这里用单引号把 `$PID` 原样交给 Worker 求值。换成双引号会提前得到当前终端的 PID，无法判断是否复用成功。

想直接试用 Codex，可以接着运行 `& $pwshd run codex`。退出 Codex 后，临时配置随进程一同失效。

## 工作原理

pwshd 只需分发一个 EXE。执行 `run` 或 `install codex` 时，程序在同目录下创建指向自己的硬链接 `shims\pwsh.exe` 和 `shims\powershell.exe`。Codex 通过 `CODEX_POWERSHELL_PATH` 找到代理。直接运行 `pwshd -Command` 也会进入同一条执行路径。

下图展示同一环境中连续执行普通短命令的过程。每次调用都会启动一个轻量代理，后台服务和真实的 PowerShell 进程可以继续使用。

```mermaid
sequenceDiagram
    participant C as Codex
    participant P as pwsh.exe 代理
    participant D as pwshd 服务
    participant W as PowerShell 7 Worker

    loop 每次调用
        C->>P: 启动代理并传入 -Command
        opt 当前环境尚无服务
            P->>D: 启动后台服务
            D->>W: 启动真实的 pwsh.exe
        end
        P->>D: 连接本地命名管道
        D-->>P: 双方完成身份与权限校验
        P->>D: 发送命令、工作目录和环境变量
        D->>W: 分配空闲 Worker
        W->>W: 新建 Runspace 并执行命令
        W-->>D: 标准输出、标准错误和完成信号
        D-->>P: 流式转发输出，最后返回退出码
        P-->>C: 转发输出并以相应退出码结束
    end
```

- 每个服务启动时创建 **1 个 Worker**，并发时最多扩展到 4 个。每个 Worker 一次运行一条命令，最多另有 32 个请求排队。
- 普通调用**每次新建 Runspace**，用它保存本次命令的变量和函数，执行结束后释放。Worker 还会按调用方刷新进程环境变量和工作目录。
- Worker 用独立管道传递命令和完成信号，**标准输出和标准错误可在执行期间持续返回**。显式 `exit 42` 会结束当前 Worker 并返回 42，服务会为后续请求分配其他 Worker 或启动新的 Worker。
- 服务检测到执行中的客户端断开后，会丢弃对应 Worker。命令一旦交付，代理**不会因连接中断而自动重试**，以免写文件等操作重复发生。

> [!IMPORTANT]
> Runspace 可以隔离普通 PowerShell 变量，但已加载的程序集和 .NET 静态状态可能留在进程中。请勿让互不信任的脚本共享同一个服务。

### 空闲时如何释放内存

| 空闲时间 | 服务行为 |
| --- | --- |
| 60 秒 | 回收空闲满 60 秒的多余普通 Worker，优先保留最近使用的一个 |
| 5 分钟 | 回收最后一个空闲普通 Worker。服务保留统计，下次执行时按需创建 Worker |
| 15 分钟 | 整个服务没有执行中或排队的命令时自动退出，清空统计和命名会话 |

命名会话的 Worker 不参与前两轮回收。查看统计不会延长服务的生命周期。需要再次预热时运行 `& $pwshd start`。

## 接入 Codex

代理所在目录需要可写，文件系统需要支持硬链接，例如 NTFS。两种方式都保留官方 PowerShell 和用户 Profile，区别在于谁能看到代理路径。

### 临时启动

```powershell
& $pwshd run codex
& $pwshd run codex resume
```

任选一条即可。启动器只在目标进程及其子进程中设置环境变量，并把 `codex` 后面的参数传给 Codex。当前终端和用户注册表保持原样，已创建的代理文件可以继续复用。

### 持久安装

通过 Cargo 安装后，可直接运行 `pwshd install codex`。如果从 `target\release` 运行，建议先复制到固定的、只有你能写入的本地目录，防止 `cargo clean` 删除代理。

```powershell
$dir = Join-Path $HOME 'Tools\pwshd'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
Copy-Item -LiteralPath $pwshd -Destination $dir
$pwshd = Join-Path $dir 'pwshd.exe'
& $pwshd install codex
```

安装会将用户级 `CODEX_POWERSHELL_PATH` 指向代理，并在 `HKCU\Software\pwshd\Codex` 备份原值、原值类型和真实 PowerShell 路径。重新打开终端后，直接运行 `codex`。

升级时，先在旧版所在环境运行 `pwshd stop`，等待其他旧实例退出。更新 EXE 后，在原安装位置重新运行 `pwshd install codex` 刷新硬链接，再重新打开终端和 Codex。可用 `pwshd doctor` 检查硬链接是否有效。

### 验证 Codex 是否复用

1. 在普通终端执行 `& $pwshd stats`，记下 `Shim` 和 `Reuse`。
2. 让 Codex 在同一会话、相同权限下分两次串行执行 `Get-Variable -Name PID -ValueOnly`。没有其他任务时，两次通常会得到相同的 Worker PID。
3. 回到普通终端再执行 `& $pwshd stats`，查看对应实例的 `Shim` 和 `Reuse` 是否增加。直接运行 `pwshd -Command` 只会增加常驻命令计数和可能的复用次数，不会增加 `Shim`。

硬链接有效只能说明代理路径配置正确。手动调用 `& $env:CODEX_POWERSHELL_PATH` 也会增加 `Shim`，验证时请留意是哪一个实例的计数发生了变化。

### 卸载并恢复配置

```powershell
& $pwshd uninstall codex
```

如果安装前没有设置该变量，卸载会删除它。如果安装后手动改过该变量，卸载会停止并保留备份，避免覆盖你的修改。重新打开终端后生效。程序和硬链接仍可用于临时启动。

### 其他命令行工具

对于通过 PATH 查找 PowerShell 的程序，可以尝试 `& $pwshd run agy`。启动器把代理目录放在目标进程的 PATH 开头。使用固定绝对路径的程序会绕过代理。两个代理文件名都使用 PowerShell 7，依赖 Windows PowerShell 5.1 的程序请直接使用原来的启动方式。

## 多实例管理

普通终端和 Codex 沙箱可以各自启动服务。同一条代理路径下出现多个带 `--pwshd-serve` 的进程是正常现象。**从普通终端运行 `pwshd stats` 就可以查看所有可见实例**，无需先在终端启动自己的服务。

```mermaid
flowchart LR
    T[普通终端代理] -->|认证后执行| A[终端服务]
    C[Codex 沙箱代理] -->|认证后执行| B[沙箱服务]
    A --> WA[普通终端的 Worker 池]
    B --> WB[沙箱的 Worker 池]
    A -.->|只读统计| S[pwshd stats]
    B -.->|只读统计| S
```

每个服务通过本机只读命名管道发布一份快照，服务退出后管道随之消失。查询只汇总同一安装、同一 Windows 登录会话内有权读取的新版实例。硬链接属于同一安装，另行复制的 EXE、旧版本和其他登录会话不会合并。快照不含命令文本、工作目录、环境变量值或命名会话名称。

执行和停止命令都要单独校验双方的可执行文件、登录会话、完整性级别、访问令牌和 Windows Job。符合条件的 Codex 受限会话还会按线程区分。**能查看统计不代表有权执行命令或停止该实例。**

| 命令 | 范围和行为 |
| --- | --- |
| `pwshd status` | 列出所有可见实例、Worker、队列、内存和空闲时间 |
| `pwshd stats` | 在状态表上增加汇总和各实例的执行统计。两种查询都可显式指定 `--all` |
| `pwshd stats --current` | 通过当前环境的命令管道查询。当前环境无服务时，其他环境仍可能有实例运行 |
| `pwshd stats --pid 17616` | 只读指定**服务 PID** 的统计。请换成表中对应行的 PID，命令里输出的 `$PID` 属于 Worker |
| `pwshd start` | 启动当前环境的服务，或给已有服务预热普通 Worker |
| `pwshd stop` | 只停止当前环境的空闲服务 |
| `pwshd stop --all` | 逐个尝试停止可见服务。忙碌、排队或无权控制的实例会保留，部分失败时退出码为 1 |
| `pwshd restart` | 停止再启动当前环境的服务，清空该实例的命名会话和统计 |
| `pwshd doctor` | 检查 PowerShell、Windows Job、代理硬链接、Codex 配置与可见实例 |

`status` 同样支持 `--current` 和 `--pid`。表中的 `Context` 是服务启动时的环境，可能为 `Terminal`、`Codex`、`Restricted` 或 `Codex Sandbox`。上下文名称相同的实例也可能属于不同会话。

### 如何读懂统计

| 指标 | 含义 |
| --- | --- |
| `Instances` / `Workers` / `Active` / `Queue` | 本次查到的服务数、Worker 数、正在执行和等待的请求数。容量按实例累加 |
| `Sessions` / `Idle` | 命名会话数和服务的空闲时间，执行或排队时显示 `busy` |
| `Memory` / `MiB` | 服务及其 Worker 的工作集之和，共享内存页可能重复计算，无法读取时显示 `-` |
| `Commands` / `Reuse` | 已分配 Worker 的命令数和其中复用过往命令所用 Worker 的次数。汇总复用率为总复用次数除以总命令数 |
| `Shim` / `Worker starts` | 通过代理进入常驻执行的命令数，以及 Worker 启动次数，包含预热 |
| `Fallback` | 服务已知的原生执行回退次数，下面按原因列出汇总 |
| `Mean` | 已完成命令从分配 Worker 到执行结束的平均毫秒数。汇总按完成数加权，不含代理启动、连接和排队时间 |

## 会话与配置

默认只复用进程。如果确实需要在多次调用之间保留变量或函数，可以给会话命名。

```powershell
$env:PWSHD_SESSION = 'demo'
try {
    & $pwshd -NoProfile -Command '$answer = 6 * 7'
    & $pwshd -NoProfile -Command '$answer'  # 输出 42
} finally {
    Remove-Item Env:PWSHD_SESSION
}
```

同名会话会固定使用一个 Worker 和 Runspace，工作目录和环境变量仍以每次调用为准。最多可保留 3 个命名会话，至少留出 1 个位置给普通请求。移除变量后，后续调用恢复默认行为。已有会话会保留到 Worker 或服务退出。

| 环境变量 | 作用 |
| --- | --- |
| `PWSHD_REAL_PWSH` | 指定真实 PowerShell 7 的绝对路径，不能指向代理 |
| `PWSHD_SESSION` | 选择命名会话，同一会话内需保持 Profile 加载方式一致 |
| `PWSHD_NO_PROFILE` | 常驻执行时跳过 Profile，适合不依赖 Profile 初始化的命令 |
| `PWSHD_BYPASS` | 跳过常驻执行，直接调用原生 PowerShell |
| `PWSHD_DEBUG` | 回退到原生 PowerShell 时，将原因写入 stderr |

后三项只要存在就会生效，设置为 `0` 仍然有效。以调试开关为例，使用 `$env:PWSHD_DEBUG = '1'` 开启，使用 `Remove-Item Env:PWSHD_DEBUG` 关闭。

## 诊断与回退

**配置正确但没有实例怎么办？** `install codex` 只配置代理。首条受支持的命令才会拉起服务。用 `pwshd doctor` 检查当前进程和用户级路径是否一致，再按[验证步骤](#验证-codex-是否复用)执行两次命令。若仍无记录，可在启动 Codex 前设置 `$env:PWSHD_DEBUG = '1'`，查看代理回退的具体原因。

**哪些命令会回退？** 主要加速 `-Command` / `-c`，支持 `-NoLogo`、`-NoProfile`、`-NonInteractive`。交互启动、`-File`、`-EncodedCommand`、`-Command -`、无法识别的参数以及识别出的读输入或后台任务会直接调用真实 PowerShell。需要交互、延迟输入或完全独立进程的命令可主动设置 `PWSHD_BYPASS`。

**连接失败或队列已满怎么办？** 普通请求会回退到原生 PowerShell。已经选择常驻执行的命名会话请求会报错，避免悄悄丢失会话状态。服务能记录主动绕过、需要输入、后台任务、不支持的参数、环境编码失败和队列已满等原因。没有运行中的服务或连接失败时，回退可能只出现在调试输出中。

**复用后为什么仍有延迟？** 默认模式下，每个新的 Runspace 都会加载 Profile，除非使用 `-NoProfile` 或设置 `PWSHD_NO_PROFILE`。实际节省的时间取决于本机的冷启动开销和命令内容，无法单凭 `Mean` 推算。

## 开发与测试

```powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

集成测试使用独立的可执行文件和临时服务，覆盖[进程复用与错误恢复](tests/resident.rs)以及[多实例查询、只读统计与忙碌保护](tests/instances.rs)。

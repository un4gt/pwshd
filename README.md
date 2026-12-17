# pwshd

**让 Windows 上的 Codex 和其他命令行工具复用 PowerShell 7 进程。**

一次 `git status` 可能很快，但每次都为它启动 `pwsh.exe`、加载 .NET 和初始化 PowerShell，等待时间就会累积。pwshd 用 Rust 实现一个轻量代理，把适合复用的命令交给常驻的 PowerShell 进程执行。每条命令仍会实际运行，结果不会被缓存。

适合频繁执行短命令的场景。第一次调用需要启动服务和 PowerShell，后续调用才能节省这部分时间。接入 Codex 无需修改客户端、提示词或全局 PATH。

[快速开始](#快速开始) · [工作原理](#工作原理) · [接入-codex](#接入-codex) · [会话与配置](#会话与配置) · [诊断与回退](#诊断与回退)

## 快速开始

需要 Windows 和 PowerShell 7。以下命令使用 PowerShell 语法。从源码构建还需要 Rust stable 和 Windows 编译工具链。

在仓库根目录运行以下命令。已有独立的 `pwshd.exe` 时，直接把 `$pwshd` 设为它的完整路径即可。

```powershell
cargo build --release --locked
$pwshd = (Resolve-Path .\target\release\pwshd.exe).Path

& $pwshd -NoProfile -Command '$PID'
& $pwshd -NoProfile -Command '$PID'
& $pwshd stats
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

- 服务启动时创建 **1 个 Worker**，并发时最多扩展到 4 个。每个 Worker 一次运行一条命令，最多另有 32 个请求排队。服务空闲 15 分钟后自动退出。
- 普通调用**每次新建 Runspace**，用它保存本次命令的变量和函数，执行结束后释放。Worker 还会按调用方刷新进程环境变量和工作目录。
- Worker 用独立管道传递命令和完成信号，**标准输出和标准错误可在执行期间持续返回**。显式 `exit 42` 会结束当前 Worker 并返回 42，服务会为后续请求分配其他 Worker 或启动新的 Worker。
- 服务检测到执行中的客户端断开后，会丢弃对应 Worker。命令一旦交付，代理**不会因连接中断而自动重试**，以免写文件等操作重复发生。

> [!IMPORTANT]
> Runspace 可以隔离普通 PowerShell 变量，但已加载的程序集和 .NET 静态状态可能留在进程中。请勿让互不信任的脚本共享同一个服务。

## 接入 Codex

代理所在目录需要可写，文件系统需要支持硬链接，例如 NTFS。两种方式都保留官方 PowerShell 和用户 Profile，区别在于谁能看到代理路径。

### 临时启动

```powershell
& $pwshd run codex
& $pwshd run codex resume
```

任选一条即可。启动器只在目标进程及其子进程中设置环境变量，并把 `codex` 后面的参数传给 Codex。当前终端和用户注册表保持原样，已创建的代理文件可以继续复用。

### 持久安装

先把构建好的 EXE 复制到固定的、只有你能写入的本地目录，防止 `cargo clean` 删除代理。以下示例沿用快速开始中的 `$pwshd`。

```powershell
$dir = Join-Path $HOME 'Tools\pwshd'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
Copy-Item -LiteralPath $pwshd -Destination $dir
$pwshd = Join-Path $dir 'pwshd.exe'
& $pwshd install codex
```

安装会将用户级 `CODEX_POWERSHELL_PATH` 指向代理，并在 `HKCU\Software\pwshd\Codex` 备份原值、原值类型和真实 PowerShell 路径。重新打开终端后，直接运行 `codex`。

要验证 **Codex 内部**是否复用，可以让它在同一会话、相同权限下分两次串行执行 `Get-Variable -Name PID -ValueOnly`。并行执行时，服务可能分配不同的 Worker。

### 卸载并恢复配置

```powershell
$pwshd = Join-Path $HOME 'Tools\pwshd\pwshd.exe'
& $pwshd uninstall codex
```

如果安装前没有设置该变量，卸载会删除它。如果安装后手动改过该变量，卸载会停止并保留备份，避免覆盖你的修改。重新打开终端后生效。程序和硬链接仍可用于临时启动。

### 其他命令行工具

对于通过 PATH 查找 PowerShell 的程序，可以尝试 `& $pwshd run agy`。启动器把代理目录放在目标进程的 PATH 开头。使用固定绝对路径的程序会绕过代理。两个代理文件名都使用 PowerShell 7，依赖 Windows PowerShell 5.1 的程序请直接使用原来的启动方式。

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
| `PWSHD_DEBUG` | 连接失败并回退时，将诊断信息写入 stderr |

后三项只要存在就会生效，设置为 `0` 仍然有效。以调试开关为例，使用 `$env:PWSHD_DEBUG = '1'` 开启，使用 `Remove-Item Env:PWSHD_DEBUG` 关闭。

## 诊断与回退

| 命令 | 用途 |
| --- | --- |
| `& $pwshd doctor` | 检查真实 PowerShell、硬链接、Codex 路径和当前进程及用户级配置 |
| `& $pwshd start` | 提前启动当前环境的服务 |
| `& $pwshd status` | 查看服务 PID、Worker 数、执行中和排队的请求数 |
| `& $pwshd stats` | 查看命令数、复用数、Worker 启动数、已知回退数和平均处理时间 |
| `& $pwshd stop` | 停止当前服务，有命令执行或排队时会拒绝停止 |
| `& $pwshd restart` | 停止再启动服务，清空会话和统计 |

**为什么普通终端里看不到 Codex 的服务？** 命名管道只接受本地连接。代理与服务会校验可执行文件、登录会话、访问令牌、完整性级别和 Windows Job 条件。符合条件的 Codex 受限会话还会按线程区分。不同权限环境中的服务和统计彼此独立。

**哪些命令会回退？** 主要加速 `-Command` / `-c`，支持 `-NoLogo`、`-NoProfile`、`-NonInteractive`。交互启动、`-File`、`-EncodedCommand`、`-Command -`、无法识别的参数以及识别出的读输入或后台任务会直接调用真实 PowerShell。需要交互、延迟输入或完全独立进程的命令可主动设置 `PWSHD_BYPASS`。

**连接失败或队列已满怎么办？** 普通请求会回退到原生 PowerShell。已经选择常驻执行的命名会话请求会报错，避免悄悄丢失会话状态。服务只能统计它收到的回退通知和自己发起的回退。

**复用后为什么仍有延迟？** 默认模式下，每个新的 Runspace 都会加载 Profile，除非使用 `-NoProfile` 或设置 `PWSHD_NO_PROFILE`。`stats` 中的 `Mean` 从分配 Worker 后开始计时，不包含代理启动、连接和排队时间。

## 开发与测试

```powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

[集成测试](tests/resident.rs) 使用独立的可执行文件和临时服务，覆盖首次重定向输出、PID 复用、变量隔离、错误状态和 Worker 退出后的恢复。

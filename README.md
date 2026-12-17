# pwshd

**English** · [简体中文](README.zh-CN.md)

**Reuse PowerShell 7 processes on Windows.** When a CLI runs short commands like `git status` repeatedly, pwshd keeps PowerShell warm between calls. Every command still runs.

## Quick start

Run this in PowerShell 7 with stable Rust, the Windows build tools and Cargo's `bin` directory on `PATH`.

```powershell
cargo install --git https://github.com/un4gt/pwshd.git --locked
pwshd -NoProfile -Command '$PID'
pwshd -NoProfile -Command '$PID'
pwshd stats --current
```

On a fresh, idle instance, expect the same PID twice, `Commands 2` and `Reuse 1`. Single quotes let the worker evaluate `$PID`. For a local checkout, install with `cargo install --path . --locked`.

## Connect a client

### Launch from a terminal

`pwshd run <program> [args...]` forwards arguments and changes only the child process environment. Tools that find PowerShell on `PATH` pick up the shim. A fixed path to the real `pwsh.exe` bypasses it.

```powershell
pwshd run codex
pwshd run agy
pwshd run agy --continue
```

### Persistent setup

**Install once per agent.** Multiple clients can use the same launcher. Check `pwshd --help` for supported agents, then run `pwshd install <agent>`. Keep `pwshd.exe` in a stable, writable directory on a file system that supports hard links, such as NTFS.

| Integration | Example |
| --- | --- |
| Environment variable | `pwshd install codex` sets the user-level `CODEX_POWERSHELL_PATH`. Reopen the terminal and client. |
| Executable path | `pwshd install agy` prints the full path to `shims\pwshd-agy.exe`. Paste **only the path** in the client, without quotes. The client supplies the ACP arguments. |

In [T3 Code](https://github.com/pingdotgg/t3code/blob/43dc7ddc9/docs/user/providers-antigravity.md), for example, set **Settings → Providers → Antigravity → Binary path** to use your local CLI in place of the managed version. The installer leaves T3 settings untouched.

If [`agy.exe`](https://antigravity.google/docs/cli/reference/) is missing from `PATH`, use `pwshd install agy 'D:\Tools\agy\agy.exe'`. The launcher remembers the absolute paths to the CLI and PowerShell.

- To **upgrade**, close clients, stop old daemons, update pwshd in place and rerun `pwshd install <agent>` to refresh the links.
- To **uninstall**, undo any manual path setting, then run `pwshd uninstall <agent>`. This restores or removes only that agent's configuration and keeps the shared shims.

### Verify reuse

Ask the agent to run `Get-Variable -Name PID -ValueOnly` twice, one call at a time, in the same conversation. With the session open, run `pwshd stats` in another terminal. Look for increases in `Shim` (commands through the shim) and `Reuse` (commands on a previously used worker). Direct `pwshd -Command` calls leave `Shim` unchanged.

## How it works

```mermaid
flowchart LR
    C[CLI] --> S[pwsh.exe shim]
    S -->|Supported command| P[pwshd pool]
    P --> W[PowerShell 7 worker]
    S -->|Fallback| N[New PowerShell process]
```

The shim and pool verify each other's identity over a local named pipe. By default, each command runs in a fresh PowerShell runspace with the caller's directory and environment. Output streams back as the command runs.

- **Reuse** applies to `-Command` and `-c`. Interactive shells, `-File` and `-EncodedCommand` use native PowerShell. The shim also falls back when it detects input reads or background jobs.
- **Each instance** supports up to 4 workers and 32 queued requests. Extra idle workers retire after 60 seconds, the last ordinary worker after 5 minutes. The daemon exits after 15 idle minutes.
- **Antigravity** keeps its pool in the launcher until the CLI exits. Workers are separate per conversation. Sandboxed commands use native PowerShell without reuse.

> [!IMPORTANT]
> Loaded assemblies and static .NET state can persist between commands. Only share a pool among scripts you trust.

## Manage instances

Installation alone starts no workers. Terminals and sandboxes can have separate instances.

| Command | Purpose |
| --- | --- |
| `pwshd doctor` | Check PowerShell, CLI paths, hard links and configuration. |
| `pwshd status` / `pwshd stats` | List visible instances. `stats` adds reuse and fallback counts. |
| `--current` / `--pid <PID>` | Filter either query by environment or by service PID from the table. |
| `pwshd start` / `pwshd restart` / `pwshd stop` | Prewarm, restart or stop the current daemon. |
| `pwshd stop --all` | Stop accessible idle daemons. Active CLI sessions stay open. |

<details>
<summary>Environment variables</summary>

| Variable | Effect |
| --- | --- |
| `PWSHD_REAL_PWSH` | Absolute path to the real PowerShell 7 executable. |
| `PWSHD_SESSION` | Keep variables and functions in a named runspace. Up to 3 per instance. |
| `PWSHD_NO_PROFILE` | Skip profile loading in workers. |
| `PWSHD_BYPASS` | Run native PowerShell directly. |
| `PWSHD_DEBUG` | Print fallback reasons to stderr. |

The last three switches are enabled whenever set, even to `0`. To disable one, remove it with a command like `Remove-Item Env:PWSHD_DEBUG`.

</details>

<details>
<summary>Build and test</summary>

```powershell
cargo build --release --locked
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

To add a CLI, implement the [`Agent` trait](src/agents.rs), register it in `AGENTS` and add a `Context` label. See the [existing integrations](src/agents/).

</details>

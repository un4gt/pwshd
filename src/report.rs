use std::collections::BTreeMap;
use std::fmt::Write;
use std::time::Duration;

use crate::daemon::{QUEUE, WORKERS};
use crate::registry::Snapshot;

fn memory(bytes: Option<u64>) -> String {
    match bytes {
        Some(bytes) => format!("{:.1}", bytes as f64 / 1048576.0),
        None => "-".into(),
    }
}

fn idle(row: &Snapshot) -> String {
    match row.idle_secs {
        _ if row.active > 0 || row.waiting > 0 => "busy".into(),
        seconds if seconds < 60 => format!("{seconds}s"),
        seconds => format!("{}m", seconds / 60),
    }
}

fn mean_ms(elapsed: Duration, commands: u64, active: usize) -> f64 {
    let completed = commands.saturating_sub(active as u64);
    elapsed.as_secs_f64() * 1000.0 / completed.max(1) as f64
}

pub fn render(rows: &[Snapshot], stats: bool) -> String {
    if rows.is_empty() {
        return "未发现可见的 pwshd 实例。首次执行支持的命令时会自动启动。\n".into();
    }
    let mut out = String::new();
    let workers: usize = rows.iter().map(|s| s.workers).sum();
    let active: usize = rows.iter().map(|s| s.active).sum();
    let waiting: usize = rows.iter().map(|s| s.waiting).sum();
    let bytes = rows.iter().map(|s| s.memory_bytes).sum();
    let count = rows.len();
    if let [row] = rows {
        writeln!(out, "pwshd PID {}", row.pid).unwrap();
    }
    writeln!(
        out,
        "Instances {count}  Workers {workers}/{}  Active {active}  Queue {waiting}/{}  Memory {} MiB",
        count * WORKERS,
        count * QUEUE,
        memory(bytes)
    )
    .unwrap();

    if stats {
        let commands: u64 = rows.iter().map(|s| s.commands).sum();
        let shim_calls: u64 = rows.iter().map(|s| s.shim_calls).sum();
        let reuse: u64 = rows.iter().map(|s| s.reuse).sum();
        let starts: u64 = rows.iter().map(|s| s.starts).sum();
        let elapsed: Duration = rows.iter().map(|s| s.elapsed).sum();
        let mean = mean_ms(elapsed, commands, active);
        let rate = 100.0 * reuse as f64 / commands.max(1) as f64;
        let mut reasons = BTreeMap::new();
        for row in rows {
            for (reason, value) in &row.fallbacks {
                *reasons.entry(reason).or_insert(0_u64) += value;
            }
        }
        let fallback: u64 = reasons.values().sum();
        writeln!(
            out,
            "Commands {commands}  Reuse {reuse} ({rate:.1}%)  Shim {shim_calls}  Worker starts {starts}  Fallback {fallback}  Mean {mean:.2} ms"
        )
        .unwrap();
        for (reason, count) in reasons {
            writeln!(out, "  {count} × {}", reason.label()).unwrap();
        }
    }

    out.push_str("\nPID      Context        Workers  Active  Queue  Sessions     MiB    Idle");
    if stats {
        out.push_str("   Commands   Reuse    Shim   Fallback   Mean(ms)");
    }
    out.push('\n');
    for row in rows {
        write!(
            out,
            "{:<9}{:<16}{:>4}/{WORKERS}  {:>6}  {:>5}  {:>8}  {:>6}  {:>6}",
            row.pid,
            row.context.label(),
            row.workers,
            row.active,
            row.waiting,
            row.sessions,
            memory(row.memory_bytes),
            idle(row)
        )
        .unwrap();
        if stats {
            write!(
                out,
                "  {:>9}  {:>6}  {:>6}  {:>9}  {:>9.2}",
                row.commands,
                row.reuse,
                row.shim_calls,
                row.fallbacks.values().sum::<u64>(),
                mean_ms(row.elapsed, row.commands, row.active)
            )
            .unwrap();
        }
        out.push('\n');
    }
    out
}

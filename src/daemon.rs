use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};

use crate::agents::{self, Agent, Context};
use crate::ipc::{self, FallbackReason, Invocation, Request};
use crate::registry::{self, Snapshot};
use crate::report;
use crate::security::Peer;
use crate::worker::Worker;

pub const WORKERS: usize = 4;
pub const QUEUE: usize = 32;
const EXTRA_IDLE: Duration = Duration::from_secs(60);
const LAST_IDLE: Duration = Duration::from_secs(5 * 60);
const IDLE: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
struct Slot {
    worker: Option<Worker>,
    // The worker itself moves to the request thread during execution.
    pid: Option<u32>,
    idle_since: Option<Instant>,
    conversation: Option<String>,
    session: Option<String>,
    profile: bool,
    busy: bool,
    used: bool,
}

struct State {
    slots: [Slot; WORKERS],
    waiting: usize,
    commands: u64,
    shim_calls: u64,
    reuse: u64,
    starts: u64,
    fallbacks: BTreeMap<FallbackReason, u64>,
    elapsed: Duration,
    last_used: Instant,
    stopping: bool,
}

impl State {
    fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| Slot::default()),
            waiting: 0,
            commands: 0,
            shim_calls: 0,
            reuse: 0,
            starts: 0,
            fallbacks: BTreeMap::new(),
            elapsed: Duration::ZERO,
            last_used: Instant::now(),
            stopping: false,
        }
    }

    fn active(&self) -> usize {
        self.slots.iter().filter(|slot| slot.busy).count()
    }

    fn find_slot(
        &self,
        session: Option<&str>,
        conversation: Option<&str>,
    ) -> Result<Option<usize>> {
        if session.is_some() {
            if let Some(index) = self.slots.iter().position(|slot| {
                slot.session.as_deref() == session && slot.conversation.as_deref() == conversation
            }) {
                return Ok((!self.slots[index].busy).then_some(index));
            }
            // Always leave one slot available for ordinary stateless commands.
            let pinned = self
                .slots
                .iter()
                .filter(|slot| slot.session.is_some())
                .count();
            ensure!(pinned < WORKERS - 1, "持久会话已达上限，请先重启服务");
        }
        Ok(self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| !slot.busy && slot.session.is_none())
            .min_by_key(|(_, slot)| match &slot.worker {
                Some(_) if slot.conversation.as_deref() == conversation => 0,
                None => 1,
                Some(_) => 2,
            })
            .map(|(index, _)| index))
    }

    fn prewarm(&mut self, real: &Path) -> Result<()> {
        ensure!(!self.stopping, "服务正在停止");
        if let Some(index) = self.find_slot(None, None)? {
            let slot = &mut self.slots[index];
            if !slot.worker.as_mut().is_some_and(Worker::alive) {
                let worker = Worker::spawn(real)?;
                *slot = Slot {
                    pid: Some(worker.pid()),
                    worker: Some(worker),
                    ..Slot::default()
                };
                self.starts += 1;
            }
            slot.idle_since = Some(Instant::now());
        }
        self.last_used = Instant::now();
        Ok(())
    }

    fn reap(&mut self, now: Instant) {
        for slot in &mut self.slots {
            if slot.worker.as_mut().is_some_and(|worker| !worker.alive()) {
                *slot = Slot::default();
            }
        }

        // Preserve the most recently used ordinary worker for longer. Named
        // sessions keep their runspace until exit or the daemon idle timeout.
        let newest = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.session.is_none() && !slot.busy && slot.worker.is_some())
            .max_by_key(|(_, slot)| slot.idle_since)
            .map(|(index, _)| index);
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if slot.busy || slot.session.is_some() {
                continue;
            }
            let limit = if Some(index) == newest {
                LAST_IDLE
            } else {
                EXTRA_IDLE
            };
            if slot
                .idle_since
                .is_some_and(|time| now.duration_since(time) >= limit)
            {
                *slot = Slot::default();
            }
        }
    }
}

struct Host {
    agent_pid: u32,
    conversation_var: &'static str,
}

struct Server {
    key: u64,
    context: Context,
    real: PathBuf,
    host: Option<Host>,
    state: Mutex<State>,
    ready: Condvar,
}

impl Server {
    fn snapshot(&self) -> Snapshot {
        let state = self.state.lock().unwrap();
        let pids = state.slots.iter().filter_map(|slot| slot.pid);
        let memory_bytes = std::iter::once(process::id())
            .chain(pids)
            .map(registry::working_set)
            .sum();
        Snapshot {
            pid: process::id(),
            key: self.key,
            context: self.context,
            workers: state
                .slots
                .iter()
                .filter(|slot| slot.busy || slot.worker.is_some())
                .count(),
            active: state.active(),
            waiting: state.waiting,
            sessions: state
                .slots
                .iter()
                .filter(|slot| slot.session.is_some())
                .count(),
            idle_secs: state.last_used.elapsed().as_secs(),
            memory_bytes,
            commands: state.commands,
            shim_calls: state.shim_calls,
            reuse: state.reuse,
            starts: state.starts,
            elapsed: state.elapsed,
            fallbacks: state.fallbacks.clone(),
        }
    }

    fn execute(&self, request: Invocation, client: &mut File) -> Result<Option<i32>> {
        let conversation = if let Some(host) = &self.host {
            let id = request
                .environment
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(host.conversation_var))
                .map(|(_, value)| value.as_str())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow::anyhow!("缺少代理会话标识"))?;
            Some(id)
        } else {
            None
        };
        let mut state = self.state.lock().unwrap();
        let index = loop {
            ensure!(!state.stopping, "服务正在停止");
            if let Some(index) = state.find_slot(request.session.as_deref(), conversation)? {
                break index;
            }
            if state.waiting == QUEUE {
                ensure!(request.session.is_none(), "等待队列已满");
                *state
                    .fallbacks
                    .entry(FallbackReason::QueueFull)
                    .or_default() += 1;
                return Ok(None);
            }
            state.waiting += 1;
            (state, _) = self
                .ready
                .wait_timeout(state, Duration::from_millis(200))
                .unwrap();
            state.waiting -= 1;
            ipc::available(client)?;
        };
        let slot = &mut state.slots[index];
        if slot.conversation.as_deref() != conversation {
            // Process-wide .NET state can survive a runspace reset.
            *slot = Slot {
                conversation: conversation.map(str::to_owned),
                ..Slot::default()
            };
        }
        if slot.session.is_some() {
            ensure!(
                slot.profile == request.profile,
                "同一个持久会话不能切换 Profile 加载方式"
            );
        }
        slot.busy = true;
        slot.profile = request.profile;
        slot.session.clone_from(&request.session);
        let mut worker = slot.worker.take();
        if worker.as_mut().is_some_and(|worker| !worker.alive()) {
            worker = None;
        }
        if worker.is_none() {
            slot.pid = None;
            state.starts += 1;
        } else if slot.used {
            state.reuse += 1;
        }
        state.commands += 1;
        state.shim_calls += u64::from(request.shim);
        drop(state);

        // Never retry an invocation after it may have reached a worker.
        let start = Instant::now();
        let result = (|| {
            if worker.is_none() {
                let spawned = Worker::spawn(&self.real)?;
                self.state.lock().unwrap().slots[index].pid = Some(spawned.pid());
                worker = Some(spawned);
            }
            worker.as_mut().unwrap().execute(&request, client)
        })();

        let mut state = self.state.lock().unwrap();
        state.elapsed += start.elapsed();
        let slot = &mut state.slots[index];
        slot.busy = false;
        if result.is_ok() && worker.as_mut().is_some_and(Worker::alive) {
            slot.worker = worker;
            slot.used = true;
            slot.idle_since = Some(Instant::now());
        } else {
            *slot = Slot::default();
        }
        state.last_used = Instant::now();
        self.ready.notify_all();
        result.map(Some)
    }

    fn handle(&self, client: &mut File) -> Result<()> {
        let request = ipc::receive(client)?;
        match request {
            Request::Execute(invocation) => {
                let code = self.execute(invocation, client)?;
                return Ok(ipc::finish(client, code)?);
            }
            Request::Start | Request::Status | Request::Stats => {
                if matches!(request, Request::Start) {
                    self.state.lock().unwrap().prewarm(&self.real)?;
                }
                let report = report::render(&[self.snapshot()], matches!(request, Request::Stats));
                ipc::output(client, ipc::STDOUT, report.as_bytes())?;
            }
            Request::Stop => {
                ensure!(self.host.is_none(), "请退出对应的 CLI 以停止此实例");
                let mut state = self.state.lock().unwrap();
                ensure!(
                    state.active() == 0 && state.waiting == 0,
                    "仍有命令在执行，暂不能停止"
                );
                // Hold the lock until the reply is queued so the maintenance
                // thread cannot exit between accepting Stop and acknowledging it.
                state.stopping = true;
                return Ok(ipc::finish(client, Some(0))?);
            }
            Request::Fallback(reason) => {
                let mut state = self.state.lock().unwrap();
                *state.fallbacks.entry(reason).or_default() += 1;
            }
        }
        Ok(ipc::finish(client, Some(0))?)
    }

    fn maintain(&self) {
        loop {
            thread::sleep(Duration::from_millis(250));
            let mut state = self.state.lock().unwrap();
            if state.stopping
                || (state.active() == 0 && state.waiting == 0 && state.last_used.elapsed() >= IDLE)
            {
                if self.host.is_some() {
                    // The launcher must stay alive until its CLI exits.
                    if state.slots.iter().any(|s| s.worker.is_some()) {
                        state.slots = std::array::from_fn(|_| Slot::default());
                    }
                    continue;
                }
                // Closing the daemon's job handles also terminates its children.
                process::exit(0);
            }
            state.reap(Instant::now());
        }
    }
}

pub fn serve(real: PathBuf) -> Result<()> {
    let key = ipc::key(&real)?;
    let listener = ipc::listen(&ipc::name(key), true)?;
    let mut state = State::new();
    state.prewarm(&real)?;
    let server = Server {
        key,
        context: Context::current()?,
        real,
        host: None,
        state: Mutex::new(state),
        ready: Condvar::new(),
    };
    listen(server, listener)
}

// Keep the pool in the launcher, whose lifetime spans the CLI's short-lived
// command jobs. Do not prewarm for --version, --help or sandbox-only sessions.
pub fn run_hosted(mut cmd: Command, real: &Path, agent: &dyn Agent) -> Result<i32> {
    let pid = process::id();
    let key = ipc::launcher_key(pid)?;
    let listener = ipc::listen(&ipc::name(key), true)?;
    cmd.env(agents::LAUNCHER, format!("{}:{pid}", agent.command()));
    let mut child = cmd.spawn()?;
    let server = Server {
        key,
        context: agent.context(),
        real: real.to_owned(),
        host: Some(Host {
            agent_pid: child.id(),
            conversation_var: agent.conversation_var(),
        }),
        state: Mutex::new(State::new()),
        ready: Condvar::new(),
    };
    thread::spawn(move || {
        if let Err(err) = listen(server, listener) {
            eprintln!("pwshd: 启动器停止接受请求: {err:#}");
        }
    });
    Ok(child.wait()?.code().unwrap_or(1))
}

fn listen(server: Server, mut listener: File) -> Result<()> {
    let name = ipc::name(server.key);
    let server = Arc::new(server);
    let publisher = Arc::clone(&server);
    registry::publish(move || publisher.snapshot())?;
    let watcher = Arc::clone(&server);
    thread::spawn(move || watcher.maintain());
    let mut launcher = None;
    loop {
        let role = match &server.host {
            Some(host) => Peer::HostedShim {
                agent_pid: host.agent_pid,
            },
            None => Peer::Client(&mut launcher),
        };
        let accepted = ipc::accept(&listener, role);
        let next = ipc::listen(&name, false)?;
        let mut client = std::mem::replace(&mut listener, next);
        if accepted.is_err() {
            continue;
        }
        let server = Arc::clone(&server);
        thread::spawn(move || {
            if let Err(err) = server.handle(&mut client) {
                let message = format!("pwshd: {err:#}\n");
                let _ = ipc::output(&mut client, ipc::STDERR, message.as_bytes());
                let _ = ipc::finish(&mut client, Some(1));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_and_named_session_affinity_are_per_conversation() {
        let real = crate::launcher::real_shell(&std::env::current_exe().unwrap()).unwrap();
        let mut state = State::new();
        state.slots[0].worker = Some(Worker::spawn(&real).unwrap());
        state.slots[0].conversation = Some("first".into());
        assert_eq!(state.find_slot(None, Some("first")).unwrap(), Some(0));
        assert_eq!(state.find_slot(None, Some("other")).unwrap(), Some(1));

        state.slots[0].session = Some("demo".into());
        state.slots[0].busy = true;
        assert_eq!(state.find_slot(Some("demo"), Some("first")).unwrap(), None);
        assert_eq!(
            state.find_slot(Some("demo"), Some("other")).unwrap(),
            Some(1)
        );
    }

    #[test]
    fn idle_workers_shrink_in_stages_without_losing_sessions() {
        let real = crate::launcher::real_shell(&std::env::current_exe().unwrap()).unwrap();
        let mut state = State::new();
        let now = Instant::now();
        for slot in &mut state.slots[..3] {
            slot.worker = Some(Worker::spawn(&real).unwrap());
            slot.idle_since = Some(now);
        }
        state.slots[0].idle_since = Some(now + Duration::from_secs(1));
        state.slots[2].session = Some("keep".into());
        // A running request holds its worker outside the slot.
        state.slots[3].busy = true;
        state.slots[3].idle_since = Some(now);

        state.reap(now + Duration::from_secs(59));
        assert!(state.slots[1].worker.is_some());
        state.reap(now + Duration::from_secs(60));
        assert!(state.slots[1].worker.is_none());
        state.reap(now + Duration::from_secs(300));
        assert!(state.slots[0].worker.is_some());
        state.reap(now + Duration::from_secs(301));
        assert!(state.slots[0].worker.is_none());
        assert!(state.slots[2].worker.is_some());
        assert!(state.slots[3].busy);
    }
}

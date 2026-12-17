use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};

use crate::agents::Context;
use crate::ipc::{self, FallbackReason, Invocation, Request};
use crate::registry::{self, Snapshot};
use crate::report;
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

    fn find_slot(&self, session: &Option<String>) -> Result<Option<usize>> {
        if session.is_some() {
            if let Some(index) = self.slots.iter().position(|slot| &slot.session == session) {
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
            .min_by_key(|(_, slot)| slot.worker.is_none())
            .map(|(index, _)| index))
    }

    fn prewarm(&mut self, real: &Path) -> Result<()> {
        ensure!(!self.stopping, "服务正在停止");
        if let Some(index) = self.find_slot(&None)? {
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

struct Server {
    key: u64,
    context: Context,
    real: PathBuf,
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
        let mut state = self.state.lock().unwrap();
        let index = loop {
            ensure!(!state.stopping, "服务正在停止");
            if let Some(index) = state.find_slot(&request.session)? {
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
                // Closing the daemon's job handles also terminates its children.
                process::exit(0);
            }
            state.reap(Instant::now());
        }
    }
}

pub fn serve(real: PathBuf) -> Result<()> {
    let key = ipc::key(&real)?;
    let name = ipc::name(key);
    let mut listener = ipc::listen(&name, true)?;
    let mut state = State::new();
    state.prewarm(&real)?;
    let server = Arc::new(Server {
        key,
        context: Context::current()?,
        real,
        state: Mutex::new(state),
        ready: Condvar::new(),
    });
    let publisher = Arc::clone(&server);
    registry::publish(move || publisher.snapshot())?;
    let watcher = Arc::clone(&server);
    thread::spawn(move || watcher.maintain());
    let mut launcher = None;
    loop {
        let accepted = ipc::accept(&listener, &mut launcher);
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

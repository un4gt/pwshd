use std::fs::File;
use std::path::PathBuf;
use std::process;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};

use crate::ipc::{self, Invocation, Request};
use crate::worker::Worker;

const WORKERS: usize = 4;
const QUEUE: usize = 32;
const IDLE: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
struct Slot {
    worker: Option<Worker>,
    session: Option<String>,
    profile: bool,
    busy: bool,
    used: bool,
}

struct State {
    slots: [Slot; WORKERS],
    waiting: usize,
    commands: u64,
    reuse: u64,
    starts: u64,
    fallback: u64,
    elapsed: Duration,
    last_used: Instant,
    stopping: bool,
}

impl State {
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

    fn report(&self, stats: bool) -> String {
        let workers = self
            .slots
            .iter()
            .filter(|s| s.busy || s.worker.is_some())
            .count();
        let mut report = format!(
            "pwshd PID {}  Workers {workers}/{WORKERS}  Active {}  Queue {}/{QUEUE}\n",
            process::id(),
            self.active(),
            self.waiting
        );
        if stats {
            let completed = self.commands - self.active() as u64;
            let mean_ms = self.elapsed.as_secs_f64() * 1000.0 / completed.max(1) as f64;
            report.push_str(&format!(
                "Commands {}  Reuse {}  Worker starts {}  Fallback {}  Mean {mean_ms:.2} ms\n",
                self.commands, self.reuse, self.starts, self.fallback
            ));
        }
        report
    }
}

struct Server {
    real: PathBuf,
    state: Mutex<State>,
    ready: Condvar,
}

impl Server {
    fn execute(&self, request: Invocation, client: &mut File) -> Result<Option<i32>> {
        let mut state = self.state.lock().unwrap();
        let index = loop {
            ensure!(!state.stopping, "服务正在停止");
            if let Some(index) = state.find_slot(&request.session)? {
                break index;
            }
            if state.waiting == QUEUE {
                ensure!(request.session.is_none(), "等待队列已满");
                state.fallback += 1;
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
            state.starts += 1;
        } else if slot.used {
            state.reuse += 1;
        }
        state.commands += 1;
        drop(state);

        // Never retry an invocation after it may have reached a worker.
        let start = Instant::now();
        let result = (|| {
            if worker.is_none() {
                worker = Some(Worker::spawn(&self.real)?);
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
        } else {
            *slot = Slot::default();
        }
        state.last_used = Instant::now();
        self.ready.notify_all();
        result.map(Some)
    }

    fn handle(&self, client: &mut File) -> Result<Option<i32>> {
        let request = ipc::receive(client)?;
        if let Request::Execute(invocation) = request {
            return self.execute(invocation, client);
        }
        let mut state = self.state.lock().unwrap();
        match request {
            Request::Status | Request::Stats => {
                let report = state.report(matches!(request, Request::Stats));
                drop(state);
                ipc::output(client, ipc::STDOUT, report.as_bytes())?;
            }
            Request::Stop => {
                ensure!(
                    state.active() == 0 && state.waiting == 0,
                    "仍有命令在执行，暂不能停止"
                );
                state.stopping = true;
            }
            Request::Fallback => state.fallback += 1,
            Request::Execute(_) => unreachable!(),
        }
        Ok(Some(0))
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
            for slot in &mut state.slots {
                if slot.worker.as_mut().is_some_and(|worker| !worker.alive()) {
                    *slot = Slot::default();
                }
            }
            if state.slots.iter().all(|s| !s.busy && s.worker.is_none())
                && let Ok(worker) = Worker::spawn(&self.real)
            {
                state.slots[0].worker = Some(worker);
                state.starts += 1;
            }
        }
    }
}

pub fn serve(real: PathBuf) -> Result<()> {
    let name = ipc::name(&real)?;
    let mut listener = ipc::listen(&name, true)?;
    let mut slots = std::array::from_fn(|_| Slot::default());
    slots[0].worker = Some(Worker::spawn(&real)?);
    let server = Arc::new(Server {
        real,
        state: Mutex::new(State {
            slots,
            waiting: 0,
            commands: 0,
            reuse: 0,
            starts: 1,
            fallback: 0,
            elapsed: Duration::ZERO,
            last_used: Instant::now(),
            stopping: false,
        }),
        ready: Condvar::new(),
    });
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
            let code = server.handle(&mut client).unwrap_or_else(|err| {
                let message = format!("pwshd: {err:#}\n");
                let _ = ipc::output(&mut client, ipc::STDERR, message.as_bytes());
                Some(1)
            });
            let _ = ipc::finish(&mut client, code);
        });
    }
}

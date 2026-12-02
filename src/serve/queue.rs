//! Bounded FIFO run queue, history buffer, and sequential worker thread.

use super::types::{RunDetail, RunStatus, RunSummary, TriggerResponse};
use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum combined stdout + stderr captured per run (256 KiB).
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024;

const TRUNCATION_NOTE: &str = "\n[output truncated at 256 KiB]";

/// Context forwarded to child `shlane run` invocations.
#[derive(Debug, Clone)]
pub struct ExecutionContext {
    pub file: Option<PathBuf>,
    pub cwd: PathBuf,
    pub profile: Option<String>,
}

/// Error returned when the FIFO queue has reached `max_queue`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueFullError;

#[derive(Debug, Clone)]
struct RunRecord {
    id: String,
    lane: String,
    params: BTreeMap<String, String>,
    dry_run: bool,
    status: RunStatus,
    created_at_ms: u64,
    started_at_ms: Option<u64>,
    finished_at_ms: Option<u64>,
    exit_code: Option<i32>,
    output: String,
    output_truncated: bool,
    error: Option<String>,
}

impl RunRecord {
    fn to_summary(&self) -> RunSummary {
        RunSummary {
            id: self.id.clone(),
            lane: self.lane.clone(),
            status: self.status,
            created_at_ms: self.created_at_ms,
            started_at_ms: self.started_at_ms,
            finished_at_ms: self.finished_at_ms,
            exit_code: self.exit_code,
        }
    }

    fn to_detail(&self) -> RunDetail {
        RunDetail {
            id: self.id.clone(),
            lane: self.lane.clone(),
            params: self.params.clone(),
            dry_run: self.dry_run,
            status: self.status,
            created_at_ms: self.created_at_ms,
            started_at_ms: self.started_at_ms,
            finished_at_ms: self.finished_at_ms,
            exit_code: self.exit_code,
            output: self.output.clone(),
            output_truncated: self.output_truncated,
            error: self.error.clone(),
        }
    }
}

struct ServerState {
    queue: VecDeque<String>,
    history: VecDeque<RunRecord>,
    running_id: Option<String>,
    next_seq: u64,
    max_queue: usize,
    max_history: usize,
    shutdown: bool,
}

/// Thread-safe bounded run queue and history store.
#[derive(Clone)]
pub struct RunQueue {
    shared: Arc<(Mutex<ServerState>, Condvar)>,
}

impl RunQueue {
    pub fn new(max_queue: usize, max_history: usize) -> Self {
        let state = ServerState {
            queue: VecDeque::new(),
            history: VecDeque::new(),
            running_id: None,
            next_seq: 1,
            max_queue,
            max_history,
            shutdown: false,
        };
        Self {
            shared: Arc::new((Mutex::new(state), Condvar::new())),
        }
    }

    /// Enqueue a validated lane run. Fails with `QueueFullError` if `queue.len() >= max_queue`.
    pub fn enqueue(
        &self,
        lane: String,
        params: BTreeMap<String, String>,
        dry_run: bool,
    ) -> Result<TriggerResponse, QueueFullError> {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());

        if state.queue.len() >= state.max_queue {
            return Err(QueueFullError);
        }

        let seq = state.next_seq;
        state.next_seq = state.next_seq.saturating_add(1);
        let id = format!("run-{seq}");
        let created_at_ms = now_ms();

        let record = RunRecord {
            id: id.clone(),
            lane: lane.clone(),
            params,
            dry_run,
            status: RunStatus::Queued,
            created_at_ms,
            started_at_ms: None,
            finished_at_ms: None,
            exit_code: None,
            output: String::new(),
            output_truncated: false,
            error: None,
        };

        if state.max_history > 0 {
            while state.history.len() >= state.max_history {
                // Prefer evicting the oldest completed record so active/queued runs stay inspectable.
                if let Some(pos) = state
                    .history
                    .iter()
                    .position(|r| matches!(r.status, RunStatus::Succeeded | RunStatus::Failed))
                {
                    state.history.remove(pos);
                } else {
                    state.history.pop_front();
                }
            }
            state.history.push_back(record);
        }

        state.queue.push_back(id.clone());
        cvar.notify_one();

        Ok(TriggerResponse {
            id,
            lane,
            status: RunStatus::Queued,
            created_at_ms,
        })
    }

    /// Returns `(queued_count, running_count)`.
    pub fn stats(&self) -> (usize, usize) {
        let (lock, _) = &*self.shared;
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        let running = usize::from(state.running_id.is_some());
        (state.queue.len(), running)
    }

    /// Returns run summaries ordered newest-first.
    pub fn list_runs(&self) -> Vec<RunSummary> {
        let (lock, _) = &*self.shared;
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.history.iter().rev().map(RunRecord::to_summary).collect()
    }

    /// Returns full details for a single run ID if still in history.
    pub fn get_run(&self, id: &str) -> Option<RunDetail> {
        let (lock, _) = &*self.shared;
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state
            .history
            .iter()
            .find(|r| r.id == id)
            .map(RunRecord::to_detail)
    }

    /// Signal the worker thread to exit once queued items drain (or immediately if empty).
    #[cfg(test)]
    pub fn shutdown(&self) {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        cvar.notify_all();
    }

    /// Spawn the single sequential worker thread that executes queued runs.
    pub fn spawn_worker(&self, ctx: ExecutionContext) -> JoinHandle<()> {
        let shared = Arc::clone(&self.shared);
        thread::spawn(move || worker_loop(shared, ctx))
    }
}

fn worker_loop(shared: Arc<(Mutex<ServerState>, Condvar)>, ctx: ExecutionContext) {
    let (lock, cvar) = &*shared;
    loop {
        let job = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            while state.queue.is_empty() && !state.shutdown {
                state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if state.queue.is_empty() && state.shutdown {
                break;
            }
            let Some(id) = state.queue.pop_front() else {
                continue;
            };
            state.running_id = Some(id.clone());
            let started_at_ms = now_ms();
            let mut details = None;
            if let Some(rec) = state.history.iter_mut().find(|r| r.id == id) {
                rec.status = RunStatus::Running;
                rec.started_at_ms = Some(started_at_ms);
                details = Some((rec.lane.clone(), rec.params.clone(), rec.dry_run));
            }
            (id, details)
        };

        let (id, Some((lane, params, dry_run))) = job else {
            // If max_history == 0, record wasn't stored; clear running_id and continue.
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.running_id = None;
            continue;
        };

        let outcome = execute_lane(&ctx, &lane, &params, dry_run);
        let finished_at_ms = now_ms();

        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.running_id = None;
        if let Some(rec) = state.history.iter_mut().find(|r| r.id == id) {
            rec.finished_at_ms = Some(finished_at_ms);
            rec.exit_code = outcome.exit_code;
            rec.status = if outcome.succeeded {
                RunStatus::Succeeded
            } else {
                RunStatus::Failed
            };
            rec.output = outcome.output;
            rec.output_truncated = outcome.output_truncated;
            rec.error = outcome.error;
        }
    }
}

struct ExecutionOutcome {
    succeeded: bool,
    exit_code: Option<i32>,
    output: String,
    output_truncated: bool,
    error: Option<String>,
}

fn build_run_command(
    exe: PathBuf,
    ctx: &ExecutionContext,
    lane: &str,
    params: &BTreeMap<String, String>,
    dry_run: bool,
) -> Command {
    let mut cmd = Command::new(exe);
    cmd.arg("run");
    if let Some(ref file) = ctx.file {
        cmd.arg("-f").arg(file);
    }
    cmd.arg("-C").arg(&ctx.cwd);
    if let Some(ref profile) = ctx.profile {
        cmd.arg("--env").arg(profile);
    }
    if dry_run {
        cmd.arg("--dry-run");
    }
    cmd.arg("--");
    cmd.arg(lane);
    for (k, v) in params {
        cmd.arg(format!("{k}={v}"));
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}

fn execute_lane(
    ctx: &ExecutionContext,
    lane: &str,
    params: &BTreeMap<String, String>,
    dry_run: bool,
) -> ExecutionOutcome {
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            return ExecutionOutcome {
                succeeded: false,
                exit_code: None,
                output: String::new(),
                output_truncated: false,
                error: Some(format!("failed to resolve shlane executable: {err}")),
            };
        }
    };

    let mut cmd = build_run_command(exe, ctx, lane, params, dry_run);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return ExecutionOutcome {
                succeeded: false,
                exit_code: None,
                output: String::new(),
                output_truncated: false,
                error: Some(format!("failed to spawn child process: {err}")),
            };
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let capped = Mutex::new(CappedOutput::new(MAX_OUTPUT_BYTES));

    thread::scope(|s| {
        if let Some(out) = stdout {
            s.spawn(|| drain_reader(out, &capped));
        }
        if let Some(err) = stderr {
            s.spawn(|| drain_reader(err, &capped));
        }
    });

    let wait_res = child.wait();
    let (output, output_truncated) = capped
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_string();

    match wait_res {
        Ok(status) => {
            let code = status.code();
            let succeeded = status.success();
            let error = if succeeded {
                None
            } else {
                Some(match code {
                    Some(c) => format!("lane exited with status {c}"),
                    None => "lane terminated by signal".to_string(),
                })
            };
            ExecutionOutcome {
                succeeded,
                exit_code: code,
                output,
                output_truncated,
                error,
            }
        }
        Err(err) => ExecutionOutcome {
            succeeded: false,
            exit_code: None,
            output,
            output_truncated,
            error: Some(format!("failed waiting for child process: {err}")),
        },
    }
}

fn drain_reader<R: Read>(mut reader: R, capped: &Mutex<CappedOutput>) {
    let mut buf = [0_u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut guard = capped.lock().unwrap_or_else(|e| e.into_inner());
                guard.push(&buf[..n]);
            }
        }
    }
}

/// Byte buffer that retains at most `limit` bytes and tracks truncation.
struct CappedOutput {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl CappedOutput {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
            truncated: false,
        }
    }

    fn push(&mut self, data: &[u8]) {
        if self.buf.len() >= self.limit {
            if !data.is_empty() {
                self.truncated = true;
            }
            return;
        }
        let remaining = self.limit - self.buf.len();
        if data.len() > remaining {
            self.buf.extend_from_slice(&data[..remaining]);
            self.truncated = true;
        } else {
            self.buf.extend_from_slice(data);
        }
    }

    fn into_string(self) -> (String, bool) {
        let mut text = String::from_utf8_lossy(&self.buf).into_owned();
        if self.truncated {
            text.push_str(TRUNCATION_NOTE);
        }
        (text, self.truncated)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_enforces_max_queue_and_newest_first_history() {
        let q = RunQueue::new(2, 10);
        let r1 = q
            .enqueue("build".to_string(), BTreeMap::new(), false)
            .expect("first enqueue");
        let r2 = q
            .enqueue("test".to_string(), BTreeMap::new(), true)
            .expect("second enqueue");
        let err = q.enqueue("deploy".to_string(), BTreeMap::new(), false);
        assert_eq!(err.unwrap_err(), QueueFullError);

        assert_eq!(q.stats(), (2, 0));
        let runs = q.list_runs();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].id, r2.id);
        assert_eq!(runs[1].id, r1.id);
        assert!(q.get_run(&r1.id).is_some());
        assert!(q.get_run("run-999").is_none());
    }

    #[test]
    fn history_evicts_oldest_when_bounded() {
        let q = RunQueue::new(10, 2);
        let r1 = q
            .enqueue("a".to_string(), BTreeMap::new(), false)
            .expect("r1");
        let r2 = q
            .enqueue("b".to_string(), BTreeMap::new(), false)
            .expect("r2");
        let r3 = q
            .enqueue("c".to_string(), BTreeMap::new(), false)
            .expect("r3");

        assert!(q.get_run(&r1.id).is_none());
        assert!(q.get_run(&r2.id).is_some());
        assert!(q.get_run(&r3.id).is_some());
    }

    #[test]
    fn capped_output_truncates_at_limit() {
        let mut cap = CappedOutput::new(10);
        cap.push(b"12345");
        cap.push(b"67890abc");
        let (text, truncated) = cap.into_string();
        assert!(truncated);
        assert!(text.starts_with("1234567890"));
        assert!(text.contains("truncated"));
    }

    #[test]
    fn capped_output_within_limit_is_not_truncated() {
        let mut cap = CappedOutput::new(10);
        cap.push(b"12345");
        cap.push(b"67890");
        let (text, truncated) = cap.into_string();
        assert!(!truncated);
        assert_eq!(text, "1234567890");
    }

    #[test]
    fn queue_with_zero_max_queue_rejects_immediately() {
        let q = RunQueue::new(0, 10);
        let err = q.enqueue("build".to_string(), BTreeMap::new(), false);
        assert_eq!(err.unwrap_err(), QueueFullError);
        assert_eq!(q.stats(), (0, 0));
        assert!(q.list_runs().is_empty());
    }

    #[test]
    fn queue_with_zero_max_history_retains_no_runs() {
        let q = RunQueue::new(4, 0);
        let resp = q
            .enqueue("build".to_string(), BTreeMap::new(), false)
            .expect("enqueue");
        assert_eq!(q.stats(), (1, 0));
        assert!(q.list_runs().is_empty());
        assert!(q.get_run(&resp.id).is_none());
    }

    #[test]
    fn worker_exits_cleanly_on_shutdown() {
        let q = RunQueue::new(4, 10);
        let handle = q.spawn_worker(ExecutionContext {
            cwd: PathBuf::from("."),
            file: None,
            profile: None,
        });
        q.shutdown();
        handle.join().expect("worker join");
    }
}

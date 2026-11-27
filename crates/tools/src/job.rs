//! `job`: wait on a job that `bash` started with `background`, read its new
//! output or kill it.

use std::borrow::Cow;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use regex_lite::Regex;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::process::Child;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;

use reagent_agent::tool::{Tool, ToolOutput, parse_args};
use reagent_ai::ToolSpec;

use crate::bash::{self, BUF, CAP, GRACE, SPILL_CAP, Spill};
use crate::process_group::GroupGuard;

/// The name of this tool.
pub const NAME: &str = "job";
/// Jobs that may run at once in one session.
pub const MAX_LIVE: usize = 8;
const DEFAULT_WAIT_S: u64 = 30;
const MAX_WAIT_S: u64 = 300;
/// Bytes of new output one `job` result shows, from its end.
const SHOWN: usize = 4 * 1024;
/// The longest partial line kept for an `until` match across reads.
const LONGEST_LINE: usize = CAP;
/// How long a kill or the run's end waits for a job to be reaped.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// The jobs of one session, shared by `bash` and `job`.
///
/// Dropping the table kills the process group of every job that still runs.
#[derive(Default)]
pub struct JobTable {
    /// Every job this table started; the id of a job is its index plus one.
    jobs: Mutex<Vec<Arc<Job>>>,
    /// Fired when a job ends or an `until` matches. A pump holds a clone and
    /// no handle to the table, so the table's drop is never held up by one.
    changed: Arc<Notify>,
}

impl std::fmt::Debug for JobTable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JobTable")
            .field("jobs", &self.lock().len())
            .finish()
    }
}

impl JobTable {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Arc<Job>>> {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether the table holds any job, running or ended.
    pub fn any(&self) -> bool {
        !self.lock().is_empty()
    }

    /// Whether [`MAX_LIVE`] jobs run, so a new one cannot start.
    pub(crate) fn full(&self) -> bool {
        running(&self.lock()) >= MAX_LIVE
    }

    /// Takes over a started child: a pump task reads its output into the
    /// job's spill file and ring, and the table owns its process group.
    /// `early` is output the start already read.
    pub(crate) async fn start(
        &self,
        child: Child,
        group: GroupGuard,
        pid: u32,
        early: Vec<u8>,
        life_ms: u64,
    ) -> Result<String, String> {
        if self.full() {
            return Err(full_text());
        }
        let (writer, path) = match bash::open_spill(&[]).await {
            Spill::Open {
                file, path, buffer, ..
            } => (
                Writer {
                    file: Some(file),
                    buffer,
                    written: 0,
                },
                Ok(path),
            ),
            Spill::Failed(error) => (Writer::default(), Err(error)),
            Spill::None => (Writer::default(), Err("no spill file".into())),
        };
        let job = {
            let mut jobs = self.lock();
            if running(&jobs) >= MAX_LIVE {
                return Err(full_text());
            }
            let job = Arc::new(Job {
                id: jobs.len() as u32 + 1,
                started: Instant::now(),
                path,
                state: Mutex::new(State::new(group)),
                spill: tokio::sync::Mutex::new(writer),
            });
            jobs.push(Arc::clone(&job));
            job
        };
        let text = match &job.path {
            Ok(path) => format!(
                "job {} started (pid {pid}). output: {}",
                job.id,
                path.display()
            ),
            Err(error) => format!(
                "job {} started (pid {pid}). output: not saved ({error})",
                job.id
            ),
        };
        tokio::spawn(pump(
            child,
            Arc::clone(&job),
            Arc::clone(&self.changed),
            early,
            life_ms,
        ));
        Ok(text)
    }

    /// Kills every job that still runs and waits a short while for each to be
    /// reaped. Returns the ids of the jobs it stopped.
    pub async fn stop_all(&self) -> Vec<u32> {
        let live: Vec<Arc<Job>> = self
            .lock()
            .iter()
            .filter(|job| job.running())
            .cloned()
            .collect();
        for job in &live {
            job.stop(Stop::RunEnd);
        }
        let deadline = Instant::now() + STOP_WAIT;
        for job in &live {
            self.wait_end(job, deadline).await;
        }
        live.iter().map(|job| job.id).collect()
    }

    /// Waits until `job` has ended or `deadline` passes.
    async fn wait_end(&self, job: &Job, deadline: Instant) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !job.running() {
                return;
            }
            tokio::select! {
                () = &mut notified => {}
                () = sleep_until(deadline) => return,
            }
        }
    }

    /// The jobs a call with `id` waits on: that one, else every running job,
    /// else the oldest job whose end no result has shown, else the newest.
    fn targets(&self, id: Option<u32>) -> Result<Vec<Arc<Job>>, String> {
        let jobs = self.lock();
        if let Some(id) = id {
            return match (id as usize).checked_sub(1).and_then(|at| jobs.get(at)) {
                Some(job) => Ok(vec![Arc::clone(job)]),
                None => Err(format!("unknown job {id} (the session restarted)")),
            };
        }
        let live: Vec<Arc<Job>> = jobs.iter().filter(|job| job.running()).cloned().collect();
        if !live.is_empty() {
            return Ok(live);
        }
        jobs.iter()
            .find(|job| !job.lock().end_shown)
            .or_else(|| jobs.last())
            .map(|job| vec![Arc::clone(job)])
            .ok_or_else(|| "no job has started; start one with bash and background".into())
    }

    /// Jobs that run, other than `id`.
    fn others(&self, id: u32) -> usize {
        self.lock()
            .iter()
            .filter(|job| job.id != id && job.running())
            .count()
    }
}

impl Drop for JobTable {
    fn drop(&mut self) {
        for job in self.lock().iter() {
            job.lock().group.kill();
        }
    }
}

fn running(jobs: &[Arc<Job>]) -> usize {
    jobs.iter().filter(|job| job.running()).count()
}

/// The error for a background start while the table is full.
pub(crate) fn full_text() -> String {
    format!("{MAX_LIVE} jobs run already, the most at once; wait for one or kill one with job")
}

/// One job: its process group, its output and how it ended.
struct Job {
    id: u32,
    started: Instant,
    /// The spill file that holds the whole output, or why it could not open.
    path: Result<PathBuf, String>,
    state: Mutex<State>,
    /// The spill writer, shared so a `job` call can flush what the pump holds.
    spill: tokio::sync::Mutex<Writer>,
}

struct State {
    /// The last `CAP` to `2 * CAP` bytes of output.
    ring: Vec<u8>,
    total: u64,
    /// Output bytes the earlier `job` results covered.
    shown: u64,
    end: Option<End>,
    end_shown: bool,
    group: GroupGuard,
    stop: Option<Stop>,
    /// The pattern a waiting call looks for in new lines, and whether a line
    /// matched since it was set.
    until: Option<Regex>,
    matched: bool,
    /// The partial last line, for a match split across reads.
    carry: Vec<u8>,
}

impl State {
    fn new(group: GroupGuard) -> Self {
        Self {
            ring: Vec::new(),
            total: 0,
            shown: 0,
            end: None,
            end_shown: false,
            group,
            stop: None,
            until: None,
            matched: false,
            carry: Vec::new(),
        }
    }
}

/// Who stopped a job.
#[derive(Clone, Copy)]
enum Stop {
    Kill,
    RunEnd,
}

struct End {
    how: How,
    after: Duration,
}

enum How {
    Exited(ExitStatus),
    WaitFailed(String),
    TimedOut(u64),
}

#[derive(Default)]
struct Writer {
    file: Option<tokio::fs::File>,
    /// Output not yet written, at most `BUF` bytes.
    buffer: Vec<u8>,
    written: u64,
}

impl Writer {
    async fn push(&mut self, chunk: &[u8]) {
        let Some(file) = &mut self.file else {
            return;
        };
        let room = SPILL_CAP.saturating_sub(self.written);
        let part = &chunk[..chunk.len().min(room as usize)];
        if part.is_empty() {
            return;
        }
        match bash::buffer_spill(file, &mut self.buffer, part).await {
            Ok(()) => self.written += part.len() as u64,
            Err(_) => self.file = None,
        }
    }

    async fn flush(&mut self) {
        if let Some(file) = &mut self.file {
            if !self.buffer.is_empty() {
                let _ = file.write_all(&self.buffer).await;
                self.buffer.clear();
            }
            let _ = file.flush().await;
        }
    }
}

/// Why a `job` call returned while its job still runs.
#[derive(Clone, Copy)]
enum Why {
    Matched,
    WaitEnded,
    Now,
}

impl Job {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn running(&self) -> bool {
        self.lock().end.is_none()
    }

    fn stop(&self, stop: Stop) {
        let mut state = self.lock();
        if state.end.is_none() {
            state.stop.get_or_insert(stop);
            state.group.kill();
        }
    }

    /// Takes one chunk of output: the ring, the `until` match and the spill.
    async fn push(&self, chunk: &[u8], changed: &Notify) {
        {
            let mut guard = self.lock();
            let state = &mut *guard;
            state.total += chunk.len() as u64;
            bash::push_tail(&mut state.ring, chunk, CAP);
            if let Some(until) = &state.until
                && !state.matched
                && scan_lines(until, &mut state.carry, chunk)
            {
                state.matched = true;
                changed.notify_waiters();
            }
        }
        self.spill.lock().await.push(chunk).await;
    }

    /// Records the end once the output is drained and the spill is closed.
    async fn finish(&self, how: How) {
        {
            let mut writer = self.spill.lock().await;
            writer.flush().await;
            *writer = Writer {
                written: writer.written,
                ..Writer::default()
            };
        }
        self.lock().end = Some(End {
            how,
            after: self.started.elapsed(),
        });
    }

    /// Starts looking for `until` in new output, first in what no result has
    /// shown yet.
    fn watch(&self, until: &Regex) {
        let mut guard = self.lock();
        let state = &mut *guard;
        state.carry.clear();
        let unseen = (state.total - state.shown).min(state.ring.len() as u64) as usize;
        let start = state.ring.len() - unseen;
        state.matched = scan_lines(until, &mut state.carry, &state.ring[start..]);
        state.until = Some(until.clone());
    }

    fn unwatch(&self) {
        let mut state = self.lock();
        state.until = None;
        state.matched = false;
        state.carry = Vec::new();
    }

    /// Why a wait on this job may return now, if it may.
    fn settled(&self) -> Option<Why> {
        let state = self.lock();
        if state.end.is_some() {
            Some(Why::Now)
        } else if state.matched {
            Some(Why::Matched)
        } else {
            None
        }
    }

    /// The result text: the state, the new output since the last result and
    /// the other jobs that run.
    async fn report(&self, why: Why, others: usize) -> String {
        let written = {
            let mut writer = self.spill.lock().await;
            writer.flush().await;
            writer.written
        };
        let mut state = self.lock();
        let new = state.total - state.shown;
        let shown = (new as usize).min(SHOWN).min(state.ring.len());
        let header = match &state.end {
            Some(end) => format!(
                "job {}: {} after {}",
                self.id,
                end_text(&end.how, state.stop),
                seconds(end.after)
            ),
            None => {
                let prefix = match why {
                    Why::Matched => "matched; ",
                    Why::WaitEnded => "wait ended; ",
                    Why::Now => "",
                };
                format!(
                    "job {}: {prefix}running for {}",
                    self.id,
                    seconds(self.started.elapsed())
                )
            }
        };
        let text = bash::tail_text(&state.ring[state.ring.len() - shown..]);
        let mut out = String::with_capacity(header.len() + text.len() + 200);
        out.push_str(&header);
        out.push('\n');
        if new > shown as u64 {
            let place = match &self.path {
                Ok(path) if written < state.total => {
                    format!("the first {written} bytes are in {}", path.display())
                }
                Ok(path) => format!("all output is in {}", path.display()),
                Err(error) => format!("the output was not saved: {error}"),
            };
            out.push_str(&format!(
                "[new output: {new} bytes, the last {shown} below; {place}]\n"
            ));
        }
        if new == 0 {
            out.push_str("[no new output]\n");
        } else {
            out.push_str(&text);
            if !text.ends_with('\n') {
                out.push('\n');
            }
        }
        if others > 0 {
            out.push_str(&format!("other jobs: {others} running\n"));
        }
        out.pop();
        state.shown = state.total;
        if state.end.is_some() {
            state.end_shown = true;
            state.ring = Vec::new();
        }
        out
    }
}

fn end_text(how: &How, stop: Option<Stop>) -> String {
    match (how, stop) {
        (How::TimedOut(ms), _) => format!("killed at its life cap of {ms} ms"),
        (How::WaitFailed(error), _) => format!("cannot wait for the job: {error}"),
        (How::Exited(status), _) if status.code().is_some() => {
            format!("exit code {}", status.code().unwrap_or_default())
        }
        (How::Exited(_), Some(Stop::Kill)) => "killed".into(),
        (How::Exited(_), Some(Stop::RunEnd)) => "stopped at run end".into(),
        (How::Exited(status), None) => match status.signal() {
            Some(signal) => format!("killed by signal {signal}"),
            None => "exit code unknown".into(),
        },
    }
}

fn seconds(time: Duration) -> String {
    format!("{:.1} s", time.as_secs_f64())
}

/// Whether a whole line of `bytes`, joined to the partial line in `carry`,
/// matches. The partial line at the end stays in `carry`.
fn scan_lines(until: &Regex, carry: &mut Vec<u8>, mut bytes: &[u8]) -> bool {
    while let Some(at) = memchr::memchr(b'\n', bytes) {
        let line = &bytes[..at];
        bytes = &bytes[at + 1..];
        let hit = if carry.is_empty() {
            line_matches(until, line)
        } else {
            carry.extend_from_slice(line);
            let hit = line_matches(until, carry);
            carry.clear();
            hit
        };
        if hit {
            return true;
        }
    }
    let room = LONGEST_LINE.saturating_sub(carry.len());
    carry.extend_from_slice(&bytes[..bytes.len().min(room)]);
    false
}

fn line_matches(until: &Regex, line: &[u8]) -> bool {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    until.is_match(&String::from_utf8_lossy(line))
}

/// Reads the job's pipes until both close after its shell ends, and kills
/// the group at its life cap.
async fn pump(mut child: Child, job: Arc<Job>, changed: Arc<Notify>, early: Vec<u8>, life_ms: u64) {
    if !early.is_empty() {
        job.push(&early, &changed).await;
    }
    drop(early);
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    // On the heap: two 64 KB arrays would make this future too large to move.
    let mut out_buf = vec![0_u8; BUF];
    let mut err_buf = vec![0_u8; BUF];
    let mut how: Option<How> = None;
    let mut reaped = false;
    let timer = sleep(Duration::from_millis(life_ms));
    tokio::pin!(timer);
    loop {
        if reaped && stdout.is_none() && stderr.is_none() {
            break;
        }
        tokio::select! {
            read = bash::read_some(&mut stdout, &mut out_buf), if stdout.is_some() => match read {
                Ok(n) if n > 0 => job.push(&out_buf[..n], &changed).await,
                _ => stdout = None,
            },
            read = bash::read_some(&mut stderr, &mut err_buf), if stderr.is_some() => match read {
                Ok(n) if n > 0 => job.push(&err_buf[..n], &changed).await,
                _ => stderr = None,
            },
            status = child.wait(), if !reaped => {
                reaped = true;
                // A job ends with its shell, so what the shell left in its
                // group stops now. Later the reaped id may name an unrelated
                // group, so no kill waits for run end.
                job.lock().group.kill();
                if how.is_none() {
                    how = Some(match status {
                        Ok(status) => How::Exited(status),
                        Err(error) => How::WaitFailed(error.to_string()),
                    });
                    timer.as_mut().reset(Instant::now() + GRACE);
                }
            }
            () = &mut timer => {
                if how.is_some() {
                    break;
                }
                job.lock().group.kill();
                how = Some(How::TimedOut(life_ms));
                timer.as_mut().reset(Instant::now() + GRACE);
            }
        }
    }
    job.finish(how.unwrap_or(How::TimedOut(life_ms))).await;
    changed.notify_waiters();
}

/// Arguments for one `job` call.
#[derive(Debug, Deserialize)]
struct Args<'a> {
    id: Option<u32>,
    wait_s: Option<u64>,
    #[serde(borrow)]
    until: Option<Cow<'a, str>>,
    #[serde(default)]
    kill: bool,
}

/// Waits on the jobs of a [`JobTable`] that `bash` fills.
#[derive(Debug)]
pub struct JobTool {
    spec: ToolSpec,
    table: Arc<JobTable>,
}

impl JobTool {
    /// The tool over `table`, the one the session's `bash` starts jobs in.
    pub fn new(table: Arc<JobTable>) -> Self {
        Self {
            spec: spec(),
            table,
        }
    }

    async fn run_inner(&self, args: &Args<'_>, cancel: &CancellationToken) -> ToolOutput {
        let until = match args.until.as_deref().filter(|until| !until.is_empty()) {
            Some(pattern) => match Regex::new(pattern) {
                Ok(regex) => Some(regex),
                Err(error) => return ToolOutput::error(format!("invalid until: {error}")),
            },
            None => None,
        };
        if args.kill && args.id.is_none() {
            return ToolOutput::error("kill needs the id of the job");
        }
        let targets = match self.table.targets(args.id) {
            Ok(targets) => targets,
            Err(text) => return ToolOutput::error(text),
        };
        if args.kill {
            let job = &targets[0];
            job.stop(Stop::Kill);
            self.table.wait_end(job, Instant::now() + STOP_WAIT).await;
            return ToolOutput::ok(job.report(Why::Now, self.table.others(job.id)).await);
        }
        let wait = Duration::from_secs(args.wait_s.unwrap_or(DEFAULT_WAIT_S).min(MAX_WAIT_S));
        let _watching = until.as_ref().map(|until| Watching::new(&targets, until));
        let deadline = Instant::now() + wait;
        let (job, why) = loop {
            let notified = self.table.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(found) = targets
                .iter()
                .find_map(|job| job.settled().map(|why| (job, why)))
            {
                break found;
            }
            if wait.is_zero() {
                break (&targets[0], Why::Now);
            }
            tokio::select! {
                () = &mut notified => {}
                () = sleep_until(deadline) => break (&targets[0], Why::WaitEnded),
                () = cancel.cancelled() => break (&targets[0], Why::Now),
            }
        };
        ToolOutput::ok(job.report(why, self.table.others(job.id)).await)
    }
}

/// The `until` of one call on its jobs, taken off when the call ends: the loop
/// drops a call it cancels, and a pattern left behind would make a later call
/// return as matched.
struct Watching<'a>(&'a [Arc<Job>]);

impl<'a> Watching<'a> {
    fn new(jobs: &'a [Arc<Job>], until: &Regex) -> Self {
        for job in jobs {
            job.watch(until);
        }
        Self(jobs)
    }
}

impl Drop for Watching<'_> {
    fn drop(&mut self) {
        for job in self.0 {
            job.unwatch();
        }
    }
}

/// Builds the tool's spec.
pub fn spec() -> ToolSpec {
    ToolSpec {
        name: NAME.into(),
        description: concat!(
            "Wait for a background job and show its new output. ",
            "Returns when it ends, when a new line matches `until`, or after `wait_s`."
        )
        .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "id": { "type": "integer", "description": "Omit for any running job." },
                "wait_s": { "type": "integer", "minimum": 0, "maximum": 300, "description": "Default 30; 0 checks now." },
                "until": { "type": "string", "description": "A regex." },
                "kill": { "type": "boolean", "description": "Kill the job." }
            }
        }),
    }
}

impl Tool for JobTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn reaches_only_checked(&self) -> bool {
        self.table.any()
    }

    fn run<'a>(
        &'a self,
        args: &'a str,
        cancel: &'a CancellationToken,
    ) -> futures_util::future::BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let arguments = match parse_args::<Args<'a>>(args) {
                Ok(arguments) => arguments,
                Err(output) => return output,
            };
            self.run_inner(&arguments, cancel).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash::Bash;
    use crate::process_group;

    struct Session {
        bash: Bash,
        job: JobTool,
        table: Arc<JobTable>,
    }

    fn session(tmp: &tempfile::TempDir) -> Session {
        let table = Arc::new(JobTable::new());
        Session {
            bash: Bash::new(tmp.path()).with_jobs(Arc::clone(&table)),
            job: JobTool::new(Arc::clone(&table)),
            table,
        }
    }

    impl Session {
        async fn start(&self, command: &str) -> ToolOutput {
            self.start_with(serde_json::json!({ "command": command, "background": true }))
                .await
        }

        async fn start_with(&self, args: serde_json::Value) -> ToolOutput {
            self.bash
                .run(&args.to_string(), &CancellationToken::new())
                .await
        }

        async fn wait(&self, args: serde_json::Value) -> ToolOutput {
            self.job
                .run(&args.to_string(), &CancellationToken::new())
                .await
        }
    }

    /// The pid a start result names.
    fn pid_of(started: &ToolOutput) -> i32 {
        let text = started.content.as_ref();
        let start = text.find("(pid ").expect("no pid") + "(pid ".len();
        let rest = &text[start..];
        rest[..rest.find(')').expect("no closing paren")]
            .parse()
            .expect("a pid")
    }

    async fn gone(pid: i32) -> bool {
        for _ in 0..200 {
            if !process_group::alive(pid) {
                return true;
            }
            sleep(Duration::from_millis(10)).await;
        }
        false
    }

    async fn pids(tmp: &tempfile::TempDir) -> Vec<i32> {
        for _ in 0..500 {
            let text = tokio::fs::read_to_string(tmp.path().join("pids"))
                .await
                .unwrap_or_default();
            if text.ends_with('\n') {
                return text.lines().filter_map(|line| line.parse().ok()).collect();
            }
            sleep(Duration::from_millis(10)).await;
        }
        Vec::new()
    }

    #[tokio::test]
    async fn job_returns_when_the_job_exits() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let started = session.start("echo hi; sleep 0.2; exit 3").await;
        assert!(!started.is_error, "{}", started.content);
        assert!(
            started.content.starts_with("job 1 started (pid "),
            "{}",
            started.content
        );
        assert!(
            started.content.contains(". output: "),
            "{}",
            started.content
        );
        let output = session.wait(serde_json::json!({ "id": 1 })).await;
        let text = output.content.as_ref();
        assert!(!output.is_error, "{text}");
        assert!(text.starts_with("job 1: exit code 3 after "), "{text}");
        assert!(text.ends_with("\nhi"), "{text}");
    }

    #[tokio::test]
    async fn job_until_matches_a_line_split_across_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session
            .start("printf 're'; sleep 0.4; printf 'ady\\n'; sleep 60")
            .await;
        let begun = std::time::Instant::now();
        let output = session
            .wait(serde_json::json!({ "id": 1, "until": "^ready$" }))
            .await;
        let text = output.content.as_ref();
        assert!(begun.elapsed() < Duration::from_secs(10), "{text}");
        assert!(text.starts_with("job 1: matched; running for "), "{text}");
        assert!(text.ends_with("\nready"), "{text}");
        let killed = session
            .wait(serde_json::json!({ "id": 1, "kill": true }))
            .await;
        assert!(
            killed.content.starts_with("job 1: killed after "),
            "{}",
            killed.content
        );
        assert!(
            killed.content.ends_with("[no new output]"),
            "{}",
            killed.content
        );
    }

    #[tokio::test]
    async fn job_until_sees_output_from_before_the_call() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("sleep 60").await;
        session.start("echo up; sleep 60").await;
        // The line is in the job's ring before the call starts its wait.
        let second = Arc::clone(&session.table.lock()[1]);
        for _ in 0..500 {
            if second.lock().total > 0 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert!(second.lock().total > 0, "the job wrote nothing");
        let output = session
            .wait(serde_json::json!({ "id": 2, "until": "^up$", "wait_s": 20 }))
            .await;
        let text = output.content.as_ref();
        assert!(text.starts_with("job 2: matched; "), "{text}");
        assert!(text.ends_with("\nup\nother jobs: 1 running"), "{text}");
        session.table.stop_all().await;
    }

    #[tokio::test]
    async fn job_a_dropped_until_call_leaves_no_match_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("sleep 0.3; echo hit; sleep 60").await;
        {
            let cancel = CancellationToken::new();
            let call = session.job.run(r#"{"id":1,"until":"hit"}"#, &cancel);
            // Dropped before the line comes, as the loop drops a cancelled call.
            let _ = tokio::time::timeout(Duration::from_millis(50), call).await;
        }
        sleep(Duration::from_millis(600)).await;
        let output = session
            .wait(serde_json::json!({ "id": 1, "wait_s": 1 }))
            .await;
        assert!(
            output.content.starts_with("job 1: wait ended; "),
            "{}",
            output.content
        );
        session.table.stop_all().await;
    }

    #[tokio::test]
    async fn job_wait_s_ends_the_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("sleep 60").await;
        let begun = std::time::Instant::now();
        let output = session
            .wait(serde_json::json!({ "id": 1, "wait_s": 1 }))
            .await;
        let elapsed = begun.elapsed();
        let text = output.content.as_ref();
        assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert!(
            text.starts_with("job 1: wait ended; running for "),
            "{text}"
        );
        assert!(text.ends_with("[no new output]"), "{text}");
    }

    #[tokio::test]
    async fn job_fast_exit_before_the_first_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("echo done").await;
        sleep(Duration::from_millis(500)).await;
        let begun = std::time::Instant::now();
        let output = session
            .wait(serde_json::json!({ "id": 1, "wait_s": 30 }))
            .await;
        assert!(begun.elapsed() < Duration::from_secs(2));
        let text = output.content.as_ref();
        assert!(text.starts_with("job 1: exit code 0 after "), "{text}");
        assert!(text.ends_with("\ndone"), "{text}");
    }

    #[tokio::test]
    async fn job_cancel_keeps_the_job() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let started = session.start("sleep 60").await;
        let pid = pid_of(&started);
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let begun = std::time::Instant::now();
        let output = session.job.run(r#"{"id":1,"wait_s":30}"#, &cancel).await;
        assert!(begun.elapsed() < Duration::from_secs(5));
        assert!(
            output.content.starts_with("job 1: running for "),
            "{}",
            output.content
        );
        assert!(process_group::alive(pid), "the cancel killed the job");
        assert_eq!(session.table.stop_all().await, [1]);
        assert!(gone(pid).await, "the job outlived the stop");
    }

    #[tokio::test]
    async fn job_at_most_eight_run_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let mut leaders = Vec::new();
        for _ in 0..MAX_LIVE {
            let started = session.start("sleep 60").await;
            assert!(!started.is_error, "{}", started.content);
            leaders.push(pid_of(&started));
        }
        let refused = session.start("touch ninth").await;
        assert!(refused.is_error);
        assert_eq!(refused.content.as_ref(), full_text());
        sleep(Duration::from_millis(200)).await;
        assert!(!tmp.path().join("ninth").exists(), "the ninth job ran");
        let Session { bash, job, table } = session;
        drop((bash, job, table));
        for pid in leaders {
            assert!(gone(pid).await, "job {pid} outlived the table");
        }
    }

    #[tokio::test]
    async fn job_life_cap_kills_the_job() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let started = session
            .start_with(serde_json::json!({
                "command": "sleep 60", "background": true, "timeout_ms": 300
            }))
            .await;
        let pid = pid_of(&started);
        let output = session.wait(serde_json::json!({ "id": 1 })).await;
        assert!(
            output
                .content
                .starts_with("job 1: killed at its life cap of 300 ms after "),
            "{}",
            output.content
        );
        assert!(gone(pid).await);
    }

    #[tokio::test]
    async fn job_run_end_stops_a_shell_with_a_live_child() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("sleep 60 & echo $! > pids; wait").await;
        let child = pids(&tmp).await;
        assert_eq!(child.len(), 1, "the child pid was not written");
        assert_eq!(session.table.stop_all().await, [1]);
        assert!(gone(child[0]).await, "the shell's child outlived the run");
        let output = session.wait(serde_json::json!({ "id": 1 })).await;
        assert!(
            output
                .content
                .starts_with("job 1: stopped at run end after "),
            "{}",
            output.content
        );
        assert!(session.table.stop_all().await.is_empty());
    }

    #[tokio::test]
    async fn job_end_stops_what_the_shell_left_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("sleep 60 & echo $! > pids; exit 0").await;
        let child = pids(&tmp).await;
        assert_eq!(child.len(), 1, "the child pid was not written");
        let output = session.wait(serde_json::json!({ "id": 1 })).await;
        assert!(
            output.content.starts_with("job 1: exit code 0 after "),
            "{}",
            output.content
        );
        assert!(gone(child[0]).await, "a child outlived the job's shell");
    }

    #[tokio::test]
    async fn job_unknown_id_after_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let output = session.wait(serde_json::json!({ "id": 3 })).await;
        assert!(output.is_error);
        assert_eq!(
            output.content.as_ref(),
            "unknown job 3 (the session restarted)"
        );
        let none = session.wait(serde_json::json!({})).await;
        assert!(none.is_error);
        assert!(
            none.content.starts_with("no job has started"),
            "{}",
            none.content
        );
    }

    #[tokio::test]
    async fn job_shows_only_the_new_output() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session
            .start("echo one; sleep 0.5; echo two; sleep 60")
            .await;
        let first = session
            .wait(serde_json::json!({ "id": 1, "until": "one" }))
            .await;
        assert!(first.content.ends_with("\none"), "{}", first.content);
        let second = session
            .wait(serde_json::json!({ "id": 1, "until": "two" }))
            .await;
        assert!(second.content.ends_with("\ntwo"), "{}", second.content);
        assert!(!second.content.contains("one"), "{}", second.content);
        session.table.stop_all().await;
    }

    #[tokio::test]
    async fn job_without_an_id_waits_on_any_running_job() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("sleep 60").await;
        session.start("sleep 0.3; echo second").await;
        let output = session.wait(serde_json::json!({ "wait_s": 20 })).await;
        let text = output.content.as_ref();
        assert!(text.starts_with("job 2: exit code 0 after "), "{text}");
        assert!(text.contains("\nsecond\n"), "{text}");
        assert!(text.ends_with("other jobs: 1 running"), "{text}");
        session.table.stop_all().await;
    }

    #[tokio::test]
    async fn job_large_output_shows_its_last_4_kb_and_spills_it_all() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let started = session.start("seq 1 100000").await;
        let path = started
            .content
            .split_once(". output: ")
            .map(|(_, path)| path.to_string())
            .expect("a spill path");
        let output = session.wait(serde_json::json!({ "id": 1 })).await;
        let text = output.content.as_ref();
        let mut expected = String::new();
        for n in 1..=100_000 {
            expected.push_str(&n.to_string());
            expected.push('\n');
        }
        assert!(text.starts_with("job 1: exit code 0 after "), "{text}");
        assert!(
            text.contains(&format!(
                "[new output: {} bytes, the last 4096 below; all output is in {path}]",
                expected.len()
            )),
            "{}",
            &text[..200]
        );
        assert!(text.ends_with("99999\n100000"), "the tail is missing");
        assert!(text.len() < SHOWN + 300, "{} bytes shown", text.len());
        let spilled = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(spilled == expected, "the spill differs");
    }

    #[tokio::test]
    async fn job_kill_needs_an_id_and_a_bad_until_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let output = session.wait(serde_json::json!({ "kill": true })).await;
        assert!(output.is_error);
        let output = session.wait(serde_json::json!({ "until": "(" })).await;
        assert!(output.is_error);
        assert!(
            output.content.starts_with("invalid until: "),
            "{}",
            output.content
        );
    }

    #[test]
    fn job_scan_joins_a_line_split_across_chunks() {
        let until = Regex::new("^ready$").unwrap();
        let mut carry = Vec::new();
        assert!(!scan_lines(&until, &mut carry, b"boot\nre"));
        assert_eq!(carry, b"re");
        assert!(scan_lines(&until, &mut carry, b"ady\r\nmore"));
    }
}

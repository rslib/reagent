//! `job`: wait on a job that `bash` started with `background`, read its new
//! output or kill it.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex_lite::Regex;
use serde::Deserialize;
use tokio::process::Child;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use reagent_agent::tool::{Marks, Tool, ToolOutput, parse_args};
use reagent_ai::ToolSpec;

use crate::bash::{self, CAP, CUT_AT, Drained, NOTE_ROOM, OnReap, Outcome, Sink, Spill};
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
/// The most bytes one result holds, as for a foreground `bash` result.
const MOST: usize = CUT_AT as usize;
/// The longest line on the other jobs, with its newline.
const OTHERS_ROOM: usize = 80;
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
    /// The id of the last job a result showed before the cap cut the rest.
    after: AtomicU32,
    /// Whether the pumps read the clock at each chunk, for the last output
    /// time a snapshot shows. Shared with every job, so it holds for the jobs
    /// that already run too.
    timed: Arc<AtomicBool>,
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
    #[cfg(test)]
    pub(crate) fn any(&self) -> bool {
        !self.lock().is_empty()
    }

    /// Whether [`MAX_LIVE`] jobs run, so a new one cannot start.
    pub(crate) fn full(&self) -> bool {
        running(&self.lock()) >= MAX_LIVE
    }

    /// Makes every job note when its last output came, which a snapshot
    /// shows as `last_output_ms`. Until a caller asks for it, no pump reads
    /// the clock.
    pub fn time_output(&self) {
        self.timed.store(true, Ordering::Relaxed);
    }

    /// Every job, in id order, as it stands now.
    ///
    /// The table lock is held only to copy the list, and each job's state
    /// lock only to read that job, so a caller on another thread never holds
    /// up the pump for more than one job.
    pub fn snapshot(&self) -> Vec<JobView> {
        let jobs: Vec<Arc<Job>> = self.lock().to_vec();
        jobs.iter().map(|job| job.view()).collect()
    }

    /// Takes over a started child: a pump task reads its output into the
    /// job's spill file and ring, and the table owns its process group.
    /// `command` is what the shell runs, and `early` is output the start
    /// already read. The mark kills the job when the result never reaches
    /// the model, so no job runs that the model does not know of.
    pub(crate) async fn start(
        &self,
        command: &str,
        child: Child,
        group: GroupGuard,
        pid: u32,
        early: Vec<u8>,
        life_ms: u64,
    ) -> Result<(String, Marks), String> {
        if self.full() {
            return Err(full_text());
        }
        let spill = bash::open_spill(&[]).await;
        let output = match (&spill, spill.path()) {
            (_, Some(path)) => path.display().to_string(),
            (Spill::Failed(error), None) => format!("not saved ({error})"),
            (_, None) => "not saved".into(),
        };
        let path = spill.path().map(PathBuf::from);
        let job = {
            let mut jobs = self.lock();
            if running(&jobs) >= MAX_LIVE {
                return Err(full_text());
            }
            let job = Arc::new(Job {
                id: jobs.len() as u32 + 1,
                command: command.into(),
                started: Instant::now(),
                started_ms: wall_ms(),
                timed: Arc::clone(&self.timed),
                path,
                group,
                state: Mutex::new(State::default()),
                spill: tokio::sync::Mutex::new(spill),
            });
            jobs.push(Arc::clone(&job));
            job
        };
        let text = format!("job {} started (pid {pid}). output: {output}", job.id);
        tokio::spawn(pump(
            child,
            Arc::clone(&job),
            Arc::clone(&self.changed),
            early,
            life_ms,
        ));
        let mut marks = Marks::default();
        marks.push(move |kept| {
            if !kept {
                job.stop(Stop::Kill);
                job.lock().end_shown = true;
            }
        });
        Ok((text, marks))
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

    /// The jobs a call with `id` waits on: that one, else every job that runs
    /// or whose end no result has shown, else the newest.
    fn targets(&self, id: Option<u32>) -> Result<Vec<Arc<Job>>, String> {
        let jobs = self.lock();
        if let Some(id) = id {
            return (id as usize)
                .checked_sub(1)
                .and_then(|at| jobs.get(at))
                .map(|job| vec![Arc::clone(job)])
                .ok_or_else(|| format!("unknown job {id}"));
        }
        let open: Vec<Arc<Job>> = jobs.iter().filter(|job| job.open()).cloned().collect();
        if !open.is_empty() {
            return Ok(open);
        }
        jobs.last()
            .map(|job| vec![Arc::clone(job)])
            .ok_or_else(|| "no job has started; start one with bash and background".into())
    }

    /// Writes the line on the jobs a result did not show: those that run,
    /// with those of them that have output no result has shown, and those
    /// whose end no result has shown.
    fn others(&self, shown: &[(&Arc<Job>, &Spill)], out: &mut String) {
        let (mut running, mut new, mut ended) = (0, 0, 0);
        for job in self
            .lock()
            .iter()
            .filter(|job| !shown.iter().any(|(other, _)| other.id == job.id))
        {
            let state = job.lock();
            if state.end_shown {
                continue;
            }
            if state.end.is_none() {
                running += 1;
                new += u32::from(state.total > state.shown);
            } else {
                ended += 1;
            }
        }
        if running + ended > 0 {
            out.push_str("\nother jobs: ");
        }
        let _ = match (running, new) {
            (0, _) => Ok(()),
            (running, 0) => write!(out, "{running} running"),
            (running, new) => write!(out, "{running} running ({new} not shown yet)"),
        };
        if running > 0 && ended > 0 {
            out.push_str(", ");
        }
        if ended > 0 {
            let _ = write!(out, "{ended} ended (not shown yet)");
        }
    }
}

impl Drop for JobTable {
    fn drop(&mut self) {
        for job in self.lock().iter() {
            job.group.kill();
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

/// Milliseconds since the Unix epoch.
// A copy of reagent_store::paths::now_ms, since store may depend on no other reagent crate.
fn wall_ms() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// The wall clock at `at`, from the wall clock `started_ms` read at
/// `started`: the monotonic time between them added to it, so a wall clock
/// that moves after the start does not move `at`.
fn wall_at(started_ms: u64, started: Instant, at: Instant) -> u64 {
    let ms = u64::try_from(at.duration_since(started).as_millis()).unwrap_or(u64::MAX);
    started_ms.saturating_add(ms)
}

/// One job as [`JobTable::snapshot`] read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobView {
    /// The id the `job` tool takes.
    pub id: u32,
    /// The command the shell runs.
    pub command: String,
    /// Whether the job still runs.
    pub running: bool,
    /// How it ended, as a `job` result says it, such as `exit code 3`;
    /// `None` while it runs.
    pub exit: Option<String>,
    /// When it started, in milliseconds since the Unix epoch.
    pub started_ms: u64,
    /// When its last output came, in milliseconds since the Unix epoch;
    /// `None` before its first byte.
    pub last_output_ms: Option<u64>,
    /// The spill file its start result named, `None` when none opened.
    pub output: Option<PathBuf>,
}

/// One job: its process group, its output and how it ended.
struct Job {
    id: u32,
    command: Box<str>,
    started: Instant,
    /// The wall clock at `started`, from which a view dates the last output.
    started_ms: u64,
    /// The spill file the start opened.
    path: Option<PathBuf>,
    /// The table's flag: whether [`Job::take`] notes the time of a chunk.
    timed: Arc<AtomicBool>,
    /// Shared by the pump, a kill and the table's drop.
    group: GroupGuard,
    state: Mutex<State>,
    /// The spill file that holds the whole output, shared so a `job` call can
    /// flush what the pump holds.
    spill: tokio::sync::Mutex<Spill>,
}

#[derive(Default)]
struct State {
    /// The last `CAP` to `2 * CAP` bytes of output.
    ring: Vec<u8>,
    total: u64,
    /// Output bytes the earlier `job` results covered.
    shown: u64,
    /// When the last chunk of output came.
    last: Option<Instant>,
    end: Option<End>,
    end_shown: bool,
    stop: Option<Stop>,
    /// The pattern a waiting call looks for in new lines, and whether a line
    /// matched that no result has shown.
    until: Option<Regex>,
    matched: bool,
    /// The partial last line, for a match split across reads.
    carry: Vec<u8>,
    /// Whether the ring's first byte is inside a line, as the ring dropped
    /// the bytes before it.
    front_cut: bool,
}

impl State {
    /// Takes one chunk of output into the ring and the `until` match, and
    /// says whether a line matched just now.
    fn take(&mut self, chunk: &[u8]) -> bool {
        self.total += chunk.len() as u64;
        if let Some(byte) = dropped_last(&self.ring, chunk) {
            self.front_cut = byte != b'\n';
        }
        bash::push_tail(&mut self.ring, chunk, CAP);
        let Some(until) = &self.until else {
            return false;
        };
        if self.matched {
            return false;
        }
        if scan_lines(until, &mut self.carry, chunk) {
            self.matched = true;
            return true;
        }
        false
    }

    /// Starts looking for `until`, first in what no result has shown yet
    /// and the ring still holds, from the start of the line an earlier result
    /// may have cut.
    fn watch(&mut self, until: &Regex) {
        self.carry.clear();
        let unseen = (self.total - self.shown).min(self.ring.len() as u64) as usize;
        let start = self.ring.len() - unseen;
        let line = match memchr::memrchr(b'\n', &self.ring[..start]) {
            Some(at) => at + 1,
            None => {
                // The ring lost the start of this line: a NUL stands for the
                // lost part, so a `^` followed by a literal cannot match inside
                // the line and the rest of the pattern still can. A pattern
                // that may match the NUL (`^.`, `\b`) can still match here.
                if self.front_cut {
                    self.carry.push(0);
                }
                0
            }
        };
        self.matched |= scan_lines(until, &mut self.carry, &self.ring[line..]);
        self.until = Some(until.clone());
    }
}

/// The byte just before the ring's new front when [`bash::push_tail`] with
/// [`CAP`] drops bytes to take `chunk`, else `None`.
fn dropped_last(ring: &[u8], chunk: &[u8]) -> Option<u8> {
    let combined = ring.len() + chunk.len();
    let kept = if chunk.len() >= CAP {
        CAP
    } else {
        combined.min(2 * CAP)
    };
    let dropped = combined - kept;
    if dropped == 0 {
        return None;
    }
    Some(if dropped <= ring.len() {
        ring[dropped - 1]
    } else {
        chunk[dropped - 1 - ring.len()]
    })
}

/// Who stopped a job.
#[derive(Clone, Copy)]
enum Stop {
    Kill,
    RunEnd,
}

struct End {
    outcome: Outcome,
    after: Duration,
}

/// Why a `job` call returned while its job still runs, for a job with no
/// match to show.
#[derive(Clone, Copy)]
enum Why {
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

    /// Whether the job runs or its end is still to show. A job whose start
    /// was dropped has its end marked shown while it still dies.
    fn open(&self) -> bool {
        !self.lock().end_shown
    }

    fn stop(&self, stop: Stop) {
        let mut state = self.lock();
        if state.end.is_none() {
            state.stop.get_or_insert(stop);
            self.group.kill();
        }
    }

    /// Takes one chunk of output into the ring and the `until` match.
    fn take(&self, chunk: &[u8], changed: &Notify) {
        // The clock is read before the lock, so the pump holds it no longer.
        let now = (!chunk.is_empty() && self.timed.load(Ordering::Relaxed)).then(Instant::now);
        let mut state = self.lock();
        if now.is_some() {
            state.last = now;
        }
        let matched = state.take(chunk);
        drop(state);
        if matched {
            changed.notify_waiters();
        }
    }

    /// The job as it stands now, read under its state lock.
    fn view(&self) -> JobView {
        let state = self.lock();
        let exit = state.end.as_ref().map(|end| {
            let mut text = String::new();
            end_text(&end.outcome, state.stop, &mut text);
            text
        });
        JobView {
            id: self.id,
            command: self.command.to_string(),
            running: state.end.is_none(),
            exit,
            started_ms: self.started_ms,
            last_output_ms: state
                .last
                .map(|at| wall_at(self.started_ms, self.started, at)),
            output: self.path.clone(),
        }
    }

    /// Records the end once the output is drained and the spill is shut.
    async fn finish(&self, drained: Drained) {
        self.spill.lock().await.close().await;
        self.lock().end = Some(End {
            outcome: drained.outcome,
            after: self.started.elapsed(),
        });
    }

    /// Starts looking for `until` in new output; see [`State::watch`]. A
    /// match an earlier call kept stays.
    fn watch(&self, until: &Regex) {
        self.lock().watch(until);
    }

    /// Stops looking for `until`. A match stays until a result shows the job.
    fn unwatch(&self) {
        let mut state = self.lock();
        state.until = None;
        state.carry = Vec::new();
    }

    /// Whether output came that no result has shown.
    fn has_new(&self) -> bool {
        let state = self.lock();
        state.total > state.shown
    }

    /// Whether a wait on this job may return now: it ended or a line matched.
    fn settled(&self) -> bool {
        let state = self.lock();
        state.end.is_some() || state.matched
    }

    /// Writes the result text to `out`, the state and the new output since
    /// the last result, and marks it shown, with a mark in `marks` that
    /// undoes this when the result never reaches the model. When `out` holds
    /// an earlier result and this one would take it past `most` bytes, it
    /// writes and marks nothing and returns false, so the next call shows
    /// it. `spill` is this job's, held so `total` counts no byte the spill
    /// has not seen.
    fn report(
        self: &Arc<Self>,
        spill: &Spill,
        why: Why,
        out: &mut String,
        most: usize,
        marks: &mut Marks,
    ) -> bool {
        let mut state = self.lock();
        let new = state.total - state.shown;
        let shown = (new.min(SHOWN as u64) as usize).min(state.ring.len());
        let text = bash::tail_text(&state.ring[state.ring.len() - shown..]);
        let mark = out.len();
        out.reserve(text.len() + NOTE_ROOM + OTHERS_ROOM + spill.path_len());
        if mark > 0 {
            out.push('\n');
        }
        let _ = write!(out, "job {}: ", self.id);
        match &state.end {
            Some(end) => {
                end_text(&end.outcome, state.stop, out);
                let _ = write!(out, " after {:.1} s", end.after.as_secs_f64());
            }
            None => {
                let prefix = match why {
                    _ if state.matched => "matched; ",
                    Why::WaitEnded => "wait ended; ",
                    Why::Now => "",
                };
                let running = self.started.elapsed().as_secs_f64();
                let _ = write!(out, "{prefix}running for {running:.1} s");
            }
        }
        out.push('\n');
        if new > shown as u64 {
            let _ = write!(out, "[new output: {new} bytes, the last {shown} below");
            spill.place(state.total, out);
            out.push_str("]\n");
        }
        if new == 0 {
            out.push_str("[no new output]");
        } else {
            out.push_str(text.strip_suffix('\n').unwrap_or(&text));
        }
        if mark > 0 && out.len() > most {
            out.truncate(mark);
            return false;
        }
        let before = Before {
            shown: state.shown,
            matched: state.matched,
            ended: state.end.is_some(),
            end_shown: state.end_shown,
        };
        state.shown = state.total;
        state.matched = false;
        state.end_shown |= before.ended;
        drop(state);
        let job = Arc::clone(self);
        marks.push(move |kept| job.settle(kept, &before));
        true
    }

    /// Keeps a report's marks once its result reached the model, else puts
    /// back what it marked shown, so the next call shows it again. `job` is
    /// not read-only, so reports of one job never overlap; a later report
    /// may still come before this one settles, as two calls in one codemode
    /// script do, which `min` and `|=` undo in any order.
    fn settle(&self, kept: bool, before: &Before) {
        let mut state = self.lock();
        if kept {
            if state.end_shown {
                state.ring = Vec::new();
            }
            return;
        }
        state.shown = state.shown.min(before.shown);
        state.matched |= before.matched;
        if before.ended {
            state.end_shown = before.end_shown;
        }
    }
}

/// What one report changed, to put back when its result is dropped.
struct Before {
    shown: u64,
    matched: bool,
    ended: bool,
    end_shown: bool,
}

fn end_text(outcome: &Outcome, stop: Option<Stop>, out: &mut String) {
    let _ = match (outcome, stop) {
        (Outcome::TimedOut(ms), _) => write!(out, "killed at its life cap of {ms} ms"),
        (Outcome::WaitFailed(error), _) => write!(out, "cannot wait for the job: {error}"),
        (Outcome::Exited(status), _) if status.code().is_some() => {
            write!(out, "exit code {}", status.code().unwrap_or_default())
        }
        (Outcome::Exited(_), Some(Stop::RunEnd)) => write!(out, "stopped at run end"),
        (Outcome::Exited(_), Some(Stop::Kill)) | (Outcome::Cancelled, _) => write!(out, "killed"),
        (Outcome::Exited(status), None) => match status.signal() {
            Some(signal) => write!(out, "killed by signal {signal}"),
            None => write!(out, "exit code unknown"),
        },
    };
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

/// A job's side of a drain: the ring, the `until` match and the spill.
struct Pump<'a> {
    job: &'a Job,
    changed: &'a Notify,
}

impl Sink for Pump<'_> {
    /// The spill takes the chunk before `total` counts it, both under the
    /// spill lock, so a report that holds the lock reads a `total` that the
    /// spill has seen all of.
    async fn push(&mut self, chunk: &[u8]) -> bool {
        let mut spill = self.job.spill.lock().await;
        spill.push(chunk).await;
        self.job.take(chunk, self.changed);
        spill.holds()
    }

    async fn flush(&mut self) {
        self.job.spill.lock().await.flush().await;
    }
}

/// Reads the job's pipes until both close after its shell ends, kills what
/// the shell left in its group, and kills the group at its life cap.
async fn pump(mut child: Child, job: Arc<Job>, changed: Arc<Notify>, early: Vec<u8>, life_ms: u64) {
    let mut sink = Pump {
        job: &job,
        changed: &changed,
    };
    if !early.is_empty() {
        sink.push(&early).await;
        sink.flush().await;
    }
    drop(early);
    let drained = bash::drain(
        &mut child,
        &job.group,
        &mut sink,
        OnReap::Kill,
        life_ms,
        None,
    )
    .await;
    job.finish(drained).await;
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
            let (text, marks) = self.reports(&targets, Why::Now, false).await;
            return ToolOutput::ok(text).with_marks(marks);
        }
        let wait = Duration::from_secs(args.wait_s.unwrap_or(DEFAULT_WAIT_S).min(MAX_WAIT_S));
        let watching = until.as_ref().map(|until| Watching::new(&targets, until));
        let deadline = Instant::now() + wait;
        let why = loop {
            let notified = self.table.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if wait.is_zero() || targets.iter().any(|job| job.settled()) {
                break Why::Now;
            }
            tokio::select! {
                () = &mut notified => {}
                () = sleep_until(deadline) => break Why::WaitEnded,
                () = cancel.cancelled() => break Why::Now,
            }
        };
        drop(watching);
        let (text, marks) = self.reports(&targets, why, args.id.is_none()).await;
        ToolOutput::ok(text).with_marks(marks)
    }

    /// The reports that fit in [`MOST`] bytes, then the line on the other
    /// jobs. The ends and matches of `targets` come first, then the running
    /// jobs with new output, else the first target. Each group is in id order
    /// from the job after the last one a cut result showed, so jobs that
    /// print take turns. Only a call with `rotate` moves that turn.
    ///
    /// Every wait comes before the first job is marked shown, so a call that
    /// is dropped shows nothing and marks nothing. The marks undo what the
    /// text marked shown when its result is dropped later.
    async fn reports(&self, targets: &[Arc<Job>], why: Why, rotate: bool) -> (String, Marks) {
        let mut spills = Vec::with_capacity(targets.len());
        // In the id order of `targets`, so two calls never wait on each other.
        for job in targets {
            let mut spill = job.spill.lock().await;
            spill.flush().await;
            spills.push(spill);
        }
        let after = self.table.after.load(Ordering::Relaxed);
        let mut order: Vec<(&Arc<Job>, &Spill)> = Vec::with_capacity(targets.len());
        let mut fresh = Vec::new();
        for (job, spill) in targets.iter().zip(spills.iter().map(|spill| &**spill)) {
            if job.settled() {
                order.push((job, spill));
            } else if job.has_new() {
                fresh.push((job, spill));
            }
        }
        order.sort_by_key(|(job, _)| job.id <= after);
        fresh.sort_by_key(|(job, _)| job.id <= after);
        order.append(&mut fresh);
        if order.is_empty() {
            order.push((&targets[0], &*spills[0]));
        }
        let mut out = String::new();
        let mut marks = Marks::default();
        let mut fit = 0;
        for (job, spill) in &order {
            if !job.report(spill, why, &mut out, MOST - OTHERS_ROOM, &mut marks) {
                break;
            }
            fit += 1;
        }
        let (shown, cut) = order.split_at(fit);
        if rotate {
            let last = match shown.last() {
                Some((job, _)) if !cut.is_empty() => job.id,
                _ => 0,
            };
            self.table.after.store(last, Ordering::Relaxed);
        }
        self.table.others(shown, &mut out);
        (out, marks)
    }
}

/// The `until` of one call on its jobs, taken off when the wait ends or the
/// loop drops the call: a pattern left behind would make a later call return
/// as matched.
struct Watching<'a> {
    jobs: &'a [Arc<Job>],
}

impl<'a> Watching<'a> {
    fn new(jobs: &'a [Arc<Job>], until: &Regex) -> Self {
        for job in jobs {
            job.watch(until);
        }
        Self { jobs }
    }
}

impl Drop for Watching<'_> {
    fn drop(&mut self) {
        for job in self.jobs {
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
                "id": { "type": "integer", "description": "Omit for any job." },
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

    /// A `job` call reaches only jobs this session's `bash` started, and an
    /// empty table reaches nothing: after a resume a wait on an old id must
    /// read `unknown job N`, not a refusal or an approval prompt.
    fn reaches_only_checked(&self) -> bool {
        true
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
    use std::path::PathBuf;

    use tokio::time::sleep;

    use super::*;
    use crate::bash::Bash;
    use crate::process_group::{self, gone, pids};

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

        /// Starts a job whose start result reaches the model.
        async fn start_with(&self, args: serde_json::Value) -> ToolOutput {
            let mut output = self
                .bash
                .run(&args.to_string(), &CancellationToken::new())
                .await;
            output.take_marks().keep();
            output
        }

        /// Runs a call whose result reaches the model, as the batch keeps it.
        async fn wait(&self, args: serde_json::Value) -> ToolOutput {
            let mut output = self
                .job
                .run(&args.to_string(), &CancellationToken::new())
                .await;
            output.take_marks().keep();
            output
        }
    }

    /// The spill file a start result names.
    fn spill_path_of(started: &ToolOutput) -> PathBuf {
        started
            .content
            .split_once(". output: ")
            .map(|(_, path)| PathBuf::from(path))
            .expect("a spill path")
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

    /// The ids of the jobs a result shows, in its order.
    fn ids_of(text: &str) -> Vec<u32> {
        text.lines()
            .filter_map(|line| line.strip_prefix("job "))
            .filter_map(|rest| rest.split_once(": "))
            .filter_map(|(id, _)| id.parse().ok())
            .collect()
    }

    /// Runs a call as the batch does: the call is polled first, and the batch
    /// drops it at the first wait after a cancel. `None` when it was dropped.
    async fn batch_run(
        session: &Session,
        args: &str,
        cancel: &CancellationToken,
    ) -> Option<ToolOutput> {
        tokio::select! {
            biased;
            mut output = session.job.run(args, cancel) => {
                output.take_marks().keep();
                Some(output)
            }
            () = cancel.cancelled() => None,
        }
    }

    /// Starts four jobs that end and a fifth that prints as much and then
    /// `ready`, and waits until all of it is printed. `seq 1 1000` prints 3893
    /// bytes, so the four ends fit in one result and job 5 does not.
    async fn four_ends_and_a_ready_job(session: &Session) {
        for _ in 0..4 {
            session.start("seq 1 1000").await;
        }
        session.start("seq 1 1000; echo ready; sleep 60").await;
        let jobs: Vec<Arc<Job>> = session.table.lock().to_vec();
        let all = 3893 + "ready\n".len() as u64;
        for _ in 0..500 {
            if jobs[..4].iter().all(|job| !job.running()) && jobs[4].lock().total == all {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert!(
            jobs[..4].iter().all(|job| !job.running()),
            "a job did not end"
        );
        assert_eq!(jobs[4].lock().total, all, "job 5 did not print it all");
    }

    /// Waits until `job` has printed `bytes` bytes.
    async fn printed(job: &Job, bytes: u64) {
        for _ in 0..500 {
            if job.lock().total >= bytes {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            job.lock().total,
            bytes,
            "job {} printed other bytes",
            job.id
        );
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

    /// A result the batch drops after the call ended, as a cancel while an
    /// after hook runs does, puts its output back, so the next call shows it.
    #[tokio::test]
    async fn job_a_dropped_result_shows_its_output_again() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("echo first-line").await;
        let dropped = session
            .job
            .run(r#"{"id":1,"wait_s":5}"#, &CancellationToken::new())
            .await;
        assert!(
            dropped.content.contains("first-line"),
            "{}",
            dropped.content
        );
        drop(dropped);
        let output = session.wait(serde_json::json!({ "id": 1 })).await;
        assert!(output.content.contains("first-line"), "{}", output.content);
        assert!(output.content.contains("exit code 0"), "{}", output.content);
        let again = session.wait(serde_json::json!({ "id": 1 })).await;
        assert!(
            again.content.contains("[no new output]"),
            "{}",
            again.content
        );
    }

    /// The undo of a report assumes no two reports of one job overlap, which
    /// holds while the batch runs `job` calls in reply order.
    #[test]
    fn job_is_not_read_only() {
        assert!(!JobTool::new(Arc::new(JobTable::new())).read_only());
    }

    /// A dropped report of an end an earlier kept result showed leaves that
    /// end shown, so no later call shows it again.
    #[tokio::test]
    async fn job_a_dropped_result_keeps_an_end_shown_before() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("echo done").await;
        let ended = session.wait(serde_json::json!({ "id": 1 })).await;
        assert!(ended.content.contains("exit code 0"), "{}", ended.content);
        session.start("sleep 60").await;
        let dropped = session
            .job
            .run(r#"{"id":1,"wait_s":0}"#, &CancellationToken::new())
            .await;
        drop(dropped);
        let output = session.wait(serde_json::json!({ "wait_s": 0 })).await;
        assert!(output.content.starts_with("job 2: "), "{}", output.content);
        assert!(
            !output.content.contains("not shown yet"),
            "{}",
            output.content
        );
        session.table.stop_all().await;
    }

    /// A start whose result never reaches the model, as a cancelled call's
    /// under a plugin hook or in codemode, kills its job and shows it nowhere.
    #[tokio::test]
    async fn job_a_dropped_start_kills_its_job() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let dropped = session
            .bash
            .run(
                r#"{"command":"sleep 60","background":true}"#,
                &CancellationToken::new(),
            )
            .await;
        assert!(
            dropped.content.starts_with("job 1 started"),
            "{}",
            dropped.content
        );
        drop(dropped);
        // Before the killed job ends, too.
        session.start("sleep 60").await;
        let output = session.wait(serde_json::json!({ "wait_s": 0 })).await;
        assert!(output.content.starts_with("job 2: "), "{}", output.content);
        assert!(!output.content.contains("other jobs"), "{}", output.content);
        let job = Arc::clone(&session.table.lock()[0]);
        session
            .table
            .wait_end(&job, Instant::now() + STOP_WAIT)
            .await;
        assert!(!job.running(), "the dropped start left its job running");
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
        let child = pids(tmp.path()).await;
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
        let child = pids(tmp.path()).await;
        assert_eq!(child.len(), 1, "the child pid was not written");
        let output = session.wait(serde_json::json!({ "id": 1 })).await;
        let text = output.content.as_ref();
        let first = text.lines().next().unwrap_or_default();
        assert!(first.starts_with("job 1: exit code 0 after "), "{text}");
        // A group that holds only a zombie takes the kill too, so the text
        // cannot tell whether a process was left running.
        assert!(first.ends_with(" s"), "{text}");
        assert!(gone(child[0]).await, "a child outlived the job's shell");
    }

    /// A match that the cap cuts from one result keeps its flag and its
    /// output, so the next result shows it as matched.
    #[tokio::test]
    async fn job_a_match_the_cap_cut_shows_in_the_next_result() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        four_ends_and_a_ready_job(&session).await;
        let first = session
            .wait(serde_json::json!({ "until": "^ready$", "wait_s": 10 }))
            .await;
        let text = first.content.as_ref();
        for id in 1..=4 {
            assert!(
                text.contains(&format!("job {id}: exit code 0 after ")),
                "{text}"
            );
        }
        assert!(!text.contains("job 5: "), "{text}");
        assert!(
            text.ends_with("\nother jobs: 1 running (1 not shown yet)"),
            "{text}"
        );
        let next = session.wait(serde_json::json!({ "wait_s": 0 })).await;
        let text = next.content.as_ref();
        assert!(text.starts_with("job 5: matched; running for "), "{text}");
        assert!(text.ends_with("\n1000\nready"), "{text}");
        session.table.stop_all().await;
    }

    /// A kept match shows once: later waits wait again.
    #[tokio::test]
    async fn job_a_kept_match_shows_once() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        four_ends_and_a_ready_job(&session).await;
        let first = session
            .wait(serde_json::json!({ "until": "^ready$", "wait_s": 10 }))
            .await;
        assert!(!first.content.contains("job 5: "), "{}", first.content);
        let second = session.wait(serde_json::json!({ "wait_s": 0 })).await;
        assert!(
            second.content.starts_with("job 5: matched; running for "),
            "{}",
            second.content
        );
        let mut lines = Vec::new();
        for args in [
            serde_json::json!({ "wait_s": 1 }),
            serde_json::json!({ "id": 5, "wait_s": 1 }),
            serde_json::json!({ "until": "^never$", "wait_s": 1 }),
        ] {
            let begun = std::time::Instant::now();
            let output = session.wait(args).await;
            lines.push((begun.elapsed(), output.content.to_string()));
        }
        session.table.stop_all().await;
        for (waited, text) in &lines {
            assert!(
                *waited >= Duration::from_secs(1) && text.contains("wait ended"),
                "a shown match came back: {waited:?} {text}"
            );
        }
    }

    /// A kept match stays when the next call watches for another pattern.
    #[tokio::test]
    async fn job_a_kept_match_stays_under_another_until() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        four_ends_and_a_ready_job(&session).await;
        let first = session
            .wait(serde_json::json!({ "until": "^ready$", "wait_s": 10 }))
            .await;
        assert!(!first.content.contains("job 5: "), "{}", first.content);
        let second = session
            .wait(serde_json::json!({ "until": "^never$", "wait_s": 2 }))
            .await;
        session.table.stop_all().await;
        assert!(
            second.content.starts_with("job 5: matched; running for "),
            "{}",
            &second.content[..second.content.len().min(60)]
        );
    }

    /// A kept match stays when a call with `until` is dropped before its
    /// result, here while it waits for the spill that a pump holds.
    #[tokio::test]
    async fn job_a_dropped_until_call_keeps_a_kept_match() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        four_ends_and_a_ready_job(&session).await;
        let first = session
            .wait(serde_json::json!({ "until": "^ready$", "wait_s": 10 }))
            .await;
        assert!(!first.content.contains("job 5: "), "{}", first.content);
        let fifth = Arc::clone(&session.table.lock()[4]);
        let held = fifth.spill.lock().await;
        let cancel = CancellationToken::new();
        let call = session
            .job
            .run(r#"{"until":"^never$","wait_s":10}"#, &cancel);
        let dropped = tokio::time::timeout(Duration::from_millis(100), call).await;
        assert!(dropped.is_err(), "the call did not wait for the spill");
        drop(held);
        let next = session.wait(serde_json::json!({ "wait_s": 0 })).await;
        session.table.stop_all().await;
        assert!(
            next.content.starts_with("job 5: matched; running for "),
            "{}",
            &next.content[..next.content.len().min(60)]
        );
    }

    /// A call that the batch drops after a cancel marks nothing shown, so the
    /// output it did not show comes in the next result.
    #[tokio::test]
    async fn job_a_dropped_call_loses_no_output() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("echo listening; sleep 60").await;
        session
            .start("while :; do echo tick; sleep 0.005; done")
            .await;
        let first = Arc::clone(&session.table.lock()[0]);
        printed(&first, "listening\n".len() as u64).await;
        // Held as a writing pump would, so the call waits at the report.
        let second = Arc::clone(&session.table.lock()[1]);
        let held = second.spill.lock().await;
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(200)).await;
            trigger.cancel();
        });
        let dropped = batch_run(&session, r#"{"wait_s":30}"#, &cancel).await;
        assert!(dropped.is_none(), "the call was not dropped");
        drop(held);
        let next = session
            .wait(serde_json::json!({ "id": 1, "wait_s": 0 }))
            .await;
        session.table.stop_all().await;
        let shown: usize = dropped
            .iter()
            .chain([&next])
            .map(|output| output.content.matches("listening").count())
            .sum();
        assert_eq!(
            shown,
            1,
            "dropped: {:?}, next: {}",
            dropped.map(|output| output.content),
            next.content
        );
    }

    /// Pushes `lines` of 100 bytes each, then `rest` bytes of one more line
    /// that ends with a newline, in small reads as a pump takes them.
    fn push_lines(state: &mut State, lines: usize, rest: usize) {
        let line = format!("{}\n", "x".repeat(99));
        for _ in 0..lines {
            state.take(line.as_bytes());
        }
        if rest > 0 {
            state.take(format!("{}\n", "x".repeat(rest - 1)).as_bytes());
        }
    }

    /// `front_cut` says whether the ring starts inside a line, for reads of
    /// every size, as the whole stream shows.
    #[test]
    fn job_ring_front_cut_agrees_with_the_stream() {
        for sizes in [
            &[1_usize, 7, 100][..],
            &[CAP - 1, 3, CAP + 5],
            &[CAP, 1],
            &[2 * CAP + 3, 9, 4000],
            &[5000, 5000, 5000, 5000],
        ] {
            let mut state = State::default();
            let mut stream = Vec::new();
            for round in 0..40 {
                let size = sizes[round % sizes.len()];
                let chunk: Vec<u8> = (0..size)
                    .map(|at| if (at + round) % 37 == 0 { b'\n' } else { b'x' })
                    .collect();
                state.take(&chunk);
                stream.extend_from_slice(&chunk);
                assert_eq!(stream.len() as u64, state.total);
                assert!(stream.ends_with(&state.ring));
                let front = stream.len() - state.ring.len();
                let cut = front > 0 && stream[front - 1] != b'\n';
                if front > 0 {
                    assert_eq!(state.front_cut, cut, "sizes {sizes:?}, round {round}");
                }
            }
        }
    }

    /// The ring dropped `not_` from the line `not_ready`, so `^ready$` must
    /// not match what is left, and `ready` still does.
    #[test]
    fn job_a_cut_ring_front_invents_no_match() {
        let anchored = Regex::new("^ready$").unwrap();
        let plain = Regex::new("ready$").unwrap();
        let mut state = State::default();
        state.take(b"not_ready\n");
        push_lines(&mut state, 163, 78);
        assert!(state.ring.starts_with(b"ready\n"), "the front is mid-line");
        state.watch(&anchored);
        assert!(!state.matched);
        // The same ring with all but the line's last part shown.
        state.shown = state.total - state.ring.len() as u64 + 2;
        state.watch(&anchored);
        assert!(!state.matched);
        state.watch(&plain);
        assert!(state.matched, "the line does end in ready");
    }

    /// A ring that dropped a whole line starts at a line, so a match on its
    /// first line counts.
    #[test]
    fn job_a_ring_front_at_a_line_start_keeps_its_match() {
        let until = Regex::new("^ready$").unwrap();
        let mut state = State::default();
        state.take(b"abc\n");
        state.take(b"ready\n");
        push_lines(&mut state, 163, 78);
        assert!(state.ring.starts_with(b"ready\n"), "{:?}", &state.ring[..8]);
        assert!(!state.front_cut);
        state.shown = state.total - state.ring.len() as u64 + 2;
        state.watch(&until);
        assert!(state.matched);
    }

    /// A ring that holds only the middle of one long line: the line's end is
    /// tested as the end of that line, never as a line of its own.
    #[test]
    fn job_a_long_cut_line_is_tested_as_one_line() {
        let mut state = State::default();
        for _ in 0..300 {
            state.take(&[b'x'; 100]);
        }
        assert!(state.front_cut);
        state.shown = state.total;
        state.watch(&Regex::new("^ready$").unwrap());
        assert!(!state.take(b"ready\n"), "the end of the long line");
        assert!(state.take(b"ready\n"), "a whole line");
        state.matched = false;
        for _ in 0..300 {
            state.take(&[b'x'; 100]);
        }
        state.shown = state.total;
        state.watch(&Regex::new("ready$").unwrap());
        assert!(state.take(b"ready\n"), "the long line ends in ready");
    }

    /// A line an earlier result split joins its shown part, so `until`
    /// matches the whole line and never its new part alone, whether that part
    /// came before the call or while it waits.
    #[tokio::test]
    async fn job_until_joins_a_line_an_earlier_result_split() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let cases = [
            ("^ready$", false, true),
            ("^ady$", false, false),
            ("^ready$", true, true),
            ("^ady$", true, false),
        ];
        for (at, (until, during, matches)) in cases.into_iter().enumerate() {
            let id = at + 1;
            session
                .start(&format!(
                    "printf re; while [ ! -e go{id} ]; do sleep 0.01; done; printf 'ady\\n'; sleep 60"
                ))
                .await;
            let job = Arc::clone(&session.table.lock()[at]);
            printed(&job, 2).await;
            let shown = session
                .wait(serde_json::json!({ "id": id, "wait_s": 0 }))
                .await;
            assert_eq!(
                shown.content.lines().nth(1),
                Some("re"),
                "{}",
                shown.content
            );
            let go = tokio::fs::write(tmp.path().join(format!("go{id}")), "");
            let call = session.wait(serde_json::json!({ "id": id, "until": until, "wait_s": 1 }));
            let output = if during {
                let (output, written) = tokio::join!(call, async {
                    sleep(Duration::from_millis(200)).await;
                    go.await
                });
                written.unwrap();
                output
            } else {
                go.await.unwrap();
                printed(&job, 6).await;
                call.await
            };
            assert_eq!(
                output.content.starts_with(&format!("job {id}: matched; ")),
                matches,
                "{until}, rest during the call: {during}: {}",
                output.content
            );
        }
        session.table.stop_all().await;
    }

    /// Jobs that all print take turns under the cap, so lower ids that print
    /// too never hold a higher id back.
    #[tokio::test]
    async fn job_every_printing_job_shows_within_a_few_results() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        for _ in 0..MAX_LIVE {
            session
                .start("while :; do seq 1 1000; sleep 0.05; done")
                .await;
        }
        let mut seen = [false; MAX_LIVE];
        for call in 0..4 {
            sleep(Duration::from_millis(200)).await;
            let output = session.wait(serde_json::json!({ "wait_s": 0 })).await;
            let text = output.content.as_ref();
            assert!(text.len() <= MOST, "{} bytes, over {MOST}", text.len());
            if call == 0 {
                let others = text.lines().last().unwrap_or_default();
                assert!(others.ends_with(" not shown yet)"), "{others}");
            }
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("job ")
                    && let Some((id, _)) = rest.split_once(": running for ")
                {
                    seen[id.parse::<usize>().expect("a job id") - 1] = true;
                }
            }
        }
        assert!(seen.iter().all(|seen| *seen), "ids not shown: {seen:?}");
        session.table.stop_all().await;
    }

    /// A call on one id leaves the turns of the calls with no id as they are.
    #[tokio::test]
    async fn job_a_call_on_one_id_keeps_the_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        for _ in 0..MAX_LIVE {
            session
                .start("while :; do seq 1 1000; sleep 0.05; done")
                .await;
        }
        let mut seen = [false; MAX_LIVE];
        for _ in 0..4 {
            sleep(Duration::from_millis(200)).await;
            let all = session.wait(serde_json::json!({ "wait_s": 0 })).await;
            for id in ids_of(&all.content) {
                seen[id as usize - 1] = true;
            }
            session
                .wait(serde_json::json!({ "id": 1, "wait_s": 0 }))
                .await;
        }
        session.table.stop_all().await;
        assert!(seen.iter().all(|seen| *seen), "ids not shown: {seen:?}");
    }

    /// A result with no id that fits after a cut one is in id order.
    #[tokio::test]
    async fn job_a_result_that_fits_after_a_cut_is_in_id_order() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session
            .start("while [ ! -e go ]; do sleep 0.01; done; echo one; sleep 60")
            .await;
        for _ in 0..5 {
            session.start("seq 1 1000").await;
        }
        let jobs: Vec<Arc<Job>> = session.table.lock().to_vec();
        for job in &jobs[1..] {
            printed(job, 3893).await;
        }
        for _ in 0..500 {
            if jobs[1..].iter().all(|job| !job.running()) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        let cut = session.wait(serde_json::json!({ "wait_s": 0 })).await;
        assert_eq!(ids_of(&cut.content), [2, 3, 4, 5], "{}", cut.content);
        let rest = session.wait(serde_json::json!({ "wait_s": 0 })).await;
        assert_eq!(ids_of(&rest.content), [6], "{}", rest.content);
        session.start("echo seven; sleep 60").await;
        tokio::fs::write(tmp.path().join("go"), "").await.unwrap();
        printed(&jobs[0], "one\n".len() as u64).await;
        let seventh = Arc::clone(&session.table.lock()[6]);
        printed(&seventh, "seven\n".len() as u64).await;
        let both = session.wait(serde_json::json!({ "wait_s": 0 })).await;
        session.table.stop_all().await;
        assert_eq!(ids_of(&both.content), [1, 7], "{}", both.content);
    }

    /// The spill of a running job holds every byte under its cap, so the
    /// note never says the file holds only the first part.
    #[tokio::test]
    async fn job_a_running_job_under_the_spill_cap_never_reads_as_cut() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("while :; do seq 1 1000; done").await;
        for _ in 0..40 {
            sleep(Duration::from_millis(10)).await;
            let output = session
                .wait(serde_json::json!({ "id": 1, "wait_s": 0 }))
                .await;
            let note = output.content.lines().nth(1).unwrap_or_default();
            assert!(!note.contains("the first"), "{note}");
        }
        session.table.stop_all().await;
    }

    /// Output that comes in small chunks reaches the spill file in one write
    /// per quiet spell, not one per chunk.
    #[tokio::test]
    async fn job_spill_writes_once_per_quiet_spell_not_per_chunk() {
        const CHUNKS: u64 = 100;
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let begun = std::time::Instant::now();
        session
            .start(&format!(
                "for i in $(seq 1 {CHUNKS}); do echo $i; sleep 0.01; done; echo done; sleep 60"
            ))
            .await;
        let output = session
            .wait(serde_json::json!({ "id": 1, "until": "^done$", "wait_s": 60 }))
            .await;
        let elapsed = begun.elapsed();
        assert!(
            output.content.starts_with("job 1: matched; "),
            "{}",
            output.content
        );
        let job = Arc::clone(&session.table.lock()[0]);
        let writes = job.spill.lock().await.writes();
        // 15 measured on macOS arm64, one per quiet spell. A flush that never
        // comes gives 1 and a flush per chunk 101, whatever the run's length.
        let (least, most) = (3, CHUNKS / 2);
        eprintln!("spill writes: {writes} for {CHUNKS} chunks in {elapsed:?}");
        assert!(
            (least..=most).contains(&writes),
            "{writes} spill writes for {CHUNKS} chunks in {elapsed:?}, not in {least}..={most}"
        );
        session.table.stop_all().await;
    }

    /// One result stays within the cap of a foreground result. A wait with no
    /// id shows the ends that fit in id order and counts the rest as not shown
    /// yet, so the next waits show them.
    #[tokio::test]
    async fn job_one_result_stays_within_the_cap_and_the_next_show_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        for _ in 0..MAX_LIVE {
            session.start("seq 1 2000").await;
        }
        let jobs: Vec<Arc<Job>> = session.table.lock().to_vec();
        for _ in 0..500 {
            if jobs.iter().all(|job| !job.running()) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert!(jobs.iter().all(|job| !job.running()), "a job did not end");
        let mut shown = Vec::new();
        let mut calls = 0;
        loop {
            let output = session.wait(serde_json::json!({ "wait_s": 0 })).await;
            let text = output.content.as_ref();
            calls += 1;
            assert!(
                text.len() <= MOST,
                "{} bytes in one result, over {MOST}",
                text.len()
            );
            let before = shown.len();
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("job ")
                    && let Some((id, _)) = rest.split_once(": exit code 0 after ")
                {
                    shown.push(id.parse::<u32>().expect("a job id"));
                }
            }
            assert_eq!(
                text.matches("\n1999\n2000").count(),
                shown.len() - before,
                "{text}"
            );
            if !text.contains("not shown yet") {
                break;
            }
            assert!(calls < 8, "{text}");
        }
        assert!(calls > 1, "every end fit in one result");
        assert_eq!(shown, (1..=MAX_LIVE as u32).collect::<Vec<_>>());
    }

    /// The file the start names fills while the job runs, not only when a
    /// `job` call or the job's end flushes it.
    #[tokio::test]
    async fn job_spill_file_fills_while_the_job_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let started = session.start("echo listening; sleep 60").await;
        let path = spill_path_of(&started);
        let mut spilled = String::new();
        for _ in 0..200 {
            spilled = tokio::fs::read_to_string(&path).await.unwrap_or_default();
            if !spilled.is_empty() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(spilled, "listening\n");
        session.table.stop_all().await;
    }

    /// The table cannot tell a restart from an id it never gave, so the
    /// text claims neither.
    #[tokio::test]
    async fn job_unknown_id_is_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let output = session.wait(serde_json::json!({ "id": 3 })).await;
        assert!(output.is_error);
        assert_eq!(output.content.as_ref(), "unknown job 3");
        session.start("exit 0").await;
        let output = session.wait(serde_json::json!({ "id": 2 })).await;
        assert_eq!(output.content.as_ref(), "unknown job 2");
        let session = self::session(&tmp);
        let none = session.wait(serde_json::json!({})).await;
        assert!(none.is_error);
        assert!(
            none.content.starts_with("no job has started"),
            "{}",
            none.content
        );
    }

    /// After a resume the table is empty, and a wait on an old id still
    /// reaches the tool under default deny: the model reads `unknown job N`,
    /// not a refusal or an approval prompt.
    #[tokio::test]
    async fn job_default_deny_lets_a_wait_on_an_empty_table_run() {
        use reagent_agent::guard::{Guard, Verdict};
        use reagent_config::permissions::{Lists, Rules};
        use reagent_config::{Layer, Settings};

        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        let layer = Layer {
            path: tmp.path().join("config.toml"),
            settings: Settings {
                permissions: Lists {
                    allow: vec!["Bash(git:*)".into()],
                    default: Some("deny".into()),
                    ..Lists::default()
                },
                ..Settings::default()
            },
        };
        let guard = Guard::new(Rules::from_layers(&[layer], tmp.path(), None).unwrap());
        let args = r#"{"id":3}"#;
        assert!(matches!(
            guard.check(&session.job, NAME, args),
            Verdict::Run
        ));
        let output = session.job.run(args, &CancellationToken::new()).await;
        assert_eq!(output.content.as_ref(), "unknown job 3");
    }

    /// A wait with no id shows a job that ended and whose end no result has
    /// shown, though another job still runs.
    #[tokio::test]
    async fn job_without_an_id_shows_an_end_no_result_showed() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("sleep 60").await;
        session.start("echo built; exit 7").await;
        let second = Arc::clone(&session.table.lock()[1]);
        for _ in 0..500 {
            if !second.running() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert!(!second.running(), "job 2 did not end");
        let begun = std::time::Instant::now();
        let output = session.wait(serde_json::json!({ "wait_s": 2 })).await;
        let text = output.content.as_ref();
        assert!(begun.elapsed() < Duration::from_secs(1), "{text}");
        assert!(text.starts_with("job 2: exit code 7 after "), "{text}");
        assert!(text.ends_with("\nbuilt\nother jobs: 1 running"), "{text}");
        session.table.stop_all().await;
    }

    /// Every end no result has shown comes in one wait with no id, and a wait
    /// on one id counts the other ends it did not show.
    #[tokio::test]
    async fn job_without_an_id_shows_every_end_no_result_showed() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("sleep 60").await;
        session.start("echo two; exit 2").await;
        session.start("echo three; exit 3").await;
        let ended: Vec<Arc<Job>> = session.table.lock()[1..].to_vec();
        for _ in 0..500 {
            if ended.iter().all(|job| !job.running()) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        let one = session
            .wait(serde_json::json!({ "id": 1, "wait_s": 0 }))
            .await;
        assert!(
            one.content
                .ends_with("\n[no new output]\nother jobs: 2 ended (not shown yet)"),
            "{}",
            one.content
        );
        session.start("sleep 60").await;
        let four = session
            .wait(serde_json::json!({ "id": 4, "wait_s": 0 }))
            .await;
        assert!(
            four.content
                .ends_with("\nother jobs: 1 running, 2 ended (not shown yet)"),
            "{}",
            four.content
        );
        let output = session.wait(serde_json::json!({ "wait_s": 2 })).await;
        let text = output.content.as_ref();
        let two = text.find("job 2: exit code 2 after ").expect(text);
        let three = text.find("\njob 3: exit code 3 after ").expect(text);
        assert!(two == 0 && two < three, "{text}");
        assert!(text.contains("\ntwo\n"), "{text}");
        assert!(text.ends_with("\nthree\nother jobs: 2 running"), "{text}");
        let again = session.wait(serde_json::json!({ "wait_s": 0 })).await;
        assert!(
            again.content.starts_with("job 1: running for "),
            "{}",
            again.content
        );
        session.table.stop_all().await;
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
        let path = spill_path_of(&started);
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
                "[new output: {} bytes, the last 4096 below; full output in {}]",
                expected.len(),
                path.display()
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

    #[tokio::test]
    async fn job_snapshot_of_an_empty_table_is_empty() {
        assert!(JobTable::new().snapshot().is_empty());
    }

    #[tokio::test]
    async fn job_snapshot_shows_a_running_job_and_its_last_output() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.table.time_output();
        let started = session.start("echo hi; sleep 60").await;
        let job = Arc::clone(&session.table.lock()[0]);
        printed(&job, 3).await;
        let views = session.table.snapshot();
        assert_eq!(views.len(), 1, "{views:?}");
        let view = &views[0];
        assert_eq!(view.id, 1);
        assert_eq!(view.command, "echo hi; sleep 60");
        assert!(view.running, "{view:?}");
        assert_eq!(view.exit, None);
        let last = view.last_output_ms.expect("no last output");
        assert!(last >= view.started_ms, "{view:?}");
        assert_eq!(view.output, Some(spill_path_of(&started)));
        session.table.stop_all().await;
    }

    #[tokio::test]
    async fn job_snapshot_reads_no_clock_until_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("echo hi; sleep 0.3; echo hi; sleep 60").await;
        let job = Arc::clone(&session.table.lock()[0]);
        printed(&job, 3).await;
        assert_eq!(session.table.snapshot()[0].last_output_ms, None);
        // Timing asked for later holds for a job that already runs.
        session.table.time_output();
        printed(&job, 6).await;
        assert!(session.table.snapshot()[0].last_output_ms.is_some());
        session.table.stop_all().await;
    }

    #[test]
    fn job_wall_at_adds_the_monotonic_time_since_the_start() {
        let started = Instant::now();
        assert_eq!(wall_at(1_000, started, started), 1_000);
        let at = started + Duration::from_millis(1_500);
        assert_eq!(wall_at(1_000, started, at), 2_500);
        assert_eq!(wall_at(u64::MAX - 1, started, at), u64::MAX);
    }

    #[tokio::test]
    async fn job_snapshot_shows_a_finished_job_with_its_exit_text() {
        let tmp = tempfile::tempdir().unwrap();
        let session = session(&tmp);
        session.start("exit 3").await;
        session.wait(serde_json::json!({ "id": 1 })).await;
        let views = session.table.snapshot();
        let view = &views[0];
        assert!(!view.running, "{view:?}");
        assert_eq!(view.exit.as_deref(), Some("exit code 3"));
        assert_eq!(view.last_output_ms, None, "{view:?}");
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

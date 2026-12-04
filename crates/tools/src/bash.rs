//! `bash`: run a shell command with a timeout, capping the output the model
//! sees while spilling the full output to a file when it is large.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;

use reagent_agent::tool::{EffectClass, Object, Reroute, Tool, ToolOutput, parse_args};
use reagent_ai::ToolSpec;

use crate::job::{self, JobTable};
use crate::process_group::{self, GroupGuard};
use crate::spill;

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
/// A background job's life cap when the call names none, and its most.
const DEFAULT_LIFE_MS: u64 = 1_800_000;
const MAX_LIFE_MS: u64 = 7_200_000;
/// Bytes kept in each of the model-facing head and tail.
pub(crate) const CAP: usize = 8 * 1024;
/// Output up to this size is shown whole and not spilled.
pub(crate) const CUT_AT: u64 = 2 * CAP as u64;
/// Room for the lines a result puts around its output, besides the spill
/// path, so the result is built in one block.
pub(crate) const NOTE_ROOM: usize = 256;
/// The spill file stops growing here, so `yes` cannot fill the disk.
pub(crate) const SPILL_CAP: u64 = 64 * 1024 * 1024;
/// Bytes read from a pipe at once, and the spill buffer's size, so a large
/// output costs one read and one write per buffer, not per 4 KB. A full
/// buffer is written, never a partial one, so the file sees one write per
/// `BUF` bytes whatever sizes the pipes hand over.
pub(crate) const BUF: usize = 64 * 1024;
/// How long to keep reading after the shell ends. A background child that
/// holds the pipe open would otherwise block the call until it exits.
pub(crate) const GRACE: Duration = Duration::from_millis(250);
/// Settings that stop common tools from waiting for a person: pagers,
/// credential prompts, editors and package-manager dialogs.
const NON_INTERACTIVE: [(&str, &str); 7] = [
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("MANPAGER", "cat"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "never"),
    ("GIT_EDITOR", "true"),
    ("DEBIAN_FRONTEND", "noninteractive"),
];

/// Arguments for one `bash` call.
#[derive(Debug, Deserialize)]
pub struct Args<'a> {
    #[serde(borrow)]
    command: Cow<'a, str>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    background: bool,
}

/// Why a command ended.
pub(crate) enum Outcome {
    Exited(ExitStatus),
    WaitFailed(io::Error),
    TimedOut(u64),
    Cancelled,
}

impl Outcome {
    fn summary(&self) -> String {
        match self {
            Outcome::Exited(status) => match (status.code(), status.signal()) {
                (Some(code), _) => format!("exit code: {code}"),
                (None, Some(signal)) => format!("killed by signal {signal}"),
                (None, None) => "exit code: unknown".into(),
            },
            Outcome::WaitFailed(error) => format!("cannot wait for the command: {error}"),
            Outcome::TimedOut(ms) => format!("timed out after {ms} ms; the command was killed"),
            Outcome::Cancelled => "cancelled; the command was killed".into(),
        }
    }
}

const UNAVAILABLE: &str = "reagent: sandbox unavailable: ";
/// The exit code with which a launcher says it could not start.
const UNAVAILABLE_CODE: i32 = 125;
/// The object's field for the spill file that holds a cut output.
const FULL_OUTPUT_PATH: &str = "full_output_path";
/// The line the text gets when a background process outlives the shell.
const PIPE_HELD: &str =
    "[a background process still holds the output pipe; its later output is not shown]\n";

/// What the bash tool does when the sandbox helper reports it cannot start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// Run this and later commands without the helper, warning once on stderr.
    Auto,
    /// Refuse the command.
    Required,
}

/// A program that runs `bash -c <command>` for the tool, such as the sandbox helper.
#[derive(Debug, Clone)]
pub struct Launcher {
    /// The program to start in place of bash.
    pub program: PathBuf,
    /// Arguments placed before `-- bash -c <command>`.
    pub args: Vec<String>,
    /// What to do when the launcher cannot start.
    pub fallback: Fallback,
}

/// Runs a `bash -c` command (`sh -c` when bash is missing) with a hard
/// timeout and output capping.
#[derive(Debug)]
pub struct Bash {
    spec: ToolSpec,
    working_dir: PathBuf,
    launcher: Option<Launcher>,
    disabled: AtomicBool,
    /// Whether a plain file read runs as a `read` call; see [`crate::bash_read`].
    reads: bool,
    /// Where a `background` call starts its job, when the session has jobs.
    jobs: Option<Arc<JobTable>>,
    /// The writes that reached the spill file of the last call. A test shows
    /// that the buffering costs one write per `BUF` bytes.
    #[cfg(test)]
    spill_writes: AtomicU64,
}

impl Bash {
    /// Builds the tool for the given working directory.
    pub fn new(working_dir: impl Into<PathBuf>) -> Self {
        Self {
            spec: spec(),
            working_dir: working_dir.into(),
            launcher: None,
            disabled: AtomicBool::new(false),
            reads: true,
            jobs: None,
            #[cfg(test)]
            spill_writes: AtomicU64::new(0),
        }
    }

    /// Starts a `background` call as a job in `jobs`, which the session's
    /// `job` tool shares, and offers `background` in the spec.
    pub fn with_jobs(mut self, jobs: Arc<JobTable>) -> Self {
        self.spec = spec_with_jobs();
        self.jobs = Some(jobs);
        self
    }

    /// The table a call starts its job in: `None` for a foreground call.
    fn job_table(&self, args: &Args<'_>) -> Option<&JobTable> {
        self.jobs.as_deref().filter(|_| args.background)
    }

    /// The call's timeout, which for a job is its life cap.
    fn timeout_ms(&self, args: &Args<'_>) -> u64 {
        match self.job_table(args) {
            Some(_) => args
                .timeout_ms
                .unwrap_or(DEFAULT_LIFE_MS)
                .clamp(1, MAX_LIFE_MS),
            None => args
                .timeout_ms
                .unwrap_or(DEFAULT_TIMEOUT_MS)
                .clamp(1, MAX_TIMEOUT_MS),
        }
    }

    /// Turns the running of plain file reads as `read` calls on or off.
    pub fn with_reads(mut self, reads: bool) -> Self {
        self.reads = reads;
        self
    }

    /// Runs commands through `launcher` instead of starting bash directly.
    pub fn with_launcher(mut self, launcher: Launcher) -> Self {
        self.launcher = Some(launcher);
        self
    }

    async fn run_inner(&self, args: &Args<'_>, cancel: &CancellationToken) -> ToolOutput {
        let timeout_ms = self.timeout_ms(args);
        let launcher = self
            .launcher
            .as_ref()
            .filter(|_| !self.disabled.load(Ordering::Relaxed));
        let Some(launcher) = launcher else {
            return self.execute(None, args, timeout_ms, cancel).await.output;
        };
        let ran = self.execute(Some(launcher), args, timeout_ms, cancel).await;
        let Some(reason) = ran.unavailable else {
            return ran.output;
        };
        match launcher.fallback {
            Fallback::Required => ToolOutput::error(format!(
                "the sandbox could not start ({reason}); the command did not run"
            )),
            Fallback::Auto => {
                if !self.disabled.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "reagent: the sandbox is not available here ({reason}); bash commands run without it"
                    );
                }
                self.execute(None, args, timeout_ms, cancel).await.output
            }
        }
    }

    /// Runs one command contained: the same launcher without `--network`, and
    /// no fallback. `None` when no launcher can hold the call, so the batch
    /// asks a person instead of running it outside the sandbox.
    async fn contain_inner(
        &self,
        args: &Args<'_>,
        cancel: &CancellationToken,
    ) -> Option<ToolOutput> {
        let launcher = self
            .launcher
            .as_ref()
            .filter(|_| !self.disabled.load(Ordering::Relaxed))?;
        let launcher = Launcher {
            args: without_network(&launcher.args),
            ..launcher.clone()
        };
        let timeout_ms = self.timeout_ms(args);
        let ran = self
            .execute(Some(&launcher), args, timeout_ms, cancel)
            .await;
        // A launcher that cannot start leaves the call unrun, for a person.
        ran.unavailable.is_none().then_some(ran.output)
    }

    async fn execute(
        &self,
        launcher: Option<&Launcher>,
        args: &Args<'_>,
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> Ran {
        // Every start comes through here, also the fallback outside the
        // sandbox, so a stopped call starts nothing.
        if cancel.is_cancelled() {
            return Ran::plain(ToolOutput::error("cancelled; the command did not run"));
        }
        if let Some(jobs) = self.job_table(args) {
            return self
                .start_job(jobs, launcher, &args.command, timeout_ms, cancel)
                .await;
        }
        let (mut child, _, group) = match self.start(launcher, &args.command) {
            Ok(started) => started,
            Err(output) => return Ran::plain(output),
        };
        let mut collect = Collect::default();
        let asked_ms = timeout_ms;
        let mut timeout_ms = timeout_ms;
        // Through a launcher, the helper's word that it could not start counts
        // only before it writes [`STARTED`], so a command cannot write it and
        // turn the sandbox off.
        if launcher.is_some() {
            let begun = Instant::now();
            let wait = HANDOVER_WAIT.min(Duration::from_millis(timeout_ms));
            let handover = handed_over(&mut child, &group, wait, cancel).await;
            let spent = u64::try_from(begun.elapsed().as_millis()).unwrap_or(u64::MAX);
            timeout_ms = timeout_ms.saturating_sub(spent).max(1);
            match handover {
                Handover::Started(early) => {
                    if !early.is_empty() {
                        collect.push(&early).await;
                    }
                }
                Handover::Unavailable(reason) => {
                    return Ran {
                        output: ToolOutput::error(format!(
                            "the sandbox could not start ({reason})"
                        )),
                        unavailable: Some(reason),
                    };
                }
                Handover::Late(ms) => return Ran::plain(late(ms)),
                Handover::Cancelled => {
                    let summary = Outcome::Cancelled.summary();
                    let mut fields = serde_json::Map::new();
                    fields.insert("exit_code".into(), serde_json::Value::Null);
                    fields.insert("truncated".into(), false.into());
                    let object = Object::new(fields).with_tail(summary.len());
                    return Ran::plain(ToolOutput::ok(summary).with_object(object));
                }
            }
        }
        let Drained {
            mut outcome,
            pipe_held,
            ..
        } = drain(
            &mut child,
            &group,
            &mut collect,
            OnReap::Disarm,
            timeout_ms,
            Some(cancel),
        )
        .await;
        // The text names the time the call asked for, not what the handover
        // left of it.
        if let Outcome::TimedOut(ms) = &mut outcome {
            *ms = asked_ms;
        }
        collect.spill.flush().await;

        // The writes of this call, so a test never reads another call's count.
        #[cfg(test)]
        self.spill_writes
            .store(collect.spill.writes(), Ordering::Relaxed);

        let mut text = collect.view();
        let truncated = collect.total > CUT_AT;
        let full_output_path = collect
            .spill
            .path()
            .filter(|_| truncated)
            .map(|path| path.display().to_string());
        // The summary is the last part of the text and not command output, so
        // a script gets the output as the text without its last `tail` bytes.
        let summary = outcome.summary();
        let mut tail = summary.len();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
            tail += 1;
        }
        if pipe_held {
            text.push_str(PIPE_HELD);
            tail += PIPE_HELD.len();
        }
        text.push_str(&summary);
        let mut fields = serde_json::Map::new();
        fields.insert("exit_code".into(), exit_code(&outcome));
        fields.insert("truncated".into(), truncated.into());
        if let Some(path) = full_output_path {
            fields.insert(FULL_OUTPUT_PATH.into(), path.into());
        }
        Ran {
            output: ToolOutput::ok(text).with_object(Object::new(fields).with_tail(tail)),
            unavailable: None,
        }
    }

    /// Starts `command` as a job that lives for at most `life_ms`, and returns
    /// once the job runs. Through a launcher that is once the helper says it
    /// started the shell, so a sandbox that cannot start is caught here.
    async fn start_job(
        &self,
        jobs: &JobTable,
        launcher: Option<&Launcher>,
        command: &str,
        life_ms: u64,
        cancel: &CancellationToken,
    ) -> Ran {
        if jobs.full() {
            return Ran::plain(ToolOutput::error(job::full_text()));
        }
        let (mut child, pid, group) = match self.start(launcher, command) {
            Ok(started) => started,
            Err(output) => return Ran::plain(output),
        };
        // The life is a cap, not a deadline, so the handover is not taken
        // from it and the cap text names the life asked for.
        let early = match launcher {
            None => Vec::new(),
            Some(_) => {
                let wait = HANDOVER_WAIT.min(Duration::from_millis(life_ms));
                match handed_over(&mut child, &group, wait, cancel).await {
                    Handover::Started(early) => early,
                    Handover::Late(ms) => return Ran::plain(late(ms)),
                    Handover::Unavailable(reason) => {
                        return Ran {
                            output: ToolOutput::error(format!(
                                "the sandbox could not start ({reason})"
                            )),
                            unavailable: Some(reason),
                        };
                    }
                    Handover::Cancelled => {
                        return Ran::plain(ToolOutput::error("cancelled; the job did not start"));
                    }
                }
            }
        };
        match jobs.start(command, child, group, pid, early, life_ms).await {
            Ok((text, marks)) => {
                let mut fields = serde_json::Map::new();
                fields.insert("exit_code".into(), serde_json::Value::Null);
                fields.insert("truncated".into(), false.into());
                Ran::plain(
                    ToolOutput::ok(text)
                        .with_object(Object::new(fields).with_tail(0))
                        .with_marks(marks),
                )
            }
            Err(text) => Ran::plain(ToolOutput::error(text)),
        }
    }

    /// Starts `command` as the leader of a new process group, through
    /// `launcher` when one is given. The error is the result the model reads.
    fn start(
        &self,
        launcher: Option<&Launcher>,
        command: &str,
    ) -> Result<(Child, u32, GroupGuard), ToolOutput> {
        let spawned = match launcher {
            Some(launcher) => launch(launcher, &self.working_dir, command),
            None => spawn(&self.working_dir, command),
        };
        let child = spawned
            .map_err(|error| ToolOutput::error(format!("cannot start the command: {error}")))?;
        let pid = child
            .id()
            .ok_or_else(|| ToolOutput::error("cannot start the command: no process id"))?;
        Ok((child, pid, GroupGuard::new(pid as i32)))
    }
}

/// The reason a launcher gave for not starting: it exits with
/// [`UNAVAILABLE_CODE`] after output that starts with [`UNAVAILABLE`].
fn unavailable(status: ExitStatus, output: &str) -> Option<String> {
    if status.code() != Some(UNAVAILABLE_CODE) {
        return None;
    }
    let rest = output.strip_prefix(UNAVAILABLE)?;
    Some(rest.lines().next().unwrap_or_default().to_owned())
}

/// The line the sandbox helper writes to stderr once the sandbox is on, just
/// before it runs the shell (`--say-started`). It comes before anything the
/// command writes, and is cut from the output.
pub const STARTED: &str = "reagent: command started\n";
/// Stderr a launcher may write before [`STARTED`] is taken as a start.
const HANDOVER_BYTES: usize = 4096;
/// How long a launcher may take to say it started before the call ends with
/// an error and the launcher is killed, so one that hangs cannot hold the
/// call; a shorter call time wins.
const HANDOVER_WAIT: Duration = Duration::from_secs(10);

/// How a launched command's start went.
enum Handover {
    /// The shell runs; the stderr written before it, marker removed.
    Started(Vec<u8>),
    /// The launcher did not say it started within this many ms; the group
    /// is killed when its guard drops.
    Late(u128),
    Unavailable(String),
    Cancelled,
}

/// Reads the launched child's stderr until the helper writes [`STARTED`], for
/// at most `wait`, or until the launcher ends without it.
async fn handed_over(
    child: &mut Child,
    group: &GroupGuard,
    wait: Duration,
    cancel: &CancellationToken,
) -> Handover {
    let Some(mut stderr) = child.stderr.take() else {
        return Handover::Started(Vec::new());
    };
    let mut seen = Vec::new();
    let mut buf = vec![0_u8; HANDOVER_BYTES];
    let deadline = Instant::now() + wait;
    loop {
        let read = tokio::select! {
            // The read first: a start line and the deadline at one poll is a
            // start.
            biased;
            read = stderr.read(&mut buf[..HANDOVER_BYTES - seen.len()]) => read,
            () = tokio::time::sleep_until(deadline) => return Handover::Late(wait.as_millis()),
            () = cancel.cancelled() => return Handover::Cancelled,
        };
        match read {
            Ok(n) if n > 0 => {
                seen.extend_from_slice(&buf[..n]);
                if let Some(at) = memchr::memmem::find(&seen, STARTED.as_bytes()) {
                    seen.drain(at..at + STARTED.len());
                    child.stderr = Some(stderr);
                    return Handover::Started(seen);
                }
                // Capped, so a launcher that writes on and on is held in no
                // more than this.
                if seen.len() >= HANDOVER_BYTES {
                    child.stderr = Some(stderr);
                    return Handover::Started(seen);
                }
            }
            _ => {
                // A launcher reports a failed start by exiting, so a shell that
                // closed its stderr and runs on is started.
                let grace = deadline.min(Instant::now() + GRACE);
                let status = tokio::select! {
                    status = child.wait() => status,
                    () = sleep_until(grace) => {
                        // The deadline came first: the launcher is late.
                        if grace == deadline {
                            return Handover::Late(wait.as_millis());
                        }
                        return Handover::Started(seen);
                    }
                    () = cancel.cancelled() => return Handover::Cancelled,
                };
                let Ok(status) = status else {
                    return Handover::Started(seen);
                };
                // Reaped, so its group id may be taken again.
                group.disarm();
                let reason = unavailable(status, &String::from_utf8_lossy(&seen));
                // A cancel at the same poll as the exit wins, so a stopped call
                // never goes on to run the command outside the sandbox.
                if reason.is_some() && cancel.is_cancelled() {
                    return Handover::Cancelled;
                }
                return match reason {
                    Some(reason) => Handover::Unavailable(reason),
                    None => Handover::Started(seen),
                };
            }
        }
    }
}

/// The result for a launcher that did not say it started in `ms`.
fn late(ms: u128) -> ToolOutput {
    ToolOutput::error(format!(
        "the sandbox did not start the command within {ms} ms; it was killed"
    ))
}

/// The exit code of the command as an object field, `null` when it did not
/// exit with a code.
fn exit_code(outcome: &Outcome) -> serde_json::Value {
    match outcome {
        Outcome::Exited(status) => status.code().map_or(serde_json::Value::Null, Into::into),
        _ => serde_json::Value::Null,
    }
}

/// The result of one run, and the reason when the launcher could not start.
struct Ran {
    output: ToolOutput,
    unavailable: Option<String>,
}

impl Ran {
    fn plain(output: ToolOutput) -> Self {
        Self {
            output,
            unavailable: None,
        }
    }
}

fn launch(launcher: &Launcher, working_dir: &Path, command: &str) -> io::Result<Child> {
    let mut start = Command::new(&launcher.program);
    start
        .args(&launcher.args)
        .arg("--")
        .arg("bash")
        .arg("-c")
        .arg(command);
    configure(&mut start, working_dir);
    start.spawn()
}

fn spawn(working_dir: &Path, command: &str) -> io::Result<Child> {
    match shell("bash", working_dir, command).spawn() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            shell("sh", working_dir, command).spawn()
        }
        result => result,
    }
}

fn shell(program: &str, working_dir: &Path, command: &str) -> Command {
    let mut shell = Command::new(program);
    shell.arg("-c").arg(command);
    configure(&mut shell, working_dir);
    shell
}

fn configure(command: &mut Command, working_dir: &Path) {
    command
        .current_dir(working_dir)
        .envs(NON_INTERACTIVE)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    process_group::new_session(command);
}

/// What a drain does with the process group once the shell is reaped.
#[derive(Clone, Copy)]
pub(crate) enum OnReap {
    /// Leave it: a child started with `&` lives on after a normal exit.
    Disarm,
    /// Kill what the shell left in it, as a job ends with its shell.
    Kill,
}

/// Where a drain puts the output of the pipes.
pub(crate) trait Sink {
    /// Takes one chunk. True when bytes now wait in a buffer for
    /// [`Sink::flush`].
    async fn push(&mut self, chunk: &[u8]) -> bool;
    /// Writes the bytes that wait.
    async fn flush(&mut self);
}

/// How a drain ended.
pub(crate) struct Drained {
    pub(crate) outcome: Outcome,
    /// A pipe was still open when the grace time ran out.
    pub(crate) pipe_held: bool,
}

/// How long output waits in a sink's buffer before a flush writes it, so a
/// slow stream reaches its file soon and a fast one costs one write per
/// `QUIET`, never one per chunk.
pub(crate) const QUIET: Duration = Duration::from_millis(100);

/// Drains both pipes into `sink` while it waits for the shell, and kills the
/// group at `timeout_ms` or on `cancel`.
pub(crate) async fn drain(
    child: &mut Child,
    group: &GroupGuard,
    sink: &mut impl Sink,
    on_reap: OnReap,
    timeout_ms: u64,
    cancel: Option<&CancellationToken>,
) -> Drained {
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    // On the heap: two 64 KB arrays would make this future too large to move.
    let mut out_buf = vec![0_u8; BUF];
    let mut err_buf = vec![0_u8; BUF];
    let mut ended: Option<Outcome> = None;
    let mut reaped = false;
    let timer = sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(timer);
    // Set from the timer, not the clock: a sink that never holds bytes
    // costs no clock read for it.
    let quiet = sleep_until(timer.deadline());
    tokio::pin!(quiet);
    let mut held = false;

    loop {
        if reaped && stdout.is_none() && stderr.is_none() {
            break;
        }
        let chunk = tokio::select! {
            read = read_some(&mut stdout, &mut out_buf), if stdout.is_some() => match read {
                Ok(n) if n > 0 => Some(&out_buf[..n]),
                _ => {
                    stdout = None;
                    None
                }
            },
            read = read_some(&mut stderr, &mut err_buf), if stderr.is_some() => match read {
                Ok(n) if n > 0 => Some(&err_buf[..n]),
                _ => {
                    stderr = None;
                    None
                }
            },
            status = child.wait(), if !reaped => {
                reaped = true;
                // Once reaped, the pid may be reused, so the group is let go
                // or killed now, never later.
                match on_reap {
                    OnReap::Disarm => group.disarm(),
                    OnReap::Kill => group.kill(),
                }
                if ended.is_none() {
                    ended = Some(match status {
                        Ok(status) => Outcome::Exited(status),
                        Err(error) => Outcome::WaitFailed(error),
                    });
                    timer.as_mut().reset(Instant::now() + GRACE);
                }
                None
            }
            () = &mut timer => {
                if ended.is_some() {
                    break;
                }
                group.kill();
                ended = Some(Outcome::TimedOut(timeout_ms));
                timer.as_mut().reset(Instant::now() + GRACE);
                None
            }
            () = cancelled(cancel), if ended.is_none() => {
                group.kill();
                ended = Some(Outcome::Cancelled);
                timer.as_mut().reset(Instant::now() + GRACE);
                None
            }
            () = &mut quiet, if held => {
                held = false;
                sink.flush().await;
                None
            }
        };
        if let Some(chunk) = chunk
            && sink.push(chunk).await
            && !held
        {
            held = true;
            quiet.as_mut().reset(Instant::now() + QUIET);
        }
    }

    Drained {
        outcome: ended.unwrap_or(Outcome::Cancelled),
        pipe_held: stdout.is_some() || stderr.is_some(),
    }
}

async fn cancelled(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(cancel) => cancel.cancelled().await,
        None => std::future::pending().await,
    }
}

pub(crate) async fn read_some<R>(pipe: &mut Option<R>, buf: &mut [u8]) -> io::Result<usize>
where
    R: AsyncRead + Unpin,
{
    match pipe {
        Some(pipe) => pipe.read(buf).await,
        None => std::future::pending().await,
    }
}

/// The merged output of a command: its first and last `CAP` bytes in RAM and,
/// past `CUT_AT`, the whole stream (up to `SPILL_CAP`) in a file.
#[derive(Default)]
struct Collect {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: u64,
    spill: Spill,
}

/// A spill file and the output not yet written to it.
#[derive(Default)]
pub(crate) enum Spill {
    #[default]
    None,
    Open {
        file: tokio::fs::File,
        path: PathBuf,
        written: u64,
        /// Output not yet written to `file`, at most `BUF` bytes.
        buffer: Vec<u8>,
        /// The writes that reached `file`, so a test can show that the
        /// buffering costs one write per `BUF` bytes.
        #[cfg(test)]
        writes: u64,
    },
    /// The file is written and shut; its path and size stay for the text.
    Closed {
        path: PathBuf,
        written: u64,
    },
    Failed(String),
}

impl Spill {
    /// Adds `chunk` up to [`SPILL_CAP`] and writes whole `BUF` blocks. A
    /// failed write turns the spill into `Failed` with its error.
    pub(crate) async fn push(&mut self, chunk: &[u8]) {
        let Spill::Open {
            file,
            written,
            buffer,
            #[cfg(test)]
            writes,
            ..
        } = self
        else {
            return;
        };
        let room = SPILL_CAP.saturating_sub(*written);
        let part = &chunk[..chunk.len().min(room as usize)];
        #[cfg(test)]
        let held = buffer.len();
        match buffer_spill(file, buffer, part).await {
            Ok(()) => {
                *written += part.len() as u64;
                // Only a full buffer is written: that is one write.
                #[cfg(test)]
                {
                    *writes += ((held + part.len()) / BUF) as u64;
                }
            }
            Err(error) => *self = Spill::Failed(error.to_string()),
        }
    }

    /// Writes what the buffer holds and waits until the file has it.
    pub(crate) async fn flush(&mut self) {
        let Spill::Open {
            file,
            buffer,
            #[cfg(test)]
            writes,
            ..
        } = self
        else {
            return;
        };
        let mut result = Ok(());
        if !buffer.is_empty() {
            result = file.write_all(buffer).await;
            buffer.clear();
            #[cfg(test)]
            {
                *writes += 1;
            }
        }
        if let Err(error) = result.and(file.flush().await) {
            *self = Spill::Failed(error.to_string());
        }
    }

    /// Flushes, then shuts the file and keeps its path and size.
    pub(crate) async fn close(&mut self) {
        self.flush().await;
        if let Spill::Open { path, written, .. } = self {
            *self = Spill::Closed {
                path: std::mem::take(path),
                written: *written,
            };
        }
    }

    /// Whether bytes wait in the buffer.
    pub(crate) fn holds(&self) -> bool {
        matches!(self, Spill::Open { buffer, .. } if !buffer.is_empty())
    }

    /// The file's path, when it opened and no write failed.
    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Spill::Open { path, .. } | Spill::Closed { path, .. } => Some(path),
            Spill::None | Spill::Failed(_) => None,
        }
    }

    /// Writes `; ` and where the full output is to `out`, for the text, or
    /// nothing when no spill was tried. `total` is the bytes pushed to the
    /// spill, so the text says only the first part is saved when the cap cut
    /// some.
    pub(crate) fn place(&self, total: u64, out: &mut String) {
        let _ = match self {
            Spill::Open { path, written, .. } | Spill::Closed { path, written }
                if *written < total =>
            {
                write!(out, "; the first {written} bytes are in {}", path.display())
            }
            Spill::Open { path, .. } | Spill::Closed { path, .. } => {
                write!(out, "; full output in {}", path.display())
            }
            Spill::Failed(error) => write!(out, "; cannot save the full output: {error}"),
            Spill::None => Ok(()),
        };
    }

    /// The length of the path or error that [`Spill::place`] writes, the
    /// part of its text that [`NOTE_ROOM`] does not cover. A lower bound for
    /// a path that is not UTF-8, which displays longer, at a cost of at most
    /// one realloc.
    pub(crate) fn path_len(&self) -> usize {
        match self {
            Spill::Open { path, .. } | Spill::Closed { path, .. } => path.as_os_str().len(),
            Spill::Failed(error) => error.len(),
            Spill::None => 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn writes(&self) -> u64 {
        match self {
            Spill::Open { writes, .. } => *writes,
            _ => 0,
        }
    }
}

impl Sink for Collect {
    /// Always false: the call flushes once, after the drain.
    async fn push(&mut self, chunk: &[u8]) -> bool {
        let before = self.total;
        self.total += chunk.len() as u64;
        if before <= CUT_AT && self.total > CUT_AT {
            let prefix = self.whole(before);
            self.spill = open_spill(&prefix).await;
        }
        self.spill.push(chunk).await;

        if self.head.len() < CAP {
            let take = chunk.len().min(CAP - self.head.len());
            self.head.extend_from_slice(&chunk[..take]);
        }
        push_tail(&mut self.tail, chunk, CAP);
        false
    }

    async fn flush(&mut self) {
        self.spill.flush().await;
    }
}

impl Collect {
    /// The first `total` bytes of the stream, in one buffer of the size it
    /// needs. Valid only while `total <= CUT_AT`, when the head and the tail
    /// cover every byte.
    fn whole(&self, total: u64) -> Vec<u8> {
        let rest = &self.tail[self.overlap(total)..];
        let mut bytes = Vec::with_capacity(self.head.len() + rest.len());
        bytes.extend_from_slice(&self.head);
        bytes.extend_from_slice(rest);
        bytes
    }

    /// How many of its last bytes the tail repeats from the end of the head,
    /// given `total` bytes seen.
    fn overlap(&self, total: u64) -> usize {
        (self.head.len() + self.tail.len())
            .saturating_sub(total as usize)
            .min(self.tail.len())
    }

    /// The model-facing text: the whole output when small, else the head and
    /// the tail under a line that says where the full output is.
    fn view(&mut self) -> String {
        if self.total <= CUT_AT {
            // Nothing reads the collector once it has its text, so the head's
            // buffer is taken when it holds every byte: an output under `CAP`
            // costs no copy at all, a larger one one buffer and one cast.
            let bytes = if self.overlap(self.total) == self.tail.len() {
                std::mem::take(&mut self.head)
            } else {
                self.whole(self.total)
            };
            // Valid UTF-8 is the common case and takes its bytes as they are;
            // only a broken output pays the lossy decode.
            return match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
            };
        }
        let head = head_text(&self.head);
        // The tail may hold up to 2 * CAP bytes between drains; show CAP.
        let tail = tail_text(&self.tail[self.tail.len().saturating_sub(CAP)..]);
        let mut text =
            String::with_capacity(NOTE_ROOM + self.spill.path_len() + head.len() + tail.len());
        let _ = write!(text, "[output cut: {} bytes", self.total);
        self.spill.place(self.total, &mut text);
        text.push_str("]\n");
        text.push_str(&head);
        text.push_str("\n...\n");
        text.push_str(&tail);
        text
    }
}

/// Adds `chunk` to `tail`, which keeps the last `cap` to `2 * cap` bytes of a
/// stream. A chunk at least `cap` long is kept whole, its front dropped once,
/// rather than byte by byte.
pub(crate) fn push_tail(tail: &mut Vec<u8>, chunk: &[u8], cap: usize) {
    if chunk.len() >= cap {
        tail.clear();
        tail.extend_from_slice(&chunk[chunk.len() - cap..]);
    } else {
        tail.extend_from_slice(chunk);
        // Old bytes are dropped only once there are `cap` of them, so the
        // copies of the front amortise.
        let overflow = tail.len().saturating_sub(2 * cap);
        if overflow > 0 {
            tail.drain(..overflow);
        }
    }
}

/// Opens a new spill file in this run's folder and buffers `prefix`, the output
/// before the cut.
pub(crate) async fn open_spill(prefix: &[u8]) -> Spill {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    match spill::folder().await {
        Ok(folder) => open_spill_in(folder, &NEXT, prefix).await,
        Err(error) => Spill::Failed(error),
    }
}

/// How many taken names a spill skips before it gives up.
const SPILL_NAME_TRIES: u32 = 64;

/// Opens a new spill file in `folder`, named by the process id and the next
/// value of `next`. A taken name is skipped, so an old spill in the folder is
/// never truncated.
async fn open_spill_in(folder: &Path, next: &AtomicU64, prefix: &[u8]) -> Spill {
    let result = async {
        tokio::fs::create_dir_all(folder).await?;
        let mut tries = 0;
        let (file, path) = loop {
            let path = folder.join(format!(
                "bash-{}-{}.log",
                std::process::id(),
                next.fetch_add(1, Ordering::Relaxed)
            ));
            match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .await
            {
                Ok(file) => break (file, path),
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists
                        && tries + 1 < SPILL_NAME_TRIES =>
                {
                    tries += 1;
                }
                Err(error) => return Err(error),
            }
        };
        let mut buffer = Vec::with_capacity(BUF);
        buffer.extend_from_slice(prefix);
        io::Result::Ok((file, path, buffer))
    }
    .await;
    match result {
        Ok((file, path, buffer)) => Spill::Open {
            file,
            path,
            written: prefix.len() as u64,
            buffer,
            #[cfg(test)]
            writes: 0,
        },
        Err(error) => Spill::Failed(error.to_string()),
    }
}

/// Adds `bytes` to the spill buffer and writes it to the file in `BUF` blocks,
/// so the file costs one write per `BUF` bytes whatever sizes the pipes hand
/// over.
async fn buffer_spill(
    file: &mut tokio::fs::File,
    buffer: &mut Vec<u8>,
    mut bytes: &[u8],
) -> io::Result<()> {
    // An empty buffer writes whole blocks straight from `bytes`: no copy
    // through the buffer for a chunk as large as it.
    if buffer.is_empty() && bytes.len() >= BUF {
        let whole = bytes.len() / BUF * BUF;
        file.write_all(&bytes[..whole]).await?;
        bytes = &bytes[whole..];
    }
    while !bytes.is_empty() {
        let take = (BUF - buffer.len()).min(bytes.len());
        buffer.extend_from_slice(&bytes[..take]);
        bytes = &bytes[take..];
        if buffer.len() == BUF {
            file.write_all(buffer).await?;
            buffer.clear();
        }
    }
    Ok(())
}

/// Decodes the head, dropping a character that the cut split at the end.
fn head_text(bytes: &[u8]) -> Cow<'_, str> {
    let end = match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => bytes.len(),
    };
    String::from_utf8_lossy(&bytes[..end])
}

/// Decodes the tail, dropping a character that the cut split at the start.
pub(crate) fn tail_text(bytes: &[u8]) -> Cow<'_, str> {
    let start = bytes
        .iter()
        .take(3)
        .take_while(|&&byte| byte & 0xC0 == 0x80)
        .count();
    String::from_utf8_lossy(&bytes[start..])
}

/// The name of this tool.
pub const NAME: &str = "bash";

/// The part of the description that both specs share.
const ABOUT: &str = concat!(
    "Run a shell command with `bash -c` in the working directory. ",
    "stdout and stderr are merged. Stdin is empty. ",
    "Output over 16 KB keeps the first and last 8 KB and saves the full output to a file. "
);

/// Builds the tool's spec.
pub fn spec() -> ToolSpec {
    ToolSpec {
        name: NAME.into(),
        description: [
            ABOUT,
            "Start a long-running server in the background with its output redirected to a file.",
        ]
        .concat(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "The shell command to run." },
                "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 600000, "description": "Timeout in milliseconds; default 120000." }
            },
            "required": ["command"]
        }),
    }
}

/// Builds the spec of a `bash` whose session has the `job` tool: [`spec`]
/// with `background`, the longer timeout of a job and a server started as a
/// job in place of one started with `&`.
pub fn spec_with_jobs() -> ToolSpec {
    ToolSpec {
        name: NAME.into(),
        description: [
            ABOUT,
            "With `background` it starts a job and returns its id; wait with `job`, not sleep. ",
            "Start a server as the command of its own job, not with `&`.",
        ]
        .concat(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "The shell command to run." },
                "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 7200000, "description": "Timeout in milliseconds; default 120000, max 600000. A job's life: default 1800000, max 7200000." },
                "background": { "type": "boolean" }
            },
            "required": ["command"]
        }),
    }
}

impl Tool for Bash {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn main_arg(&self) -> Option<&'static str> {
        Some("command")
    }

    fn effect(&self) -> EffectClass {
        EffectClass::LocalReversible
    }

    fn returns(&self) -> &'static str {
        "{output, exit_code, truncated, full_output_path?}"
    }

    fn reroute<'a>(
        &'a self,
        args: &'a str,
    ) -> Option<futures_util::future::BoxFuture<'a, Option<Reroute>>> {
        if !self.reads {
            return None;
        }
        let arguments = parse_args::<Args<'a>>(args).ok()?;
        if arguments.background {
            return None;
        }
        // The pure parse first: a command that is no read form allocates no
        // future and touches no file.
        let read = crate::bash_read::classify(&arguments.command)?.into_owned();
        Some(Box::pin(async move {
            let args = crate::bash_read::read_call(&self.working_dir, read).await?;
            Some(Reroute {
                tool: crate::read::NAME,
                args,
                label: "bash ran this as read",
            })
        }))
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

    fn can_contain(&self) -> bool {
        self.launcher.is_some() && !self.disabled.load(Ordering::Relaxed)
    }

    fn run_contained<'a>(
        &'a self,
        args: &'a str,
        cancel: &'a CancellationToken,
    ) -> futures_util::future::BoxFuture<'a, Option<ToolOutput>> {
        Box::pin(async move {
            let arguments = parse_args::<Args<'a>>(args).ok()?;
            self.contain_inner(&arguments, cancel).await
        })
    }
}

/// The launcher arguments with `--network`, `--net-proxy`, `--net-proxy-unix`
/// and `--net-local` dropped, values included: a contained call is the one that
/// never reaches the network, not even the run's proxy.
fn without_network(args: &[String]) -> Vec<String> {
    let mut kept = Vec::with_capacity(args.len());
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--network" => {}
            "--net-proxy" | "--net-proxy-unix" | "--net-local" => {
                args.next();
            }
            _ => kept.push(arg.clone()),
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(tmp: &tempfile::TempDir) -> Bash {
        Bash::new(tmp.path())
    }

    async fn run(tmp: &tempfile::TempDir, args: &str) -> ToolOutput {
        tool(tmp).run(args, &CancellationToken::new()).await
    }

    fn spill_path(text: &str) -> &str {
        let start = text.find(" in ").expect("no spill path") + " in ".len();
        let rest = &text[start..];
        &rest[..rest.find(']').expect("no closing bracket")]
    }

    use crate::process_group::{self, gone, pids};

    #[tokio::test]
    async fn runs_a_command_and_reports_the_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(&tmp, r#"{"command":"echo hi && exit 7"}"#).await;
        assert!(!output.is_error, "{}", output.content);
        assert_eq!(output.content.as_ref(), "hi\nexit code: 7");
    }

    #[tokio::test]
    async fn keeps_stderr_in_the_output() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(&tmp, r#"{"command":"echo out; echo err 1>&2"}"#).await;
        let text = output.content.as_ref();
        assert!(text.contains("out"), "{text}");
        assert!(text.contains("err"), "{text}");
    }

    #[tokio::test]
    async fn runs_in_bash() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(&tmp, r#"{"command":"[[ 1 == 1 ]] && echo yes"}"#).await;
        assert_eq!(output.content.as_ref(), "yes\nexit code: 0");
    }

    #[tokio::test]
    async fn a_command_runs_in_its_own_session() {
        let tmp = tempfile::tempdir().unwrap();
        // bash may exec the last command, so the leader is the process or its parent.
        let output = run(
            &tmp,
            r#"{"command":"python3 -c 'import os; print(os.getsid(0) in (os.getpid(), os.getppid()))'"}"#,
        )
        .await;
        assert_eq!(output.content.as_ref(), "True\nexit code: 0");
    }

    #[tokio::test]
    async fn non_interactive_variables_are_set() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(
            &tmp,
            r#"{"command":"echo $PAGER $GIT_PAGER $MANPAGER $GIT_TERMINAL_PROMPT $GCM_INTERACTIVE $GIT_EDITOR $DEBIAN_FRONTEND"}"#,
        )
        .await;
        assert_eq!(
            output.content.as_ref(),
            "cat cat cat 0 never true noninteractive\nexit code: 0"
        );
    }

    #[tokio::test]
    async fn stdin_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let output = run(&tmp, r#"{"command":"cat; echo end","timeout_ms":5000}"#).await;
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(output.content.as_ref(), "end\nexit code: 0");
    }

    #[tokio::test]
    async fn a_signal_exit_names_the_signal() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(&tmp, r#"{"command":"kill -9 $$"}"#).await;
        assert_eq!(output.content.as_ref(), "killed by signal 9");
    }

    #[tokio::test]
    async fn timeout_kills_a_child_and_its_grandchild() {
        let tmp = tempfile::tempdir().unwrap();
        let command = "sh -c 'sleep 60 & echo $! > pids; sleep 60 & echo $! >> pids; sleep 60'";
        let args = format!(
            r#"{{"command":"{}","timeout_ms":400}}"#,
            command.replace('"', "\\\"")
        );
        let output = run(&tmp, &args).await;
        let text = output.content.as_ref();
        assert!(text.contains("timed out after 400 ms"), "{text}");
        let pids = pids(tmp.path()).await;
        assert_eq!(pids.len(), 2, "grandchild pids not recorded");
        for pid in pids {
            assert!(gone(pid).await, "grandchild {pid} survived the timeout");
        }
    }

    #[tokio::test]
    async fn cancel_stops_within_100_ms() {
        let tmp = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let child_cancel = cancel.clone();
        // Timed from the cancel, so a slow process start on a loaded machine
        // does not count against the limit.
        let cancelled_at = tokio::spawn(async move {
            sleep(Duration::from_millis(20)).await;
            child_cancel.cancel();
            std::time::Instant::now()
        });
        let output = tool(&tmp)
            .run(r#"{"command":"sleep 60","timeout_ms":60000}"#, &cancel)
            .await;
        let ended = std::time::Instant::now();
        let elapsed = ended.duration_since(cancelled_at.await.expect("the cancel task"));
        assert!(
            elapsed < Duration::from_millis(100),
            "cancel took {elapsed:?}"
        );
        assert!(
            output.content.as_ref().contains("cancelled"),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn dropping_the_call_kills_the_group() {
        let tmp = tempfile::tempdir().unwrap();
        let bash = tool(&tmp);
        let cancel = CancellationToken::new();
        let call = bash.run(r#"{"command":"sleep 60 & echo $! > pids; wait"}"#, &cancel);
        // Boxed, so `drop(call)` drops the future itself, not a pinned borrow.
        let mut call = Box::pin(call);
        // Drop the call only once the grandchild pid is on disk, so a slow,
        // loaded machine cannot drop it before the shell has started.
        let pids = tokio::select! {
            _ = &mut call => panic!("the call ended before the drop"),
            pids = pids(tmp.path()) => pids,
        };
        drop(call);
        assert_eq!(pids.len(), 1, "grandchild pid not recorded");
        assert!(gone(pids[0]).await, "grandchild survived the drop");
    }

    #[tokio::test]
    async fn a_background_child_holding_the_pipe_does_not_block() {
        let tmp = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let output = run(
            &tmp,
            r#"{"command":"sleep 3 & echo done","timeout_ms":10000}"#,
        )
        .await;
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "took {:?}",
            start.elapsed()
        );
        let text = output.content.as_ref();
        assert!(text.starts_with("done\n"), "{text}");
        assert!(text.ends_with("exit code: 0"), "{text}");
    }

    #[tokio::test]
    async fn a_redirected_background_child_keeps_running() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(
            &tmp,
            r#"{"command":"sleep 5 > /dev/null 2>&1 & echo $! > pids"}"#,
        )
        .await;
        assert_eq!(output.content.as_ref(), "exit code: 0");
        let pids = pids(tmp.path()).await;
        assert_eq!(pids.len(), 1);
        assert!(
            process_group::alive(pids[0]),
            "a normal exit killed the background child"
        );
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pids[0]),
            nix::sys::signal::Signal::SIGKILL,
        );
    }

    #[tokio::test]
    async fn spill_name_takes_the_next_free_name() {
        let tmp = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        for n in 0..4 {
            tokio::fs::write(tmp.path().join(format!("bash-{pid}-{n}.log")), b"old")
                .await
                .unwrap();
        }
        let next = AtomicU64::new(0);
        let spill = open_spill_in(tmp.path(), &next, b"new").await;
        let Spill::Open { path, .. } = &spill else {
            panic!("the spill did not open");
        };
        assert_eq!(path, &tmp.path().join(format!("bash-{pid}-4.log")));
        assert_eq!(next.load(Ordering::Relaxed), 5);
    }

    #[tokio::test]
    async fn large_output_is_cut_and_the_spill_is_exact() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(&tmp, r#"{"command":"seq 1 50000","timeout_ms":8000}"#).await;
        let text = output.content.as_ref();
        let mut expected = String::new();
        for n in 1..=50_000 {
            expected.push_str(&n.to_string());
            expected.push('\n');
        }
        assert!(
            text.starts_with(&format!(
                "[output cut: {} bytes; full output in ",
                expected.len()
            )),
            "{}",
            &text[..200]
        );
        assert!(text.contains("\n1\n2\n3\n"), "head missing");
        assert!(text.ends_with("49999\n50000\nexit code: 0"), "tail missing");
        assert!(text.len() < 2 * CAP + 300, "view too big: {}", text.len());
        let spilled = tokio::fs::read_to_string(spill_path(text)).await.unwrap();
        assert!(
            spilled == expected,
            "spill differs: {} vs {} bytes",
            spilled.len(),
            expected.len()
        );
    }

    /// A spill of 8 MB stays byte for byte the output, and costs one write per
    /// `BUF` bytes rather than one per read chunk: the spill buffer holds
    /// `BUF` bytes and only a full one is written, so 8 MB / 64 KB + 2 writes
    /// is the most the file may see (128 measured, against 2045 with a 4 KB
    /// read buffer and a direct write per chunk). The count is the call's own,
    /// kept by the run, so a test that spills at the same time cannot touch it.
    #[tokio::test]
    async fn perf_spill_writes_one_buffer_per_write() {
        const BYTES: u64 = 8 * 1024 * 1024;
        let tmp = tempfile::tempdir().unwrap();
        let bash = tool(&tmp);
        let args = format!(
            r#"{{"command":"head -c {BYTES} /dev/zero | tr '\\000' 'x'","timeout_ms":60000}}"#
        );
        let output = bash.run(&args, &CancellationToken::new()).await;
        assert!(!output.is_error, "{}", output.content);
        let spilled = tokio::fs::read(spill_path(output.content.as_ref()))
            .await
            .unwrap();
        assert_eq!(spilled.len() as u64, BYTES);
        assert!(spilled.iter().all(|&byte| byte == b'x'), "spill differs");

        let writes = bash.spill_writes.load(Ordering::Relaxed);
        let most = BYTES / BUF as u64 + 2;
        eprintln!("spill writes: {writes} for {BYTES} bytes, at most {most}");
        assert!(
            writes <= most,
            "{writes} writes for {BYTES} bytes to the spill, over {most}"
        );
    }

    #[tokio::test]
    async fn output_just_over_the_cut_is_spilled_exactly() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = CUT_AT + 1;
        let args = format!(r#"{{"command":"head -c {bytes} /dev/zero | tr '\\000' 'x'"}}"#);
        let output = run(&tmp, &args).await;
        let spilled = tokio::fs::read(spill_path(output.content.as_ref()))
            .await
            .unwrap();
        assert_eq!(spilled.len() as u64, bytes);
        assert!(spilled.iter().all(|&byte| byte == b'x'));
    }

    #[tokio::test]
    async fn output_at_the_cut_is_shown_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let args = format!(r#"{{"command":"head -c {CUT_AT} /dev/zero | tr '\\000' 'x'"}}"#);
        let output = run(&tmp, &args).await;
        let text = output.content.as_ref();
        assert!(!text.contains("[output cut"), "cut too early");
        assert_eq!(text.len() as u64, CUT_AT + "\nexit code: 0".len() as u64);
    }

    #[tokio::test]
    async fn bash_object_has_exit_code_and_output() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(&tmp, r#"{"command":"echo hi && exit 3"}"#).await;
        assert_eq!(output.content.as_ref(), "hi\nexit code: 3");
        let object = output.object.expect("no object");
        assert_eq!(object.fields.get("exit_code"), Some(&serde_json::json!(3)));
        assert_eq!(
            object.fields.get("truncated"),
            Some(&serde_json::json!(false))
        );
        assert!(
            !object.fields.contains_key(FULL_OUTPUT_PATH),
            "{:?}",
            object.fields
        );
        let tail = object.tail.expect("no tail");
        let shown = &output.content[..output.content.len() - tail];
        assert_eq!(shown, "hi\n", "{shown:?}");
    }

    #[tokio::test]
    async fn bash_object_cut_output_names_the_spill_file() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(&tmp, r#"{"command":"seq 1 50000","timeout_ms":8000}"#).await;
        let object = output.object.expect("no object");
        assert_eq!(object.fields.get("exit_code"), Some(&serde_json::json!(0)));
        assert_eq!(
            object.fields.get("truncated"),
            Some(&serde_json::json!(true))
        );
        let path = object
            .fields
            .get(FULL_OUTPUT_PATH)
            .and_then(|path| path.as_str())
            .expect("no spill file");
        let spilled = tokio::fs::read_to_string(path).await.unwrap();
        assert!(spilled.starts_with("1\n2\n3\n"), "{}", &spilled[..20]);
        assert!(spilled.ends_with("49999\n50000\n"), "{}", &spilled[..20]);
        let tail = object.tail.expect("no tail");
        let shown = &output.content[..output.content.len() - tail];
        assert!(shown.starts_with("[output cut: "), "{shown}");
        assert!(shown.ends_with("49999\n50000\n"), "{}", &shown[..200]);
    }

    #[tokio::test]
    async fn bash_object_signal_has_null_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(&tmp, r#"{"command":"kill -9 $$"}"#).await;
        assert_eq!(output.content.as_ref(), "killed by signal 9");
        let object = output.object.expect("no object");
        assert_eq!(
            object.fields.get("exit_code"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(object.tail, Some(output.content.len()));
    }

    #[test]
    fn cuts_drop_split_characters() {
        let word = "e\u{e9}".as_bytes();
        assert_eq!(head_text(&word[..2]), "e");
        assert_eq!(tail_text(&word[2..]), "");
        assert_eq!(tail_text("\u{e9}x".as_bytes()), "\u{e9}x");
    }

    /// The tail holds the last `CAP` bytes of the stream: a chunk at least
    /// `CAP` long is taken in one copy, and a run of small chunks drops its
    /// front only once `CAP` stale bytes are there, so the copies amortise.
    /// Either way what stays is the end of the stream, never a gap.
    #[tokio::test]
    async fn perf_capture_tail_keeps_the_end_of_the_stream() {
        let stream: Vec<u8> = (0..3 * CAP).map(|n| b'a' + (n % 26) as u8).collect();
        let end = std::str::from_utf8(&stream[stream.len() - CAP..]).unwrap_or_default();
        let mut collect = Collect::default();
        let expected = tail_text(&stream[stream.len() - CAP..]);
        for chunk in stream.chunks(1000) {
            collect.push(chunk).await;
        }
        let view = collect.view();
        let shown = view.rsplit_once("\n...\n").map(|(_, tail)| tail);
        assert_eq!(shown, Some(&*expected), "small chunks change the tail");
        assert!(view.ends_with(end), "the view lost the last bytes");

        let mut collect = Collect::default();
        collect.push(&stream).await;
        let view = collect.view();
        let shown = view.rsplit_once("\n...\n").map(|(_, tail)| tail);
        assert_eq!(shown, Some(&*expected), "one large chunk changes the tail");
    }

    /// An output under the cut keeps its bytes: the text is the stream's own,
    /// not a lossy decode of it.
    #[tokio::test]
    async fn the_whole_view_is_the_output_text() {
        let text = "\u{e9}".repeat(CUT_AT as usize / 2);
        assert_eq!(text.len() as u64, CUT_AT);
        let mut collect = Collect::default();
        for chunk in text.as_bytes().chunks(1000) {
            collect.push(chunk).await;
        }
        assert_eq!(collect.view(), text);
    }

    /// An output cut inside a multi-byte character drops that one character at
    /// each end and keeps every other byte as it was.
    #[tokio::test]
    async fn the_cut_view_drops_only_the_split_characters() {
        // "a\u{e9}" is three bytes, so an 8 KiB cut lands inside an
        // "\u{e9}" at the end of the head and at the start of the tail.
        let mut stream = "a\u{e9}".repeat(CAP).into_bytes();
        stream.push(b'a');
        let mut collect = Collect::default();
        collect.push(&stream).await;
        let view = collect.view();
        let (note, shown) = view.split_once('\n').expect("no note line");
        assert!(
            note.starts_with(&format!("[output cut: {} bytes", stream.len())),
            "{note}"
        );
        let (head, tail) = shown.rsplit_once("\n...\n").expect("no cut marker");
        assert_eq!(head.len(), CAP - 1, "the head lost more than one byte");
        assert_eq!(tail.len(), CAP - 1, "the tail lost more than one byte");
        assert!(head.chars().all(|c| c == 'a' || c == '\u{e9}'), "{head:?}");
        assert!(tail.chars().all(|c| c == 'a' || c == '\u{e9}'), "{tail:?}");
    }

    #[test]
    fn whole_joins_the_head_and_the_tail_without_overlap() {
        let mut collect = Collect::default();
        let bytes: Vec<u8> = (0..CUT_AT).map(|n| n as u8).collect();
        collect.head.extend_from_slice(&bytes[..CAP]);
        collect.tail.extend_from_slice(&bytes[bytes.len() - CAP..]);
        collect.total = CUT_AT;
        assert_eq!(collect.whole(CUT_AT), bytes);
    }

    async fn fake_launcher(tmp: &tempfile::TempDir, script: &str, fallback: Fallback) -> Launcher {
        use std::os::unix::fs::PermissionsExt;
        let path = tmp.path().join("launcher.sh");
        tokio::fs::write(&path, format!("#!/bin/sh\n{script}\n"))
            .await
            .unwrap();
        tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();
        Launcher {
            program: path,
            args: vec!["--flag".into()],
            fallback,
        }
    }

    const UNAVAILABLE_SCRIPT: &str =
        "echo 'reagent: sandbox unavailable: test reason' >&2\nexit 125";

    #[tokio::test]
    async fn a_launcher_wraps_the_command() {
        let tmp = tempfile::tempdir().unwrap();
        let launcher = fake_launcher(
            &tmp,
            "echo \"launched $1\"\nshift\n[ \"$1\" = -- ] && shift\nprintf 'reagent: command started\\n' >&2\nexec \"$@\"",
            Fallback::Required,
        )
        .await;
        let bash = tool(&tmp).with_launcher(launcher);
        let output = bash
            .run(r#"{"command":"echo inner"}"#, &CancellationToken::new())
            .await;
        assert!(!output.is_error, "{}", output.content);
        assert_eq!(
            output.content.as_ref(),
            "launched --flag\ninner\nexit code: 0"
        );
    }

    #[tokio::test]
    async fn contained_mode_drops_the_network_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let mut launcher = fake_launcher(
            &tmp,
            // Records the launcher's own flags, up to `--`, and runs nothing.
            "args=\nwhile [ \"$1\" != -- ]; do args=\"$args $1\"; shift; done\necho \"args:$args\"",
            Fallback::Required,
        )
        .await;
        launcher.args = vec!["--sandbox".into(), "--network".into(), "--read-only".into()];
        let bash = tool(&tmp).with_launcher(launcher);
        assert!(bash.can_contain());
        let output = bash
            .run_contained(
                r#"{"command":"rm -rf target/debug"}"#,
                &CancellationToken::new(),
            )
            .await
            .expect("the launcher starts");
        assert!(!output.is_error, "{}", output.content);
        // The launcher saw the other flags, and no `--network`.
        assert_eq!(
            output.content.as_ref(),
            "args: --sandbox --read-only\nexit code: 0"
        );
    }

    /// A contained call never reaches the run's proxy either, so its
    /// `--net-proxy` and `--net-local` flags go with their values.
    #[tokio::test]
    async fn contained_mode_drops_a_host_list_and_its_values() {
        let tmp = tempfile::tempdir().unwrap();
        let mut launcher = fake_launcher(
            &tmp,
            "args=\nwhile [ \"$1\" != -- ]; do args=\"$args $1\"; shift; done\necho \"args:$args\"",
            Fallback::Required,
        )
        .await;
        launcher.args = vec![
            "--sandbox-exec".into(),
            "--shell".into(),
            "/bin/bash".into(),
            "--net-proxy".into(),
            "127.0.0.1:41234".into(),
            "--net-local".into(),
            "8080".into(),
            "--read-only".into(),
        ];
        let bash = tool(&tmp).with_launcher(launcher);
        assert!(bash.can_contain());
        let output = bash
            .run_contained(r#"{"command":"rm -rf target"}"#, &CancellationToken::new())
            .await
            .expect("the launcher starts");
        assert_eq!(
            output.content.as_ref(),
            "args: --sandbox-exec --shell /bin/bash --read-only\nexit code: 0"
        );
    }

    #[test]
    fn host_list_without_network_keeps_every_other_flag() {
        let args = [
            "--sandbox-exec",
            "--net-proxy",
            "127.0.0.1:41234",
            "--net-proxy-unix",
            "/tmp/reagent-proxy-41234/proxy.sock",
            "--net-local",
            "8080",
            "--network",
            "--keep-group",
        ];
        let args = args.map(ToString::to_string);
        assert_eq!(without_network(&args), ["--sandbox-exec", "--keep-group"]);
    }

    #[tokio::test]
    async fn contained_mode_reports_a_launcher_that_cannot_start() {
        let tmp = tempfile::tempdir().unwrap();
        // No launcher at all, then one that reports it cannot start: neither
        // runs the call outside the sandbox.
        let plain = tool(&tmp);
        assert!(!plain.can_contain());
        assert!(
            plain
                .run_contained(r#"{"command":"echo one"}"#, &CancellationToken::new())
                .await
                .is_none()
        );
        let bash =
            tool(&tmp).with_launcher(fake_launcher(&tmp, UNAVAILABLE_SCRIPT, Fallback::Auto).await);
        assert!(
            bash.run_contained(r#"{"command":"echo one"}"#, &CancellationToken::new())
                .await
                .is_none(),
            "no fallback: the call waits for a person"
        );
        assert!(
            !bash.disabled.load(Ordering::Relaxed),
            "a contained run never falls back"
        );
    }

    /// A launcher that reports an unavailable sandbox at the same poll as a
    /// cancel gives a cancelled handover, never the fallback outside it. The
    /// exit and the cancel are both ready, so each round is a coin flip
    /// without the check.
    #[tokio::test]
    async fn a_cancel_with_an_unavailable_exit_is_a_cancelled_handover() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        for _ in 0..40 {
            let mut command = tokio::process::Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(format!(
                    "printf '{UNAVAILABLE}none\\n' >&2; exit {UNAVAILABLE_CODE}"
                ))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            process_group::new_session(&mut command);
            let mut child = command.spawn().expect("spawn");
            let group = GroupGuard::new(child.id().expect("pid") as i32);
            // Written and exited, not yet reaped.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let handover = handed_over(&mut child, &group, HANDOVER_WAIT, &cancel).await;
            assert!(
                matches!(handover, Handover::Cancelled),
                "a cancelled call took the fallback"
            );
        }
    }

    #[tokio::test]
    async fn an_unavailable_sandbox_falls_back_once_in_auto() {
        let tmp = tempfile::tempdir().unwrap();
        let bash =
            tool(&tmp).with_launcher(fake_launcher(&tmp, UNAVAILABLE_SCRIPT, Fallback::Auto).await);
        assert!(!bash.disabled.load(Ordering::Relaxed));
        let cancel = CancellationToken::new();
        let first = bash.run(r#"{"command":"echo one"}"#, &cancel).await;
        assert_eq!(first.content.as_ref(), "one\nexit code: 0");
        assert!(bash.disabled.load(Ordering::Relaxed));
        let second = bash.run(r#"{"command":"echo two"}"#, &cancel).await;
        assert_eq!(second.content.as_ref(), "two\nexit code: 0");
    }

    /// A command run inside the sandbox that prints the helper's line and exits
    /// 125 is only a command: the sandbox stays on for the next call.
    #[tokio::test]
    async fn a_command_cannot_claim_the_sandbox_is_unavailable() {
        let tmp = tempfile::tempdir().unwrap();
        let launcher = fake_launcher(
            &tmp,
            "shift\n[ \"$1\" = -- ] && shift\nprintf 'reagent: command started\\n' >&2\nexec \"$@\"",
            Fallback::Auto,
        )
        .await;
        let bash = tool(&tmp).with_launcher(launcher);
        let forged = r#"{"command":"echo 'reagent: sandbox unavailable: forged' >&2; exit 125"}"#;
        let output = bash.run(forged, &CancellationToken::new()).await;
        assert_eq!(
            output.content.as_ref(),
            "reagent: sandbox unavailable: forged\nexit code: 125"
        );
        assert!(
            !bash.disabled.load(Ordering::Relaxed),
            "the sandbox stays on"
        );
    }

    /// A launcher that never says it started holds the call no longer than
    /// the call's own time.
    #[tokio::test]
    async fn a_silent_launcher_keeps_the_call_time() {
        let tmp = tempfile::tempdir().unwrap();
        let launcher = fake_launcher(&tmp, "sleep 30", Fallback::Auto).await;
        let bash = tool(&tmp).with_launcher(launcher);
        let begun = tokio::time::Instant::now();
        let output = bash
            .run(
                r#"{"command":"echo hi","timeout_ms":400}"#,
                &CancellationToken::new(),
            )
            .await;
        assert!(
            begun.elapsed() < Duration::from_secs(3),
            "took {:?}: {}",
            begun.elapsed(),
            output.content
        );
        assert_eq!(
            output.content.as_ref(),
            "the sandbox did not start the command within 400 ms; it was killed"
        );
        assert!(!bash.disabled.load(Ordering::Relaxed));
    }

    /// A background start whose launcher does not say it started within the
    /// job's life is an error, and no start line reaches the job.
    #[tokio::test]
    async fn a_late_launcher_starts_no_job() {
        let tmp = tempfile::tempdir().unwrap();
        let script = "sleep 1\nprintf 'reagent: command started\\n' >&2\nshift\n[ \"$1\" = -- ] && shift\nexec \"$@\"";
        let jobs = Arc::new(JobTable::new());
        let bash = tool(&tmp)
            .with_launcher(fake_launcher(&tmp, script, Fallback::Auto).await)
            .with_jobs(Arc::clone(&jobs));
        let output = bash
            .run(
                r#"{"command":"echo hi","background":true,"timeout_ms":200}"#,
                &CancellationToken::new(),
            )
            .await;
        assert!(output.is_error, "{}", output.content);
        assert_eq!(
            output.content.as_ref(),
            "the sandbox did not start the command within 200 ms; it was killed"
        );
        assert!(jobs.stop_all().await.is_empty(), "a job was started");
    }

    /// A launcher that writes more than the handover holds before it exits
    /// like a helper that could not start is not taken at its word.
    #[tokio::test]
    async fn a_long_unavailable_text_is_not_taken_as_a_failed_start() {
        let tmp = tempfile::tempdir().unwrap();
        let script = "printf 'reagent: sandbox unavailable: ' >&2\n\
                      head -c 5000 /dev/zero | tr '\\0' r >&2\nexit 125";
        let bash = tool(&tmp).with_launcher(fake_launcher(&tmp, script, Fallback::Auto).await);
        let output = bash
            .run(r#"{"command":"echo hi"}"#, &CancellationToken::new())
            .await;
        assert!(
            output.content.ends_with("exit code: 125"),
            "{}",
            output.content
        );
        assert!(!bash.disabled.load(Ordering::Relaxed));
    }

    /// A launcher that writes exactly the handover's cap of unavailable text
    /// and exits like a helper that could not start is not taken at its word.
    #[tokio::test]
    async fn an_unavailable_text_at_the_cap_is_not_taken_as_a_failed_start() {
        let tmp = tempfile::tempdir().unwrap();
        let fill = HANDOVER_BYTES - UNAVAILABLE.len();
        let script = format!(
            "printf '{UNAVAILABLE}' >&2\nhead -c {fill} /dev/zero | tr '\\0' r >&2\nexit 125"
        );
        let bash = tool(&tmp).with_launcher(fake_launcher(&tmp, &script, Fallback::Auto).await);
        let output = bash
            .run(r#"{"command":"echo hi"}"#, &CancellationToken::new())
            .await;
        assert!(
            output.content.ends_with("exit code: 125"),
            "{}",
            output.content
        );
        assert!(!bash.disabled.load(Ordering::Relaxed));
    }

    /// A launcher that closes its stderr and hangs holds the call no longer
    /// than the call's time.
    #[tokio::test]
    async fn a_launcher_that_closes_stderr_keeps_the_call_time() {
        let tmp = tempfile::tempdir().unwrap();
        let bash = tool(&tmp)
            .with_launcher(fake_launcher(&tmp, "exec 2>&-\nsleep 30", Fallback::Auto).await);
        let begun = tokio::time::Instant::now();
        let output = bash
            .run(
                r#"{"command":"echo hi","timeout_ms":100}"#,
                &CancellationToken::new(),
            )
            .await;
        assert!(
            begun.elapsed() < Duration::from_millis(250),
            "took {:?}: {}",
            begun.elapsed(),
            output.content
        );
        assert_eq!(
            output.content.as_ref(),
            "the sandbox did not start the command within 100 ms; it was killed"
        );
    }

    /// A cancel while the launcher starts gives the same object as a cancel
    /// while the command runs.
    #[tokio::test]
    async fn a_cancel_in_the_handover_returns_the_bash_object() {
        let tmp = tempfile::tempdir().unwrap();
        let bash = tool(&tmp).with_launcher(fake_launcher(&tmp, "sleep 30", Fallback::Auto).await);
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            trigger.cancel();
        });
        let output = bash.run(r#"{"command":"echo hi"}"#, &cancel).await;
        assert_eq!(output.content.as_ref(), "cancelled; the command was killed");
        let object = output.object.as_ref().expect("the bash object");
        assert_eq!(object.fields["exit_code"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn an_unavailable_sandbox_refuses_in_on() {
        let tmp = tempfile::tempdir().unwrap();
        let bash = tool(&tmp)
            .with_launcher(fake_launcher(&tmp, UNAVAILABLE_SCRIPT, Fallback::Required).await);
        let output = bash
            .run(r#"{"command":"touch marker"}"#, &CancellationToken::new())
            .await;
        assert!(output.is_error);
        assert_eq!(
            output.content.as_ref(),
            "the sandbox could not start (test reason); the command did not run"
        );
        assert!(!tmp.path().join("marker").exists());
    }

    #[tokio::test]
    async fn no_launcher_runs_bash_directly() {
        let tmp = tempfile::tempdir().unwrap();
        let bash = tool(&tmp);
        assert!(bash.launcher.is_none());
        let output = bash
            .run(r#"{"command":"exit 125"}"#, &CancellationToken::new())
            .await;
        assert!(!output.is_error);
        assert_eq!(output.content.as_ref(), "exit code: 125");
    }

    /// The spec of a session without jobs, as trunk sent it before jobs: the
    /// prompt cache and the prompt budget of the default tools depend on it.
    const TRUNK_SPEC: &str = r#"{"name":"bash","description":"Run a shell command with `bash -c` in the working directory. stdout and stderr are merged. Stdin is empty. Output over 16 KB keeps the first and last 8 KB and saves the full output to a file. Start a long-running server in the background with its output redirected to a file.","input_schema":{"properties":{"command":{"description":"The shell command to run.","type":"string"},"timeout_ms":{"description":"Timeout in milliseconds; default 120000.","maximum":600000,"minimum":1,"type":"integer"}},"required":["command"],"type":"object"}}"#;

    #[test]
    fn job_spec_without_jobs_is_the_trunk_spec() {
        let tmp = tempfile::tempdir().unwrap();
        let spec = serde_json::to_string(tool(&tmp).spec()).unwrap();
        assert_eq!(spec, TRUNK_SPEC);
        assert_eq!(serde_json::to_string(&super::spec()).unwrap(), TRUNK_SPEC);
    }

    #[test]
    fn job_spec_with_jobs_offers_background() {
        let tmp = tempfile::tempdir().unwrap();
        let bash = tool(&tmp).with_jobs(Arc::new(JobTable::new()));
        let spec = bash.spec();
        assert_eq!(spec, &spec_with_jobs());
        let plain = super::spec().description;
        let server =
            "Start a long-running server in the background with its output redirected to a file.";
        let shared = plain
            .strip_suffix(server)
            .expect("the trunk server sentence");
        assert!(spec.description.starts_with(shared), "{}", spec.description);
        assert!(!spec.description.contains(server), "{}", spec.description);
        assert!(
            spec.description.contains("server") && spec.description.contains("not with `&`"),
            "{}",
            spec.description
        );
        assert_eq!(
            spec.input_schema["properties"]["background"]["type"],
            "boolean"
        );
        let timeout = &spec.input_schema["properties"]["timeout_ms"];
        assert_eq!(timeout["maximum"], 7_200_000);
        let about = timeout["description"].as_str().unwrap();
        assert!(
            about.contains("max 600000") && about.contains("max 7200000"),
            "{about}"
        );
    }

    /// A partial buffer whose flush fails turns the spill into `Failed`, the
    /// text names its error, and a later push leaves it failed.
    #[tokio::test]
    async fn a_failed_spill_write_keeps_its_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("spill.log");
        tokio::fs::write(&path, b"").await.unwrap();
        let mut spill = Spill::Open {
            file: tokio::fs::File::open(&path).await.unwrap(),
            path,
            written: 0,
            buffer: Vec::with_capacity(BUF),
            writes: 0,
        };
        spill.push(b"partial").await;
        assert!(spill.holds(), "a partial buffer was written at once");
        spill.flush().await;
        let Spill::Failed(error) = &spill else {
            panic!("a flush to a read-only file did not fail");
        };
        assert!(!error.is_empty());
        let mut text = String::new();
        spill.place(7, &mut text);
        assert_eq!(text, format!("; cannot save the full output: {error}"));
        spill.push(b"more").await;
        assert!(matches!(spill, Spill::Failed(_)));
    }

    /// Without the job tool `background` is no argument of the spec, so a
    /// call that sends it runs in the foreground as before.
    #[tokio::test]
    async fn job_background_without_jobs_runs_in_the_foreground() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(&tmp, r#"{"command":"echo hi","background":true}"#).await;
        assert_eq!(output.content.as_ref(), "hi\nexit code: 0");
    }

    #[test]
    fn job_background_skips_the_read_reroute() {
        let tmp = tempfile::tempdir().unwrap();
        let bash = tool(&tmp).with_jobs(Arc::new(JobTable::new()));
        assert!(bash.reroute(r#"{"command":"cat a.txt"}"#).is_some());
        assert!(
            bash.reroute(r#"{"command":"cat a.txt","background":true}"#)
                .is_none()
        );
    }

    /// A launcher that passes the command on.
    const PASS_SCRIPT: &str =
        "shift\n[ \"$1\" = -- ] && shift\nprintf 'reagent: command started\\n' >&2\nexec \"$@\"";

    #[tokio::test]
    async fn job_through_a_launcher_starts_and_hides_the_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let jobs = Arc::new(JobTable::new());
        let bash = tool(&tmp)
            .with_launcher(fake_launcher(&tmp, PASS_SCRIPT, Fallback::Required).await)
            .with_jobs(Arc::clone(&jobs));
        let started = bash
            .run(
                r#"{"command":"echo out; echo err >&2","background":true}"#,
                &CancellationToken::new(),
            )
            .await;
        assert!(!started.is_error, "{}", started.content);
        assert!(
            started.content.starts_with("job 1 started"),
            "{}",
            started.content
        );
        let job = crate::job::JobTool::new(jobs);
        let output = job.run(r#"{"id":1}"#, &CancellationToken::new()).await;
        let text = output.content.as_ref();
        assert!(text.starts_with("job 1: exit code 0 after "), "{text}");
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.contains(&"out") && lines.contains(&"err"), "{text}");
        assert!(!text.contains("command started"), "{text}");
    }

    /// A background start gives a script the object of a foreground run,
    /// with the start text as its output.
    #[tokio::test]
    async fn job_background_start_has_the_bash_object() {
        let tmp = tempfile::tempdir().unwrap();
        let jobs = Arc::new(JobTable::new());
        let bash = tool(&tmp).with_jobs(Arc::clone(&jobs));
        let started = bash
            .run(
                r#"{"command":"sleep 60","background":true}"#,
                &CancellationToken::new(),
            )
            .await;
        jobs.stop_all().await;
        assert!(
            started.content.starts_with("job 1 started"),
            "{}",
            started.content
        );
        let object = started.object.expect("no object");
        assert_eq!(
            object.fields.get("exit_code"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(
            object.fields.get("truncated"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(object.tail, Some(0));
    }

    #[tokio::test]
    async fn job_unavailable_sandbox_refuses_when_required() {
        let tmp = tempfile::tempdir().unwrap();
        let jobs = Arc::new(JobTable::new());
        let bash = tool(&tmp)
            .with_launcher(fake_launcher(&tmp, UNAVAILABLE_SCRIPT, Fallback::Required).await)
            .with_jobs(Arc::clone(&jobs));
        let output = bash
            .run(
                r#"{"command":"touch marker","background":true}"#,
                &CancellationToken::new(),
            )
            .await;
        assert!(output.is_error);
        assert_eq!(
            output.content.as_ref(),
            "the sandbox could not start (test reason); the command did not run"
        );
        assert!(!jobs.any(), "a job was recorded");
        sleep(Duration::from_millis(200)).await;
        assert!(!tmp.path().join("marker").exists());
    }

    /// A call that is already cancelled starts no process, in the foreground
    /// or as a job that would outlive it.
    #[tokio::test]
    async fn a_cancelled_call_starts_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let jobs = Arc::new(JobTable::new());
        let bash = tool(&tmp).with_jobs(Arc::clone(&jobs));
        let cancel = CancellationToken::new();
        cancel.cancel();
        for args in [
            r#"{"command":"touch ran","background":true}"#,
            r#"{"command":"touch ran"}"#,
        ] {
            let output = bash.run(args, &cancel).await;
            assert!(output.content.contains("cancelled"), "{}", output.content);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !tokio::fs::try_exists(tmp.path().join("ran")).await.unwrap(),
            "a cancelled call ran its command"
        );
    }

    #[tokio::test]
    async fn job_unavailable_sandbox_falls_back_in_auto() {
        let tmp = tempfile::tempdir().unwrap();
        let jobs = Arc::new(JobTable::new());
        let bash = tool(&tmp)
            .with_launcher(fake_launcher(&tmp, UNAVAILABLE_SCRIPT, Fallback::Auto).await)
            .with_jobs(Arc::clone(&jobs));
        let started = bash
            .run(
                r#"{"command":"echo plain","background":true}"#,
                &CancellationToken::new(),
            )
            .await;
        assert!(
            started.content.starts_with("job 1 started"),
            "{}",
            started.content
        );
        assert!(bash.disabled.load(Ordering::Relaxed));
        let job = crate::job::JobTool::new(jobs);
        let output = job.run(r#"{"id":1}"#, &CancellationToken::new()).await;
        assert!(output.content.ends_with("\nplain"), "{}", output.content);
    }

    #[tokio::test]
    async fn job_contained_start_with_no_sandbox_waits_for_a_person() {
        let tmp = tempfile::tempdir().unwrap();
        let jobs = Arc::new(JobTable::new());
        let bash = tool(&tmp)
            .with_launcher(fake_launcher(&tmp, UNAVAILABLE_SCRIPT, Fallback::Auto).await)
            .with_jobs(Arc::clone(&jobs));
        let output = bash
            .run_contained(
                r#"{"command":"echo one","background":true}"#,
                &CancellationToken::new(),
            )
            .await;
        assert!(output.is_none(), "no fallback for a contained start");
        assert!(!jobs.any());
    }

    #[tokio::test]
    async fn bad_args_are_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let output = run(&tmp, "not json").await;
        assert!(output.is_error);
    }

    #[test]
    fn bash_main_arg_is_command() {
        let tmp = tempfile::tempdir().unwrap();
        let bash = tool(&tmp);
        assert_eq!(bash.main_arg(), Some("command"));
        assert_eq!(
            bash.effects(r#"{"command":"ls"}"#),
            reagent_agent::tool::Effects::default()
        );
    }
}

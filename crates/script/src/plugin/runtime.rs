//! The one thread every plugin runs on: for each plugin a QuickJS runtime of its
//! own, its context, and the persistent handles of what that plugin registered.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex, Weak};
use std::task::Poll;
use std::time::{Duration, Instant};

use reagent_tools::job::JobTable;
use rquickjs::function::{Opt, Rest, This};
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::{
    AsyncContext, AsyncRuntime, Ctx, Error, Exception, Function, IntoJs, Module, Object,
    Persistent, Promise, Result as JsResult, Value,
};
use serde_json::Value as JsonValue;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

use super::api::{self, Host, OnTimeout, Slot, Staging};
use super::lock::{self, Lock};
use super::manifest::{self, Found, Manifest};
use super::{CommandInfo, Live, Notes, Role};

/// The most bytes one plugin's runtime may allocate.
const PLUGIN_MEMORY: usize = 64 * 1024 * 1024;

/// What QuickJS answers when a runtime reaches its memory cap.
const OUT_OF_MEMORY: &str = "out of memory";

/// How long one JS call may run before a note says it is slow.
const SLOW: Duration = Duration::from_secs(1);

/// How long one slice of JS may run before the runtime stops it: a slice is one
/// job or one callback, which the host runs between two polls of its own.
const STOP: Duration = Duration::from_secs(5);

/// How long one plugin command may wait on the promise it handed back, which
/// is also the `timeoutMs` of a tool that names none. A hook, a listener and a
/// timer callback wait [`STOP`] instead.
const LONG: Duration = Duration::from_secs(120);

/// What a plugin call that did not answer says when it was cut short, with the
/// budget that ended it.
fn stopped_after(limit: Duration) -> String {
    format!("the plugin call was stopped after {} s", seconds(limit))
}

/// A budget in seconds as a person writes it: `120`, or `1.5` for 1500 ms.
fn seconds(limit: Duration) -> String {
    let millis = limit.as_millis();
    if millis.is_multiple_of(1000) {
        return (millis / 1000).to_string();
    }
    let text = format!("{}.{:03}", millis / 1000, millis % 1000);
    text.trim_end_matches('0').to_string()
}

/// What a tool call answers when the run cancelled it.
const CANCELLED: &str = "cancelled";

/// The most timers that may be waiting at once.
const TIMERS: usize = 1024;

/// The most timer futures that may be alive at once, counting the ones a
/// `clearTimeout` has ended but the scheduler has not dropped yet.
const RUNNING: usize = 16384;

/// The longest delay a timer may take, in milliseconds: about 24 days.
const LONGEST: f64 = 2_147_483_647.0;

/// One request the async side makes of the plugin thread.
pub(crate) enum Job {
    /// Loads every plugin under this root.
    Load {
        /// The folder to read.
        root: PathBuf,
        /// The folder a relative path of a plugin resolves against.
        session: PathBuf,
        /// The state folder a plugin's cookies are saved under.
        state: PathBuf,
        /// The sandbox helper every child process of a plugin starts through,
        /// and `None` when this run has no sandbox.
        sandbox: Option<PathBuf>,
        /// The plugins this load takes: a normal run's, or the gateway's.
        role: Role,
        /// Carries the report back.
        reply: oneshot::Sender<LoadReport>,
    },
    /// Runs one plugin tool.
    Run {
        /// The tool's name.
        tool: String,
        /// Its arguments, as JSON text.
        args: String,
        /// Answers when the run cancels this call, which drops the promise it
        /// handed back and runs the `onCancel` it registered.
        cancel: oneshot::Receiver<()>,
        /// Carries the result back.
        reply: oneshot::Sender<RunReply>,
    },
    /// Runs one slash command.
    Command {
        /// The command's name, without the slash.
        name: String,
        /// The rest of the user's line, as one string.
        args: String,
        /// Carries the text to show back, if any.
        reply: oneshot::Sender<Option<String>>,
    },
    /// Runs the `tool.call` chain of one call.
    Call {
        /// The tool's name.
        tool: String,
        /// Its arguments, as JSON text.
        args: String,
        /// Carries the verdict back.
        reply: oneshot::Sender<CallReply>,
    },
    /// Runs the `tool.result` chain of one call.
    Result {
        /// The tool's name.
        tool: String,
        /// Its arguments, as JSON text.
        args: String,
        /// The text the call produced.
        text: String,
        /// Whether the call failed.
        is_error: bool,
        /// Carries the rewritten result back.
        reply: oneshot::Sender<ResultReply>,
    },
    /// Runs the `turn.end` chain of one turn.
    Turn {
        /// The 1-based index of the turn.
        index: u32,
        /// Whether the turn ran a tool.
        ran_tools: bool,
        /// The assistant reply's text.
        text: String,
        /// Carries the follow-up texts back.
        reply: oneshot::Sender<Vec<String>>,
    },
    /// Hands one event to every listener waiting on it.
    Event {
        /// The event's name.
        name: String,
        /// What the listener sees.
        payload: JsonValue,
        /// The one plugin that hears it, or `None` for all.
        to: Option<String>,
    },
    /// Hands one frame of a session to the plugin that started it.
    Session {
        /// The plugin that started the session, as its manifest names it.
        plugin: String,
        /// The session the frame came from.
        id: String,
        /// What the plugin's listeners see.
        event: JsonValue,
    },
}

/// What loading reported: the tools to offer, the commands to list and which
/// chains exist.
#[derive(Default)]
pub(crate) struct LoadReport {
    /// The tools the plugins registered, in load order.
    pub tools: Vec<ToolInfo>,
    /// The commands the plugins registered, in load order.
    pub commands: Vec<CommandInfo>,
    /// How many plugins loaded.
    pub loaded: usize,
    /// The manifest names of the plugins that loaded, in load order.
    pub names: Vec<String>,
    /// Whether any plugin installed a `tool.call` layer.
    pub call: bool,
    /// Whether any plugin installed a `tool.result` layer.
    pub result: bool,
    /// Whether any plugin installed a `turn.end` layer.
    pub turn: bool,
    /// Whether any plugin may start sessions.
    pub sessions: bool,
    /// The names of the plugins that may start sessions, in load order.
    pub speakers: Vec<String>,
    /// A bit per event some listener waits on.
    pub events: u32,
}

/// One registered tool, as the async side offers it to the model.
pub(crate) struct ToolInfo {
    /// The name the model calls.
    pub name: String,
    /// What the tool does.
    pub description: String,
    /// The JSON Schema of its arguments.
    pub parameters: JsonValue,
}

/// What one run of a plugin tool produced.
pub(crate) struct RunReply {
    /// The text the model sees.
    pub text: String,
    /// Whether the tool failed.
    pub is_error: bool,
}

/// What the `tool.call` chain decided.
pub(crate) enum CallReply {
    /// Run the call with its arguments as they are.
    Keep,
    /// Run the call with these arguments, as JSON text.
    Args(String),
    /// Do not run the call, for this reason.
    Block(String),
}

/// What the `tool.result` chain made of a call's output: only what a layer
/// replaced, so the rest of the output reaches the model as it was.
pub(crate) struct ResultReply {
    /// The text a layer replaced, if any did.
    pub text: Option<String>,
    /// Whether a layer replaced the error flag, if any did.
    pub is_error: Option<bool>,
}

/// Why one JS call did not answer.
enum Failed {
    /// It threw, with this message.
    Threw(String),
    /// The watchdog stopped it, or a promise it handed back never settled: a
    /// note already says so, and this is the budget that ended it.
    Stopped(Duration),
}

/// Starts the plugin thread, with the notes the plugins raise and the run its
/// hook payloads name.
pub(crate) fn start(
    notes: Arc<Mutex<Notes>>,
    served: Arc<Mutex<Served>>,
) -> Option<(Sender<Job>, Arc<Live>)> {
    let wake = match notes.lock() {
        Ok(notes) => notes.wake(),
        Err(broken) => broken.into_inner().wake(),
    };
    let live = Arc::new(Live::new(wake, Arc::clone(&notes)));
    let (jobs, queue) = tokio::sync::mpsc::channel(super::JOBS);
    let hosting = Arc::clone(&live);
    std::thread::Builder::new()
        .name("plugin".into())
        .spawn(move || host(queue, notes, hosting, served))
        .ok()?;
    Some((jobs, live))
}

/// The thread's whole life: one runtime and one context per plugin, one job at
/// a time.
///
/// The thread has a tokio runtime of its own, so a plugin may hand back a
/// promise that a timer or a future settles: the host waits for it while the
/// runtime drives its own jobs.
fn host(
    queue: Receiver<Job>,
    notes: Arc<Mutex<Notes>>,
    live: Arc<Live>,
    served: Arc<Mutex<Served>>,
) {
    // I/O is what a plugin's `fetch` needs: its requests run on this runtime,
    // on this thread.
    let started = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build();
    let Ok(runtime) = started else {
        note(
            &notes,
            "plugins: the JavaScript runtime did not start".into(),
        );
        return;
    };
    // Local tasks run on this thread and are never sent anywhere else, which
    // is what a QuickJS runtime needs; `block_on` polls them while the host
    // waits for its next job.
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, serve(queue, notes, live, served));
}

/// The async host of the plugin thread: one runtime per plugin, and the jobs of
/// every plugin answered in load order.
///
/// The host owns no QuickJS runtime of its own: each instance drives the
/// promise jobs and the spawned futures (its timers) of its own runtime through
/// the pump of its own `async_with`, while this waits for the next job.
async fn serve(
    mut queue: Receiver<Job>,
    notes: Arc<Mutex<Notes>>,
    live: Arc<Live>,
    served: Arc<Mutex<Served>>,
) {
    let mut fleet = Fleet::new(notes, live, served);
    while let Some(job) = queue.recv().await {
        match job {
            Job::Load {
                root,
                session,
                state,
                sandbox,
                role,
                reply,
            } => {
                super::node::session(&session);
                super::node::state(&state);
                super::node::sandbox(sandbox);
                let report = fleet.load(&root, role).await;
                let _ = reply.send(report);
            }
            Job::Run {
                tool,
                args,
                cancel,
                reply,
            } => {
                let out = fleet.run(&tool, &args, cancel).await;
                let _ = reply.send(out);
            }
            Job::Command { name, args, reply } => {
                let out = fleet.command(&name, &args).await;
                let _ = reply.send(out);
            }
            Job::Call { tool, args, reply } => {
                let out = fleet.call(&tool, &args).await;
                let _ = reply.send(out);
            }
            Job::Result {
                tool,
                args,
                text,
                is_error,
                reply,
            } => {
                let out = fleet.result(&tool, &args, (text, is_error)).await;
                let _ = reply.send(out);
            }
            Job::Turn {
                index,
                ran_tools,
                text,
                reply,
            } => {
                let out = fleet.turn(index, ran_tools, &text).await;
                let _ = reply.send(out);
            }
            Job::Event { name, payload, to } => fleet.event(&name, &payload, to.as_deref()).await,
            Job::Session { plugin, id, event } => fleet.session(&plugin, &id, &event),
        }
    }
    fleet.stop().await;
}

/// What the host sends one instance: a job of its own plugin, or its share of a
/// chain the host runs across the plugins.
enum InJob {
    /// Runs one of this plugin's tools.
    Run {
        /// The tool's name.
        tool: String,
        /// Its arguments, as JSON text.
        args: String,
        /// Answers when the run cancels this call.
        cancel: oneshot::Receiver<()>,
        /// Carries the result back.
        reply: oneshot::Sender<RunReply>,
    },
    /// Runs one of this plugin's slash commands.
    Command {
        /// The command's name, without the slash.
        name: String,
        /// The rest of the user's line, as one string.
        args: String,
        /// Carries the text to show back, if any.
        reply: oneshot::Sender<Option<String>>,
    },
    /// Runs this plugin's `tool.call` layers on these arguments.
    Call {
        /// The tool's name.
        tool: String,
        /// The arguments as they stand, as JSON text.
        args: String,
        /// Carries what the layers made of them back.
        reply: oneshot::Sender<Step>,
    },
    /// Runs this plugin's `tool.result` layers on this output.
    Result {
        /// The tool's name.
        tool: String,
        /// Its arguments, as JSON text.
        args: String,
        /// The text the call produced, as it stands.
        text: String,
        /// Whether the call failed, as it stands.
        is_error: bool,
        /// Carries what the layers replaced back.
        reply: oneshot::Sender<ResultReply>,
    },
    /// Runs this plugin's `turn.end` layers on one turn.
    Turn {
        /// The 1-based index of the turn.
        index: u32,
        /// Whether the turn ran a tool.
        ran_tools: bool,
        /// The assistant reply's text.
        text: String,
        /// Carries the follow-up texts back.
        reply: oneshot::Sender<Vec<String>>,
    },
    /// Hands one event to this plugin's listeners.
    Event {
        /// The event's name.
        name: String,
        /// What the listener sees.
        payload: JsonValue,
        /// Answers once every listener of this plugin ran.
        reply: oneshot::Sender<()>,
    },
    /// Hands one frame of one of this plugin's sessions to its listeners.
    Session {
        /// The session the frame came from.
        id: String,
        /// What the listener sees.
        event: JsonValue,
    },
}

/// What one instance loaded: what the report offers, and which chains it takes
/// part in.
struct InstanceLoad {
    /// The tools and commands it registered.
    owned: Owned,
    /// The chains and the events it has a share of.
    shares: Shares,
}

/// Which chains one plugin joined, and which events it waits on.
#[derive(Clone, Copy, Default)]
struct Shares {
    /// Whether it installed a `tool.call` layer.
    call: bool,
    /// Whether it installed a `tool.result` layer.
    result: bool,
    /// Whether it installed a `turn.end` layer.
    turn: bool,
    /// Whether its manifest grants the session permission.
    sessions: bool,
    /// A bit per event some listener of its waits on.
    events: u32,
}

/// What every instance shares with the thread: where notes go, what the plugins
/// raise, the names already taken and the run its payloads name.
#[derive(Clone)]
struct Shared {
    /// Where a note leaves its text.
    notes: Arc<Mutex<Notes>>,
    /// The panels, messages and jobs the plugins raise.
    live: Arc<Live>,
    /// Every tool name taken, so a duplicate throws at load.
    names: Rc<RefCell<HashSet<String>>>,
    /// Every command name taken, so a duplicate is refused.
    command_names: Rc<RefCell<HashSet<String>>>,
    /// The gateway's channel for `reagent.gateway.answer`, and `None` for a
    /// load that is not the gateway's: the object is absent from a normal
    /// plugin's `reagent`.
    gateway: Option<tokio::sync::mpsc::UnboundedSender<super::AnswerAsk>>,
    /// The run's channel for `reagent.sessions`, and `None` for a load whose
    /// run has no host for the sessions a plugin starts.
    sessions: Option<tokio::sync::mpsc::UnboundedSender<super::SessionAsk>>,
    /// Whether this load may start no session at all, which is the load of a
    /// worker a session started.
    sealed: bool,
    /// The folder and the session every hook payload names.
    served: Arc<Mutex<Served>>,
}

/// The run a plugin thread serves, as its hook payloads name it: the folder it
/// works in, which is absolute, and the session it writes.
#[derive(Default)]
pub(crate) struct Served {
    /// The folder, which the host names before the first tool call runs.
    folder: PathBuf,
    /// The session id, which a run that keeps none leaves empty.
    session: Option<String>,
    /// The session's jobs, which `reagent.jobs` lists. Weak, so the plugin
    /// thread never keeps a table, and the jobs it kills on drop, alive.
    jobs: Weak<JobTable>,
}

impl Served {
    /// Names the run the plugins serve.
    pub(crate) fn name(&mut self, folder: &Path, session: Option<&str>) {
        if self.folder != folder {
            self.folder = folder.to_path_buf();
        }
        if self.session.as_deref() != session {
            self.session = session.map(ToOwned::to_owned);
        }
    }

    /// Names the jobs of the run's session.
    pub(crate) fn watch_jobs(&mut self, jobs: &Arc<JobTable>) {
        self.jobs = Arc::downgrade(jobs);
    }

    /// The jobs of the run's session, while the run still holds them.
    pub(crate) fn jobs(&self) -> Option<Arc<JobTable>> {
        self.jobs.upgrade()
    }
}

/// The instances of the plugin thread, in load order, and the maps that find
/// the one that answers a tool or a command.
struct Fleet {
    /// What every instance shares.
    shared: Shared,
    /// One entry per plugin that loaded, in load order.
    instances: Vec<Instance>,
    /// The position in `instances` of the plugin that owns each tool.
    tools: HashMap<String, usize>,
    /// The same for each command.
    commands: HashMap<String, usize>,
    /// The Node index the next plugin takes. It only grows: a plugin that
    /// failed leaves the fleet, and its index is never given again.
    next: usize,
}

/// One plugin's task: its queue and the runtime behind it.
struct Instance {
    /// The plugin's name, which is what a frame of a session it started names.
    name: String,
    /// The queue of its task.
    jobs: Sender<InJob>,
    /// Its task, awaited when the fleet ends.
    task: tokio::task::JoinHandle<()>,
    /// Which chains and events it takes part in.
    shares: Shares,
}

impl Fleet {
    fn new(notes: Arc<Mutex<Notes>>, live: Arc<Live>, served: Arc<Mutex<Served>>) -> Self {
        Self {
            shared: Shared {
                notes,
                live,
                names: Rc::new(RefCell::new(HashSet::new())),
                command_names: Rc::new(RefCell::new(HashSet::new())),
                gateway: None,
                sessions: None,
                sealed: false,
                served,
            },
            instances: Vec::new(),
            tools: HashMap::new(),
            commands: HashMap::new(),
            next: 0,
        }
    }

    /// Starts one instance per plugin folder under `root`, in folder order.
    ///
    /// A plugin whose role is not the one this load takes is skipped without a
    /// word: a normal run loads everything but the gateway plugins, and the
    /// gateway loads only them.
    async fn load(&mut self, root: &Path, role: Role) -> LoadReport {
        self.shared.gateway = role.answers();
        self.shared.sessions = role.sessions();
        self.shared.sealed = role.sealed();
        let mut report = LoadReport::default();
        #[expect(
            clippy::disallowed_methods,
            reason = "runs on the plugin thread, off the async runtime"
        )]
        let Ok(entries) = std::fs::read_dir(root) else {
            return report;
        };
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            // A folder whose name starts with `.` is an install's staging
            // folder or the one an update set aside: never a plugin to run.
            .filter(|entry| !entry.file_name().as_encoded_bytes().starts_with(b"."))
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        dirs.sort();
        // Each name loaded so far and the folder it came from: the manifest name
        // is what panels are prefixed with, so two plugins may not share it.
        let mut names: Vec<(String, PathBuf)> = Vec::new();
        // Every attempted plugin takes an index of its own, whether it loads or
        // not: its Node state is registered before its first line runs.
        for dir in dirs {
            let folder = dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let manifest = match manifest::read(&dir) {
                Found::Skipped => continue,
                Found::Bad(reason) => {
                    note(&self.shared.notes, format!("plugin {folder}: {reason}"));
                    continue;
                }
                Found::Plugin(manifest) => manifest,
            };
            if !role.takes(manifest.role) {
                continue;
            }
            // An installed plugin runs only the bytes its install pinned; one
            // the user wrote has no lockfile and loads as before.
            let pins = match lock::read(&dir) {
                Err(reason) => {
                    note(&self.shared.notes, format!("plugin {folder}: {reason}"));
                    continue;
                }
                Ok(None) => None,
                Ok(Some(lock)) => match pinned(&manifest, &lock) {
                    Ok(pins) => Some(Arc::new(pins)),
                    Err(reason) => {
                        note(
                            &self.shared.notes,
                            format!(
                                "plugin {folder}: the files differ from its lockfile: {reason}"
                            ),
                        );
                        continue;
                    }
                },
            };
            let name = manifest.name.clone();
            if let Some((_, taken)) = names.iter().find(|(taken, _)| *taken == name) {
                note(
                    &self.shared.notes,
                    format!(
                        "plugin {folder}: the name '{name}' is already taken by the plugin at {}",
                        taken.display()
                    ),
                );
                continue;
            }
            let index = self.next;
            self.next += 1;
            let (at, loaded) = self.start(index, manifest, pins);
            let loaded = loaded.await;
            if !matches!(loaded, Ok(Ok(_))) {
                // Its runtime ends on its own; waiting for it here frees its
                // memory and its Node state before the next plugin starts.
                if let Some(gone) = self.instances.pop() {
                    drop(gone.jobs);
                    let _ = gone.task.await;
                }
            }
            match loaded {
                Ok(Ok(loaded)) => {
                    report.names.push(name.clone());
                    names.push((name.clone(), dir));
                    self.instances[at].shares = loaded.shares;
                    for tool in &loaded.owned.tools {
                        self.tools.insert(tool.name.clone(), at);
                    }
                    for command in &loaded.owned.commands {
                        self.commands.insert(command.name.clone(), at);
                    }
                    report.loaded += 1;
                    report.tools.extend(loaded.owned.tools);
                    report.commands.extend(loaded.owned.commands);
                    report.call |= loaded.shares.call;
                    report.result |= loaded.shares.result;
                    report.turn |= loaded.shares.turn;
                    report.sessions |= loaded.shares.sessions;
                    if loaded.shares.sessions {
                        report.speakers.push(name.clone());
                    }
                    report.events |= loaded.shares.events;
                }
                Ok(Err(Failed::Threw(reason))) => {
                    note(&self.shared.notes, format!("plugin {folder}: {reason}"));
                }
                Ok(Err(Failed::Stopped(_))) | Err(_) => {}
            }
        }
        report
    }

    /// Starts the instance of one plugin, and answers the position it took in
    /// the fleet and the queue its load answers on.
    fn start(
        &mut self,
        index: usize,
        manifest: Manifest,
        pins: Option<Arc<Pinned>>,
    ) -> (usize, oneshot::Receiver<Result<InstanceLoad, Failed>>) {
        let (jobs, queue) = tokio::sync::mpsc::channel(super::JOBS);
        let (reply, loaded) = oneshot::channel();
        let name = manifest.name.clone();
        let task = tokio::task::spawn_local(instance(
            index,
            manifest,
            pins,
            queue,
            self.shared.clone(),
            reply,
        ));
        self.instances.push(Instance {
            name,
            jobs,
            task,
            shares: Shares::default(),
        });
        (self.instances.len() - 1, loaded)
    }

    /// Hands one frame of the session `id` to the plugin `plugin` that started
    /// it, and to no other: a plugin that did not start the session has no
    /// listener that matches.
    fn session(&self, plugin: &str, id: &str, event: &JsonValue) {
        for at in self
            .instances
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.name == plugin)
            .map(|(at, _)| at)
        {
            let job = InJob::Session {
                id: id.to_owned(),
                event: event.clone(),
            };
            // A frame the full queue cannot take is dropped: the plugin thread
            // has a job of its own running, and waiting here would stop this
            // one for as long as that takes.
            let _ = self.instances[at].jobs.try_send(job);
        }
    }

    /// Runs one plugin tool on the instance that owns its name.
    async fn run(&self, tool: &str, args: &str, cancel: oneshot::Receiver<()>) -> RunReply {
        let unknown = || RunReply {
            text: format!("no plugin tool is named '{tool}'"),
            is_error: true,
        };
        let Some(instance) = self.tools.get(tool).and_then(|at| self.instances.get(*at)) else {
            return unknown();
        };
        let (reply, answer) = oneshot::channel();
        let job = InJob::Run {
            tool: tool.to_string(),
            args: args.to_string(),
            cancel,
            reply,
        };
        if instance.jobs.send(job).await.is_err() {
            return unknown();
        }
        match answer.await {
            Ok(out) => out,
            Err(_) => unknown(),
        }
    }

    /// Runs one slash command on the instance that owns its name.
    async fn command(&self, name: &str, args: &str) -> Option<String> {
        let unknown = || Some(format!("plugins: no command is named '/{name}'"));
        let Some(instance) = self
            .commands
            .get(name)
            .and_then(|at| self.instances.get(*at))
        else {
            return unknown();
        };
        let (reply, answer) = oneshot::channel();
        let job = InJob::Command {
            name: name.to_string(),
            args: args.to_string(),
            reply,
        };
        if instance.jobs.send(job).await.is_err() {
            return unknown();
        }
        answer.await.ok().unwrap_or_else(unknown)
    }

    /// Walks the `tool.call` layers in load order, each plugin on the arguments
    /// the one before it made.
    async fn call(&self, tool: &str, args: &str) -> CallReply {
        // The text goes to each plugin as it is, and is written again only
        // when a layer replaced it: each instance parses what it gets.
        let mut current: Option<String> = None;
        for instance in self.instances.iter().filter(|entry| entry.shares.call) {
            let (reply, answer) = oneshot::channel();
            let job = InJob::Call {
                tool: tool.to_string(),
                args: current.as_deref().unwrap_or(args).to_string(),
                reply,
            };
            if instance.jobs.send(job).await.is_err() {
                continue;
            }
            match answer.await {
                Ok(Step::Keep) => {}
                Ok(Step::Args(next)) => current = Some(next.to_string()),
                Ok(Step::Block(reason)) => return CallReply::Block(reason),
                Err(_) => {}
            }
        }
        match current {
            Some(next) => CallReply::Args(next),
            None => CallReply::Keep,
        }
    }

    /// Walks the `tool.result` layers in load order, each plugin on the output
    /// the one before it made.
    async fn result(&self, tool: &str, args: &str, first: (String, bool)) -> ResultReply {
        let (mut text, mut is_error) = first;
        let mut said = (None, None);
        for instance in self.instances.iter().filter(|entry| entry.shares.result) {
            let (reply, answer) = oneshot::channel();
            let job = InJob::Result {
                tool: tool.to_string(),
                args: args.to_string(),
                text: text.clone(),
                is_error,
                reply,
            };
            if instance.jobs.send(job).await.is_err() {
                continue;
            }
            let Ok(next) = answer.await else {
                continue;
            };
            if let Some(next) = next.text {
                text = next.clone();
                said.0 = Some(next);
            }
            if let Some(next) = next.is_error {
                is_error = next;
                said.1 = Some(next);
            }
        }
        ResultReply {
            text: said.0,
            is_error: said.1,
        }
    }

    /// Walks the `turn.end` layers in load order and keeps every follow-up.
    async fn turn(&self, index: u32, ran_tools: bool, text: &str) -> Vec<String> {
        let mut follow = Vec::new();
        for instance in self.instances.iter().filter(|entry| entry.shares.turn) {
            let (reply, answer) = oneshot::channel();
            let job = InJob::Turn {
                index,
                ran_tools,
                text: text.to_string(),
                reply,
            };
            if instance.jobs.send(job).await.is_err() {
                continue;
            }
            if let Ok(next) = answer.await {
                follow.extend(next);
            }
        }
        follow
    }

    /// Hands one event to every instance that waits on it, in load order, or
    /// to the one named `to` only.
    async fn event(&self, name: &str, payload: &JsonValue, to: Option<&str>) {
        let Some(bit) = api::event_bit(name) else {
            return;
        };
        for instance in self
            .instances
            .iter()
            .filter(|entry| entry.shares.events & bit != 0 && to.is_none_or(|to| entry.name == to))
        {
            let (reply, answer) = oneshot::channel();
            let job = InJob::Event {
                name: name.to_string(),
                payload: payload.clone(),
                reply,
            };
            if instance.jobs.send(job).await.is_err() {
                continue;
            }
            let _ = answer.await;
        }
    }

    /// Ends every instance and waits for each one: every runtime clears its
    /// timers and frees its Node state before this answers.
    async fn stop(self) {
        let mut tasks = Vec::with_capacity(self.instances.len());
        for instance in self.instances {
            drop(instance.jobs);
            tasks.push(instance.task);
        }
        for task in tasks {
            let _ = task.await;
        }
        super::node::drop_shared();
    }
}

/// One plugin's whole life: its own runtime, its own context, its own watchdog,
/// its own timers and its own Node state, on the plugin thread.
///
/// Everything from the setup to the last job runs inside one `async_with`, the
/// rquickjs half of [`AsyncRuntime::drive`]: while the closure waits for the
/// next job, that future runs the pending promise jobs of this runtime and polls
/// the futures its plugin spawned (its timers), and it holds the runtime lock
/// only while it polls. Driving a runtime as a second task instead would race
/// its `async_with` for that lock, so the pump of the one `async_with` is what
/// drives it.
async fn instance(
    index: usize,
    manifest: Manifest,
    pins: Option<Arc<Pinned>>,
    mut queue: Receiver<InJob>,
    shared: Shared,
    loaded: oneshot::Sender<Result<InstanceLoad, Failed>>,
) {
    let Ok(runtime) = AsyncRuntime::new() else {
        note(
            &shared.notes,
            "plugins: the JavaScript runtime did not start".into(),
        );
        let _ = loaded.send(Err(Failed::Stopped(STOP)));
        return;
    };
    runtime.set_memory_limit(PLUGIN_MEMORY).await;
    let watch = Rc::new(Watch::new());
    runtime.set_interrupt_handler(Some(watch.handler())).await;
    let loader = PluginLoader {
        folder: manifest.dir.clone(),
        pins,
    };
    runtime.set_loader(loader.clone(), loader).await;
    let Ok(context) = AsyncContext::full(&runtime).await else {
        note(
            &shared.notes,
            "plugins: the JavaScript context did not start".into(),
        );
        let _ = loaded.send(Err(Failed::Stopped(STOP)));
        return;
    };
    context
        .async_with(async move |ctx| {
            // The timers of this context, emptied before it ends so no callback
            // outlives it.
            let clock = Rc::new(Timers::default());
            if let Err(error) = timers(&ctx, &clock, &watch, &shared.notes) {
                note(
                    &shared.notes,
                    format!("plugins: the timers did not start: {error}"),
                );
            }
            // The Node modules of this context, and the `process` object they
            // read, which this holds out of the globals; dropped here, before
            // the context it belongs to ends.
            #[cfg(feature = "node")]
            let held = match super::node::setup(&ctx, index).await {
                Ok(held) => Some(held),
                Err(error) => {
                    note(
                        &shared.notes,
                        format!("plugins: the node modules did not start: {error}"),
                    );
                    None
                }
            };
            let mut engine =
                Engine::new(Rc::clone(&shared.names), Rc::clone(&shared.command_names));
            let outcome = load_one(&ctx, &mut engine, &manifest, &watch, &shared, index).await;
            let shares = Shares {
                call: !engine.call.is_empty(),
                result: !engine.result.is_empty(),
                turn: !engine.turn.is_empty(),
                sessions: manifest.permissions.sessions,
                events: engine
                    .listeners
                    .iter()
                    .filter_map(|listener| api::event_bit(&listener.event))
                    .fold(0, |bits, bit| bits | bit),
            };
            // A plugin that did not load answers no job: its runtime ends here.
            let serves = outcome.is_ok();
            let _ = loaded.send(outcome.map(|owned| InstanceLoad { owned, shares }));
            if serves {
                let mut waiting = Waiting {
                    queue: &mut queue,
                    watch: &watch,
                    notes: &shared.notes,
                    ctx: &ctx,
                    window: None,
                };
                while let Some(job) = (&mut waiting).await {
                    answer(&ctx, &engine, &watch, &shared, job).await;
                }
            }
            clock.clear();
            #[cfg(feature = "node")]
            drop(held);
        })
        .await;
}

/// Answers one job of this plugin's queue.
async fn answer(ctx: &Ctx<'_>, engine: &Engine, watch: &Rc<Watch>, shared: &Shared, job: InJob) {
    let notes = &shared.notes;
    match job {
        InJob::Run {
            tool,
            args,
            cancel,
            reply,
        } => {
            let out = run_tool(ctx, engine, watch, notes, &tool, &args, cancel).await;
            let _ = reply.send(out);
        }
        InJob::Command { name, args, reply } => {
            let out = run_command(ctx, engine, watch, notes, &name, &args).await;
            let _ = reply.send(out);
        }
        InJob::Call { tool, args, reply } => {
            let out = chain_call(ctx, engine, watch, shared, &tool, &args).await;
            let _ = reply.send(out);
        }
        InJob::Result {
            tool,
            args,
            text,
            is_error,
            reply,
        } => {
            let out =
                chain_result(ctx, engine, watch, shared, &tool, &args, (text, is_error)).await;
            let _ = reply.send(out);
        }
        InJob::Turn {
            index,
            ran_tools,
            text,
            reply,
        } => {
            let out = chain_turn(ctx, engine, watch, notes, index, ran_tools, &text).await;
            let _ = reply.send(out);
        }
        InJob::Event {
            name,
            payload,
            reply,
        } => {
            fire(ctx, engine, watch, notes, &name, &payload).await;
            let _ = reply.send(());
        }
        InJob::Session { id, event } => {
            fire_session(ctx, engine, watch, notes, &id, &event).await;
        }
    }
}

/// The interrupt handler's clock: the windows of JS that run now.
///
/// A call may hand back a promise, a timer callback may run while it waits, and
/// the wait for the next job runs promise jobs: the windows overlap without
/// nesting last-in-first-out, so each one carries an id and ends by it, and the
/// handler watches the window whose deadline comes first.
struct Watch {
    /// When the runtime started, which every deadline counts from.
    start: Instant,
    /// The live windows, in the order they began.
    arms: RefCell<Vec<Arm>>,
    /// The id the last window took.
    last: Cell<u64>,
    /// When the slice of JS that runs now began: each job and each callback
    /// gets [`STOP`] of its own, so a call waiting on a promise may wait
    /// [`LONG`] without letting one job spin that long.
    slice: Cell<u64>,
}

/// One window of JS under the watchdog.
struct Arm {
    /// What ends the window.
    id: u64,
    /// When the window began, in nanoseconds after the runtime's start.
    began: u64,
    /// When a promise the window waits on may no longer settle, in the same
    /// unit.
    deadline: u64,
    /// How long the window may wait: [`STOP`] for a hook, a listener and a
    /// timer callback, [`LONG`] for a tool and a command.
    limit: Duration,
    /// Whether the window belongs to the wait for the next job, which has no
    /// call to name in a note.
    idle: bool,
    /// Whether the window passed [`SLOW`].
    slow: bool,
    /// The budget the handler stopped the window with.
    fired: Option<Duration>,
}

impl Watch {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            arms: RefCell::new(Vec::new()),
            last: Cell::new(0),
            slice: Cell::new(0),
        }
    }

    /// The handler QuickJS calls while it runs JS.
    fn handler(self: &Rc<Self>) -> Box<dyn FnMut() -> bool + 'static> {
        let watch = Rc::clone(self);
        Box::new(move || watch.check())
    }

    /// Notes every window past [`SLOW`], and stops the one whose deadline comes
    /// first, unless that is a window of the wait the runtime runs under.
    fn check(&self) -> bool {
        // No arm is borrowed while JS runs: `begin` and `end` take their borrow
        // on either side of the window they arm. A borrow that is somehow held
        // runs the window unarmed rather than panicking on this thread.
        let Ok(mut arms) = self.arms.try_borrow_mut() else {
            return false;
        };
        // The wait's window covers promise jobs no call asked for, and it notes
        // their stop itself: a call or a timer callback under way is what the
        // handler stops.
        let idle_only = arms.iter().all(|arm| arm.idle);
        let now = self.elapsed();
        let slow = SLOW.as_nanos() as u64;
        // The slice of JS that runs now stops at its own budget, whatever the
        // window it runs in may wait for.
        let slice = self.slice.get() + STOP.as_nanos() as u64;
        let mut first = None;
        let mut deadline = u64::MAX;
        let mut budget = STOP;
        for (at, arm) in arms.iter_mut().enumerate() {
            // Each window has its own clock: one that began before this window
            // is slow even while the JS of a later one runs.
            if now >= arm.began + slow {
                arm.slow = true;
            }
            if !idle_only && arm.idle {
                continue;
            }
            let (fire, limit) = if slice < arm.deadline {
                (slice, STOP)
            } else {
                (arm.deadline, arm.limit)
            };
            if fire < deadline {
                deadline = fire;
                budget = limit;
                first = Some(at);
            }
        }
        let Some(first) = first else {
            return false;
        };
        if now < deadline {
            return false;
        }
        arms[first].fired = Some(budget);
        true
    }

    /// Starts a new slice of JS: the runtime is about to run the jobs and the
    /// callbacks of one poll, and each of them gets [`STOP`] of its own.
    fn touch(&self) {
        self.slice.set(self.elapsed());
    }

    /// How long the runtime has run, in nanoseconds.
    fn elapsed(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    /// Arms the deadline of one call, hook or timer callback about to run, with
    /// the budget it may wait on its promise.
    fn begin(&self, limit: Duration) -> u64 {
        self.arm(limit, false)
    }

    /// Arms one window of the wait for the next job.
    fn begin_idle(&self) -> u64 {
        self.arm(STOP, true)
    }

    /// Arms one window, and answers with its id.
    fn arm(&self, limit: Duration, idle: bool) -> u64 {
        let began = self.elapsed();
        self.slice.set(began);
        let id = self.last.get().wrapping_add(1);
        self.last.set(id);
        self.arms.borrow_mut().push(Arm {
            id,
            began,
            deadline: began + limit.as_nanos() as u64,
            limit,
            idle,
            slow: false,
            fired: None,
        });
        id
    }

    /// Disarms the window with this id, wherever it sits: whether it was slow
    /// and which budget the handler stopped it with.
    fn end(&self, id: u64) -> (bool, Option<Duration>) {
        let mut arms = self.arms.borrow_mut();
        let Some(at) = arms.iter().position(|arm| arm.id == id) else {
            return (false, None);
        };
        let arm = arms.remove(at);
        (arm.slow, arm.fired)
    }

    /// The instant the window with this id is stopped at; [`STOP`] from now when
    /// it is no longer armed.
    ///
    /// A window's promise waits until that window's own deadline, never until
    /// the deadline of another window that happens to be open beside it.
    /// The budget of the window with this id: how long it may wait on the
    /// promise it handed back.
    fn limit_of(&self, id: u64) -> Duration {
        let arms = self.arms.borrow();
        arms.iter()
            .find(|arm| arm.id == id)
            .map_or(STOP, |arm| arm.limit)
    }

    fn deadline_of(&self, id: u64) -> tokio::time::Instant {
        let arms = self.arms.borrow();
        let first = arms
            .iter()
            .find(|arm| arm.id == id)
            .map(|arm| arm.deadline)
            .unwrap_or_else(|| self.elapsed() + STOP.as_nanos() as u64);
        tokio::time::Instant::from_std(self.start + Duration::from_nanos(first))
    }
}

/// The wait for the next job, with one window of JS armed for each poll.
///
/// While this waits, the runtime runs the promise jobs its plugins queued, and
/// the interrupt handler only fires within a window: the window of a poll is
/// what stops a job that never returns, and it ends on the next poll, so the JS
/// of one poll runs under exactly one deadline. A poll that ran nothing ends
/// its window without a note.
struct Waiting<'a, 'js> {
    /// The queue of jobs.
    queue: &'a mut Receiver<InJob>,
    /// The watchdog the window belongs to.
    watch: &'a Watch,
    /// Where a stopped job leaves its note.
    notes: &'a Mutex<Notes>,
    /// The context, whose stopped job leaves an error to take out.
    ctx: &'a Ctx<'js>,
    /// The window of the last poll, if it is still armed.
    window: Option<u64>,
}

impl Future for Waiting<'_, '_> {
    type Output = Option<InJob>;

    fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Option<InJob>> {
        let this = self.get_mut();
        // The jobs that ran since the last poll ran under that poll's window.
        this.end();
        this.watch.touch();
        this.window = Some(this.watch.begin_idle());
        if let Poll::Ready(next) = this.queue.poll_recv(cx) {
            // A job is about to run, and it arms a window of its own.
            this.end();
            return Poll::Ready(next);
        }
        Poll::Pending
    }
}

impl Waiting<'_, '_> {
    /// Ends the window of the last poll, and notes one it stopped.
    fn end(&mut self) {
        let Some(window) = self.window.take() else {
            return;
        };
        if self.watch.end(window).1.is_some() {
            // The interrupt left the error of the stopped job in the context.
            self.ctx.catch();
            note(
                self.notes,
                "plugins: a promise job stopped after 5 s".into(),
            );
        }
    }
}

/// The plugin a call is made for: the index a stop matches, and the name its
/// notes carry.
#[derive(Clone, Copy)]
struct Who<'a> {
    /// The index of the plugin, which is what a stop of its children matches.
    index: usize,
    /// The name of the plugin, which only a message uses.
    name: &'a str,
}

/// Runs one JS call under the watchdog, with `what` naming it in a note.
///
/// A call that hands back a promise is awaited here, so the window stays open
/// while the runtime settles it: a promise nothing settles is stopped after
/// `limit`, the same as a call that spins, which the slice budget stops after
/// [`STOP`]. The call gets its window's id, so what it awaits ends at this
/// window's deadline and no other's.
async fn watched<T>(
    ctx: &Ctx<'_>,
    watch: &Rc<Watch>,
    notes: &Mutex<Notes>,
    who: Who<'_>,
    what: &str,
    limit: Duration,
    call: impl AsyncFnOnce(u64) -> Result<T, Failed>,
) -> Result<T, Failed> {
    let since = Instant::now();
    let window = watch.begin(limit);
    let out = call(window).await;
    let (slow, fired) = watch.end(window);
    if fired.is_some() {
        // The interrupt left the thrown error in the context; take it out.
        ctx.catch();
    }
    let stopped = match (fired, &out) {
        (Some(budget), _) => Some(budget),
        (None, Err(Failed::Stopped(budget))) => Some(*budget),
        _ => None,
    };
    if let Some(budget) = stopped {
        // A call that was stopped leaves no child process behind: every child
        // its plugin started since it began goes at once. The index decides
        // which plugin that is, since a name may belong to another one too.
        super::node::stopped(who.index, since);
        note(
            notes,
            format!(
                "plugin {}: {what} stopped after {} s",
                who.name,
                seconds(budget)
            ),
        );
        return Err(Failed::Stopped(budget));
    }
    if slow {
        note(notes, format!("plugin {}: {what} is slow", who.name));
    }
    if let Err(Failed::Threw(reason)) = &out
        && reason == OUT_OF_MEMORY
    {
        // The call fails, and the plugin keeps its runtime: collecting what it
        // can leaves room for its next call.
        ctx.run_gc();
        note(
            notes,
            format!(
                "plugin {}: out of memory (the cap is {} MiB per plugin)",
                who.name,
                PLUGIN_MEMORY >> 20
            ),
        );
    }
    out
}

/// Appends one note for [`super::Plugins::take_notes`].
pub(super) fn note(notes: &Mutex<Notes>, text: String) {
    if let Ok(mut notes) = notes.lock() {
        notes.push(text);
    }
}

/// Sets the timers of this context: reagent's own, since QuickJS has none.
///
/// `setTimeout` and `setInterval` hand back an id, and each waiting timer is one
/// future in the runtime's scheduler, so its callback runs while no job runs and
/// every callback runs under the watchdog. `queueMicrotask` queues a promise
/// job, so it runs before the next job the host takes.
fn timers<'js>(
    ctx: &Ctx<'js>,
    waiting: &Rc<Timers<'js>>,
    watch: &Rc<Watch>,
    notes: &Arc<Mutex<Notes>>,
) -> JsResult<()> {
    for repeat in [false, true] {
        let set = timer_setter(ctx, Rc::clone(waiting), watch, notes, repeat)?;
        let name = if repeat { "setInterval" } else { "setTimeout" };
        ctx.globals().set(name, set)?;
    }
    for name in ["clearTimeout", "clearInterval"] {
        let waiting = Rc::clone(waiting);
        let clear = Function::new(ctx.clone(), move |id: Opt<f64>| {
            if let Some(id) = id.0.and_then(id_of) {
                waiting.stop(id);
            }
        })?;
        ctx.globals().set(name, clear)?;
    }
    let queue = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, func: Value<'js>| -> JsResult<()> {
            let callback = function_of(&ctx, &func, "queueMicrotask")?;
            let (promise, resolve, _reject) = ctx.promise()?;
            promise
                .then()?
                .call::<_, ()>((This(promise.clone()), callback))?;
            resolve.call::<_, ()>(())
        },
    )?;
    ctx.globals().set("queueMicrotask", queue)?;
    // The count of live timer futures, for the test that a cleared timer ends
    // its future instead of holding it until the end of its delay.
    #[cfg(test)]
    {
        let waiting = Rc::clone(waiting);
        let count = Function::new(ctx.clone(), move || waiting.running.get() as f64)?;
        ctx.globals().set("__liveTimers", count)?;
    }
    Ok(())
}

/// The `setTimeout`, or `setInterval`, of one context.
fn timer_setter<'js>(
    ctx: &Ctx<'js>,
    waiting: Rc<Timers<'js>>,
    watch: &Rc<Watch>,
    notes: &Arc<Mutex<Notes>>,
    repeat: bool,
) -> JsResult<Function<'js>> {
    let watch = Rc::clone(watch);
    let notes = Arc::clone(notes);
    Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>,
              func: Value<'js>,
              delay: Opt<f64>,
              args: Rest<Value<'js>>|
              -> JsResult<f64> {
            let name = if repeat { "setInterval" } else { "setTimeout" };
            let callback = function_of(&ctx, &func, name)?;
            let delay = delay_of(delay.0);
            let (cancel, mut cleared) = oneshot::channel();
            let timer = Timer {
                cancel,
                callback,
                args: args.0,
                deadline: tokio::time::Instant::now() + delay,
            };
            let Some(id) = waiting.add(timer) else {
                return Err(Exception::throw_range(&ctx, "too many timers are waiting"));
            };
            let waiting = Rc::clone(&waiting);
            let watch = Rc::clone(&watch);
            let notes = Arc::clone(&notes);
            // Counted while the future lives, however it ends, even if the
            // runtime drops it before its first poll.
            let alive = Alive(Rc::clone(&waiting));
            ctx.spawn(async move {
                let _alive = alive;
                loop {
                    // A timer cleared before it was polled ends here, without
                    // arming a sleep at all.
                    if !matches!(cleared.try_recv(), Err(TryRecvError::Empty)) {
                        return;
                    }
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        _ = &mut cleared => return,
                    }
                    // The callback and its arguments wait in the map, so a
                    // `clearTimeout` frees them at once, even before the
                    // scheduler polls this future.
                    let Some((callback, args)) = waiting.next(id, repeat, delay) else {
                        return;
                    };
                    tick(&watch, &notes, &callback, args).await;
                    if !repeat {
                        return;
                    }
                }
            });
            Ok(f64::from(id))
        },
    )
}

/// Runs one timer callback under the watchdog; a throw or a stop is one note.
///
/// An interval keeps running after either, so one bad run does not end it.
async fn tick<'js>(
    watch: &Watch,
    notes: &Mutex<Notes>,
    func: &Function<'js>,
    args: Vec<Value<'js>>,
) {
    let window = watch.begin(STOP);
    let ctx = func.ctx();
    let out = match func.call::<_, Value>((Rest(args),)) {
        Ok(value) => settle(ctx, watch, value, window).await,
        Err(error) => Err(failure(ctx, error)),
    };
    let (_, fired) = watch.end(window);
    if fired.is_some() {
        ctx.catch();
    }
    match out {
        Ok(_) => {}
        Err(Failed::Threw(reason)) if fired.is_none() => {
            note(notes, format!("plugins: a timer callback threw: {reason}"));
        }
        Err(_) => note(notes, "plugins: a timer callback stopped after 5 s".into()),
    }
}

/// The function a timer or a microtask names, or a `TypeError`.
fn function_of<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> JsResult<Function<'js>> {
    match value.as_function() {
        Some(func) => Ok(func.clone()),
        None => Err(Exception::throw_type(
            ctx,
            &format!("{name} needs a function"),
        )),
    }
}

/// How long a timer waits: at least 1 ms, and no longer than [`LONGEST`].
fn delay_of(ms: Option<f64>) -> Duration {
    let ms = ms.filter(|ms| !ms.is_nan()).unwrap_or(0.0);
    Duration::from_secs_f64(ms.clamp(1.0, LONGEST) / 1000.0)
}

/// The timer id a `clearTimeout` names; anything else names no timer.
fn id_of(id: f64) -> Option<u32> {
    (id >= 1.0 && id <= f64::from(u32::MAX)).then_some(id as u32)
}

/// Every timer of the context, by id.
#[derive(Default)]
struct Timers<'js> {
    /// The id the last timer took.
    last: Cell<u32>,
    /// The timers waiting now, with what each one runs and the signal that ends
    /// its future.
    live: RefCell<HashMap<u32, Timer<'js>>>,
    /// How many timer futures are alive, ended ones included until the
    /// scheduler drops them.
    running: Cell<usize>,
}

/// One timer that is waiting: its callback and arguments, which live here so a
/// `clearTimeout` frees them at once, and the signal that ends its future.
struct Timer<'js> {
    /// The signal that ends the timer's future.
    cancel: oneshot::Sender<()>,
    /// The function the timer runs.
    callback: Function<'js>,
    /// The arguments it takes.
    args: Vec<Value<'js>>,
    /// When its sleep ends: past it, the timer waits only for the scheduler to
    /// poll the future that runs it.
    deadline: tokio::time::Instant,
}

impl<'js> Timers<'js> {
    /// Takes an id for one more timer; `None` when too many are waiting or too
    /// many futures are still alive.
    fn add(&self, timer: Timer<'js>) -> Option<u32> {
        let mut waiting = self.live.borrow_mut();
        if self.running.get() >= RUNNING || waiting.len() >= TIMERS {
            // A timer whose delay has ended holds its entry until the scheduler
            // polls the future that runs it, and it is not waiting any more.
            let now = tokio::time::Instant::now();
            let still = waiting
                .values()
                .filter(|timer| timer.deadline > now)
                .count();
            if still >= TIMERS || self.running.get() >= RUNNING {
                return None;
            }
        }
        let id = self.last.get().wrapping_add(1);
        self.last.set(id);
        waiting.insert(id, timer);
        self.running.set(self.running.get() + 1);
        Some(id)
    }

    /// Stops the timer with this id; an id that is not waiting is nothing. The
    /// callback and its arguments are freed here, before the future that waits
    /// on them is polled again.
    fn stop(&self, id: u32) {
        if let Some(timer) = self.live.borrow_mut().remove(&id) {
            // The future ends at once instead of at the end of a sleep.
            let _ = timer.cancel.send(());
        }
    }

    /// Takes the callback and arguments of the timer about to run; a repeating
    /// timer keeps its entry, so it stays waiting and can be cleared, and a
    /// one-shot's entry is spent.
    fn next(
        &self,
        id: u32,
        repeat: bool,
        delay: Duration,
    ) -> Option<(Function<'js>, Vec<Value<'js>>)> {
        let mut waiting = self.live.borrow_mut();
        if repeat {
            let timer = waiting.get_mut(&id)?;
            timer.deadline = tokio::time::Instant::now() + delay;
            return Some((timer.callback.clone(), timer.args.clone()));
        }
        let timer = waiting.remove(&id)?;
        Some((timer.callback, timer.args))
    }

    /// Counts one timer future that is gone.
    fn finished(&self) {
        self.running.set(self.running.get().saturating_sub(1));
    }

    /// Drops every timer still waiting, so the callbacks and arguments it holds
    /// are freed while the context that owns them is still alive.
    fn clear(&self) {
        self.live.borrow_mut().clear();
    }
}

/// Keeps one timer future counted while it lives, however it ends.
struct Alive<'js>(Rc<Timers<'js>>);

impl Drop for Alive<'_> {
    fn drop(&mut self) {
        self.0.finished();
    }
}

/// Everything one plugin registered.
struct Engine {
    /// Every tool name taken on the thread, so a duplicate throws at load.
    names: Rc<RefCell<HashSet<String>>>,
    /// Every command name taken on the thread, so a duplicate is refused.
    command_names: Rc<RefCell<HashSet<String>>>,
    /// The tools, in load order.
    tools: Vec<Registered>,
    /// The commands, in load order.
    commands: Vec<RegisteredCommand>,
    /// The `tool.call` layers, in load order.
    call: Vec<Layer>,
    /// The `tool.result` layers, in load order.
    result: Vec<Layer>,
    /// The `turn.end` layers, in load order.
    turn: Vec<Layer>,
    /// The listeners, in load order.
    listeners: Vec<Listener>,
    /// The listeners of the sessions this plugin started, and the number that
    /// removes each.
    sessions: Rc<RefCell<api::Watched>>,
}

/// One tool a plugin registered, with the plugin that owns it.
struct Registered {
    /// The name the model calls.
    name: String,
    /// The plugin that registered it.
    plugin: String,
    /// The index of that plugin, which is what a stop matches.
    index: usize,
    /// How long its promise may wait: its own `timeoutMs`, or [`LONG`].
    timeout: Duration,
    /// The function that runs it.
    run: Persistent<Function<'static>>,
}

/// One command a plugin registered, with the plugin that owns it.
struct RegisteredCommand {
    /// The name the user types after the slash.
    name: String,
    /// The plugin that registered it.
    plugin: String,
    /// The index of that plugin, which is what a stop matches.
    index: usize,
    /// The function that runs it.
    run: Persistent<Function<'static>>,
}

/// One hook layer, with the plugin that installed it.
struct Layer {
    /// The plugin that installed it.
    plugin: String,
    /// The index of that plugin, which is what a stop matches.
    index: usize,
    /// The function the layer runs.
    func: Persistent<Function<'static>>,
    /// How long the layer has to settle; a `tool.call` layer names its own.
    limit: Duration,
    /// What a call does when a `tool.call` layer does not settle in time, or
    /// throws.
    on_timeout: OnTimeout,
}

/// One event listener, with the plugin that registered it.
struct Listener {
    /// The plugin that registered it.
    plugin: String,
    /// The index of that plugin, which is what a stop matches.
    index: usize,
    /// The event it waits on.
    event: String,
    /// The function the listener runs.
    func: Persistent<Function<'static>>,
}

impl Engine {
    /// The empty engine of one plugin, over the names every plugin shares.
    fn new(
        names: Rc<RefCell<HashSet<String>>>,
        command_names: Rc<RefCell<HashSet<String>>>,
    ) -> Self {
        Self {
            names,
            command_names,
            tools: Vec::new(),
            commands: Vec::new(),
            call: Vec::new(),
            result: Vec::new(),
            turn: Vec::new(),
            listeners: Vec::new(),
            sessions: Rc::new(RefCell::new(api::Watched::default())),
        }
    }
}

/// What one plugin registered, for the load report.
struct Owned {
    /// The tools it registered.
    tools: Vec<ToolInfo>,
    /// The commands it registered.
    commands: Vec<CommandInfo>,
}

/// Runs one plugin's entry, then commits what it registered.
async fn load_one(
    ctx: &Ctx<'_>,
    engine: &mut Engine,
    manifest: &Manifest,
    watch: &Rc<Watch>,
    shared: &Shared,
    index: usize,
) -> Result<Owned, Failed> {
    let notes = &shared.notes;
    let live = &shared.live;
    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the plugin thread, off the async runtime"
    )]
    let source = std::fs::read_to_string(&manifest.entry)
        .map_err(|error| Failed::Threw(format!("{}: {error}", manifest.entry.display())))?;
    // The Node state of this plugin, at the index its wrapper modules carry.
    match super::node::register(index, manifest) {
        Ok(lines) => {
            for line in lines {
                note(notes, line);
            }
        }
        Err(reason) => return Err(Failed::Threw(reason)),
    }
    let staging = Rc::new(RefCell::new(Staging::default()));
    // Set once the load returned: from then on a panel the plugin makes is
    // live at once, because this commit is the only one it gets.
    let committed = Rc::new(Cell::new(false));
    let name = manifest.entry.to_string_lossy().into_owned();
    let host = Host {
        notes: Arc::clone(notes),
        live: Arc::clone(live),
        taken: Rc::clone(&engine.command_names),
        committed: Rc::clone(&committed),
        gateway: shared.gateway.clone(),
        hooks: manifest.permissions.hooks.clone(),
        sessions: manifest.permissions.sessions,
        talk: shared.sessions.clone(),
        sealed: shared.sealed,
        index,
        watched: Rc::clone(&engine.sessions),
        served: Arc::clone(&shared.served),
    };
    watched(
        ctx,
        watch,
        notes,
        Who {
            index,
            name: &manifest.name,
        },
        "load",
        STOP,
        async |window| {
            let reagent = api::reagent(
                ctx,
                &manifest.name,
                &manifest.version,
                &staging,
                &engine.names,
                &host,
            )
            .map_err(|error| failure(ctx, error))?;
            let module =
                Module::declare(ctx.clone(), name, source).map_err(|error| failure(ctx, error))?;
            let (module, promise) = module.eval().map_err(|error| failure(ctx, error))?;
            settle_promise(ctx, watch, promise, window).await?;
            let entry = module
                .get::<_, Option<Function>>("default")
                .map_err(|error| failure(ctx, error))?
                .ok_or_else(|| Failed::Threw("the entry has no default export".into()))?;
            call1(ctx, watch, window, &entry, reagent).await?;
            Ok(())
        },
    )
    .await?;
    let mut staged = std::mem::take(&mut *staging.borrow_mut());
    let mut tools = Vec::with_capacity(staged.tools.len());
    for tool in staged.tools.drain(..) {
        engine.names.borrow_mut().insert(tool.name.clone());
        tools.push(ToolInfo {
            name: tool.name.clone(),
            description: tool.description,
            parameters: tool.parameters,
        });
        engine.tools.push(Registered {
            name: tool.name,
            plugin: manifest.name.clone(),
            index,
            timeout: tool.timeout,
            run: tool.run,
        });
    }
    let mut commands = Vec::with_capacity(staged.commands.len());
    for command in staged.commands.drain(..) {
        engine
            .command_names
            .borrow_mut()
            .insert(command.name.clone());
        commands.push(CommandInfo {
            name: command.name.clone(),
            description: command.description,
        });
        engine.commands.push(RegisteredCommand {
            name: command.name,
            plugin: manifest.name.clone(),
            index,
            run: command.run,
        });
    }
    // The panels were made while the plugin loaded; only now does the host see
    // them, and only now do their `set` calls reach it.
    let slots: Vec<Rc<RefCell<Slot>>> = staged.panels.borrow().clone();
    for slot in slots {
        let mut slot = slot.borrow_mut();
        live.add_panel(slot.id.clone(), slot.title.clone(), slot.lines.clone());
        slot.live = Some(Arc::clone(live));
    }
    committed.set(true);
    let layer = |func| Layer {
        plugin: manifest.name.clone(),
        index,
        func,
        limit: STOP,
        on_timeout: OnTimeout::Keep,
    };
    engine
        .call
        .extend(staged.call.into_iter().map(|staged| Layer {
            plugin: manifest.name.clone(),
            index,
            func: staged.func,
            limit: staged.timeout,
            on_timeout: staged.on_timeout,
        }));
    engine.result.extend(staged.result.into_iter().map(layer));
    engine.turn.extend(staged.turn.into_iter().map(layer));
    engine
        .listeners
        .extend(staged.listeners.into_iter().map(|(event, func)| Listener {
            plugin: manifest.name.clone(),
            index,
            event,
            func,
        }));
    Ok(Owned { tools, commands })
}

/// Runs one slash command and turns whatever it returned into the text to
/// show.
async fn run_command(
    ctx: &Ctx<'_>,
    engine: &Engine,
    watch: &Rc<Watch>,
    notes: &Mutex<Notes>,
    name: &str,
    args: &str,
) -> Option<String> {
    let Some(registered) = engine.commands.iter().find(|entry| entry.name == name) else {
        return Some(format!("plugins: no command is named '/{name}'"));
    };
    let plugin = registered.plugin.as_str();
    let Some(func) = restore(ctx, &registered.run) else {
        return Some(format!(
            "plugin {plugin}: command /{name}: {}",
            stopped_after(LONG)
        ));
    };
    let what = format!("command {name}");
    let out = watched(
        ctx,
        watch,
        notes,
        Who {
            index: registered.index,
            name: plugin,
        },
        &what,
        LONG,
        async |window| {
            let value = args.into_js(ctx).map_err(|error| failure(ctx, error))?;
            let value = call1(ctx, watch, window, &func, value).await?;
            shown(ctx, value)
        },
    )
    .await;
    match out {
        Ok(text) => text,
        Err(Failed::Threw(reason)) => {
            Some(format!("plugin {plugin}: command /{name} threw: {reason}"))
        }
        Err(Failed::Stopped(budget)) => Some(format!(
            "plugin {plugin}: command /{name} stopped after {} s",
            seconds(budget)
        )),
    }
}

/// The text a command's return value stands for; no value shows nothing.
fn shown<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Option<String>, Failed> {
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    if let Some(text) = value.as_string().and_then(|text| text.to_string().ok()) {
        return Ok(Some(text));
    }
    // A number, an object or anything else is shown as `String(value)`.
    let to_text: Function = ctx
        .globals()
        .get("String")
        .map_err(|error| failure(ctx, error))?;
    to_text
        .call::<_, String>((value,))
        .map(Some)
        .map_err(|error| failure(ctx, error))
}

/// Runs one plugin tool and turns whatever it returned into a result.
///
/// The promise the tool hands back waits its own `timeoutMs`. A run that
/// cancels the call drops that promise, runs the `onCancel` the call
/// registered, once, and answers at once, so the plugin's next call does not
/// wait on a promise nothing settles.
async fn run_tool(
    ctx: &Ctx<'_>,
    engine: &Engine,
    watch: &Rc<Watch>,
    notes: &Mutex<Notes>,
    tool: &str,
    args: &str,
    cancel: oneshot::Receiver<()>,
) -> RunReply {
    let Some(registered) = engine.tools.iter().find(|entry| entry.name == tool) else {
        return RunReply {
            text: format!("no plugin tool is named '{tool}'"),
            is_error: true,
        };
    };
    let limit = registered.timeout;
    let Some(func) = restore(ctx, &registered.run) else {
        return stopped(limit);
    };
    let parsed = args_object(args);
    let who = Who {
        index: registered.index,
        name: &registered.plugin,
    };
    let what = format!("tool {tool}");
    // The `onCancel` this call registers, which the cancel below runs.
    let handler = Rc::new(RefCell::new(None));
    let mut cancel = cancel;
    let out = watched(ctx, watch, notes, who, &what, limit, async |window| {
        let arguments = api::from_json(ctx, &parsed).map_err(|error| failure(ctx, error))?;
        let context = Object::new(ctx.clone()).map_err(|error| failure(ctx, error))?;
        let on_cancel =
            api::on_cancel(ctx, Rc::clone(&handler)).map_err(|error| failure(ctx, error))?;
        context
            .set("tool", tool)
            .and_then(|_| context.set("plugin", registered.plugin.as_str()))
            .and_then(|_| context.set("onCancel", on_cancel))
            .map_err(|error| failure(ctx, error))?;
        let run = call2(ctx, watch, window, &func, arguments, context.into_value());
        tokio::pin!(run);
        // A cancel only drops the call here: its `onCancel` runs below, after
        // this window and its deadline are gone, on a budget of its own.
        tokio::select! {
            value = &mut run => Ok(Some(answered(ctx, value?))),
            _ = &mut cancel => Ok(None),
        }
    })
    .await;
    match out {
        Ok(Some(reply)) => reply,
        Ok(None) => {
            cancel_run(ctx, watch, notes, who, &what, &handler).await;
            RunReply {
                text: CANCELLED.to_string(),
                is_error: true,
            }
        }
        Err(Failed::Threw(text)) => RunReply {
            text,
            is_error: true,
        },
        Err(Failed::Stopped(budget)) => stopped(budget),
    }
}

/// Runs the `onCancel` function of a call the run cancelled, once, as a short
/// job: a throw is one note, and nothing else changes.
async fn cancel_run(
    ctx: &Ctx<'_>,
    watch: &Rc<Watch>,
    notes: &Mutex<Notes>,
    who: Who<'_>,
    what: &str,
    handler: &RefCell<Option<Persistent<Function<'static>>>>,
) {
    let taken = handler.borrow_mut().take();
    let Some(func) = taken else {
        return;
    };
    let Some(func) = restore(ctx, &func) else {
        return;
    };
    let out = watched(
        ctx,
        watch,
        notes,
        who,
        &format!("{what} onCancel"),
        STOP,
        async |window| {
            let none = Value::new_undefined(ctx.clone());
            call1(ctx, watch, window, &func, none).await?;
            Ok(())
        },
    )
    .await;
    if let Err(Failed::Threw(reason)) = out {
        note(
            notes,
            format!("plugin {}: {what} onCancel threw: {reason}", who.name),
        );
    }
}

/// The result a plugin tool's return value stands for.
fn answered<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> RunReply {
    if value.is_undefined() || value.is_null() {
        return RunReply {
            text: String::new(),
            is_error: false,
        };
    }
    if let Some(text) = value.as_string().and_then(|text| text.to_string().ok()) {
        return RunReply {
            text,
            is_error: false,
        };
    }
    if let Some(object) = value.as_object()
        && let Ok(Some(text)) = object.get::<_, Option<String>>("text")
    {
        let is_error = object
            .get::<_, Option<bool>>("isError")
            .ok()
            .flatten()
            .unwrap_or(false);
        return RunReply { text, is_error };
    }
    RunReply {
        text: api::json_of(ctx, value)
            .map(|json| json.to_string())
            .unwrap_or_default(),
        is_error: false,
    }
}

/// The result a call reports when the runtime could not run it, with the budget
/// that ended it.
fn stopped(limit: Duration) -> RunReply {
    RunReply {
        text: stopped_after(limit),
        is_error: true,
    }
}

/// Runs this plugin's `tool.call` layers in load order, each on the previous
/// value, and answers what the last of them made of the arguments.
async fn chain_call(
    ctx: &Ctx<'_>,
    engine: &Engine,
    watch: &Rc<Watch>,
    shared: &Shared,
    tool: &str,
    args: &str,
) -> Step {
    let mut current = args_object(args);
    let mut changed = false;
    let (folder, session) = run_fields(shared);
    for layer in &engine.call {
        let Some(func) = restore(ctx, &layer.func) else {
            continue;
        };
        // The layer's own `timeoutMs` is its wait, as a tool's promise wait is
        // `LONG`; each slice of its JS still stops at `STOP`.
        let limit = layer.limit;
        let out = watched(
            ctx,
            watch,
            &shared.notes,
            Who {
                index: layer.index,
                name: &layer.plugin,
            },
            "hook tool.call",
            limit,
            async |window| {
                let payload = Object::new(ctx.clone()).map_err(|error| failure(ctx, error))?;
                payload
                    .set("tool", tool)
                    .and_then(|_| payload.set("args", api::from_json(ctx, &current)?))
                    .and_then(|_| payload.set("cwd", folder.as_str()))
                    .and_then(|_| payload.set("session", api::from_json(ctx, &session)?))
                    .map_err(|error| failure(ctx, error))?;
                let value = call1(ctx, watch, window, &func, payload.into_value()).await?;
                Ok(step(ctx, &layer.plugin, value))
            },
        )
        .await;
        match out {
            Ok(Step::Keep) => {}
            Ok(Step::Args(next)) => {
                current = next;
                changed = true;
            }
            Ok(Step::Block(reason)) => return Step::Block(reason),
            // A layer that does not settle in time, or throws, gives the call
            // the outcome its own `onTimeout` names.
            Err(Failed::Threw(message)) => match layer.on_timeout {
                OnTimeout::Block => {
                    return Step::Block(format!(
                        "plugin {}: tool.call hook failed: {message}",
                        layer.plugin
                    ));
                }
                OnTimeout::Keep => note(
                    &shared.notes,
                    format!("plugin {}: hook tool.call threw: {message}", layer.plugin),
                ),
            },
            Err(Failed::Stopped(budget)) => match layer.on_timeout {
                OnTimeout::Block => {
                    return Step::Block(format!(
                        "plugin {}: tool.call hook timed out after {} ms",
                        layer.plugin,
                        budget.as_millis()
                    ));
                }
                OnTimeout::Keep => {}
            },
        }
    }
    if changed {
        Step::Args(current)
    } else {
        Step::Keep
    }
}

/// The run's folder and session, as `cwd` and `session` name them in every
/// payload a hook of a tool call gets: the session is `null` for a run that
/// keeps none.
fn run_fields(shared: &Shared) -> (String, JsonValue) {
    let Ok(served) = shared.served.lock() else {
        return (String::new(), JsonValue::Null);
    };
    let session = match &served.session {
        Some(id) => JsonValue::String(id.clone()),
        None => JsonValue::Null,
    };
    (served.folder.to_string_lossy().into_owned(), session)
}

/// What one `tool.call` layer made of a call.
enum Step {
    /// Keep the arguments as they are.
    Keep,
    /// Use these arguments instead.
    Args(JsonValue),
    /// Do not run the call, for this reason.
    Block(String),
}

/// The step one `tool.call` layer's return value stands for.
///
/// Only a reason or `true` blocks: `{ block: false }` is not a block, and a
/// layer that returns one keeps the call.
fn step<'js>(ctx: &Ctx<'js>, plugin: &str, value: Value<'js>) -> Step {
    let Some(object) = value.as_object() else {
        return Step::Keep;
    };
    if let Ok(Some(block)) = object.get::<_, Option<Value>>("block") {
        if let Some(reason) = block.as_string().and_then(|text| text.to_string().ok()) {
            return Step::Block(reason);
        }
        if block.as_bool() == Some(true) {
            return Step::Block(format!("blocked by plugin {plugin}"));
        }
    }
    if let Ok(Some(args)) = object.get::<_, Option<Value>>("args")
        && args.is_object()
        && let Some(json) = api::json_of(ctx, args)
    {
        return Step::Args(json);
    }
    Step::Keep
}

/// Runs every `tool.result` layer in load order, each on the previous value.
async fn chain_result(
    ctx: &Ctx<'_>,
    engine: &Engine,
    watch: &Rc<Watch>,
    shared: &Shared,
    tool: &str,
    args: &str,
    first: (String, bool),
) -> ResultReply {
    let notes = &shared.notes;
    let parsed = args_object(args);
    let (folder, session) = run_fields(shared);
    let (mut text, mut is_error) = first;
    let mut said = (None, None);
    for layer in &engine.result {
        let Some(func) = restore(ctx, &layer.func) else {
            continue;
        };
        let out = watched(
            ctx,
            watch,
            notes,
            Who {
                index: layer.index,
                name: &layer.plugin,
            },
            "hook tool.result",
            STOP,
            async |window| {
                let payload = Object::new(ctx.clone()).map_err(|error| failure(ctx, error))?;
                payload
                    .set("tool", tool)
                    .and_then(|_| payload.set("args", api::from_json(ctx, &parsed)?))
                    .and_then(|_| payload.set("text", text.as_str()))
                    .and_then(|_| payload.set("isError", is_error))
                    .and_then(|_| payload.set("cwd", folder.as_str()))
                    .and_then(|_| payload.set("session", api::from_json(ctx, &session)?))
                    .map_err(|error| failure(ctx, error))?;
                let value = call1(ctx, watch, window, &func, payload.into_value()).await?;
                // Reading the answer runs getters, so it stays under the watchdog.
                Ok(rewritten(value))
            },
        )
        .await;
        match out {
            Ok((next_text, next_error)) => {
                if let Some(next) = next_text {
                    text = next.clone();
                    said.0 = Some(next);
                }
                if let Some(next) = next_error {
                    is_error = next;
                    said.1 = Some(next);
                }
            }
            Err(Failed::Threw(message)) => note(
                notes,
                format!("plugin {}: hook tool.result threw: {message}", layer.plugin),
            ),
            Err(Failed::Stopped(_)) => {}
        }
    }
    ResultReply {
        text: said.0,
        is_error: said.1,
    }
}

/// The fields of a `tool.result` layer's answer that it replaced; a read that
/// throws or a value that is no object replaced nothing.
fn rewritten<'js>(value: Value<'js>) -> (Option<String>, Option<bool>) {
    let Some(object) = value.as_object() else {
        return (None, None);
    };
    let text = object.get::<_, Option<String>>("text").ok().flatten();
    let is_error = object.get::<_, Option<bool>>("isError").ok().flatten();
    (text, is_error)
}

/// Runs every `turn.end` layer in load order and keeps the follow-ups.
async fn chain_turn(
    ctx: &Ctx<'_>,
    engine: &Engine,
    watch: &Rc<Watch>,
    notes: &Mutex<Notes>,
    index: u32,
    ran_tools: bool,
    text: &str,
) -> Vec<String> {
    let mut follow = Vec::new();
    for layer in &engine.turn {
        let Some(func) = restore(ctx, &layer.func) else {
            continue;
        };
        let out = watched(
            ctx,
            watch,
            notes,
            Who {
                index: layer.index,
                name: &layer.plugin,
            },
            "hook turn.end",
            STOP,
            async |window| {
                let payload = Object::new(ctx.clone()).map_err(|error| failure(ctx, error))?;
                payload
                    .set("index", index)
                    .and_then(|_| payload.set("ranTools", ran_tools))
                    .and_then(|_| payload.set("text", text))
                    .map_err(|error| failure(ctx, error))?;
                call1(ctx, watch, window, &func, payload.into_value()).await
            },
        )
        .await;
        match out {
            Ok(value) => {
                if let Some(next) = value.as_string().and_then(|text| text.to_string().ok())
                    && !next.is_empty()
                {
                    follow.push(next);
                }
            }
            Err(Failed::Threw(message)) => note(
                notes,
                format!("plugin {}: hook turn.end threw: {message}", layer.plugin),
            ),
            Err(Failed::Stopped(_)) => {}
        }
    }
    follow
}

/// Calls every listener of one event; what they return is ignored.
async fn fire(
    ctx: &Ctx<'_>,
    engine: &Engine,
    watch: &Rc<Watch>,
    notes: &Mutex<Notes>,
    name: &str,
    payload: &JsonValue,
) {
    let what = format!("event {name}");
    for listener in engine
        .listeners
        .iter()
        .filter(|listener| listener.event == name)
    {
        let Some(func) = restore(ctx, &listener.func) else {
            continue;
        };
        let out = watched(
            ctx,
            watch,
            notes,
            Who {
                index: listener.index,
                name: &listener.plugin,
            },
            &what,
            STOP,
            async |window| {
                let value = api::from_json(ctx, payload).map_err(|error| failure(ctx, error))?;
                call1(ctx, watch, window, &func, value).await?;
                Ok(())
            },
        )
        .await;
        if let Err(Failed::Threw(message)) = out {
            note(
                notes,
                format!("plugin {}: {what} threw: {message}", listener.plugin),
            );
        }
    }
}

/// Hands one frame of session `id` to the listeners the plugin put on it.
///
/// Only the plugin that started the session has such a listener, so no other
/// plugin sees the frame.
async fn fire_session(
    ctx: &Ctx<'_>,
    engine: &Engine,
    watch: &Rc<Watch>,
    notes: &Mutex<Notes>,
    id: &str,
    event: &JsonValue,
) {
    let what = format!("session {id}");
    // The functions are copied out first: a listener may remove itself while it
    // runs, and from then on the list is borrowed by JS.
    let listeners: Vec<(Persistent<Function<'static>>, String, usize)> = {
        let list = engine.sessions.borrow();
        list.listeners
            .iter()
            .filter(|listener| listener.id == id)
            .map(|listener| {
                (
                    listener.func.clone(),
                    listener.plugin.clone(),
                    listener.index,
                )
            })
            .collect()
    };
    for (func, plugin, index) in listeners {
        let Some(func) = restore(ctx, &func) else {
            continue;
        };
        let out = watched(
            ctx,
            watch,
            notes,
            Who {
                index,
                name: &plugin,
            },
            &what,
            STOP,
            async |window| {
                let value = api::from_json(ctx, event).map_err(|error| failure(ctx, error))?;
                call1(ctx, watch, window, &func, value).await?;
                Ok(())
            },
        )
        .await;
        if let Err(Failed::Threw(message)) = out {
            note(notes, format!("plugin {plugin}: {what} threw: {message}"));
        }
    }
}

/// Calls a JS function with one argument and awaits its promise, if any.
async fn call1<'js>(
    ctx: &Ctx<'js>,
    watch: &Watch,
    window: u64,
    func: &Function<'js>,
    arg: Value<'js>,
) -> Result<Value<'js>, Failed> {
    let value = func
        .call::<_, Value>((arg,))
        .map_err(|error| failure(ctx, error))?;
    settle(ctx, watch, value, window).await
}

/// Calls a JS function with two arguments and awaits its promise, if any.
async fn call2<'js>(
    ctx: &Ctx<'js>,
    watch: &Watch,
    window: u64,
    func: &Function<'js>,
    first: Value<'js>,
    second: Value<'js>,
) -> Result<Value<'js>, Failed> {
    let value = func
        .call::<_, Value>((first, second))
        .map_err(|error| failure(ctx, error))?;
    settle(ctx, watch, value, window).await
}

/// Awaits a value that may be a promise, and answers with what it settled to.
async fn settle<'js>(
    ctx: &Ctx<'js>,
    watch: &Watch,
    value: Value<'js>,
    window: u64,
) -> Result<Value<'js>, Failed> {
    match value.clone().into_promise() {
        Some(promise) => settle_promise(ctx, watch, promise, window).await,
        None => Ok(value),
    }
}

/// Awaits a promise while the runtime settles it, until the window armed for
/// this call reaches its budget: [`LONG`] for a tool or a command, [`STOP`] for
/// a hook, a listener or a timer callback.
///
/// The deadline is the call's own, and the JS that runs between two polls of the
/// promise is one slice, so a promise that no timer or future can settle is a
/// stopped call, the same as a call that spins: the caller names it in a note.
async fn settle_promise<'js>(
    ctx: &Ctx<'js>,
    watch: &Watch,
    promise: Promise<'js>,
    window: u64,
) -> Result<Value<'js>, Failed> {
    let deadline = watch.deadline_of(window);
    let awaited = Sliced {
        watch,
        inner: promise.into_future::<Value>(),
    };
    match tokio::time::timeout_at(deadline, awaited).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(failure(ctx, error)),
        Err(_) => Err(Failed::Stopped(watch.limit_of(window))),
    }
}

/// A future that starts a slice of JS at every poll: the runtime runs the jobs
/// that are ready right after a poll, so each batch of them gets [`STOP`] of its
/// own.
struct Sliced<'a, F> {
    /// The watchdog the slice belongs to.
    watch: &'a Watch,
    /// What is awaited.
    inner: F,
}

impl<F: Future + Unpin> Future for Sliced<'_, F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<F::Output> {
        let this = self.get_mut();
        this.watch.touch();
        Pin::new(&mut this.inner).poll(cx)
    }
}

/// The failure a QuickJS error stands for, with what it threw.
fn failure(ctx: &Ctx<'_>, error: Error) -> Failed {
    if error.is_exception() {
        Failed::Threw(api::thrown(ctx, ctx.catch()))
    } else if matches!(error, Error::Allocation) {
        Failed::Threw(OUT_OF_MEMORY.to_string())
    } else {
        Failed::Threw(error.to_string())
    }
}

/// Restores a saved function into this context.
fn restore<'js>(ctx: &Ctx<'js>, func: &Persistent<Function<'static>>) -> Option<Function<'js>> {
    func.clone().restore(ctx).ok()
}

/// The arguments text as the object a plugin sees; anything else is `{}`.
fn args_object(args: &str) -> JsonValue {
    match serde_json::from_str::<JsonValue>(args) {
        Ok(json) if json.is_object() => json,
        _ => JsonValue::Object(serde_json::Map::new()),
    }
}

/// Resolves and loads the imports of one plugin, inside its own folder.
#[derive(Clone)]
struct PluginLoader {
    /// The canonical folder of the plugin: the only one its imports name.
    folder: PathBuf,
    /// What the plugin's install pinned, when it has a lockfile.
    pins: Option<Arc<Pinned>>,
}

impl Resolver for PluginLoader {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> JsResult<String> {
        // A Node module name, and the modules of a Node wrapper, come first:
        // they name no file of any plugin folder.
        if let Some(found) = super::node::resolve(ctx, base, name) {
            return found;
        }
        // A bare name of an installed plugin loads the file its lockfile names,
        // and no other.
        if let Some(pins) = &self.pins
            && !name.starts_with('.')
            && !name.starts_with('/')
        {
            let message = match pins.import(name) {
                Some(path) => return Ok(path.to_string_lossy().into_owned()),
                None => format!("cannot import '{name}': not in the plugin's lockfile"),
            };
            return Err(Exception::throw_message(ctx, &message));
        }
        // The runtime holds one plugin's code, so its own folder is the only
        // one an import of it may stay inside.
        let base = Path::new(base);
        match resolve_import(&self.folder, base, name) {
            // An installed plugin reads only the files its install pinned.
            Some(path) if self.pins.as_ref().is_some_and(|pins| !pins.pins(&path)) => {
                let message =
                    format!("cannot import '{name}': the file is not in the plugin's lockfile");
                Err(Exception::throw_message(ctx, &message))
            }
            Some(path) => Ok(path.to_string_lossy().into_owned()),
            None => {
                let message = format!(
                    "cannot import '{name}': only relative paths inside the plugin folder load"
                );
                Err(Exception::throw_message(ctx, &message))
            }
        }
    }
}

impl Loader for PluginLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> JsResult<Module<'js, rquickjs::module::Declared>> {
        // The wrapper of a plugin's Node module, and the raw module it wraps,
        // are declared here and read no file.
        #[cfg(feature = "node")]
        {
            if let Some(module) = super::node::load(ctx, name) {
                return module;
            }
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "runs on the plugin thread, off the async runtime"
        )]
        let source = std::fs::read_to_string(name)
            .map_err(|error| Error::new_loading_message(name, error.to_string()))?;
        Module::declare(ctx.clone(), name, source)
    }
}

/// The path `name` imports from `base`, when it stays inside `root`.
///
/// Both paths are canonical, so a symbol link out of the folder and a path
/// that walks out with `..` both fail the check; the import must name a file
/// that exists.
fn resolve_import(root: &Path, base: &Path, name: &str) -> Option<PathBuf> {
    if !name.starts_with('.') {
        // A bare specifier, and an absolute path, both leave the folder.
        return None;
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the plugin thread, off the async runtime"
    )]
    let path = std::fs::canonicalize(base.parent()?.join(name)).ok()?;
    path.starts_with(root).then_some(path)
}

/// What the lockfile of an installed plugin pins: the canonical path of every
/// file its install fetched, and the file each of its bare imports loads.
struct Pinned {
    /// The canonical paths of the files the lock pins.
    files: HashSet<PathBuf>,
    /// The canonical path each bare import name loads.
    imports: HashMap<String, PathBuf>,
}

impl Pinned {
    /// The files and bare imports of `lock`, as canonical paths inside `dir`.
    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the plugin thread, off the async runtime"
    )]
    fn new(dir: &Path, lock: &Lock) -> Self {
        // Built once per load, so no import of the plugin touches the disk.
        let at = |path: &str| std::fs::canonicalize(dir.join(path)).ok();
        Self {
            files: lock.files.keys().filter_map(|path| at(path)).collect(),
            imports: lock
                .imports
                .iter()
                .filter_map(|(name, path)| Some((name.clone(), at(path)?)))
                .collect(),
        }
    }

    /// Whether `path` is one of the pinned files.
    fn pins(&self, path: &Path) -> bool {
        self.files.contains(path)
    }

    /// The file the bare import `name` loads.
    fn import(&self, name: &str) -> Option<&Path> {
        self.imports.get(name).map(PathBuf::as_path)
    }
}

/// What the lockfile `lock` of `manifest`'s plugin pins, once every file it
/// names is on disk as its install wrote it.
fn pinned(manifest: &Manifest, lock: &Lock) -> Result<Pinned, String> {
    lock.verify(&manifest.dir)?;
    let entry = lock_path(&manifest.dir, &manifest.entry).ok_or_else(|| {
        format!(
            "the entry {} leaves the plugin folder",
            manifest.entry.display()
        )
    })?;
    if !lock.files.contains_key(&entry) {
        return Err(format!("the entry {entry} is not in {}", lock::FILE));
    }
    Ok(Pinned::new(&manifest.dir, lock))
}

/// `path` as a lockfile names it from `folder`: with `/` between the parts.
fn lock_path(folder: &Path, path: &Path) -> Option<String> {
    let mut out = String::new();
    for part in path.strip_prefix(folder).ok()?.components() {
        let Component::Normal(part) = part else {
            return None;
        };
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(part.to_str()?);
    }
    (!out.is_empty()).then_some(out)
}

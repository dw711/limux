//! The workers a coordinator has sent out, and what each one is doing.
//!
//! Every worker is one record in a private JSON file. The dispatching CLI, the
//! worker's launcher, its agent hooks and its own reports all update it, each in
//! a separate process, so every change goes through [`WorkerStore::update`].

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::agent_hooks::{
    ensure_private_dir, lock_store, now_seconds, process_is_dead, process_start_ticks, state_dir,
    tab_identity, write_private_file,
};

/// How long a launch may take before the worker counts as never started.
const START_TIMEOUT_SECONDS: f64 = 60.0;
/// How long an agent with hooks may take to begin its task. Before that, most
/// agents ask whether to trust a folder that is new to them, and no hook says so.
const BEGIN_TIMEOUT_SECONDS: f64 = 20.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkerState {
    /// Its workspace is opening.
    Starting,
    Working,
    /// The agent asks something in its own terminal, such as a permission.
    NeedsInput,
    /// The agent ended its turn without a report.
    Idle,
    /// Reported as finished.
    Done,
    /// Reported as unable to go on.
    Blocked,
    /// The agent is not running, and did not report that it was done.
    Exited,
    /// Its workspace is gone.
    Closed,
}

impl WorkerState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Working => "working",
            Self::NeedsInput => "needs input",
            Self::Idle => "idle",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Exited => "exited",
            Self::Closed => "closed",
        }
    }

    /// There is something for the coordinator or the user to look at.
    pub(crate) fn is_settled(self) -> bool {
        !matches!(self, Self::Starting | Self::Working)
    }

    /// The sidebar color of the worker's workspace.
    pub(crate) fn color(self) -> Option<&'static str> {
        match self {
            Self::Starting | Self::Working => Some("blue"),
            Self::NeedsInput => Some("amber"),
            Self::Idle => Some("teal"),
            Self::Done => Some("green"),
            Self::Blocked | Self::Exited => Some("red"),
            Self::Closed => None,
        }
    }
}

/// A process that a reused PID cannot stand in for.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProcessId {
    pub(crate) pid: u32,
    started: u64,
}

impl ProcessId {
    pub(crate) fn of(pid: u32) -> Option<Self> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        if process_is_dead(&stat) {
            return None;
        }
        Some(Self {
            pid,
            started: process_start_ticks(&stat)?,
        })
    }

    pub(crate) fn is_running(self) -> bool {
        Self::of(self.pid) == Some(self)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct WorktreeRecord {
    /// The checkout the worktree was made from.
    pub(crate) repo: PathBuf,
    pub(crate) path: PathBuf,
    pub(crate) branch: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Worker {
    pub(crate) name: String,
    /// The Limux instance the worker belongs to.
    pub(crate) socket: PathBuf,
    pub(crate) agent: String,
    #[serde(default)]
    pub(crate) agent_args: Vec<String>,
    pub(crate) cwd: PathBuf,
    #[serde(default)]
    pub(crate) worktree: Option<WorktreeRecord>,
    pub(crate) task: String,
    pub(crate) state: WorkerState,
    /// The worker's last report, or why it stopped.
    #[serde(default)]
    pub(crate) summary: Option<String>,
    #[serde(default)]
    pub(crate) workspace_id: Option<String>,
    #[serde(default)]
    pub(crate) surface_id: Option<String>,
    /// The tab that dispatched the worker, when that was a Limux terminal.
    #[serde(default)]
    pub(crate) coordinator_tab: Option<String>,
    #[serde(default)]
    pub(crate) process: Option<ProcessId>,
    /// Limux's hooks are installed for the agent.
    #[serde(default)]
    pub(crate) has_hooks: bool,
    /// The agent conversation whose hooks speak for this worker.
    #[serde(default)]
    pub(crate) session_id: Option<String>,
    /// The agent process that `session_id` runs in. It differs from `process`
    /// when that is a wrapper.
    #[serde(default)]
    pub(crate) agent_process: Option<ProcessId>,
    /// The tool call that waits for a permission, if the agent told which.
    #[serde(default)]
    pub(crate) asks_about: Option<u64>,
    /// `wait` has already returned the current state.
    #[serde(default)]
    pub(crate) seen: bool,
    pub(crate) created_at: f64,
    pub(crate) updated_at: f64,
}

impl Worker {
    pub(crate) fn is_running(&self) -> bool {
        self.process.is_some_and(ProcessId::is_running)
    }

    /// Whether the worker may still change files in its folder.
    pub(crate) fn is_active(&self) -> bool {
        self.state == WorkerState::Starting || self.is_running()
    }

    /// Whether the worker goes on without the coordinator: it works, or waits for
    /// the user's answer. No agent tells when the user has given that answer.
    pub(crate) fn is_under_way(&self) -> bool {
        match self.state {
            WorkerState::Starting | WorkerState::Working => true,
            WorkerState::NeedsInput => self.is_running(),
            _ => false,
        }
    }

    pub(crate) fn set_state(&mut self, state: WorkerState) {
        if self.state != state {
            self.state = state;
            self.seen = false;
        }
        if state == WorkerState::Working {
            // What it said about its last turn is out of date.
            self.summary = None;
        }
        if state != WorkerState::NeedsInput {
            self.asks_about = None;
        }
        self.updated_at = now_seconds();
    }

    /// Notices what no process could report: a closed workspace, an agent that
    /// is gone, or one that never started. `workspaces` is None when Limux could
    /// not be asked.
    pub(crate) fn refresh(&mut self, workspaces: Option<&BTreeSet<String>>, now: f64) {
        let closed = workspaces
            .zip(self.workspace_id.as_ref())
            .is_some_and(|(open, id)| !open.contains(id));
        if closed {
            if self.state != WorkerState::Closed {
                self.set_state(WorkerState::Closed);
            }
            return;
        }
        match self.state {
            WorkerState::Starting if now - self.created_at > START_TIMEOUT_SECONDS => {
                self.set_state(WorkerState::Exited);
                self.summary =
                    Some("the agent did not start; read its terminal to see why".to_string());
            }
            WorkerState::Working
                if self.is_running()
                    && self.has_hooks
                    && self.session_id.is_none()
                    && now - self.updated_at > BEGIN_TIMEOUT_SECONDS =>
            {
                self.set_state(WorkerState::NeedsInput);
                self.summary = Some(
                    "the agent has not begun its task; it may be asking whether to trust the folder"
                        .to_string(),
                );
            }
            WorkerState::Working | WorkerState::NeedsInput | WorkerState::Idle
                if !self.is_running() =>
            {
                self.set_state(WorkerState::Exited);
                self.summary = Some("the agent exited without a report".to_string());
            }
            _ => {}
        }
    }

    /// Whether a hook of `session_id` speaks for this worker. An agent that the
    /// worker itself runs has a session and a process of its own, and must not.
    fn owns_hook(&self, hook: &WorkerHook<'_>) -> bool {
        self.session_id.is_none()
            || self.session_id.as_deref() == hook.session_id
            || (hook.replaces_session && self.agent_process == hook.process)
            || !self.is_running()
    }

    /// Applies an agent hook. Returns whether it was this worker's.
    pub(crate) fn apply_hook(&mut self, hook: &WorkerHook<'_>) -> bool {
        if !self.owns_hook(hook) {
            return false;
        }
        if let Some(session_id) = hook.session_id {
            self.session_id = Some(session_id.to_string());
            self.agent_process = hook.process;
        }
        // Limux restores an agent as a new process.
        if !self.is_running() {
            self.process = hook.process.or(self.process);
        }
        match hook.event {
            HookEvent::PromptSubmitted => self.set_state(WorkerState::Working),
            HookEvent::TurnEnded
                if matches!(
                    self.state,
                    WorkerState::Starting | WorkerState::Working | WorkerState::NeedsInput
                ) =>
            {
                self.set_state(WorkerState::Idle);
            }
            // Agents also notify when they have waited a while for a prompt,
            // which says nothing new once the turn has ended.
            HookEvent::AsksUser
                if matches!(self.state, WorkerState::Starting | WorkerState::Working) =>
            {
                self.set_state(WorkerState::NeedsInput);
            }
            HookEvent::SessionStarted if self.state == WorkerState::Exited => {
                self.set_state(WorkerState::Idle);
                self.summary = Some("the agent is running again; message it to go on".to_string());
            }
            HookEvent::Invoked
                if !matches!(self.state, WorkerState::Done | WorkerState::Blocked) =>
            {
                self.set_state(WorkerState::Working);
            }
            // A tool that ran was allowed. Others can finish while one waits.
            HookEvent::ToolFinished(tool)
                if self.state == WorkerState::NeedsInput
                    && self.asks_about.is_none_or(|asked| asked == tool) =>
            {
                self.set_state(WorkerState::Working);
            }
            HookEvent::AsksPermission(tool)
                if matches!(
                    self.state,
                    WorkerState::Starting | WorkerState::Working | WorkerState::NeedsInput
                ) =>
            {
                self.set_state(WorkerState::NeedsInput);
                self.asks_about = Some(tool);
            }
            HookEvent::TurnFailed
                if !matches!(self.state, WorkerState::Done | WorkerState::Blocked) =>
            {
                self.set_state(WorkerState::Idle);
                self.summary = Some(format!(
                    "the agent stopped with an error: {}",
                    hook.error.unwrap_or("it did not say which")
                ));
            }
            HookEvent::Invoked
            | HookEvent::TurnEnded
            | HookEvent::TurnFailed
            | HookEvent::AsksPermission(_)
            | HookEvent::ToolFinished(_)
            | HookEvent::AsksUser
            | HookEvent::SessionStarted
            | HookEvent::Other => {}
        }
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HookEvent {
    SessionStarted,
    /// The agent calls its model, also in the rest of a turn after a report.
    Invoked,
    PromptSubmitted,
    TurnEnded,
    /// The turn ended in an error, such as a usage limit.
    TurnFailed,
    AsksUser,
    /// The agent shows a permission dialog for this tool call.
    AsksPermission(u64),
    ToolFinished(u64),
    Other,
}

pub(crate) struct WorkerHook<'a> {
    pub(crate) event: HookEvent,
    pub(crate) session_id: Option<&'a str>,
    /// What went wrong, for [`HookEvent::TurnFailed`].
    pub(crate) error: Option<&'a str>,
    /// The agent replaced its own conversation, as `/clear` does.
    pub(crate) replaces_session: bool,
    pub(crate) process: Option<ProcessId>,
}

#[derive(Default, Serialize, Deserialize)]
struct WorkerFile {
    version: u32,
    #[serde(default)]
    workers: Vec<Worker>,
}

/// The workers of one Limux instance.
pub(crate) struct WorkerStore {
    path: PathBuf,
    socket: PathBuf,
}

impl WorkerStore {
    pub(crate) fn new(socket: &Path) -> Self {
        let dir = std::env::var_os("LIMUX_AGENT_HOOK_STATE_DIR")
            .filter(|dir| !dir.is_empty())
            .map_or_else(state_dir, PathBuf::from);
        Self::in_dir(&dir, socket)
    }

    fn in_dir(dir: &Path, socket: &Path) -> Self {
        Self {
            path: dir.join("agent-workers.json"),
            socket: socket.to_path_buf(),
        }
    }

    /// Where files that belong to the workers go.
    pub(crate) fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }

    pub(crate) fn workers(&self) -> Result<Vec<Worker>> {
        let mut workers = self.load()?.workers;
        workers.retain(|worker| worker.socket == self.socket);
        Ok(workers)
    }

    /// Changes this instance's workers. Nothing is written when `change` fails
    /// or leaves them as they were.
    pub(crate) fn update<T>(
        &self,
        change: impl FnOnce(&mut Vec<Worker>) -> Result<T>,
    ) -> Result<T> {
        let _lock = lock_store(&self.path)?;
        let (before, others): (Vec<_>, Vec<_>) = self
            .load()?
            .workers
            .into_iter()
            .partition(|worker| worker.socket == self.socket);
        let mut workers = before.clone();
        let result = change(&mut workers)?;
        if workers != before {
            workers.extend(others);
            self.save(&WorkerFile {
                version: 1,
                workers,
            })?;
        }
        Ok(result)
    }

    fn load(&self) -> Result<WorkerFile> {
        let raw = match fs::read(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(WorkerFile::default()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read {}", self.path.display()));
            }
        };
        serde_json::from_slice(&raw)
            .with_context(|| format!("failed to parse {}", self.path.display()))
    }

    fn save(&self, file: &WorkerFile) -> Result<()> {
        ensure_private_dir(self.dir())?;
        let temp = self
            .path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        write_private_file(&temp, &serde_json::to_vec_pretty(file)?)?;
        fs::rename(&temp, &self.path)
            .with_context(|| format!("failed to replace {}", self.path.display()))
    }
}

/// The worker that a terminal runs: the one named in its environment, or, once
/// Limux has restored the terminal without that, the one of its tab.
pub(crate) fn worker_of_terminal<'a>(
    workers: &'a mut [Worker],
    name: Option<&str>,
    surface_id: Option<&str>,
) -> Option<&'a mut Worker> {
    let index = match name {
        Some(name) => workers.iter().position(|worker| worker.name == name),
        None => {
            let tab = tab_identity(surface_id?);
            workers.iter().position(|worker| {
                !tab.is_empty() && worker.surface_id.as_deref().map(tab_identity) == Some(tab)
            })
        }
    };
    index.map(|index| &mut workers[index])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn worker(name: &str, state: WorkerState) -> Worker {
        Worker {
            name: name.to_string(),
            socket: "/run/limux.sock".into(),
            agent: "claude".to_string(),
            agent_args: Vec::new(),
            cwd: format!("/src/{name}").into(),
            worktree: None,
            task: "fix the tests".to_string(),
            state,
            summary: None,
            workspace_id: Some(format!("ws-{name}")),
            surface_id: Some(format!("4:tab-{name}")),
            coordinator_tab: None,
            process: ProcessId::of(std::process::id()),
            has_hooks: true,
            session_id: Some("main".to_string()),
            agent_process: ProcessId::of(std::process::id()),
            asks_about: None,
            seen: true,
            created_at: 100.0,
            updated_at: 100.0,
        }
    }

    fn hook(event: HookEvent, session_id: &str) -> WorkerHook<'_> {
        WorkerHook {
            event,
            session_id: Some(session_id),
            error: None,
            replaces_session: false,
            process: None,
        }
    }

    #[test]
    fn hooks_follow_a_turn_and_keep_what_the_worker_reported() {
        use HookEvent::{
            AsksPermission, AsksUser, Invoked, PromptSubmitted, ToolFinished, TurnEnded, TurnFailed,
        };
        use WorkerState::{Blocked, Done, Idle, NeedsInput, Starting, Working};
        for (from, event, to) in [
            (Starting, PromptSubmitted, Working),
            (Working, AsksUser, NeedsInput),
            (NeedsInput, TurnEnded, Idle),
            (Working, TurnEnded, Idle),
            (Idle, AsksUser, Idle),
            (Done, TurnEnded, Done),
            (Done, AsksUser, Done),
            (Blocked, TurnEnded, Blocked),
            (Done, PromptSubmitted, Working),
            (Idle, Invoked, Working),
            (Done, Invoked, Done),
            (Working, TurnFailed, Idle),
            // A usage limit right after a report does not undo the work.
            (Done, TurnFailed, Done),
            (Blocked, TurnFailed, Blocked),
            (Working, AsksPermission(1), NeedsInput),
            (Done, AsksPermission(1), Done),
            // The agent did not say what it asks about.
            (NeedsInput, ToolFinished(1), Working),
            (Done, ToolFinished(1), Done),
        ] {
            let mut worker = worker("api", from);
            assert!(worker.apply_hook(&hook(event, "main")));
            assert_eq!(worker.state, to, "{from:?} after {event:?}");
            assert_eq!(worker.seen, from == to, "{from:?} after {event:?}");
        }
    }

    #[test]
    fn an_agent_that_the_worker_runs_does_not_speak_for_it() {
        let mut worker = worker("api", WorkerState::Working);
        assert!(!worker.apply_hook(&hook(HookEvent::TurnEnded, "nested")));
        assert_eq!(worker.state, WorkerState::Working);

        // Not even one that resumes a conversation, in a process of its own.
        assert!(!worker.apply_hook(&WorkerHook {
            replaces_session: true,
            process: ProcessId::of(1),
            ..hook(HookEvent::SessionStarted, "resumed")
        }));
        assert_eq!(worker.session_id.as_deref(), Some("main"));

        // `/clear` starts a new conversation in the same agent.
        assert!(worker.apply_hook(&WorkerHook {
            replaces_session: true,
            process: worker.agent_process,
            ..hook(HookEvent::Other, "cleared")
        }));
        assert!(worker.apply_hook(&hook(HookEvent::TurnEnded, "cleared")));
        assert_eq!(worker.state, WorkerState::Idle);
    }

    #[test]
    fn only_the_tool_that_was_asked_about_answers_the_question() {
        let mut worker = worker("api", WorkerState::Working);
        worker.apply_hook(&hook(HookEvent::AsksPermission(7), "main"));
        worker.apply_hook(&hook(HookEvent::AsksUser, "main"));
        worker.seen = true;
        assert!(worker.is_under_way());
        worker.apply_hook(&hook(HookEvent::ToolFinished(8), "main"));
        assert_eq!(worker.state, WorkerState::NeedsInput);
        assert!(worker.seen);
        worker.apply_hook(&hook(HookEvent::ToolFinished(7), "main"));
        assert_eq!(worker.state, WorkerState::Working);
        assert_eq!(worker.asks_about, None);

        worker.state = WorkerState::NeedsInput;
        worker.process = None;
        assert!(!worker.is_under_way());
    }

    #[test]
    fn a_restored_agent_takes_over_its_worker() {
        let mut worker = worker("api", WorkerState::Exited);
        worker.process = None;
        let process = ProcessId::of(std::process::id());
        assert!(worker.apply_hook(&WorkerHook {
            process,
            ..hook(HookEvent::SessionStarted, "resumed")
        }));
        assert_eq!(worker.process, process);
        assert_eq!(worker.state, WorkerState::Idle);
        assert!(worker.apply_hook(&hook(HookEvent::PromptSubmitted, "resumed")));
        assert_eq!(worker.state, WorkerState::Working);
    }

    #[test]
    fn refresh_notices_closed_workspaces_and_dead_agents() {
        let open = BTreeSet::from(["ws-api".to_string()]);
        let refreshed = |mut worker: Worker, open: Option<&BTreeSet<String>>, now| {
            worker.refresh(open, now);
            worker.state
        };
        let working = worker("api", WorkerState::Working);
        assert_eq!(
            refreshed(working.clone(), Some(&open), 0.0),
            WorkerState::Working
        );
        assert_eq!(
            refreshed(working.clone(), Some(&BTreeSet::new()), 0.0),
            WorkerState::Closed
        );
        // Without an answer from Limux, the workspace may well be open.
        assert_eq!(refreshed(working.clone(), None, 0.0), WorkerState::Working);

        let dead = Worker {
            process: None,
            ..working
        };
        assert_eq!(refreshed(dead, Some(&open), 0.0), WorkerState::Exited);
        let done = Worker {
            process: None,
            ..worker("api", WorkerState::Done)
        };
        assert_eq!(refreshed(done, Some(&open), 0.0), WorkerState::Done);

        let starting = Worker {
            process: None,
            workspace_id: None,
            ..worker("api", WorkerState::Starting)
        };
        assert_eq!(
            refreshed(starting.clone(), Some(&open), 130.0),
            WorkerState::Starting
        );
        assert_eq!(refreshed(starting, Some(&open), 161.0), WorkerState::Exited);
    }

    #[test]
    fn an_agent_that_does_not_begin_needs_a_look() {
        let unbegun = Worker {
            session_id: None,
            ..worker("api", WorkerState::Working)
        };
        let refreshed = |mut worker: Worker, now| {
            worker.refresh(None, now);
            worker
        };
        assert_eq!(
            refreshed(unbegun.clone(), 119.0).state,
            WorkerState::Working
        );
        let mut waiting = refreshed(unbegun.clone(), 121.0);
        assert_eq!(waiting.state, WorkerState::NeedsInput);
        assert!(waiting.summary.as_deref().unwrap().contains("trust"));
        // Without hooks there is nothing to expect.
        let silent = Worker {
            has_hooks: false,
            ..unbegun
        };
        assert_eq!(refreshed(silent, 121.0).state, WorkerState::Working);

        waiting.apply_hook(&hook(HookEvent::PromptSubmitted, "main"));
        assert_eq!(waiting.state, WorkerState::Working);
        assert_eq!(waiting.summary, None);
    }

    #[test]
    fn a_process_is_known_by_its_start_time() {
        let this = ProcessId::of(std::process::id()).unwrap();
        assert!(this.is_running());
        let reused = ProcessId {
            started: this.started + 1,
            ..this
        };
        assert!(!reused.is_running());
    }

    #[test]
    fn stores_keep_each_instance_apart() {
        let dir = tempfile::tempdir().unwrap();
        let one = WorkerStore::in_dir(dir.path(), Path::new("/run/limux.sock"));
        let two = WorkerStore::in_dir(dir.path(), Path::new("/run/other.sock"));
        assert!(one.workers().unwrap().is_empty());
        one.update(|workers| {
            workers.push(worker("api", WorkerState::Working));
            Ok(())
        })
        .unwrap();
        two.update(|workers| {
            assert!(workers.is_empty());
            workers.push(Worker {
                socket: "/run/other.sock".into(),
                ..worker("api", WorkerState::Done)
            });
            Ok(())
        })
        .unwrap();
        assert_eq!(one.workers().unwrap()[0].state, WorkerState::Working);
        assert_eq!(two.workers().unwrap()[0].state, WorkerState::Done);

        let failed: Result<()> = one.update(|workers| {
            workers.clear();
            anyhow::bail!("no")
        });
        assert!(failed.is_err());
        assert_eq!(one.workers().unwrap().len(), 1);
    }

    #[test]
    fn a_terminal_is_matched_by_name_and_then_by_tab() {
        let mut workers = vec![
            worker("api", WorkerState::Working),
            worker("web", WorkerState::Working),
        ];
        let mut find = |name, surface| {
            worker_of_terminal(&mut workers, name, surface).map(|worker| worker.name.clone())
        };
        assert_eq!(find(Some("web"), Some("4:tab-api")).as_deref(), Some("web"));
        // The pane number changes when Limux restores the tab.
        assert_eq!(find(None, Some("9:tab-api")).as_deref(), Some("api"));
        assert_eq!(find(None, Some("9:tab-other")), None);
        assert_eq!(find(None, None), None);
    }
}

//! `limux coordinator`: send agents off into different folders and follow them.
//!
//! Each worker is an agent in a workspace of its own. `dispatch` records it and
//! opens the workspace, whose terminal runs `coordinator launch <worker>`; that
//! replaces itself with the agent, so the recorded process is the agent. Agent
//! hooks, `report` and [`refresh`] then keep the record up to date, and `wait`
//! and `list` read it. The records are in [`store`].

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use tokio::time::Instant;

mod briefing;
mod store;
mod worktree;

use crate::agent_hooks::{now_seconds, tab_identity, write_private_file, AgentKind};
use crate::command_args::{checked_args, split_text_args};
use crate::{
    agent_ancestor_process, agent_launch_command, env_opt, get_string, hook_cli_command,
    hook_command, hook_session_id, hook_str, nonempty, parse_flag, parse_opt, shell_single_quote,
    Client, CommandOutput,
};
use store::{
    worker_of_terminal, HookEvent, ProcessId, Worker, WorkerHook, WorkerState, WorkerStore,
};

/// Names the worker in the environment of its agent.
const WORKER_ENV: &str = "LIMUX_WORKER";
/// The sidebar group that holds the workers' workspaces.
const GROUP: &str = "Agent workers";
/// Linux limits one argument to 128 KiB, and the task is part of one.
const MAX_TASK_BYTES: usize = 100 * 1024;
const WAIT_POLL: Duration = Duration::from_millis(500);
const DEFAULT_WAIT: Duration = Duration::from_secs(100);
/// How long an agent may take to exit before its worktree is removed.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
/// Agents drop an Enter that arrives together with the paste before it.
const PASTE_SETTLE: Duration = Duration::from_millis(200);

pub(crate) async fn run(client: &mut Client, args: &[String], json: bool) -> Result<CommandOutput> {
    let Some((subcommand, args)) = args.split_first() else {
        bail!("coordinator requires a subcommand; run `limux coordinator --help`");
    };
    let (payload, text) = match subcommand.as_str() {
        "start" => start(client, args).await?,
        "guide" => {
            checked_args("coordinator guide", args, &[], &[], 0)?;
            let guide = briefing::coordinator(&limux_command()?);
            (json!({ "guide": guide }), guide)
        }
        "dispatch" => dispatch(client, args).await?,
        "list" => {
            checked_args("coordinator list", args, &[], &[], 0)?;
            let workers = refresh(client).await?;
            let text = render_workers(&workers, now_seconds());
            (json!({ "workers": worker_rows(&workers) }), text)
        }
        "wait" => wait(client, args).await?,
        "read" => read(client, args).await?,
        "message" => message(client, args).await?,
        "focus" => focus(client, args).await?,
        "close" => close(client, args).await?,
        "report" => report(client, args).await?,
        "launch" => launch(client, args)?,
        _ => bail!("unknown coordinator subcommand {subcommand:?}; run `limux coordinator --help`"),
    };
    Ok(if json {
        CommandOutput::Json(payload)
    } else {
        CommandOutput::Text(text)
    })
}

/// How an agent should call this CLI. Quoted only when it has to be, because
/// agents match commands against their permission rules as text.
fn limux_command() -> Result<String> {
    let quoted = hook_cli_command()?;
    let plain = quoted.trim_matches('\'');
    let is_plain = plain
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || "/._-+".contains(ch));
    Ok(if is_plain { plain.to_string() } else { quoted })
}

// ---------------------------------------------------------------------------
// Starting agents
// ---------------------------------------------------------------------------

/// The arguments that start `agent` interactively with a first prompt.
fn agent_arguments(
    agent: &str,
    extra: &[String],
    allowed_commands: &[String],
    prompt: String,
) -> Vec<String> {
    let mut arguments = extra.to_vec();
    match agent {
        "claude" => {
            // The `=` keeps this option, which takes a list, off the prompt.
            arguments.extend(
                allowed_commands
                    .iter()
                    .map(|command| format!("--allowedTools=Bash({command}:*)")),
            );
            // Options of `extra` that take a list would swallow the prompt too.
            arguments.extend(["--".to_string(), prompt]);
        }
        "gemini" | "agy" => arguments.extend(["--prompt-interactive".to_string(), prompt]),
        "opencode" => arguments.extend(["--prompt".to_string(), prompt]),
        _ => arguments.push(prompt),
    }
    arguments
}

/// The first Claude Code that knows every hook below. An older one ignores the
/// whole settings that name a hook it does not know.
const CLAUDE_WORKER_HOOKS_SINCE: [u32; 3] = [2, 1, 78];

/// Hooks that only a worker needs: what it asks, that it got the answer, and that
/// its turn failed. They are for this one agent, so the user's settings stay as
/// they are.
fn claude_worker_settings(executable: &str, extra: &[String]) -> Result<Option<String>> {
    // Claude Code only reads one --settings, and the user's own goes first.
    let has_settings = extra
        .iter()
        .any(|arg| arg == "--settings" || arg.starts_with("--settings="));
    if has_settings {
        return Ok(None);
    }
    let version = Command::new(executable)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let is_known = version
        .ok()
        .and_then(|output| claude_version(&String::from_utf8_lossy(&output.stdout)))
        .is_some_and(|version| version >= CLAUDE_WORKER_HOOKS_SINCE);
    if !is_known {
        return Ok(None);
    }
    let mut hooks = serde_json::Map::new();
    for (event, limux_event) in [
        ("PermissionRequest", "permission-request"),
        ("PostToolUse", "post-tool-use"),
        ("PostToolUseFailure", "post-tool-use"),
        ("StopFailure", "stop-failure"),
    ] {
        let command = hook_command(AgentKind::Claude, limux_event, false)?;
        hooks.insert(
            event.to_string(),
            json!([{
                "matcher": "*",
                "hooks": [{"type": "command", "command": command, "timeout": 5}],
            }]),
        );
    }
    Ok(Some(format!("--settings={}", json!({ "hooks": hooks }))))
}

/// The version in the output of `claude --version`, `2.1.358 (Claude Code)`.
fn claude_version(output: &str) -> Option<[u32; 3]> {
    let mut parts = output
        .split_whitespace()
        .next()?
        .split('.')
        .map(|part| part.parse().ok());
    Some([parts.next()??, parts.next()??, parts.next()??])
}

fn resolve_agent(args: &[String]) -> Result<(&'static str, String)> {
    let agent = parse_opt(args, "--agent").unwrap_or_else(|| "claude".to_string());
    agent_launch_command(&agent).ok_or_else(|| {
        anyhow!("unknown agent {agent:?}; use claude, codex, opencode, gemini or agy")
    })
}

fn agent_args(args: &[String]) -> Vec<String> {
    args.chunks(2)
        .filter(|pair| pair[0] == "--agent-arg")
        .filter_map(|pair| pair.get(1).cloned())
        .collect()
}

fn check_installed(executable: &str) -> Result<()> {
    let found = env::var_os("PATH").is_some_and(|path| {
        env::split_paths(&path).any(|dir| {
            use std::os::unix::fs::PermissionsExt as _;
            fs::metadata(dir.join(executable))
                .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
        })
    });
    if !found {
        bail!("{executable} was not found on PATH, where a shell alias does not count; install it, or choose another --agent");
    }
    Ok(())
}

/// Replaces this process with an agent.
fn exec_agent(executable: &str, arguments: Vec<String>, worker: Option<&str>) -> anyhow::Error {
    let mut command = Command::new(executable);
    command.args(arguments);
    match worker {
        Some(worker) => command.env(WORKER_ENV, worker),
        None => command.env_remove(WORKER_ENV),
    };
    anyhow::Error::new(command.exec()).context(format!("failed to start {executable}"))
}

/// `limux coordinator start`: an agent that coordinates, in a new workspace.
async fn start(client: &mut Client, args: &[String]) -> Result<(Value, String)> {
    let (options, task) = split_text_args(
        args,
        &["--agent", "--agent-arg", "--cwd", "--task-file"],
        &["--dry-run", "--here"],
    );
    let task = read_task(task?, &options)?;
    let (agent, executable) = resolve_agent(&options)?;
    let cwd = match parse_opt(&options, "--cwd") {
        Some(cwd) => existing_folder(&cwd)?,
        None => env::current_dir().context("could not resolve the current folder")?,
    };
    let limux = limux_command()?;
    let prompt = briefing::coordinator_prompt(&limux, task.as_deref());
    if parse_flag(&options, "--dry-run") {
        let text = format!("Would start {agent} in {}:\n\n{prompt}", cwd.display());
        return Ok((
            json!({"agent": agent, "cwd": cwd, "prompt": prompt, "dry_run": true}),
            text,
        ));
    }
    check_installed(&executable)?;
    if parse_flag(&options, "--here") {
        env::set_current_dir(&cwd).with_context(|| format!("failed to enter {}", cwd.display()))?;
        let extra = agent_args(&options);
        return Err(exec_coordinator(agent, &executable, &extra, &limux, prompt));
    }

    let store = WorkerStore::new(&client.socket);
    crate::agent_hooks::ensure_private_dir(store.dir())?;
    let prompt_file = store
        .dir()
        .join(format!("coordinator-prompt-{}.txt", std::process::id()));
    write_private_file(&prompt_file, prompt.as_bytes())?;
    let mut command = format!(
        "{} coordinator launch --agent {agent} --prompt-file {}",
        hook_cli_command()?,
        shell_single_quote(&prompt_file.to_string_lossy())
    );
    for argument in agent_args(&options) {
        command.push_str(&format!(" --agent-arg {}", shell_single_quote(&argument)));
    }
    let created = client
        .call(
            "workspace.create",
            json!({"name": "Coordinator", "cwd": cwd, "command": command}),
        )
        .await;
    let created = match created {
        Ok(created) => created,
        Err(error) => {
            let _ = fs::remove_file(&prompt_file);
            return Err(error.context("could not open the coordinator's workspace"));
        }
    };
    let text = format!("OK started {agent} as the coordinator in {}", cwd.display());
    Ok((
        json!({"agent": agent, "cwd": cwd, "workspace_id": created["workspace_id"]}),
        text,
    ))
}

/// Become the coordinator's agent. Returns only on failure.
fn exec_coordinator(
    agent: &str,
    executable: &str,
    extra: &[String],
    limux: &str,
    prompt: String,
) -> anyhow::Error {
    // What only looks. Sending agents out and typing to them stays a decision
    // that the agent's own permission rules put to the user.
    let allowed =
        ["guide", "list", "wait", "read"].map(|name| format!("{limux} coordinator {name}"));
    let arguments = agent_arguments(agent, extra, &allowed, prompt);
    exec_agent(executable, arguments, None)
}

/// What the terminal of a new workspace runs. Not for users.
fn launch(client: &Client, args: &[String]) -> Result<(Value, String)> {
    let args = checked_launch_args(args)?;
    let limux = limux_command()?;
    if let Some(prompt_file) = parse_opt(&args, "--prompt-file") {
        let (agent, executable) = resolve_agent(&args)?;
        let prompt = fs::read_to_string(&prompt_file)
            .with_context(|| format!("failed to read {prompt_file}"))?;
        let _ = fs::remove_file(&prompt_file);
        let extra = agent_args(&args);
        return Err(exec_coordinator(agent, &executable, &extra, &limux, prompt));
    }

    let name = args
        .first()
        .ok_or_else(|| anyhow!("coordinator launch requires a worker"))?;
    let store = WorkerStore::new(&client.socket);
    let worker = store.update(|workers| {
        let worker = find_mut(workers, name)?;
        if worker.is_running() {
            bail!("the worker {name} is already running");
        }
        worker.process = ProcessId::of(std::process::id());
        worker.surface_id = nonempty(env_opt("LIMUX_SURFACE_ID")).or(worker.surface_id.take());
        worker.workspace_id =
            nonempty(env_opt("LIMUX_WORKSPACE_ID")).or(worker.workspace_id.take());
        worker.session_id = None;
        worker.agent_process = None;
        worker.set_state(WorkerState::Working);
        Ok(worker.clone())
    })?;
    let result = env::set_current_dir(&worker.cwd)
        .with_context(|| format!("failed to enter {}", worker.cwd.display()));
    let error = match result {
        Ok(()) => {
            let (_, executable) = agent_launch_command(&worker.agent)
                .ok_or_else(|| anyhow!("unknown agent {}", worker.agent))?;
            let allowed = [format!("{limux} coordinator report")];
            let prompt = briefing::worker(&worker, &limux);
            let mut extra = worker.agent_args.clone();
            if worker.agent == "claude" {
                extra.extend(claude_worker_settings(&executable, &extra)?);
            }
            let arguments = agent_arguments(&worker.agent, &extra, &allowed, prompt);
            exec_agent(&executable, arguments, Some(name))
        }
        Err(error) => error,
    };
    // Only reached when the agent could not start.
    store.update(|workers| {
        let worker = find_mut(workers, name)?;
        worker.process = None;
        worker.set_state(WorkerState::Exited);
        worker.summary = Some(format!("{error:#}"));
        Ok(())
    })?;
    Err(error)
}

fn checked_launch_args(args: &[String]) -> Result<Vec<String>> {
    if args.first().is_some_and(|arg| !arg.starts_with('-')) {
        return checked_args("coordinator launch", args, &[], &[], 1);
    }
    let (options, extra) = split_text_args(args, &["--agent", "--agent-arg", "--prompt-file"], &[]);
    match extra? {
        Some(extra) => bail!("coordinator launch does not take {extra:?}"),
        None => Ok(options),
    }
}

/// `limux coordinator dispatch <folder> <task>`.
async fn dispatch(client: &mut Client, args: &[String]) -> Result<(Value, String)> {
    let (folder, args) = target(args, "dispatch", "folder")?;
    let (options, task) = split_text_args(
        args,
        &[
            "--agent",
            "--agent-arg",
            "--name",
            "--worktree",
            "--task-file",
        ],
        &["--shared", "--dry-run"],
    );
    let task = read_task(task?, &options)?
        .ok_or_else(|| anyhow!("dispatch requires a task, as text or with --task-file"))?;
    let (agent, executable) = resolve_agent(&options)?;
    let folder = existing_folder(folder)?;
    let worktree = parse_opt(&options, "--worktree")
        .map(|branch| worktree::plan(&folder, &branch))
        .transpose()?;
    let cwd = worktree
        .as_ref()
        .map_or_else(|| folder.clone(), |plan| plan.cwd.clone());
    let requested_name = parse_opt(&options, "--name");
    if requested_name
        .as_deref()
        .is_some_and(|name| worker_name(name) != name)
    {
        bail!("a worker name may only have letters, digits, '.', '_' and '-'");
    }

    let dry_run = parse_flag(&options, "--dry-run");
    if !dry_run {
        check_installed(&executable)?;
        // Fail before anything is created when Limux is not running.
        refresh_with_workspaces(client).await?;
    }
    let now = now_seconds();
    let mut worker = Worker {
        name: String::new(),
        socket: client.socket.clone(),
        agent: agent.to_string(),
        agent_args: agent_args(&options),
        cwd,
        worktree: worktree.as_ref().map(|plan| plan.record.clone()),
        task,
        state: WorkerState::Starting,
        summary: None,
        workspace_id: None,
        surface_id: None,
        coordinator_tab: caller_tab(),
        process: None,
        has_hooks: hooks_installed(agent),
        session_id: None,
        agent_process: None,
        asks_about: None,
        seen: false,
        created_at: now,
        updated_at: now,
    };
    let shared = parse_flag(&options, "--shared");
    let store = WorkerStore::new(&client.socket);
    if dry_run {
        let mut workers = store.workers()?;
        reserve(&mut workers, &mut worker, requested_name.as_deref(), shared)?;
        let prompt = briefing::worker(&worker, &limux_command()?);
        let text = format!(
            "Would start {agent} as {} in {}:\n\n{prompt}",
            worker.name,
            worker.cwd.display()
        );
        let mut row = worker_row(&worker);
        row["prompt"] = json!(prompt);
        row["dry_run"] = json!(true);
        return Ok((row, text));
    }
    // Reserve the name and the folder before the slow part, so that two
    // dispatches at once cannot take the same ones.
    store.update(|workers| reserve(workers, &mut worker, requested_name.as_deref(), shared))?;

    let opened = async {
        if let Some(plan) = &worktree {
            worktree::create(plan)?;
        }
        match open_workspace(client, &worker).await {
            Ok(workspace_id) => Ok(workspace_id),
            Err(error) => {
                if let Some(plan) = &worktree {
                    worktree::undo(plan);
                }
                Err(error)
            }
        }
    }
    .await;
    let workspace_id = match opened {
        Ok(workspace_id) => workspace_id,
        Err(error) => {
            store.update(|workers| {
                workers.retain(|other| other.name != worker.name);
                Ok(())
            })?;
            return Err(error);
        }
    };
    worker = store.update(|workers| {
        let worker = find_mut(workers, &worker.name)?;
        worker.workspace_id = Some(workspace_id.clone());
        Ok(worker.clone())
    })?;
    group_workspace(client, &workspace_id).await;
    show_state(client, &worker).await;

    let mut text = format!(
        "OK sent {} ({agent}) to {}",
        worker.name,
        worker.cwd.display()
    );
    if let Some(plan) = &worktree {
        text.push_str(&format!("\nbranch: {}", plan.record.branch));
        if plan.leaves_changes_behind {
            text.push_str(&format!(
                "\nnote: {} has uncommitted changes, which the worktree does not contain",
                plan.record.repo.display()
            ));
        }
    }
    if !worker.has_hooks {
        text.push_str(&format!(
            "\nnote: Limux's {agent} hooks are not installed, so it cannot tell when {} asks \
             something or stops without a report; run `limux hooks setup {agent}`",
            worker.name
        ));
    }
    Ok((worker_row(&worker), text))
}

/// Whether the agent's settings call Limux's hooks.
fn hooks_installed(agent: &str) -> bool {
    let settings = match agent {
        "claude" => crate::claude_settings_path(),
        "codex" => crate::codex_hooks_path(),
        "gemini" => crate::gemini_settings_path(),
        "agy" => crate::agy_hooks_path(),
        _ => return crate::opencode_plugin_path().exists(),
    };
    fs::read_to_string(settings).is_ok_and(|text| text.contains(&format!("hooks {agent} ")))
}

/// Gives `worker` a free name and adds it, unless its folder is taken.
fn reserve(
    workers: &mut Vec<Worker>,
    worker: &mut Worker,
    requested_name: Option<&str>,
    shared: bool,
) -> Result<()> {
    let taken = workers
        .iter()
        .find(|other| !shared && other.cwd == worker.cwd && other.is_active());
    if let Some(other) = taken {
        bail!(
            "{} is already working in {}; use --worktree <branch> to work beside it, or --shared to share the folder",
            other.name,
            worker.cwd.display()
        );
    }
    let is_free = |name: &str| {
        workers
            .iter()
            .all(|other| other.name != name || other.state == WorkerState::Closed)
    };
    worker.name = match requested_name {
        Some(name) if is_free(name) => name.to_string(),
        Some(name) => bail!("there is already a worker {name}; close it or choose another --name"),
        None => {
            let folder = worker.worktree.as_ref().map_or_else(
                || worker.cwd.file_name().unwrap_or_default().to_string_lossy(),
                |worktree| worktree.branch.as_str().into(),
            );
            let base = worker_name(&folder);
            std::iter::once(base.clone())
                .chain((2..).map(|number| format!("{base}-{number}")))
                .find(|name| is_free(name))
                .expect("an endless list has a free name")
        }
    };
    workers.retain(|other| other.name != worker.name);
    workers.push(worker.clone());
    Ok(())
}

/// `text` as a worker name: one word that is safe in a shell command.
fn worker_name(text: &str) -> String {
    let name: String = text
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_matches(|ch| matches!(ch, '-' | '.'));
    if name.is_empty() {
        "worker".to_string()
    } else {
        name.to_string()
    }
}

/// Opens the worker's workspace behind the one the user is in.
async fn open_workspace(client: &mut Client, worker: &Worker) -> Result<String> {
    // A new workspace is selected for a moment. One at a time, or a dispatch
    // would take another one's workspace for the user's and return to that.
    let lock_path = WorkerStore::new(&client.socket)
        .dir()
        .join("agent-workers-open.lock");
    let lock = fs::File::options()
        .create(true)
        .append(true)
        .open(&lock_path)
        .with_context(|| format!("failed to open {}", lock_path.display()))?;
    lock.lock()
        .with_context(|| format!("failed to lock {}", lock_path.display()))?;
    let original = client
        .call("workspace.current", json!({}))
        .await
        .ok()
        .and_then(|current| get_string(&current, &["workspace_id"]));
    let command = format!(
        "{} coordinator launch {}",
        hook_cli_command()?,
        shell_single_quote(&worker.name)
    );
    let created = client
        .call(
            "workspace.create",
            json!({"name": worker.name, "cwd": worker.cwd, "command": command}),
        )
        .await
        .context("could not open a workspace for the worker")?;
    if let Some(original) = original {
        let _ = client
            .call("workspace.select", json!({ "workspace_id": original }))
            .await;
    }
    get_string(&created, &["workspace_id"])
        .ok_or_else(|| anyhow!("Limux did not name the workspace it opened"))
}

/// Puts the workspace in the workers' sidebar group. The worker runs just as
/// well without it, so a failure is not one of the dispatch.
async fn group_workspace(client: &mut Client, workspace_id: &str) {
    let joined = client
        .call(
            "workspace.set_group",
            json!({"workspace_id": workspace_id, "group_id": GROUP}),
        )
        .await;
    if joined.is_err() {
        let _ = client
            .call(
                "workspace.group_create",
                json!({"name": GROUP, "color": "purple", "workspace_ids": [workspace_id]}),
            )
            .await;
    }
}

/// Shows the worker's state as the color of its workspace.
async fn show_state(client: &mut Client, worker: &Worker) {
    if let (Some(workspace_id), Some(color)) = (&worker.workspace_id, worker.state.color()) {
        let _ = client
            .call(
                "workspace.set_color",
                json!({"workspace_id": workspace_id, "color": color}),
            )
            .await;
    }
}

// ---------------------------------------------------------------------------
// Following workers
// ---------------------------------------------------------------------------

async fn open_workspaces(client: &mut Client) -> Result<BTreeSet<String>> {
    let list = client.call("workspace.list", json!({})).await?;
    let rows = list
        .get("workspaces")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Limux did not list its workspaces"))?;
    Ok(rows
        .iter()
        .filter_map(|row| get_string(row, &["workspace_id", "id"]))
        .collect())
}

/// Brings the records up to date. Works without a running Limux, so that the
/// last reports can still be read.
async fn refresh(client: &mut Client) -> Result<Vec<Worker>> {
    let open = open_workspaces(client).await.ok();
    apply_refresh(client, open.as_ref()).await
}

async fn refresh_with_workspaces(client: &mut Client) -> Result<Vec<Worker>> {
    let open = open_workspaces(client).await?;
    apply_refresh(client, Some(&open)).await
}

async fn apply_refresh(
    client: &mut Client,
    open: Option<&BTreeSet<String>>,
) -> Result<Vec<Worker>> {
    let store = WorkerStore::new(&client.socket);
    let (workers, changed) = store.update(|workers| {
        let mut changed = Vec::new();
        for worker in workers.iter_mut() {
            let before = worker.state;
            worker.refresh(open, now_seconds());
            if worker.state != before {
                changed.push(worker.clone());
            }
        }
        Ok((workers.clone(), changed))
    })?;
    for worker in &changed {
        show_state(client, worker).await;
    }
    Ok(workers)
}

/// `limux coordinator wait`: returns the workers that stopped since the last
/// wait, or the named ones as soon as one of them has stopped.
async fn wait(client: &mut Client, args: &[String]) -> Result<(Value, String)> {
    let args = checked_args("coordinator wait", args, &["--timeout"], &[], usize::MAX)?;
    let timeout = match parse_opt(&args, "--timeout") {
        Some(seconds) => seconds
            .parse::<f64>()
            .ok()
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .ok_or_else(|| anyhow!("--timeout requires a number of seconds"))?,
        None => DEFAULT_WAIT,
    };
    let mut names = Vec::new();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--timeout" => {
                words.next();
            }
            word if word.starts_with('-') => {}
            name => names.push(name.to_string()),
        }
    }
    let tab = caller_tab();
    let is_watched = |worker: &Worker| {
        if !names.is_empty() {
            return names.contains(&worker.name);
        }
        // Another coordinator waits for its own workers.
        tab.is_none() || worker.coordinator_tab.is_none() || worker.coordinator_tab == tab
    };

    let deadline = Instant::now().checked_add(timeout);
    let store = WorkerStore::new(&client.socket);
    loop {
        let workers = refresh(client).await?;
        for name in &names {
            find(&workers, name)?;
        }
        let stopped: Vec<Worker> = workers
            .iter()
            .filter(|worker| is_watched(worker))
            .filter(|worker| worker.state.is_settled())
            // A question that was already returned is up to the user.
            .filter(|worker| !worker.seen || (!names.is_empty() && !worker.is_under_way()))
            .cloned()
            .collect();
        let running: Vec<&str> = workers
            .iter()
            .filter(|worker| is_watched(worker) && worker.is_under_way())
            .map(|worker| worker.name.as_str())
            .collect();
        let asking: Vec<&str> = workers
            .iter()
            .filter(|worker| is_watched(worker) && worker.is_under_way())
            .filter(|worker| worker.state == WorkerState::NeedsInput)
            .map(|worker| worker.name.as_str())
            .collect();
        let timed_out = deadline.is_some_and(|deadline| Instant::now() >= deadline);
        if stopped.is_empty() && !running.is_empty() && !timed_out {
            tokio::time::sleep(WAIT_POLL).await;
            continue;
        }

        store.update(|workers| {
            for worker in workers.iter_mut() {
                // Unless it went on since it was read.
                let returned = stopped.iter().any(|stopped| {
                    stopped.name == worker.name && stopped.updated_at == worker.updated_at
                });
                worker.seen |= returned;
            }
            Ok(())
        })?;
        let mut text: Vec<String> = stopped.iter().map(render_stopped).collect();
        text.push(match (running.is_empty(), stopped.is_empty()) {
            (true, true) => "no worker is running".to_string(),
            (true, false) => "no other worker is running".to_string(),
            (false, _) => format!("still running: {}", running.join(", ")),
        });
        if !asking.is_empty() {
            text.push(format!(
                "waiting for the user's answer: {}",
                asking.join(", ")
            ));
        }
        let payload = json!({
            "stopped": worker_rows(&stopped),
            "running": running,
            "needs_input": asking,
            "timed_out": stopped.is_empty() && !running.is_empty(),
        });
        return Ok((payload, text.join("\n\n")));
    }
}

/// `limux coordinator read <worker>`.
async fn read(client: &mut Client, args: &[String]) -> Result<(Value, String)> {
    let (name, args) = target(args, "read", "worker")?;
    let args = checked_args("coordinator read", args, &["--lines"], &[], 0)?;
    let lines = match parse_opt(&args, "--lines") {
        Some(lines) => lines
            .parse::<u64>()
            .ok()
            .filter(|lines| *lines > 0)
            .ok_or_else(|| anyhow!("--lines must be greater than 0"))?,
        None => 60,
    };
    let worker = open_worker(client, name).await?;
    let mut params = terminal_of(&worker);
    params["lines"] = json!(lines);
    params["scrollback"] = json!(true);
    let payload = client.call("surface.read_text", params).await?;
    let text = get_string(&payload, &["text"]).unwrap_or_default();
    Ok((payload, text.trim_end().to_string()))
}

/// `limux coordinator message <worker> <text>`.
async fn message(client: &mut Client, args: &[String]) -> Result<(Value, String)> {
    let (name, args) = target(args, "message", "worker")?;
    let (options, text) = split_text_args(args, &[], &["--force"]);
    let text = text?
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| anyhow!("message requires text"))?;
    let worker = open_worker(client, name).await?;
    if !worker.is_running() {
        bail!("the agent of {name} is not running; dispatch a new worker to its folder");
    }
    if worker.state == WorkerState::NeedsInput && !parse_flag(&options, "--force") {
        bail!(
            "{name} is asking something in its terminal, and a message could answer it by accident; \
             read it with `limux coordinator read {name}`, let the user answer, or use --force"
        );
    }
    let mut params = terminal_of(&worker);
    params["text"] = json!(format!("Message from the coordinator: {text}"));
    client.call("surface.send_text", params).await?;
    tokio::time::sleep(PASTE_SETTLE).await;
    // Before the Enter, or a quick report could be overwritten.
    let worker = WorkerStore::new(&client.socket).update(|workers| {
        let worker = find_mut(workers, name)?;
        worker.set_state(WorkerState::Working);
        Ok(worker.clone())
    })?;
    let mut params = terminal_of(&worker);
    params["key"] = json!("Enter");
    client.call("surface.send_key", params).await?;
    show_state(client, &worker).await;
    Ok((worker_row(&worker), format!("OK sent to {name}")))
}

/// `limux coordinator focus <worker>`.
async fn focus(client: &mut Client, args: &[String]) -> Result<(Value, String)> {
    let (name, args) = target(args, "focus", "worker")?;
    checked_args("coordinator focus", args, &[], &[], 0)?;
    let worker = open_worker(client, name).await?;
    client
        .call(
            "workspace.select",
            json!({ "workspace_id": worker.workspace_id }),
        )
        .await?;
    Ok((worker_row(&worker), "OK".to_string()))
}

/// `limux coordinator close <worker>`: closes its workspace and forgets it.
async fn close(client: &mut Client, args: &[String]) -> Result<(Value, String)> {
    let (name, args) = target(args, "close", "worker")?;
    let args = checked_args(
        "coordinator close",
        args,
        &[],
        &["--force", "--remove-worktree"],
        0,
    )?;
    let workers = refresh_with_workspaces(client).await?;
    let worker = find(&workers, name)?.clone();
    if worker.is_active() && worker.is_under_way() && !parse_flag(&args, "--force") {
        bail!(
            "{name} is not finished ({}); wait for it, or stop it with --force",
            worker.state.as_str()
        );
    }
    let remove_worktree = parse_flag(&args, "--remove-worktree");
    if remove_worktree {
        let record = worker
            .worktree
            .as_ref()
            .ok_or_else(|| anyhow!("{name} has no worktree"))?;
        worktree::check_removable(record).context("nothing was closed")?;
    }
    if let (Some(workspace_id), true) = (&worker.workspace_id, worker.state != WorkerState::Closed)
    {
        client
            .call("workspace.close", json!({ "workspace_id": workspace_id }))
            .await
            .context("could not close the workspace")?;
    }
    let is_last = WorkerStore::new(&client.socket).update(|workers| {
        workers.retain(|other| other.name != worker.name);
        Ok(workers.is_empty())
    })?;
    if is_last {
        // Limux only deletes an empty group.
        let _ = client
            .call("workspace.group_delete", json!({ "group_id": GROUP }))
            .await;
    }

    let mut text = format!("OK closed {name}");
    if let Some(record) = &worker.worktree {
        if remove_worktree {
            // It may still write while it shuts down.
            let deadline = Instant::now() + CLOSE_TIMEOUT;
            while worker.is_running() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let kept_on = worktree::remove(record).with_context(|| {
                format!(
                    "closed {name}, but kept its worktree {}",
                    record.path.display()
                )
            })?;
            text.push_str(&format!(
                "\nremoved its worktree; its commits are on {kept_on}"
            ));
        } else {
            text.push_str(&format!(
                "\nits worktree is still at {}, on the branch {}",
                record.path.display(),
                record.branch
            ));
        }
    }
    let mut row = worker_row(&worker);
    row["worktree_removed"] = json!(remove_worktree);
    Ok((row, text))
}

/// `limux coordinator report`, which a worker runs.
async fn report(client: &mut Client, args: &[String]) -> Result<(Value, String)> {
    let (options, text) = split_text_args(args, &["--status", "--worker"], &[]);
    let summary = text?
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| anyhow!("report requires a summary"))?;
    let state = match parse_opt(&options, "--status").as_deref() {
        None | Some("done") => WorkerState::Done,
        Some("blocked") => WorkerState::Blocked,
        Some(other) => bail!("--status must be done or blocked, not {other:?}"),
    };
    let name = parse_opt(&options, "--worker").or_else(|| crate::limux_env_value(WORKER_ENV));
    let surface = crate::limux_env_value("LIMUX_SURFACE_ID");
    let worker = WorkerStore::new(&client.socket).update(|workers| {
        let worker =
            worker_of_terminal(workers, name.as_deref(), surface.as_deref()).ok_or_else(|| {
                anyhow!("this terminal is not a worker's; name one with --worker <name>")
            })?;
        worker.set_state(state);
        // The same state again is still news.
        worker.seen = false;
        worker.summary = Some(summary.clone());
        Ok(worker.clone())
    })?;

    show_state(client, &worker).await;
    let mut params = terminal_of(&worker);
    params["title"] = json!(format!("{} is {}", worker.name, state.as_str()));
    params["body"] = json!(shorten(&summary, 200));
    // The report is recorded, whether or not the user can be told.
    let _ = client.call("notification.create", params).await;
    Ok((
        worker_row(&worker),
        format!("OK reported {}", state.as_str()),
    ))
}

/// Follows a worker through its agent's hooks. Returns whether the worker has
/// already reported, so that the hook need not say again that it stopped.
///
/// A hook must never stop the agent it runs in, so problems end here.
pub(crate) async fn note_hook(
    client: &mut Client,
    agent: AgentKind,
    event: &str,
    payload: &Value,
) -> bool {
    let name = crate::limux_env_value(WORKER_ENV);
    let surface = crate::limux_env_value("LIMUX_SURFACE_ID");
    let store = WorkerStore::new(&client.socket);
    let is_worker = store.workers().is_ok_and(|mut workers| {
        worker_of_terminal(&mut workers, name.as_deref(), surface.as_deref()).is_some()
    });
    if !is_worker {
        return false;
    }

    let session_id = hook_session_id(agent, payload);
    let hook = WorkerHook {
        event: hook_event(agent, event, payload),
        session_id: session_id.as_deref(),
        error: hook_str(payload, &["last_assistant_message", "error", "message"]),
        replaces_session: matches!(event, "SessionStart" | "session-start")
            && matches!(
                hook_str(payload, &["source"]),
                Some("clear" | "resume" | "compact")
            ),
        process: agent_ancestor_process(agent).and_then(|(pid, _)| ProcessId::of(pid)),
    };
    let updated = store.update(|workers| {
        Ok(
            worker_of_terminal(workers, name.as_deref(), surface.as_deref()).and_then(|worker| {
                let before = worker.state;
                worker
                    .apply_hook(&hook)
                    .then(|| (worker.state != before, worker.clone()))
            }),
        )
    });
    let Ok(Some((changed, worker))) = updated else {
        return false;
    };
    if changed {
        show_state(client, &worker).await;
    }
    hook.event == HookEvent::TurnEnded
        && matches!(worker.state, WorkerState::Done | WorkerState::Blocked)
}

/// Identifies a tool call. The permission request does not have its id.
fn tool_call(payload: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    for key in ["tool_name", "tool_input"] {
        payload
            .get(key)
            .map(Value::to_string)
            .unwrap_or_default()
            .hash(&mut hasher);
    }
    hasher.finish()
}

fn hook_event(agent: AgentKind, event: &str, payload: &Value) -> HookEvent {
    if agent == AgentKind::OpenCode {
        // Its plugin sends most events under one name, with the real one inside.
        return match hook_str(payload, &["hook_event_name", "event"]) {
            Some("session.created") => HookEvent::SessionStarted,
            Some("session.idle") => HookEvent::TurnEnded,
            Some("session.error") => HookEvent::TurnFailed,
            _ => HookEvent::Other,
        };
    }
    match event {
        "SessionStart" | "session-start" => HookEvent::SessionStarted,
        "UserPromptSubmit" | "prompt-submit" => HookEvent::PromptSubmitted,
        "PreInvocation" | "pre-invocation" => HookEvent::Invoked,
        "PermissionRequest" | "permission-request" => HookEvent::AsksPermission(tool_call(payload)),
        "PostToolUse" | "post-tool-use" => HookEvent::ToolFinished(tool_call(payload)),
        "Notification" | "notification" => match hook_str(payload, &["notification_type"]) {
            // Any other type tells about something that needs no answer.
            None
            | Some(
                "permission_prompt"
                | "idle_prompt"
                | "elicitation_dialog"
                | "elicitation_url_dialog"
                | "agent_needs_input",
            ) => HookEvent::AsksUser,
            Some(_) => HookEvent::Other,
        },
        "StopFailure" | "stop-failure" => HookEvent::TurnFailed,
        "Stop" | "stop" | "finished"
            if agent == AgentKind::Agy
                && payload.get("fullyIdle").and_then(Value::as_bool) == Some(false) =>
        {
            HookEvent::Other
        }
        "Stop" | "stop" | "finished" => HookEvent::TurnEnded,
        _ => HookEvent::Other,
    }
}

// ---------------------------------------------------------------------------
// Arguments, lookups and output
// ---------------------------------------------------------------------------

/// The first argument, which names what the subcommand acts on.
fn target<'a>(args: &'a [String], command: &str, what: &str) -> Result<(&'a str, &'a [String])> {
    match args.split_first() {
        Some((first, rest)) if !first.is_empty() && !first.starts_with('-') => Ok((first, rest)),
        _ => bail!("coordinator {command} requires a {what} first, before any option"),
    }
}

/// The task from the command line or from `--task-file`, where `-` is standard
/// input.
fn read_task(text: Option<String>, options: &[String]) -> Result<Option<String>> {
    let task = match (text, parse_opt(options, "--task-file")) {
        (Some(_), Some(_)) => bail!("give the task as text or with --task-file, not both"),
        (text, None) => text,
        (None, Some(path)) if path == "-" => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("failed to read the task from standard input")?;
            Some(text)
        }
        (None, Some(path)) => {
            Some(fs::read_to_string(&path).with_context(|| format!("failed to read {path}"))?)
        }
    };
    let Some(task) = task else {
        return Ok(None);
    };
    let task = task.trim();
    if task.is_empty() {
        bail!("the task is empty");
    }
    if task.contains('\0') {
        bail!("the task is not text");
    }
    if task.len() > MAX_TASK_BYTES {
        bail!("the task is too long; keep the details in a file and name it in the task");
    }
    Ok(Some(task.to_string()))
}

fn existing_folder(folder: &str) -> Result<PathBuf> {
    let path = fs::canonicalize(folder).with_context(|| format!("could not find {folder}"))?;
    if !path.is_dir() {
        bail!("{} is not a folder", path.display());
    }
    Ok(path)
}

fn caller_tab() -> Option<String> {
    nonempty(env_opt("LIMUX_SURFACE_ID")).map(|surface| tab_identity(&surface).to_string())
}

fn unknown_worker(workers: &[Worker], name: &str) -> anyhow::Error {
    let known: Vec<&str> = workers.iter().map(|worker| worker.name.as_str()).collect();
    if known.is_empty() {
        anyhow!("there is no worker {name}; none has been dispatched")
    } else {
        anyhow!("there is no worker {name}; there are {}", known.join(", "))
    }
}

fn find<'a>(workers: &'a [Worker], name: &str) -> Result<&'a Worker> {
    workers
        .iter()
        .find(|worker| worker.name == name)
        .ok_or_else(|| unknown_worker(workers, name))
}

fn find_mut<'a>(workers: &'a mut [Worker], name: &str) -> Result<&'a mut Worker> {
    match workers.iter().position(|worker| worker.name == name) {
        Some(index) => Ok(&mut workers[index]),
        None => Err(unknown_worker(workers, name)),
    }
}

/// A worker whose workspace is open.
async fn open_worker(client: &mut Client, name: &str) -> Result<Worker> {
    let workers = refresh_with_workspaces(client).await?;
    let worker = find(&workers, name)?;
    if worker.state == WorkerState::Closed {
        bail!("the workspace of {name} is closed");
    }
    if worker.workspace_id.is_none() {
        bail!("the workspace of {name} is still opening");
    }
    Ok(worker.clone())
}

/// The params that address the worker's terminal. A tab keeps its id when Limux
/// restores it, and its pane does not. The tab can also move to another
/// workspace, so the workspace is only named while the tab is not known.
fn terminal_of(worker: &Worker) -> Value {
    match &worker.surface_id {
        Some(surface_id) => json!({ "surface_id": tab_identity(surface_id) }),
        None => json!({ "workspace_id": worker.workspace_id }),
    }
}

fn worker_row(worker: &Worker) -> Value {
    json!({
        "name": worker.name,
        "state": worker.state,
        "running": worker.is_running(),
        "agent": worker.agent,
        "cwd": worker.cwd,
        "worktree": worker.worktree,
        "task": worker.task,
        "summary": worker.summary,
        "workspace_id": worker.workspace_id,
        "surface_id": worker.surface_id,
        "created_at": worker.created_at,
        "updated_at": worker.updated_at,
    })
}

fn worker_rows(workers: &[Worker]) -> Vec<Value> {
    workers.iter().map(worker_row).collect()
}

fn render_workers(workers: &[Worker], now: f64) -> String {
    if workers.is_empty() {
        return "no workers; send one with `limux coordinator dispatch <folder> <task>`"
            .to_string();
    }
    let header = ["NAME", "STATE", "SINCE", "AGENT", "FOLDER"].map(str::to_string);
    let mut rows = vec![header];
    rows.extend(workers.iter().map(|worker| {
        [
            worker.name.clone(),
            worker.state.as_str().to_string(),
            render_age(now - worker.updated_at),
            worker.agent.clone(),
            home_relative(&worker.cwd),
        ]
    }));
    let widths: Vec<usize> = (0..rows[0].len())
        .map(|column| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut lines = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        lines.push(cells.join("  ").trim_end().to_string());
        let summary = index
            .checked_sub(1)
            .and_then(|index| workers[index].summary.as_deref());
        if let Some(summary) = summary {
            lines.push(format!("  {}", shorten(summary, 160)));
        }
    }
    lines.join("\n")
}

fn render_stopped(worker: &Worker) -> String {
    let mut text = format!(
        "{}: {}\nfolder: {}",
        worker.name,
        worker.state.as_str(),
        worker.cwd.display()
    );
    if let Some(worktree) = &worker.worktree {
        text.push_str(&format!("\nbranch: {}", worktree.branch));
    }
    if let Some(summary) = &worker.summary {
        text.push_str(&format!("\n{summary}"));
    }
    text
}

fn render_age(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86_399 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

fn home_relative(path: &Path) -> String {
    dirs::home_dir()
        .and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf))
        .map_or_else(
            || path.display().to_string(),
            |rest| Path::new("~").join(rest).display().to_string(),
        )
}

/// `text` on one line of at most `limit` characters.
fn shorten(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    let mut short: String = line.chars().take(limit - 1).collect();
    short.push('…');
    short
}

#[cfg(test)]
mod tests {
    use super::store::tests::worker;
    use super::*;

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn each_agent_starts_interactively_with_its_prompt() {
        let extra = strings(&["--model", "opus"]);
        let allowed = strings(&["limux coordinator report"]);
        for (agent, expected) in [
            (
                "claude",
                &[
                    "--model",
                    "opus",
                    "--allowedTools=Bash(limux coordinator report:*)",
                    "--",
                    "go",
                ][..],
            ),
            ("codex", &["--model", "opus", "go"]),
            ("opencode", &["--model", "opus", "--prompt", "go"]),
            ("gemini", &["--model", "opus", "--prompt-interactive", "go"]),
            ("agy", &["--model", "opus", "--prompt-interactive", "go"]),
        ] {
            assert_eq!(
                agent_arguments(agent, &extra, &allowed, "go".to_string()),
                expected,
                "{agent}"
            );
        }
    }

    #[test]
    fn hook_events_are_read_as_each_agent_means_them() {
        use AgentKind::{Agy, Claude, OpenCode};
        for (agent, event, payload, expected) in [
            (Claude, "stop", json!({}), HookEvent::TurnEnded),
            (Claude, "stop-failure", json!({}), HookEvent::TurnFailed),
            (Claude, "notification", json!({}), HookEvent::AsksUser),
            (
                Claude,
                "notification",
                json!({"notification_type": "permission_prompt"}),
                HookEvent::AsksUser,
            ),
            (
                Claude,
                "notification",
                json!({"notification_type": "auth_success"}),
                HookEvent::Other,
            ),
            (Agy, "pre-invocation", json!({}), HookEvent::Invoked),
            (Agy, "stop", json!({"fullyIdle": false}), HookEvent::Other),
            (
                OpenCode,
                "prompt-submit",
                json!({"event": "session.idle"}),
                HookEvent::TurnEnded,
            ),
            (
                OpenCode,
                "prompt-submit",
                json!({"event": "session.updated"}),
                HookEvent::Other,
            ),
        ] {
            assert_eq!(
                hook_event(agent, event, &payload),
                expected,
                "{agent:?} {event} {payload}"
            );
        }
    }

    #[test]
    fn worker_hooks_need_a_claude_that_knows_them() {
        for (output, known) in [
            ("2.1.358 (Claude Code)\n", true),
            ("2.1.78 (Claude Code)", true),
            ("2.1.77 (Claude Code)", false),
            ("1.9.99", false),
            ("3.0.0", true),
        ] {
            assert_eq!(
                claude_version(output).unwrap() >= CLAUDE_WORKER_HOOKS_SINCE,
                known,
                "{output}"
            );
        }
        assert_eq!(claude_version("Claude Code"), None);

        let own = strings(&["--settings={}"]);
        assert_eq!(claude_worker_settings("claude", &own).unwrap(), None);
        assert_eq!(claude_worker_settings("/no/claude", &[]).unwrap(), None);
    }

    #[test]
    fn a_permission_is_matched_to_the_tool_that_ran() {
        let ask = json!({"tool_name": "Bash", "tool_input": {"command": "ls"}});
        let ran = json!({"tool_name": "Bash", "tool_input": {"command": "ls"}, "tool_use_id": "1"});
        let other = json!({"tool_name": "Bash", "tool_input": {"command": "ps"}});
        assert_eq!(tool_call(&ask), tool_call(&ran));
        assert_ne!(tool_call(&ask), tool_call(&other));
    }

    #[test]
    fn agent_args_are_read_as_pairs() {
        let options = strings(&["--agent-arg", "--agent-arg", "--name", "--agent-arg"]);
        assert_eq!(agent_args(&options), ["--agent-arg"]);
    }

    #[test]
    fn names_are_safe_and_free() {
        assert_eq!(worker_name("fix/login page"), "fix-login-page");
        assert_eq!(worker_name("--help"), "help");
        assert_eq!(worker_name("…"), "worker");

        let mut workers = vec![
            Worker {
                cwd: "/a/api".into(),
                ..worker("api", WorkerState::Done)
            },
            worker("web", WorkerState::Closed),
        ];
        let mut add = |cwd: &str, name: Option<&str>| {
            let mut new = Worker {
                cwd: cwd.into(),
                ..worker("", WorkerState::Starting)
            };
            reserve(&mut workers, &mut new, name, false).map(|()| new.name)
        };
        assert_eq!(add("/b/api", None).unwrap(), "api-2");
        assert_eq!(add("/c/api", None).unwrap(), "api-3");
        // A closed worker gives up its name.
        assert_eq!(add("/b/web", None).unwrap(), "web");
        assert!(add("/d/x", Some("api")).is_err());
        assert_eq!(add("/d/x", Some("mine")).unwrap(), "mine");
        assert_eq!(
            workers.iter().filter(|worker| worker.name == "web").count(),
            1
        );
    }

    #[test]
    fn two_workers_share_a_folder_only_on_request() {
        let mut workers = vec![worker("api", WorkerState::Working)];
        let mut second = Worker {
            cwd: "/src/api".into(),
            ..worker("", WorkerState::Starting)
        };
        let error = reserve(&mut workers, &mut second, None, false).unwrap_err();
        assert!(error.to_string().contains("--worktree"), "{error}");
        reserve(&mut workers, &mut second, None, true).unwrap();
        assert_eq!(second.name, "api-2");

        // An agent that is gone leaves its folder free.
        let mut workers = vec![Worker {
            process: None,
            ..worker("api", WorkerState::Done)
        }];
        reserve(&mut workers, &mut second, None, false).unwrap();
    }

    #[test]
    fn workers_are_listed_with_their_reports() {
        let mut api = worker("api", WorkerState::Done);
        api.summary = Some("fixed it\nall tests pass".to_string());
        let web = worker("web-shop", WorkerState::NeedsInput);
        assert_eq!(
            render_workers(&[api, web], 220.0),
            "NAME      STATE        SINCE  AGENT   FOLDER\n\
             api       done         2m     claude  /src/api\n  \
             fixed it all tests pass\n\
             web-shop  needs input  2m     claude  /src/web-shop"
        );
        assert!(render_workers(&[], 0.0).starts_with("no workers"));
    }

    #[test]
    fn long_text_is_cut_on_a_character() {
        assert_eq!(shorten("a\n b", 5), "a b");
        assert_eq!(shorten("ééééé", 4), "ééé…");
    }
}

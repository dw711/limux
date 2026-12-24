//! `limux claude-teams`: Claude Code's agent teams with a Limux pane for each
//! teammate.
//!
//! Claude Code opens teammates in split panes only inside tmux. This starts it
//! with `TMUX` set and a `tmux` command of our own first on `PATH`, which turns
//! the few commands Claude Code sends into Limux panes. Everything else goes to
//! the real tmux, so an agent can still use that.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{env_opt, get_string, hook_cli_command, shell_single_quote, Client};

/// The subcommand that our `tmux` runs.
pub const TMUX_COMMAND: &str = "claude-teams-tmux";
/// Names the folder of the team that our `tmux` belongs to.
const TEAM_ENV: &str = "LIMUX_CLAUDE_TEAM";
const TEAMS_DIR: &str = "claude-teams";
const STATE_FILE: &str = "panes.json";
const WINDOW: &str = "@0";
const LEAD: u32 = 0;
/// How long a teammate may take to end before its pane is closed anyway.
const END_TIMEOUT: Duration = Duration::from_secs(5);
const REPORTED_VERSION: &str = "tmux 3.4";

// ------------------------------------------------------------------ starting

/// Replace this process with the lead's Claude Code. Returns only on failure.
pub fn start(args: &[String]) -> Result<()> {
    let lead = env_opt("LIMUX_SURFACE_ID")
        .ok_or_else(|| anyhow!("claude-teams has to run in a Limux terminal"))?;
    let teams = limux_control::socket_path::ensure_private_runtime_subdir(TEAMS_DIR)
        .context("failed to prepare the team folder")?;
    remove_ended_teams(&teams);

    // This process becomes Claude Code, so the folder is named after it.
    let team = teams.join(std::process::id().to_string());
    let bin = team.join("bin");
    let _ = fs::remove_dir_all(&team);
    fs::create_dir_all(&bin).context("failed to create the team folder")?;
    let shim = bin.join("tmux");
    let command = format!(
        "#!/bin/sh\nexec {} {TMUX_COMMAND} \"$@\"\n",
        hook_cli_command()?
    );
    fs::write(&shim, command).context("failed to write the tmux command")?;
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755))?;
    Team::new(lead).save(&team)?;

    let mut paths = vec![bin];
    paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    let error = Command::new("claude")
        .args(claude_arguments(args))
        .env("PATH", env::join_paths(paths)?)
        .env(
            "TMUX",
            format!("{},{},0", server(&team), std::process::id()),
        )
        .env("TMUX_PANE", pane_name(LEAD))
        .env(TEAM_ENV, &team)
        .env("CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS", "1")
        .exec();
    let _ = fs::remove_dir_all(&team);
    Err(anyhow::Error::new(error).context("failed to start claude"))
}

fn claude_arguments(args: &[String]) -> Vec<String> {
    let chosen = args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--teammate-mode" || arg.starts_with("--teammate-mode="));
    let mut arguments = Vec::new();
    if !chosen {
        arguments.extend(["--teammate-mode".to_string(), "auto".to_string()]);
    }
    arguments.extend(args.iter().cloned());
    arguments
}

/// Stands for the socket of a tmux server. Claude Code passes it back to us.
fn server(team: &Path) -> String {
    team.join("tmux").to_string_lossy().into_owned()
}

/// Folders are named after the process of the lead.
fn remove_ended_teams(teams: &Path) {
    for entry in fs::read_dir(teams).into_iter().flatten().flatten() {
        let ended = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
            .is_some_and(|process| !Path::new("/proc").join(process.to_string()).exists());
        if ended {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

// --------------------------------------------------------------------- state

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Pane {
    /// `None` until Claude Code says what to run in it.
    surface: Option<String>,
    title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Team {
    panes: BTreeMap<u32, Pane>,
    next: u32,
}

impl Team {
    fn new(lead: String) -> Self {
        let lead = Pane {
            surface: Some(lead),
            title: None,
        };
        Self {
            panes: BTreeMap::from([(LEAD, lead)]),
            next: LEAD + 1,
        }
    }

    fn load(team: &Path) -> Result<Self> {
        let raw = fs::read(team.join(STATE_FILE)).context("this team has ended")?;
        serde_json::from_slice(&raw).context("the team's list of panes is damaged")
    }

    fn save(&self, team: &Path) -> Result<()> {
        let partial = team.join("panes.partial");
        fs::write(&partial, serde_json::to_vec(self)?)
            .and_then(|()| fs::rename(&partial, team.join(STATE_FILE)))
            .context("failed to save the team's list of panes")
    }

    fn pane(&mut self, id: u32) -> Result<&mut Pane> {
        self.panes
            .get_mut(&id)
            .ok_or_else(|| anyhow!("can't find pane: {}", pane_name(id)))
    }

    /// The pane to split for the next teammate, and to which side: they share a
    /// column on the right of the lead. Claude Code splits any pane it likes and
    /// asks tmux to arrange them like that afterwards.
    fn neighbour(&self) -> Option<(&str, &'static str)> {
        self.panes.iter().rev().find_map(|(id, pane)| {
            let side = if *id == LEAD { "right" } else { "down" };
            Some((pane.surface.as_deref()?, side))
        })
    }
}

fn pane_name(id: u32) -> String {
    format!("%{id}")
}

fn pane_id(name: &str) -> Option<u32> {
    name.strip_prefix('%')?.parse().ok()
}

// ------------------------------------------------------------ tmux commands

/// A tmux command line: `tmux [-S server] command [options] [words]`.
#[derive(Debug, PartialEq, Eq)]
struct Request<'a> {
    command: &'a str,
    options: Vec<(char, &'a str)>,
    words: Vec<&'a str>,
}

/// The commands of a team, with the options that take a value. Claude Code
/// 2.1.358 sends these; older versions used `send-keys` to start a teammate.
const COMMANDS: &[(&str, &str)] = &[
    ("capture-pane", "bESt"),
    ("display-message", "cdtF"),
    ("kill-pane", "t"),
    ("list-panes", "fFt"),
    ("resize-pane", "txy"),
    ("respawn-pane", "ect"),
    ("select-layout", "t"),
    ("select-pane", "tTP"),
    ("send-keys", "cNt"),
    ("set-option", "t"),
    ("set", "t"),
    ("show-options", "t"),
    ("show", "t"),
    ("split-window", "ceFlpt"),
];

impl<'a> Request<'a> {
    /// `None` for what belongs to a real tmux: another server, or a command
    /// that a team does not use.
    fn parse(args: &'a [String], server: &str) -> Option<Self> {
        let mut args = args.iter().map(String::as_str);
        let mut command = args.next()?;
        if command == "-S" {
            if args.next()? != server {
                return None;
            }
            command = args.next()?;
        }
        let with_value = COMMANDS.iter().find(|(name, _)| *name == command)?.1;
        let mut request = Self {
            command,
            options: Vec::new(),
            words: Vec::new(),
        };
        while let Some(arg) = args.next() {
            let Some(flags) = arg.strip_prefix('-').filter(|flags| !flags.is_empty()) else {
                request.words.push(arg);
                break;
            };
            if flags == "-" {
                break;
            }
            for (at, flag) in flags.char_indices() {
                if !with_value.contains(flag) {
                    request.options.push((flag, ""));
                    continue;
                }
                let attached = &flags[at + flag.len_utf8()..];
                let value = if attached.is_empty() {
                    args.next()?
                } else {
                    attached
                };
                request.options.push((flag, value));
                break;
            }
        }
        request.words.extend(args);
        Some(request)
    }

    fn option(&self, name: char) -> Option<&'a str> {
        let found = self.options.iter().find(|(option, _)| *option == name);
        found.map(|(_, value)| *value)
    }

    /// The pane named by `-t`, or the one that the command was typed in.
    fn target(&self) -> Result<u32> {
        match self.option('t') {
            None => Ok(env_opt("TMUX_PANE")
                .and_then(|name| pane_id(&name))
                .unwrap_or(LEAD)),
            Some(name) if name.starts_with('@') || name.contains(':') => Ok(LEAD),
            Some(name) => pane_id(name).ok_or_else(|| anyhow!("can't find pane: {name}")),
        }
    }
}

/// Act as `tmux` for the team that `args` come from.
pub async fn tmux(client: &mut Client, args: &[String]) -> Result<()> {
    let Some(team) = env::var_os(TEAM_ENV).map(PathBuf::from) else {
        return run_real_tmux(args, None);
    };
    if matches!(args, [only] if only == "-V") {
        return super::print_output(REPORTED_VERSION);
    }
    let Some(request) = Request::parse(args, &server(&team)) else {
        return run_real_tmux(args, Some(&team));
    };
    // Claude Code starts several teammates at the same time.
    let lock = fs::File::create(team.join("lock")).context("this team has ended")?;
    lock.lock().context("failed to lock the team")?;
    let mut state = Team::load(&team)?;
    let before = state.clone();
    let mut closing = Vec::new();
    let output = handle(client, &team, &mut state, &request, &mut closing).await;
    if state != before {
        state.save(&team)?;
    }
    // Claude Code takes a second or two to end. At its own exit the lead closes
    // every teammate at the same time and waits only a moment.
    drop(lock);
    for (id, surface) in closing {
        end_command(&team, id).await;
        close(client, &surface).await?;
    }
    match output? {
        Some(text) => super::print_output(&text),
        None => Ok(()),
    }
}

/// Replace this process with the next `tmux` on `PATH`, without the variables
/// that make it look like it is inside one.
fn run_real_tmux(args: &[String], team: Option<&Path>) -> Result<()> {
    let ours = team.map(|team| team.join("bin"));
    let paths: Vec<PathBuf> = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .filter(|path| Some(path) != ours.as_ref())
        .collect();
    let paths: OsString = env::join_paths(paths)?;
    let error = Command::new("tmux")
        .args(args)
        .env("PATH", paths)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove(TEAM_ENV)
        .exec();
    if error.kind() == ErrorKind::NotFound {
        bail!("tmux is not installed, and Limux only opens panes for teammates");
    }
    Err(anyhow::Error::new(error).context("failed to run tmux"))
}

async fn handle(
    client: &mut Client,
    team: &Path,
    state: &mut Team,
    request: &Request<'_>,
    closing: &mut Vec<(u32, String)>,
) -> Result<Option<String>> {
    match request.command {
        "show" | "show-options" => {
            // Limux reports focus changes to the terminal, which this asks.
            let value = match request.words.first() {
                Some(&"focus-events") => "on",
                _ => "",
            };
            return Ok(Some(value.to_string()));
        }
        "display-message" => {
            let id = request.target()?;
            let title = state.pane(id)?.title.clone().unwrap_or_default();
            let format = request
                .words
                .first()
                .copied()
                .or_else(|| request.option('F'))
                .unwrap_or_default();
            // Without -p it is a message for the status line, which is not here.
            let printed = request.option('p').is_some();
            return Ok(printed.then(|| expand(format, id, &title)));
        }
        "list-panes" => {
            forget_closed(client, state).await?;
            let format = request.option('F').unwrap_or("#{pane_id}");
            let lines: Vec<String> = state
                .panes
                .iter()
                .map(|(id, pane)| expand(format, *id, pane.title.as_deref().unwrap_or_default()))
                .collect();
            return Ok(Some(lines.join("\n")));
        }
        "split-window" => {
            state.pane(request.target()?)?;
            let id = state.next;
            state.next += 1;
            state.panes.insert(id, Pane::default());
            // Without a command, or with one that only waits, the pane opens
            // once there is something to run in it.
            if !matches!(request.words.as_slice(), [] | ["cat"]) {
                open(client, team, state, id, &request.words.join(" ")).await?;
            }
            let format = request.option('F').unwrap_or("#{pane_id}");
            return Ok(request
                .option('P')
                .is_some()
                .then(|| expand(format, id, "")));
        }
        "respawn-pane" => {
            let id = request.target()?;
            if let Some(surface) = state.pane(id)?.surface.take() {
                if id == LEAD {
                    state.pane(id)?.surface = Some(surface);
                    bail!("the lead's pane cannot be restarted");
                }
                closing.push((id, surface));
            }
            open(client, team, state, id, &request.words.join(" ")).await?;
        }
        "send-keys" => send_keys(client, team, state, request).await?,
        "select-pane" => {
            let id = request.target()?;
            if let Some(title) = request.option('T') {
                let pane = state.pane(id)?;
                pane.title = Some(title.to_string());
                if let Some(surface) = pane.surface.clone() {
                    rename(client, &surface, title).await?;
                }
            } else if request.option('P').is_none() {
                if let Some(surface) = state.pane(id)?.surface.clone() {
                    client
                        .call("surface.focus", json!({ "surface_id": surface }))
                        .await?;
                }
            }
        }
        "capture-pane" => {
            let surface = state.pane(request.target()?)?.surface.clone();
            let Some(surface) = surface else {
                return Ok(Some(String::new()));
            };
            let params = json!({ "surface_id": surface });
            let read = client.call("surface.read_text", params).await?;
            let text = get_string(&read, &["text"]).unwrap_or_default();
            return Ok(request.option('p').is_some().then_some(text));
        }
        "kill-pane" => {
            let id = request.target()?;
            if id == LEAD {
                bail!("the lead's pane stays open");
            }
            let pane = state.panes.remove(&id);
            closing.extend(pane.and_then(|pane| Some((id, pane.surface?))));
        }
        // Colours, borders and sizes, which Limux has its own of.
        _ => {}
    }
    Ok(None)
}

/// What tmux prints for a format. Unknown variables are empty, as in tmux.
fn expand(format: &str, id: u32, title: &str) -> String {
    let mut text = String::new();
    let mut rest = format;
    while let Some((before, after)) = rest.split_once("#{") {
        text.push_str(before);
        let Some((name, after)) = after.split_once('}') else {
            text.push_str("#{");
            rest = after;
            break;
        };
        match name {
            "pane_id" => text.push_str(&pane_name(id)),
            "window_id" => text.push_str(WINDOW),
            "pane_title" => text.push_str(title),
            "session_name" => text.push_str("limux"),
            "window_name" => text.push_str("team"),
            "pane_index" => text.push_str(&id.to_string()),
            "window_index" | "pane_dead" | "pane_top" | "pane_left" | "window_bigger" => {
                text.push('0');
            }
            "pane_active" => text.push(if id == LEAD { '1' } else { '0' }),
            "status" | "allow-passthrough" => text.push_str("off"),
            "status-position" => text.push_str("bottom"),
            "focus-events" => text.push('1'),
            _ => {}
        }
        rest = after;
    }
    text.push_str(rest);
    text
}

async fn send_keys(
    client: &mut Client,
    team: &Path,
    state: &mut Team,
    request: &Request<'_>,
) -> Result<()> {
    let id = request.target()?;
    let literal = request.option('l').is_some();
    let surface = state.pane(id)?.surface.clone();
    let Some(surface) = surface else {
        // The first line typed into a new pane is what it is for.
        return match request.words.as_slice() {
            [command, "Enter" | "C-m"] => open(client, team, state, id, command).await,
            [] | ["Enter" | "C-m"] => Ok(()),
            _ => bail!("the pane has not started yet"),
        };
    };
    for word in &request.words {
        let key = (!literal).then(|| key_name(word)).flatten();
        let (method, name, value) = match key.as_deref() {
            Some(key) => ("surface.send_key", "key", key),
            None => ("surface.send_text", "text", *word),
        };
        client
            .call(method, json!({ "surface_id": surface, name: value }))
            .await?;
    }
    Ok(())
}

/// The Limux name of a tmux key, or `None` for plain text.
fn key_name(word: &str) -> Option<String> {
    let name = match word {
        "Enter" | "C-m" => "Enter",
        "Escape" => "Escape",
        "Tab" | "C-i" => "Tab",
        "Space" => "Space",
        "BSpace" => "Backspace",
        "Up" | "Down" | "Left" | "Right" => word,
        _ => {
            let letter = word.strip_prefix("C-")?;
            return (letter.chars().count() == 1).then(|| format!("Ctrl+{letter}"));
        }
    };
    Some(name.to_string())
}

// --------------------------------------------------------------------- panes

/// Open the pane `id` and run `command` in it. It closes when the command ends
/// well, and stays open to show what went wrong otherwise.
async fn open(
    client: &mut Client,
    team: &Path,
    state: &mut Team,
    id: u32,
    command: &str,
) -> Result<()> {
    state.pane(id)?;
    forget_closed(client, state).await?;
    let (beside, side) = state
        .neighbour()
        .map(|(beside, side)| (beside.to_string(), side))
        .ok_or_else(|| anyhow!("the lead's pane is gone"))?;

    // The command holds a key of the team, so keep it out of the shell's
    // history and off the screen.
    let script = team.join(format!("start-{id}.sh"));
    let _ = fs::remove_file(&script);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&script)
        .context("failed to write the teammate's command")?;
    let environment = lead_environment(env::vars_os(), &team.join("bin"));
    file.write_all(start_script(team, id, &environment, command).as_bytes())?;
    drop(file);
    let start = format!("exec sh {}", shell_single_quote(&script.to_string_lossy()));

    let params = json!({
        "surface_id": beside,
        "direction": side,
        "command": start,
        // The user goes on typing to the lead.
        "focus": false,
        "share_evenly": true,
    });
    let surface = match client.call("pane.create", params).await {
        Ok(created) => opened_surface(&created),
        Err(error) if error.to_string().contains("not enough room") => {
            open_behind(client, &beside, &start).await
        }
        Err(error) => Err(error),
    };
    let surface = match surface {
        Ok(surface) => surface,
        Err(error) => {
            let _ = fs::remove_file(&script);
            return Err(error);
        }
    };
    let pane = state.pane(id)?;
    pane.surface = Some(surface.clone());
    if let Some(title) = pane.title.clone() {
        rename(client, &surface, &title).await?;
    }
    Ok(())
}

fn process_file(team: &Path, id: u32) -> PathBuf {
    team.join(format!("process-{id}"))
}

/// The shell script that a teammate's pane runs. It ends as the teammate did,
/// or well after `end_command`, because Limux keeps a pane open to show what
/// went wrong in it.
fn start_script(team: &Path, id: u32, environment: &str, command: &str) -> String {
    let process = shell_single_quote(&process_file(team, id).to_string_lossy());
    format!(
        "rm -f -- \"$0\"\n\
         echo $$ > {process}\n\
         {environment}{command}\n\
         status=$?\n\
         rm -f -- {process}\n\
         [ \"$status\" = 129 ] || exit \"$status\"\n"
    )
}

/// Hang up on the command of a pane, as tmux does, and wait for its end. Limux
/// would wait for it too, but with its window frozen.
async fn end_command(team: &Path, id: u32) {
    let file = process_file(team, id);
    let mut hung_up = false;
    let commands = fs::read_to_string(&file)
        .and_then(|shell| {
            let shell = shell.trim();
            fs::read_to_string(format!("/proc/{shell}/task/{shell}/children"))
        })
        .unwrap_or_default();
    let commands = commands.split_whitespace().filter_map(|id| id.parse().ok());
    for command in commands.filter(|command| *command > 1) {
        // SAFETY: `kill` takes no pointers.
        unsafe { libc::kill(command, libc::SIGHUP) };
        hung_up = true;
    }
    if !hung_up {
        return;
    }
    let deadline = Instant::now() + END_TIMEOUT;
    while file.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn opened_surface(created: &Value) -> Result<String> {
    get_string(created, &["surface_ref", "surface_id"])
        .ok_or_else(|| anyhow!("Limux did not say which pane it opened"))
}

/// Run `start` in a new tab of the pane that shows `beside`, behind its tab.
async fn open_behind(client: &mut Client, beside: &str, start: &str) -> Result<String> {
    let pane = beside.strip_prefix("surface:").unwrap_or(beside);
    let pane = pane.split(':').next().unwrap_or_default();
    let params = json!({ "pane_id": pane, "focus": false });
    let surface = opened_surface(&client.call("surface.create", params).await?)?;
    for (method, name, value) in [
        ("surface.send_text", "text", start),
        ("surface.send_key", "key", "Enter"),
    ] {
        let params = json!({ "surface_id": surface, name: value });
        client.call(method, params).await?;
    }
    Ok(surface)
}

/// Shell lines that give a teammate the environment of its lead, as tmux would.
/// Limux terminals otherwise start with the environment of the app.
fn lead_environment(
    variables: impl Iterator<Item = (OsString, OsString)>,
    our_bin: &Path,
) -> String {
    let mut lines = String::new();
    for (name, value) in variables {
        let (Some(name), Some(mut value)) = (name.to_str(), value.to_str().map(str::to_string))
        else {
            continue;
        };
        let is_name = !name.starts_with(|first: char| first.is_ascii_digit())
            && name
                .chars()
                .all(|letter| letter == '_' || letter.is_ascii_alphanumeric());
        // These describe the terminal and the process, not the user's setup.
        let own = name.starts_with("LIMUX_")
            || name.starts_with("TMUX")
            || matches!(name, "TERM" | "PWD" | "OLDPWD" | "SHLVL" | "_");
        if !is_name || own {
            continue;
        }
        if name == "PATH" {
            let paths = env::split_paths(&value).filter(|path| path != our_bin);
            let Ok(Ok(paths)) = env::join_paths(paths).map(OsString::into_string) else {
                continue;
            };
            value = paths;
        }
        lines.push_str(&format!("export {name}={}\n", shell_single_quote(&value)));
    }
    lines
}

async fn rename(client: &mut Client, surface: &str, title: &str) -> Result<()> {
    let params = json!({ "surface_id": surface, "action": "rename", "title": title });
    client.call("tab.action", params).await.map(|_| ())
}

fn is_gone(result: &Result<Value>) -> bool {
    matches!(result, Err(error) if error.to_string().starts_with("not_found"))
}

async fn close(client: &mut Client, surface: &str) -> Result<()> {
    let params = json!({ "surface_id": surface });
    let closed = client.call("surface.close", params).await;
    if is_gone(&closed) {
        return Ok(());
    }
    closed.map(|_| ())
}

/// Drop teammates whose pane the user closed or whose command ended.
async fn forget_closed(client: &mut Client, state: &mut Team) -> Result<()> {
    let open: Vec<(u32, String)> = state
        .panes
        .iter()
        .filter(|(id, _)| **id != LEAD)
        .filter_map(|(id, pane)| Some((*id, pane.surface.clone()?)))
        .collect();
    for (id, surface) in open {
        let params = json!({ "surface_id": surface });
        if is_gone(&client.call("surface.health", params).await) {
            state.panes.remove(&id);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_string).collect()
    }

    #[test]
    fn only_commands_of_the_team_are_taken_from_tmux() {
        let args = words("-S /team split-window -d -t %0 -h -l 70% -P -F #{pane_id} -- cat");
        let request = Request::parse(&args, "/team").unwrap();
        assert_eq!(request.command, "split-window");
        assert_eq!(request.option('l'), Some("70%"));
        assert_eq!(request.option('h'), Some(""));
        assert_eq!(request.option('v'), None);
        assert_eq!(request.target().unwrap(), 0);
        assert_eq!(request.words, ["cat"]);

        let args = words("send-keys -t %2 -l -- -x y");
        let request = Request::parse(&args, "/team").unwrap();
        assert_eq!(request.words, ["-x", "y"]);
        assert_eq!(request.target().unwrap(), 2);

        for line in [
            "-S /other split-window",
            "-L dev list-panes",
            "new-session -d -s dev",
            "ls",
            "split-window -t",
        ] {
            assert_eq!(Request::parse(&words(line), "/team"), None, "{line}");
        }
    }

    #[test]
    fn formats_are_filled_in() {
        assert_eq!(
            expand("#{session_name}:#{window_id}.#{pane_id}", 2, ""),
            "limux:@0.%2"
        );
        assert_eq!(expand("[#{pane_title}]\t#{unknown}|", 1, "ada"), "[ada]\t|");
        assert_eq!(expand("a#{pane_id", 1, ""), "a#{pane_id");
    }

    #[test]
    fn teammates_share_a_column_beside_the_lead() {
        let mut team = Team::new("lead".to_string());
        team.panes.insert(1, Pane::default());
        assert_eq!(team.neighbour(), Some(("lead", "right")));
        for (id, surface) in [(1, "one"), (2, "two")] {
            let pane = Pane {
                surface: Some(surface.to_string()),
                title: None,
            };
            team.panes.insert(id, pane);
        }
        team.panes.insert(3, Pane::default());
        assert_eq!(team.neighbour(), Some(("two", "down")));
        team.panes.remove(&2);
        assert_eq!(team.neighbour(), Some(("one", "down")));
    }

    #[test]
    fn the_mode_can_be_chosen_by_the_user() {
        assert_eq!(
            claude_arguments(&words("--model sonnet")),
            ["--teammate-mode", "auto", "--model", "sonnet"]
        );
        let chosen = words("--teammate-mode=in-process");
        assert_eq!(claude_arguments(&chosen), chosen);
    }

    #[test]
    fn a_teammate_gets_the_environment_of_the_lead() {
        let variables = [
            ("PATH", "/team/bin:/usr/bin:/bin"),
            ("NOTE", "it's\n$(false)"),
            ("LIMUX_SURFACE_ID", "1:a"),
            ("TMUX", "/team/tmux,1,0"),
            ("PWD", "/tmp"),
            ("BASH_FUNC_x%%", "() { :; }"),
        ]
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let lines = lead_environment(variables.into_iter(), Path::new("/team/bin"));
        let script = format!("{lines}printf '%s|' \"$PATH\" \"$NOTE\" \"$LIMUX_SURFACE_ID$TMUX\"");
        let output = Command::new("/bin/sh")
            .env_clear()
            .args(["-c", &script])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "/usr/bin:/bin|it's\n$(false)||"
        );
        assert!(output.stderr.is_empty(), "{output:?}");
    }

    #[test]
    fn a_teammate_that_is_hung_up_on_ends_well() {
        use std::os::unix::process::CommandExt as _;
        let team = tempfile::tempdir().unwrap();
        let run = |name: &str, command: &str| {
            let script = team.path().join(name);
            fs::write(&script, start_script(team.path(), 1, "", command)).unwrap();
            let shell = Command::new("/bin/sh")
                .arg(&script)
                .process_group(0)
                .spawn();
            (script, shell.unwrap())
        };
        let (script, mut failed) = run("fails", "exit_status() { return 3; }; exit_status");
        assert_eq!(failed.wait().unwrap().code(), Some(3));
        assert!(!script.exists());

        let (_, mut shell) = run("sleeps", "sleep 60");
        let started = Instant::now();
        while !process_file(team.path(), 1).exists() {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(end_command(team.path(), 1));
        assert_eq!(shell.wait().unwrap().code(), Some(0));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn keys_and_text_are_told_apart() {
        assert_eq!(key_name("Enter").as_deref(), Some("Enter"));
        assert_eq!(key_name("C-c").as_deref(), Some("Ctrl+c"));
        assert_eq!(key_name("echo hi"), None);
        assert_eq!(key_name("C-"), None);
    }
}

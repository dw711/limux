//! Follows one worker from dispatch to close, with a stand-in for Limux on the
//! socket and one for Claude Code on PATH.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Says what it was started with, then runs until its input ends.
const AGENT: &str = r#"#!/bin/sh
[ "$1" = --version ] && echo "2.1.358 (Claude Code)" && exit
printf '%s\n' "$PWD" "$LIMUX_WORKER" "$@" > "$HOME/started.tmp"
mv "$HOME/started.tmp" "$HOME/started"
read -r line
"#;

struct Fixture {
    dir: tempfile::TempDir,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let agent = bin.join("claude");
        std::fs::write(&agent, AGENT).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = UnixListener::bind(dir.path().join("cli.sock")).unwrap();
        let log = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                for line in BufReader::new(stream.try_clone().unwrap()).lines() {
                    let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
                    let result = match request["method"].as_str().unwrap() {
                        "workspace.current" => json!({"workspace_id": "ws-home"}),
                        "workspace.create" => json!({"workspace_id": "ws-worker"}),
                        "workspace.list" => json!({"workspaces": [
                            {"workspace_id": "ws-home"}, {"workspace_id": "ws-worker"},
                        ]}),
                        _ => json!({}),
                    };
                    let reply = json!({"id": request["id"], "ok": true, "result": result});
                    log.lock().unwrap().push(request);
                    if writeln!(stream, "{reply}").is_err() {
                        break;
                    }
                }
            }
        });
        Self { dir, requests }
    }

    fn home(&self) -> &Path {
        self.dir.path()
    }

    fn folder(&self) -> PathBuf {
        let folder = std::fs::canonicalize(self.home()).unwrap().join("api");
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_limux-cli"));
        command
            .env_clear()
            .env("HOME", self.home())
            .env("XDG_RUNTIME_DIR", self.home())
            .env("LIMUX_SOCKET", self.home().join("cli.sock"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.home().join("bin").display()),
            )
            .stdin(Stdio::null());
        command
    }

    fn worker_cli(&self) -> Command {
        let mut command = self.cli();
        command
            .env("LIMUX_WORKSPACE_ID", "ws-worker")
            .env("LIMUX_SURFACE_ID", "7:tab-worker");
        command
    }

    fn coordinator(&self, args: &[&str]) -> Output {
        self.cli()
            .args(["--json", "coordinator"])
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.coordinator(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn error(&self, args: &[&str]) -> String {
        let output = self.coordinator(args);
        assert!(!output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    /// Runs what the worker's terminal would, and returns the agent and the
    /// lines it wrote.
    fn launch(&self, worker: &str) -> (Child, Vec<String>) {
        let child = self
            .worker_cli()
            .args(["coordinator", "launch", worker])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let started = self.home().join("started");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !started.exists() {
            assert!(Instant::now() < deadline, "the agent did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        let lines = std::fs::read_to_string(&started).unwrap();
        (child, lines.lines().map(str::to_string).collect())
    }

    fn hook(&self, event: &str, payload: Value) {
        let mut child = self
            .worker_cli()
            .env("LIMUX_WORKER", "api")
            .args(["--json", "hooks", "claude", event])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let input = payload.to_string();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }

    /// The params of every request of `method` so far.
    fn requests(&self, method: &str) -> Vec<Value> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| request["method"] == method)
            .map(|request| request["params"].clone())
            .collect()
    }
}

#[test]
fn a_worker_is_followed_from_dispatch_to_close() {
    let fixture = Fixture::new();
    let folder = fixture.folder();
    let path = folder.to_str().unwrap();

    let sent = fixture.json(&["dispatch", path, "--agent-arg", "--verbose", "fix it's -h"]);
    assert_eq!(sent["name"], "api");
    assert_eq!(sent["state"], "starting");
    let created = &fixture.requests("workspace.create")[0];
    assert_eq!(created["cwd"], path);
    let command = created["command"].as_str().unwrap();
    assert!(command.ends_with(" coordinator launch 'api'"), "{command}");
    // The user stays where they were.
    assert_eq!(
        fixture.requests("workspace.select"),
        [json!({"workspace_id": "ws-home"})]
    );
    assert!(fixture
        .error(&["dispatch", path, "more"])
        .contains("--worktree"));

    let (mut agent, started) = fixture.launch("api");
    assert_eq!(started[..3], [path, "api", "--verbose"]);
    let settings = started[3].strip_prefix("--settings=").unwrap();
    let settings: Value = serde_json::from_str(settings).unwrap();
    assert!(settings["hooks"]["StopFailure"].is_array(), "{settings}");
    assert!(
        started[4].starts_with("--allowedTools=Bash("),
        "{started:?}"
    );
    assert_eq!(started[5], "--");
    assert_eq!(started.last().unwrap(), "fix it's -h");
    let waited = fixture.json(&["wait", "--timeout", "0"]);
    assert_eq!(waited["running"], json!(["api"]));
    assert_eq!(waited["timed_out"], true);

    let session = json!({"session_id": "s1"});
    fixture.hook("prompt-submit", session.clone());
    fixture.hook(
        "notification",
        json!({"session_id": "s1", "notification_type": "permission_prompt"}),
    );
    let waited = fixture.json(&["wait", "--timeout", "5"]);
    assert_eq!(waited["stopped"][0]["state"], "needs_input");
    // A message would answer the question.
    assert!(fixture
        .error(&["message", "api", "go on"])
        .contains("--force"));
    assert!(fixture.requests("surface.send_text").is_empty());
    // The worker goes on once the user answers, so it is neither finished nor
    // safe to close, and the question is not returned again.
    for args in [
        &["wait", "--timeout", "0"][..],
        &["wait", "api", "--timeout", "0"],
    ] {
        let waited = fixture.json(args);
        assert_eq!(waited["stopped"], json!([]), "{args:?}");
        assert_eq!(waited["running"], json!(["api"]), "{args:?}");
        assert_eq!(waited["needs_input"], json!(["api"]), "{args:?}");
        assert_eq!(waited["timed_out"], true, "{args:?}");
    }
    assert!(fixture.error(&["close", "api"]).contains("not finished"));
    let tool = json!({"session_id": "s1", "tool_name": "Bash", "tool_input": {"command": "ls"}});
    fixture.hook("permission-request", tool.clone());
    fixture.hook("post-tool-use", tool);
    assert_eq!(fixture.json(&["list"])["workers"][0]["state"], "working");
    let report = fixture
        .worker_cli()
        .env("LIMUX_WORKER", "api")
        .args(["coordinator", "report", "--status", "done", "fixed -h"])
        .output()
        .unwrap();
    assert!(report.status.success(), "{report:?}");
    let notified = fixture.requests("notification.create").len();
    fixture.hook("stop", session);
    assert_eq!(
        fixture.requests("notification.create").len(),
        notified,
        "a report already told the user"
    );
    // An error after the report does not take it back.
    fixture.hook(
        "stop-failure",
        json!({"session_id": "s1", "error": "rate_limit"}),
    );
    let waited = fixture.json(&["wait", "--timeout", "5"]);
    assert_eq!(waited["stopped"][0]["state"], "done");
    assert_eq!(waited["stopped"][0]["summary"], "fixed -h");
    // Each stop is returned once.
    let waited = fixture.json(&["wait", "--timeout", "5"]);
    assert_eq!(waited["stopped"], json!([]));
    assert_eq!(waited["timed_out"], false);

    fixture.json(&["message", "api", "now", "the", "docs"]);
    let sent = &fixture.requests("surface.send_text")[0];
    assert_eq!(sent["surface_id"], "tab-worker");
    assert_eq!(sent["text"], "Message from the coordinator: now the docs");
    assert_eq!(fixture.requests("surface.send_key")[0]["key"], "Enter");
    assert!(fixture.error(&["close", "api"]).contains("not finished"));

    drop(agent.stdin.take());
    agent.wait().unwrap();
    let list = fixture.json(&["list"]);
    assert_eq!(list["workers"][0]["state"], "exited");
    fixture.json(&["close", "api"]);
    assert_eq!(
        fixture.requests("workspace.close"),
        [json!({"workspace_id": "ws-worker"})]
    );
    assert_eq!(fixture.json(&["list"])["workers"], json!([]));
}

#[test]
fn a_dispatch_that_cannot_work_leaves_nothing_behind() {
    let fixture = Fixture::new();
    let folder = fixture.folder();
    let path = folder.to_str().unwrap();
    for (args, problem) in [
        (&["dispatch", path][..], "requires a task"),
        (&["dispatch", "--shared", path, "x"], "folder first"),
        (&["dispatch", "/no/such/folder", "x"], "could not find"),
        (&["dispatch", path, "--agent", "hal", "x"], "unknown agent"),
        (&["dispatch", path, "--agent", "gemini", "x"], "PATH"),
        (&["dispatch", path, "--name", "a b", "x"], "worker name"),
        (
            &["dispatch", path, "--worktree", "b", "x"],
            "git repository",
        ),
        (&["dispatch", path, "--sahred", "x"], "unknown option"),
    ] {
        let error = fixture.error(args);
        assert!(error.contains(problem), "{args:?}: {error}");
    }
    assert_eq!(fixture.json(&["list"])["workers"], json!([]));
    assert!(fixture.requests("workspace.create").is_empty());

    let preview = fixture.json(&["dispatch", path, "--dry-run", "x"]);
    assert_eq!(preview["dry_run"], true);
    assert!(fixture.requests("workspace.create").is_empty());
    assert_eq!(fixture.json(&["list"])["workers"], json!([]));
}

// The app's own button starts the coordinator in the terminal it just opened.
#[test]
fn a_coordinator_can_start_in_this_terminal() {
    let fixture = Fixture::new();
    let folder = fixture.folder();
    let output = fixture
        .cli()
        .args(["coordinator", "start", "--here", "--cwd"])
        .arg(&folder)
        .arg("Fix the docs")
        .output()
        .unwrap();
    // The agent took the place of the command, and its input is empty.
    assert!(output.stderr.is_empty(), "{output:?}");
    let started = std::fs::read_to_string(fixture.home().join("started")).unwrap();
    assert!(started.starts_with(&format!("{}\n\n", folder.display())));
    assert!(started.contains("Fix the docs"), "{started}");
    assert!(started.contains("coordinator dispatch"), "{started}");
    assert!(fixture.requests("workspace.create").is_empty());
}

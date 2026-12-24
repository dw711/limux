//! Runs a team through `limux claude-teams`, with a stand-in for Limux on the
//! socket and one for Claude Code on PATH that sends the tmux commands which
//! Claude Code 2.1.358 sends.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

const CLAUDE: &str = r##"#!/bin/sh
set -e
[ -z "$NESTED" ] || exec tmux -L nested new-session -d
printf '%s\n' "$@" > "$HOME/arguments"
[ "$CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS" = 1 ]
t="tmux -S ${TMUX%%,*}"
[ "$(tmux -V)" = "tmux 3.4" ]
[ "$($t display-message -t "$TMUX_PANE" -p '#{window_id}')" = @0 ]
one=$($t split-window -d -t %0 -h -l 70% -P -F '#{pane_id}' -- cat)
two=$($t split-window -d -t "$one" -v -P -F '#{pane_id}' -- cat)
$t set-option -p -t "$one" remain-on-exit failed
$t select-pane -t "$one" -T ada
$t select-layout -t @0 main-vertical
$t respawn-pane -k -t "$one" -- "echo first"
$t respawn-pane -k -t "$two" -- "echo second"
[ "$($t list-panes -t @0 -F '#{pane_id}' | tr '\n' ' ')" = "%0 %1 %2 " ]
$t kill-pane -t "$two"
! $t kill-pane -t %0
tmux -L mine new-session -d
tmux send-keys -t dev:0 'npm start' Enter
NESTED=1 timeout 10 "$CLI" claude-teams
"##;

const REAL_TMUX: &str = "#!/bin/sh\n[ -z \"$TMUX\" ] && echo \"$@\" >> \"$HOME/real-tmux\"\n";

fn run(home: &std::path::Path, surface: Option<&str>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_limux-cli"));
    command
        .env_clear()
        .env("HOME", home)
        .env("CLI", env!("CARGO_BIN_EXE_limux-cli"))
        .env("XDG_RUNTIME_DIR", home)
        .env("LIMUX_SOCKET", home.join("cli.sock"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", home.join("bin").display()),
        )
        .arg("claude-teams")
        .args(args);
    if let Some(surface) = surface {
        command.env("LIMUX_SURFACE_ID", surface);
    }
    command.output().unwrap()
}

#[test]
fn a_team_opens_in_panes_beside_its_lead() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::create_dir(home.join("bin")).unwrap();
    for (name, script) in [("claude", CLAUDE), ("tmux", REAL_TMUX)] {
        let path = home.join("bin").join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // The second teammate finds no room for a pane.
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = UnixListener::bind(home.join("cli.sock")).unwrap();
    let log = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            for line in BufReader::new(stream.try_clone().unwrap()).lines() {
                let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
                let id = &request["id"];
                let beside_lead = request["params"]["surface_id"] == "1:lead";
                let reply = match request["method"].as_str().unwrap() {
                    "pane.create" if beside_lead => {
                        json!({"id": id, "ok": true, "result": {"surface_ref": "surface:2:one"}})
                    }
                    "pane.create" => json!({"id": id, "ok": false, "error": {
                        "code": -32602, "message": "not enough room to split pane",
                    }}),
                    "surface.create" => {
                        json!({"id": id, "ok": true, "result": {"surface_ref": "surface:2:two"}})
                    }
                    // Where the tab is now, not where it opened.
                    "surface.health" => {
                        json!({"id": id, "ok": true, "result": {"surfaces": [{"pane_id": "9"}]}})
                    }
                    _ => json!({"id": id, "ok": true, "result": {}}),
                };
                log.lock().unwrap().push(request);
                if writeln!(stream, "{reply}").is_err() {
                    break;
                }
            }
        }
    });

    let outside = run(home, None, &[]);
    assert!(!outside.status.success());
    assert_eq!(
        String::from_utf8_lossy(&outside.stderr),
        "claude-teams has to run in a Limux terminal\n"
    );

    let output = run(home, Some("1:lead"), &["--model", "opus"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(home.join("arguments")).unwrap(),
        "--teammate-mode\nauto\n--model\nopus\n"
    );
    assert_eq!(
        std::fs::read_to_string(home.join("real-tmux")).unwrap(),
        "-L mine new-session -d\nsend-keys -t dev:0 npm start Enter\n-L nested new-session -d\n"
    );

    let requests = requests.lock().unwrap();
    let sent = |method: &str| -> Vec<&Value> {
        let calls = requests
            .iter()
            .filter(|request| request["method"] == method);
        calls.map(|request| &request["params"]).collect()
    };
    let panes = sent("pane.create");
    assert_eq!(panes.len(), 2, "{requests:#?}");
    for (pane, beside, side) in [
        (panes[0], "1:lead", "right"),
        (panes[1], "surface:2:one", "down"),
    ] {
        assert_eq!(pane["surface_id"], beside);
        assert_eq!(pane["direction"], side);
        assert_eq!(pane["focus"], false);
        assert_eq!(pane["share_evenly"], true);
        let command = pane["command"].as_str().unwrap();
        assert!(command.starts_with("exec sh "), "{command}");
        assert!(!command.contains("echo"), "{command}");
    }
    assert_eq!(sent("tab.action")[0]["title"], "ada");
    let tab = sent("surface.create")[0];
    assert_eq!(
        (&tab["pane_id"], &tab["focus"]),
        (&json!("9"), &json!(false))
    );
    assert_eq!(sent("surface.send_text")[0]["text"], panes[1]["command"]);
    assert_eq!(
        sent("surface.close"),
        [&json!({"surface_id": "surface:2:two"})]
    );
}

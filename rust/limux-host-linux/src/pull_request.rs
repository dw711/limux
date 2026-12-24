//! The GitHub pull request of a branch, looked up with the user's own `gh`.

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use gtk4::glib;
use serde::Deserialize;

use crate::workspace_probe::{self, Checkout};

/// How long an answer is shown before `gh` is asked again.
const REFRESH_AFTER: Duration = Duration::from_secs(180);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Lookups that can run at the same time, so that one that hangs does not hold
/// up the other workspaces.
const MAX_LOOKUPS: usize = 3;
/// Time for the last output to arrive once the command has ended.
const READ_LIMIT: Duration = Duration::from_secs(1);
const MAX_ANSWER_LEN: u64 = 1024 * 1024;
/// Branches not seen for this long are forgotten.
const FORGET_AFTER: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullRequestState {
    Draft,
    Open,
    Merged,
    Closed,
}

impl PullRequestState {
    pub const ALL: [Self; 4] = [Self::Draft, Self::Open, Self::Merged, Self::Closed];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Open => "open",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: PullRequestState,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    Found(PullRequest),
    /// The branch has no pull request.
    Absent,
    /// No answer, for example without a network or a GitHub login.
    Failed,
    /// `gh` is not installed.
    Unavailable,
}

/// Ask `gh` for the pull request of a branch. This blocks, so call it off the
/// GTK thread.
pub fn look_up(checkout: &Checkout) -> Lookup {
    let mut command = Command::new("gh");
    command
        .args(["pr", "view", "--json", "number,title,url,state,isDraft"])
        .current_dir(&checkout.root)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("NO_COLOR", "1");
    // An AppImage must not lend its own libraries to `gh` and `git`.
    for (name, value) in crate::original_child_environment() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    let lookup = match run(command, LOOKUP_TIMEOUT) {
        Ok(Some((success, stdout, stderr))) => read_answer(success, &stdout, &stderr),
        Ok(None) => Lookup::Failed,
        // The directory can also be gone, which says nothing about `gh`.
        Err(_) if glib::find_program_in_path("gh").is_none() => Lookup::Unavailable,
        Err(_) => Lookup::Failed,
    };
    // `gh` looks at the branch itself, which can have changed meanwhile.
    if workspace_probe::git_checkout(&checkout.root).as_ref() == Some(checkout) {
        lookup
    } else {
        Lookup::Failed
    }
}

/// Run a command to its end and return whether it succeeded and what it wrote.
/// `None` means that it took too long. What it started is
/// stopped too, unless that moved to a session of its own.
fn run(mut command: Command, limit: Duration) -> std::io::Result<Option<(bool, String, String)>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let group = child.id() as libc::pid_t;
    // Read while it runs, so that a long answer cannot block it.
    let stdout = read_in_background(child.stdout.take());
    let stderr = read_in_background(child.stderr.take());

    let deadline = Instant::now() + limit;
    let finished = loop {
        // Look without reaping: the group keeps its number until then.
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: `info` is valid for writes, and the child is ours.
        let looked = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        // SAFETY: zeroed or filled in by `waitid`, and valid either way.
        if looked == 0 && unsafe { info.assume_init().si_pid() } != 0 {
            break true;
        }
        if looked != 0 || Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(POLL_INTERVAL);
    };
    // SAFETY: signals only the group that this child was started in.
    unsafe { libc::kill(-group, libc::SIGKILL) };
    let status = child.wait()?;
    if !finished {
        return Ok(None);
    }
    // A program that left the group can still hold the pipes open.
    let (Ok(stdout), Ok(stderr)) = (
        stdout.recv_timeout(READ_LIMIT),
        stderr.recv_timeout(READ_LIMIT),
    ) else {
        return Ok(None);
    };
    Ok(Some((status.success(), stdout, stderr)))
}

fn read_in_background(pipe: Option<impl Read + Send + 'static>) -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe {
            // What could be read so far is enough.
            let _ = pipe.take(MAX_ANSWER_LEN).read_to_end(&mut bytes);
        }
        let _ = sender.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    receiver
}

fn read_answer(success: bool, stdout: &str, stderr: &str) -> Lookup {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Answer {
        number: u64,
        title: String,
        url: String,
        state: String,
        is_draft: bool,
    }

    if !success {
        return if stderr.contains("no pull requests found") {
            Lookup::Absent
        } else {
            Lookup::Failed
        };
    }
    let Ok(answer) = serde_json::from_str::<Answer>(stdout) else {
        return Lookup::Failed;
    };
    let state = match answer.state.as_str() {
        "MERGED" => PullRequestState::Merged,
        "CLOSED" => PullRequestState::Closed,
        _ if answer.is_draft => PullRequestState::Draft,
        _ => PullRequestState::Open,
    };
    Lookup::Found(PullRequest {
        number: answer.number,
        title: answer.title,
        url: answer.url,
        state,
    })
}

struct Known {
    pull_request: Option<PullRequest>,
    asked_at: Option<Instant>,
    wanted_at: Instant,
}

/// What is known about the branches in use.
#[derive(Default)]
pub struct PullRequests {
    known: HashMap<Checkout, Known>,
    lookups_running: usize,
    unavailable: bool,
}

impl PullRequests {
    /// The pull request known for a branch, and whether to look it up now. The
    /// caller then has to report the result to `finish`.
    pub fn get(&mut self, checkout: &Checkout, now: Instant) -> (Option<PullRequest>, bool) {
        self.known
            .retain(|_, known| now.duration_since(known.wanted_at) < FORGET_AFTER);
        let known = self.known.entry(checkout.clone()).or_insert(Known {
            pull_request: None,
            asked_at: None,
            wanted_at: now,
        });
        known.wanted_at = now;
        let outdated = known
            .asked_at
            .is_none_or(|asked_at| now.duration_since(asked_at) >= REFRESH_AFTER);
        let look_up = outdated && self.lookups_running < MAX_LOOKUPS && !self.unavailable;
        if look_up {
            self.lookups_running += 1;
            known.asked_at = Some(now);
        }
        (known.pull_request.clone(), look_up)
    }

    pub fn finish(&mut self, checkout: &Checkout, lookup: Lookup) {
        self.lookups_running -= 1;
        let Some(known) = self.known.get_mut(checkout) else {
            return;
        };
        match lookup {
            Lookup::Found(pull_request) => known.pull_request = Some(pull_request),
            Lookup::Absent => known.pull_request = None,
            Lookup::Failed => {}
            Lookup::Unavailable => self.unavailable = true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(number: u64) -> Lookup {
        Lookup::Found(PullRequest {
            number,
            title: "Add it".to_string(),
            url: format!("https://github.com/a/b/pull/{number}"),
            state: PullRequestState::Open,
        })
    }

    #[test]
    fn answers_from_gh_are_understood() {
        let answer = |state: &str, draft: bool| {
            let stdout = format!(
                r#"{{"isDraft":{draft},"number":7,"state":"{state}","title":"Add it","url":"https://github.com/a/b/pull/7"}}"#
            );
            match read_answer(true, &stdout, "") {
                Lookup::Found(pull_request) => pull_request.state,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(answer("OPEN", false), PullRequestState::Open);
        assert_eq!(answer("OPEN", true), PullRequestState::Draft);
        assert_eq!(answer("MERGED", false), PullRequestState::Merged);
        assert_eq!(answer("CLOSED", true), PullRequestState::Closed);
        assert_eq!(
            read_answer(false, "", "no pull requests found for branch \"x\"\n"),
            Lookup::Absent
        );
        assert_eq!(
            read_answer(false, "", "error connecting to api.github.com\n"),
            Lookup::Failed
        );
        assert_eq!(read_answer(true, "not json", ""), Lookup::Failed);
    }

    #[test]
    fn a_command_that_hangs_is_stopped_with_what_it_started() {
        let shell = |script: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            command
        };
        let done = run(shell("echo out; echo err >&2; exit 3"), LOOKUP_TIMEOUT).unwrap();
        let expected = (false, "out\n".to_string(), "err\n".to_string());
        assert_eq!(done, Some(expected));

        // Both keep the pipe open, one of them beyond the command's own end.
        let started = Instant::now();
        let left = run(shell("sleep 30 & echo out"), LOOKUP_TIMEOUT).unwrap();
        assert_eq!(left.map(|(success, ..)| success), Some(true));
        let hung = run(shell("sleep 30 & sleep 30"), Duration::from_millis(200)).unwrap();
        assert_eq!(hung, None);
        let escaped = run(shell("setsid sleep 15 & sleep 0.2"), LOOKUP_TIMEOUT).unwrap();
        assert_eq!(escaped, None);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(run(Command::new("/nonexistent"), LOOKUP_TIMEOUT).is_err());
    }

    #[test]
    fn a_branch_is_looked_up_once_until_its_answer_is_old() {
        let mut all = PullRequests::default();
        let start = Instant::now();
        let checkout = |branch: &str| Checkout {
            root: "/a".into(),
            branch: branch.to_string(),
        };
        let (one, two) = (checkout("one"), checkout("two"));

        assert_eq!(all.get(&one, start), (None, true));
        assert_eq!(all.get(&one, start), (None, false), "already asked");
        for other in ["three", "four"] {
            assert!(all.get(&checkout(other), start).1);
        }
        assert_eq!(all.get(&two, start), (None, false), "enough at a time");
        all.finish(&one, found(7));
        assert_eq!(all.get(&two, start), (None, true));
        all.finish(&two, Lookup::Absent);
        let (shown, look_up) = all.get(&one, start + Duration::from_secs(5));
        assert_eq!((shown.unwrap().number, look_up), (7, false));

        // An answer stays while `gh` cannot give a new one.
        let (_, look_up) = all.get(&one, start + REFRESH_AFTER);
        assert!(look_up);
        all.finish(&one, Lookup::Failed);
        assert!(all.get(&one, start + REFRESH_AFTER).0.is_some());

        let later = start + REFRESH_AFTER * 2;
        assert!(all.get(&one, later).1);
        all.finish(&one, Lookup::Unavailable);
        assert!(!all.get(&two, later).1, "gh is not installed");
    }
}

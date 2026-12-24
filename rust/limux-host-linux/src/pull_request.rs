//! The GitHub pull request of a branch, looked up with the user's own `gh`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk4 as gtk;
use serde::Deserialize;

/// How long an answer is shown before `gh` is asked again.
const REFRESH_AFTER: Duration = Duration::from_secs(180);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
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

/// Ask `gh` for the pull request of the branch checked out in `directory`.
pub async fn look_up(directory: &Path) -> Lookup {
    let launcher = gio::SubprocessLauncher::new(
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
    );
    launcher.set_cwd(directory);
    launcher.setenv("GH_PROMPT_DISABLED", "1", true);
    launcher.setenv("GH_NO_UPDATE_NOTIFIER", "1", true);
    launcher.setenv("NO_COLOR", "1", true);
    let command = [
        "gh",
        "pr",
        "view",
        "--json",
        "number,title,url,state,isDraft",
    ];
    let process = match launcher.spawn(&command.map(OsStr::new)) {
        Ok(process) => process,
        // The directory can also be gone, which says nothing about `gh`.
        Err(_) if glib::find_program_in_path("gh").is_none() => return Lookup::Unavailable,
        Err(_) => return Lookup::Failed,
    };
    let output =
        glib::future_with_timeout(LOOKUP_TIMEOUT, process.communicate_utf8_future(None)).await;
    let Ok(Ok((stdout, stderr))) = output else {
        process.force_exit();
        return Lookup::Failed;
    };
    read_answer(
        process.is_successful(),
        stdout.as_deref().unwrap_or_default(),
        stderr.as_deref().unwrap_or_default(),
    )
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

type Branch = (PathBuf, String);

struct Known {
    pull_request: Option<PullRequest>,
    asked_at: Option<Instant>,
    wanted_at: Instant,
}

/// What is known about the branches in use. One lookup runs at a time.
#[derive(Default)]
pub struct PullRequests {
    known: HashMap<Branch, Known>,
    lookup_running: bool,
    unavailable: bool,
}

impl PullRequests {
    /// The pull request known for a branch, and whether to look it up now. The
    /// caller then has to report the result to `finish`.
    pub fn get(&mut self, branch: &Branch, now: Instant) -> (Option<PullRequest>, bool) {
        self.known
            .retain(|_, known| now.duration_since(known.wanted_at) < FORGET_AFTER);
        let known = self.known.entry(branch.clone()).or_insert(Known {
            pull_request: None,
            asked_at: None,
            wanted_at: now,
        });
        known.wanted_at = now;
        let outdated = known
            .asked_at
            .is_none_or(|asked_at| now.duration_since(asked_at) >= REFRESH_AFTER);
        let look_up = outdated && !self.lookup_running && !self.unavailable;
        if look_up {
            self.lookup_running = true;
            known.asked_at = Some(now);
        }
        (known.pull_request.clone(), look_up)
    }

    pub fn finish(&mut self, branch: &Branch, lookup: Lookup) {
        self.lookup_running = false;
        let Some(known) = self.known.get_mut(branch) else {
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
    fn a_branch_is_looked_up_once_until_its_answer_is_old() {
        let mut all = PullRequests::default();
        let start = Instant::now();
        let one = (PathBuf::from("/a"), "one".to_string());
        let two = (PathBuf::from("/a"), "two".to_string());

        assert_eq!(all.get(&one, start), (None, true));
        assert_eq!(all.get(&two, start), (None, false), "one at a time");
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

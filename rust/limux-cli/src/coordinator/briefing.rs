//! What Limux tells the agents about their part.

use super::store::{Worker, WorktreeRecord};

/// The first prompt of a worker.
pub(crate) fn worker(worker: &Worker, limux: &str) -> String {
    let place = match &worker.worktree {
        Some(WorktreeRecord { repo, branch, .. }) => format!(
            "You work in {cwd}, a git worktree of {repo} on the branch {branch}. \
             Commit your work to that branch, and leave the other checkouts alone.",
            cwd = worker.cwd.display(),
            repo = repo.display(),
        ),
        None => format!(
            "You work in {cwd}. Other agents may be working in other folders, so \
             only change files outside it if the task says so.",
            cwd = worker.cwd.display(),
        ),
    };
    format!(
        "You are the worker \"{name}\", sent out by a coordinator in Limux. {place}\n\
         \n\
         The coordinator does not read your terminal, only your reports. Each time you \
         stop working, run one of these commands first:\n\
         \n\
         {limux} coordinator report --status done \"<what you did, how you checked it, what is left>\"\n\
         {limux} coordinator report --status blocked \"<what you need to go on>\"\n\
         \n\
         Your task:\n\
         \n\
         {task}",
        name = worker.name,
        task = worker.task,
    )
}

/// How to be the coordinator, for `limux coordinator guide` and `start`.
pub(crate) fn coordinator(limux: &str) -> String {
    format!(
        "You are the coordinator. You split work between coding agents that run in Limux, \
         each in its own folder and its own workspace. The user sees them in the sidebar.\n\
         \n\
         Send an agent to a folder with a task:\n\
         \n\
         {limux} coordinator dispatch <folder> [--agent claude|codex|opencode|gemini|agy] \
         [--worktree <branch>] [--name <name>] [--agent-arg <arg>]... \"<task>\"\n\
         \n\
         Then follow the workers:\n\
         \n\
         {limux} coordinator wait --timeout 100    # returns when a worker finishes or needs something\n\
         {limux} coordinator list                  # every worker, its state and its last report\n\
         {limux} coordinator read <worker>         # the worker's terminal\n\
         {limux} coordinator message <worker> \"<text>\"\n\
         {limux} coordinator close <worker>        # closes the workspace and keeps the files\n\
         \n\
         Rules:\n\
         - A worker knows only its task. Write down the goal, the files that matter, how to \
         check the result, and what to leave alone. For a long task, use --task-file <path>, \
         or --task-file - to read it from standard input.\n\
         - Give each worker its own folder. For two workers in one repository, give each its \
         own --worktree <branch>. A worktree starts from the last commit, without uncommitted changes.\n\
         - Dispatch everything that can run at the same time, then call wait again and again \
         until no worker is running. A wait that times out is normal.\n\
         - \"needs input\" means that the agent asks something in its terminal, often a \
         permission or whether to trust the folder. Read the terminal, tell the user which \
         worker is waiting and for what, and leave the answer to the user. Then call wait again: \
         the worker goes on after the answer.\n\
         - Only Claude Code tells Limux when it asks something in the middle of its work. When \
         another agent works for long, read its terminal.\n\
         - \"idle\" means that the agent stopped without a report. Read its terminal, then \
         message it.\n\
         - A report is a claim. Check the changes yourself before you tell the user that the \
         work is done.\n\
         - Close a worker only when its result is safe. Ask the user before you merge \
         branches, push, or delete anything."
    )
}

/// The first prompt of an agent started as the coordinator.
pub(crate) fn coordinator_prompt(limux: &str, task: Option<&str>) -> String {
    let task = task.map_or_else(
        || "Ask the user what they want done, and in which folders.".to_string(),
        |task| format!("The user's request:\n\n{task}"),
    );
    format!("{}\n\n{task}", coordinator(limux))
}

#[cfg(test)]
mod tests {
    use super::super::store::{tests::worker as record, WorkerState};
    use super::*;

    #[test]
    fn a_worker_learns_its_folder_its_task_and_how_to_report() {
        let mut api = record("api", WorkerState::Starting);
        let text = worker(&api, "limux");
        assert!(text.contains("You work in /src/api."), "{text}");
        assert!(text.contains("limux coordinator report --status done"));
        assert!(text.ends_with("Your task:\n\nfix the tests"), "{text}");
        assert!(!text.contains("worktree"));

        api.worktree = Some(WorktreeRecord {
            repo: "/src/shop".into(),
            path: "/src/api".into(),
            branch: "fix/login".to_string(),
        });
        let text = worker(&api, "limux");
        assert!(text.contains("worktree of /src/shop on the branch fix/login"));
    }

    #[test]
    fn the_coordinator_prompt_ends_with_the_request() {
        assert!(coordinator_prompt("limux", Some("ship it")).ends_with("request:\n\nship it"));
        assert!(coordinator_prompt("limux", None).contains("Ask the user what they want"));
    }
}

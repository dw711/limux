//! Read-only lookups behind the sidebar status line: the git branch of a
//! workspace directory, and the TCP ports its terminals listen on.
//!
//! Everything here reads files and may block, so call it off the GTK thread.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

/// Set by Limux in every terminal and inherited by what runs in it. The tab is
/// used rather than `LIMUX_WORKSPACE_ID`, which goes stale when a tab moves.
const TAB_ENV_PREFIX: &[u8] = b"LIMUX_TAB_ID=";
const TCP_LISTEN: &str = "0A";
const SHORT_COMMIT_LEN: usize = 7;

/// What to look up for one workspace.
#[derive(Debug, Clone)]
pub struct ProbeRequest {
    pub workspace_id: String,
    /// Local directory to resolve a branch from; `None` skips the branch.
    pub directory: Option<PathBuf>,
    pub tab_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceStatus {
    pub branch: Option<String>,
    pub ports: BTreeSet<u16>,
}

/// Look up every workspace, keyed by workspace id.
pub fn probe(requests: Vec<ProbeRequest>) -> HashMap<String, WorkspaceStatus> {
    let mut ports = listening_ports_by_tab(Path::new("/proc"));
    requests
        .into_iter()
        .map(|request| {
            let status = WorkspaceStatus {
                branch: request.directory.as_deref().and_then(git_branch),
                ports: request
                    .tab_ids
                    .iter()
                    .filter_map(|tab_id| ports.remove(tab_id))
                    .flatten()
                    .collect(),
            };
            (request.workspace_id, status)
        })
        .collect()
}

/// The checked-out branch of the repository containing `directory`, or a short
/// commit when HEAD is detached.
fn git_branch(directory: &Path) -> Option<String> {
    let git_dir = directory
        .ancestors()
        .find_map(|ancestor| resolve_git_dir(&ancestor.join(".git")))?;
    parse_head(&fs::read_to_string(git_dir.join("HEAD")).ok()?)
}

/// `.git` is a directory in a normal clone, and a file that names the real
/// directory in a worktree or submodule.
fn resolve_git_dir(dot_git: &Path) -> Option<PathBuf> {
    let metadata = fs::metadata(dot_git).ok()?;
    if metadata.is_dir() {
        return dot_git
            .join("HEAD")
            .is_file()
            .then(|| dot_git.to_path_buf());
    }
    if !metadata.is_file() {
        return None;
    }
    let contents = fs::read_to_string(dot_git).ok()?;
    let target = contents.strip_prefix("gitdir:")?.trim();
    // `join` keeps an absolute target as it is.
    Some(dot_git.parent()?.join(target))
}

fn parse_head(head: &str) -> Option<String> {
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref:") {
        let reference = reference.trim();
        let name = reference.strip_prefix("refs/heads/").unwrap_or(reference);
        // Reftable repositories keep this placeholder in HEAD.
        return (!name.is_empty() && name != ".invalid").then(|| name.to_string());
    }
    let is_commit = head.len() >= 40 && head.bytes().all(|byte| byte.is_ascii_hexdigit());
    is_commit.then(|| head[..SHORT_COMMIT_LEN].to_string())
}

fn listening_ports_by_tab(proc_root: &Path) -> HashMap<String, BTreeSet<u16>> {
    let mut result: HashMap<String, BTreeSet<u16>> = HashMap::new();
    let sockets: HashMap<u64, u16> = ["net/tcp", "net/tcp6"]
        .iter()
        .filter_map(|table| fs::read_to_string(proc_root.join(table)).ok())
        .flat_map(|table| parse_listening_sockets(&table))
        .collect();
    if sockets.is_empty() {
        return result;
    }

    let Ok(entries) = fs::read_dir(proc_root) else {
        return result;
    };
    let pids: Vec<u32> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect();
    let tabs: HashMap<u32, String> = pids
        .iter()
        .filter_map(|&pid| Some((pid, tab_id_from_environ(proc_root, pid)?)))
        .collect();
    if tabs.is_empty() {
        return result;
    }

    for pid in pids {
        let Some(tab_id) = owning_tab(proc_root, pid, &tabs) else {
            continue;
        };
        let Ok(descriptors) = fs::read_dir(proc_root.join(format!("{pid}/fd"))) else {
            continue;
        };
        for descriptor in descriptors.flatten() {
            let port = fs::read_link(descriptor.path())
                .ok()
                .and_then(|target| socket_inode(target.to_str()?))
                .and_then(|inode| sockets.get(&inode));
            if let Some(&port) = port {
                result.entry(tab_id.to_string()).or_default().insert(port);
            }
        }
    }
    result
}

/// `(inode, port)` for each listening socket in a `/proc/net/tcp` table.
fn parse_listening_sockets(table: &str) -> Vec<(u64, u16)> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_ascii_whitespace().collect();
            if *fields.get(3)? != TCP_LISTEN {
                return None;
            }
            let (_, port) = fields.get(1)?.rsplit_once(':')?;
            Some((
                fields.get(9)?.parse().ok()?,
                u16::from_str_radix(port, 16).ok()?,
            ))
        })
        .collect()
}

fn socket_inode(link: &str) -> Option<u64> {
    link.strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
}

fn tab_id_from_environ(proc_root: &Path, pid: u32) -> Option<String> {
    let environ = fs::read(proc_root.join(format!("{pid}/environ"))).ok()?;
    let value = environ
        .split(|&byte| byte == 0)
        .find_map(|entry| entry.strip_prefix(TAB_ENV_PREFIX))?;
    String::from_utf8(value.to_vec()).ok()
}

/// Servers that rewrite their process title can overwrite their environment,
/// so fall back to the closest ancestor that still names a tab.
fn owning_tab<'a>(proc_root: &Path, pid: u32, tabs: &'a HashMap<u32, String>) -> Option<&'a str> {
    const MAX_DEPTH: usize = 64;
    let mut current = pid;
    for _ in 0..MAX_DEPTH {
        if let Some(tab_id) = tabs.get(&current) {
            return Some(tab_id);
        }
        current = parent_pid(proc_root, current).filter(|&parent| parent > 1)?;
    }
    None
}

fn parent_pid(proc_root: &Path, pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(proc_root.join(format!("{pid}/stat"))).ok()?;
    // The command name is in parentheses and may itself contain spaces or ')'.
    let (_, after_name) = stat.rsplit_once(')')?;
    after_name.split_ascii_whitespace().nth(1)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    const COMMIT: &str = "83b97b7b6497218ac5960d7f38e146fcea834d35";

    fn write(path: &Path, contents: impl AsRef<[u8]>) {
        fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        fs::write(path, contents).expect("write fixture");
    }

    #[test]
    fn head_names_a_branch_or_a_short_commit() {
        assert_eq!(
            parse_head("ref: refs/heads/main\n").as_deref(),
            Some("main")
        );
        assert_eq!(
            parse_head("ref: refs/heads/feat/ports\n").as_deref(),
            Some("feat/ports")
        );
        assert_eq!(parse_head(COMMIT).as_deref(), Some("83b97b7"));
        assert_eq!(parse_head("ref: refs/heads/.invalid"), None);
        assert_eq!(parse_head("not a head"), None);
        assert_eq!(parse_head(""), None);
    }

    #[test]
    fn branch_is_found_from_a_nested_directory_and_a_worktree() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path().join("repo");
        write(&repo.join(".git/HEAD"), "ref: refs/heads/main\n");
        write(
            &repo.join(".git/worktrees/fix/HEAD"),
            "ref: refs/heads/fix\n",
        );
        fs::create_dir_all(repo.join("src/deep")).expect("nested dir");
        write(
            &dir.path().join("fix/.git"),
            "gitdir: ../repo/.git/worktrees/fix\n",
        );

        assert_eq!(git_branch(&repo.join("src/deep")).as_deref(), Some("main"));
        assert_eq!(git_branch(&dir.path().join("fix")).as_deref(), Some("fix"));
        assert_eq!(git_branch(dir.path()), None);
    }

    #[test]
    fn only_listening_sockets_are_parsed() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            0: 0100007F:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 111 1 0 100 0 0 10 0\n\
            1: 0100007F:0BB9 0100007F:9999 01 00000000:00000000 00:00000000 00000000  1000        0 222 1 0 100 0 0 10 0\n";
        assert_eq!(parse_listening_sockets(table), vec![(111, 3000)]);
    }

    #[test]
    fn ports_follow_the_tab_environment_and_the_process_tree() {
        let dir = TempDir::new().expect("temp dir");
        let proc_root = dir.path();
        let row = |port: u16, inode: u32| {
            format!("0: 00000000:{port:04X} 00000000:0000 0A 0:0 0:0 0 1000 0 {inode} 1\n")
        };
        write(
            &proc_root.join("net/tcp"),
            format!("header\n{}{}{}", row(3000, 1), row(8080, 2), row(22, 3)),
        );
        let process = |pid: u32, parent: u32, environ: &str, inode: u32| {
            let root = proc_root.join(pid.to_string());
            write(&root.join("environ"), environ);
            write(&root.join("stat"), format!("{pid} (a ) b) S {parent} 0"));
            fs::create_dir_all(root.join("fd")).expect("fd dir");
            symlink(format!("socket:[{inode}]"), root.join("fd/3")).expect("fd link");
        };
        process(10, 1, "HOME=/x\0LIMUX_TAB_ID=tab-a\0", 1);
        // Environment lost: attributed through its parent.
        process(11, 10, "", 2);
        // Unrelated to Limux.
        process(12, 1, "HOME=/x\0", 3);

        let ports = listening_ports_by_tab(proc_root);

        assert_eq!(ports.len(), 1);
        assert_eq!(ports["tab-a"], BTreeSet::from([3000, 8080]));
    }

    #[test]
    fn a_live_process_reports_its_tab_and_parent() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "echo; read _"])
            .env("LIMUX_TAB_ID", "probe-test-tab")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn shell");
        // Output from the shell proves that its own environment is in place.
        let mut ready = [0];
        std::io::Read::read_exact(child.stdout.as_mut().expect("stdout"), &mut ready)
            .expect("shell starts");
        let tab = tab_id_from_environ(Path::new("/proc"), child.id());
        let parent = parent_pid(Path::new("/proc"), child.id());
        drop(child.stdin.take());
        child.wait().expect("wait for shell");

        assert_eq!(tab.as_deref(), Some("probe-test-tab"));
        assert_eq!(parent, Some(std::process::id()));
    }
}

//! Read-only lookups behind the sidebar status line: the git branch of a
//! workspace directory, and the TCP ports its terminals listen on.
//!
//! Everything here reads files and may block, so call it off the GTK thread.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Set by Limux in every terminal and inherited by what runs in it. The tab is
/// used rather than `LIMUX_WORKSPACE_ID`, which goes stale when a tab moves.
const TAB_ENV_PREFIX: &[u8] = b"LIMUX_TAB_ID=";
const TCP_LISTEN: &str = "0A";
const SHORT_COMMIT_LEN: usize = 7;

/// Longer HEAD and `.git` files are not something git writes.
const MAX_GIT_FILE_LEN: u64 = 4096;

/// What the processes of one tab say about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabProcesses {
    /// Directory of the program in the foreground of the terminal. Unlike the
    /// directory a shell reports at its prompt, it is right while a command
    /// such as `cd project && claude` runs.
    pub directory: Option<PathBuf>,
    pub ports: BTreeSet<u16>,
}

/// Look up every tab of this process that still has processes, by tab id.
pub fn tab_processes() -> HashMap<String, TabProcesses> {
    scan_processes(Path::new("/proc"), std::process::id())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Checkout {
    /// The top directory of the working tree.
    pub root: PathBuf,
    /// The checked-out branch, or a short commit when HEAD is detached.
    pub branch: String,
}

/// What is checked out in the repository containing `directory`.
pub fn git_checkout(directory: &Path) -> Option<Checkout> {
    let (root, git_dir) = directory
        .ancestors()
        .find_map(|ancestor| Some((ancestor, resolve_git_dir(&ancestor.join(".git"))?)))?;
    Some(Checkout {
        root: root.to_path_buf(),
        branch: parse_head(&read_git_file(&git_dir.join("HEAD"))?)?,
    })
}

/// Read a small regular file. Anything else, such as a FIFO, could block for
/// good; opening without blocking and checking the open file leaves no gap in
/// which the path could change.
fn read_git_file(path: &Path) -> Option<String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut contents = String::new();
    file.take(MAX_GIT_FILE_LEN)
        .read_to_string(&mut contents)
        .ok()?;
    Some(contents)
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
    let contents = read_git_file(dot_git)?;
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

fn scan_processes(proc_root: &Path, host_pid: u32) -> HashMap<String, TabProcesses> {
    let mut result: HashMap<String, TabProcesses> = HashMap::new();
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

    // Limux starts the command of each terminal itself, so its own children
    // are the ones whose terminal is the tab's.
    for (&pid, tab_id) in &tabs {
        let Some(stat) = ProcessStat::read(proc_root, pid) else {
            continue;
        };
        if stat.parent == host_pid {
            let directory = stat
                .foreground_group
                .and_then(|leader| fs::read_link(proc_root.join(format!("{leader}/cwd"))).ok());
            result.entry(tab_id.clone()).or_default().directory = directory;
        }
    }

    let sockets: HashMap<u64, u16> = ["net/tcp", "net/tcp6"]
        .iter()
        .filter_map(|table| fs::read_to_string(proc_root.join(table)).ok())
        .flat_map(|table| parse_listening_sockets(&table))
        .collect();
    if sockets.is_empty() {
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
                let tab = result.entry(tab_id.to_string()).or_default();
                tab.ports.insert(port);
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
        current = ProcessStat::read(proc_root, current)
            .map(|stat| stat.parent)
            .filter(|&parent| parent > 1)?;
    }
    None
}

struct ProcessStat {
    parent: u32,
    /// Process group in the foreground of the process's terminal, if any.
    foreground_group: Option<u32>,
}

impl ProcessStat {
    fn read(proc_root: &Path, pid: u32) -> Option<Self> {
        let stat = fs::read_to_string(proc_root.join(format!("{pid}/stat"))).ok()?;
        // The command name is in parentheses and may contain spaces or ')'.
        let (_, after_name) = stat.rsplit_once(')')?;
        let fields: Vec<&str> = after_name.split_ascii_whitespace().collect();
        Some(Self {
            parent: fields.get(1)?.parse().ok()?,
            // -1 without a terminal, which does not parse as unsigned.
            foreground_group: fields.get(5).and_then(|group| group.parse().ok()),
        })
    }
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

        let checkout = |root: PathBuf, branch: &str| Checkout {
            root,
            branch: branch.to_string(),
        };
        assert_eq!(
            git_checkout(&repo.join("src/deep")),
            Some(checkout(repo.clone(), "main"))
        );
        let worktree = dir.path().join("fix");
        assert_eq!(git_checkout(&worktree), Some(checkout(worktree, "fix")));
        assert_eq!(git_checkout(dir.path()), None);
    }

    #[test]
    fn git_files_that_would_block_or_are_oversized_are_ignored() {
        let dir = TempDir::new().expect("temp dir");
        let fifo = |path: &Path| {
            fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
            let path = std::ffi::CString::new(path.to_str().expect("utf-8")).expect("path");
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        };
        fifo(&dir.path().join("target/HEAD"));
        write(&dir.path().join("pointer/.git"), "gitdir: ../target\n");
        fifo(&dir.path().join("pipe/.git"));
        write(
            &dir.path().join("large/.git/HEAD"),
            "a".repeat(MAX_GIT_FILE_LEN as usize * 2),
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        let root = dir.path().to_path_buf();
        std::thread::spawn(move || {
            for name in ["pointer", "pipe"] {
                let _ = sender.send(git_checkout(&root.join(name)).map(|found| found.branch));
            }
            let _ = sender.send(read_git_file(&root.join("large/.git/HEAD")));
        });
        let next = || {
            receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the lookup must not block")
        };
        assert_eq!(next(), None);
        assert_eq!(next(), None);
        assert_eq!(next().expect("capped read").len() as u64, MAX_GIT_FILE_LEN);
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
            write(
                &root.join("stat"),
                format!("{pid} (a ) b) S {parent} 0 0 0 11 0"),
            );
            symlink(format!("/work/{pid}"), root.join("cwd")).expect("cwd link");
            fs::create_dir_all(root.join("fd")).expect("fd dir");
            symlink(format!("socket:[{inode}]"), root.join("fd/3")).expect("fd link");
        };
        process(10, 5, "HOME=/x\0LIMUX_TAB_ID=tab-a\0", 1);
        // Environment lost: attributed through its parent.
        process(11, 10, "", 2);
        // Unrelated to Limux.
        process(12, 1, "HOME=/x\0", 3);

        // Started from a tab but outlived its shell: a port, no directory.
        process(13, 1, "LIMUX_TAB_ID=tab-b\0", 3);

        let tabs = scan_processes(proc_root, 5);

        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs["tab-a"].ports, BTreeSet::from([3000, 8080]));
        assert_eq!(
            tabs["tab-a"].directory.as_deref(),
            Some(Path::new("/work/11")),
            "the foreground program names the directory, not the first process"
        );
        assert_eq!(tabs["tab-b"].ports, BTreeSet::from([22]));
        assert_eq!(tabs["tab-b"].directory, None);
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
        let parent = ProcessStat::read(Path::new("/proc"), child.id()).map(|stat| stat.parent);
        drop(child.stdin.take());
        child.wait().expect("wait for shell");

        assert_eq!(tab.as_deref(), Some("probe-test-tab"));
        assert_eq!(parent, Some(std::process::id()));
    }
}

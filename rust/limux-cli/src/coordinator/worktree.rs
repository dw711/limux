//! Git worktrees, so that several agents can work on one repository at once.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use super::store::WorktreeRecord;

/// A worktree that is still to be created.
#[derive(Debug)]
pub(crate) struct WorktreePlan {
    pub(crate) record: WorktreeRecord,
    /// The folder in the worktree that matches the one that was asked for.
    pub(crate) cwd: PathBuf,
    pub(crate) branch_exists: bool,
    /// The checkout has changes that the worktree will not contain.
    pub(crate) leaves_changes_behind: bool,
}

/// Plans a worktree of `branch` for the repository that contains `folder`, in
/// `<repository>-worktrees/` next to its main checkout.
pub(crate) fn plan(folder: &Path, branch: &str) -> Result<WorktreePlan> {
    if git(folder, &["check-ref-format", "--branch", branch]).is_err() {
        bail!("{branch:?} is not a valid branch name");
    }
    let repo = PathBuf::from(git(folder, &["rev-parse", "--show-toplevel"]).with_context(
        || {
            format!(
                "--worktree needs a git repository, and {} is not in one",
                folder.display()
            )
        },
    )?);
    let prefix = git(folder, &["rev-parse", "--show-prefix"])?;
    if git(folder, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_err() {
        bail!(
            "{} has no commits yet, so a worktree would be empty; commit first",
            repo.display()
        );
    }

    // From inside a worktree, name the new one after the main checkout too.
    let common = PathBuf::from(git(
        folder,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    let main = match (common.file_name(), common.parent()) {
        (Some(name), Some(parent)) if name == ".git" => parent,
        _ => &repo,
    };
    let (Some(name), Some(parent)) = (main.file_name(), main.parent()) else {
        bail!("cannot place a worktree next to {}", main.display());
    };
    let path = parent
        .join(format!("{}-worktrees", name.to_string_lossy()))
        .join(branch.replace('/', "-"));
    if path.exists() {
        bail!(
            "{} already exists; dispatch to that folder, or choose another branch",
            path.display()
        );
    }

    let reference = format!("refs/heads/{branch}");
    Ok(WorktreePlan {
        cwd: if prefix.is_empty() {
            path.clone()
        } else {
            path.join(prefix)
        },
        branch_exists: git(folder, &["show-ref", "--verify", "--quiet", &reference]).is_ok(),
        leaves_changes_behind: !git(folder, &["status", "--porcelain"])?.is_empty(),
        record: WorktreeRecord {
            repo,
            path,
            branch: branch.to_string(),
        },
    })
}

pub(crate) fn create(plan: &WorktreePlan) -> Result<()> {
    let WorktreeRecord { repo, path, branch } = &plan.record;
    let path = path.to_string_lossy();
    let args: &[&str] = if plan.branch_exists {
        &["worktree", "add", &path, branch]
    } else {
        &["worktree", "add", "-b", branch, &path]
    };
    git(repo, args).context("could not create the worktree")?;
    if !plan.cwd.is_dir() {
        let missing = plan.cwd.display().to_string();
        undo(plan);
        bail!("{missing} is not in the commit that the worktree was made from");
    }
    Ok(())
}

/// Removes a worktree that no agent has used yet.
pub(crate) fn undo(plan: &WorktreePlan) {
    let _ = remove(&plan.record);
    if !plan.branch_exists {
        let _ = git(&plan.record.repo, &["branch", "-d", &plan.record.branch]);
    }
}

/// Whether removing the worktree would lose work.
pub(crate) fn has_changes(worktree: &WorktreeRecord) -> Result<bool> {
    if !worktree.path.exists() {
        return Ok(false);
    }
    Ok(!git(&worktree.path, &["status", "--porcelain"])?.is_empty())
}

/// Removes a worktree and keeps its branch. Git refuses while the worktree has
/// uncommitted or untracked files.
pub(crate) fn remove(worktree: &WorktreeRecord) -> Result<()> {
    let path = worktree.path.to_string_lossy();
    git(&worktree.repo, &["worktree", "remove", &path])?;
    if let Some(parent) = worktree.path.parent() {
        // Only succeeds for the last worktree in it.
        let _ = std::fs::remove_dir(parent);
    }
    Ok(())
}

fn git(folder: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(args)
        // Set while a git hook runs, and would point at another repository.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .context("failed to run git")?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        bail!("git {}: {}", args[0], error.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end_matches('\n')
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn repository(dir: &Path) -> PathBuf {
        let repo = fs::canonicalize(dir).unwrap().join("shop");
        fs::create_dir_all(repo.join("api")).unwrap();
        fs::write(repo.join("api/main.rs"), "fn main() {}\n").unwrap();
        git(&repo, &["init", "--quiet"]).unwrap();
        git(&repo, &["config", "user.name", "Test"]).unwrap();
        git(&repo, &["config", "user.email", "test@example.com"]).unwrap();
        git(&repo, &["add", "."]).unwrap();
        git(
            &repo,
            &["commit", "--quiet", "--no-gpg-sign", "-m", "start"],
        )
        .unwrap();
        repo
    }

    #[test]
    fn a_worktree_opens_the_matching_folder_on_its_own_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repository(dir.path());
        fs::write(repo.join("notes.txt"), "draft").unwrap();

        let plan = plan(&repo.join("api"), "fix/login").unwrap();
        let worktrees = repo.parent().unwrap().join("shop-worktrees");
        assert_eq!(plan.record.path, worktrees.join("fix-login"));
        assert_eq!(plan.cwd, worktrees.join("fix-login/api"));
        assert!(!plan.branch_exists);
        assert!(plan.leaves_changes_behind);
        assert!(!worktrees.exists(), "planning must not create anything");

        create(&plan).unwrap();
        assert!(plan.cwd.join("main.rs").is_file());
        assert_eq!(
            git(&plan.cwd, &["branch", "--show-current"]).unwrap(),
            "fix/login"
        );

        // A worktree of a worktree still belongs to the main checkout.
        let nested = super::plan(&plan.cwd, "other").unwrap();
        assert_eq!(nested.record.path, worktrees.join("other"));
        let taken = super::plan(&repo, "fix-login").unwrap_err();
        assert!(taken.to_string().contains("already exists"), "{taken}");

        fs::write(plan.cwd.join("new.rs"), "").unwrap();
        assert!(has_changes(&plan.record).unwrap());
        assert!(remove(&plan.record).is_err(), "unsaved work must stay");
        assert!(plan.cwd.join("new.rs").exists());
        fs::remove_file(plan.cwd.join("new.rs")).unwrap();
        assert!(!has_changes(&plan.record).unwrap());
        remove(&plan.record).unwrap();
        assert!(!worktrees.exists());

        let again = super::plan(&repo, "fix/login").unwrap();
        assert!(again.branch_exists);
        create(&again).unwrap();
        assert!(again.cwd.is_dir());
    }

    #[test]
    fn a_folder_missing_from_the_commit_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repository(dir.path());
        fs::create_dir(repo.join("web")).unwrap();
        let plan = plan(&repo.join("web"), "web").unwrap();
        assert!(create(&plan).is_err());
        assert!(!plan.record.path.exists());
        assert!(!super::plan(&repo, "web").unwrap().branch_exists);
    }

    #[test]
    fn worktrees_need_a_repository_and_a_valid_branch() {
        let dir = tempfile::tempdir().unwrap();
        let error = plan(dir.path(), "fix").unwrap_err().to_string();
        assert!(error.contains("needs a git repository"), "{error}");
        let repo = repository(dir.path());
        for branch in ["", "--force", "a b", "a..b"] {
            assert!(plan(&repo, branch).is_err(), "{branch:?}");
        }
    }
}

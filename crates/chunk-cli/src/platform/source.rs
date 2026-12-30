//! What a deployed release was built from, read from the project's Git checkout.

use chunk_management::v1::DeploymentSource;
use std::{path::Path, process::Command};

/// The commit checked out at `project`, and whether files below it differ from that commit. Unset outside a checkout
/// or without Git.
pub(super) fn read(project: &Path) -> Option<DeploymentSource> {
    let git = |arguments: &[&str]| {
        let output = Command::new("git").arg("-C").arg(project).args(arguments).output().ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    Some(DeploymentSource {
        commit: git(&["rev-parse", "--verify", "HEAD"])?,
        branch: git(&["symbolic-ref", "--short", "-q", "HEAD"]).unwrap_or_default(),
        subject: git(&["log", "-1", "--format=%s"]).unwrap_or_default(),
        modified: git(&["status", "--porcelain", "--", "."]).is_some_and(|changes| !changes.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_checked_out_commit_and_whether_it_was_modified() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path();
        // A dangling `.git` file keeps Git from finding a repository around the temporary directory.
        std::fs::write(project.join(".git"), "gitdir: missing\n").unwrap();
        assert_eq!(read(project), None);
        std::fs::remove_file(project.join(".git")).unwrap();

        let git = |arguments: &[&str]| {
            let config = ["user.name=Test", "user.email=test@example.invalid", "commit.gpgsign=false"];
            let mut command = Command::new("git");
            command.arg("-C").arg(project).args(config.iter().flat_map(|setting| ["-c", setting]));
            assert!(command.args(arguments).status().unwrap().success(), "git {arguments:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(project.join("chunk.toml"), "first").unwrap();
        git(&["add", "chunk.toml"]);
        git(&["commit", "-q", "--no-verify", "-m", "Add the project"]);
        let committed = read(project).unwrap();
        assert_eq!(committed.commit.len(), 40);
        assert_eq!((committed.branch.as_str(), committed.subject.as_str()), ("main", "Add the project"));
        assert!(!committed.modified);

        std::fs::write(project.join("chunk.toml"), "second").unwrap();
        assert_eq!(read(project), Some(DeploymentSource { modified: true, ..committed }));
    }
}

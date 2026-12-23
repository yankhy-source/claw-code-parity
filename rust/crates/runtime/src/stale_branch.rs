use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchFreshness {
    Fresh,
    Stale {
        commits_behind: usize,
        missing_fixes: Vec<String>,
    },
    Diverged {
        ahead: usize,
        behind: usize,
    },
    /// Freshness could not be determined (git failed, unknown or invalid ref,
    /// not a repository). Never treated as fresh.
    Unknown {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleBranchPolicy {
    AutoRebase,
    AutoMergeForward,
    WarnOnly,
    Block,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaleBranchEvent {
    BranchStaleAgainstMain {
        branch: String,
        commits_behind: usize,
        missing_fixes: Vec<String>,
    },
    RebaseAttempted {
        branch: String,
        result: String,
    },
    MergeForwardAttempted {
        branch: String,
        result: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaleBranchAction {
    Noop,
    Warn { message: String },
    Block { message: String },
    Rebase,
    MergeForward,
}

/// Compare `branch` against `main_ref` in the repository at `repo_path`.
#[must_use]
pub fn check_freshness(branch: &str, main_ref: &str, repo_path: &Path) -> BranchFreshness {
    check_freshness_in(branch, main_ref, repo_path)
}

#[must_use]
pub fn apply_policy(freshness: &BranchFreshness, policy: StaleBranchPolicy) -> StaleBranchAction {
    match freshness {
        BranchFreshness::Fresh => StaleBranchAction::Noop,
        BranchFreshness::Stale {
            commits_behind,
            missing_fixes,
        } => match policy {
            StaleBranchPolicy::WarnOnly => StaleBranchAction::Warn {
                message: format!(
                    "Branch is {commits_behind} commit(s) behind main. Missing fixes: {}",
                    if missing_fixes.is_empty() {
                        "(none)".to_string()
                    } else {
                        missing_fixes.join("; ")
                    }
                ),
            },
            StaleBranchPolicy::Block => StaleBranchAction::Block {
                message: format!(
                    "Branch is {commits_behind} commit(s) behind main and must be updated before proceeding."
                ),
            },
            StaleBranchPolicy::AutoRebase => StaleBranchAction::Rebase,
            StaleBranchPolicy::AutoMergeForward => StaleBranchAction::MergeForward,
        },
        BranchFreshness::Diverged { ahead, behind } => match policy {
            StaleBranchPolicy::WarnOnly => StaleBranchAction::Warn {
                message: format!(
                    "Branch has diverged: {ahead} commit(s) ahead, {behind} commit(s) behind main."
                ),
            },
            StaleBranchPolicy::Block => StaleBranchAction::Block {
                message: format!(
                    "Branch has diverged ({ahead} ahead, {behind} behind) and must be reconciled before proceeding."
                ),
            },
            StaleBranchPolicy::AutoRebase => StaleBranchAction::Rebase,
            StaleBranchPolicy::AutoMergeForward => StaleBranchAction::MergeForward,
        },
        // Fail closed: without a verdict nothing is rebased or merged.
        BranchFreshness::Unknown { reason } => match policy {
            StaleBranchPolicy::WarnOnly => StaleBranchAction::Warn {
                message: format!("Branch freshness against main is unknown: {reason}"),
            },
            StaleBranchPolicy::Block
            | StaleBranchPolicy::AutoRebase
            | StaleBranchPolicy::AutoMergeForward => StaleBranchAction::Block {
                message: format!(
                    "Branch freshness against main could not be determined ({reason}); refusing to proceed automatically."
                ),
            },
        },
    }
}

pub(crate) fn check_freshness_in(
    branch: &str,
    main_ref: &str,
    repo_path: &Path,
) -> BranchFreshness {
    try_check_freshness(branch, main_ref, repo_path)
        .unwrap_or_else(|reason| BranchFreshness::Unknown { reason })
}

fn try_check_freshness(
    branch: &str,
    main_ref: &str,
    repo_path: &Path,
) -> Result<BranchFreshness, String> {
    validate_ref(branch)?;
    validate_ref(main_ref)?;
    let behind = rev_list_count(main_ref, branch, repo_path)?;
    let ahead = rev_list_count(branch, main_ref, repo_path)?;

    if behind == 0 {
        return Ok(BranchFreshness::Fresh);
    }

    if ahead > 0 {
        return Ok(BranchFreshness::Diverged { ahead, behind });
    }

    let missing_fixes = missing_fix_subjects(main_ref, branch, repo_path)?;
    Ok(BranchFreshness::Stale {
        commits_behind: behind,
        missing_fixes,
    })
}

/// Refs are spliced into `<b>..<a>` ranges, so they must not look like
/// options or carry their own range syntax.
fn validate_ref(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.starts_with('-')
        || name.contains("..")
        || name.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(format!("invalid git ref name: {name:?}"));
    }
    Ok(())
}

fn rev_list_count(a: &str, b: &str, repo_path: &Path) -> Result<usize, String> {
    let range = format!("{b}..{a}");
    let stdout = run_git(
        repo_path,
        &["rev-list", "--count", "--end-of-options", &range, "--"],
    )?;
    stdout
        .trim()
        .parse::<usize>()
        .map_err(|error| format!("unexpected `git rev-list --count {range}` output: {error}"))
}

fn missing_fix_subjects(a: &str, b: &str, repo_path: &Path) -> Result<Vec<String>, String> {
    let range = format!("{b}..{a}");
    let stdout = run_git(
        repo_path,
        &["log", "--format=%s", "--end-of-options", &range, "--"],
    )?;
    Ok(stdout
        .lines()
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect())
}

fn run_git(repo_path: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo_path)
        .output()
        .map_err(|error| format!("failed to run git in {}: {error}", repo_path.display()))?;
    if !output.status.success() {
        return Err(format!(
            "`git {}` failed in {}: {}",
            args.join(" "),
            repo_path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time should be after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("runtime-stale-branch-{nanos}"))
    }

    fn init_repo(path: &Path) {
        fs::create_dir_all(path).expect("create repo dir");
        run(path, &["init", "--quiet", "-b", "main"]);
        run(path, &["config", "user.email", "tests@example.com"]);
        run(path, &["config", "user.name", "Stale Branch Tests"]);
        fs::write(path.join("init.txt"), "initial\n").expect("write init file");
        run(path, &["add", "."]);
        run(path, &["commit", "-m", "initial commit", "--quiet"]);
    }

    fn run(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .status()
            .unwrap_or_else(|e| panic!("git {} failed to execute: {e}", args.join(" ")));
        assert!(
            status.success(),
            "git {} exited with {status}",
            args.join(" ")
        );
    }

    fn commit_file(repo: &Path, name: &str, msg: &str) {
        fs::write(repo.join(name), format!("{msg}\n")).expect("write file");
        run(repo, &["add", name]);
        run(repo, &["commit", "-m", msg, "--quiet"]);
    }

    #[test]
    fn fresh_branch_passes() {
        let root = temp_dir();
        init_repo(&root);

        // given
        run(&root, &["checkout", "-b", "topic"]);

        // when
        let freshness = check_freshness_in("topic", "main", &root);

        // then
        assert_eq!(freshness, BranchFreshness::Fresh);

        fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn fresh_branch_ahead_of_main_still_fresh() {
        let root = temp_dir();
        init_repo(&root);

        // given
        run(&root, &["checkout", "-b", "topic"]);
        commit_file(&root, "feature.txt", "add feature");

        // when
        let freshness = check_freshness_in("topic", "main", &root);

        // then
        assert_eq!(freshness, BranchFreshness::Fresh);

        fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn stale_branch_detected_with_correct_behind_count_and_missing_fixes() {
        let root = temp_dir();
        init_repo(&root);

        // given
        run(&root, &["checkout", "-b", "topic"]);
        run(&root, &["checkout", "main"]);
        commit_file(&root, "fix1.txt", "fix: resolve timeout");
        commit_file(&root, "fix2.txt", "fix: handle null pointer");

        // when
        let freshness = check_freshness_in("topic", "main", &root);

        // then
        match freshness {
            BranchFreshness::Stale {
                commits_behind,
                missing_fixes,
            } => {
                assert_eq!(commits_behind, 2);
                assert_eq!(missing_fixes.len(), 2);
                assert_eq!(missing_fixes[0], "fix: handle null pointer");
                assert_eq!(missing_fixes[1], "fix: resolve timeout");
            }
            other => panic!("expected Stale, got {other:?}"),
        }

        fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn diverged_branch_detection() {
        let root = temp_dir();
        init_repo(&root);

        // given
        run(&root, &["checkout", "-b", "topic"]);
        commit_file(&root, "topic_work.txt", "topic work");
        run(&root, &["checkout", "main"]);
        commit_file(&root, "main_fix.txt", "main fix");

        // when
        let freshness = check_freshness_in("topic", "main", &root);

        // then
        match freshness {
            BranchFreshness::Diverged { ahead, behind } => {
                assert_eq!(ahead, 1);
                assert_eq!(behind, 1);
            }
            other => panic!("expected Diverged, got {other:?}"),
        }

        fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn policy_noop_for_fresh_branch() {
        // given
        let freshness = BranchFreshness::Fresh;

        // when
        let action = apply_policy(&freshness, StaleBranchPolicy::WarnOnly);

        // then
        assert_eq!(action, StaleBranchAction::Noop);
    }

    #[test]
    fn policy_warn_for_stale_branch() {
        // given
        let freshness = BranchFreshness::Stale {
            commits_behind: 3,
            missing_fixes: vec!["fix: timeout".into(), "fix: null ptr".into()],
        };

        // when
        let action = apply_policy(&freshness, StaleBranchPolicy::WarnOnly);

        // then
        match action {
            StaleBranchAction::Warn { message } => {
                assert!(message.contains("3 commit(s) behind"));
                assert!(message.contains("fix: timeout"));
                assert!(message.contains("fix: null ptr"));
            }
            other => panic!("expected Warn, got {other:?}"),
        }
    }

    #[test]
    fn policy_block_for_stale_branch() {
        // given
        let freshness = BranchFreshness::Stale {
            commits_behind: 1,
            missing_fixes: vec!["hotfix".into()],
        };

        // when
        let action = apply_policy(&freshness, StaleBranchPolicy::Block);

        // then
        match action {
            StaleBranchAction::Block { message } => {
                assert!(message.contains("1 commit(s) behind"));
            }
            other => panic!("expected Block, got {other:?}"),
        }
    }

    #[test]
    fn policy_auto_rebase_for_stale_branch() {
        // given
        let freshness = BranchFreshness::Stale {
            commits_behind: 2,
            missing_fixes: vec![],
        };

        // when
        let action = apply_policy(&freshness, StaleBranchPolicy::AutoRebase);

        // then
        assert_eq!(action, StaleBranchAction::Rebase);
    }

    #[test]
    fn policy_auto_merge_forward_for_diverged_branch() {
        // given
        let freshness = BranchFreshness::Diverged {
            ahead: 5,
            behind: 2,
        };

        // when
        let action = apply_policy(&freshness, StaleBranchPolicy::AutoMergeForward);

        // then
        assert_eq!(action, StaleBranchAction::MergeForward);
    }

    #[test]
    fn policy_warn_for_diverged_branch() {
        // given
        let freshness = BranchFreshness::Diverged {
            ahead: 3,
            behind: 1,
        };

        // when
        let action = apply_policy(&freshness, StaleBranchPolicy::WarnOnly);

        // then
        match action {
            StaleBranchAction::Warn { message } => {
                assert!(message.contains("diverged"));
                assert!(message.contains("3 commit(s) ahead"));
                assert!(message.contains("1 commit(s) behind"));
            }
            other => panic!("expected Warn, got {other:?}"),
        }
    }

    #[test]
    fn git_failure_reports_unknown_instead_of_fresh() {
        let root = temp_dir();
        init_repo(&root);

        // given: the branch does not exist, so git fails
        // when
        let freshness = check_freshness_in("no-such-branch", "main", &root);

        // then
        match freshness {
            BranchFreshness::Unknown { reason } => {
                assert!(reason.contains("git rev-list"), "reason: {reason}");
            }
            other => panic!("expected Unknown, got {other:?}"),
        }

        let outside = temp_dir();
        fs::create_dir_all(&outside).expect("create non-repo dir");
        assert!(matches!(
            check_freshness_in("main", "main", &outside.join("missing")),
            BranchFreshness::Unknown { .. }
        ));

        fs::remove_dir_all(&root).expect("cleanup");
        fs::remove_dir_all(&outside).expect("cleanup");
    }

    #[test]
    fn public_check_runs_in_the_given_repository() {
        let root = temp_dir();
        init_repo(&root);

        // given: a stale topic branch that only exists in `root`
        run(&root, &["checkout", "-b", "topic-only-in-temp-repo"]);
        run(&root, &["checkout", "main"]);
        commit_file(&root, "fix.txt", "fix: only in temp repo");

        // when
        let freshness = check_freshness("topic-only-in-temp-repo", "main", &root);

        // then
        assert_eq!(
            freshness,
            BranchFreshness::Stale {
                commits_behind: 1,
                missing_fixes: vec!["fix: only in temp repo".to_string()],
            }
        );

        fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn option_like_or_range_refs_are_rejected() {
        let root = temp_dir();
        init_repo(&root);
        run(&root, &["checkout", "-b", "topic"]);

        for bad in ["--all", "-n1", "main..topic", "", "has space"] {
            // when
            let as_branch = check_freshness_in(bad, "main", &root);
            let as_main = check_freshness_in("topic", bad, &root);

            // then
            for freshness in [as_branch, as_main] {
                match freshness {
                    BranchFreshness::Unknown { reason } => {
                        assert!(reason.contains("invalid git ref"), "reason: {reason}");
                    }
                    other => panic!("expected Unknown for {bad:?}, got {other:?}"),
                }
            }
        }

        // Files named like the ranges must not turn them into paths: without
        // the `--` fence git fails with "ambiguous argument 'main..topic'".
        for decoy in ["main..topic", "topic..main"] {
            fs::write(root.join(decoy), "not a ref\n").expect("write decoy file");
        }
        assert_eq!(
            check_freshness_in("topic", "main", &root),
            BranchFreshness::Fresh
        );

        fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn unknown_freshness_fails_closed_for_automatic_policies() {
        // given
        let freshness = BranchFreshness::Unknown {
            reason: "git exploded".to_string(),
        };

        // when / then
        for policy in [
            StaleBranchPolicy::Block,
            StaleBranchPolicy::AutoRebase,
            StaleBranchPolicy::AutoMergeForward,
        ] {
            match apply_policy(&freshness, policy) {
                StaleBranchAction::Block { message } => assert!(message.contains("git exploded")),
                other => panic!("expected Block for {policy:?}, got {other:?}"),
            }
        }
        match apply_policy(&freshness, StaleBranchPolicy::WarnOnly) {
            StaleBranchAction::Warn { message } => assert!(message.contains("unknown")),
            other => panic!("expected Warn, got {other:?}"),
        }
    }
}

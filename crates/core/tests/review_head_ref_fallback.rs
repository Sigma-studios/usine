//! A GitHub PR whose `refs/pull/<n>/head` is missing must still be reviewable
//! when its head lives on origin, over REAL git.
//!
//! GitHub occasionally never builds a PR's `pull/<n>/head` ref (seen live: a
//! PR with `refs/pull/<n>/merge` but no `/head`), and `git fetch origin
//! +pull/<n>/head:…` then dies with "couldn't find remote ref". For a
//! same-repo PR the head *is* its branch on origin, so the fetch falls back to
//! that. A plain local upstream publishes no `refs/pull/*` at all, which
//! reproduces the missing ref exactly; `SimForge` reports the PR as same-repo
//! with head `sim/pr-<n>`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use futures::channel::mpsc::UnboundedReceiver;
use futures::StreamExt;
use usine_core::{
    spawn_executor, DiffState, ExecutorCommand, ExecutorConfig, ExecutorEvent, ExecutorEventKind,
    Project, ProjectConfig, RealGit, ReviewTask, SimFactory, SimForge, Store,
};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn identify(repo: &Path) {
    git(repo, &["config", "user.email", "t@t.dev"]);
    git(repo, &["config", "user.name", "t"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
}

async fn wait_for<F, T>(rx: &mut UnboundedReceiver<ExecutorEvent>, mut f: F) -> T
where
    F: FnMut(&ExecutorEvent) -> Option<T>,
{
    loop {
        let evt = tokio::time::timeout(Duration::from_secs(15), rx.next())
            .await
            .expect("timed out waiting for an executor event")
            .expect("event stream closed unexpectedly");
        if let Some(v) = f(&evt) {
            return v;
        }
    }
}

/// An upstream holding PR #`pr`'s head as branch `sim/pr-<pr>` (no
/// `refs/pull/*`), and a clone of it that has never fetched the PR. Returns
/// the clone and the PR head's SHA.
fn clone_without_pull_refs(tmp: &Path, pr: u64) -> (PathBuf, String) {
    let upstream = tmp.join("upstream");
    std::fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q"]);
    identify(&upstream);
    std::fs::write(upstream.join("labels.ts"), "export const a = 1;\n").unwrap();
    git(&upstream, &["add", "-A"]);
    git(&upstream, &["commit", "-qm", "base"]);
    git(&upstream, &["branch", "-M", "main"]);

    let head = format!("sim/pr-{pr}");
    git(&upstream, &["checkout", "-qb", &head]);
    std::fs::write(upstream.join("labels.ts"), "export const a = 2;\n").unwrap();
    git(&upstream, &["add", "-A"]);
    git(&upstream, &["commit", "-qm", "fix: labels"]);
    let sha = git(&upstream, &["rev-parse", "HEAD"]);
    git(&upstream, &["checkout", "-q", "main"]);

    let repo = tmp.join("repo");
    git(
        tmp,
        &[
            "clone",
            "-q",
            upstream.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
    );
    identify(&repo);
    (repo, sha)
}

#[tokio::test]
async fn a_missing_pull_head_ref_falls_back_to_the_same_repo_branch() {
    let pr = 298;
    let tmp = tempfile::tempdir().unwrap();
    let (repo, head_sha) = clone_without_pull_refs(tmp.path(), pr);

    let store = Store::open_in_memory().unwrap();
    // Default config: GitHub, i.e. the `pull/<n>/head` path.
    let project = Project::new("p", repo.clone(), ProjectConfig::default());
    store.upsert_project(&project).unwrap();
    let head = format!("sim/pr-{pr}");
    let task = ReviewTask::new(project.id, pr, "t", "octocat", "u", &head, "main");
    store.upsert_review_task(&task).unwrap();
    let review_id = task.id;

    let (handle, mut rx) = spawn_executor(ExecutorConfig {
        store,
        providers: Arc::new(SimFactory),
        forge: Arc::new(SimForge),
        git: Arc::new(RealGit),
    });

    handle.send(ExecutorCommand::ComputeReviewDiff { review_id });

    // No `usine-review/298` exists locally, so without the fallback the diff
    // fails with "couldn't find remote ref pull/298/head".
    let data = wait_for(&mut rx, |e| match &e.kind {
        ExecutorEventKind::DiffUpdated { state, .. } if e.card_id == review_id => match state {
            DiffState::Ready(data) => Some(data.clone()),
            DiffState::Failed(msg) => panic!("missing pull ref wasn't worked around: {msg}"),
            _ => None,
        },
        _ => None,
    })
    .await;
    let names: Vec<_> = data
        .files
        .iter()
        .filter_map(|f| f.new_path.clone())
        .collect();
    assert_eq!(names, vec!["labels.ts".to_string()]);
    assert_eq!(
        git(&repo, &["rev-parse", &format!("usine-review/{pr}")]),
        head_sha,
        "the review branch must be the PR branch's tip on origin"
    );
}

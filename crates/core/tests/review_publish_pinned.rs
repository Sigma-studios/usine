//! Publishing a review after the PR's author pushed again.
//!
//! The drafts were written against the commit the review run read. GitHub, by
//! default, resolves every comment's line against the PR's *latest* commit — so
//! a push that deletes a commented line used to get the whole review refused
//! ("Line could not be resolved"). Publishing now anchors the drafts on the
//! reviewed commit and pins the review to it. These tests drive that against a
//! REAL repo (anchoring walks it with git2), with a forge double that records
//! what was posted.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::mpsc::UnboundedReceiver;
use futures::StreamExt;
use usine_core::{
    spawn_executor, CoreError, DraftComment, ExecutorCommand, ExecutorConfig, ExecutorEvent,
    ExecutorEventKind, Forge, ForgeKind, GitOps, MergeOutcome, Mergeable, PrInfo, PrSummary,
    Project, ProjectConfig, Result, ReviewComment, ReviewEvent, ReviewScope, ReviewStatus,
    ReviewSummary, ReviewTask, ReviewThread, SimFactory, SimForge, SimGit, Store,
};

const PR: u64 = 142;
const FILE: &str = "apps/api/src/auth/auth.types.ts";

/// Run `git <args>` in `dir`, asserting success; stdout, trimmed.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `main` with a 30-line file; commit A (the reviewed one) appends lines 31–35;
/// commit B (the author's later push) deletes lines 29–35 again. Returns
/// `(A, B)` as full shas. No branch is created for the PR — callers point
/// `usine-review/<PR>` where their scenario needs it.
fn pr_repo(work: &Path) -> (String, String) {
    git(work, &["init", "-q", "-b", "main"]);
    git(work, &["config", "user.email", "t@example.com"]);
    git(work, &["config", "user.name", "t"]);
    let path = work.join(FILE);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines = |n: usize| (1..=n).map(|i| format!("line {i}\n")).collect::<String>();
    std::fs::write(&path, lines(30)).unwrap();
    git(work, &["add", "-A"]);
    git(work, &["commit", "-qm", "base"]);

    git(work, &["checkout", "-q", "-b", "pr"]);
    std::fs::write(&path, lines(35)).unwrap();
    git(work, &["commit", "-qam", "A: add the cookie constant"]);
    let a = git(work, &["rev-parse", "HEAD"]);
    std::fs::write(&path, lines(28)).unwrap();
    git(work, &["commit", "-qam", "B: move it to the config"]);
    let b = git(work, &["rev-parse", "HEAD"]);
    git(work, &["checkout", "-q", "main"]);
    git(work, &["branch", "-D", "pr"]);
    (a, b)
}

#[derive(Default, Clone)]
struct Submission {
    body: String,
    comments: Vec<(String, Option<u64>)>,
    commit: Option<String>,
}

/// Records each `submit_review`. With `refusal` set, the first call fails with
/// that message (it is still logged).
struct RecordingForge {
    calls: Mutex<Vec<Submission>>,
    refusal: Option<String>,
}

#[async_trait]
impl Forge for RecordingForge {
    async fn submit_review(
        &self,
        _: &Path,
        _: u64,
        _: ReviewEvent,
        body: &str,
        comments: &[DraftComment],
        commit: Option<&str>,
    ) -> Result<()> {
        let mut calls = self.calls.lock().unwrap();
        calls.push(Submission {
            body: body.to_string(),
            comments: comments.iter().map(|c| (c.path.clone(), c.line)).collect(),
            commit: commit.map(str::to_string),
        });
        match &self.refusal {
            Some(msg) if calls.len() == 1 => Err(CoreError::other(msg.clone())),
            _ => Ok(()),
        }
    }

    // The rest is the simulator's canned behavior. No PRs are listed, so
    // nothing but the seeded task exists.
    async fn list_review_prs(&self, _: &Path, _: ReviewScope) -> Result<Vec<PrSummary>> {
        Ok(Vec::new())
    }
    async fn create_pr(
        &self,
        r: &Path,
        t: &str,
        b: &str,
        base: &str,
        head: &str,
        rev: Option<&str>,
        draft: bool,
    ) -> Result<PrInfo> {
        SimForge.create_pr(r, t, b, base, head, rev, draft).await
    }
    async fn fetch_comments(&self, r: &Path, n: u64) -> Result<Vec<ReviewComment>> {
        SimForge.fetch_comments(r, n).await
    }
    async fn list_reviewers(&self, r: &Path) -> Result<Vec<String>> {
        SimForge.list_reviewers(r).await
    }
    async fn list_submitted_reviews(&self, r: &Path, n: u64) -> Result<Vec<ReviewSummary>> {
        SimForge.list_submitted_reviews(r, n).await
    }
    async fn reply_to_comment(&self, r: &Path, n: u64, id: u64, b: &str) -> Result<()> {
        SimForge.reply_to_comment(r, n, id, b).await
    }
    async fn mark_ready(&self, r: &Path, n: u64) -> Result<()> {
        SimForge.mark_ready(r, n).await
    }
    async fn merge(&self, r: &Path, n: u64) -> Result<()> {
        SimForge.merge(r, n).await
    }
    async fn is_merged(&self, r: &Path, n: u64) -> Result<bool> {
        SimForge.is_merged(r, n).await
    }
    async fn merge_status(&self, r: &Path, n: u64) -> Result<Mergeable> {
        SimForge.merge_status(r, n).await
    }
    async fn delete_remote_branch(&self, r: &Path, b: &str) -> Result<()> {
        SimForge.delete_remote_branch(r, b).await
    }
    async fn resolve_threads(&self, r: &Path, n: u64, ids: &[u64]) -> Result<usize> {
        SimForge.resolve_threads(r, n, ids).await
    }
    async fn list_threads(&self, r: &Path, n: u64) -> Result<Vec<ReviewThread>> {
        SimForge.list_threads(r, n).await
    }
}

/// Git that models the one thing these tests are about: fetching the PR
/// force-moves `usine-review/<PR>` to the author's latest push (`latest`).
/// Everything else is the simulator's no-op.
struct PrGit {
    latest: String,
}

#[async_trait]
impl GitOps for PrGit {
    async fn fetch_pr(&self, repo: &Path, _: u64, branch: &str) -> Result<()> {
        git(
            repo,
            &["update-ref", &format!("refs/heads/{branch}"), &self.latest],
        );
        Ok(())
    }
    async fn worktree_add_existing(&self, _: &Path, _: &str, path: &Path) -> Result<()> {
        std::fs::create_dir_all(path)?;
        Ok(())
    }
    async fn remove_worktree(&self, _: &Path, path: &Path) -> Result<()> {
        let _ = std::fs::remove_dir_all(path);
        Ok(())
    }
    async fn commit_all(&self, d: &Path, m: &str) -> Result<bool> {
        SimGit.commit_all(d, m).await
    }
    async fn create_worktree(&self, r: &Path, b: &str, p: &Path, base: &str) -> Result<()> {
        SimGit.create_worktree(r, b, p, base).await
    }
    async fn worktree_add_detached(&self, r: &Path, p: &Path, c: &str) -> Result<()> {
        SimGit.worktree_add_detached(r, p, c).await
    }
    async fn reset_mixed(&self, d: &Path, g: &str) -> Result<()> {
        SimGit.reset_mixed(d, g).await
    }
    async fn rename_branch(&self, d: &Path, o: &str, n: &str) -> Result<()> {
        SimGit.rename_branch(d, o, n).await
    }
    async fn delete_branch(&self, r: &Path, b: &str) -> Result<()> {
        SimGit.delete_branch(r, b).await
    }
    async fn fetch(&self, d: &Path, remote: &str) -> Result<()> {
        SimGit.fetch(d, remote).await
    }
    async fn merge_ref(&self, d: &Path, g: &str) -> Result<MergeOutcome> {
        SimGit.merge_ref(d, g).await
    }
    async fn push(&self, d: &Path, b: &str) -> Result<()> {
        SimGit.push(d, b).await
    }
}

struct Harness {
    handle: usine_core::ExecutorHandle,
    rx: UnboundedReceiver<ExecutorEvent>,
    forge: Arc<RecordingForge>,
    review_id: uuid::Uuid,
    a: String,
    _dir: tempfile::TempDir,
}

fn draft(line: Option<u64>) -> DraftComment {
    DraftComment {
        path: FILE.into(),
        line,
        body: format!("about line {line:?}"),
        severity: String::new(),
        selected: true,
    }
}

/// A review of PR [`PR`] awaiting validation, whose drafts were written
/// against commit A. `branch_at_b` puts the local review branch on the
/// author's later commit B already (a re-fetch happened); `record` sets
/// `reviewed_sha` (a task reviewed before it existed has none).
fn harness(branch_at_b: bool, record: bool, refusal: Option<&str>) -> Harness {
    harness_with(branch_at_b, record, refusal, |_, _| {})
}

/// [`harness`], with a hook to adjust the project and task before they're stored.
fn harness_with(
    branch_at_b: bool,
    record: bool,
    refusal: Option<&str>,
    tweak: impl FnOnce(&mut Project, &mut ReviewTask),
) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let work: PathBuf = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (a, b) = pr_repo(&work);
    let branch = format!("refs/heads/usine-review/{PR}");
    git(
        &work,
        &["update-ref", &branch, if branch_at_b { &b } else { &a }],
    );

    let store = Store::open_in_memory().unwrap();
    let project = Project::new(
        "p",
        work.clone(),
        ProjectConfig {
            review_contributors: vec!["octocat".into()],
            ..Default::default()
        },
    );
    let mut project = project;
    let mut task = ReviewTask::new(project.id, PR, "t", "octocat", "u", "feat/x", "main");
    task.status = ReviewStatus::AwaitingValidation {
        drafts: vec![draft(Some(35))],
        summary: "Summary.".into(),
        event: ReviewEvent::Comment,
    };
    task.reviewed_sha = record.then(|| a.clone());
    tweak(&mut project, &mut task);
    store.upsert_project(&project).unwrap();
    store.upsert_review_task(&task).unwrap();

    let forge = Arc::new(RecordingForge {
        calls: Mutex::new(Vec::new()),
        refusal: refusal.map(str::to_string),
    });
    let (handle, rx) = spawn_executor(ExecutorConfig {
        store,
        providers: Arc::new(SimFactory),
        forge: forge.clone(),
        git: Arc::new(PrGit { latest: b }),
    });
    Harness {
        handle,
        rx,
        forge,
        review_id: task.id,
        a,
        _dir: dir,
    }
}

async fn wait_status<F>(h: &mut Harness, mut f: F) -> ReviewStatus
where
    F: FnMut(&ReviewStatus) -> bool,
{
    loop {
        let evt = tokio::time::timeout(Duration::from_secs(20), h.rx.next())
            .await
            .expect("timed out waiting for the review to move")
            .expect("event stream closed unexpectedly");
        match &evt.kind {
            ExecutorEventKind::ReviewTaskUpdated(t) if t.id == h.review_id && f(&t.status) => {
                return t.status.clone();
            }
            _ => {}
        }
    }
}

fn publish(h: &Harness) {
    h.handle.send(ExecutorCommand::PublishReview {
        review_id: h.review_id,
        drafts: vec![draft(Some(35))],
        event: ReviewEvent::Comment,
        body: "Summary.".into(),
    });
}

/// The PR 142 case: the author's push deleted the commented line. The review
/// is pinned to the reviewed commit and the comment stays on its line.
#[tokio::test]
async fn publish_pins_the_reviewed_commit_after_the_author_pushed() {
    let mut h = harness(true, true, None);
    publish(&h);
    wait_status(&mut h, |s| matches!(s, ReviewStatus::Reviewed)).await;

    let calls = h.forge.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].commit.as_deref(), Some(h.a.as_str()));
    assert_eq!(calls[0].comments, vec![(FILE.to_string(), Some(35))]);
    assert_eq!(calls[0].body, "Summary.");
}

/// "Publish & fix" re-fetches the PR (moving the branch to B) before posting;
/// the drafts must still be anchored on, and pinned to, the commit they were
/// written against. No `reviewed_sha` here: the fallback reads the branch,
/// which must happen before the re-fetch.
#[tokio::test]
async fn publish_and_fix_pins_the_commit_read_before_the_refetch() {
    let mut h = harness(false, false, None);
    h.handle.send(ExecutorCommand::PublishReviewAndFix {
        review_id: h.review_id,
        drafts: vec![draft(Some(35))],
        event: ReviewEvent::Comment,
        body: "Summary.".into(),
    });
    wait_status(&mut h, |s| matches!(s, ReviewStatus::Fixing { .. })).await;

    let calls = h.forge.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].commit.as_deref(), Some(h.a.as_str()));
    assert_eq!(calls[0].comments, vec![(FILE.to_string(), Some(35))]);
}

/// The forge refused the pinned commit (force-pushed away): publish once
/// more unpinned, every comment folded into the summary so none is lost.
#[tokio::test]
async fn a_refused_commit_republishes_unpinned_with_everything_folded() {
    let mut h = harness(
        true,
        true,
        Some(
            "gh api … failed: gh: Unprocessable Entity (HTTP 422) — \
             {\"errors\":[\"commit_id is not part of the pull request\"]}",
        ),
    );
    publish(&h);
    wait_status(&mut h, |s| matches!(s, ReviewStatus::Reviewed)).await;

    let calls = h.forge.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].commit.as_deref(), Some(h.a.as_str()));
    assert_eq!(calls[1].commit, None);
    assert!(calls[1].comments.is_empty());
    assert!(
        calls[1].body.contains(&format!("**`{FILE}:35`**")),
        "{}",
        calls[1].body
    );
}

/// A line-placement 422 is not a commit refusal: no unpinned retry may mask
/// it, so exactly one call is made and the review stays awaiting validation.
#[tokio::test]
async fn a_line_refusal_is_not_retried() {
    let mut h = harness(
        true,
        true,
        Some(
            "gh: Unprocessable Entity (HTTP 422) — \
             {\"errors\":[\"Line could not be resolved\"]}",
        ),
    );
    publish(&h);
    // The publish fails: wait for its error to surface, then check the log.
    loop {
        let evt = tokio::time::timeout(Duration::from_secs(20), h.rx.next())
            .await
            .expect("timed out waiting for the publish to fail")
            .expect("event stream closed unexpectedly");
        if format!("{:?}", evt.kind).contains("Line could not be resolved") {
            break;
        }
    }
    assert_eq!(h.forge.calls.lock().unwrap().len(), 1);
}

/// A direct approve from `ToReview` has no drafts to place: it isn't pinned,
/// even when a stale `reviewed_sha` survives from an earlier review (a task
/// reopened after `MergedWithoutReview`) — the approval must count for the
/// PR's current head.
#[tokio::test]
async fn a_draftless_approve_from_to_review_is_not_pinned() {
    let mut h = harness_with(true, true, None, |_, t| t.status = ReviewStatus::ToReview);
    h.handle.send(ExecutorCommand::PublishReview {
        review_id: h.review_id,
        drafts: Vec::new(),
        event: ReviewEvent::Approve,
        body: String::new(),
    });
    wait_status(&mut h, |s| matches!(s, ReviewStatus::Reviewed)).await;

    let calls = h.forge.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].commit, None);
}

/// Azure DevOps ignores the pin and posts thread by thread: a "refused
/// commit"-looking error there is not retried, since a second submission
/// would duplicate threads already posted.
#[tokio::test]
async fn azure_does_not_retry_a_refused_commit() {
    let mut h = harness_with(
        true,
        true,
        Some("HTTP 422: commit is not part of the pull request"),
        |p, _| p.config.pinned_forge = Some(ForgeKind::AzureDevOps),
    );
    publish(&h);
    loop {
        let evt = tokio::time::timeout(Duration::from_secs(20), h.rx.next())
            .await
            .expect("timed out waiting for the publish to fail")
            .expect("event stream closed unexpectedly");
        if format!("{:?}", evt.kind).contains("commit is not part of") {
            break;
        }
    }
    assert_eq!(h.forge.calls.lock().unwrap().len(), 1);
}

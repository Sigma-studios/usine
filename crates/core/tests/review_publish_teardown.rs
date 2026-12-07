//! Publishing a review, then cleaning its worktree up.
//!
//! The project's teardown script can be slow — one that re-execs itself in
//! `nix develop` rebuilds a PR's bumped dev shell from source — and it used to
//! run *before* the task left `AwaitingValidation`: the review was on GitHub,
//! yet the task kept its attention badge for as long as the teardown took, and
//! a quit meanwhile brought Publish back (a duplicate review one click away).
//! Now the task is Reviewed as soon as the POST lands, and the teardown script
//! only runs when a preview actually ran in the worktree.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::channel::mpsc::UnboundedReceiver;
use futures::StreamExt;
use usine_core::{
    spawn_executor, DraftComment, ExecutorCommand, ExecutorConfig, ExecutorEvent,
    ExecutorEventKind, ExecutorHandle, PreviewStatus, Project, ProjectConfig, ReviewEvent, ReviewStatus,
    ReviewTask, SimFactory, SimForge, SimGit, Store,
};

/// What `.usine-preview-setup` is called — written as a preview launch starts.
const SETUP_MARKER: &str = ".usine-preview-setup";

struct Harness {
    handle: ExecutorHandle,
    rx: UnboundedReceiver<ExecutorEvent>,
    review_id: uuid::Uuid,
    worktree: PathBuf,
    /// Outside the worktree (which publish deletes): the teardown's sentinel.
    sentinel: PathBuf,
    _dir: tempfile::TempDir,
}

/// A review awaiting validation, with a worktree on disk and a teardown
/// script `teardown` (`{sentinel}` → the sentinel's path).
fn harness(teardown: &str, ran_preview: bool) -> Harness {
    harness_with(teardown, ran_preview, None)
}

/// [`harness`], optionally with a run script (and no setup script). With one,
/// the worktree sits where the executor itself puts review worktrees, so a
/// `StartReviewPreview` reuses it rather than checking the PR out.
fn harness_with(teardown: &str, ran_preview: bool, run_script: Option<&str>) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let mut task = ReviewTask::new(uuid::Uuid::nil(), 7, "t", "octocat", "u", "feat/x", "main");
    let worktree = if run_script.is_some() {
        review_worktree_path(&repo, task.id)
    } else {
        dir.path().join("wt")
    };
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    if ran_preview {
        std::fs::write(worktree.join(SETUP_MARKER), b"").unwrap();
    }
    let sentinel = dir.path().join("torn-down");
    let script = teardown.replace("{sentinel}", &sentinel.display().to_string());

    let store = Store::open_in_memory().unwrap();
    let project = Project::new(
        "p",
        repo,
        ProjectConfig {
            review_contributors: vec!["octocat".into()],
            worktree_teardown_script: Some(script),
            run_script: run_script.map(str::to_string),
            ..Default::default()
        },
    );
    task.project_id = project.id;
    task.status = ReviewStatus::AwaitingValidation {
        drafts: vec![draft()],
        summary: "Summary.".into(),
        event: ReviewEvent::Approve,
    };
    task.worktree_path = Some(worktree.clone());
    store.upsert_project(&project).unwrap();
    store.upsert_review_task(&task).unwrap();

    let (handle, rx) = spawn_executor(ExecutorConfig {
        store,
        providers: Arc::new(SimFactory),
        forge: Arc::new(SimForge),
        git: Arc::new(SimGit),
    });
    Harness {
        handle,
        rx,
        review_id: task.id,
        worktree,
        sentinel,
        _dir: dir,
    }
}

/// Where the executor checks a review out: `<data>/worktrees/<repo
/// name>-<hash of repo path>/<task id>` (mirrors the executor's private
/// `worktree_path`; a drift fails the test loudly — the preview can't launch).
/// The data dir is pointed at a private tempdir first.
fn review_worktree_path(repo: &Path, id: uuid::Uuid) -> PathBuf {
    static DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let data = DATA_DIR.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        std::env::set_var("USINE_DATA_DIR", &dir);
        dir
    });
    let mut hasher = DefaultHasher::new();
    repo.hash(&mut hasher);
    let name = repo.file_name().unwrap().to_string_lossy();
    data.join("worktrees")
        .join(format!("{name}-{:08x}", hasher.finish() as u32))
        .join(id.to_string())
}

fn draft() -> DraftComment {
    DraftComment {
        path: "src/lib.rs".into(),
        line: None,
        body: "nit".into(),
        severity: String::new(),
        selected: true,
    }
}

fn publish(h: &Harness) {
    h.handle.send(ExecutorCommand::PublishReview {
        review_id: h.review_id,
        drafts: vec![draft()],
        event: ReviewEvent::Approve,
        body: "LGTM".into(),
    });
}

/// The next update of the review task, as `(status, worktree_path)`.
async fn next_update(h: &mut Harness, within: Duration) -> (ReviewStatus, Option<PathBuf>) {
    let deadline = Instant::now() + within;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let evt = tokio::time::timeout(left, h.rx.next())
            .await
            .expect("timed out waiting for the review task to update")
            .expect("event stream closed unexpectedly");
        if let ExecutorEventKind::ReviewTaskUpdated(t) = &evt.kind {
            if t.id == h.review_id {
                return (t.status.clone(), t.worktree_path.clone());
            }
        }
    }
}

/// Publish, then wait for the cleanup's final update (worktree cleared).
/// Returns how long the Reviewed status took to show up.
async fn publish_and_settle(h: &mut Harness, cleanup_within: Duration) -> Duration {
    let started = Instant::now();
    publish(h);
    let (status, wt) = next_update(h, Duration::from_secs(15)).await;
    let reviewed_after = started.elapsed();
    assert!(
        matches!(status, ReviewStatus::Reviewed),
        "the first update after the POST is Reviewed, got {status:?}"
    );
    assert_eq!(
        wt.as_deref(),
        Some(h.worktree.as_path()),
        "Reviewed lands before the cleanup"
    );
    let (status, wt) = next_update(h, cleanup_within).await;
    assert!(matches!(status, ReviewStatus::Reviewed));
    assert_eq!(wt, None, "the cleanup clears the worktree");
    assert!(!h.worktree.exists(), "the worktree is removed");
    reviewed_after
}

#[tokio::test]
async fn no_teardown_when_no_preview_ever_ran() {
    let mut h = harness("touch '{sentinel}'", false);
    publish_and_settle(&mut h, Duration::from_secs(15)).await;
    assert!(
        !h.sentinel.exists(),
        "a worktree that never ran a preview has nothing to tear down"
    );
}

#[tokio::test]
async fn teardown_runs_when_setup_left_its_marker() {
    let mut h = harness("touch '{sentinel}'", true);
    publish_and_settle(&mut h, Duration::from_secs(15)).await;
    assert!(h.sentinel.exists(), "a preview ran here: tear it down");
}

#[tokio::test]
async fn reviewed_does_not_wait_for_a_slow_teardown() {
    let mut h = harness("sleep 8; touch '{sentinel}'", true);
    let reviewed_after = publish_and_settle(&mut h, Duration::from_secs(30)).await;
    assert!(
        reviewed_after < Duration::from_secs(5),
        "Reviewed took {reviewed_after:?} — it waited on the teardown"
    );
    assert!(h.sentinel.exists(), "the teardown still ran to completion");
}

/// A project with a run script but no setup script: the run script may start
/// its own infra (say a `docker compose up`), so a preview that ran still needs
/// its teardown once its handle is gone — the app exited here, as it would
/// after a crash or an Usine restart.
#[tokio::test]
async fn teardown_runs_after_a_setupless_preview_exited() {
    let mut h = harness_with("touch '{sentinel}'", false, Some("true"));
    h.handle.send(ExecutorCommand::StartReviewPreview {
        review_id: h.review_id,
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let evt = tokio::time::timeout(left, h.rx.next())
            .await
            .expect("timed out waiting for the preview to exit")
            .expect("event stream closed unexpectedly");
        if evt.card_id != h.review_id {
            continue;
        }
        if let ExecutorEventKind::PreviewUpdated {
            status: PreviewStatus::Stopped | PreviewStatus::Failed(_),
            ..
        } = evt.kind
        {
            break;
        }
    }
    assert!(!h.sentinel.exists(), "nothing tore it down yet");
    publish_and_settle(&mut h, Duration::from_secs(15)).await;
    assert!(
        h.sentinel.exists(),
        "a preview ran here, setup script or not: tear it down"
    );
}

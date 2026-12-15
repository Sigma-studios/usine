//! End-to-end smoke of the PR-review workflow over the simulated backends,
//! exercising the real executor wiring: scan → start → (agent) → awaiting
//! validation → publish → reviewed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::channel::mpsc::UnboundedReceiver;
use futures::StreamExt;
use usine_core::{
    spawn_executor, ExecutorCommand, ExecutorConfig, ExecutorEvent, ExecutorEventKind, Project,
    ProjectConfig, ReviewStatus, SimFactory, SimForge, SimGit, Store,
};

/// Await events until `f` returns `Some`, failing the test on timeout.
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

#[tokio::test]
async fn review_lifecycle_scan_start_publish() {
    let store = Store::open_in_memory().unwrap();
    let config = ProjectConfig {
        review_contributors: vec!["octocat".into()],
        ..Default::default()
    };
    let project = Project::new("p", PathBuf::from("/tmp/review-flow"), config);
    store.upsert_project(&project).unwrap();
    let project_id = project.id;

    let (handle, mut rx) = spawn_executor(ExecutorConfig {
        store,
        providers: Arc::new(SimFactory),
        forge: Arc::new(SimForge),
        git: Arc::new(SimGit),
    });

    // A scan discovers the two canned PRs from SimForge and creates tasks.
    handle.send(ExecutorCommand::ScanReviews { project_id });
    let review_id = wait_for(&mut rx, |e| match &e.kind {
        ExecutorEventKind::ReviewTasksUpdated { tasks, .. } if !tasks.is_empty() => {
            Some(tasks[0].id)
        }
        _ => None,
    })
    .await;

    // Starting the review runs the (sim) agent, which drafts comments and parks
    // the task for validation.
    handle.send(ExecutorCommand::StartReview {
        review_id,
        guidance: String::new(),
    });
    let (drafts, event) = wait_for(&mut rx, |e| match &e.kind {
        ExecutorEventKind::ReviewTaskUpdated(t) if t.id == review_id => match &t.status {
            ReviewStatus::AwaitingValidation { drafts, event, .. } => {
                Some((drafts.clone(), *event))
            }
            _ => None,
        },
        _ => None,
    })
    .await;
    assert_eq!(drafts.len(), 2, "the sim review drafts two comments");

    // Publishing submits the review and moves the task to Reviewed.
    handle.send(ExecutorCommand::PublishReview {
        review_id,
        drafts,
        event,
        body: "LGTM".into(),
    });
    wait_for(&mut rx, |e| match &e.kind {
        ExecutorEventKind::ReviewTaskUpdated(t)
            if t.id == review_id && matches!(t.status, ReviewStatus::Reviewed) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
}

/// Wait for the next scan's full task listing for `project_id`.
async fn next_scan(
    rx: &mut UnboundedReceiver<ExecutorEvent>,
    project_id: uuid::Uuid,
) -> Vec<usine_core::ReviewTask> {
    wait_for(rx, |e| match &e.kind {
        ExecutorEventKind::ReviewTasksUpdated {
            project_id: p,
            tasks,
        } if *p == project_id => Some(tasks.clone()),
        _ => None,
    })
    .await
}

/// Consume the scan the background review poll runs at launch (its first tick
/// fires immediately). Left unconsumed, it races the test's own first scan
/// and leaves an extra listing in the stream, so a later `next_scan` would
/// read the stale one instead of the scan it triggered.
async fn settle_launch_scan(rx: &mut UnboundedReceiver<ExecutorEvent>, project_id: uuid::Uuid) {
    next_scan(rx, project_id).await;
}

#[tokio::test]
async fn scan_records_when_each_pr_first_became_ready_and_never_moves_it() {
    let store = Store::open_in_memory().unwrap();
    let config = ProjectConfig {
        review_all_contributors: true,
        ..Default::default()
    };
    let project = Project::new("p", PathBuf::from("/tmp/review-ready-at"), config);
    store.upsert_project(&project).unwrap();
    let project_id = project.id;

    let (handle, mut rx) = spawn_executor(ExecutorConfig {
        store: store.clone(),
        providers: Arc::new(SimFactory),
        forge: Arc::new(SimForge),
        git: Arc::new(SimGit),
    });
    settle_launch_scan(&mut rx, project_id).await;

    // New tasks take the forge's ready time (the sim's staggered creation
    // dates), not the moment usine saw them.
    handle.send(ExecutorCommand::ScanReviews { project_id });
    let tasks = next_scan(&mut rx, project_id).await;
    assert_eq!(tasks.len(), 3);
    let day = 86_400_000;
    let age = |n: u64| {
        let t = tasks.iter().find(|t| t.pr_number == n).unwrap();
        t.created_at - t.ready_at.expect("ready_at resolved on discovery")
    };
    assert!((5 * day - 60_000..=5 * day + 60_000).contains(&age(101)));
    assert!((3 * day - 60_000..=3 * day + 60_000).contains(&age(103)));
    assert!(age(102) < day);

    // A task tracked before the field existed is backfilled by the next scan…
    let t101 = tasks.iter().find(|t| t.pr_number == 101).unwrap().id;
    store
        .mutate_review_task(t101, |t| {
            t.ready_at = None;
            Ok(())
        })
        .unwrap();
    handle.send(ExecutorCommand::ScanReviews { project_id });
    next_scan(&mut rx, project_id).await;
    let filled = store.get_review_task(t101).unwrap().ready_at;
    assert!(
        filled.is_some(),
        "the next scan backfills a missing ready time"
    );

    // …and a later scan leaves it alone even though the sim's clock moved on.
    tokio::time::sleep(Duration::from_millis(5)).await;
    handle.send(ExecutorCommand::ScanReviews { project_id });
    next_scan(&mut rx, project_id).await;
    assert_eq!(store.get_review_task(t101).unwrap().ready_at, filled);
}

/// SimForge whose first-ready lookup fails until `healthy` is set, then
/// reports a fixed ready time (later than the listing's creation date, as for
/// a PR that started as a draft).
struct FlakyReadyForge {
    healthy: std::sync::atomic::AtomicBool,
}

const DRAFT_READY_AT: i64 = 1_714_644_000_000;

#[async_trait::async_trait]
impl usine_core::Forge for FlakyReadyForge {
    async fn pr_ready_at(&self, _: &Path, _: u64) -> usine_core::Result<Option<i64>> {
        if self.healthy.load(std::sync::atomic::Ordering::SeqCst) {
            Ok(Some(DRAFT_READY_AT))
        } else {
            Err(usine_core::CoreError::other("gh: rate limited"))
        }
    }
    async fn create_pr(
        &self,
        r: &Path,
        t: &str,
        b: &str,
        base: &str,
        h: &str,
        rev: Option<&str>,
        d: bool,
    ) -> usine_core::Result<usine_core::PrInfo> {
        SimForge.create_pr(r, t, b, base, h, rev, d).await
    }
    async fn list_review_prs(
        &self,
        r: &Path,
        s: usine_core::ReviewScope,
    ) -> usine_core::Result<Vec<usine_core::PrSummary>> {
        SimForge.list_review_prs(r, s).await
    }
    async fn submit_review(
        &self,
        r: &Path,
        n: u64,
        e: usine_core::ReviewEvent,
        b: &str,
        c: &[usine_core::DraftComment],
        commit: Option<&str>,
    ) -> usine_core::Result<()> {
        SimForge.submit_review(r, n, e, b, c, commit).await
    }
    async fn list_reviewers(&self, r: &Path) -> usine_core::Result<Vec<String>> {
        SimForge.list_reviewers(r).await
    }
    async fn mark_ready(&self, r: &Path, n: u64) -> usine_core::Result<()> {
        SimForge.mark_ready(r, n).await
    }
    async fn merge(&self, r: &Path, n: u64) -> usine_core::Result<()> {
        SimForge.merge(r, n).await
    }
    async fn is_merged(&self, r: &Path, n: u64) -> usine_core::Result<bool> {
        SimForge.is_merged(r, n).await
    }
    async fn merge_status(&self, r: &Path, n: u64) -> usine_core::Result<usine_core::Mergeable> {
        SimForge.merge_status(r, n).await
    }
    async fn delete_remote_branch(&self, r: &Path, b: &str) -> usine_core::Result<()> {
        SimForge.delete_remote_branch(r, b).await
    }
    async fn fetch_comments(
        &self,
        r: &Path,
        n: u64,
    ) -> usine_core::Result<Vec<usine_core::ReviewComment>> {
        SimForge.fetch_comments(r, n).await
    }
    async fn list_submitted_reviews(
        &self,
        r: &Path,
        n: u64,
    ) -> usine_core::Result<Vec<usine_core::ReviewSummary>> {
        SimForge.list_submitted_reviews(r, n).await
    }
    async fn reply_to_comment(&self, r: &Path, n: u64, c: u64, b: &str) -> usine_core::Result<()> {
        SimForge.reply_to_comment(r, n, c, b).await
    }
    async fn resolve_threads(&self, r: &Path, n: u64, ids: &[u64]) -> usine_core::Result<usize> {
        SimForge.resolve_threads(r, n, ids).await
    }
    async fn list_threads(
        &self,
        r: &Path,
        n: u64,
    ) -> usine_core::Result<Vec<usine_core::ReviewThread>> {
        SimForge.list_threads(r, n).await
    }
}

#[tokio::test]
async fn a_failed_ready_lookup_stores_nothing_and_the_next_scan_retries() {
    let store = Store::open_in_memory().unwrap();
    let config = ProjectConfig {
        review_contributors: vec!["octocat".into()],
        ..Default::default()
    };
    let project = Project::new("p", PathBuf::from("/tmp/review-ready-flaky"), config);
    store.upsert_project(&project).unwrap();
    let project_id = project.id;
    let forge = Arc::new(FlakyReadyForge {
        healthy: false.into(),
    });

    let (handle, mut rx) = spawn_executor(ExecutorConfig {
        store: store.clone(),
        providers: Arc::new(SimFactory),
        forge: forge.clone(),
        git: Arc::new(SimGit),
    });
    settle_launch_scan(&mut rx, project_id).await;

    // The lookup fails: no creation-date stand-in is stored for good.
    handle.send(ExecutorCommand::ScanReviews { project_id });
    let tasks = next_scan(&mut rx, project_id).await;
    assert!(!tasks.is_empty());
    assert!(tasks.iter().all(|t| t.ready_at.is_none()), "{tasks:?}");

    // Once the forge answers, the next scan records its draft-aware time.
    forge
        .healthy
        .store(true, std::sync::atomic::Ordering::SeqCst);
    handle.send(ExecutorCommand::ScanReviews { project_id });
    let tasks = next_scan(&mut rx, project_id).await;
    assert!(
        tasks.iter().all(|t| t.ready_at == Some(DRAFT_READY_AT)),
        "{tasks:?}"
    );
}

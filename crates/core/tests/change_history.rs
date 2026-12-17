//! Change-request and Agent Chat question runs start a fresh conversation, so
//! the card's earlier exchanges (answered questions, earlier change requests —
//! `card.qa_log`) ride in their prompts. Without this, "switch to the channel
//! approach we discussed" reached an agent that had never seen the discussion.
//!
//! The current request must never be listed back as an "earlier" exchange —
//! neither on its first launch nor when a faulted run is retried.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::channel::mpsc::UnboundedReceiver;
use futures::StreamExt;
use usine_core::{
    spawn_executor, AgentProvider, Card, CardConfig, CardState, CoreError, ExecutorCommand,
    ExecutorConfig, ExecutorEvent, ExecutorEventKind, PrInfo, PrReviewSub, Project, ProjectConfig,
    Provider, ProviderFactory, Result, ReviewSub, RunConfig, RunHandle, RunMode, SimFactory,
    SimForge, SimGit, Store,
};
use uuid::Uuid;

type Prompts = Arc<Mutex<Vec<(RunMode, String)>>>;

/// Records every launched run's `(mode, full prompt)`; fails the next launch
/// when `fail_next` is armed.
struct Spy {
    inner: Arc<dyn AgentProvider>,
    prompts: Prompts,
    fail_next: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl AgentProvider for Spy {
    fn provider(&self) -> Provider {
        self.inner.provider()
    }
    fn interactive(&self) -> bool {
        self.inner.interactive()
    }
    async fn start(&self, cfg: RunConfig) -> Result<RunHandle> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(CoreError::other("simulated launch failure"));
        }
        self.prompts
            .lock()
            .unwrap()
            .push((cfg.mode, cfg.full_prompt()));
        self.inner.start(cfg).await
    }
}

#[derive(Clone)]
struct SpyFactory {
    prompts: Prompts,
    fail_next: Arc<AtomicBool>,
}

impl ProviderFactory for SpyFactory {
    fn make(&self, provider: Provider) -> Arc<dyn AgentProvider> {
        Arc::new(Spy {
            inner: SimFactory.make(provider),
            prompts: self.prompts.clone(),
            fail_next: self.fail_next.clone(),
        })
    }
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

async fn wait_for_state(
    rx: &mut UnboundedReceiver<ExecutorEvent>,
    card_id: Uuid,
    want: impl Fn(&CardState) -> bool,
) {
    wait_for(rx, |e| match &e.kind {
        ExecutorEventKind::CardUpdated(c) if c.id == card_id && want(&c.state) => Some(()),
        _ => None,
    })
    .await
}

/// The card's exclusive claim is released after a failing command's own
/// `CardUpdated`; wait for it so a follow-up command isn't dropped.
/// (Not for a run that parks normally — that happens outside the claim.)
async fn wait_until_idle(rx: &mut UnboundedReceiver<ExecutorEvent>, card_id: Uuid) {
    wait_for(rx, |e| match &e.kind {
        ExecutorEventKind::CardBusy { busy: false } if e.card_id == card_id => Some(()),
        _ => None,
    })
    .await
}

fn at_gate(s: &CardState) -> bool {
    matches!(s, CardState::AwaitingReview(ReviewSub::ReadyForReview))
}

/// A card driven through its first implement run to the manual review gate.
async fn card_at_gate(
    dir: &str,
) -> (
    Store,
    Uuid,
    usine_core::ExecutorHandle,
    UnboundedReceiver<ExecutorEvent>,
    SpyFactory,
) {
    let store = Store::open_in_memory().unwrap();
    let project = Project::new("p", PathBuf::from(dir), ProjectConfig::default());
    store.upsert_project(&project).unwrap();
    let card = Card::new(project.id, "c", "Do the thing.", CardConfig::default());
    let card_id = card.id;
    store.upsert_card(&card).unwrap();
    store.set_skip_plan(card_id, true).unwrap();
    store.set_auto_review(card_id, false).unwrap();
    let factory = SpyFactory {
        prompts: Arc::new(Mutex::new(Vec::new())),
        fail_next: Arc::new(AtomicBool::new(false)),
    };
    let (handle, mut rx) = spawn_executor(ExecutorConfig {
        store: store.clone(),
        providers: Arc::new(factory.clone()),
        forge: Arc::new(SimForge),
        git: Arc::new(SimGit),
    });
    handle.send(ExecutorCommand::Start { card_id });
    wait_for_state(&mut rx, card_id, at_gate).await;
    (store, card_id, handle, rx, factory)
}

fn prompts_of(p: &Prompts, mode: RunMode) -> Vec<String> {
    p.lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| *m == mode)
        .map(|(_, s)| s.clone())
        .collect()
}

/// The "earlier exchanges" block of a prompt (up to the next blank line), or
/// "" when there is none.
fn history_block(prompt: &str) -> &str {
    match prompt.find("Earlier exchanges on this card") {
        Some(i) => {
            let rest = &prompt[i..];
            &rest[..rest.find("\n\n").unwrap_or(rest.len())]
        }
        None => "",
    }
}

#[tokio::test]
async fn a_second_change_request_sees_the_first() {
    let (_store, card_id, handle, mut rx, spy) = card_at_gate("/tmp/change-history-two").await;

    for fb in [
        "Use a mutex here.",
        "Switch to the channel approach instead.",
    ] {
        handle.send(ExecutorCommand::ReviseImplementation {
            card_id,
            feedback: fb.into(),
        });
        wait_for_state(&mut rx, card_id, |s| {
            matches!(s, CardState::Implementing(_))
        })
        .await;
        wait_for_state(&mut rx, card_id, at_gate).await;
    }

    let implement = prompts_of(&spy.prompts, RunMode::Implement);
    assert_eq!(implement.len(), 3, "first run + two change runs");
    assert_eq!(
        history_block(&implement[1]),
        "",
        "the first change has no earlier exchanges — and doesn't list itself:\n{}",
        implement[1]
    );
    let block = history_block(&implement[2]);
    assert!(
        block.contains("- Requested change: Use a mutex here."),
        "the second change run sees the first request:\n{}",
        implement[2]
    );
    assert!(
        !block.contains("channel approach"),
        "the current request is not an earlier exchange:\n{block}"
    );
    assert!(implement[2].contains("Switch to the channel approach instead."));
}

#[tokio::test]
async fn a_question_sees_earlier_answers_and_change_requests() {
    let (_store, card_id, handle, mut rx, spy) = card_at_gate("/tmp/change-history-q").await;

    handle.send(ExecutorCommand::ReviseImplementation {
        card_id,
        feedback: "Use a mutex here.".into(),
    });
    wait_for_state(&mut rx, card_id, |s| {
        matches!(s, CardState::Implementing(_))
    })
    .await;
    wait_for_state(&mut rx, card_id, at_gate).await;

    for q in ["why the mutex?", "and what about a channel?"] {
        handle.send(ExecutorCommand::AskQuestion {
            card_id,
            question: q.into(),
        });
        wait_for(&mut rx, |e| match &e.kind {
            ExecutorEventKind::AnswersUpdated { answers }
                if answers.exchanges.last().is_some_and(|x| x.question == q) =>
            {
                Some(())
            }
            _ => None,
        })
        .await;
    }

    let questions = prompts_of(&spy.prompts, RunMode::Question);
    assert_eq!(questions.len(), 2);
    let first = history_block(&questions[0]);
    assert!(
        first.contains("- Requested change: Use a mutex here."),
        "{first}"
    );
    assert!(!first.contains("Q: "), "no answered question yet:\n{first}");
    let second = history_block(&questions[1]);
    assert!(
        second.contains("- Q: why the mutex?\n  A: "),
        "the second question sees the first exchange:\n{}",
        questions[1]
    );
    assert!(!second.contains("what about a channel"), "{second}");
}

#[tokio::test]
async fn a_retried_change_run_does_not_list_its_own_request() {
    let (store, card_id, handle, mut rx, spy) = card_at_gate("/tmp/change-history-retry").await;

    handle.send(ExecutorCommand::ReviseImplementation {
        card_id,
        feedback: "Use a mutex here.".into(),
    });
    wait_for_state(&mut rx, card_id, at_gate).await;

    spy.fail_next.store(true, Ordering::SeqCst);
    handle.send(ExecutorCommand::ReviseImplementation {
        card_id,
        feedback: "Now use a channel.".into(),
    });
    wait_for_state(&mut rx, card_id, |s| matches!(s, CardState::Failed { .. })).await;
    wait_until_idle(&mut rx, card_id).await;

    handle.send(ExecutorCommand::Retry { card_id });
    wait_for_state(&mut rx, card_id, at_gate).await;

    let implement = prompts_of(&spy.prompts, RunMode::Implement);
    let retried = implement.last().unwrap();
    assert!(retried.contains("Now use a channel."), "{retried}");
    let block = history_block(retried);
    assert!(
        block.contains("- Requested change: Use a mutex here."),
        "{retried}"
    );
    assert!(
        !block.contains("Now use a channel."),
        "the retried request isn't listed as an earlier exchange:\n{retried}"
    );
    assert_eq!(
        store
            .get_card(card_id)
            .unwrap()
            .qa_log
            .iter()
            .filter(|e| e.contains("Now use a channel."))
            .count(),
        1,
        "the retry doesn't log the request twice"
    );
}

#[tokio::test]
async fn a_post_pr_change_sees_earlier_exchanges_but_not_itself() {
    let store = Store::open_in_memory().unwrap();
    let project = Project::new(
        "p",
        PathBuf::from("/tmp/change-history-post-pr"),
        ProjectConfig::default(),
    );
    store.upsert_project(&project).unwrap();
    let mut card = Card::new(project.id, "c", "Do the thing.", CardConfig::default());
    card.state = CardState::ReadyToMerge;
    card.branch = Some("feat/thing".into());
    card.pr = Some(PrInfo {
        number: 7,
        url: "https://github.com/example/repo/pull/7".into(),
        title: "t".into(),
        state: "open".into(),
        reviewer: None,
        reviewer_recorded: true,
    });
    card.qa_log = vec!["Q: why the mutex?\nA: contention is low".into()];
    let card_id = card.id;
    store.upsert_card(&card).unwrap();

    let spy = SpyFactory {
        prompts: Arc::new(Mutex::new(Vec::new())),
        fail_next: Arc::new(AtomicBool::new(false)),
    };
    let (handle, mut rx) = spawn_executor(ExecutorConfig {
        store: store.clone(),
        providers: Arc::new(spy.clone()),
        forge: Arc::new(SimForge),
        git: Arc::new(SimGit),
    });
    handle.send(ExecutorCommand::RequestPostPrChange {
        card_id,
        feedback: "Switch to a channel.".into(),
    });
    wait_for_state(&mut rx, card_id, |s| {
        matches!(s, CardState::PrReview(PrReviewSub::ApplyingFixes))
    })
    .await;
    wait_for_state(&mut rx, card_id, |s| {
        matches!(
            s,
            CardState::ReadyToMerge | CardState::PrReview(PrReviewSub::Idle)
        )
    })
    .await;

    let fixes = prompts_of(&spy.prompts, RunMode::ApplyFixes);
    let prompt = fixes.first().expect("the change ran as a fix run");
    let block = history_block(prompt);
    assert!(
        block.contains("- Q: why the mutex?\n  A: contention is low"),
        "{prompt}"
    );
    assert!(!block.contains("Switch to a channel."), "{block}");
    assert!(prompt.contains("Switch to a channel."));
}

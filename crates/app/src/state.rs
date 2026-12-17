//! `AppState`: the reactive bridge between the core executor and the Dioxus UI.
//!
//! It is `Copy` (every field is a `Signal`, including the non-`Copy` backend and
//! the event receiver, which live inside signals) so it can be captured freely
//! in event handlers. A single reducer ([`AppState::apply_event`]) is the one
//! place executor events mutate signals, keeping re-renders predictable.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use dioxus::prelude::*;
use futures::channel::mpsc::UnboundedReceiver;
use usine_core::{
    spawn_executor_with_forges, AdoptProbe, AppSettings, Card, CardAnswers, CardState, Change,
    ClaudeBilling, DesignSub, DiffState, DirtyAction, ExecutorCommand, ExecutorConfig,
    ExecutorEvent, ExecutorEventKind, ExecutorHandle, FixItem, FixOutcome, FixReport, ForgeKind,
    ForgeRegistry, GitOps, Handoff, OpenPr, Outcome, PrInfo, PreviewStatus, PreviewUrl, Project,
    ProjectConfig, Provider, ProviderFactory, QueuedTarget, RealFactory, RealGit, ReviewStatus,
    ReviewSub, ReviewTask, RunSub, Session, SessionStatus, Severity, SimFactory, SimForge, SimGit,
    Store, StoreHealth, TestItem, UsageSnapshot,
};
use uuid::Uuid;

use crate::toast::push_toast;

/// Message stamped on runs interrupted by an app restart. The "Interrupted"
/// prefix is what the UI keys on to label the recovery button "Resume".
pub(crate) const INTERRUPTED_MSG: &str =
    "Interrupted — the app closed while this run was active. Resume to continue.";

/// Which view is selected in the sidebar.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SelectedView {
    Global,
    Project(Uuid),
    /// The one-off sessions list (ad-hoc agent chats in any folder).
    Sessions,
}

/// Whether the board shows the normal card lanes or the PR-review lanes. Review
/// mode is per-project and entered from the sidebar's review icon.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BoardMode {
    Normal,
    Review,
}

/// The non-`Copy` executor handle, parked inside a `Signal` so `AppState` stays
/// `Copy`. The UI never holds the `Store` directly — all reads are seeded into
/// signals at startup and all writes go through the executor.
#[derive(Clone)]
struct Backend {
    exec: ExecutorHandle,
    /// Read-only health of the store the executor owns — for the "database
    /// writes are failing" banner. Cannot read or write any data.
    db_health: StoreHealth,
}

#[derive(Clone, Copy)]
pub struct AppState {
    backend: Signal<Backend>,
    pub projects: Signal<Vec<Project>>,
    pub cards: Signal<Vec<Card>>,
    pub settings: Signal<AppSettings>,
    pub selected_view: Signal<SelectedView>,
    /// Normal card board vs. the PR-review board (per selected project).
    pub board_mode: Signal<BoardMode>,
    pub selected_card: Signal<Option<Uuid>>,
    /// The review task open in the detail panel while the review board is up —
    /// the review-mode counterpart of `selected_card`.
    pub selected_review: Signal<Option<Uuid>>,
    pub transcripts: Signal<HashMap<Uuid, Vec<(i64, String)>>>,
    /// Ids whose persisted transcript has been read back this session. Kept
    /// apart from `transcripts` because a live run's streamed lines create an
    /// entry there without the earlier sessions' history ever being loaded —
    /// only a `TranscriptLoaded` event marks an id here.
    pub transcripts_loaded: Signal<HashSet<Uuid>>,
    /// Per-project reviewer candidates (GitHub logins), fetched lazily on demand.
    pub reviewers: Signal<HashMap<Uuid, Vec<String>>>,
    /// Per-project logins with an open PR, fetched alongside `reviewers`. These
    /// are what surface fork contributors, who are never collaborators.
    pub pr_authors: Signal<HashMap<Uuid, Vec<String>>>,
    /// Per-project adoptable branches (local + remote, minus base/usine/card
    /// refs), fetched when the adopt dialog opens. In-memory only.
    pub adopt_sources: Signal<HashMap<Uuid, Vec<String>>>,
    /// Per-project adoptable open PRs (same-repo, targeting the base, not a
    /// card's), fetched with `adopt_sources`. In-memory only.
    pub adopt_prs: Signal<HashMap<Uuid, Vec<OpenPr>>>,
    /// The latest adopt-probe result per project. The dialog matches the
    /// probe's `source_ref` against its current pick, so a stale response for a
    /// previously picked branch is ignored. In-memory only.
    pub adopt_probes: Signal<HashMap<Uuid, AdoptProbe>>,
    /// Per-project PR-review tasks (other contributors' PRs), seeded at startup
    /// and kept in sync via `ReviewTasksUpdated`/`ReviewTaskUpdated` events.
    pub review_tasks: Signal<HashMap<Uuid, Vec<ReviewTask>>>,
    /// Per-card "skip plan" flags, seeded from the store at startup and kept in
    /// sync via `SkipPlanChanged` events — so the UI never reads the store.
    pub skip_plans: Signal<HashMap<Uuid, bool>>,
    /// Per-card auto-review flags (true = the self-review auto-starts when the
    /// implementation finishes; on by default), seeded from the store at startup
    /// and kept in sync via `AutoReviewChanged` events.
    pub auto_reviews: Signal<HashMap<Uuid, bool>>,
    /// Per-card attached image paths (Claude-only), seeded at startup and kept in
    /// sync via `AttachmentsChanged` events.
    pub attachments: Signal<HashMap<Uuid, Vec<PathBuf>>>,
    /// Per-card fixes recap, seeded at startup and updated via `RecapUpdated`.
    pub review_recaps: Signal<HashMap<Uuid, String>>,
    /// Per-card progress of an update parked on a question, seeded at startup
    /// and updated via `UpdateProgress` (empty removes the entry).
    pub update_progress: Signal<HashMap<Uuid, String>>,
    /// Per-card fix-run report — the findings the last fix run was asked to
    /// address joined to the outcomes it reported. Seeded at startup and updated
    /// via `FixReportUpdated` (an empty report removes the entry).
    pub fix_reports: Signal<HashMap<Uuid, FixReport>>,
    /// Per-card Agent Chat log — every question asked and its prose answer,
    /// oldest first — seeded at startup and updated via `AnswersUpdated` (an
    /// empty log removes the entry).
    pub answers: Signal<HashMap<Uuid, CardAnswers>>,
    /// Per-card implementation hand-off — the recap, open questions, and testing
    /// checklist the implement run left for its reviewer. Seeded at startup and
    /// updated via `HandoffUpdated`.
    pub handoffs: Signal<HashMap<Uuid, Handoff>>,
    /// Per-card in-worktree preview state (status + clickable URLs), kept in sync
    /// via `PreviewUpdated` events. In-memory only — previews don't survive a
    /// restart (their processes don't either), so this starts empty each run.
    pub previews: Signal<HashMap<Uuid, (PreviewStatus, Vec<PreviewUrl>)>>,
    /// Per-card (and per-review) computed diff, requested on demand via
    /// `ComputeDiff` / `ComputeReviewDiff` and updated via `DiffUpdated` events.
    /// A recompute's `Computing` doesn't replace a `Ready` entry — the cached
    /// diff stays readable and [`Self::diff_refreshing`] flags the recompute —
    /// see [`classify_diff_update`]. A review's entry is dropped when its fix
    /// diff base changes, since the id then names a different diff. In-memory
    /// only — refreshed each time the user opens the diff.
    pub diffs: Signal<HashMap<Uuid, DiffState>>,
    /// Ids whose `Ready` diff is on screen while a recompute is in flight.
    pub diff_refreshing: Signal<HashSet<Uuid>>,
    /// Cards with a lifecycle-advancing command in flight, kept in sync via
    /// `CardBusy` events. Those commands do their git/forge work before
    /// transitioning, so the card's own state can't show that anything is
    /// happening — this is what drives the spinner and the disabled actions in
    /// that window. In-memory only: nothing is in flight at startup.
    pub busy: Signal<HashSet<Uuid>>,
    /// The executor's run queue (cards/reviews waiting for a free concurrency
    /// slot), in order — index = place in line. Replaced wholesale via
    /// `RunQueueChanged` events. In-memory only: the queue doesn't survive a
    /// restart (interrupted-run recovery picks queued cards up as `Failed`).
    pub run_queue: Signal<Vec<QueuedTarget>>,
    /// The providers' account-level rate-limit usage (session/weekly windows),
    /// refreshed by the executor's background poll and rendered by the bottom
    /// usage bar. In-memory only — it's refetched shortly after launch.
    pub usage: Signal<UsageSnapshot>,
    /// The Claude API-credits fallback (key saved, plan blocked, spend),
    /// replaced wholesale by `BillingUpdated`. In-memory only.
    pub billing: Signal<ClaudeBilling>,
    /// One-off sessions by id, seeded at startup and kept in sync via
    /// `SessionUpdated` / `SessionDeleted`.
    pub sessions: Signal<HashMap<Uuid, Session>>,
    /// The session open in the detail panel while the Sessions view is up.
    pub selected_session: Signal<Option<Uuid>>,
    /// Whether the app window has focus — a session that ends while the user
    /// is looking at it neither notifies nor stays unread.
    pub window_focused: Signal<bool>,
    event_rx: Signal<Option<UnboundedReceiver<ExecutorEvent>>>,
}

impl AppState {
    /// Open the store, load data, spawn the executor, seed a demo project on
    /// first run. Runs once, inside the root `use_context_provider`.
    pub fn init() -> Self {
        let (store, persisted) = open_store();

        // First startup only (no settings record yet, real mode): default the
        // provider to whichever agent CLI is actually installed — Codex when it
        // is the sole one present, Claude otherwise. Persisted as soon as a CLI
        // is found, so it never overrides a later user choice; with none found
        // the Claude fallback stays unpersisted and detection re-runs next
        // launch. Demo mode uses simulated backends and must stay
        // deterministic.
        if !demo_mode() {
            let claude = usine_core::binary_on_path(Provider::Claude.binary());
            let codex = usine_core::binary_on_path(Provider::Codex.binary());
            match usine_core::seed_default_provider(&store, |p| match p {
                Provider::Claude => claude,
                Provider::Codex => codex,
            }) {
                Ok(Some(Provider::Codex)) => {
                    push_toast(Severity::Info, "Claude CLI not found — defaulting to Codex")
                }
                Ok(Some(Provider::Claude)) if !claude && !codex => push_toast(
                    Severity::Warning,
                    "No agent CLI found on PATH — install claude or codex",
                ),
                _ => {}
            }
        }

        let settings = store.settings().unwrap_or_default();

        // Seed the sample board only in demo mode; real mode starts empty.
        if demo_mode() && store.list_projects().map(|p| p.is_empty()).unwrap_or(false) {
            if let Err(e) = seed_demo(&store, &settings) {
                push_toast(Severity::Warning, format!("could not seed demo data: {e}"));
            }
        }

        // Startup reconciliation lives in core (testable; the view stays thin):
        // sync each project's base branch with its repo, and mark any run left
        // "running" by a crash as interrupted so the user can resume it. Demo
        // mode keeps its intentional fakes (running cards, default branches).
        if !demo_mode() {
            let _ = usine_core::sync_base_branches(&store);
            let _ = usine_core::reconcile_interrupted_runs(&store, INTERRUPTED_MSG);
            let _ = usine_core::reconcile_interrupted_reviews(&store, INTERRUPTED_MSG);
            // Detached, unlike the reconciliations above: this one shells out to
            // Docker once per stranded stack, so a slow — or wedged — daemon
            // would otherwise hold the board off the screen for as long as it
            // takes. Nothing on screen depends on the result, and the stacks it
            // reclaims have already been stranded for however long, so finishing
            // a few seconds after launch is soon enough.
            std::thread::spawn(usine_core::reconcile_orphaned_worktree_stacks);
            let _ = usine_core::reconcile_interrupted_sessions(&store, INTERRUPTED_MSG);
        }
        if demo_mode() && store.list_sessions().map(|s| s.is_empty()).unwrap_or(false) {
            if let Err(e) = seed_demo_sessions(&store, &settings) {
                push_toast(
                    Severity::Warning,
                    format!("could not seed demo sessions: {e}"),
                );
            }
        }
        let _ = usine_core::auto_archive_stale_sessions(&store, usine_core::now_millis());

        // Rewrite stored records into canonical form so ones written before newer
        // `#[serde(default)]` fields (or the Cost change) round-trip — otherwise
        // native_db rejects the next edit/delete of them with IncorrectInputData.
        store.canonicalize_records();
        // After canonicalizing: edits of records predating newer fields fail.
        if let Err(e) = usine_core::repair_session_costs(&store) {
            tracing::warn!("could not repair session costs: {e}");
        }
        if !demo_mode() {
            // Files staged in a new-session dialog that never got to clean up
            // (a crash, a force quit).
            let _ = usine_core::sweep_orphan_attachments(&store);
        }

        let projects = store.list_projects().unwrap_or_default();
        let cards = store.list_cards().unwrap_or_default();
        let skip_plans = store.skip_plan_flags().unwrap_or_default();
        let auto_reviews = store.auto_review_flags().unwrap_or_default();
        let attachments = store.all_attachments().unwrap_or_default();
        let review_recaps = store.all_review_recaps().unwrap_or_default();
        let update_progress = store.all_update_progress().unwrap_or_default();
        let fix_reports = store.all_fix_reports().unwrap_or_default();
        let answers = store.all_answers().unwrap_or_default();
        let sessions: HashMap<Uuid, Session> = store
            .list_sessions()
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.id, s))
            .collect();
        let handoffs = store.all_handoffs().unwrap_or_default();
        // Group persisted review tasks by project for the review board.
        let mut review_tasks: HashMap<Uuid, Vec<ReviewTask>> = HashMap::new();
        for t in store.list_review_tasks().unwrap_or_default() {
            review_tasks.entry(t.project_id).or_default().push(t);
        }
        // Unsent drafts from the last run, minus those whose card, review or
        // session is gone.
        if let Ok(saved) = store.ui_drafts() {
            crate::ui::drafts::load(saved, |id| {
                cards.iter().any(|c| c.id == id)
                    || sessions.contains_key(&id)
                    || review_tasks.values().flatten().any(|t| t.id == id)
            });
        }

        let (providers, forges, git) = backends();
        // The MCP server needs its own handle, taken before the store moves
        // into the executor. Skipped on the in-memory fallback: serving off it
        // would answer with a board nothing can ever write to, and in the
        // locked-database case the instance that *holds* the file is the one
        // that should own the socket.
        #[cfg(all(feature = "mcp", unix))]
        let store_for_mcp = persisted.then(|| store.clone());
        #[cfg(not(all(feature = "mcp", unix)))]
        let _ = persisted;
        let db_health = store.health_probe();
        // The executor takes the store; the UI keeps no handle of its own.
        let (exec, rx) = spawn_executor_with_forges(
            ExecutorConfig {
                store,
                providers,
                forge: forges.default_forge(),
                git,
            },
            forges,
        );
        // Local MCP surface over the board: read projects/cards/plans, create
        // projects/cards — nothing that starts an agent. Own thread and
        // runtime; compiled out with `--no-default-features`.
        #[cfg(all(feature = "mcp", unix))]
        if let Some(store) = store_for_mcp {
            usine_core::mcp::spawn(store, exec.command_sender(), demo_mode());
        }
        if demo_mode() {
            push_toast(
                Severity::Info,
                "Demo mode — agents & code hosts are simulated",
            );
        }

        AppState {
            backend: Signal::new(Backend { exec, db_health }),
            projects: Signal::new(projects),
            cards: Signal::new(cards),
            settings: Signal::new(settings),
            selected_view: Signal::new(SelectedView::Global),
            board_mode: Signal::new(BoardMode::Normal),
            selected_card: Signal::new(None),
            selected_review: Signal::new(None),
            transcripts: Signal::new(HashMap::new()),
            transcripts_loaded: Signal::new(HashSet::new()),
            reviewers: Signal::new(HashMap::new()),
            pr_authors: Signal::new(HashMap::new()),
            adopt_sources: Signal::new(HashMap::new()),
            adopt_prs: Signal::new(HashMap::new()),
            adopt_probes: Signal::new(HashMap::new()),
            review_tasks: Signal::new(review_tasks),
            skip_plans: Signal::new(skip_plans),
            auto_reviews: Signal::new(auto_reviews),
            attachments: Signal::new(attachments),
            review_recaps: Signal::new(review_recaps),
            update_progress: Signal::new(update_progress),
            fix_reports: Signal::new(fix_reports),
            answers: Signal::new(answers),
            handoffs: Signal::new(handoffs),
            previews: Signal::new(HashMap::new()),
            diffs: Signal::new(HashMap::new()),
            diff_refreshing: Signal::new(HashSet::new()),
            busy: Signal::new(HashSet::new()),
            run_queue: Signal::new(Vec::new()),
            usage: Signal::new(UsageSnapshot::default()),
            billing: Signal::new(ClaudeBilling::default()),
            sessions: Signal::new(sessions),
            selected_session: Signal::new(None),
            window_focused: Signal::new(true),
            event_rx: Signal::new(Some(rx)),
        }
    }

    pub fn send(&self, cmd: ExecutorCommand) {
        // The stress checks click real send buttons on a synthetic card the
        // executor has never heard of; keep those commands out of it.
        #[cfg(debug_assertions)]
        if crate::stress::swallowing_sends() {
            return;
        }
        self.backend.read().exec.send(cmd);
    }

    /// `(healthy, cause)` of the store; see [`StoreHealth::health`].
    pub fn db_health(&self) -> (bool, Option<String>) {
        self.backend.peek().db_health.health()
    }

    /// An owned clone of the executor handle, for callers that must run *without*
    /// touching signals — notably the window-close cleanup hook, which fires as
    /// the Dioxus runtime tears down (reading a signal then could panic).
    pub fn executor_handle(&self) -> ExecutorHandle {
        self.backend.read().exec.clone()
    }

    pub fn select_card(&self, id: Option<Uuid>) {
        let mut sc = self.selected_card;
        sc.set(id);
        // Opening a card — however it happens — reads its waiting answer.
        if let Some(id) = id {
            self.mark_answers_read(id);
        }
    }

    /// Back to the card board. The card panel shows again for a selection the
    /// review board kept, so an answer that landed meanwhile is now read.
    fn show_normal_board(&self) {
        let mut bm = self.board_mode;
        bm.set(BoardMode::Normal);
        if let Some(id) = *self.selected_card.peek() {
            self.mark_answers_read(id);
        }
    }

    /// Clear a card's unread-answer flag: locally first, so the board button
    /// disappears on the same click, then in the store. A no-op (no command
    /// sent) when nothing is unread.
    fn mark_answers_read(&self, id: Uuid) {
        let unread = self.answers.peek().get(&id).is_some_and(|l| l.unread);
        if !unread {
            return;
        }
        let mut answers = self.answers;
        if let Some(log) = answers.write().get_mut(&id) {
            log.unread = false;
        }
        self.send(ExecutorCommand::MarkAnswersRead { card_id: id });
    }

    pub fn select_review(&self, id: Option<Uuid>) {
        let mut sr = self.selected_review;
        sr.set(id);
    }

    pub fn select_view(&self, view: SelectedView) {
        let mut sv = self.selected_view;
        sv.set(view);
        // Navigating always returns to the normal card board; review mode is
        // entered explicitly via the sidebar review icon.
        self.show_normal_board();
        self.select_review(None);
    }

    /// Take the executor event receiver (once) so the root can drain it.
    pub fn take_event_rx(&self) -> Option<UnboundedReceiver<ExecutorEvent>> {
        let mut rx = self.event_rx;
        let taken = rx.write().take();
        taken
    }

    /// The single place executor events mutate UI signals.
    pub fn apply_event(&self, evt: ExecutorEvent) {
        match evt.kind {
            ExecutorEventKind::CardUpdated(card) => {
                let card = *card;
                // Drop drafts that can no longer be sent: the PR form once the
                // PR exists, everything once the card is finished.
                match card.state {
                    CardState::Done | CardState::MergedWithoutReview { .. } => {
                        crate::ui::drafts::forget_owner(card.id)
                    }
                    CardState::PrReview(_) | CardState::ReadyToMerge => {
                        crate::ui::drafts::forget_prefix(card.id, "pr.")
                    }
                    _ => {}
                }
                let mut cards = self.cards;
                let mut list = cards.write();
                match list.iter_mut().find(|c| c.id == card.id) {
                    Some(existing) => *existing = card,
                    None => list.push(card),
                }
            }
            ExecutorEventKind::CardRemoved => {
                let id = evt.card_id;
                let mut cards = self.cards;
                cards.write().retain(|c| c.id != id);
                let mut transcripts = self.transcripts;
                transcripts.write().remove(&id);
                let mut loaded = self.transcripts_loaded;
                loaded.write().remove(&id);
                let mut attachments = self.attachments;
                attachments.write().remove(&id);
                let mut answers = self.answers;
                answers.write().remove(&id);
                crate::ui::drafts::forget_owner(id);
                if *self.selected_card.read() == Some(id) {
                    let mut selected = self.selected_card;
                    selected.set(None);
                }
            }
            ExecutorEventKind::ProjectUpserted(project) => {
                let project = *project;
                let mut projects = self.projects;
                let mut list = projects.write();
                match list.iter_mut().find(|p| p.id == project.id) {
                    Some(existing) => *existing = project,
                    None => list.push(project),
                }
            }
            ExecutorEventKind::ProjectRemoved { project_id } => {
                let mut projects = self.projects;
                projects.write().retain(|p| p.id != project_id);
                let mut cards = self.cards;
                // The removed cards' drafts go with them — collect their ids
                // before the retain drops them.
                let removed: Vec<Uuid> = cards
                    .read()
                    .iter()
                    .filter(|c| c.project_id == project_id)
                    .map(|c| c.id)
                    .collect();
                cards.write().retain(|c| c.project_id != project_id);
                for id in removed {
                    crate::ui::drafts::forget_owner(id);
                }
                // The project's review tasks go too, drafts included.
                let mut rt = self.review_tasks;
                if let Some(tasks) = rt.write().remove(&project_id) {
                    for t in tasks {
                        crate::ui::drafts::forget_owner(t.id);
                    }
                }
                // Copy the id out first (same borrow rule as below).
                let selected_review = *self.selected_review.read();
                if let Some(rid) = selected_review {
                    if self.review_task(rid).is_none() {
                        self.select_review(None);
                    }
                }
                // Fall back to the global view if we were viewing this project.
                if matches!(*self.selected_view.read(), SelectedView::Project(pid) if pid == project_id)
                {
                    let mut view = self.selected_view;
                    view.set(SelectedView::Global);
                }
                // Clear the detail selection if its card went with the project.
                // Copy the id out first: an `if let` scrutinee keeps the read
                // guard alive through the body, which writes the same signal.
                let selected_id = *self.selected_card.read();
                if let Some(cid) = selected_id {
                    if !self.cards.read().iter().any(|c| c.id == cid) {
                        let mut selected = self.selected_card;
                        selected.set(None);
                    }
                }
            }
            ExecutorEventKind::SettingsUpdated(settings) => {
                let mut s = self.settings;
                s.set(*settings);
            }
            ExecutorEventKind::SkipPlanChanged { skip } => {
                let id = evt.card_id;
                let mut skip_plans = self.skip_plans;
                skip_plans.write().insert(id, skip);
            }
            ExecutorEventKind::AutoReviewChanged { auto } => {
                let id = evt.card_id;
                let mut auto_reviews = self.auto_reviews;
                auto_reviews.write().insert(id, auto);
            }
            ExecutorEventKind::RunQueueChanged { entries } => {
                let mut queue = self.run_queue;
                queue.set(entries);
            }
            ExecutorEventKind::CardBusy { busy } => {
                let id = evt.card_id;
                let mut cards_busy = self.busy;
                if busy {
                    cards_busy.write().insert(id);
                } else {
                    cards_busy.write().remove(&id);
                }
            }
            ExecutorEventKind::AttachmentsChanged { paths } => {
                let id = evt.card_id;
                let mut attachments = self.attachments;
                attachments.write().insert(id, paths);
            }
            ExecutorEventKind::Transcript { ts, line } => {
                let mut transcripts = self.transcripts;
                transcripts
                    .write()
                    .entry(evt.card_id)
                    .or_default()
                    .push((ts, line));
            }
            ExecutorEventKind::TranscriptLoaded { lines } => {
                let mut transcripts = self.transcripts;
                let mut map = transcripts.write();
                merge_loaded_transcript(map.entry(evt.card_id).or_default(), lines);
                drop(map);
                let mut loaded = self.transcripts_loaded;
                loaded.write().insert(evt.card_id);
            }
            ExecutorEventKind::TranscriptCleared => {
                // Nothing is left on disk to load.
                let mut transcripts = self.transcripts;
                transcripts.write().insert(evt.card_id, Vec::new());
                let mut loaded = self.transcripts_loaded;
                loaded.write().insert(evt.card_id);
            }
            ExecutorEventKind::Reviewers { project_id, logins } => {
                let mut reviewers = self.reviewers;
                reviewers.write().insert(project_id, logins);
            }
            ExecutorEventKind::PrAuthors { project_id, logins } => {
                let mut authors = self.pr_authors;
                authors.write().insert(project_id, logins);
            }
            ExecutorEventKind::AdoptSources {
                project_id,
                refs,
                prs,
            } => {
                let mut sources = self.adopt_sources;
                sources.write().insert(project_id, refs);
                let mut adopt_prs = self.adopt_prs;
                adopt_prs.write().insert(project_id, prs);
            }
            ExecutorEventKind::AdoptProbe { project_id, probe } => {
                let mut probes = self.adopt_probes;
                probes.write().insert(project_id, probe);
            }
            ExecutorEventKind::ReviewTasksUpdated { project_id, tasks } => {
                let mut rt = self.review_tasks;
                // Tasks a rescan or dismissal dropped take their drafts
                // (e.g. "review.guidance") with them.
                let dropped: Vec<Uuid> = rt
                    .read()
                    .get(&project_id)
                    .map(|old| {
                        old.iter()
                            .filter(|t| !tasks.iter().any(|n| n.id == t.id))
                            .map(|t| t.id)
                            .collect()
                    })
                    .unwrap_or_default();
                for id in dropped {
                    crate::ui::drafts::forget_owner(id);
                }
                let rebased: Vec<Uuid> = rt
                    .read()
                    .get(&project_id)
                    .map(|old| {
                        tasks
                            .iter()
                            .filter(|n| {
                                old.iter()
                                    .find(|o| o.id == n.id)
                                    .is_some_and(|o| diff_base_changed(&o.status, &n.status))
                            })
                            .map(|n| n.id)
                            .collect()
                    })
                    .unwrap_or_default();
                for id in rebased {
                    self.forget_diff(id);
                }
                rt.write().insert(project_id, tasks);
                // A rescan or a dismissal can drop the task the panel is showing.
                // Copy the id out first: an `if let` scrutinee keeps the read
                // guard alive through the body, and `select_review` writes the
                // same signal (AlreadyBorrowed panic otherwise).
                let selected = *self.selected_review.read();
                if let Some(id) = selected {
                    if self.review_task(id).is_none() {
                        self.select_review(None);
                    }
                }
            }
            ExecutorEventKind::ReviewTaskUpdated(task) => {
                let task = *task;
                let rebased = self
                    .review_task(task.id)
                    .is_some_and(|old| diff_base_changed(&old.status, &task.status));
                if rebased {
                    self.forget_diff(task.id);
                }
                let id = task.id;
                let validating = matches!(task.status, ReviewStatus::AwaitingValidation { .. });
                {
                    let mut rt = self.review_tasks;
                    let mut map = rt.write();
                    let list = map.entry(task.project_id).or_default();
                    match list.iter_mut().find(|t| t.id == task.id) {
                        Some(existing) => *existing = task,
                        None => list.push(task),
                    }
                }
                // The validation edits live until the review actually leaves
                // `AwaitingValidation` (published, publish & fix, re-review) —
                // not when Publish is clicked: until then the panel is still on
                // screen and would reseed from the agent's drafts, and a failed
                // publish must keep the user's edits for a retry.
                if !validating {
                    crate::ui::reviewdraft::clear_for(id);
                }
            }
            ExecutorEventKind::RecapUpdated { recap } => {
                let mut recaps = self.review_recaps;
                recaps.write().insert(evt.card_id, recap);
            }
            ExecutorEventKind::UpdateProgress { progress } => {
                let mut map = self.update_progress;
                if progress.is_empty() {
                    map.write().remove(&evt.card_id);
                } else {
                    map.write().insert(evt.card_id, progress);
                }
            }
            // An empty report means the run had no checklist (or it was cleared
            // by "back to start"): drop the entry so nothing stale is rendered.
            ExecutorEventKind::FixReportUpdated { report } => {
                let mut reports = self.fix_reports;
                if report.is_empty() {
                    reports.write().remove(&evt.card_id);
                } else {
                    reports.write().insert(evt.card_id, report);
                }
            }
            // An empty log means it was cleared ("back to start"): drop the
            // entry so the panel shows nothing.
            ExecutorEventKind::AnswersUpdated { answers: mut log } => {
                let mut answers = self.answers;
                if log.exchanges.is_empty() {
                    answers.write().remove(&evt.card_id);
                } else {
                    // An answer landing while its card is open is read on the
                    // spot: the panel already shows it.
                    // The PR-review board hides the card panel without
                    // clearing the selection, so it doesn't count as open.
                    let open = *self.selected_card.peek() == Some(evt.card_id)
                        && *self.board_mode.peek() == BoardMode::Normal;
                    if log.unread && open {
                        log.unread = false;
                        self.send(ExecutorCommand::MarkAnswersRead {
                            card_id: evt.card_id,
                        });
                    }
                    answers.write().insert(evt.card_id, log);
                }
            }
            // An empty hand-off means the run left none: drop the entry so the
            // panel shows nothing rather than the previous attempt's recap.
            ExecutorEventKind::HandoffUpdated { handoff } => {
                let mut handoffs = self.handoffs;
                if handoff.is_empty() {
                    handoffs.write().remove(&evt.card_id);
                } else {
                    handoffs.write().insert(evt.card_id, handoff);
                }
            }
            ExecutorEventKind::PreviewUpdated { status, urls } => {
                let mut previews = self.previews;
                previews.write().insert(evt.card_id, (status, urls));
            }
            ExecutorEventKind::DiffUpdated { state, fix_base } => {
                let id = evt.card_id;
                // A compute that started before the review entered or left the
                // fix gate describes the other diff: caching it would put the
                // PR's diff under the fix's title (or the reverse). The forget
                // that came with the status change already asked for the right
                // one.
                let task = self.review_task(id);
                if diff_result_is_stale(task.as_ref().map(|t| &t.status), fix_base.as_deref()) {
                    return;
                }
                let mut diffs = self.diffs;
                let mut refreshing = self.diff_refreshing;
                // Writes are skipped when nothing changes, so a refresh that
                // finds the same diff doesn't redraw the dialog.
                // Bound first: the scrutinee's read guard would otherwise live
                // through the arms, which write the same signal.
                let update = classify_diff_update(diffs.peek().get(&id), &state);
                match update {
                    DiffUpdate::Refreshing => {
                        if !refreshing.peek().contains(&id) {
                            refreshing.write().insert(id);
                        }
                    }
                    DiffUpdate::Settled { replace } => {
                        if replace {
                            diffs.write().insert(id, state);
                        }
                        if refreshing.peek().contains(&id) {
                            refreshing.write().remove(&id);
                        }
                    }
                }
            }
            // The merge was refused because the PR conflicts with its base. The
            // card is still `ReadyToMerge`, so this is an offer, not an error:
            // declining leaves the user free to resolve the conflicts by hand.
            ExecutorEventKind::MergeConflict { pr_number, base } => {
                let card_id = evt.card_id;
                crate::ui::request_confirm(crate::ui::ConfirmRequest {
                    title: "Merge conflicts".into(),
                    message: format!(
                        "PR #{pr_number} can't be merged — it conflicts with `{base}`.\n\n\
                         Have the agent merge `{base}` into the branch, resolve the conflicts, and \
                         push? You can review the result before merging again."
                    ),
                    confirm_label: "Resolve with AI".into(),
                    danger: false,
                    action: crate::ui::ConfirmAction::Send(ExecutorCommand::ResolveConflicts {
                        card_id,
                    }),
                });
            }
            // A no-PR merge conflicted with the base. The card stays in
            // `ReadyForPr` (flagged, so the board keeps pointing at the way
            // out); "Resolve conflicts" needs a PR, so the offer is an update
            // from the base, which handles the conflicting merge.
            ExecutorEventKind::LocalMergeConflict { branch, base } => {
                let card_id = evt.card_id;
                crate::ui::request_confirm(crate::ui::ConfirmRequest {
                    title: "Merge conflicts".into(),
                    message: format!(
                        "`{branch}` can't be merged — it conflicts with `{base}`.\n\n\
                         Have the agent merge `{base}` into the branch, resolve the conflicts and \
                         adapt the work? The card comes back here so you can merge again."
                    ),
                    confirm_label: "Update from base".into(),
                    danger: false,
                    action: crate::ui::ConfirmAction::Send(ExecutorCommand::UpdateFromBase {
                        card_id,
                        note: None,
                    }),
                });
            }
            // The merge was refused because the PR's CI checks are failing. Same
            // shape as the conflict offer: the card is still `ReadyToMerge`, and
            // declining leaves the detail pane's "Merge anyway" available.
            ExecutorEventKind::ChecksFailed { pr_number, failed } => {
                let card_id = evt.card_id;
                let names = if failed.is_empty() {
                    String::new()
                } else {
                    format!("\n\nFailing: {}", failed.join(", "))
                };
                crate::ui::request_confirm(crate::ui::ConfirmRequest {
                    title: "CI checks failing".into(),
                    message: format!(
                        "PR #{pr_number} can't be merged — its CI checks are failing.{names}\n\n\
                         Have the agent investigate the failures, fix them, and push? \
                         The checks re-run on the push."
                    ),
                    confirm_label: "Fix with AI".into(),
                    danger: false,
                    action: crate::ui::ConfirmAction::Send(ExecutorCommand::FixChecks { card_id }),
                });
            }
            ExecutorEventKind::UsageUpdated(snapshot) => {
                let mut usage = self.usage;
                usage.set(snapshot);
            }
            ExecutorEventKind::BillingUpdated(billing) => {
                let mut signal = self.billing;
                if *signal.peek() != billing {
                    signal.set(billing);
                }
            }
            ExecutorEventKind::Toast { severity, message } => {
                if severity == Severity::Error {
                    crate::ui::sessions::session_start_rejected(evt.card_id);
                }
                push_toast(severity, message)
            }
            ExecutorEventKind::SessionUpdated(session) => self.apply_session(*session),
            ExecutorEventKind::SessionDeleted { session_id } => {
                let mut sessions = self.sessions;
                sessions.write().remove(&session_id);
                let mut attachments = self.attachments;
                attachments.write().remove(&session_id);
                let mut transcripts = self.transcripts;
                transcripts.write().remove(&session_id);
                let mut loaded = self.transcripts_loaded;
                loaded.write().remove(&session_id);
                crate::ui::drafts::forget_owner(session_id);
                if *self.selected_session.peek() == Some(session_id) {
                    let mut sel = self.selected_session;
                    sel.set(None);
                }
            }
            ExecutorEventKind::ShowRequested { session_id } => {
                tracing::debug!(
                    "raising the window (card {}, session {session_id:?})",
                    evt.card_id
                );
                crate::raise_window(&dioxus::desktop::window());
                if !evt.card_id.is_nil() {
                    self.show_card(evt.card_id);
                } else if let Some(id) = session_id {
                    // What clicking it in the sessions list does.
                    self.show_sessions(Some(id));
                }
            }
        }
    }

    /// Open a card from outside the board (a hand-off from a second launch):
    /// what a click on it does, after first switching to a view that shows it
    /// when the current one doesn't — the sessions list, another project's
    /// board, or the review board. An id the board doesn't hold is ignored.
    fn show_card(&self, id: Uuid) {
        let Some(project_id) = self
            .cards
            .peek()
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.project_id)
        else {
            return;
        };
        let view = *self.selected_view.peek();
        if view == SelectedView::Global || view == SelectedView::Project(project_id) {
            self.show_normal_board();
        } else {
            self.select_view(SelectedView::Project(project_id));
        }
        self.select_card(Some(id));
    }

    /// Reduce a `SessionUpdated`: store it, post the OS notification a turn
    /// ending calls for, and read it on the spot when the user is looking at it.
    fn apply_session(&self, mut session: Session) {
        let previous = self
            .sessions
            .peek()
            .get(&session.id)
            .map(crate::notify::PrevSession::of);
        let watching = self.is_watching_session(session.id);
        if let Some((subtitle, body)) =
            crate::notify::session_notification(previous.as_ref(), &session)
        {
            if !watching && self.settings.peek().session_notifications {
                crate::notify::notify(subtitle, body);
            }
        }
        if session.unread && watching {
            session.unread = false;
            self.send(ExecutorCommand::MarkSessionRead {
                session_id: session.id,
            });
        }
        let mut sessions = self.sessions;
        sessions.write().insert(session.id, session);
    }

    /// Whether the session is on screen: the window has focus and the
    /// Sessions view shows it.
    fn is_watching_session(&self, id: Uuid) -> bool {
        *self.window_focused.peek()
            && *self.selected_view.peek() == SelectedView::Sessions
            && *self.selected_session.peek() == Some(id)
    }

    // --- one-off sessions ---------------------------------------------------

    /// Open a session (or close the panel with `None`), reading it.
    pub fn select_session(&self, id: Option<Uuid>) {
        let mut sel = self.selected_session;
        sel.set(id);
        if let Some(id) = id {
            self.mark_session_read(id);
        }
    }

    /// Clear a session's unread flag: locally first, then in the store. A
    /// no-op when it isn't unread.
    fn mark_session_read(&self, id: Uuid) {
        let unread = self.sessions.peek().get(&id).is_some_and(|s| s.unread);
        if !unread {
            return;
        }
        let mut sessions = self.sessions;
        if let Some(s) = sessions.write().get_mut(&id) {
            s.unread = false;
        }
        self.send(ExecutorCommand::MarkSessionRead { session_id: id });
    }

    /// The window gained or lost focus. Coming back to an open session reads
    /// it.
    pub fn set_window_focused(&self, focused: bool) {
        let mut f = self.window_focused;
        if *f.peek() != focused {
            f.set(focused);
        }
        if focused && *self.selected_view.peek() == SelectedView::Sessions {
            if let Some(id) = *self.selected_session.peek() {
                self.mark_session_read(id);
            }
        }
    }

    /// Show the Sessions view, opening `id` when given.
    pub fn show_sessions(&self, id: Option<Uuid>) {
        self.select_view(SelectedView::Sessions);
        if id.is_some() {
            self.select_session(id);
        } else if let Some(sel) = *self.selected_session.peek() {
            self.mark_session_read(sel);
        }
    }

    pub fn session(&self, id: Uuid) -> Option<Session> {
        self.sessions.read().get(&id).cloned()
    }

    /// Idle sessions (not started yet, ended, failed, or asking) the user
    /// hasn't archived or blocked — read or not. A running turn doesn't count.
    pub fn session_attention_count(&self) -> usize {
        self.sessions
            .read()
            .values()
            .filter(|s| s.needs_attention())
            .count()
    }

    /// Sessions waiting on an answer that aren't archived or blocked (the red
    /// dot).
    pub fn sessions_urgent(&self) -> usize {
        self.sessions
            .read()
            .values()
            .filter(|s| s.needs_answer())
            .count()
    }

    pub fn sessions_working(&self) -> bool {
        self.sessions.read().values().any(|s| s.is_running())
    }

    /// `now`: push it into a running Claude turn at once rather than at the
    /// agent's next step.
    pub fn send_session_message(&self, session_id: Uuid, text: String, now: bool) {
        self.send(ExecutorCommand::SendSessionMessage {
            session_id,
            text,
            now,
        });
    }

    /// Ask the running agent to finish its step, sum up and end its turn.
    pub fn wrap_up_session(&self, session_id: Uuid) {
        self.send(ExecutorCommand::WrapUpSession { session_id });
    }

    pub fn answer_session(&self, session_id: Uuid, text: String) {
        self.send(ExecutorCommand::AnswerSession { session_id, text });
    }

    /// Ask the executor for a project's reviewer candidates (collaborators). The
    /// result arrives asynchronously as a `Reviewers` event.
    pub fn fetch_reviewers(&self, project_id: Uuid) {
        self.send(ExecutorCommand::ListReviewers { project_id });
    }

    /// Ask the executor for the logins with an open PR on a project's repo. The
    /// result arrives asynchronously as a `PrAuthors` event.
    pub fn fetch_pr_authors(&self, project_id: Uuid) {
        self.send(ExecutorCommand::ListPrAuthors { project_id });
    }

    /// Ask the executor for a project's adoptable branches and open PRs (the
    /// adopt dialog's picker). The result arrives as an `AdoptSources` event.
    pub fn fetch_adopt_sources(&self, project_id: Uuid) {
        self.send(ExecutorCommand::ListAdoptSources { project_id });
    }

    /// Probe one candidate branch for the adopt dialog (commits ahead, dirty
    /// checkout, open PR). The result arrives as an `AdoptProbe` event.
    pub fn probe_adopt_source(&self, project_id: Uuid, source_ref: String) {
        self.send(ExecutorCommand::ProbeAdoptSource {
            project_id,
            source_ref,
        });
    }

    /// Adopt a branch into a new card that starts in the self-review pipeline.
    pub fn adopt_branch(
        &self,
        project_id: Uuid,
        source_ref: String,
        title: String,
        description: String,
        retire_original: bool,
        dirty_action: DirtyAction,
    ) {
        self.send(ExecutorCommand::AdoptBranch {
            project_id,
            source_ref,
            title,
            description,
            retire_original,
            dirty_action,
        });
    }

    /// Adopt an open PR into a new card that takes it over at the PR-review
    /// stage (no self-review; fixes push to the PR's own branch).
    pub fn adopt_pr(&self, project_id: Uuid, pr_number: u64, title: String, description: String) {
        self.send(ExecutorCommand::AdoptPr {
            project_id,
            pr_number,
            title,
            description,
        });
    }

    /// Refresh the usage bar's rate-limit data now (its refresh button) rather
    /// than waiting for the next background poll. The result arrives as a
    /// `UsageUpdated` event.
    pub fn refresh_usage(&self) {
        self.send(ExecutorCommand::RefreshUsage);
    }

    /// Ask the executor to refresh the submitted reviews *and* the comment counts
    /// on a card's PR now, rather than waiting for the next background poll. The
    /// result arrives as a `CardUpdated` event carrying the card's new `reviews`,
    /// `reviewer_comment_count` (the dock badge), and `comment_count` (which
    /// surfaces the triage button the moment any reviewer's comment lands).
    pub fn fetch_reviews(&self, card_id: Uuid) {
        self.send(ExecutorCommand::RefreshReviews { card_id });
    }

    /// The current in-worktree preview status + URLs for a card, if one is (or
    /// was) active this session.
    pub fn preview(&self, card_id: Uuid) -> Option<(PreviewStatus, Vec<PreviewUrl>)> {
        self.previews.read().get(&card_id).cloned()
    }

    /// The 1-based place in the run queue of a card's (or review task's)
    /// waiting launch, or `None` if it isn't queued.
    pub fn queue_position(&self, id: Uuid) -> Option<usize> {
        self.run_queue
            .read()
            .iter()
            .position(|t| t.id() == id)
            .map(|i| i + 1)
    }

    /// Titles of the cards (all projects) and PR reviews whose work closing the
    /// app would interrupt: an agent run in progress, a command mid git/GitHub
    /// step (`busy`), or a launch waiting in the in-memory run queue. Previews
    /// alone don't count — they restart freely and hold no agent work. Peeks, so
    /// it's safe from event handlers and never subscribes a component.
    pub fn active_work(&self) -> Vec<String> {
        collect_active_work(
            &self.cards.peek(),
            &self.review_tasks.peek(),
            &self.sessions.peek(),
            &self.busy.peek(),
            &self.run_queue.peek(),
        )
    }

    /// How many items `active_work` would list, but *reading* the signals, so
    /// a component re-renders as runs come and go — the update control waits
    /// on this reaching zero before it restarts the app.
    pub fn active_work_count(&self) -> usize {
        collect_active_work(
            &self.cards.read(),
            &self.review_tasks.read(),
            &self.sessions.read(),
            &self.busy.read(),
            &self.run_queue.read(),
        )
        .len()
    }

    /// The current computed diff state for a card, if one has been requested this
    /// session. `None` means the user hasn't opened the diff yet.
    pub fn diff(&self, card_id: Uuid) -> Option<DiffState> {
        self.diffs.read().get(&card_id).cloned()
    }

    /// Whether a recompute is in flight behind the `Ready` diff on screen.
    pub fn diff_refreshing(&self, id: Uuid) -> bool {
        self.diff_refreshing.read().contains(&id)
    }

    /// Drop a cached diff (and its refresh flag) that no longer describes what
    /// its id names, so the next open shows "Computing…" instead of it. When the
    /// dialog is showing that id right now (a Push or Discard from its own fix
    /// bar, a queued fix recording its base), ask for the new diff straight
    /// away — nothing else would, and the dialog would sit on "Computing…".
    fn forget_diff(&self, id: Uuid) {
        let mut diffs = self.diffs;
        if diffs.peek().contains_key(&id) {
            diffs.write().remove(&id);
        }
        let mut refreshing = self.diff_refreshing;
        if refreshing.peek().contains(&id) {
            refreshing.write().remove(&id);
        }
        if let Some(cmd) = crate::ui::recompute_diff_if_showing(id) {
            self.send(cmd);
        }
    }

    // --- PR review workflow -------------------------------------------------

    pub fn board_mode(&self) -> BoardMode {
        *self.board_mode.read()
    }

    /// Enter the PR-review board for a project: select it, flip to review mode,
    /// and kick off a scan so the columns populate.
    pub fn enter_review_mode(&self, project_id: Uuid) {
        self.select_view(SelectedView::Project(project_id));
        let mut bm = self.board_mode;
        bm.set(BoardMode::Review);
        self.scan_reviews(project_id);
    }

    pub fn exit_review_mode(&self) {
        self.show_normal_board();
        self.select_review(None);
    }

    /// The PR-review tasks for a project (unsorted; the board buckets by column).
    pub fn review_tasks_for(&self, project_id: Uuid) -> Vec<ReviewTask> {
        self.review_tasks
            .read()
            .get(&project_id)
            .cloned()
            .unwrap_or_default()
    }

    /// A single review task by id, across every project's list.
    pub fn review_task(&self, review_id: Uuid) -> Option<ReviewTask> {
        self.review_tasks
            .read()
            .values()
            .flatten()
            .find(|t| t.id == review_id)
            .cloned()
    }

    /// How many of a project's review tasks need the user's attention (drives the
    /// sidebar badge): PRs to review, drafts awaiting validation, or failures.
    pub fn project_review_count(&self, project_id: Uuid) -> usize {
        self.review_tasks
            .read()
            .get(&project_id)
            .map(|v| v.iter().filter(|t| t.status.needs_attention()).count())
            .unwrap_or(0)
    }

    /// (waiting, urgent) card counts for a project's sidebar row — the
    /// per-project slice of the dock badge's card count. `urgent` is the
    /// subset that is failed or blocked on a question (red dot).
    pub fn project_attention_counts(&self, project_id: Uuid) -> (usize, usize) {
        let cards = self.cards.read();
        let mut waiting = 0;
        let mut urgent = 0;
        for c in cards.iter().filter(|c| c.project_id == project_id) {
            if c.needs_attention() {
                waiting += 1;
                if c.needs_urgent_attention() {
                    urgent += 1;
                }
            }
        }
        (waiting, urgent)
    }

    /// Whether a project's PR review has finished agent work that now waits on
    /// the user: drafts to validate, a fix at the gate, or a faulted run. A
    /// fresh `ToReview` PR is left out — the eye badge already announces it, and
    /// it would keep the sidebar dot blue for any repo with open PRs.
    pub fn project_review_awaits_user(&self, project_id: Uuid) -> bool {
        self.review_tasks
            .read()
            .get(&project_id)
            .is_some_and(|tasks| {
                tasks.iter().any(|t| {
                    matches!(
                        t.status,
                        ReviewStatus::AwaitingValidation { .. }
                            | ReviewStatus::FixReady { .. }
                            | ReviewStatus::Failed { .. }
                    )
                })
            })
    }

    /// Whether any of a project's cards or PR reviews has work in flight — the
    /// same definition as the quit guard's `active_work`. Previews are left out
    /// on purpose: they are long-lived servers and would keep the sidebar dot
    /// spinning forever. Reads, so the sidebar re-renders as runs come and go.
    pub fn project_is_working(&self, project_id: Uuid) -> bool {
        let busy = self.busy.read();
        let queued: HashSet<Uuid> = self.run_queue.read().iter().map(|t| t.id()).collect();
        let card_working = self
            .cards
            .read()
            .iter()
            .filter(|c| c.project_id == project_id)
            .any(|c| is_active(c.id, c.state.is_running(), &busy, &queued));
        card_working
            || self
                .review_tasks
                .read()
                .get(&project_id)
                .is_some_and(|tasks| {
                    tasks
                        .iter()
                        .any(|t| is_active(t.id, t.status.is_running(), &busy, &queued))
                })
    }

    /// Total review tasks needing attention across unmuted projects (dock badge).
    /// Only called from the macOS-only dock badge effect, so it's dead code on
    /// other platforms.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn review_attention_count(&self) -> usize {
        let muted = self.muted_project_ids();
        count_unmuted_attention(
            self.review_tasks
                .read()
                .iter()
                .flat_map(|(pid, tasks)| tasks.iter().map(|t| (*pid, t.status.needs_attention()))),
            &muted,
        )
    }

    /// Total cards needing attention across unmuted projects (dock badge).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn card_attention_count(&self) -> usize {
        let muted = self.muted_project_ids();
        count_unmuted_attention(
            self.cards
                .read()
                .iter()
                .map(|c| (c.project_id, c.needs_attention())),
            &muted,
        )
    }

    fn muted_project_ids(&self) -> HashSet<Uuid> {
        self.projects
            .read()
            .iter()
            .filter(|p| p.config.notifications_muted)
            .map(|p| p.id)
            .collect()
    }

    pub fn scan_reviews(&self, project_id: Uuid) {
        self.send(ExecutorCommand::ScanReviews { project_id });
    }

    /// Start (or retry) a PR review. `guidance` is the user's steering for this
    /// pass — the detail panel sends what's in its box, the board sends whatever
    /// the task already carries, so a retry from a card doesn't drop it.
    pub fn start_review(&self, review_id: Uuid, guidance: String) {
        self.send(ExecutorCommand::StartReview {
            review_id,
            guidance,
        });
    }

    // Publishing and dismissing a review are both routed through the confirm
    // dialogs in `ui` (`confirm_publish_review` / `confirm_dismiss_review`) —
    // one posts to someone else's PR, the other is a permanent dismissal — so
    // there are deliberately no bare send helpers for them here.

    /// Send a committed fix back to the agent with feedback. Unlike the push and
    /// the discard, this posts nothing and touches no branch, so it needs no
    /// confirm of its own.
    pub fn revise_review_fix(&self, review_id: Uuid, note: String) {
        self.send(ExecutorCommand::ReviseReviewFix { review_id, note });
    }

    /// Run the project's app from a PR's review checkout (checked out on demand).
    pub fn start_review_preview(&self, review_id: Uuid) {
        self.send(ExecutorCommand::StartReviewPreview { review_id });
    }

    pub fn stop_review_preview(&self, review_id: Uuid) {
        self.send(ExecutorCommand::StopReviewPreview { review_id });
    }

    /// Persist edits to a project's config (e.g. its review contributors). The
    /// project signal updates on the `ProjectUpserted` echo.
    pub fn save_project(&self, project: Project) {
        self.send(ExecutorCommand::SaveProject {
            project: Box::new(project),
        });
    }

    /// Whether a card is marked to skip planning. Read from the signal seeded at
    /// startup and kept current by `SkipPlanChanged` events (no store access).
    pub fn card_skip_plan(&self, card_id: Uuid) -> bool {
        self.skip_plans
            .read()
            .get(&card_id)
            .copied()
            .unwrap_or(false)
    }

    /// Mark/unmark a card to skip planning. Only meaningful before it starts.
    pub fn set_card_skip_plan(&self, card_id: Uuid, skip: bool) {
        self.send(ExecutorCommand::SetSkipPlan { card_id, skip });
    }

    /// Whether a card auto-starts its self-review when the implementation
    /// finishes (on by default). Read from the signal seeded at startup and kept
    /// current by `AutoReviewChanged` events (no store access).
    pub fn card_auto_review(&self, card_id: Uuid) -> bool {
        self.auto_reviews
            .read()
            .get(&card_id)
            .copied()
            .unwrap_or(true)
    }

    /// Turn a card's automatic self-review on/off.
    pub fn set_card_auto_review(&self, card_id: Uuid, auto: bool) {
        self.send(ExecutorCommand::SetAutoReview { card_id, auto });
    }

    /// A card's attached image paths (the managed copies). Read from the signal
    /// seeded at startup and kept current by `AttachmentsChanged` events.
    pub fn card_attachments(&self, card_id: Uuid) -> Vec<PathBuf> {
        self.attachments
            .read()
            .get(&card_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Attach picked image files to a card. The executor copies each into the
    /// card's managed dir (outside any repo) and echoes `AttachmentsChanged`.
    pub fn attach_images(&self, card_id: Uuid, srcs: Vec<PathBuf>) {
        for src in srcs {
            self.send(ExecutorCommand::AttachImage { card_id, src });
        }
    }

    /// Attach a pasted image (PNG bytes) to a card. `id` pins the file's 8-hex
    /// name prefix (what a PR-description placeholder names); `None` = random.
    pub fn attach_image_bytes(&self, card_id: Uuid, data: Vec<u8>, id: Option<String>) {
        self.send(ExecutorCommand::AttachImageBytes { card_id, data, id });
    }

    /// Remove a previously attached image by its managed path.
    pub fn detach_image(&self, card_id: Uuid, path: PathBuf) {
        self.send(ExecutorCommand::DetachImage { card_id, path });
    }

    // --- direct CRUD --------------------------------------------------------
    //
    // These aren't agent-driven, but the store write is still offloaded to the
    // executor (off the UI thread). The model is write-then-event: the UI sends
    // a command, the executor persists and echoes an event the UI applies in
    // `apply_event`. Only *navigation* (selecting a new card/project) updates
    // immediately here; the data itself arrives via the event.

    pub fn add_project(&self, path: PathBuf) {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        let mut config = ProjectConfig::default();
        // Fork worktrees from the repo's integration branch (prefers `dev`).
        if !demo_mode() {
            config.base_branch = usine_core::infra::git::detect_base_branch(&path);
            config.detected_forge = usine_core::detect_forge(&path);
        }
        let project = Project::new(name, path, config);
        let id = project.id;
        // Navigate now; the project itself arrives via `ProjectUpserted`.
        let mut view = self.selected_view;
        view.set(SelectedView::Project(id));
        self.send(ExecutorCommand::AddProject {
            project: Box::new(project),
        });
    }

    /// Remove a project and its cards from Usine (the folder/git repo on disk is
    /// not touched). Removal + view/selection fixup happen on `ProjectRemoved`.
    pub fn delete_project(&self, id: Uuid) {
        self.send(ExecutorCommand::DeleteProject { project_id: id });
    }

    pub fn create_card(&self, project_id: Uuid, title: String, description: String) {
        if !self.projects.read().iter().any(|p| p.id == project_id) {
            push_toast(Severity::Error, "unknown project");
            return;
        }
        // Seed from the *current* global settings (kept live by the
        // `SettingsUpdated` echo) — no store read on the UI thread.
        let config = self.settings.read().new_card_config();
        let card = Card::new(project_id, title, description, config);
        // Select now; the card itself arrives via `CardUpdated`.
        let mut selected = self.selected_card;
        selected.set(Some(card.id));
        self.send(ExecutorCommand::CreateCard {
            card: Box::new(card),
        });
    }

    /// Persist global settings (default models for new cards everywhere). The
    /// settings signal updates on the `SettingsUpdated` echo.
    pub fn save_settings(&self, settings: AppSettings) {
        self.send(ExecutorCommand::SaveSettings {
            settings: Box::new(settings),
        });
    }

    /// Persist a locally-edited card (title/description/config). The card signal
    /// updates on the `CardUpdated` echo.
    pub fn save_card(&self, card: Card) {
        self.send(ExecutorCommand::SaveCard {
            card: Box::new(card),
        });
    }

    /// Read the current card from the signal, apply `f`, and persist via
    /// `save_card`. Centralizes the clone-mutate-save pattern so call sites read
    /// as `state.update_card(id, |c| c.config.plan = spec)`.
    pub fn update_card(&self, id: Uuid, f: impl FnOnce(&mut Card)) {
        let Some(mut card) = self.cards.read().iter().find(|c| c.id == id).cloned() else {
            return;
        };
        f(&mut card);
        self.save_card(card);
    }

    /// Delete a card. Removal + selection clearing happen on the `CardRemoved`
    /// echo from the executor.
    pub fn delete_card(&self, id: Uuid) {
        self.send(ExecutorCommand::DeleteCard {
            card_id: id,
            starting_block_only: false,
        });
    }

    // --- derived views ---------------------------------------------------

    pub fn visible_cards(&self) -> Vec<Card> {
        let view = *self.selected_view.read();
        let mut out: Vec<Card> = self
            .cards
            .read()
            .iter()
            .filter(|c| match view {
                SelectedView::Global | SelectedView::Sessions => true,
                SelectedView::Project(id) => c.project_id == id,
            })
            .cloned()
            .collect();
        // Creation order, oldest first. Without this the board follows the
        // store's primary-key scan (UUID-string order), which reshuffles every
        // column across restarts.
        out.sort_by_key(|c| c.created_at);
        out
    }

    pub fn project_name(&self, id: Uuid) -> String {
        self.projects
            .read()
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "—".into())
    }

    /// The branch a project's cards fork from and merge into — what "Update
    /// from <base>" names. `main` for an unknown project.
    pub fn base_branch_of(&self, project_id: Uuid) -> String {
        self.projects
            .read()
            .iter()
            .find(|p| p.id == project_id)
            .map(|p| p.config.effective_base_branch().to_string())
            .unwrap_or_else(|| "main".into())
    }

    /// Whether a project's repo has an `origin` remote — where a merge without
    /// PR lands (origin's base branch) versus the local base branch.
    pub fn has_origin(&self, project_id: Uuid) -> bool {
        self.projects
            .read()
            .iter()
            .find(|p| p.id == project_id)
            .is_some_and(|p| usine_core::origin_url(&p.path).is_some())
    }

    /// The code host a project's PRs live on — what every "on GitHub" /
    /// "on Azure DevOps" in the UI names. GitHub for an unknown project.
    pub fn forge_of(&self, project_id: Uuid) -> ForgeKind {
        self.projects
            .read()
            .iter()
            .find(|p| p.id == project_id)
            .map(|p| p.config.effective_forge())
            .unwrap_or_default()
    }
}

/// The app runs the real `claude`/`codex`/`gh`/`git` by default. Opting into
/// demo mode with `USINE_SIM=1` swaps in simulated backends (no tokens spent, no
/// network), seeds a sample board, and uses a separate database — a safe
/// playground for exploring the UI.
pub(crate) fn demo_mode() -> bool {
    std::env::var("USINE_SIM")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// The providers, forges and git the executor drives. Real mode resolves each
/// project's forge from its kind — GitHub via `gh`, Azure DevOps over REST;
/// demo mode's one simulated forge serves every project.
fn backends() -> (Arc<dyn ProviderFactory>, ForgeRegistry, Arc<dyn GitOps>) {
    if demo_mode() {
        (
            Arc::new(SimFactory),
            ForgeRegistry::new(Arc::new(SimForge)),
            Arc::new(SimGit),
        )
    } else {
        (
            Arc::new(RealFactory),
            ForgeRegistry::real(),
            Arc::new(RealGit),
        )
    }
}

/// Open the board's database. The bool is whether we got the *real* file: a
/// `false` means the in-memory fallback below, which only this process can ever
/// see. Callers that publish the store outside the app (the MCP server) use it
/// to stay quiet rather than answer for a phantom empty board.
fn open_store() -> (Store, bool) {
    // Path is owned by core so the app, executor, and CLI can't disagree.
    let path = usine_core::infra::paths::store_path(demo_mode());
    match Store::open(&path) {
        Ok(store) => (store, true),
        Err(e) => {
            let hint = if e.is_db_locked() {
                " Quit any other Usine instance — the database allows only one writer."
            } else {
                ""
            };
            push_toast(
                Severity::Error,
                format!(
                    "could not open database ({e}).{hint} Falling back to a temporary \
                     in-memory store — the board starts empty and changes will NOT be saved"
                ),
            );
            (Store::open_in_memory().expect("in-memory store"), false)
        }
    }
}

/// Count the `(project_id, needs_attention)` items that need attention and
/// don't belong to a muted project — the dock badge's arithmetic.
fn count_unmuted_attention(
    items: impl Iterator<Item = (Uuid, bool)>,
    muted: &HashSet<Uuid>,
) -> usize {
    items
        .filter(|(pid, needs)| *needs && !muted.contains(pid))
        .count()
}

/// Demo-mode sample sessions: one finished and unread (with a screenshot on
/// its first message), one waiting on an answer — enough to see the list,
/// the badge and the answer panel without a real agent.
fn seed_demo_sessions(store: &Store, settings: &AppSettings) -> usine_core::Result<()> {
    use usine_core::{Intervention, SessionAccess, SessionTurn, SessionTurnKind};

    let folder = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let spec = settings.default_implement.clone();
    let provider = settings.default_provider;
    let now = usine_core::now_millis();

    let id = Uuid::new_v4();
    let dir = usine_core::infra::paths::attachments_dir(id);
    std::fs::create_dir_all(&dir)?;
    let shot = dir.join("1a2b3c4d-screenshot.png");
    let img = image::RgbaImage::from_fn(160, 100, |x, y| {
        image::Rgba([(x * 255 / 160) as u8, (y * 255 / 100) as u8, 180, 255])
    });
    img.save(&shot)
        .map_err(|e| usine_core::CoreError::other(e.to_string()))?;
    let mut done = Session::new(
        id,
        folder.clone(),
        provider,
        spec.clone(),
        SessionAccess::FullAccess,
        "Why does the build warn about an unused import?",
        vec![shot],
    );
    done.status = SessionStatus::Finished;
    done.push_turn(SessionTurn::new(
        SessionTurnKind::Agent,
        "The warning comes from `crates/app/src/main.rs` — the `use std::fmt` at the top is \
         left over from a removed helper. Deleting it silences the warning; nothing else \
         references it.",
    ));
    done.unread = true;
    done.cost = usine_core::Cost::from_usd(0.04);
    done.created_at = now - 40 * 60 * 1000;
    done.last_activity_at = now - 25 * 60 * 1000;
    store.upsert_session(&done)?;

    let mut asking = Session::new(
        Uuid::new_v4(),
        folder,
        provider,
        spec,
        SessionAccess::ReadOnly,
        "Tidy up the README's install section",
        vec![],
    );
    asking.status = SessionStatus::NeedsAnswer(Intervention {
        request_id: "sim-s1".into(),
        question: "Should the Homebrew instructions stay, or only the cargo ones?".into(),
        options: vec!["Keep both".into(), "Cargo only".into()],
    });
    asking.push_turn(SessionTurn::new(
        SessionTurnKind::Question,
        "Should the Homebrew instructions stay, or only the cargo ones?",
    ));
    asking.unread = true;
    asking.last_activity_at = now - 5 * 60 * 1000;
    store.upsert_session(&asking)?;
    Ok(())
}

/// Seed a demo project with cards spread across columns so a first-run board
/// demonstrates the whole pipeline.
fn seed_demo(store: &Store, settings: &AppSettings) -> usine_core::Result<()> {
    let path = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // Without contributors to watch, a scan finds nothing and the review board
    // stays empty — these are the authors `SimForge::list_review_prs` returns.
    let config = ProjectConfig {
        review_contributors: vec!["octocat".into(), "hubot".into()],
        ..Default::default()
    };
    let project = Project::new("Demo project", path, config);
    store.upsert_project(&project)?;

    let mk = |title: &str, desc: &str, state: CardState| {
        let mut c = Card::new(project.id, title, desc, settings.new_card_config());
        c.state = state;
        c
    };
    // Spread the demo's moments over the past day or so, so the panel's
    // "… ago" stamps read like a real board's.
    let now = usine_core::now_millis();
    let mins_ago = |m: i64| now - m * 60_000;
    let dated = |mut c: Card, created: i64, run_started: i64, since: i64| {
        c.created_at = mins_ago(created);
        c.updated_at = mins_ago(since);
        c.run_started_at = Some(mins_ago(run_started));
        c.state_since = mins_ago(since);
        c
    };

    let mut awaiting = mk(
        "Speed up cold start",
        "Profile and reduce the app's cold-start time.",
        CardState::AwaitingReview(ReviewSub::ReadyForReview),
    );
    awaiting.branch = Some("usine/speed-up-cold-start".into());
    let mut awaiting = dated(awaiting, 26 * 60, 140, 95);
    awaiting.plan_approved_at = Some(mins_ago(140));
    // The hand-off a real implement run would have left at this gate.
    store.set_handoff(
        awaiting.id,
        &Handoff {
            summary:
                "TL;DR: cold start is now ~90ms, down from ~390ms.\n- The syntax-highlighting \
                      theme load was the whole 300ms; it is now deferred to the first diff open.\n\
                      - The database open path was left alone — it looked cheap enough that the \
                      added complexity wasn't worth it."
                    .into(),
            changes: vec![
                Change {
                    path: "crates/app/src/highlight.rs".into(),
                    what: "Theme set is built lazily on first use instead of at startup.".into(),
                    kind: "fix".into(),
                },
                Change {
                    path: "crates/app/src/main.rs".into(),
                    what: "Drops the eager theme warm-up from the boot path.".into(),
                    kind: "fix".into(),
                },
                Change {
                    path: "crates/app/tests/startup.rs".into(),
                    what: "Asserts the theme set is untouched until a diff is rendered.".into(),
                    kind: "test".into(),
                },
            ],
            tests: vec![
                TestItem {
                    scenario: "Launch the app cold".into(),
                    expect: "the board paints before the window finishes animating".into(),
                    verified: true,
                },
                TestItem {
                    scenario: "Open a card's diff".into(),
                    expect: "highlighting appears, not plain text".into(),
                    verified: false,
                },
            ],
            risks: vec![
                "The first diff open now pays the ~200ms theme load, so that click feels slower."
                    .into(),
            ],
            questions: vec![
                "The theme now loads on the first diff open, so that click is ~200ms slower. \
                 Worth pre-warming it in the background instead?"
                    .into(),
            ],
            written_at: mins_ago(95),
            revised_at: Some(mins_ago(30)),
            ..Default::default()
        },
    )?;
    // A change requested at that gate: its recap sits in the Agent Chat log,
    // and the hand-off above still describes the work as a whole.
    store.set_pending_change(
        awaiting.id,
        "Pre-warm the theme in the background after the first paint instead.",
    )?;
    store.record_change(
        awaiting.id,
        "TL;DR: the theme now warms on a background thread after the first paint.\n\
         - `crates/app/src/highlight.rs` spawns the warm-up; a diff opened before it \
         finishes waits on it instead of loading twice.\n\nTo test:\n\
         - Launch cold, wait a second, open a diff — highlighting is instant.",
    )?;

    let mut ready = mk(
        "Bump dependencies",
        "Update all dependencies to their latest compatible versions.",
        CardState::ReadyToMerge,
    );
    ready.branch = Some("usine/bump-dependencies".into());
    let mut ready = dated(ready, 3 * 24 * 60, 6 * 60, 40);
    ready.pr_polled_at = mins_ago(2);
    ready.pr = Some(PrInfo {
        number: 17,
        url: "https://github.com/example/repo/pull/17".into(),
        title: "Bump dependencies".into(),
        state: "open".into(),
        reviewer: Some("octocat".into()),
        reviewer_recorded: true,
    });

    // A finished card, so the Done column (and its outcome panel) isn't empty on
    // a first run.
    let mut done = mk(
        "Cache the avatar images",
        "Avatars are refetched on every board render — cache them on disk.",
        CardState::Done,
    );
    done.branch = Some("usine/cache-avatar-images".into());
    done.pr = Some(PrInfo {
        number: 12,
        url: "https://github.com/example/repo/pull/12".into(),
        title: "Cache the avatar images".into(),
        state: "merged".into(),
        reviewer: Some("hubot".into()),
        reviewer_recorded: true,
    });
    store.set_handoff(
        done.id,
        &Handoff {
            summary: "TL;DR: a warm launch now makes no avatar network calls at all.\n- Avatars \
                      land in the app's cache dir keyed by their URL hash, with a 7-day TTL."
                .into(),
            changes: vec![Change {
                path: "crates/app/src/avatar.rs".into(),
                what:
                    "Disk cache keyed by URL hash; the board reads it and only fetches on a miss."
                        .into(),
                kind: "feat".into(),
            }],
            tests: vec![TestItem {
                scenario: "Relaunch with the network off".into(),
                expect: "avatars still render from the cache".into(),
                verified: false,
            }],
            ..Default::default()
        },
    )?;
    store.set_review_recap(
        done.id,
        "Fixed 2 of 3 review comments: the missing TTL and the unbounded cache dir. Skipped the \
         suggestion to move the cache into the database — the files are large and binary.",
    )?;
    // The structured half of the same run: what was picked, and what came back.
    store.set_fix_report(
        done.id,
        &FixReport {
            v: 1,
            items: vec![
                FixItem {
                    id: 101,
                    label: "Cached avatars never expire — add a TTL.".into(),
                    path: "crates/app/src/avatar.rs".into(),
                    line: Some(48),
                    severity: "high".into(),
                },
                FixItem {
                    id: 102,
                    label: "The cache directory can grow without bound.".into(),
                    path: "crates/app/src/avatar.rs".into(),
                    line: Some(72),
                    severity: "medium".into(),
                },
                FixItem {
                    id: 103,
                    label: "Consider storing avatars in the database instead of on disk.".into(),
                    path: "crates/app/src/avatar.rs".into(),
                    line: None,
                    severity: "low".into(),
                },
            ],
            outcomes: vec![
                FixOutcome {
                    id: 101,
                    outcome: Outcome::Fixed,
                    note: "Entries older than 7 days are dropped on read.".into(),
                },
                FixOutcome {
                    id: 102,
                    outcome: Outcome::Fixed,
                    note: "The directory is swept to 200 entries after each write.".into(),
                },
                FixOutcome {
                    id: 103,
                    outcome: Outcome::Skipped,
                    note: "The files are large and binary — the database is the wrong home.".into(),
                },
            ],
            malformed: false,
            at: mins_ago(5 * 24 * 60),
        },
    )?;

    let cards = vec![
        mk(
            "Add dark mode",
            "Add a dark theme toggle to the settings screen.",
            CardState::StartingBlock,
        ),
        dated(mk(
            "Refactor the auth module",
            "Split the monolithic auth module into smaller units.",
            CardState::Designing(DesignSub::AwaitingApproval {
                plan: "## Plan\n\n1. Extract token handling.\n2. Add tests.\n3. Wire it back in.\n\n\
                       ```usine-plan\n{\"v\":1,\
                       \"tldr\":[\"Split auth into token / session / middleware\"],\
                       \"steps\":[\
                       {\"title\":\"Extract token handling\",\"detail\":\"Move signing and \
                       verification out of the god module.\",\"files\":[\"src/auth/token.rs\"]},\
                       {\"title\":\"Add tests\",\"detail\":\"Cover expiry and clock skew.\",\
                       \"files\":[\"tests/auth.rs\"]},\
                       {\"title\":\"Wire it back in\",\"detail\":\"Re-export from the old path so \
                       no call site moves.\",\"files\":[\"src/auth/mod.rs\"]}],\
                       \"files\":[\"src/auth/mod.rs\",\"src/auth/token.rs\",\"tests/auth.rs\"],\
                       \"verification\":[\"cargo test -p auth\",\"Sign in and out in the running app\"],\
                       \"risks\":[\"Sessions issued before the split keep the old claim shape.\"]}\n```"
                    .into(),
            }),
        ), 26 * 60, 180, 120),
        dated(mk(
            "Fix flaky integration test",
            "Investigate and fix the intermittently failing test.",
            CardState::Implementing(RunSub::Running),
        ), 5 * 60, 12, 12),
        awaiting,
        ready,
        done,
    ];
    for card in &cards {
        store.upsert_card(card)?;
    }
    Ok(())
}

/// Fold a card's stored transcript into whatever the UI already holds for it.
///
/// The usual case is a vacant/empty entry and a straight move. The case that
/// matters is a card whose run streamed lines before it was ever opened: the
/// entry then holds only that run's tail, and the load carries the earlier
/// sessions' history *plus* the streamed lines (they are persisted as they are
/// emitted). Stored lines already in `live` are matched off on (ts, line) so an
/// overlap isn't shown twice; the rest are spliced in, keeping the feed in
/// timestamp order. Both inputs are already ordered by timestamp.
fn merge_loaded_transcript(live: &mut Vec<(i64, String)>, loaded: Vec<(i64, String)>) {
    if live.is_empty() {
        *live = loaded;
        return;
    }
    let mut by_ts: HashMap<i64, Vec<&str>> = HashMap::new();
    for (ts, line) in live.iter() {
        by_ts.entry(*ts).or_default().push(line.as_str());
    }
    let mut missing: Vec<(i64, String)> = Vec::new();
    for (ts, line) in loaded {
        // Each match is consumed, so n copies of a repeated line stay n copies.
        let already_shown = match by_ts.get_mut(&ts) {
            Some(seen) => match seen.iter().position(|s| *s == line) {
                Some(i) => {
                    seen.swap_remove(i);
                    true
                }
                None => false,
            },
            None => false,
        };
        if !already_shown {
            missing.push((ts, line));
        }
    }
    if missing.is_empty() {
        return;
    }
    drop(by_ts);
    let mut streamed = std::mem::take(live).into_iter().peekable();
    let mut merged = Vec::with_capacity(streamed.len() + missing.len());
    for entry in missing {
        while streamed.peek().is_some_and(|(ts, _)| *ts < entry.0) {
            merged.push(streamed.next().expect("peeked"));
        }
        merged.push(entry);
    }
    merged.extend(streamed);
    *live = merged;
}

/// The titles of `items` — `(id, running, title)` — that are running, busy or
/// queued. Each item is listed once however many of those hold.
/// The shared body of `active_work` / `active_work_count`: one definition of
/// "work closing the app would interrupt", whichever way the signals are held.
fn collect_active_work(
    cards: &[Card],
    reviews: &HashMap<Uuid, Vec<ReviewTask>>,
    sessions: &HashMap<Uuid, Session>,
    busy: &HashSet<Uuid>,
    run_queue: &[QueuedTarget],
) -> Vec<String> {
    let queued: HashSet<Uuid> = run_queue.iter().map(|t| t.id()).collect();
    let cards = cards
        .iter()
        .map(|c| (c.id, c.state.is_running(), c.title.clone()));
    let reviews = reviews.values().flatten().map(|t| {
        let title = format!("PR #{} {}", t.pr_number, t.pr_title);
        (t.id, t.status.is_running(), title)
    });
    let sessions = sessions
        .values()
        .map(|s| (s.id, s.is_running(), format!("Session: {}", s.title)));
    active_titles(cards.chain(reviews).chain(sessions), busy, &queued)
}

fn active_titles(
    items: impl IntoIterator<Item = (Uuid, bool, String)>,
    busy: &HashSet<Uuid>,
    queued: &HashSet<Uuid>,
) -> Vec<String> {
    items
        .into_iter()
        .filter(|(id, running, _)| is_active(*id, *running, busy, queued))
        .map(|(_, _, title)| title)
        .collect()
}

/// Whether an item counts as work in flight: its own run, a command mid
/// git/forge step (`busy`), or a launch waiting for a slot.
fn is_active(id: Uuid, running: bool, busy: &HashSet<Uuid>, queued: &HashSet<Uuid>) -> bool {
    running || busy.contains(&id) || queued.contains(&id)
}

#[cfg(test)]
mod active_work_tests {
    use super::*;

    #[test]
    fn nothing_active_is_empty() {
        let items = vec![(Uuid::new_v4(), false, "idle".to_string())];
        assert!(active_titles(items, &HashSet::new(), &HashSet::new()).is_empty());
    }

    #[test]
    fn counts_running_busy_and_queued_once_each() {
        let (running, busy, queued, both, idle) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let items = vec![
            (running, true, "running".to_string()),
            (busy, false, "busy".to_string()),
            (queued, false, "queued".to_string()),
            (both, true, "both".to_string()),
            (idle, false, "idle".to_string()),
        ];
        let busy_set = HashSet::from([busy, both]);
        let queued_set = HashSet::from([queued, both]);
        assert_eq!(
            active_titles(items, &busy_set, &queued_set),
            ["running", "busy", "queued", "both"]
        );
    }
}

/// What a `DiffUpdated` event does to the cached entry.
#[derive(Debug, PartialEq, Eq)]
enum DiffUpdate {
    /// A recompute started over a `Ready` diff: keep showing it, flag the refresh.
    Refreshing,
    /// A settled state (or a first `Computing`): clear the refresh flag, and
    /// store `incoming` when it differs from what is cached.
    Settled { replace: bool },
}

fn classify_diff_update(current: Option<&DiffState>, incoming: &DiffState) -> DiffUpdate {
    match (current, incoming) {
        (Some(DiffState::Ready(_)), DiffState::Computing) => DiffUpdate::Refreshing,
        (current, incoming) => DiffUpdate::Settled {
            replace: current != Some(incoming),
        },
    }
}

/// Whether a review's status change makes its cached diff describe something
/// else: entering, leaving, or rebasing a fix switches the diff between the PR
/// and the fix commits (see `ReviewStatus::fix_diff_base`).
fn diff_base_changed(old: &ReviewStatus, new: &ReviewStatus) -> bool {
    old.fix_diff_base() != new.fix_diff_base()
}

/// Whether a `DiffUpdated` was computed for a fix base the review no longer
/// has (`status` is `None` for a card, whose diffs are never tagged).
fn diff_result_is_stale(status: Option<&ReviewStatus>, fix_base: Option<&str>) -> bool {
    status.is_some_and(|s| s.fix_diff_base() != fix_base)
}

#[cfg(test)]
mod diff_cache_tests {
    use super::*;
    use usine_core::{DiffData, DiffFile, FileStatus};

    fn ready(path: &str) -> DiffState {
        DiffState::Ready(std::sync::Arc::new(DiffData {
            files: vec![DiffFile {
                old_path: None,
                new_path: Some(path.into()),
                status: FileStatus::Added,
                binary: false,
                highlighted: false,
                added: 1,
                removed: 0,
                hunks: vec![],
                preview: None,
                blob: None,
            }],
        }))
    }

    /// Replays a sequence of `DiffUpdated` states the way the event handler
    /// does, returning the cached entry and whether a refresh is flagged.
    fn replay(states: Vec<DiffState>) -> (Option<DiffState>, bool) {
        let mut cached: Option<DiffState> = None;
        let mut refreshing = false;
        for state in states {
            match classify_diff_update(cached.as_ref(), &state) {
                DiffUpdate::Refreshing => refreshing = true,
                DiffUpdate::Settled { replace } => {
                    if replace {
                        cached = Some(state);
                    }
                    refreshing = false;
                }
            }
        }
        (cached, refreshing)
    }

    #[test]
    fn computing_keeps_a_ready_diff_and_flags_the_refresh() {
        let (cached, refreshing) = replay(vec![ready("a"), DiffState::Computing]);
        assert_eq!(cached, Some(ready("a")));
        assert!(refreshing);
    }

    #[test]
    fn a_fresh_result_replaces_the_cached_one_and_clears_the_flag() {
        let (cached, refreshing) = replay(vec![ready("a"), DiffState::Computing, ready("b")]);
        assert_eq!(cached, Some(ready("b")));
        assert!(!refreshing);
    }

    #[test]
    fn an_identical_result_is_not_rewritten() {
        assert_eq!(
            classify_diff_update(Some(&ready("a")), &ready("a")),
            DiffUpdate::Settled { replace: false }
        );
    }

    #[test]
    fn failed_or_empty_after_a_refresh_replaces_the_cached_diff() {
        for end in [DiffState::Failed("boom".into()), DiffState::Empty] {
            let (cached, refreshing) = replay(vec![ready("a"), DiffState::Computing, end.clone()]);
            assert_eq!(cached, Some(end));
            assert!(!refreshing);
        }
    }

    #[test]
    fn computing_with_nothing_cached_shows_computing() {
        let (cached, refreshing) = replay(vec![DiffState::Computing]);
        assert_eq!(cached, Some(DiffState::Computing));
        assert!(!refreshing);
    }

    #[test]
    fn a_result_computed_under_another_fix_base_is_stale() {
        let fixing = ReviewStatus::Fixing {
            comments: vec![],
            base_sha: "abc".into(),
            note: String::new(),
        };
        // A PR-diff compute still in flight when the fix recorded its base.
        assert!(diff_result_is_stale(Some(&fixing), None));
        assert!(!diff_result_is_stale(Some(&fixing), Some("abc")));
        // A fix-diff compute landing after Discard put the review back.
        assert!(diff_result_is_stale(
            Some(&ReviewStatus::Reviewed),
            Some("abc")
        ));
        assert!(!diff_result_is_stale(Some(&ReviewStatus::Reviewed), None));
        // Cards aren't review tasks: never filtered.
        assert!(!diff_result_is_stale(None, None));
    }

    #[test]
    fn entering_the_fix_gate_with_a_base_invalidates_the_diff() {
        let fixing = |sha: &str| ReviewStatus::Fixing {
            comments: vec![],
            base_sha: sha.into(),
            note: String::new(),
        };
        // Published → fix queued (no sha yet): still the PR's diff.
        assert!(!diff_base_changed(&ReviewStatus::Reviewed, &fixing("")));
        // Fix launched: the id now names the fix diff.
        assert!(diff_base_changed(&fixing(""), &fixing("abc")));
        assert!(diff_base_changed(&ReviewStatus::Reviewed, &fixing("abc")));
        // Fixing → FixReady over the same base: same diff, only refreshed.
        let ready_gate = ReviewStatus::FixReady {
            comments: vec![],
            base_sha: "abc".into(),
            summary: String::new(),
        };
        assert!(!diff_base_changed(&fixing("abc"), &ready_gate));
        // A fault keeps the gate (and its diff); discarding leaves it.
        let failed = ReviewStatus::Failed {
            previous: Box::new(ready_gate.clone()),
            message: "push rejected".into(),
        };
        assert!(!diff_base_changed(&ready_gate, &failed));
        assert!(diff_base_changed(&failed, &ReviewStatus::Reviewed));
    }
}

#[cfg(test)]
mod tests {
    use super::{count_unmuted_attention, merge_loaded_transcript};
    use std::collections::HashSet;
    use uuid::Uuid;

    #[test]
    fn attention_count_skips_muted_projects() {
        let (loud, quiet) = (Uuid::new_v4(), Uuid::new_v4());
        let items = [(loud, true), (loud, false), (quiet, true), (quiet, true)];
        assert_eq!(
            count_unmuted_attention(items.into_iter(), &HashSet::new()),
            3
        );
        let muted = HashSet::from([quiet]);
        assert_eq!(count_unmuted_attention(items.into_iter(), &muted), 1);
    }

    fn entries(v: &[(i64, &str)]) -> Vec<(i64, String)> {
        v.iter().map(|(ts, l)| (*ts, (*l).to_string())).collect()
    }

    #[test]
    fn fills_an_empty_entry() {
        let mut live = vec![];
        merge_loaded_transcript(&mut live, entries(&[(1, "a"), (2, "b")]));
        assert_eq!(live, entries(&[(1, "a"), (2, "b")]));
    }

    #[test]
    fn splices_earlier_history_before_streamed_lines() {
        // The card streamed "c"/"d" before it was ever opened; the load brings
        // back the earlier session's "a"/"b" plus those same two lines.
        let mut live = entries(&[(3, "c"), (4, "d")]);
        merge_loaded_transcript(
            &mut live,
            entries(&[(1, "a"), (2, "b"), (3, "c"), (4, "d")]),
        );
        assert_eq!(live, entries(&[(1, "a"), (2, "b"), (3, "c"), (4, "d")]));
    }

    #[test]
    fn keeps_lines_the_load_missed() {
        // The load raced the run: it read the store before "e" was appended.
        let mut live = entries(&[(3, "c"), (5, "e")]);
        merge_loaded_transcript(&mut live, entries(&[(1, "a"), (3, "c"), (4, "d")]));
        assert_eq!(live, entries(&[(1, "a"), (3, "c"), (4, "d"), (5, "e")]));
    }

    #[test]
    fn keeps_repeated_lines_at_the_same_timestamp() {
        let mut live = entries(&[(2, "x"), (2, "x")]);
        merge_loaded_transcript(&mut live, entries(&[(2, "x"), (2, "x"), (2, "x")]));
        assert_eq!(live, entries(&[(2, "x"), (2, "x"), (2, "x")]));
    }

    #[test]
    fn an_empty_load_leaves_a_live_feed_alone() {
        let mut live = entries(&[(1, "a")]);
        merge_loaded_transcript(&mut live, vec![]);
        assert_eq!(live, entries(&[(1, "a")]));
    }
}

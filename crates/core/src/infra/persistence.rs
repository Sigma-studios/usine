//! Typed persistence via `native_db` (on the `redb` engine).
//!
//! There is **no SQL and no manual column mapping**: each aggregate is stored
//! as a typed record whose body is the domain struct itself, (de)serialized by
//! `native_model`. The database is ACID and single-file. The `Store` facade is
//! the only thing the rest of the crate sees, so the storage engine is an
//! implementation detail.
//!
//! Access is document-by-UUID (plus "list all"), matching the board's needs;
//! at this app's scale a full scan + in-Rust filter for the per-project view is
//! both simplest and plenty fast.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use parking_lot::{MappedRwLockReadGuard, RwLock, RwLockReadGuard};

use native_db::*;
use native_model::{native_model, Model};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::agent::fixes::{FixItem, FixReport};
use crate::agent::handoff::Handoff;
use crate::agent::usage::CreditBalance;
use crate::domain::config::AppSettings;
use crate::domain::model::{
    Card, CardAnswers, ExchangeKind, Project, QaExchange, ReviewComment, ReviewTask, UiDrafts,
};
use crate::domain::session::Session;
use crate::error::{CoreError, Result};

// ---------------------------------------------------------------------------
// Codec — every record body is (de)serialized as JSON.
//
// native_model's default codec is bincode: positional and *non-self-describing*
// (fields are read by byte offset, in declaration order, with no field names).
// That makes any change to a stored struct — adding a field, even one marked
// `#[serde(default)]`, or reordering an enum variant — silently corrupt every
// previously-written record: on the next load they fail to decode and are
// skipped, so the data appears to vanish. JSON stores field *names*, so
// `#[serde(default)]` genuinely keeps older records loadable, unknown fields are
// ignored, and enum variants are matched by name rather than index. The cost
// (larger rows, slower parse) is irrelevant at this app's scale.
// ---------------------------------------------------------------------------

/// Self-describing JSON codec for native_model record bodies.
struct Json;

impl<T: Serialize> native_model::Encode<T> for Json {
    type Error = serde_json::Error;
    fn encode(obj: &T) -> std::result::Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(obj)
    }
}

impl<T: for<'a> Deserialize<'a>> native_model::Decode<T> for Json {
    type Error = serde_json::Error;
    fn decode(data: Vec<u8>) -> std::result::Result<T, serde_json::Error> {
        serde_json::from_slice(&data)
    }
}

// ---------------------------------------------------------------------------
// Records — thin typed wrappers that lift the key field(s) for indexing and
// embed the domain struct as the body. Keeps the domain model storage-agnostic.
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 1, version = 2, with = Json)]
#[native_db]
struct ProjectRecord {
    #[primary_key]
    id: String,
    project: Project,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 2, version = 2, with = Json)]
#[native_db]
struct CardRecord {
    #[primary_key]
    id: String,
    project_id: String,
    card: Card,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 3, version = 1, with = Json)]
#[native_db]
struct SettingsRecord {
    #[primary_key]
    id: u8,
    settings: AppSettings,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 4, version = 1, with = Json)]
#[native_db]
struct TranscriptRecord {
    #[primary_key]
    id: String,
    card_id: String,
    ts: i64,
    /// Process-monotonic insertion order, used as a tiebreaker so two lines that
    /// land in the same millisecond keep their append order instead of coming
    /// back in random (primary-key) order. `#[serde(default)]` so rows written
    /// before this field existed still deserialize.
    #[serde(default)]
    seq: i64,
    line: String,
}

/// Monotonic counter handing out [`TranscriptRecord::seq`] values. Process-global
/// (one database per process); seeded past any persisted value on `open` so it
/// stays monotonic across restarts.
static TRANSCRIPT_SEQ: AtomicI64 = AtomicI64::new(0);

/// The approved plan for a card, kept separately so resuming an implement run can
/// re-inject it (and so adding it doesn't change the `Card` record layout).
#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 5, version = 1, with = Json)]
#[native_db]
struct CardPlanRecord {
    #[primary_key]
    card_id: String,
    plan: String,
}

/// Per-card options that are set before a card starts. Kept in its own record
/// (not on `Card`) so adding it doesn't change the `Card` record layout, which
/// would break reading existing cards.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 6, version = 1, with = Json)]
#[native_db]
struct CardOptionsRecord {
    #[primary_key]
    card_id: String,
    /// Skip the design/plan phase and implement straight from the description.
    skip_plan: bool,
    /// Opt OUT of the automatic self-review pass that follows a finished
    /// implementation. Stored negatively so the default (auto-review ON) is the
    /// serde default, which also keeps records written before this field loadable.
    #[serde(default)]
    skip_auto_review: bool,
}

/// The managed copies of a card's attached images, kept in their own record so
/// adding it doesn't change the `Card` record layout. Paths point into the data
/// dir (see [`crate::infra::paths::attachments_dir`]), never into a project repo.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 7, version = 1, with = Json)]
#[native_db]
struct CardAttachmentsRecord {
    #[primary_key]
    card_id: String,
    paths: Vec<String>,
}

/// Per-card review state kept in its own record (not on `Card`, to avoid
/// changing its layout): the fixes recap shown on the merge step, the PR
/// comments awaiting agent triage (serialized JSON, transient between fetch and
/// the triage run's completion), and the implement run's hand-off to its reviewer.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[native_model(id = 8, version = 1, with = Json)]
#[native_db]
struct CardReviewRecord {
    #[primary_key]
    card_id: String,
    recap: String,
    pending_comments: String,
    /// Review-comment ids the last fix run addressed, stashed between applying
    /// the fixes and the run's completion so their GitHub threads can be resolved
    /// once the fix lands. `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pending_resolve: Vec<u64>,
    /// The implement run's hand-off (a serialized [`Handoff`]), shown on the
    /// awaiting-review step. Empty when the run emitted none. `#[serde(default)]`
    /// keeps older records loadable.
    #[serde(default)]
    handoff: String,
    /// Restart-log lines describing the fixes a launched fix run set out to
    /// apply, stashed until the run lands a commit — recording them up front
    /// would leave a durable "fix applied" claim behind a run that was
    /// cancelled or died. `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pending_qa: Vec<String>,
    /// The findings a launched fix run set out to address (serialized
    /// `Vec<FixItem>`), stashed until the run lands a commit — same rule as
    /// `pending_qa`, so a cancelled run leaves no checklist claiming it was
    /// asked for anything. `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pending_fix_items: String,
    /// The last fix run's report (a serialized [`FixReport`]): what it was asked
    /// for, joined to the outcomes it reported per finding. Shown at the merge
    /// gate and on the Done panel. `#[serde(default)]` keeps older records
    /// loadable.
    #[serde(default)]
    fix_outcomes: String,
}

/// The extra context of the current investigation round: the follow-up prompt
/// built from the prior conclusion and the earlier rounds. Kept so a retry of a
/// faulted round re-launches with the same context instead of silently
/// re-answering only the original description. Absent for the initial round.
/// Its own record so adding it doesn't change the `Card` record layout.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 11, version = 1, with = Json)]
#[native_db]
struct CardInvestigationRecord {
    #[primary_key]
    card_id: String,
    extra: String,
}

/// The task-specific extra of the last launched fix run (the conflict prompt,
/// the picked review comments, a requested change, the failing-checks logs).
/// Kept so a retry of a faulted fix run can restate the task: `relaunch`
/// rebuilds the prompt from scratch, and without this the resumed agent finds
/// finished work, changes nothing, and the no-commit guard fails the run again
/// — an unwinnable retry loop. Its own record so adding it doesn't change the
/// `Card` record layout.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 13, version = 1, with = Json)]
#[native_db]
struct CardFixExtraRecord {
    #[primary_key]
    card_id: String,
    extra: String,
}

/// The branch tip from before an in-flight update-from-base merged the base
/// in — where Cancel (or abandoning a faulted update) rewinds the branch to,
/// when nothing past it has been published. Its own record so adding it
/// doesn't change the `Card` record layout.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 14, version = 1, with = Json)]
#[native_db]
struct CardUpdateRecord {
    #[primary_key]
    card_id: String,
    /// Empty when the backend reported no head (nothing to rewind to).
    pre_merge_head: String,
    /// What a run parked on a question got through — shown on its question,
    /// kept apart from the fixes recap the gate underneath displays.
    #[serde(default)]
    progress: String,
}

/// A pull request the user is reviewing (someone else's PR). Its own top-level
/// record — distinct from `CardRecord` — because a foreign PR has no owned
/// branch/worktree/card. `project_id` is lifted for the per-project filter.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 9, version = 1, with = Json)]
#[native_db]
struct ReviewTaskRecord {
    #[primary_key]
    id: String,
    project_id: String,
    task: ReviewTask,
}

/// A one-off session (an ad-hoc agent chat in any folder). Its own top-level
/// record: a session has no project, card, branch or worktree.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 15, version = 1, with = Json)]
#[native_db]
struct SessionRecord {
    #[primary_key]
    id: String,
    session: Session,
}

/// PR numbers the user has dismissed from a project's review board, kept so the
/// poll never re-adds them (dismissals are permanent). Keyed by project.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[native_model(id = 10, version = 1, with = Json)]
#[native_db]
struct DismissedReviewsRecord {
    #[primary_key]
    project_id: String,
    pr_numbers: Vec<u64>,
}

/// A card's Agent Chat log: `question` stashes the pending question of an
/// in-flight run, and `history` collects every exchange once answered. Its own
/// record (not a field on [`CardReviewRecord`]) so adding it doesn't change an
/// existing record's layout. `history`/`superseded` are additive
/// `#[serde(default)]` fields — no version bump, the startup
/// `canonicalize_records()` refresh rewrites old rows; `answer` is legacy, a
/// pre-history row's single answer folded into `history` on read.
/// `pending_change` is the same kind of stash as `question`, for the change
/// request of an in-flight "Request changes" run (see [`Store::record_change`]).
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[native_model(id = 12, version = 1, with = Json)]
#[native_db]
struct CardAnswerRecord {
    #[primary_key]
    card_id: String,
    #[serde(default)]
    question: String,
    answer: String,
    #[serde(default)]
    history: Vec<QaExchange>,
    #[serde(default)]
    superseded: bool,
    #[serde(default)]
    pending_change: String,
    #[serde(default)]
    unread: bool,
    /// When the stashed `question` was sent, ms (`0` when none is stashed).
    #[serde(default)]
    question_at: i64,
    /// When the stashed `pending_change` was sent, ms.
    #[serde(default)]
    pending_change_at: i64,
}

impl CardAnswerRecord {
    /// The record's log, folding a legacy pre-`history` row's lone answer into
    /// a single exchange so an existing database keeps it.
    fn answers(self) -> CardAnswers {
        let exchanges = if self.history.is_empty() && !self.answer.is_empty() {
            vec![QaExchange {
                question: self.question,
                answer: self.answer,
                asked_at: 0,
                sent_at: 0,
                kind: ExchangeKind::Question,
            }]
        } else {
            self.history
        };
        CardAnswers {
            exchanges,
            superseded: self.superseded,
            unread: self.unread,
        }
    }
}

/// The UI's unsent drafts (see [`UiDrafts`]). A single row, like settings:
/// the app saves the whole map at once.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 16, version = 1, with = Json)]
#[native_db]
struct UiDraftsRecord {
    #[primary_key]
    id: u8,
    drafts: UiDrafts,
}

/// The API-credit counter's state (see [`CreditLedger`]). A single row.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[native_model(id = 17, version = 1, with = Json)]
#[native_db]
struct CreditLedgerRecord {
    #[primary_key]
    id: u8,
    ledger: CreditLedger,
}

/// What the API-credit counter keeps across restarts: the balance the user
/// entered (with what usine's credit runs spent since) and, per Claude
/// session, the cumulative `total_cost_usd` its last run reported. The CLI
/// restores a session's cost on `--resume`, so a resumed run's figure covers
/// the whole session — plan-billed turns included — and only the increase is
/// new spend.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct CreditLedger {
    #[serde(default)]
    pub balance: Option<CreditBalance>,
    #[serde(default)]
    pub session_costs: BTreeMap<String, SessionCost>,
}

/// A Claude session's latest cumulative cost, and when it was read (unix
/// seconds) — the oldest are dropped past a cap.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq)]
pub struct SessionCost {
    pub cost_usd: f64,
    pub at: i64,
}

const SETTINGS_ID: u8 = 1;
const UI_DRAFTS_ID: u8 = 1;
const CREDIT_LEDGER_ID: u8 = 1;

/// Model registry. Must be `'static` so the [`Database`] can be `'static` and
/// thus stored in a `Clone + Send + Sync` handle.
///
/// `ProjectRecord`/`CardRecord` are declared at `version = 2` (rather than 1) so
/// they keep addressing the tables an existing dev database already wrote. The
/// pre-release v1→v2 migration code was dropped: this app has never shipped, so
/// there is nothing in the wild still on the v1 layout.
static MODELS: LazyLock<Models> = LazyLock::new(|| {
    let mut models = Models::new();
    models
        .define::<ProjectRecord>()
        .expect("define ProjectRecord");
    models.define::<CardRecord>().expect("define CardRecord");
    models
        .define::<SettingsRecord>()
        .expect("define SettingsRecord");
    models
        .define::<TranscriptRecord>()
        .expect("define TranscriptRecord");
    models
        .define::<CardPlanRecord>()
        .expect("define CardPlanRecord");
    models
        .define::<CardOptionsRecord>()
        .expect("define CardOptionsRecord");
    models
        .define::<CardAttachmentsRecord>()
        .expect("define CardAttachmentsRecord");
    models
        .define::<CardReviewRecord>()
        .expect("define CardReviewRecord");
    models
        .define::<CardInvestigationRecord>()
        .expect("define CardInvestigationRecord");
    models
        .define::<CardFixExtraRecord>()
        .expect("define CardFixExtraRecord");
    models
        .define::<CardUpdateRecord>()
        .expect("define CardUpdateRecord");
    models
        .define::<ReviewTaskRecord>()
        .expect("define ReviewTaskRecord");
    models
        .define::<SessionRecord>()
        .expect("define SessionRecord");
    models
        .define::<DismissedReviewsRecord>()
        .expect("define DismissedReviewsRecord");
    models
        .define::<CardAnswerRecord>()
        .expect("define CardAnswerRecord");
    models
        .define::<UiDraftsRecord>()
        .expect("define UiDraftsRecord");
    models
        .define::<CreditLedgerRecord>()
        .expect("define CreditLedgerRecord");
    models
});

/// Minimum spacing between two reopen attempts: while the disk is still full a
/// reopen fails too, and hammering it on every UI poll would only spam logs.
const REOPEN_INTERVAL: Duration = Duration::from_secs(5);

thread_local! {
    /// Database read guards this thread currently holds. A reopen needs the
    /// write lock, so it must never be attempted while the same thread still
    /// holds a guard (a nested `Store` call) — that would self-deadlock.
    static HELD_GUARDS: Cell<usize> = const { Cell::new(0) };
    /// Write transactions this thread has begun, ever. [`Store::guarded`]
    /// compares it before/after a call to tell writes from reads: only a
    /// write's outcome says whether the disk accepts writes again.
    static WRITE_TXNS: Cell<u64> = const { Cell::new(0) };
}

/// A read handle on the open database. Counts itself in [`HELD_GUARDS`].
struct DbRef<'a> {
    guard: MappedRwLockReadGuard<'a, Database<'static>>,
}

impl<'a> DbRef<'a> {
    fn new(guard: MappedRwLockReadGuard<'a, Database<'static>>) -> Self {
        HELD_GUARDS.with(|h| h.set(h.get() + 1));
        DbRef { guard }
    }
}

impl DbRef<'_> {
    /// Shadows [`Database::rw_transaction`] to count the write in
    /// [`WRITE_TXNS`] — counted before beginning, so a write that fails to
    /// even start still counts as a failed write.
    #[allow(clippy::result_large_err)] // native_db's own signature
    fn rw_transaction(&self) -> db_type::Result<transaction::RwTransaction<'_>> {
        WRITE_TXNS.with(|w| w.set(w.get() + 1));
        self.guard.rw_transaction()
    }
}

impl Drop for DbRef<'_> {
    fn drop(&mut self) {
        HELD_GUARDS.with(|h| h.set(h.get().saturating_sub(1)));
    }
}

impl std::ops::Deref for DbRef<'_> {
    type Target = Database<'static>;
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

struct StoreInner {
    /// `None` only after a reopen failed (the old handle is always dropped
    /// first — redb's file lock forbids two handles on one file).
    db: RwLock<Option<Database<'static>>>,
    /// The database file; `None` for in-memory stores, which never reopen.
    path: Option<PathBuf>,
    last_reopen: Mutex<Option<Instant>>,
    /// A write hit a storage failure and no write has succeeded since. Only a
    /// successful write clears it: after a failure the reopened handle can
    /// usually still read while every write keeps failing (disk full).
    write_failing: AtomicBool,
    /// The database could not be opened or read (failed reopen, or a storage
    /// failure in a read-only call). Cleared by a successful reopen or call.
    unavailable: AtomicBool,
    last_error: Mutex<Option<String>>,
    #[cfg(test)]
    reopen_attempts: std::sync::atomic::AtomicUsize,
}

/// Read-only view of a [`Store`]'s health; see [`Store::health_probe`].
#[derive(Clone)]
pub struct StoreHealth {
    inner: Arc<StoreInner>,
}

impl StoreHealth {
    /// `(healthy, cause)`: the cause is set only while unhealthy.
    pub fn health(&self) -> (bool, Option<String>) {
        let healthy = !self.inner.write_failing.load(Ordering::Relaxed)
            && !self.inner.unavailable.load(Ordering::Relaxed);
        let err = if healthy {
            None
        } else {
            self.inner.last_error.lock().ok().and_then(|e| e.clone())
        };
        (healthy, err)
    }
}

/// Handle on the Usine database. Cheap to clone.
///
/// Self-healing: once redb hits an I/O error (e.g. ENOSPC) it poisons the
/// handle — every later call fails with `PreviousIo` until the database is
/// closed and reopened. Every public method therefore runs through
/// [`Store::guarded`], which reopens the file after a storage I/O failure so
/// the store recovers by itself once the underlying problem is gone.
#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

impl Store {
    fn from_db(db: Database<'static>, path: Option<PathBuf>) -> Self {
        Store {
            inner: Arc::new(StoreInner {
                db: RwLock::new(Some(db)),
                path,
                last_reopen: Mutex::new(None),
                write_failing: AtomicBool::new(false),
                unavailable: AtomicBool::new(false),
                last_error: Mutex::new(None),
                #[cfg(test)]
                reopen_attempts: Default::default(),
            }),
        }
    }

    /// Open (creating if needed) a database file at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = Builder::new().create(&MODELS, path)?;
        let store = Store::from_db(db, Some(path.to_path_buf()));
        store.seed_transcript_seq();
        Ok(store)
    }

    /// In-memory database (used by tests).
    pub fn open_in_memory() -> Result<Self> {
        let db = Builder::new().create_in_memory(&MODELS)?;
        Ok(Store::from_db(db, None))
    }

    /// Whether the last database call succeeded, and the cause of the most
    /// recent storage failure (kept for display while unhealthy).
    pub fn health(&self) -> (bool, Option<String>) {
        self.health_probe().health()
    }

    /// A handle that can only read [`Store::health`] — for the UI, which
    /// otherwise never touches the store.
    pub fn health_probe(&self) -> StoreHealth {
        StoreHealth {
            inner: self.inner.clone(),
        }
    }

    /// The open database. Recursive read so nested `Store` calls on one thread
    /// never wait behind a queued reopen. An empty slot (a previous reopen
    /// failed) is retried here, rate-limited.
    fn db(&self) -> Result<DbRef<'_>> {
        {
            let g = self.inner.db.read_recursive();
            if let Ok(g) = RwLockReadGuard::try_map(g, |o| o.as_ref()) {
                return Ok(DbRef::new(g));
            }
        }
        self.reopen();
        let g = self.inner.db.read_recursive();
        match RwLockReadGuard::try_map(g, |o| o.as_ref()) {
            Ok(g) => Ok(DbRef::new(g)),
            Err(_) => Err(CoreError::DbUnavailable(
                self.inner
                    .last_error
                    .lock()
                    .ok()
                    .and_then(|e| e.clone())
                    .unwrap_or_else(|| "database is closed".into()),
            )),
        }
    }

    /// Close and reopen the database file, clearing redb's sticky I/O-failure
    /// state. Rate-limited to one attempt per [`REOPEN_INTERVAL`]; a no-op for
    /// in-memory stores and while this thread still holds a database guard.
    fn reopen(&self) {
        let Some(path) = self.inner.path.as_ref() else {
            return;
        };
        if HELD_GUARDS.with(|h| h.get()) > 0 {
            return;
        }
        {
            let Ok(mut last) = self.inner.last_reopen.lock() else {
                return;
            };
            if last.is_some_and(|t| t.elapsed() < REOPEN_INTERVAL) {
                return;
            }
            *last = Some(Instant::now());
        }
        #[cfg(test)]
        self.inner.reopen_attempts.fetch_add(1, Ordering::Relaxed);
        // Waits for in-flight transactions (their guards) to finish.
        let mut slot = self.inner.db.write();
        // Drop the old handle first: it holds redb's file lock, and a second
        // open of the same file would fail with `DatabaseAlreadyOpen`.
        drop(slot.take());
        match Builder::new().create(&MODELS, path) {
            Ok(db) => {
                tracing::warn!("database reopened after a storage failure");
                *slot = Some(db);
                // The file opens again; a pending write failure still stands
                // until a write actually succeeds.
                self.inner.unavailable.store(false, Ordering::Relaxed);
            }
            Err(e) => {
                let e = CoreError::from(e);
                tracing::error!("database reopen failed: {e}");
                if let Ok(mut last) = self.inner.last_error.lock() {
                    *last = Some(e.to_string());
                }
                self.inner.unavailable.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Run one database operation, tracking health. A storage I/O failure
    /// marks the store unhealthy and reopens it, then returns the original
    /// error. A success clears only what it proves: a read clears
    /// `unavailable`, but `write_failing` needs a successful write — the operation is never retried (mutate closures are `FnOnce`,
    /// and with the disk still full it would fail again anyway); the next call
    /// simply lands on the fresh handle.
    fn guarded<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let writes_before = WRITE_TXNS.with(|w| w.get());
        let res = f();
        let wrote = WRITE_TXNS.with(|w| w.get()) != writes_before;
        match &res {
            Ok(_) => {
                self.inner.unavailable.store(false, Ordering::Relaxed);
                if wrote {
                    self.inner.write_failing.store(false, Ordering::Relaxed);
                }
            }
            Err(e) if e.is_storage_io() => {
                tracing::error!("database storage failure: {e}");
                if let Ok(mut last) = self.inner.last_error.lock() {
                    *last = Some(e.to_string());
                }
                let flag = if wrote {
                    &self.inner.write_failing
                } else {
                    &self.inner.unavailable
                };
                flag.store(true, Ordering::Relaxed);
                self.reopen();
            }
            Err(_) => {}
        }
        res
    }

    /// Test hook: force a reopen now, bypassing the rate limit.
    #[cfg(test)]
    fn force_reopen(&self) {
        *self.inner.last_reopen.lock().unwrap() = None;
        self.reopen();
    }

    /// Advance the global transcript sequence past any value already on disk so
    /// new lines always sort after restored ones.
    fn seed_transcript_seq(&self) {
        let mut max = 0i64;
        if let Ok(db) = self.db() {
            if let Ok(r) = db.r_transaction() {
                if let Ok(scan) = r.scan().primary::<TranscriptRecord>() {
                    if let Ok(all) = scan.all() {
                        for rec in all.flatten() {
                            max = max.max(rec.seq);
                        }
                    }
                }
            }
        }
        TRANSCRIPT_SEQ.fetch_max(max + 1, Ordering::Relaxed);
    }

    /// Rewrite every in-place-mutated record in canonical (decode→encode) form.
    ///
    /// native_db's `update`/`remove` re-encode the value and compare it
    /// byte-for-byte against the stored bytes; a record written before a newer
    /// `#[serde(default)]` field existed — or with a float that no longer
    /// round-trips — isn't a fixed point, so the next edit or delete fails with
    /// `IncorrectInputData`. Refreshing at startup makes each record a fixed point
    /// so later writes always land. Append-only transcripts are excluded: they're
    /// high-volume and never updated in place.
    pub fn canonicalize_records(&self) {
        self.refresh_type::<SettingsRecord>();
        self.refresh_type::<ProjectRecord>();
        self.refresh_type::<CardRecord>();
        self.refresh_type::<ReviewTaskRecord>();
        self.refresh_type::<SessionRecord>();
        self.refresh_type::<CardPlanRecord>();
        self.refresh_type::<CardOptionsRecord>();
        self.refresh_type::<CardAttachmentsRecord>();
        self.refresh_type::<CardReviewRecord>();
        self.refresh_type::<DismissedReviewsRecord>();
        self.refresh_type::<CardAnswerRecord>();
        self.refresh_type::<UiDraftsRecord>();
        self.refresh_type::<CreditLedgerRecord>();
    }

    /// Refresh one record type in its own transaction, best-effort: an undecodable
    /// record (or a commit failure) leaves that type untouched rather than
    /// blocking the rest.
    fn refresh_type<T: ToInput + std::fmt::Debug>(&self) {
        let Ok(db) = self.db() else {
            return;
        };
        let Ok(rw) = db.rw_transaction() else {
            return;
        };
        if rw.refresh::<T>().is_ok() {
            let _ = rw.commit();
        }
    }

    // --- settings -------------------------------------------------------

    /// Whether a settings record has ever been written — i.e. this is NOT a
    /// first startup. [`Self::settings`] hides absence behind `Default`, so
    /// first-run detection needs this explicit probe.
    pub fn has_settings(&self) -> Result<bool> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<SettingsRecord> = r.get().primary(SETTINGS_ID)?;
            Ok(rec.is_some())
        })
    }

    pub fn settings(&self) -> Result<AppSettings> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<SettingsRecord> = r.get().primary(SETTINGS_ID)?;
            Ok(rec.map(|r| r.settings).unwrap_or_default())
        })
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        self.guarded(|| {
            let rec = SettingsRecord {
                id: SETTINGS_ID,
                settings: settings.clone(),
            };
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<SettingsRecord> = rw.get().primary(SETTINGS_ID)?;
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    // --- UI drafts ------------------------------------------------------

    pub fn ui_drafts(&self) -> Result<UiDrafts> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<UiDraftsRecord> = r.get().primary(UI_DRAFTS_ID)?;
            Ok(rec.map(|r| r.drafts).unwrap_or_default())
        })
    }

    pub fn save_ui_drafts(&self, drafts: &UiDrafts) -> Result<()> {
        self.guarded(|| {
            let rec = UiDraftsRecord {
                id: UI_DRAFTS_ID,
                drafts: drafts.clone(),
            };
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<UiDraftsRecord> = rw.get().primary(UI_DRAFTS_ID)?;
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    // --- API credit counter ---------------------------------------------

    pub fn credit_ledger(&self) -> Result<CreditLedger> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CreditLedgerRecord> = r.get().primary(CREDIT_LEDGER_ID)?;
            Ok(rec.map(|r| r.ledger).unwrap_or_default())
        })
    }

    pub fn save_credit_ledger(&self, ledger: &CreditLedger) -> Result<()> {
        self.guarded(|| {
            let rec = CreditLedgerRecord {
                id: CREDIT_LEDGER_ID,
                ledger: ledger.clone(),
            };
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CreditLedgerRecord> = rw.get().primary(CREDIT_LEDGER_ID)?;
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    // --- projects -------------------------------------------------------

    pub fn list_projects(&self) -> Result<Vec<Project>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = Vec::new();
            for rec in r.scan().primary::<ProjectRecord>()?.all()? {
                out.push(rec?.project);
            }
            out.sort_by_key(|p| p.name.to_lowercase());
            Ok(out)
        })
    }

    pub fn get_project(&self, id: Uuid) -> Result<Project> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<ProjectRecord> = r.get().primary(id.to_string())?;
            rec.map(|r| r.project)
                .ok_or_else(|| CoreError::NotFound(format!("project {id}")))
        })
    }

    pub fn upsert_project(&self, project: &Project) -> Result<()> {
        self.guarded(|| {
            let rec = ProjectRecord {
                id: project.id.to_string(),
                project: project.clone(),
            };
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<ProjectRecord> = rw.get().primary(rec.id.clone())?;
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    pub fn delete_project(&self, id: Uuid) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            // Remove the project.
            if let Some(rec) = rw.get().primary::<ProjectRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            // Cascade to its cards.
            let cards: Vec<CardRecord> = rw
                .scan()
                .primary::<CardRecord>()?
                .all()?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for card in cards.into_iter().filter(|c| c.card.project_id == id) {
                rw.remove(card)?;
            }
            // Cascade to its review tasks.
            let reviews: Vec<ReviewTaskRecord> = rw
                .scan()
                .primary::<ReviewTaskRecord>()?
                .all()?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for review in reviews.into_iter().filter(|r| r.task.project_id == id) {
                rw.remove(review)?;
            }
            // Cascade to its dismissed-review record.
            if let Some(rec) = rw.get().primary::<DismissedReviewsRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            rw.commit()?;
            Ok(())
        })
    }

    // --- cards ----------------------------------------------------------

    pub fn list_cards(&self) -> Result<Vec<Card>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = Vec::new();
            let mut skipped = 0usize;
            for rec in r.scan().primary::<CardRecord>()?.all()? {
                match rec {
                    Ok(r) => out.push(r.card),
                    // Never let a single undecodable record (e.g. a schema drift left
                    // by an intermediate dev build) blank the entire board — skip it
                    // and load the rest.
                    Err(e) => {
                        skipped += 1;
                        tracing::warn!("skipping undecodable card record: {e}");
                    }
                }
            }
            if skipped > 0 {
                tracing::warn!("{skipped} card record(s) could not be decoded and were skipped");
            }
            Ok(out)
        })
    }

    pub fn list_cards_for_project(&self, project_id: Uuid) -> Result<Vec<Card>> {
        self.guarded(|| {
            Ok(self
                .list_cards()?
                .into_iter()
                .filter(|c| c.project_id == project_id)
                .collect())
        })
    }

    pub fn get_card(&self, id: Uuid) -> Result<Card> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardRecord> = r.get().primary(id.to_string())?;
            rec.map(|r| r.card)
                .ok_or_else(|| CoreError::NotFound(format!("card {id}")))
        })
    }

    pub fn upsert_card(&self, card: &Card) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardRecord> = rw.get().primary(card.id.to_string())?;
            let mut card = card.clone();
            card.stamp_transition(old.as_ref().map(|o| &o.card), crate::now_millis());
            let rec = CardRecord {
                id: card.id.to_string(),
                project_id: card.project_id.to_string(),
                card,
            };
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// Atomically read-modify-write a card inside a single transaction. Use this
    /// instead of `get_card` + mutate + `upsert_card` whenever a card may be
    /// touched concurrently (the executor's run actors and dispatch tasks both
    /// mutate cards): the separate-transaction pattern is a lost-update race,
    /// while this serializes through one rw-transaction. Returns the new card.
    pub fn mutate_card<F>(&self, id: Uuid, f: F) -> Result<Card>
    where
        F: FnOnce(&mut Card) -> Result<()>,
    {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: CardRecord = rw
                .get()
                .primary(id.to_string())?
                .ok_or_else(|| CoreError::NotFound(format!("card {id}")))?;
            let mut card = old.card.clone();
            f(&mut card)?;
            card.stamp_transition(Some(&old.card), crate::now_millis());
            let rec = CardRecord {
                id: card.id.to_string(),
                project_id: card.project_id.to_string(),
                card: card.clone(),
            };
            rw.update(old, rec)?;
            rw.commit()?;
            Ok(card)
        })
    }

    pub fn delete_card(&self, id: Uuid) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            if let Some(rec) = rw.get().primary::<CardRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            remove_transcript(&rw, id)?;
            if let Some(rec) = rw.get().primary::<CardPlanRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            if let Some(rec) = rw.get().primary::<CardOptionsRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            if let Some(rec) = rw.get().primary::<CardAttachmentsRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            if let Some(rec) = rw.get().primary::<CardReviewRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            if let Some(rec) = rw.get().primary::<CardAnswerRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            if let Some(rec) = rw
                .get()
                .primary::<CardInvestigationRecord>(id.to_string())?
            {
                rw.remove(rec)?;
            }
            if let Some(rec) = rw.get().primary::<CardUpdateRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            rw.commit()?;
            Ok(())
        })
    }

    // --- plans ----------------------------------------------------------

    pub fn save_plan(&self, card_id: Uuid, plan: &str) -> Result<()> {
        self.guarded(|| {
            let rec = CardPlanRecord {
                card_id: card_id.to_string(),
                plan: plan.to_string(),
            };
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardPlanRecord> = rw.get().primary(rec.card_id.clone())?;
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    pub fn get_plan(&self, card_id: Uuid) -> Result<Option<String>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardPlanRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec.map(|r| r.plan))
        })
    }

    /// Drop the card's saved plan. Used by "back to the starting block", where the
    /// plan is a run artifact of the attempt being discarded — leaving it behind
    /// would feed a stale plan to the next run's prompt. Idempotent.
    pub fn delete_plan(&self, card_id: Uuid) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            if let Some(rec) = rw.get().primary::<CardPlanRecord>(card_id.to_string())? {
                rw.remove(rec)?;
            }
            rw.commit()?;
            Ok(())
        })
    }

    // --- Agent Chat answers ---------------------------------------------

    /// Stash the question a starting Agent Chat run will answer; `set_answer`
    /// completes it when the run finishes and the earlier exchanges are kept.
    /// An empty `question` clears the stash without touching the log.
    pub fn set_question(&self, card_id: Uuid, question: &str) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardAnswerRecord> = rw.get().primary(card_id.to_string())?;
            // Fold a legacy row's lone `answer` into `history` here too: carrying it
            // over untouched would leave the read-side fold pairing that old answer
            // with the *new* pending question.
            let prior = old
                .clone()
                .map(CardAnswerRecord::answers)
                .unwrap_or_default();
            let rec = CardAnswerRecord {
                card_id: card_id.to_string(),
                question: question.to_string(),
                answer: String::new(),
                history: prior.exchanges,
                superseded: prior.superseded,
                pending_change: old
                    .as_ref()
                    .map(|o| o.pending_change.clone())
                    .unwrap_or_default(),
                unread: prior.unread,
                question_at: if question.is_empty() {
                    0
                } else {
                    crate::now_millis()
                },
                pending_change_at: old.as_ref().map_or(0, |o| o.pending_change_at),
            };
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// The stashed question of the in-flight Agent Chat run.
    pub fn get_question(&self, card_id: Uuid) -> Result<Option<String>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardAnswerRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec.map(|r| r.question).filter(|s: &String| !s.is_empty()))
        })
    }

    /// Append an answered exchange to the card's log, consuming the stashed
    /// question and clearing `superseded` (this answer describes current work).
    /// Unbounded: the log is only dropped by "back to start" or card removal.
    pub fn set_answer(&self, card_id: Uuid, answer: &str) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardAnswerRecord> = rw.get().primary(card_id.to_string())?;
            let mut history = old
                .as_ref()
                .map(|o| o.clone().answers().exchanges)
                .unwrap_or_default();
            history.push(QaExchange {
                question: old.as_ref().map(|o| o.question.clone()).unwrap_or_default(),
                answer: answer.to_string(),
                asked_at: crate::now_millis(),
                sent_at: old.as_ref().map_or(0, |o| o.question_at),
                kind: ExchangeKind::Question,
            });
            let rec = CardAnswerRecord {
                card_id: card_id.to_string(),
                question: String::new(),
                answer: String::new(),
                history,
                superseded: false,
                pending_change: old
                    .as_ref()
                    .map(|o| o.pending_change.clone())
                    .unwrap_or_default(),
                // The board flags it until the card is opened.
                unread: true,
                question_at: 0,
                pending_change_at: old.as_ref().map_or(0, |o| o.pending_change_at),
            };
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// Stash the change request a starting "Request changes" run will apply;
    /// [`Store::record_change`] turns it into a log entry when the run lands.
    /// Its presence is also what marks the run as a change run (a recap of its
    /// own instead of a new hand-off). An empty `feedback` clears the stash
    /// without touching the log.
    pub fn set_pending_change(&self, card_id: Uuid, feedback: &str) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardAnswerRecord> = rw.get().primary(card_id.to_string())?;
            match old {
                Some(old) => {
                    let rec = CardAnswerRecord {
                        pending_change: feedback.to_string(),
                        pending_change_at: if feedback.is_empty() {
                            0
                        } else {
                            crate::now_millis()
                        },
                        ..old.clone()
                    };
                    rw.update(old, rec)?;
                }
                // Nothing to clear on a card that never had a record.
                None if feedback.is_empty() => {}
                None => rw.insert(CardAnswerRecord {
                    card_id: card_id.to_string(),
                    pending_change: feedback.to_string(),
                    pending_change_at: crate::now_millis(),
                    ..Default::default()
                })?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// The stashed change request of the in-flight change run.
    pub fn get_pending_change(&self, card_id: Uuid) -> Result<Option<String>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardAnswerRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec
                .map(|r| r.pending_change)
                .filter(|s: &String| !s.is_empty()))
        })
    }

    /// Append a change entry to the card's log: the stashed request paired with
    /// the run's recap. Consumes the stash and clears `superseded` — the recap
    /// describes the work as it now stands.
    pub fn record_change(&self, card_id: Uuid, recap: &str) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardAnswerRecord> = rw.get().primary(card_id.to_string())?;
            let mut history = old
                .as_ref()
                .map(|o| o.clone().answers().exchanges)
                .unwrap_or_default();
            history.push(QaExchange {
                question: old
                    .as_ref()
                    .map(|o| o.pending_change.clone())
                    .unwrap_or_default(),
                answer: recap.to_string(),
                asked_at: crate::now_millis(),
                sent_at: old.as_ref().map_or(0, |o| o.pending_change_at),
                kind: ExchangeKind::Change,
            });
            let rec = CardAnswerRecord {
                card_id: card_id.to_string(),
                // A question stashed alongside is left for its own run to consume.
                question: old.as_ref().map(|o| o.question.clone()).unwrap_or_default(),
                answer: String::new(),
                history,
                superseded: false,
                pending_change: String::new(),
                unread: old.as_ref().is_some_and(|o| o.unread),
                question_at: old.as_ref().map_or(0, |o| o.question_at),
                pending_change_at: 0,
            };
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// Append the recap of an update-from-base run that carried no note to the
    /// card's log, titled after the base it merged. Clears `superseded` (the
    /// recap describes the work as it now stands); a stashed question or
    /// change request is left for its own run.
    pub fn record_update(&self, card_id: Uuid, base: &str, recap: &str) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardAnswerRecord> = rw.get().primary(card_id.to_string())?;
            let mut history = old
                .as_ref()
                .map(|o| o.clone().answers().exchanges)
                .unwrap_or_default();
            history.push(QaExchange {
                question: format!("Update from {base}"),
                answer: recap.to_string(),
                asked_at: crate::now_millis(),
                sent_at: 0,
                kind: ExchangeKind::Update,
            });
            let rec = match &old {
                Some(o) => CardAnswerRecord {
                    history,
                    superseded: false,
                    ..o.clone()
                },
                None => CardAnswerRecord {
                    card_id: card_id.to_string(),
                    history,
                    ..Default::default()
                },
            };
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// The card's most recent answer, if it has ever answered a question.
    pub fn get_answer(&self, card_id: Uuid) -> Result<Option<String>> {
        self.guarded(|| {
            Ok(self
                .get_answers(card_id)?
                .exchanges
                .pop()
                .map(|e| e.answer)
                .filter(|s: &String| !s.is_empty()))
        })
    }

    /// A card's whole Agent Chat log (empty when it has never answered).
    pub fn get_answers(&self, card_id: Uuid) -> Result<CardAnswers> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardAnswerRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec.map(CardAnswerRecord::answers).unwrap_or_default())
        })
    }

    /// Mark the log as superseded by a write run: the exchanges stay, but the
    /// panel stops showing any of them expanded — and an unread answer is no
    /// longer worth pointing at, since the work changed since. Idempotent.
    pub fn supersede_answers(&self, card_id: Uuid) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            if let Some(old) = rw.get().primary::<CardAnswerRecord>(card_id.to_string())? {
                let rec = CardAnswerRecord {
                    superseded: true,
                    unread: false,
                    ..old.clone()
                };
                rw.update(old, rec)?;
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// Mark the card's latest answer as read (the card was opened). Returns
    /// whether anything changed, so callers only notify on a real transition.
    pub fn mark_answers_read(&self, card_id: Uuid) -> Result<bool> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let changed = match rw.get().primary::<CardAnswerRecord>(card_id.to_string())? {
                Some(old) if old.unread => {
                    let rec = CardAnswerRecord {
                        unread: false,
                        ..old.clone()
                    };
                    rw.update(old, rec)?;
                    true
                }
                _ => false,
            };
            rw.commit()?;
            Ok(changed)
        })
    }

    /// Drop a card's whole Agent Chat log (used by "back to start"). Idempotent.
    pub fn delete_answer(&self, card_id: Uuid) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            if let Some(rec) = rw.get().primary::<CardAnswerRecord>(card_id.to_string())? {
                rw.remove(rec)?;
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// Every card's Agent Chat log, keyed by card id (loaded once at startup).
    /// Cards with nothing answered yet are skipped.
    pub fn all_answers(&self) -> Result<HashMap<Uuid, CardAnswers>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = HashMap::new();
            for rec in r.scan().primary::<CardAnswerRecord>()?.all()? {
                let rec = rec?;
                let Ok(id) = Uuid::parse_str(&rec.card_id) else {
                    continue;
                };
                let answers = rec.answers();
                if answers.exchanges.is_empty() {
                    continue;
                }
                out.insert(id, answers);
            }
            Ok(out)
        })
    }

    // --- investigation context ------------------------------------------

    /// Stash (or, with `None`, clear) the current investigation round's extra
    /// context so a retry re-launches the same round (see the record's doc).
    pub fn set_investigation_extra(&self, card_id: Uuid, extra: Option<&str>) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardInvestigationRecord> = rw.get().primary(card_id.to_string())?;
            match (old, extra) {
                (old, Some(extra)) => {
                    let rec = CardInvestigationRecord {
                        card_id: card_id.to_string(),
                        extra: extra.to_string(),
                    };
                    match old {
                        Some(old) => rw.update(old, rec)?,
                        None => rw.insert(rec)?,
                    }
                }
                (Some(old), None) => rw.remove(old).map(|_| ())?,
                (None, None) => {}
            }
            rw.commit()?;
            Ok(())
        })
    }

    pub fn get_investigation_extra(&self, card_id: Uuid) -> Result<Option<String>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardInvestigationRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec.map(|r| r.extra))
        })
    }

    // --- fix-run context ------------------------------------------------

    /// Stash (or, with `None`, clear) the task-specific extra of a fix run so a
    /// retry re-launches with the same task (see the record's doc).
    pub fn set_fix_extra(&self, card_id: Uuid, extra: Option<&str>) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardFixExtraRecord> = rw.get().primary(card_id.to_string())?;
            match (old, extra) {
                (old, Some(extra)) => {
                    let rec = CardFixExtraRecord {
                        card_id: card_id.to_string(),
                        extra: extra.to_string(),
                    };
                    match old {
                        Some(old) => rw.update(old, rec)?,
                        None => rw.insert(rec)?,
                    }
                }
                (Some(old), None) => rw.remove(old).map(|_| ())?,
                (None, None) => {}
            }
            rw.commit()?;
            Ok(())
        })
    }

    pub fn get_fix_extra(&self, card_id: Uuid) -> Result<Option<String>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardFixExtraRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec.map(|r| r.extra))
        })
    }

    // --- update-from-base origin ----------------------------------------

    /// Record (or, with `None`, clear) the pre-merge commit of an in-flight
    /// update-from-base (see the record's doc).
    pub fn set_update_origin(&self, card_id: Uuid, pre_merge_head: Option<&str>) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardUpdateRecord> = rw.get().primary(card_id.to_string())?;
            match (old, pre_merge_head) {
                (old, Some(head)) => {
                    // A new update starts with no progress of its own.
                    let rec = CardUpdateRecord {
                        card_id: card_id.to_string(),
                        pre_merge_head: head.to_string(),
                        progress: String::new(),
                    };
                    match old {
                        Some(old) => rw.update(old, rec)?,
                        None => rw.insert(rec)?,
                    }
                }
                (Some(old), None) => rw.remove(old).map(|_| ())?,
                (None, None) => {}
            }
            rw.commit()?;
            Ok(())
        })
    }

    pub fn get_update_origin(&self, card_id: Uuid) -> Result<Option<String>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardUpdateRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec.map(|r| r.pre_merge_head).filter(|h| !h.is_empty()))
        })
    }

    /// Record what an in-flight update's run got through before it stopped on
    /// a question (empty clears it). Dropped with the rest of the update's
    /// record when it lands or is cancelled.
    pub fn set_update_progress(&self, card_id: Uuid, progress: &str) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardUpdateRecord> = rw.get().primary(card_id.to_string())?;
            match old {
                Some(old) => {
                    let rec = CardUpdateRecord {
                        progress: progress.to_string(),
                        ..old.clone()
                    };
                    rw.update(old, rec)?;
                }
                None if progress.is_empty() => {}
                None => rw.insert(CardUpdateRecord {
                    card_id: card_id.to_string(),
                    pre_merge_head: String::new(),
                    progress: progress.to_string(),
                })?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// All in-flight updates' parked progress, keyed by card id (loaded once
    /// at startup).
    pub fn all_update_progress(&self) -> Result<HashMap<Uuid, String>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = HashMap::new();
            for rec in r.scan().primary::<CardUpdateRecord>()?.all()? {
                let rec = rec?;
                if rec.progress.is_empty() {
                    continue;
                }
                if let Ok(id) = Uuid::parse_str(&rec.card_id) {
                    out.insert(id, rec.progress);
                }
            }
            Ok(out)
        })
    }

    // --- per-card options ----------------------------------------------

    /// Whether the card should skip planning and implement directly. Defaults to
    /// `false` for cards that have never had an option set.
    pub fn get_skip_plan(&self, card_id: Uuid) -> Result<bool> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardOptionsRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec.map(|r| r.skip_plan).unwrap_or(false))
        })
    }

    /// All stored skip-plan flags, keyed by card id. The UI loads this once at
    /// startup into a signal so it never reads the store on its own thread.
    pub fn skip_plan_flags(&self) -> Result<HashMap<Uuid, bool>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = HashMap::new();
            for rec in r.scan().primary::<CardOptionsRecord>()?.all()? {
                let rec = rec?;
                if let Ok(id) = Uuid::parse_str(&rec.card_id) {
                    out.insert(id, rec.skip_plan);
                }
            }
            Ok(out)
        })
    }

    pub fn set_skip_plan(&self, card_id: Uuid, skip_plan: bool) -> Result<()> {
        self.guarded(|| self.mutate_options(card_id, |o| o.skip_plan = skip_plan))
    }

    /// Whether the card auto-starts its self-review pass when the implementation
    /// finishes. On by default; the toggle stores the opt-out.
    pub fn get_auto_review(&self, card_id: Uuid) -> Result<bool> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardOptionsRecord> = r.get().primary(card_id.to_string())?;
            Ok(!rec.map(|r| r.skip_auto_review).unwrap_or(false))
        })
    }

    /// All stored auto-review flags (true = auto-review on), keyed by card id.
    /// Loaded once at startup into a UI signal, like [`Self::skip_plan_flags`].
    pub fn auto_review_flags(&self) -> Result<HashMap<Uuid, bool>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = HashMap::new();
            for rec in r.scan().primary::<CardOptionsRecord>()?.all()? {
                let rec = rec?;
                if let Ok(id) = Uuid::parse_str(&rec.card_id) {
                    out.insert(id, !rec.skip_auto_review);
                }
            }
            Ok(out)
        })
    }

    pub fn set_auto_review(&self, card_id: Uuid, auto: bool) -> Result<()> {
        self.guarded(|| self.mutate_options(card_id, |o| o.skip_auto_review = !auto))
    }

    /// Read-modify-write the card's options record so setting one option can't
    /// reset the others to their defaults.
    fn mutate_options(&self, card_id: Uuid, f: impl FnOnce(&mut CardOptionsRecord)) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardOptionsRecord> = rw.get().primary(card_id.to_string())?;
            let mut rec = old.clone().unwrap_or(CardOptionsRecord {
                card_id: card_id.to_string(),
                skip_plan: false,
                skip_auto_review: false,
            });
            f(&mut rec);
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    // --- attachments ----------------------------------------------------

    pub fn get_attachments(&self, card_id: Uuid) -> Result<Vec<PathBuf>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardAttachmentsRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec
                .map(|r| r.paths.into_iter().map(PathBuf::from).collect())
                .unwrap_or_default())
        })
    }

    pub fn set_attachments(&self, card_id: Uuid, paths: &[PathBuf]) -> Result<()> {
        self.guarded(|| {
            let rec = CardAttachmentsRecord {
                card_id: card_id.to_string(),
                paths: paths
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
            };
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardAttachmentsRecord> = rw.get().primary(rec.card_id.clone())?;
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// Drop `paths` from an id's attachment list in one transaction and return
    /// what remains — how a session message consumes the files it was sent
    /// with, so a file attached while the send was in flight stays staged.
    pub fn unstage_attachments(&self, card_id: Uuid, paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardAttachmentsRecord> = rw.get().primary(card_id.to_string())?;
            let Some(old) = old else {
                return Ok(Vec::new());
            };
            let remaining: Vec<PathBuf> = old
                .paths
                .iter()
                .map(PathBuf::from)
                .filter(|p| !paths.contains(p))
                .collect();
            if remaining.is_empty() {
                rw.remove(old)?;
            } else {
                let new = CardAttachmentsRecord {
                    card_id: old.card_id.clone(),
                    paths: remaining
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect(),
                };
                rw.update(old, new)?;
            }
            rw.commit()?;
            Ok(remaining)
        })
    }

    /// All cards' attachments, keyed by card id. Loaded once into a signal at
    /// startup so the UI never reads the store on its own thread.
    pub fn all_attachments(&self) -> Result<HashMap<Uuid, Vec<PathBuf>>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = HashMap::new();
            for rec in r.scan().primary::<CardAttachmentsRecord>()?.all()? {
                let rec = rec?;
                if let Ok(id) = Uuid::parse_str(&rec.card_id) {
                    out.insert(id, rec.paths.into_iter().map(PathBuf::from).collect());
                }
            }
            Ok(out)
        })
    }

    /// Ids of every card, session and review task — the owners an attachment
    /// record can belong to. `None` when any of those records fails to decode:
    /// its id is then unknowable, so a caller deleting "orphans" must not run.
    pub fn attachment_owner_ids(&self) -> Result<Option<std::collections::HashSet<Uuid>>> {
        self.guarded(|| {
            fn collect<T: ToInput>(
                r: &transaction::RTransaction,
                id_of: impl Fn(&T) -> Option<Uuid>,
                out: &mut std::collections::HashSet<Uuid>,
            ) -> Result<bool> {
                for rec in r.scan().primary::<T>()?.all()? {
                    match rec {
                        Ok(rec) => out.extend(id_of(&rec)),
                        Err(_) => return Ok(false),
                    }
                }
                Ok(true)
            }
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = std::collections::HashSet::new();
            let complete = collect::<CardRecord>(&r, |c| Some(c.card.id), &mut out)?
                && collect::<SessionRecord>(&r, |s| Some(s.session.id), &mut out)?
                && collect::<ReviewTaskRecord>(&r, |t| Some(t.task.id), &mut out)?;
            Ok(complete.then_some(out))
        })
    }

    // --- PR review (recap + pending triage comments) --------------------

    /// Read-modify-write the card's review record, preserving the untouched field.
    fn mutate_review<F: FnOnce(&mut CardReviewRecord)>(&self, card_id: Uuid, f: F) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<CardReviewRecord> = rw.get().primary(card_id.to_string())?;
            let mut rec = old.clone().unwrap_or_else(|| CardReviewRecord {
                card_id: card_id.to_string(),
                ..Default::default()
            });
            f(&mut rec);
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    pub fn set_review_recap(&self, card_id: Uuid, recap: &str) -> Result<()> {
        self.guarded(|| self.mutate_review(card_id, |r| r.recap = recap.to_string()))
    }

    pub fn get_review_recap(&self, card_id: Uuid) -> Result<Option<String>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardReviewRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec.map(|r| r.recap).filter(|s: &String| !s.is_empty()))
        })
    }

    /// All cards' fixes recaps, keyed by card id (loaded once at startup).
    pub fn all_review_recaps(&self) -> Result<HashMap<Uuid, String>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = HashMap::new();
            for rec in r.scan().primary::<CardReviewRecord>()?.all()? {
                let rec = rec?;
                if rec.recap.is_empty() {
                    continue;
                }
                if let Ok(id) = Uuid::parse_str(&rec.card_id) {
                    out.insert(id, rec.recap);
                }
            }
            Ok(out)
        })
    }

    // --- implementation hand-off ----------------------------------------

    /// Store the implement run's hand-off, or clear it (an empty [`Handoff`]) so a
    /// re-implemented card never shows the previous attempt's recap.
    pub fn set_handoff(&self, card_id: Uuid, handoff: &Handoff) -> Result<()> {
        self.guarded(|| {
            let json = if handoff.is_empty() {
                String::new()
            } else {
                serde_json::to_string(handoff).unwrap_or_default()
            };
            self.mutate_review(card_id, |r| r.handoff = json)
        })
    }

    pub fn get_handoff(&self, card_id: Uuid) -> Result<Option<Handoff>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardReviewRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec.and_then(|r| serde_json::from_str::<Handoff>(&r.handoff).ok()))
        })
    }

    /// All cards' hand-offs, keyed by card id (loaded once at startup).
    pub fn all_handoffs(&self) -> Result<HashMap<Uuid, Handoff>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = HashMap::new();
            for rec in r.scan().primary::<CardReviewRecord>()?.all()? {
                let rec = rec?;
                let Ok(id) = Uuid::parse_str(&rec.card_id) else {
                    continue;
                };
                if let Ok(h) = serde_json::from_str::<Handoff>(&rec.handoff) {
                    out.insert(id, h);
                }
            }
            Ok(out)
        })
    }

    /// Stash the PR comments awaiting triage (so the triage run's completion can
    /// join the agent's verdicts back to them by id).
    pub fn set_pending_comments(&self, card_id: Uuid, comments: &[ReviewComment]) -> Result<()> {
        self.guarded(|| {
            let json = serde_json::to_string(comments).unwrap_or_else(|_| "[]".into());
            self.mutate_review(card_id, |r| r.pending_comments = json)
        })
    }

    pub fn get_pending_comments(&self, card_id: Uuid) -> Result<Vec<ReviewComment>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardReviewRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec
                .and_then(|r| serde_json::from_str(&r.pending_comments).ok())
                .unwrap_or_default())
        })
    }

    /// Stash the review-comment ids a fix run is addressing, so their GitHub
    /// threads can be resolved once the run lands (see [`Self::take_pending_resolve`]).
    pub fn set_pending_resolve(&self, card_id: Uuid, ids: &[u64]) -> Result<()> {
        self.guarded(|| self.mutate_review(card_id, |r| r.pending_resolve = ids.to_vec()))
    }

    /// Read and clear the stashed comment ids to resolve. Clearing here means a
    /// resolve is attempted exactly once — a retry of the fix restashes its own set.
    pub fn take_pending_resolve(&self, card_id: Uuid) -> Result<Vec<u64>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardReviewRecord> = r.get().primary(card_id.to_string())?;
            let ids = rec.map(|r| r.pending_resolve).unwrap_or_default();
            if !ids.is_empty() {
                self.mutate_review(card_id, |r| r.pending_resolve = Vec::new())?;
            }
            Ok(ids)
        })
    }

    /// Stash the restart-log lines a fix run will earn *if it lands* ("Fix
    /// applied per review comment: …"), so they go on the log only once the
    /// run's commit is real (see [`Self::take_pending_fix_qa`]). Overwrites the
    /// previous stash — each fix run states its own set.
    pub fn set_pending_fix_qa(&self, card_id: Uuid, entries: &[String]) -> Result<()> {
        self.guarded(|| self.mutate_review(card_id, |r| r.pending_qa = entries.to_vec()))
    }

    /// Read and clear the stashed fix-run log lines. Cleared on read so they
    /// land on the log exactly once; a run that never commits leaves them for
    /// its retry (a cancel clears them explicitly).
    pub fn take_pending_fix_qa(&self, card_id: Uuid) -> Result<Vec<String>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardReviewRecord> = r.get().primary(card_id.to_string())?;
            let entries = rec.map(|r| r.pending_qa).unwrap_or_default();
            if !entries.is_empty() {
                self.mutate_review(card_id, |r| r.pending_qa = Vec::new())?;
            }
            Ok(entries)
        })
    }

    // --- fix-run outcomes -----------------------------------------------

    /// Stash the findings a fix run is about to address, so its reported
    /// outcomes have something to be checked against when it lands. Stashed
    /// rather than recorded, like [`Self::set_pending_fix_qa`]: a run that never
    /// commits must leave no claim behind.
    pub fn set_pending_fix_items(&self, card_id: Uuid, items: &[FixItem]) -> Result<()> {
        self.guarded(|| {
            let json = serde_json::to_string(items).unwrap_or_else(|_| "[]".into());
            self.mutate_review(card_id, |r| r.pending_fix_items = json)
        })
    }

    /// Read and clear the stashed findings. Cleared on read so one run's
    /// checklist can't describe the next; a run that never commits leaves them
    /// for its retry.
    pub fn take_pending_fix_items(&self, card_id: Uuid) -> Result<Vec<FixItem>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardReviewRecord> = r.get().primary(card_id.to_string())?;
            let items: Vec<FixItem> = rec
                .and_then(|r| serde_json::from_str(&r.pending_fix_items).ok())
                .unwrap_or_default();
            if !items.is_empty() {
                self.mutate_review(card_id, |r| r.pending_fix_items = String::new())?;
            }
            Ok(items)
        })
    }

    /// Store a fix run's report, or clear it (an empty one) so a re-run never
    /// shows the previous attempt's checklist.
    pub fn set_fix_report(&self, card_id: Uuid, report: &FixReport) -> Result<()> {
        self.guarded(|| {
            let json = if report.is_empty() {
                String::new()
            } else {
                serde_json::to_string(report).unwrap_or_default()
            };
            self.mutate_review(card_id, |r| r.fix_outcomes = json)
        })
    }

    pub fn get_fix_report(&self, card_id: Uuid) -> Result<Option<FixReport>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<CardReviewRecord> = r.get().primary(card_id.to_string())?;
            Ok(rec.and_then(|r| serde_json::from_str::<FixReport>(&r.fix_outcomes).ok()))
        })
    }

    /// All cards' fix reports, keyed by card id (loaded once at startup).
    pub fn all_fix_reports(&self) -> Result<HashMap<Uuid, FixReport>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = HashMap::new();
            for rec in r.scan().primary::<CardReviewRecord>()?.all()? {
                let rec = rec?;
                let Ok(id) = Uuid::parse_str(&rec.card_id) else {
                    continue;
                };
                if let Ok(report) = serde_json::from_str::<FixReport>(&rec.fix_outcomes) {
                    out.insert(id, report);
                }
            }
            Ok(out)
        })
    }

    // --- review tasks (foreign PRs under review) ------------------------

    /// All review tasks, across every project (loaded once at startup).
    pub fn list_review_tasks(&self) -> Result<Vec<ReviewTask>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = Vec::new();
            for rec in r.scan().primary::<ReviewTaskRecord>()?.all()? {
                match rec {
                    Ok(r) => out.push(r.task),
                    Err(e) => tracing::warn!("skipping undecodable review-task record: {e}"),
                }
            }
            Ok(out)
        })
    }

    pub fn list_review_tasks_for_project(&self, project_id: Uuid) -> Result<Vec<ReviewTask>> {
        self.guarded(|| {
            Ok(self
                .list_review_tasks()?
                .into_iter()
                .filter(|t| t.project_id == project_id)
                .collect())
        })
    }

    pub fn get_review_task(&self, id: Uuid) -> Result<ReviewTask> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<ReviewTaskRecord> = r.get().primary(id.to_string())?;
            rec.map(|r| r.task)
                .ok_or_else(|| CoreError::NotFound(format!("review task {id}")))
        })
    }

    pub fn upsert_review_task(&self, task: &ReviewTask) -> Result<()> {
        self.guarded(|| {
            let rec = ReviewTaskRecord {
                id: task.id.to_string(),
                project_id: task.project_id.to_string(),
                task: task.clone(),
            };
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<ReviewTaskRecord> = rw.get().primary(rec.id.clone())?;
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// Atomically read-modify-write a review task inside a single transaction
    /// (mirrors [`Self::mutate_card`]). Returns the new task.
    pub fn mutate_review_task<F>(&self, id: Uuid, f: F) -> Result<ReviewTask>
    where
        F: FnOnce(&mut ReviewTask) -> Result<()>,
    {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: ReviewTaskRecord = rw
                .get()
                .primary(id.to_string())?
                .ok_or_else(|| CoreError::NotFound(format!("review task {id}")))?;
            let mut task = old.task.clone();
            f(&mut task)?;
            let rec = ReviewTaskRecord {
                id: task.id.to_string(),
                project_id: task.project_id.to_string(),
                task: task.clone(),
            };
            rw.update(old, rec)?;
            rw.commit()?;
            Ok(task)
        })
    }

    /// PR numbers the user has permanently dismissed from a project's review board.
    pub fn dismissed_reviews(&self, project_id: Uuid) -> Result<Vec<u64>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<DismissedReviewsRecord> = r.get().primary(project_id.to_string())?;
            Ok(rec.map(|r| r.pr_numbers).unwrap_or_default())
        })
    }

    /// Record a PR number as permanently dismissed for a project (idempotent).
    pub fn add_dismissed_review(&self, project_id: Uuid, pr_number: u64) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<DismissedReviewsRecord> = rw.get().primary(project_id.to_string())?;
            let mut rec = old.clone().unwrap_or_else(|| DismissedReviewsRecord {
                project_id: project_id.to_string(),
                pr_numbers: Vec::new(),
            });
            if !rec.pr_numbers.contains(&pr_number) {
                rec.pr_numbers.push(pr_number);
            }
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    pub fn delete_review_task(&self, id: Uuid) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            if let Some(rec) = rw.get().primary::<ReviewTaskRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            // Review-run activity is stored in the transcript table keyed by the task id.
            remove_transcript(&rw, id)?;
            rw.commit()?;
            Ok(())
        })
    }

    // --- sessions (one-off agent chats) -----------------------------------

    /// All sessions (loaded once at startup).
    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let mut out = Vec::new();
            for rec in r.scan().primary::<SessionRecord>()?.all()? {
                match rec {
                    Ok(r) => out.push(r.session),
                    Err(e) => tracing::warn!("skipping undecodable session record: {e}"),
                }
            }
            Ok(out)
        })
    }

    pub fn get_session(&self, id: Uuid) -> Result<Session> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let rec: Option<SessionRecord> = r.get().primary(id.to_string())?;
            rec.map(|r| r.session)
                .ok_or_else(|| CoreError::NotFound(format!("session {id}")))
        })
    }

    pub fn upsert_session(&self, session: &Session) -> Result<()> {
        self.guarded(|| {
            let rec = SessionRecord {
                id: session.id.to_string(),
                session: session.clone(),
            };
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: Option<SessionRecord> = rw.get().primary(rec.id.clone())?;
            match old {
                Some(old) => rw.update(old, rec)?,
                None => rw.insert(rec)?,
            }
            rw.commit()?;
            Ok(())
        })
    }

    /// Atomically read-modify-write a session inside a single transaction
    /// (mirrors [`Self::mutate_card`]). Returns the new session.
    pub fn mutate_session<F>(&self, id: Uuid, f: F) -> Result<Session>
    where
        F: FnOnce(&mut Session) -> Result<()>,
    {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            let old: SessionRecord = rw
                .get()
                .primary(id.to_string())?
                .ok_or_else(|| CoreError::NotFound(format!("session {id}")))?;
            let mut session = old.session.clone();
            f(&mut session)?;
            let rec = SessionRecord {
                id: session.id.to_string(),
                session: session.clone(),
            };
            rw.update(old, rec)?;
            rw.commit()?;
            Ok(session)
        })
    }

    /// Remove a session along with its transcript rows and its attachments
    /// record (the files themselves are the caller's to delete).
    pub fn delete_session(&self, id: Uuid) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            if let Some(rec) = rw.get().primary::<SessionRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            remove_transcript(&rw, id)?;
            if let Some(rec) = rw.get().primary::<CardAttachmentsRecord>(id.to_string())? {
                rw.remove(rec)?;
            }
            rw.commit()?;
            Ok(())
        })
    }

    // --- transcripts ----------------------------------------------------

    /// Remove every transcript row of `card_id` (a card, review task or
    /// session).
    pub fn delete_transcript(&self, card_id: Uuid) -> Result<()> {
        self.guarded(|| {
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            remove_transcript(&rw, card_id)?;
            rw.commit()?;
            Ok(())
        })
    }

    pub fn append_transcript(&self, card_id: Uuid, ts: i64, line: &str) -> Result<()> {
        self.guarded(|| {
            let rec = TranscriptRecord {
                id: Uuid::new_v4().to_string(),
                card_id: card_id.to_string(),
                ts,
                seq: TRANSCRIPT_SEQ.fetch_add(1, Ordering::Relaxed),
                line: line.to_string(),
            };
            let db = self.db()?;
            let rw = db.rw_transaction()?;
            rw.insert(rec)?;
            rw.commit()?;
            Ok(())
        })
    }

    /// The stored lines with their timestamps, in append order — what the UI's
    /// activity feed needs to rebuild a card's transcript after a restart. The
    /// table has no `card_id` secondary key, so this is a full scan: call it off
    /// the async worker.
    pub fn load_transcript_entries(&self, card_id: Uuid) -> Result<Vec<(i64, String)>> {
        self.guarded(|| {
            let db = self.db()?;
            let r = db.r_transaction()?;
            let wanted = card_id.to_string();
            let mut rows: Vec<TranscriptRecord> = Vec::new();
            for rec in r.scan().primary::<TranscriptRecord>()?.all()? {
                let rec = rec?;
                if rec.card_id == wanted {
                    rows.push(rec);
                }
            }
            // (ts, seq): seq breaks ties so same-millisecond lines keep append order.
            rows.sort_by_key(|t| (t.ts, t.seq));
            Ok(rows.into_iter().map(|t| (t.ts, t.line)).collect())
        })
    }

    pub fn load_transcript(&self, card_id: Uuid) -> Result<Vec<String>> {
        self.guarded(|| {
            Ok(self
                .load_transcript_entries(card_id)?
                .into_iter()
                .map(|(_, line)| line)
                .collect())
        })
    }
}

/// One-off maintenance: rebuild the database at `old` into a fresh file at `new`,
/// copying every decodable record.
///
/// Re-inserting re-serializes each record with the current canonical JSON codec,
/// which normalizes any legacy value that no longer round-trips byte-for-byte —
/// notably a pre-[`crate::Cost`] `cost_usd` written as a raw `f64` (e.g.
/// `9.708580000000001`), which the current `Cost` rounds to whole cents and
/// re-emits as `9.71`. native_db's `update`/`remove` are value-matched (they
/// compare the re-encoded item to the stored bytes), so a record carrying such a
/// stale float is otherwise *frozen* — unwritable and even undeletable. Rebuilding
/// into a fresh file writes each record via `insert` (no value-match), so every
/// record lands in the canonical form and normal writes work again.
///
/// Undecodable records (e.g. a stray record left by an intermediate dev build) are
/// skipped and counted rather than aborting the whole rebuild. Returns per-table
/// `(name, copied, skipped)` counts. Run with the app CLOSED — the database allows
/// a single writer, so opening `old` here will fail while Usine holds it.
pub fn rebuild_database(old: &Path, new: &Path) -> Result<Vec<(&'static str, usize, usize)>> {
    let src = Builder::new().create(&MODELS, old)?;
    let dst = Builder::new().create(&MODELS, new)?;
    let r = src.r_transaction()?;
    let rw = dst.rw_transaction()?;
    let mut report: Vec<(&'static str, usize, usize)> = Vec::new();

    // Copy one table: scan the source, re-inserting each decodable record into the
    // destination; a record that won't decode is counted and skipped, not fatal.
    macro_rules! copy_table {
        ($ty:ty, $name:expr) => {{
            let (mut copied, mut skipped) = (0usize, 0usize);
            for rec in r.scan().primary::<$ty>()?.all()? {
                match rec {
                    Ok(rec) => {
                        rw.insert(rec)?;
                        copied += 1;
                    }
                    Err(_) => skipped += 1,
                }
            }
            report.push(($name, copied, skipped));
        }};
    }

    copy_table!(ProjectRecord, "projects");
    copy_table!(CardRecord, "cards");
    copy_table!(SettingsRecord, "settings");
    copy_table!(TranscriptRecord, "transcripts");
    copy_table!(CardPlanRecord, "plans");
    copy_table!(CardOptionsRecord, "options");
    copy_table!(CardAttachmentsRecord, "attachments");
    copy_table!(CardReviewRecord, "reviews");
    copy_table!(ReviewTaskRecord, "review_tasks");
    copy_table!(SessionRecord, "sessions");
    copy_table!(DismissedReviewsRecord, "dismissed_reviews");
    copy_table!(CardAnswerRecord, "answers");
    copy_table!(UiDraftsRecord, "ui_drafts");
    copy_table!(CreditLedgerRecord, "credit_ledger");

    rw.commit()?;
    Ok(report)
}

/// Remove `card_id`'s transcript rows inside an open transaction.
fn remove_transcript(rw: &transaction::RwTransaction, card_id: Uuid) -> Result<()> {
    let wanted = card_id.to_string();
    let lines: Vec<TranscriptRecord> = rw
        .scan()
        .primary::<TranscriptRecord>()?
        .all()?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for line in lines.into_iter().filter(|t| t.card_id == wanted) {
        rw.remove(line)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::config::{CardConfig, ProjectConfig};
    use crate::domain::model::{CardState, DesignSub};
    use std::path::PathBuf;

    fn attempts(store: &Store) -> usize {
        store.inner.reopen_attempts.load(Ordering::Relaxed)
    }

    fn sample_card(store: &Store) -> Card {
        let project = Project::new("p", PathBuf::from("/tmp/p"), ProjectConfig::default());
        store.upsert_project(&project).unwrap();
        let card = Card::new(project.id, "c", "d", CardConfig::default());
        store.upsert_card(&card).unwrap();
        card
    }

    #[test]
    fn reopen_keeps_data_and_accepts_writes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("u.db")).unwrap();
        let card = sample_card(&store);
        store.force_reopen();
        assert_eq!(attempts(&store), 1);
        // No `DatabaseAlreadyOpen`: the old handle was dropped first.
        assert!(store.health().0, "{:?}", store.health());
        assert_eq!(store.get_card(card.id).unwrap().id, card.id);
        store.save_plan(card.id, "after reopen").unwrap();
        assert_eq!(
            store.get_plan(card.id).unwrap().as_deref(),
            Some("after reopen")
        );
    }

    #[test]
    fn in_memory_store_never_reopens() {
        let store = Store::open_in_memory().unwrap();
        let card = sample_card(&store);
        store.force_reopen();
        assert_eq!(attempts(&store), 0);
        assert!(store.get_card(card.id).is_ok());
    }

    #[test]
    fn reopen_is_skipped_while_this_thread_holds_a_guard() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("u.db")).unwrap();
        let held = store.db().unwrap();
        // Would self-deadlock on the write lock if attempted.
        store.force_reopen();
        assert_eq!(attempts(&store), 0);
        drop(held);
        store.force_reopen();
        assert_eq!(attempts(&store), 1);
    }

    #[test]
    fn nested_reads_do_not_deadlock_against_a_queued_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("u.db")).unwrap();
        let card = sample_card(&store);
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let reader = {
            let store = store.clone();
            let done_tx = done_tx.clone();
            std::thread::spawn(move || {
                let outer = store.db().unwrap();
                // Let the other thread queue its write lock behind `outer`.
                std::thread::sleep(Duration::from_millis(200));
                // A plain `read()` would now wait behind the queued writer,
                // which itself waits for `outer`: deadlock.
                assert!(store.get_card(card.id).is_ok());
                drop(outer);
                done_tx.send("reader").unwrap();
            })
        };
        let reopener = {
            let store = store.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                store.force_reopen();
                done_tx.send("reopener").unwrap();
            })
        };
        for _ in 0..2 {
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("deadlock: a thread never finished");
        }
        reader.join().unwrap();
        reopener.join().unwrap();
        assert_eq!(attempts(&store), 1);
        assert!(store.get_card(card.id).is_ok());
    }

    #[test]
    fn failed_reopen_is_rate_limited_then_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        let store = Store::open(&sub.join("u.db")).unwrap();
        sample_card(&store);

        // Make reopening impossible: the database's directory is gone.
        std::fs::remove_dir_all(&sub).unwrap();
        store.force_reopen();
        assert_eq!(attempts(&store), 1);
        let (healthy, cause) = store.health();
        assert!(!healthy);
        assert!(cause.is_some());

        // Empty slot: calls fail fast, and within 5s make no new attempt.
        let err = store.list_cards().unwrap_err();
        assert!(matches!(err, CoreError::DbUnavailable(_)), "{err}");
        assert!(store.settings().is_err());
        assert_eq!(attempts(&store), 1);

        // Once the cause is fixed and the interval has passed, the next call
        // reopens and succeeds without any restart.
        std::fs::create_dir_all(&sub).unwrap();
        *store.inner.last_reopen.lock().unwrap() = None;
        assert!(store.list_cards().is_ok());
        assert_eq!(attempts(&store), 2);
        assert!(store.health().0);
    }

    /// End-to-end against a real full disk. Needs a small dedicated
    /// filesystem, so it is opt-in — on Linux, without root:
    /// `unshare -rm sh -c 'mkdir -p /tmp/uf && mount -t tmpfs -o size=4m tmpfs /tmp/uf &&
    ///  USINE_ENOSPC_DIR=/tmp/uf cargo test -p usine-core --lib real_enospc -- --ignored'`
    #[test]
    #[ignore = "needs USINE_ENOSPC_DIR on a tiny dedicated filesystem"]
    fn real_enospc_recovers_without_restart() {
        let dir = PathBuf::from(std::env::var("USINE_ENOSPC_DIR").expect("USINE_ENOSPC_DIR"));
        let store = Store::open(&dir.join("u.db")).unwrap();
        let card = sample_card(&store);

        // Fill the disk with transcript rows until a write fails.
        let line = "x".repeat(64 * 1024);
        let err = (0..10_000)
            .find_map(|i| store.append_transcript(card.id, i, &line).err())
            .expect("the disk never filled");
        assert!(err.is_storage_io(), "{err:?}");
        assert!(err.to_string().contains("No space left on device"), "{err}");
        assert!(!store.health().0);

        // Free the space: the original bug left the store failing here forever.
        store.delete_transcript(card.id).ok();
        let filler = dir.join("filler");
        let _ = std::fs::remove_file(&filler);
        std::thread::sleep(REOPEN_INTERVAL + Duration::from_millis(200));
        // Whatever state the failure left, within one interval the store must
        // answer again and accept writes.
        let mut ok = false;
        for _ in 0..3 {
            if store.list_cards().is_ok() && store.save_plan(card.id, "back").is_ok() {
                ok = true;
                break;
            }
            std::thread::sleep(REOPEN_INTERVAL);
        }
        assert!(ok, "store never recovered: {:?}", store.health());
        assert!(store.health().0);
        assert_eq!(store.get_card(card.id).unwrap().id, card.id);
        assert_eq!(store.get_plan(card.id).unwrap().as_deref(), Some("back"));
    }

    #[test]
    fn read_storage_failure_clears_on_the_next_success() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("u.db")).unwrap();
        let enospc = || CoreError::Io(std::io::Error::from_raw_os_error(28));
        // A read failure whose reopen succeeds leaves the store healthy.
        assert!(store.guarded(|| Err::<(), _>(enospc())).is_err());
        assert_eq!(attempts(&store), 1);
        assert_eq!(store.health(), (true, None));
        // Within the rate limit there is no reopen, so the flag stands.
        assert!(store.guarded(|| Err::<(), _>(enospc())).is_err());
        assert_eq!(attempts(&store), 1);
        let (healthy, cause) = store.health();
        assert!(!healthy);
        assert!(cause.unwrap().contains("No space left on device"));
        // A non-I/O error leaves the flag alone.
        assert!(store.get_card(Uuid::new_v4()).is_err());
        assert!(!store.health().0);
        // The next successful call clears it.
        store.has_settings().unwrap();
        assert_eq!(store.health(), (true, None));
    }

    #[test]
    fn write_failure_survives_reads_until_a_write_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("u.db")).unwrap();
        let card = sample_card(&store);
        // A write that fails with ENOSPC after beginning its transaction.
        let res = store.guarded(|| {
            let db = store.db()?;
            let _rw = db.rw_transaction()?;
            Err::<(), _>(CoreError::Io(std::io::Error::from_raw_os_error(28)))
        });
        assert!(res.is_err());
        assert!(!store.health().0);
        // The reopened handle reads fine — that must not hide the banner.
        store.list_cards().unwrap();
        store.get_card(card.id).unwrap();
        let (healthy, cause) = store.health();
        assert!(!healthy);
        assert!(cause.unwrap().contains("No space left on device"));
        // Neither does a successful reopen.
        store.force_reopen();
        assert!(!store.health().0);
        // A successful write does.
        store.save_plan(card.id, "ok").unwrap();
        assert_eq!(store.health(), (true, None));
    }

    #[test]
    fn rebuild_round_trips_all_records() {
        // Rebuilding an in-memory-seeded DB into a fresh file must preserve every
        // record type, and the rebuilt file must be openable and writable.
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("src.db");
        let out_path = dir.path().join("out.db");
        {
            let store = Store::open(&src_path).unwrap();
            let project = Project::new("p", PathBuf::from("/tmp/p"), ProjectConfig::default());
            store.upsert_project(&project).unwrap();
            let mut card = Card::new(project.id, "c", "d", CardConfig::default());
            card.cost = crate::Cost::from_usd(1.23);
            store.upsert_card(&card).unwrap();
            store.save_plan(card.id, "the plan").unwrap();
            store.append_transcript(card.id, 1, "hello").unwrap();
            let mut session = crate::domain::session::Session::new(
                Uuid::nil(),
                PathBuf::from("/tmp"),
                crate::domain::model::Provider::Claude,
                crate::domain::model::ModelSpec::new("opus", crate::domain::model::Effort::High),
                Default::default(),
                "hi",
                vec![PathBuf::from("/tmp/a.png")],
            );
            session.unread = true;
            store.upsert_session(&session).unwrap();
        }

        let report = super::rebuild_database(&src_path, &out_path).unwrap();
        let cards = report.iter().find(|(n, ..)| *n == "cards").unwrap();
        assert_eq!(cards.1, 1, "one card copied");
        assert_eq!(cards.2, 0, "none skipped");

        // The rebuilt DB opens, keeps the data, and accepts writes.
        let store = Store::open(&out_path).unwrap();
        let all = store.list_cards().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].cost, crate::Cost::from_usd(1.23));
        assert_eq!(
            store.get_plan(all[0].id).unwrap().as_deref(),
            Some("the plan")
        );
        assert_eq!(store.load_transcript(all[0].id).unwrap(), vec!["hello"]);
        store.upsert_card(&all[0]).unwrap();
        let session = store.get_session(Uuid::nil()).unwrap();
        assert!(session.unread);
        assert_eq!(
            session.turns[0].attachments,
            vec![PathBuf::from("/tmp/a.png")]
        );
        store
            .mutate_session(Uuid::nil(), |s| {
                s.archived = true;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn ui_drafts_round_trip_and_overwrite() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.ui_drafts().unwrap(), UiDrafts::default());
        let owner = Uuid::new_v4();
        let comment = crate::DraftComment {
            path: "a.rs".into(),
            line: Some(3),
            body: "nit".into(),
            severity: "low".into(),
            selected: true,
        };
        let drafts = UiDrafts {
            entries: vec![crate::StoredDraft {
                owner,
                field: "chat".into(),
                value: "half a thought".into(),
            }],
            review_edits: Some(crate::StoredReviewEdits {
                review_id: owner,
                origin: vec![comment.clone()],
                comments: vec![crate::DraftComment {
                    selected: false,
                    ..comment
                }],
                summary: "lgtm".into(),
                verdict: crate::ReviewEvent::Approve,
            }),
        };
        store.save_ui_drafts(&drafts).unwrap();
        assert_eq!(store.ui_drafts().unwrap(), drafts);
        // A second save replaces the single row rather than adding one.
        store.save_ui_drafts(&UiDrafts::default()).unwrap();
        assert_eq!(store.ui_drafts().unwrap(), UiDrafts::default());
    }

    #[test]
    fn credit_ledger_round_trip_and_overwrite() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.credit_ledger().unwrap(), CreditLedger::default());
        let mut ledger = CreditLedger {
            balance: Some(CreditBalance {
                set_usd: 25.0,
                set_at: 1_790_000_000,
                spent_usd: 1.234_567,
            }),
            ..Default::default()
        };
        ledger.session_costs.insert(
            "abc".into(),
            SessionCost {
                cost_usd: 0.005_674_170_000_000_001,
                at: 1_790_000_100,
            },
        );
        store.save_credit_ledger(&ledger).unwrap();
        assert_eq!(store.credit_ledger().unwrap(), ledger);
        // Overwriting (an update, not an insert) lands too.
        ledger.balance = None;
        store.save_credit_ledger(&ledger).unwrap();
        assert_eq!(store.credit_ledger().unwrap(), ledger);
    }

    #[test]
    fn update_origin_round_trips_and_clears() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        assert_eq!(store.get_update_origin(id).unwrap(), None);
        store.set_update_origin(id, Some("abc123")).unwrap();
        assert_eq!(
            store.get_update_origin(id).unwrap().as_deref(),
            Some("abc123")
        );
        store.set_update_origin(id, Some("def456")).unwrap();
        assert_eq!(
            store.get_update_origin(id).unwrap().as_deref(),
            Some("def456")
        );
        store.set_update_origin(id, None).unwrap();
        assert_eq!(store.get_update_origin(id).unwrap(), None);
        // Clearing an absent record is a no-op.
        store.set_update_origin(id, None).unwrap();
    }

    #[test]
    fn update_progress_lives_and_dies_with_the_update() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        store.set_update_origin(id, Some("abc123")).unwrap();
        store.set_update_progress(id, "merged; adapting").unwrap();
        assert_eq!(
            store
                .all_update_progress()
                .unwrap()
                .get(&id)
                .map(String::as_str),
            Some("merged; adapting")
        );
        // Progress doesn't disturb the rewind target…
        assert_eq!(
            store.get_update_origin(id).unwrap().as_deref(),
            Some("abc123")
        );
        // …a new update starts without it, and the update landing drops it.
        store.set_update_origin(id, Some("def456")).unwrap();
        assert!(store.all_update_progress().unwrap().is_empty());
        store.set_update_progress(id, "again").unwrap();
        store.set_update_origin(id, None).unwrap();
        assert!(store.all_update_progress().unwrap().is_empty());
        // Without an origin, progress alone reports no rewind target.
        store.set_update_progress(id, "no head").unwrap();
        assert_eq!(store.get_update_origin(id).unwrap(), None);
    }

    #[test]
    fn record_update_appends_an_update_entry() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        store.set_question(id, "why?").unwrap();
        store.set_answer(id, "because").unwrap();
        store.set_question(id, "next?").unwrap();
        store
            .record_update(id, "main", "adapted the call sites")
            .unwrap();
        let log = store.get_answers(id).unwrap();
        assert_eq!(log.exchanges.len(), 2);
        assert_eq!(log.exchanges[0].kind, ExchangeKind::Question);
        let last = &log.exchanges[1];
        assert_eq!(last.kind, ExchangeKind::Update);
        assert_eq!(last.question, "Update from main");
        assert_eq!(last.answer, "adapted the call sites");
        assert!(!log.superseded);
        // The stashed question is left for its own run.
        assert_eq!(store.get_question(id).unwrap().as_deref(), Some("next?"));
    }

    #[test]
    fn project_and_card_round_trip() {
        let store = Store::open_in_memory().unwrap();

        let settings = store.settings().unwrap(); // defaults
        let project = Project::new(
            "demo",
            PathBuf::from("/tmp/demo"),
            crate::ProjectConfig::default(),
        );
        store.upsert_project(&project).unwrap();

        let mut card = Card::new(
            project.id,
            "Add feature",
            "Implement the thing",
            settings.new_card_config(),
        );
        store.upsert_card(&card).unwrap();

        // Mutate state and re-save (exercises the update path).
        card.state = CardState::Designing(DesignSub::Running);
        card.cost = crate::Cost::from_usd(1.25);
        card.updated_at += 1;
        store.upsert_card(&card).unwrap();

        let loaded = store.get_card(card.id).unwrap();
        assert_eq!(loaded.title, "Add feature");
        assert!(matches!(
            loaded.state,
            CardState::Designing(DesignSub::Running)
        ));
        assert_eq!(loaded.cost, crate::Cost::from_usd(1.25));

        assert_eq!(store.list_projects().unwrap().len(), 1);
        assert_eq!(store.list_cards_for_project(project.id).unwrap().len(), 1);

        store.append_transcript(card.id, 1, "hello").unwrap();
        store.append_transcript(card.id, 2, "world").unwrap();
        assert_eq!(
            store.load_transcript(card.id).unwrap(),
            vec!["hello", "world"]
        );
    }

    #[test]
    fn plan_round_trip() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        assert_eq!(store.get_plan(id).unwrap(), None);
        store.save_plan(id, "step 1; step 2").unwrap();
        assert_eq!(
            store.get_plan(id).unwrap().as_deref(),
            Some("step 1; step 2")
        );
        store.save_plan(id, "revised").unwrap();
        assert_eq!(store.get_plan(id).unwrap().as_deref(), Some("revised"));
        store.delete_plan(id).unwrap();
        assert_eq!(store.get_plan(id).unwrap(), None);
        // Deleting a plan that isn't there is a no-op, not an error.
        store.delete_plan(id).unwrap();
    }

    #[test]
    fn exchanges_remember_when_they_were_sent() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        let before = crate::now_millis();
        store.set_question(id, "why?").unwrap();
        store.set_answer(id, "because").unwrap();
        store.set_pending_change(id, "do it").unwrap();
        store.record_change(id, "done").unwrap();
        let log = store.get_answers(id).unwrap().exchanges;
        assert_eq!(log.len(), 2);
        for ex in &log {
            assert!(ex.sent_at >= before, "{ex:?}");
            assert!(ex.asked_at >= ex.sent_at, "{ex:?}");
        }
        // A consumed stash doesn't leak its time into the next exchange.
        store.record_update(id, "main", "merged").unwrap();
        assert_eq!(store.get_answers(id).unwrap().exchanges[2].sent_at, 0);
    }

    #[test]
    fn card_writes_stamp_state_changes() {
        let store = Store::open_in_memory().unwrap();
        let card = sample_card(&store);
        let created = store.get_card(card.id).unwrap().state_since;
        assert!(created > 0);
        let same = store.mutate_card(card.id, |c| {
            c.title = "renamed".into();
            Ok(())
        });
        assert_eq!(same.unwrap().state_since, created);
        let running = store
            .mutate_card(card.id, |c| {
                c.state = crate::domain::model::CardState::Designing(
                    crate::domain::model::DesignSub::Running,
                );
                Ok(())
            })
            .unwrap();
        assert!(running.state_since >= created);
        assert_eq!(running.run_started_at, Some(running.state_since));
        // upsert stamps too.
        let mut back = running.clone();
        back.state = crate::domain::model::CardState::StartingBlock;
        back.state_since = 1;
        store.upsert_card(&back).unwrap();
        assert!(store.get_card(card.id).unwrap().state_since >= running.state_since);
    }

    #[test]
    fn mutate_card_is_atomic_read_modify_write() {
        let store = Store::open_in_memory().unwrap();
        let project = Project::new("p", PathBuf::from("/tmp/p"), ProjectConfig::default());
        store.upsert_project(&project).unwrap();
        let card = Card::new(project.id, "c", "d", CardConfig::default());
        store.upsert_card(&card).unwrap();

        let updated = store
            .mutate_card(card.id, |c| {
                c.cost += crate::Cost::from_usd(0.5);
                Ok(())
            })
            .unwrap();
        assert_eq!(updated.cost, crate::Cost::from_usd(0.5));
        assert_eq!(
            store.get_card(card.id).unwrap().cost,
            crate::Cost::from_usd(0.5)
        );

        // A missing card is a NotFound error, not a silent insert.
        assert!(store.mutate_card(Uuid::new_v4(), |_| Ok(())).is_err());
    }

    #[test]
    fn canonicalize_preserves_data_and_keeps_records_updatable() {
        let store = Store::open_in_memory().unwrap();
        let project = Project::new("p", PathBuf::from("/tmp/p"), ProjectConfig::default());
        store.upsert_project(&project).unwrap();
        let card = Card::new(project.id, "c", "d", CardConfig::default());
        store.upsert_card(&card).unwrap();

        store.canonicalize_records();

        // Data survives the refresh...
        assert_eq!(store.list_projects().unwrap().len(), 1);
        assert_eq!(store.get_card(card.id).unwrap().title, "c");
        // ...and the update path (which byte-matches the stored record) still lands.
        let mut edited = project.clone();
        edited.config.reviewer = Some("octocat".into());
        store.upsert_project(&edited).unwrap();
        assert_eq!(
            store
                .get_project(project.id)
                .unwrap()
                .config
                .reviewer
                .as_deref(),
            Some("octocat")
        );
    }

    #[test]
    fn transcript_same_ts_keeps_append_order() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        // Identical timestamps: the seq tiebreaker must preserve append order.
        for line in ["a", "b", "c", "d"] {
            store.append_transcript(id, 42, line).unwrap();
        }
        assert_eq!(store.load_transcript(id).unwrap(), vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn transcript_entries_carry_timestamps_in_order() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        // Written out of order: the feed must still read chronologically.
        store.append_transcript(id, 20, "second").unwrap();
        store.append_transcript(id, 10, "first").unwrap();
        assert_eq!(
            store.load_transcript_entries(id).unwrap(),
            vec![(10, "first".to_string()), (20, "second".to_string())]
        );
        // An entity that never ran (or whose rows were deleted) reads empty
        // rather than erroring — the UI asks for every selected card.
        assert!(store
            .load_transcript_entries(Uuid::new_v4())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn deleting_project_removes_its_cards() {
        let store = Store::open_in_memory().unwrap();
        let project = Project::new("p", PathBuf::from("/tmp/p"), ProjectConfig::default());
        store.upsert_project(&project).unwrap();
        let card = Card::new(project.id, "c", "d", CardConfig::default());
        store.upsert_card(&card).unwrap();

        store.delete_project(project.id).unwrap();
        assert!(store.list_projects().unwrap().is_empty());
        assert!(store.list_cards().unwrap().is_empty());
    }

    #[test]
    fn review_task_round_trip_and_project_cascade() {
        use crate::domain::model::{DraftComment, ReviewEvent, ReviewStatus, ReviewTask};

        let store = Store::open_in_memory().unwrap();
        let project = Project::new("p", PathBuf::from("/tmp/p"), ProjectConfig::default());
        store.upsert_project(&project).unwrap();

        let task = ReviewTask::new(
            project.id,
            42,
            "Add feature",
            "octocat",
            "http://x",
            "feat",
            "main",
        );
        store.upsert_review_task(&task).unwrap();

        // Read back by id and by project filter.
        assert_eq!(store.get_review_task(task.id).unwrap().pr_number, 42);
        assert_eq!(
            store
                .list_review_tasks_for_project(project.id)
                .unwrap()
                .len(),
            1
        );

        // Atomic mutate advances the status (exercises the update path).
        let updated = store
            .mutate_review_task(task.id, |t| {
                t.status = ReviewStatus::AwaitingValidation {
                    drafts: vec![DraftComment {
                        path: "a.rs".into(),
                        line: Some(3),
                        body: "nit".into(),
                        severity: "low".into(),
                        selected: true,
                    }],
                    summary: "looks good".into(),
                    event: ReviewEvent::Comment,
                };
                Ok(())
            })
            .unwrap();
        assert!(matches!(
            updated.status,
            ReviewStatus::AwaitingValidation { .. }
        ));

        // Deleting the project cascades to its review tasks.
        store.delete_project(project.id).unwrap();
        assert!(store.list_review_tasks().unwrap().is_empty());
    }

    #[test]
    fn a_question_answer_stays_unread_until_marked_read() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        // Nothing to mark on a card without a log.
        assert!(!store.mark_answers_read(id).unwrap());

        store.set_question(id, "why?").unwrap();
        assert!(
            !store.get_answers(id).unwrap().unread,
            "asking isn't an answer"
        );
        store.set_answer(id, "because").unwrap();
        assert!(store.get_answers(id).unwrap().unread);

        // A change or update recap landing meanwhile keeps the flag…
        store.set_pending_change(id, "tweak").unwrap();
        store.record_change(id, "tweaked").unwrap();
        assert!(store.get_answers(id).unwrap().unread);
        store.record_update(id, "main", "merged").unwrap();
        assert!(store.get_answers(id).unwrap().unread);
        // …and so does stashing the next question.
        store.set_question(id, "and?").unwrap();
        assert!(store.get_answers(id).unwrap().unread);

        assert!(store.mark_answers_read(id).unwrap());
        assert!(!store.get_answers(id).unwrap().unread);
        assert!(!store.mark_answers_read(id).unwrap(), "already read");
    }

    #[test]
    fn recaps_alone_never_mark_the_log_unread() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        store.set_pending_change(id, "tweak").unwrap();
        store.record_change(id, "tweaked").unwrap();
        store.record_update(id, "main", "merged").unwrap();
        assert!(!store.get_answers(id).unwrap().unread);
    }

    #[test]
    fn superseding_the_log_clears_an_unread_answer() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        store.set_question(id, "why?").unwrap();
        store.set_answer(id, "because").unwrap();
        store.supersede_answers(id).unwrap();
        let log = store.get_answers(id).unwrap();
        assert!(log.superseded && !log.unread);
    }

    #[test]
    fn a_legacy_answer_row_folds_before_the_next_question() {
        // A pre-`history` row carries its lone answer in `answer`. Stashing the
        // next question must fold it into an exchange, or the read-side fold
        // would pair that old answer with the new, still-unanswered question.
        let store = Store::open_in_memory().unwrap();
        let card_id = Uuid::new_v4();
        {
            let db = store.db().unwrap();
            let rw = db.rw_transaction().unwrap();
            rw.insert(CardAnswerRecord {
                card_id: card_id.to_string(),
                question: "old question".into(),
                answer: "old answer".into(),
                history: Vec::new(),
                superseded: false,
                pending_change: String::new(),
                unread: false,
                ..Default::default()
            })
            .unwrap();
            rw.commit().unwrap();
        }
        assert!(
            !store.get_answers(card_id).unwrap().unread,
            "a legacy row reads as already read"
        );

        store.set_question(card_id, "new question").unwrap();
        let pending = store.get_answers(card_id).unwrap();
        assert_eq!(
            pending
                .exchanges
                .iter()
                .map(|x| (x.question.as_str(), x.answer.as_str()))
                .collect::<Vec<_>>(),
            vec![("old question", "old answer")],
            "the pending question adds no row of its own"
        );

        store.set_answer(card_id, "new answer").unwrap();
        assert_eq!(
            store
                .get_answers(card_id)
                .unwrap()
                .exchanges
                .iter()
                .map(|x| (x.question.as_str(), x.answer.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("old question", "old answer"),
                ("new question", "new answer")
            ]
        );
    }

    #[test]
    fn clearing_the_stashed_question_keeps_the_log() {
        // What a run that finishes with an empty result does: drop the stash,
        // leave the answered exchanges alone.
        let store = Store::open_in_memory().unwrap();
        let card_id = Uuid::new_v4();
        store.set_question(card_id, "why?").unwrap();
        store.set_answer(card_id, "because").unwrap();
        store.set_question(card_id, "and then?").unwrap();

        store.set_question(card_id, "").unwrap();
        assert_eq!(store.get_question(card_id).unwrap(), None);
        let log = store.get_answers(card_id).unwrap();
        assert_eq!(log.exchanges.len(), 1);
        assert_eq!(log.exchanges[0].question, "why?");
    }

    #[test]
    fn a_recorded_change_joins_the_log_and_consumes_its_stash() {
        let store = Store::open_in_memory().unwrap();
        let card_id = Uuid::new_v4();
        store.set_question(card_id, "why?").unwrap();
        store.set_answer(card_id, "because").unwrap();
        store.set_pending_change(card_id, "make it blue").unwrap();
        // A write run starting supersedes the log in between.
        store.supersede_answers(card_id).unwrap();
        assert_eq!(
            store.get_pending_change(card_id).unwrap().as_deref(),
            Some("make it blue"),
            "superseding keeps the stash"
        );

        store.record_change(card_id, "TL;DR: it is blue").unwrap();
        let log = store.get_answers(card_id).unwrap();
        assert!(!log.superseded, "the recap describes the current work");
        assert_eq!(
            log.exchanges
                .iter()
                .map(|x| (x.kind, x.question.as_str(), x.answer.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (ExchangeKind::Question, "why?", "because"),
                (ExchangeKind::Change, "make it blue", "TL;DR: it is blue"),
            ]
        );
        assert_eq!(store.get_pending_change(card_id).unwrap(), None);
    }

    #[test]
    fn a_question_round_trip_keeps_the_pending_change() {
        // `set_question`/`set_answer` rebuild the record; they must not drop a
        // change request stashed beside it.
        let store = Store::open_in_memory().unwrap();
        let card_id = Uuid::new_v4();
        store.set_pending_change(card_id, "make it blue").unwrap();
        store.set_question(card_id, "why?").unwrap();
        store.set_answer(card_id, "because").unwrap();
        assert_eq!(
            store.get_pending_change(card_id).unwrap().as_deref(),
            Some("make it blue")
        );
        store.set_pending_change(card_id, "").unwrap();
        assert_eq!(store.get_pending_change(card_id).unwrap(), None);
        assert_eq!(store.get_answers(card_id).unwrap().exchanges.len(), 1);
    }

    #[test]
    fn a_legacy_exchange_without_a_kind_reads_as_a_question() {
        let ex: QaExchange =
            serde_json::from_str(r#"{"question":"q","answer":"a","asked_at":1}"#).unwrap();
        assert_eq!(ex.kind, ExchangeKind::Question);
    }
}

//! Domain model: providers, effort, cards, projects, and the card state.
//!
//! [`CardState`] is the single source of truth for where a card sits in its
//! lifecycle. The board column is *derived* from the state, never stored
//! independently, so the two can never disagree.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::config::CardConfig;

/// Wall-clock milliseconds since the Unix epoch. Used for created/updated stamps.
pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// An RFC 3339 / ISO 8601 timestamp from a forge (`2026-08-21T13:58:00Z`,
/// fractional seconds and offsets allowed) as epoch millis; `0` when it doesn't
/// parse, which the UI reads as "unknown".
pub fn iso8601_millis(s: &str) -> i64 {
    crate::agent::usage::parse_iso8601_secs(s).map_or(0, |secs| secs * 1000)
}

/// A USD monetary amount, stored as a whole number of **cents**.
///
/// A card's cost is accumulated across many runs and shown to the user rounded
/// to the cent, so cents is the natural unit. Keeping it an integer rather than
/// an `f64` number of dollars matters for two reasons:
///
/// * **Exact accumulation** — repeated `f64` addition drifts, producing values
///   like `10.125862999999999`.
/// * **Deterministic serialization** — `native_db`'s update/remove re-encode the
///   record and compare it byte-for-byte against the stored bytes; a drifted
///   float doesn't round-trip through JSON identically, which previously left
///   such cards impossible to delete.
///
/// On disk it stays a JSON number of **dollars**, rounded to the cent (e.g.
/// `10.13`) — the same shape older records and the previous `f64` field used, so
/// the format is unchanged and no migration is needed. Determinism holds because
/// we only ever emit `cents / 100`, and every value serde_json emits is a fixed
/// point of its own parse→serialize. The [`Deserialize`] impl also accepts a
/// bare integer (read as cents) for robustness.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cost {
    cents: u64,
}

impl Cost {
    pub const ZERO: Cost = Cost { cents: 0 };

    /// Round a USD *dollar* amount (e.g. a provider's `total_cost_usd`) to the
    /// nearest cent. Non-finite or negative inputs clamp to zero.
    pub fn from_usd(dollars: f64) -> Cost {
        let cents = (dollars * 100.0).round();
        Cost {
            cents: if cents.is_finite() && cents > 0.0 {
                cents as u64
            } else {
                0
            },
        }
    }

    pub const fn from_cents(cents: u64) -> Cost {
        Cost { cents }
    }

    pub const fn cents(self) -> u64 {
        self.cents
    }

    /// The amount as a number of dollars, for display and formatting.
    pub fn as_usd(self) -> f64 {
        self.cents as f64 / 100.0
    }

    pub const fn is_zero(self) -> bool {
        self.cents == 0
    }
}

impl std::ops::Add for Cost {
    type Output = Cost;
    fn add(self, rhs: Cost) -> Cost {
        Cost {
            cents: self.cents + rhs.cents,
        }
    }
}

impl std::ops::AddAssign for Cost {
    fn add_assign(&mut self, rhs: Cost) {
        self.cents += rhs.cents;
    }
}

/// Renders as `$0.00`.
impl std::fmt::Display for Cost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "${:.2}", self.as_usd())
    }
}

impl Serialize for Cost {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        // A cent-valued dollars float: canonical (a fixed point of JSON
        // parse→serialize) and byte-identical to the format older records used.
        s.serialize_f64(self.as_usd())
    }
}

impl<'de> Deserialize<'de> for Cost {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Cost, D::Error> {
        struct CostVisitor;
        impl<'de> serde::de::Visitor<'de> for CostVisitor {
            type Value = Cost;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("cost as a USD-dollars number (or integer cents)")
            }
            // On-disk form: dollars, rounded to the cent on the way in.
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<Cost, E> {
                Ok(Cost::from_usd(v))
            }
            // Defensive: a bare integer is read as cents.
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Cost, E> {
                Ok(Cost::from_cents(v))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Cost, E> {
                Ok(Cost::from_cents(v.max(0) as u64))
            }
        }
        d.deserialize_any(CostVisitor)
    }
}

// ---------------------------------------------------------------------------
// Providers & effort
// ---------------------------------------------------------------------------

/// Which agent CLI backs a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
}

impl Provider {
    pub fn label(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Codex => "Codex",
        }
    }
    /// Name of the binary we shell out to.
    pub fn binary(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
        }
    }
    pub fn all() -> [Provider; 2] {
        [Provider::Claude, Provider::Codex]
    }
}

/// Unified reasoning-effort knob. Each model honors a subset (see
/// [`supported_efforts`]); specs are clamped to it before a run.
///
/// Declared least-capable first so the derived [`Ord`] matches capability order —
/// [`Effort::clamp_to`] relies on that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Ultra,
}

impl Effort {
    pub fn label(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
            Effort::Max => "max",
            Effort::Ultra => "ultra",
        }
    }
    /// Value for `claude --effort <e>` (Claude supports the full set).
    pub fn claude_flag(self) -> &'static str {
        self.label()
    }
    /// Value for `codex -c model_reasoning_effort=<e>`.
    pub fn codex_value(self) -> &'static str {
        self.label()
    }
    pub fn all() -> [Effort; 6] {
        [
            Effort::Low,
            Effort::Medium,
            Effort::High,
            Effort::XHigh,
            Effort::Max,
            Effort::Ultra,
        ]
    }

    /// Clamp to the nearest level `supported` actually offers: the highest one at
    /// or below `self`, else the lowest supported. Mirrors how Claude Code itself
    /// clamps an unsupported `--effort`, and keeps us from handing Codex a level
    /// it would reject (e.g. `xhigh` on a non-max model). `supported` is assumed
    /// ascending, as [`supported_efforts`] returns it.
    pub fn clamp_to(self, supported: &[Effort]) -> Effort {
        let mut best = None;
        for &e in supported {
            if e <= self {
                best = Some(e);
            }
        }
        best.or_else(|| supported.first().copied()).unwrap_or(self)
    }
}

/// The reasoning-effort levels a given model actually honors, ordered least- to
/// most-capable. The picker offers only these, and specs are clamped to them (see
/// [`Effort::clamp_to`]), so a run never asks a model for a level it would reject
/// or silently drop.
///
/// * **Claude** — the `opus` (5.5), `sonnet` (5), and `fable` (5.1) aliases take
///   the full range, as do the pinned `claude-opus-5-6`, `claude-opus-5-5` and
///   `claude-fable-5-1` ids: all top out at `max` and have no `ultra`. Haiku
///   4.5 has no effort tiers, so it gets a single neutral entry. Matched by
///   family rather than exact alias, so pinned ids resolve too.
/// * **Codex** — GPT-5.6 Sol and Terra reach `ultra`, while Luna reaches `max`.
///   GPT-5.3 through GPT-5.5 reach `xhigh`, as did the retiring
///   `gpt-5.1-codex-max`; legacy or unknown ids stay at `high`.
///
/// Verified against the Claude Code model-config docs and OpenAI's Codex model
/// docs (Jul 2026 — the pre-5.3 Codex lineup shuts down 2026-07-23), and the
/// Claude Code 2.1.259 baked catalog for Fable 5.1 (Sep 2026: `effort_cost_index`
/// lists `low`…`max`). Opus 5.5 checked the same way against the 2.1.282 catalog
/// (Sep 2026): `capabilities` carries `effort`/`xhigh_effort`/`max_effort` and no
/// `ultra`, and the `opus` alias then targeted `claude-opus-5-5`. Opus 5.6
/// (`claude-opus-5-6`) appears in the Claude Code 2.1.354 model list (Dec 2026)
/// and is given the same levels as Opus 5.5 by decision. Claude Code
/// clamps unsupported levels itself; Codex does not, which is why clamping
/// happens before the CLI call.
pub fn supported_efforts(provider: Provider, model: &str) -> &'static [Effort] {
    use Effort::*;
    match provider {
        Provider::Claude => match model {
            // Haiku 4.5 has no effort tiers — match the family, not just the bare
            // alias, so a pinned id (`claude-haiku-4-5`) is recognized too.
            m if m.contains("haiku") => &[Medium],
            // opus / sonnet / fable — aliases and pinned ids alike — take the
            // full range. Fable 5.1 tops out at `max` (no `ultra`), as do the rest.
            _ => &[Low, Medium, High, XHigh, Max],
        },
        Provider::Codex => match model {
            "gpt-5.6-sol" | "gpt-5.6-terra" => &[Low, Medium, High, XHigh, Max, Ultra],
            "gpt-5.6-luna" => &[Low, Medium, High, XHigh, Max],
            "gpt-5.3-codex" | "gpt-5.4" | "gpt-5.4-mini" | "gpt-5.5" | "gpt-5.1-codex-max" => {
                &[Low, Medium, High, XHigh]
            }
            _ => &[Low, Medium, High],
        },
    }
}

/// A model id plus the effort to run it at. Plan and implement phases each get
/// their own [`ModelSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSpec {
    pub model: String,
    pub effort: Effort,
}

impl ModelSpec {
    pub fn new(model: impl Into<String>, effort: Effort) -> Self {
        ModelSpec {
            model: model.into(),
            effort,
        }
    }
}

// ---------------------------------------------------------------------------
// Board columns
// ---------------------------------------------------------------------------

/// The fixed kanban columns. Derived from [`CardState`] via [`CardState::column`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Column {
    StartingBlock,
    Designing,
    Implementing,
    /// The whole pre-PR gate: work awaiting the user's read, the self-review
    /// pass, the fix picker and the validation check. (Was split into
    /// `AwaitingReview` + `SelfReview`; the alias keeps old records loadable.)
    #[serde(alias = "AwaitingReview")]
    SelfReview,
    PrReview,
    ReadyToMerge,
    /// The PR left GitHub without the in-app review finishing: merged directly,
    /// or closed without merging (see [`CardState::MergedWithoutReview`]).
    MergedWithoutReview,
    #[serde(alias = "Merged")]
    Done,
}

impl Column {
    pub fn title(self) -> &'static str {
        match self {
            Column::StartingBlock => "Starting block",
            Column::Designing => "Designing",
            Column::Implementing => "Implementing",
            Column::SelfReview => "Review",
            Column::PrReview => "PR review",
            Column::ReadyToMerge => "Ready to merge",
            Column::MergedWithoutReview => "Merged w/o review",
            Column::Done => "Done",
        }
    }
    /// Columns shown on the board, in order.
    pub fn board() -> [Column; 8] {
        [
            Column::StartingBlock,
            Column::Designing,
            Column::Implementing,
            Column::SelfReview,
            Column::PrReview,
            Column::ReadyToMerge,
            Column::MergedWithoutReview,
            Column::Done,
        ]
    }
}

/// The columns of the PR-review workflow (reviewing *other* contributors' PRs).
/// Derived from [`ReviewStatus`] via [`ReviewStatus::column`]; the analogue of
/// [`Column`] for the review board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReviewColumn {
    ToReview,
    Reviewing,
    AwaitingValidation,
    Reviewed,
    /// The PR left GitHub before the review finished: merged directly, or
    /// closed without merging (see [`ReviewStatus::MergedWithoutReview`]).
    MergedWithoutReview,
}

impl ReviewColumn {
    pub fn title(self) -> &'static str {
        match self {
            ReviewColumn::ToReview => "To review",
            ReviewColumn::Reviewing => "Reviewing",
            ReviewColumn::AwaitingValidation => "Awaiting validation",
            ReviewColumn::Reviewed => "Reviewed",
            ReviewColumn::MergedWithoutReview => "Merged w/o review",
        }
    }
    /// Columns shown on the review board, in order.
    pub fn board() -> [ReviewColumn; 5] {
        [
            ReviewColumn::ToReview,
            ReviewColumn::Reviewing,
            ReviewColumn::AwaitingValidation,
            ReviewColumn::Reviewed,
            ReviewColumn::MergedWithoutReview,
        ]
    }
}

// ---------------------------------------------------------------------------
// Card state machine states
// ---------------------------------------------------------------------------

/// What an Agent Chat exchange records: a read-only question and its answer,
/// or a requested change and the recap of the run that applied it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ExchangeKind {
    #[default]
    Question,
    Change,
    /// The recap of an update-from-base run that carried no note.
    Update,
}

/// One completed Agent Chat exchange: what the user asked (or requested) and
/// the agent's prose answer (or change recap). `asked_at` (millis) is — despite
/// its name — when the *answer* landed; it is the stable list key the panel
/// renders with. `sent_at` is when the question (or change request) was sent,
/// `0` for exchanges recorded before it was. `kind` is additive — rows written
/// before change requests had one read as questions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaExchange {
    pub question: String,
    pub answer: String,
    pub asked_at: i64,
    #[serde(default)]
    pub sent_at: i64,
    #[serde(default)]
    pub kind: ExchangeKind,
}

/// A card's Agent Chat log: every answered exchange, oldest first.
/// `superseded` records that a write run has since changed the work, so the
/// panel shows nothing expanded — the history is kept, just not resurfaced.
/// `unread` records that a question answer landed and the card has not been
/// opened since, so the board can point at it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CardAnswers {
    pub exchanges: Vec<QaExchange>,
    pub superseded: bool,
    #[serde(default)]
    pub unread: bool,
}

/// A clarifying question raised by the agent that requires the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intervention {
    /// Provider-specific id used to route the answer back to the right request.
    pub request_id: String,
    pub question: String,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesignSub {
    Running,
    Intervention(Intervention),
    AwaitingApproval { plan: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunSub {
    Running,
    Intervention(Intervention),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrReviewSub {
    /// PR created; awaiting the user's "read review comments" action.
    Idle,
    FetchingComments,
    SelectingFixes {
        verdicts: Vec<FixVerdict>,
    },
    ApplyingFixes,
    /// The agent is applying a user-requested free-form change to the already-open
    /// PR — a reprompt from `Idle`, not tied to reviewer comments. Loops back to
    /// `Idle` so the card stays in the PR-review gate (unlike `ApplyingFixes`, the
    /// comment-triage run, which advances to `ReadyToMerge`).
    ApplyingChange,
    /// A fix run stopped to ask. Almost always a conflict resolution that hit a
    /// hunk it couldn't settle from the code and ended its turn with a question
    /// rather than guessing (its question carries `CONFLICT_INTERVENTION_ID`);
    /// a live `AskUserQuestion` from any other fix run parks here too. Either
    /// way nothing has been committed or pushed, and answering relaunches the
    /// fix run with the answer in hand to finish the job.
    AwaitingAnswer(Intervention),
}

/// Sub-states of the pre-PR review gate. Implementation finishes with the work
/// committed in the card's own isolated worktree; the card then sits here while
/// the user reviews it (opening the worktree in their editor or running the
/// preview app), optionally runs a self-review pass (checkbox + agent fix), then
/// opens the PR. Review, fixes, and testing all stay in the card's worktree — the
/// branch never enters the user's main working copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewSub {
    /// Implemented and committed in the worktree; awaiting the user's review.
    /// Offer a self-review pass, skip straight to the PR, or bounce back to the
    /// agent for changes.
    ///
    /// The serde aliases load cards written under the retired hand-checkout states
    /// (`PreCheckout` → not yet reviewed, `AwaitingCommit` → mid hand-review,
    /// `CheckingOut` → mid checkout) into this single "ready for review" state; a
    /// startup pass re-establishes their worktree (see `reconcile_review_worktrees`).
    #[serde(alias = "PreCheckout", alias = "AwaitingCommit", alias = "CheckingOut")]
    ReadyForReview,
    /// The self-review agent is running over the committed diff.
    Reviewing,
    /// Self-review produced verdicts; the user picks which to apply.
    SelectingFixes { verdicts: Vec<FixVerdict> },
    /// The agent is applying the selected self-review fixes.
    ApplyingFixes,
    /// The project's validate command is running in the card's worktree.
    /// `attempt` is 1-based: which check run of the current gate pass this is.
    Validating { attempt: u32 },
    /// An agent run is fixing the `attempt`-th validation failure. `output` is
    /// the capped tail of that failure, kept in the state so a crash-resume can
    /// rebuild the fix prompt.
    FixingValidation { attempt: u32, output: String },
    /// The attempt budget is exhausted; parked for the user with the last
    /// failing output. Offers: re-run the gate, one more agent fix, or open
    /// the PR anyway.
    ValidationFailed { attempt: u32, output: String },
    /// Review done (or skipped) and validation passed (or skipped, or not
    /// configured); ready to open the pull request.
    ReadyForPr,
}

/// Which phase concluded a card needed no work (see [`CardState::NothingToDo`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoWorkPhase {
    Plan,
    Implement,
}

/// Why the agent judged a card needs no code change: the ask is already
/// implemented on the base branch, or it doesn't apply to this codebase at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoWorkKind {
    AlreadyDone,
    NotActionable,
}

impl NoWorkKind {
    /// Short human label, e.g. for the transcript line and the badge.
    pub fn label(self) -> &'static str {
        match self {
            NoWorkKind::AlreadyDone => "already done",
            NoWorkKind::NotActionable => "nothing to do",
        }
    }
}

/// The full lifecycle state of a card. The board column is derived from this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardState {
    StartingBlock,
    Designing(DesignSub),
    /// A read-only investigation run (an "investigate only" card — see
    /// [`crate::domain::config::CardKind`]). Shares [`RunSub`] with
    /// `Implementing` so mid-run questions park on the same intervention flow.
    Investigating(RunSub),
    /// The investigation finished; its conclusion awaits the user. From here the
    /// card can take a follow-up round (back to `Investigating`), convert into
    /// an implementation (via `ResetToStart`), or be marked done.
    Concluded {
        conclusion: String,
    },
    Implementing(RunSub),
    AwaitingReview(ReviewSub),
    PrReview(PrReviewSub),
    ReadyToMerge,
    /// The PR left GitHub without this card's review flow finishing: `merged:
    /// true` means it was merged directly on GitHub while review comments were
    /// still pending; `merged: false` means it was closed without merging.
    /// Parked for the user to acknowledge — exits are the usual card-menu
    /// `ResetToStart` / `MarkDone`. Set by the reconciliation in the PR poll
    /// and the panel's ↻ (see `poll_pr_comments` / `list_reviews`).
    MergedWithoutReview {
        merged: bool,
    },
    /// Terminal: the card is finished — reached by merging its PR or by the user
    /// marking it done. (Serialized as `Done`; older records used `Merged`.)
    #[serde(alias = "Merged")]
    Done,
    /// A run faulted. Carries the state to return to on retry.
    Failed {
        previous: Box<CardState>,
        message: String,
    },
    /// A read-only question run (the user asked the agent something while the
    /// work was parked). Carries the state to return to once answered, like
    /// `Failed`, so a crash/retry re-runs the question — not the parked phase.
    Answering {
        previous: Box<CardState>,
        question: String,
    },
    /// The base branch was merged into the card's branch and an agent is
    /// adapting the card's work to it. Wraps the parked state it was started
    /// from, like `Answering`; `UpdateDone` / Cancel restore it.
    Updating {
        previous: Box<CardState>,
        sub: RunSub,
    },
    /// A plan or implement run concluded the card needs no code change (it's
    /// already done, or the ask isn't actionable) and said why. Parked for the
    /// user: Mark done, proceed anyway with a note, or Back to start.
    NothingToDo {
        phase: NoWorkPhase,
        kind: NoWorkKind,
        explanation: String,
    },
}

impl CardState {
    pub fn column(&self) -> Column {
        match self {
            CardState::StartingBlock => Column::StartingBlock,
            CardState::Designing(_) => Column::Designing,
            // Investigations borrow the two "thinking" columns: the run sits
            // with Designing, and the finished conclusion parks with the other
            // work awaiting the user's read.
            CardState::Investigating(_) => Column::Designing,
            CardState::Concluded { .. } => Column::SelfReview,
            CardState::Implementing(_) => Column::Implementing,
            // The whole pre-PR gate is one column, mirroring `PrReview`: the
            // freshly-implemented work, the self-review pass, the fix picker,
            // the validation check and ready-for-PR. `ReadyForReview` is
            // near-transient now that the review auto-starts, so splitting it
            // out bought an almost-always-empty lane; the per-card status badge
            // spells out which sub-state each card is in.
            CardState::AwaitingReview(_) => Column::SelfReview,
            CardState::PrReview(_) => Column::PrReview,
            CardState::ReadyToMerge => Column::ReadyToMerge,
            CardState::MergedWithoutReview { .. } => Column::MergedWithoutReview,
            CardState::Done => Column::Done,
            CardState::Failed { previous, .. } => previous.column(),
            CardState::Answering { previous, .. } => previous.column(),
            CardState::Updating { previous, .. } => previous.column(),
            // A plan-phase verdict parks next to the parked plans; an
            // implement-phase one where finished work waits for the user.
            CardState::NothingToDo {
                phase: NoWorkPhase::Plan,
                ..
            } => Column::Designing,
            CardState::NothingToDo {
                phase: NoWorkPhase::Implement,
                ..
            } => Column::SelfReview,
        }
    }

    /// The card's underlying lifecycle state, looking through a fault to the
    /// state it will return to on retry. Lifecycle *buttons* key off the raw
    /// state (a faulted card offers Retry, not Merge), but affordances tied to
    /// on-disk artifacts — the worktree preview, the diff — should stay reachable
    /// while a run is faulted, since the worktree is still there. Non-faulted
    /// states return themselves.
    pub fn effective(&self) -> &CardState {
        match self {
            CardState::Failed { previous, .. } => previous.effective(),
            CardState::Answering { previous, .. } => previous.effective(),
            CardState::Updating { previous, .. } => previous.effective(),
            other => other,
        }
    }

    /// True when the card is blocked waiting on a human decision.
    pub fn needs_intervention(&self) -> bool {
        matches!(
            self,
            CardState::Designing(DesignSub::Intervention(_))
                | CardState::Investigating(RunSub::Intervention(_))
                | CardState::Implementing(RunSub::Intervention(_))
                | CardState::Designing(DesignSub::AwaitingApproval { .. })
                | CardState::PrReview(PrReviewSub::SelectingFixes { .. })
                | CardState::PrReview(PrReviewSub::AwaitingAnswer(_))
                | CardState::AwaitingReview(ReviewSub::SelectingFixes { .. })
                | CardState::Updating {
                    sub: RunSub::Intervention(_),
                    ..
                }
        )
    }

    /// True when the card is parked waiting for the user to act. A superset of
    /// [`Self::needs_intervention`] that also covers the hand-off points between
    /// phases (review the finished work, merge) and faulted runs. Drives the
    /// macOS dock badge. Deliberately excludes `StartingBlock` (created but not
    /// yet started by the user), the running sub-states, and the terminal `Done`.
    ///
    /// Note `PrReview(Idle)` (PR open, awaiting comments) is intentionally *not*
    /// here: whether it warrants the badge depends on the fetched reviewer
    /// comments, which only [`Card::needs_attention`] can see.
    pub fn needs_attention(&self) -> bool {
        self.needs_intervention()
            || matches!(
                self,
                CardState::AwaitingReview(
                    ReviewSub::ReadyForReview
                        | ReviewSub::ReadyForPr
                        | ReviewSub::ValidationFailed { .. }
                ) | CardState::Concluded { .. }
                    | CardState::NothingToDo { .. }
                    | CardState::ReadyToMerge
                    | CardState::MergedWithoutReview { .. }
                    | CardState::Failed { .. }
            )
    }

    /// The urgent slice of [`Self::needs_attention`]: a run faulted, validation
    /// gave up, or the agent is blocked on a question. Routine hand-offs (plan
    /// approval, review, merge, fix selection) are deliberately excluded so the
    /// red sidebar dot keeps meaning "something went wrong".
    pub fn needs_urgent_attention(&self) -> bool {
        matches!(
            self,
            CardState::Designing(DesignSub::Intervention(_))
                | CardState::Investigating(RunSub::Intervention(_))
                | CardState::Implementing(RunSub::Intervention(_))
                | CardState::PrReview(PrReviewSub::AwaitingAnswer(_))
                | CardState::AwaitingReview(ReviewSub::ValidationFailed { .. })
                | CardState::Updating {
                    sub: RunSub::Intervention(_),
                    ..
                }
                | CardState::Failed { .. }
        )
    }

    pub fn is_failed(&self) -> bool {
        matches!(self, CardState::Failed { .. })
    }

    /// A state that wraps another one it returns to (see [`Self::effective`]).
    pub fn is_wrapper(&self) -> bool {
        matches!(
            self,
            CardState::Failed { .. } | CardState::Answering { .. } | CardState::Updating { .. }
        )
    }

    /// Whether `self` and `other` are the same phase of the lifecycle: the
    /// same variant down to the sub-state, ignoring payloads that get edited
    /// in place (the fix picker's checkboxes, a failure's message) but not
    /// the ones that mark a new step (a validation attempt, the question an
    /// `Answering` run answers, the state a wrapper returns to).
    pub fn same_phase(&self, other: &CardState) -> bool {
        use std::mem::discriminant as d;
        match (self, other) {
            (CardState::Designing(a), CardState::Designing(b)) => d(a) == d(b),
            (CardState::Investigating(a), CardState::Investigating(b))
            | (CardState::Implementing(a), CardState::Implementing(b)) => d(a) == d(b),
            (CardState::AwaitingReview(a), CardState::AwaitingReview(b)) => match (a, b) {
                (ReviewSub::Validating { attempt: x }, ReviewSub::Validating { attempt: y })
                | (
                    ReviewSub::FixingValidation { attempt: x, .. },
                    ReviewSub::FixingValidation { attempt: y, .. },
                )
                | (
                    ReviewSub::ValidationFailed { attempt: x, .. },
                    ReviewSub::ValidationFailed { attempt: y, .. },
                ) => x == y,
                _ => d(a) == d(b),
            },
            (CardState::PrReview(a), CardState::PrReview(b)) => d(a) == d(b),
            (CardState::Failed { previous: a, .. }, CardState::Failed { previous: b, .. }) => {
                a.same_phase(b)
            }
            (
                CardState::Answering {
                    previous: a,
                    question: qa,
                },
                CardState::Answering {
                    previous: b,
                    question: qb,
                },
            ) => qa == qb && a.same_phase(b),
            (
                CardState::Updating {
                    previous: a,
                    sub: sa,
                },
                CardState::Updating {
                    previous: b,
                    sub: sb,
                },
            ) => d(sa) == d(sb) && a.same_phase(b),
            (a, b) => d(a) == d(b),
        }
    }

    /// True while an agent run is actively executing (no user action possible).
    pub fn is_running(&self) -> bool {
        matches!(
            self,
            CardState::Designing(DesignSub::Running)
                | CardState::Investigating(RunSub::Running)
                | CardState::Implementing(RunSub::Running)
                | CardState::AwaitingReview(
                    ReviewSub::Reviewing
                        | ReviewSub::ApplyingFixes
                        | ReviewSub::Validating { .. }
                        | ReviewSub::FixingValidation { .. }
                )
                | CardState::PrReview(PrReviewSub::FetchingComments)
                | CardState::PrReview(PrReviewSub::ApplyingFixes)
                | CardState::PrReview(PrReviewSub::ApplyingChange)
                | CardState::Answering { .. }
                | CardState::Updating {
                    sub: RunSub::Running,
                    ..
                }
        )
    }

    /// The active intervention question, if any.
    pub fn intervention(&self) -> Option<&Intervention> {
        match self {
            CardState::Designing(DesignSub::Intervention(i)) => Some(i),
            CardState::Investigating(RunSub::Intervention(i)) => Some(i),
            CardState::Implementing(RunSub::Intervention(i)) => Some(i),
            CardState::PrReview(PrReviewSub::AwaitingAnswer(i)) => Some(i),
            CardState::Updating {
                sub: RunSub::Intervention(i),
                ..
            } => Some(i),
            _ => None,
        }
    }

    /// Short human label for the current sub-state (for badges).
    pub fn status_label(&self) -> &'static str {
        match self {
            CardState::StartingBlock => "not started",
            CardState::Designing(DesignSub::Running) => "designing…",
            CardState::Designing(DesignSub::Intervention(_)) => "needs answer",
            CardState::Designing(DesignSub::AwaitingApproval { plan }) => {
                // Not "ready" while the agent is still waiting on answers.
                if crate::agent::plan::parse_plan(plan).1.is_empty() {
                    "plan ready"
                } else {
                    "questions to answer"
                }
            }
            CardState::Investigating(RunSub::Running) => "investigating…",
            CardState::Investigating(RunSub::Intervention(_)) => "needs answer",
            CardState::Concluded { .. } => "conclusion ready",
            CardState::Implementing(RunSub::Running) => "implementing…",
            CardState::Implementing(RunSub::Intervention(_)) => "needs answer",
            CardState::AwaitingReview(ReviewSub::ReadyForReview) => "awaiting review",
            CardState::AwaitingReview(ReviewSub::Reviewing) => "self-reviewing…",
            CardState::AwaitingReview(ReviewSub::SelectingFixes { .. }) => "select fixes",
            CardState::AwaitingReview(ReviewSub::ApplyingFixes) => "applying fixes…",
            CardState::AwaitingReview(ReviewSub::Validating { .. }) => "validating…",
            CardState::AwaitingReview(ReviewSub::FixingValidation { .. }) => "fixing validation…",
            CardState::AwaitingReview(ReviewSub::ValidationFailed { .. }) => "validation failed",
            CardState::AwaitingReview(ReviewSub::ReadyForPr) => "ready for PR",
            CardState::PrReview(PrReviewSub::Idle) => "PR open",
            CardState::PrReview(PrReviewSub::FetchingComments) => "reading comments…",
            CardState::PrReview(PrReviewSub::SelectingFixes { .. }) => "select fixes",
            CardState::PrReview(PrReviewSub::ApplyingFixes) => "applying fixes…",
            CardState::PrReview(PrReviewSub::ApplyingChange) => "applying change…",
            CardState::PrReview(PrReviewSub::AwaitingAnswer(_)) => "needs answer",
            CardState::ReadyToMerge => "ready to merge",
            CardState::MergedWithoutReview { merged: true } => "merged w/o review",
            CardState::MergedWithoutReview { merged: false } => "PR closed",
            CardState::Done => "done",
            CardState::Failed { .. } => "failed",
            CardState::Answering { .. } => "agent replying…",
            CardState::Updating {
                sub: RunSub::Running,
                ..
            } => "updating from base…",
            CardState::Updating {
                sub: RunSub::Intervention(_),
                ..
            } => "needs answer",
            CardState::NothingToDo { kind, .. } => kind.label(),
        }
    }
}

/// Runtime status of a card's in-worktree preview — the project's app launched
/// straight from the card's worktree so the user can test the change without the
/// code ever leaving the worktree. Held in memory by the executor (not persisted);
/// the UI mirrors it into a signal off `PreviewUpdated` events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewStatus {
    /// Running the setup script (deps, isolated DB, per-worktree ports).
    SettingUp,
    /// The app is up; the accompanying `urls` point at it.
    Running,
    /// Not running (never started, or stopped by the user / because it exited).
    Stopped,
    /// Setup or launch failed, or the app exited non-zero. Carries the reason
    /// (command, exit status, output tail) for the toast and the card's retry
    /// button tooltip.
    Failed(String),
}

/// A clickable address of a running preview (`label` = service, e.g. "frontend").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewUrl {
    pub label: String,
    pub url: String,
}

// ---------------------------------------------------------------------------
// PR review data
// ---------------------------------------------------------------------------

/// A single inline review comment fetched from the forge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewComment {
    pub id: u64,
    pub author: String,
    pub path: String,
    pub line: Option<u64>,
    pub body: String,
    /// Set on the synthetic triage item built from a review's *body* (the
    /// summary text of a submitted review, not an inline comment): it holds
    /// that review's [`ReviewSummary::body_key`], so applying the picker can
    /// record the body as handled. GitHub offers no reply endpoint for a
    /// review body and it has no path/line, so a `Some` here also means "no
    /// decline reply, render the location as the review summary".
    /// `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pub review_body_of: Option<String>,
    /// When the comment was posted on the forge, epoch millis; `0` when
    /// unknown (synthetic items, older records).
    #[serde(default)]
    pub created_at: i64,
}

/// The agent's verdict on whether a review comment is worth fixing, plus the
/// user's keep/skip selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixVerdict {
    pub comment: ReviewComment,
    pub worth_fixing: bool,
    /// The agent's honest severity assessment, independent of `worth_fixing`:
    /// `critical` | `high` | `medium` | `low` (empty if unrated).
    #[serde(default)]
    pub severity: String,
    pub rationale: String,
    pub selected: bool,
    /// A short explanation the agent will post as a reply on the comment when the
    /// user chooses *not* to fix it. Only used for PR-comment triage (comments
    /// there are real GitHub comments); empty for local self-review verdicts.
    #[serde(default)]
    pub reply: String,
    /// How the user wants this one addressed — free-form steering typed in the
    /// fix picker, sent alongside the comment it belongs to. Empty when they
    /// just checked the row (the agent never proposes it). `#[serde(default)]`
    /// keeps older records loadable: verdicts live inside the persisted card
    /// state.
    #[serde(default)]
    pub instruction: String,
}

/// One review thread on a PR: the root comment plus its replies, with the
/// thread-level facts the flat comment list can't carry — GitHub's resolved
/// flag and who spoke last. Fetched via GraphQL (`Forge::list_threads`); the
/// node `id` is what the resolve mutation is keyed by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewThread {
    /// GraphQL node id of the thread (not a comment id).
    pub id: String,
    /// Marked resolved on GitHub (by us after a fix, or by anyone by hand).
    pub resolved: bool,
    /// Database ids of the thread's comments, oldest first. These match
    /// [`ReviewComment::id`] from the REST comment list; the first is the
    /// thread's top-level comment — the only id GitHub accepts replies to.
    pub comment_ids: Vec<u64>,
    /// Whether the thread's last comment was authored by the authenticated
    /// user (i.e. we — or the agent acting as us — have the last word).
    pub last_by_viewer: bool,
}

impl ReviewThread {
    /// Whether this thread still awaits an answer from us: not resolved, and
    /// the reviewer (not the viewer) has the last word. This is what gates the
    /// merge gate's "reevaluate comments" offer and what a triage pass reads —
    /// threads we fixed (resolved) or replied to are done, unless the reviewer
    /// followed up after our reply.
    pub fn is_unanswered(&self) -> bool {
        !self.resolved && !self.comment_ids.is_empty() && !self.last_by_viewer
    }
}

/// A submitted PR review: who reviewed and their verdict. Distinct from the
/// *requested* reviewers (collaborators) returned by `list_reviewers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSummary {
    pub author: String,
    /// `APPROVED` / `CHANGES_REQUESTED` / `COMMENTED` / `DISMISSED`.
    pub state: String,
    /// The review's summary text — where a body-only review (a bot report, or
    /// a human's Comment review with no inline comments) carries its entire
    /// content. `#[serde(default)]` keeps records persisted before this was
    /// captured loadable; the poll's reviews comparison refreshes them.
    #[serde(default)]
    pub body: String,
    /// When the review was submitted (ISO timestamp from the forge). With no
    /// usable review id from `gh pr view --json latestReviews`, `author` +
    /// this is what identifies a body across polls — see [`Self::body_key`].
    /// `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pub submitted_at: String,
}

/// FNV-1a over the given text — a tiny hash that is stable across runs and
/// releases, which [`ReviewSummary::body_key`] needs for its persisted keys.
fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

impl ReviewSummary {
    /// A summary with no body — what tests and the simulator mostly need.
    pub fn new(author: impl Into<String>, state: impl Into<String>) -> Self {
        ReviewSummary {
            author: author.into(),
            state: state.into(),
            body: String::new(),
            submitted_at: String::new(),
        }
    }

    /// The durable identity of this review's body: `author@submittedAt`
    /// (author lowercased — GitHub logins are case-insensitive). What
    /// `Card::triaged_review_bodies` records once the body has been handled,
    /// so a new review from the same author (new timestamp) nags afresh.
    ///
    /// With no timestamp (a forge that omitted `submittedAt`), fall back to a
    /// hash of the body text: a bare `author@` key, once recorded as handled,
    /// would swallow every future body-only review from that author. The hash
    /// is FNV-1a rather than [`std::hash::DefaultHasher`] because these keys
    /// persist across program runs and Rust upgrades.
    pub fn body_key(&self) -> String {
        if self.submitted_at.is_empty() {
            format!(
                "{}@body:{:016x}",
                self.author.to_lowercase(),
                fnv1a(self.body.trim())
            )
        } else {
            format!("{}@{}", self.author.to_lowercase(), self.submitted_at)
        }
    }

    /// Whether this review's *body* is feedback the user should read: a
    /// non-verdict review (`COMMENTED`) or a change request whose substance
    /// lives in the summary text. An `APPROVED` body ("LGTM 🚀") is displayed
    /// but never counts — it must not hold the card short of the merge gate.
    pub fn has_body_feedback(&self) -> bool {
        !self.body.trim().is_empty()
            && (self.state.eq_ignore_ascii_case("COMMENTED") || self.requests_changes())
    }
    /// Whether this review approves the PR. GitHub uppercases these, but we
    /// compare case-insensitively so a stray casing can't silently drop the
    /// badge (or strand a card short of the merge gate).
    pub fn is_approved(&self) -> bool {
        self.state.eq_ignore_ascii_case("APPROVED")
    }

    /// Whether this review is blocking on changes the user still owes.
    pub fn requests_changes(&self) -> bool {
        self.state.eq_ignore_ascii_case("CHANGES_REQUESTED")
    }

    /// Whether this review is a definitive verdict the user needs to act on — an
    /// approval to merge, or a change request to address. A bare `COMMENTED`
    /// review (frequently an automated one) or a `DISMISSED` prior review isn't;
    /// any inline comments it carried are surfaced separately via the reviewer
    /// comment count.
    pub fn is_actionable(&self) -> bool {
        self.is_approved() || self.requests_changes()
    }
}

/// A PR's lifecycle state as last recorded on the card. Serialized as the
/// lowercase strings cards have always stored (`"open"`, `"draft"`, …), so
/// records written when this was a bare `String` load unchanged; decoding is
/// case-insensitive and anything unrecognized reads as `Open` — the state
/// that moves nothing — rather than failing the whole card.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PrState {
    #[default]
    Open,
    Draft,
    Merged,
    Closed,
}

impl PrState {
    /// The open state matching a forge's draft flag.
    pub fn open(draft: bool) -> Self {
        if draft {
            PrState::Draft
        } else {
            PrState::Open
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PrState::Open => "open",
            PrState::Draft => "draft",
            PrState::Merged => "merged",
            PrState::Closed => "closed",
        }
    }

    /// Case-insensitive parse; unknown input is `Open` (see the type docs).
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "draft" => PrState::Draft,
            "merged" => PrState::Merged,
            "closed" => PrState::Closed,
            _ => PrState::Open,
        }
    }
}

impl std::fmt::Display for PrState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lets fixtures keep writing `state: "open".into()`.
impl From<&str> for PrState {
    fn from(s: &str) -> Self {
        PrState::parse(s)
    }
}

/// Compares against the stored spelling (`"open"`, `"draft"`, …), so a check
/// written against the string form still reads naturally.
impl PartialEq<&str> for PrState {
    fn eq(&self, other: &&str) -> bool {
        self.as_str().eq_ignore_ascii_case(other)
    }
}

impl<'de> Deserialize<'de> for PrState {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Ok(PrState::parse(&String::deserialize(d)?))
    }
}

/// Metadata about a created pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrInfo {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub state: PrState,
    /// The GitHub login requested to review this PR when it was opened. Anchors
    /// the reviewer-comment count that drives the dock badge — comparing comment
    /// authors against this, not a project-wide setting, so a later config change
    /// (or a per-PR override) doesn't misattribute feedback. `None` for PRs
    /// opened with no reviewer or before this was captured; `#[serde(default)]`
    /// keeps those records loadable.
    #[serde(default)]
    pub reviewer: Option<String>,
    /// Whether `reviewer` records the actual choice made when the PR was
    /// opened — which makes `None` mean "the user explicitly asked for no
    /// reviewer", not "unknown". Records persisted before this was captured
    /// deserialize `false`, and only for them does
    /// [`Self::effective_reviewer`] assume the project's configured reviewer.
    #[serde(default)]
    pub reviewer_recorded: bool,
}

impl PrInfo {
    /// The reviewer whose verdict this PR is waiting on, shared by the eager
    /// advance at PR creation, the background poll, and the manual refresh.
    ///
    /// `fallback` is the project's configured reviewer. It applies only to
    /// legacy records that never captured a per-PR choice: on those, `None`
    /// most plausibly means the PR was opened for the configured reviewer
    /// before we stored it here. On a PR that did record its choice, `None` is
    /// the user's explicit "no reviewer" and the fallback must NOT override it
    /// — nobody was requested on GitHub, so no approval will ever land, and
    /// waiting on the configured reviewer would strand the card at the PR gate.
    pub fn effective_reviewer<'a>(&'a self, fallback: Option<&'a str>) -> Option<&'a str> {
        if self.reviewer_recorded {
            self.reviewer.as_deref()
        } else {
            self.reviewer.as_deref().or(fallback)
        }
    }
}

/// Token usage reported by a provider run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, rhs: Usage) {
        self.input_tokens += rhs.input_tokens;
        self.output_tokens += rhs.output_tokens;
    }
}

// ---------------------------------------------------------------------------
// PR review workflow (reviewing other contributors' PRs)
// ---------------------------------------------------------------------------

/// The verdict attached to a submitted GitHub review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ReviewEvent {
    /// A plain review with comments and no explicit approval (`COMMENT`).
    #[default]
    Comment,
    /// Request changes (`REQUEST_CHANGES`).
    RequestChanges,
    /// Approve the PR (`APPROVE`).
    Approve,
}

impl ReviewEvent {
    /// The value the GitHub reviews API expects for `event`.
    pub fn api_value(self) -> &'static str {
        match self {
            ReviewEvent::Comment => "COMMENT",
            ReviewEvent::RequestChanges => "REQUEST_CHANGES",
            ReviewEvent::Approve => "APPROVE",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            ReviewEvent::Comment => "Comment",
            ReviewEvent::RequestChanges => "Request changes",
            ReviewEvent::Approve => "Approve",
        }
    }
    pub fn all() -> [ReviewEvent; 3] {
        [
            ReviewEvent::Comment,
            ReviewEvent::RequestChanges,
            ReviewEvent::Approve,
        ]
    }
}

/// A single inline comment the review agent drafted, plus the user's keep/skip
/// selection. Becomes a GitHub review comment when the review is published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftComment {
    pub path: String,
    pub line: Option<u64>,
    pub body: String,
    /// `critical` | `high` | `medium` | `low` (empty if unrated).
    #[serde(default)]
    pub severity: String,
    /// Whether the user has this comment checked for inclusion in the review.
    pub selected: bool,
}

/// The UI's typed-but-unsent input, persisted so a restart (or a crash) doesn't
/// lose it. The core treats it as an opaque blob: the app owns the meaning of
/// every field, and loads it once at startup.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UiDrafts {
    #[serde(default)]
    pub entries: Vec<StoredDraft>,
    /// The edit buffer for one PR review's drafted comments, if any.
    #[serde(default)]
    pub review_edits: Option<StoredReviewEdits>,
}

/// One draft slot: the card, review or session it belongs to, the UI's field
/// name for it (e.g. `"chat"`), and its value as the UI stores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredDraft {
    pub owner: Uuid,
    pub field: String,
    pub value: String,
}

/// The user's working copy of a review's drafted comments, alongside the
/// comments exactly as the agent drafted them (`origin`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredReviewEdits {
    pub review_id: Uuid,
    pub origin: Vec<DraftComment>,
    pub comments: Vec<DraftComment>,
    pub summary: String,
    pub verdict: ReviewEvent,
}

/// The rolled-up state of a PR's CI checks, collapsed from GitHub's
/// `statusCheckRollup` to the four outcomes the board distinguishes. A failing
/// or still-running build is worth knowing *before* spending a review pass on
/// the PR, so it rides on the task rather than requiring a trip to GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CheckStatus {
    /// No checks are configured, or none have reported yet.
    #[default]
    None,
    /// At least one check is queued or in progress, and none has failed.
    Pending,
    /// Every check that reported concluded successfully (or was skipped).
    Passing,
    /// At least one check failed, errored, or timed out.
    Failing,
}

impl CheckStatus {
    pub fn label(self) -> &'static str {
        match self {
            CheckStatus::None => "no checks",
            CheckStatus::Pending => "checks running",
            CheckStatus::Passing => "checks passing",
            CheckStatus::Failing => "checks failing",
        }
    }

    /// A compact glyph for the board card, where space is at a premium.
    pub fn glyph(self) -> &'static str {
        match self {
            CheckStatus::None => "–",
            CheckStatus::Pending => "•",
            CheckStatus::Passing => "✓",
            CheckStatus::Failing => "✗",
        }
    }

    /// The CSS modifier for this status (`check check-<x>`).
    pub fn css_class(self) -> &'static str {
        match self {
            CheckStatus::None => "check",
            CheckStatus::Pending => "check check-pending",
            CheckStatus::Passing => "check check-pass",
            CheckStatus::Failing => "check check-fail",
        }
    }

    /// Whether this is worth showing at all — "no checks" is noise on a repo
    /// that runs none.
    pub fn is_reportable(self) -> bool {
        !matches!(self, CheckStatus::None)
    }
}

/// Whether a PR merges cleanly into its base, from GitHub's `mergeable` field.
/// `Unknown` is GitHub still computing it (or not reporting), and is not shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Mergeable {
    #[default]
    Unknown,
    /// Merges cleanly.
    Clean,
    /// Conflicts with the base branch.
    Conflicting,
}

impl Mergeable {
    pub fn is_conflicting(self) -> bool {
        matches!(self, Mergeable::Conflicting)
    }
}

/// The lifecycle state of a PR under review. The review-board column is derived
/// from this via [`ReviewStatus::column`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewStatus {
    /// Discovered by the poll; no review run started yet.
    ToReview,
    /// The branch is checked out in a worktree and the review agent is running.
    Reviewing,
    /// The agent finished; the user picks/edits which drafted comments to send.
    AwaitingValidation {
        drafts: Vec<DraftComment>,
        summary: String,
        event: ReviewEvent,
    },
    /// The review was submitted to GitHub.
    Reviewed,
    /// The review was published and a write agent is implementing the comments
    /// the reviewer pledged to fix, in the PR's own checkout. `base_sha` is the
    /// PR head the worktree was rebuilt on, recorded at launch (empty while the
    /// run is still queued): it is the diff base for the gate and proves the
    /// branch moved. `comments` ride along so a redo or a retry needs no
    /// re-review.
    Fixing {
        comments: Vec<DraftComment>,
        base_sha: String,
        /// The user's feedback on a redo ("keep the helper private"), folded
        /// into the run's prompt. Empty on the first pass. Kept in the state so
        /// a queued or crash-resumed run rebuilds the same prompt.
        note: String,
    },
    /// The fix is committed in the checkout and waiting for the user to read the
    /// diff and approve the push. Nothing has been pushed yet. `summary` is the
    /// agent's own account of what it changed.
    FixReady {
        comments: Vec<DraftComment>,
        base_sha: String,
        summary: String,
    },
    /// The PR left GitHub before the review finished: `merged: true` means it
    /// was merged without waiting for this review; `merged: false` means it was
    /// closed without merging. Kept on the board (rather than pruned) precisely
    /// because "merged without review" is worth seeing; dismiss clears it. Set
    /// by the scan's reconciliation, which also flips it back to `ToReview` if
    /// the PR is reopened.
    MergedWithoutReview { merged: bool },
    /// A run faulted. Carries the state to return to on retry.
    Failed {
        previous: Box<ReviewStatus>,
        message: String,
    },
}

impl ReviewStatus {
    pub fn column(&self) -> ReviewColumn {
        match self {
            ReviewStatus::ToReview => ReviewColumn::ToReview,
            ReviewStatus::Reviewing => ReviewColumn::Reviewing,
            ReviewStatus::AwaitingValidation { .. } => ReviewColumn::AwaitingValidation,
            // The review *is* published in both fix states — the fix is an
            // addendum to it, not a step before it.
            ReviewStatus::Reviewed
            | ReviewStatus::Fixing { .. }
            | ReviewStatus::FixReady { .. } => ReviewColumn::Reviewed,
            ReviewStatus::MergedWithoutReview { .. } => ReviewColumn::MergedWithoutReview,
            ReviewStatus::Failed { previous, .. } => previous.column(),
        }
    }

    /// True while an agent is actively running for this task — the review pass
    /// or the follow-up fix run (drives startup recovery and the board spinner).
    /// `FixReady` is a gate, not a run, so it is excluded.
    pub fn is_running(&self) -> bool {
        matches!(self, ReviewStatus::Reviewing | ReviewStatus::Fixing { .. })
    }

    /// The comments a fix run was launched for and the PR head it started from,
    /// for the two fix states. `None` for every other status — including a
    /// `Failed` wrapping one, which callers unwrap through `previous` themselves
    /// so they can tell a live gate from a faulted one.
    pub fn fix_state(&self) -> Option<(&[DraftComment], &str)> {
        match self {
            ReviewStatus::Fixing {
                comments, base_sha, ..
            }
            | ReviewStatus::FixReady {
                comments, base_sha, ..
            } => Some((comments, base_sha)),
            _ => None,
        }
    }

    /// [`Self::fix_state`] looked through `Failed`: the comments and base sha of
    /// a fix that is running, waiting at the gate, or faulted out of either.
    /// This is what keeps the gate's actions (push, redo, discard) available
    /// after a rejected push or a crashed fix run.
    pub fn fix_gate(&self) -> Option<(&[DraftComment], &str)> {
        match self {
            ReviewStatus::Failed { previous, .. } => previous.fix_gate(),
            other => other.fix_state(),
        }
    }

    /// The PR head a fix's diff is taken over: [`Self::fix_gate`]'s base sha, once
    /// one has been recorded (a fix run still queued has none yet). While this is
    /// `Some`, the review's diff shows the fix commits alone rather than the PR —
    /// the executor computes it this way and the app drops a cached diff when it
    /// changes, so the two never disagree about which diff an id means.
    pub fn fix_diff_base(&self) -> Option<&str> {
        self.fix_gate()
            .map(|(_, sha)| sha)
            .filter(|sha| !sha.is_empty())
    }

    /// Whether a fix is committed and waiting at the gate (as opposed to a fix
    /// run still in flight, or one that faulted before committing). A fault
    /// *after* the gate — a rejected push — still counts.
    pub fn fix_gate_ready(&self) -> bool {
        match self {
            ReviewStatus::FixReady { .. } => true,
            ReviewStatus::Failed { previous, .. } => previous.fix_gate_ready(),
            _ => false,
        }
    }

    pub fn is_failed(&self) -> bool {
        matches!(self, ReviewStatus::Failed { .. })
    }

    /// True once the PR's fate no longer depends on a run: the review was
    /// submitted, or the PR left GitHub. Nothing may move a settled task to
    /// `Failed` — only the scan's reconciliation changes it (reopen heals
    /// `MergedWithoutReview` back to `ToReview`).
    pub fn is_settled(&self) -> bool {
        matches!(
            self,
            ReviewStatus::Reviewed | ReviewStatus::MergedWithoutReview { .. }
        )
    }

    /// True when the user must act: a PR waiting to be reviewed, drafts waiting
    /// to be validated, or a faulted run. Feeds the sidebar / dock badge counts.
    pub fn needs_attention(&self) -> bool {
        matches!(
            self,
            ReviewStatus::ToReview
                | ReviewStatus::AwaitingValidation { .. }
                | ReviewStatus::FixReady { .. }
                | ReviewStatus::MergedWithoutReview { .. }
                | ReviewStatus::Failed { .. }
        )
    }

    pub fn status_label(&self) -> &'static str {
        match self {
            ReviewStatus::ToReview => "to review",
            ReviewStatus::Reviewing => "reviewing…",
            ReviewStatus::AwaitingValidation { .. } => "validate",
            ReviewStatus::Reviewed => "reviewed",
            ReviewStatus::Fixing { .. } => "fixing…",
            ReviewStatus::FixReady { .. } => "fix ready",
            ReviewStatus::MergedWithoutReview { merged: true } => "merged w/o review",
            ReviewStatus::MergedWithoutReview { merged: false } => "PR closed",
            ReviewStatus::Failed { .. } => "failed",
        }
    }
}

/// A pull request authored by someone else that the user is reviewing. Distinct
/// from [`Card`] (which represents the user's *own* work and owns its branch/PR).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewTask {
    pub id: Uuid,
    pub project_id: Uuid,
    pub pr_number: u64,
    pub pr_title: String,
    pub author: String,
    pub url: String,
    /// The PR's description as written by its author. Reviewing without it means
    /// judging the diff with no stated intent, so the scan stores it and the
    /// detail panel shows it above everything else. `#[serde(default)]` keeps
    /// tasks recorded before this existed loadable.
    #[serde(default)]
    pub body: String,
    /// Rolled-up CI state, refreshed by every scan.
    #[serde(default)]
    pub checks: CheckStatus,
    /// Whether the PR merges cleanly, refreshed by every scan.
    #[serde(default)]
    pub mergeable: Mergeable,
    /// The PR's head branch name. Shown in the UI; the review checkout fetches
    /// GitHub's `pull/<n>/head` (works for forks) and falls back to this branch
    /// on origin for same-repo PRs when GitHub is missing that ref.
    pub head_ref: String,
    /// The branch the PR targets, used as the diff base for the review agent.
    pub base_ref: String,
    pub status: ReviewStatus,
    /// The user's free-form steering for this review ("focus on the migration",
    /// "the author is new — explain your reasoning"), folded into the run's
    /// prompt. Set from the panel when the review is started, so a retry keeps
    /// steering the same way. `#[serde(default)]` keeps older tasks loadable.
    #[serde(default)]
    pub guidance: String,
    pub worktree_path: Option<PathBuf>,
    /// Full sha of the PR head the latest review run read. Publishing anchors
    /// the drafts against this commit and pins the forge review to it, so a
    /// push by the author after the review can't make GitHub refuse the whole
    /// review over a line that no longer exists. `None` for tasks reviewed
    /// before this was recorded — publish then falls back to the local review
    /// branch. `#[serde(default)]` keeps those tasks loadable.
    #[serde(default)]
    pub reviewed_sha: Option<String>,
    /// Stable id minted at task creation, surfaced to providers via `RunConfig`.
    pub session_id: Uuid,
    /// Provider session id of the most recent review run (for `--resume`).
    pub last_session: Option<String>,
    #[serde(rename = "cost_usd", default)]
    pub cost: Cost,
    /// When the PR first became ready for review on the forge (its first
    /// ready-for-review event, or its creation if it never was a draft), ms.
    /// `None` until a scan resolves it; `#[serde(default)]` keeps old tasks
    /// loadable.
    #[serde(default)]
    pub ready_at: Option<i64>,
    /// When the latest review draft was produced (the task entered
    /// `AwaitingValidation`), ms. `None` until a review run finishes.
    #[serde(default)]
    pub drafted_at: Option<i64>,
    /// When the review was published to the forge, ms.
    #[serde(default)]
    pub published_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ReviewTask {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        project_id: Uuid,
        pr_number: u64,
        pr_title: impl Into<String>,
        author: impl Into<String>,
        url: impl Into<String>,
        head_ref: impl Into<String>,
        base_ref: impl Into<String>,
    ) -> Self {
        let now = now_millis();
        ReviewTask {
            id: Uuid::new_v4(),
            project_id,
            pr_number,
            pr_title: pr_title.into(),
            author: author.into(),
            url: url.into(),
            body: String::new(),
            checks: CheckStatus::None,
            mergeable: Mergeable::Unknown,
            head_ref: head_ref.into(),
            base_ref: base_ref.into(),
            status: ReviewStatus::ToReview,
            guidance: String::new(),
            worktree_path: None,
            reviewed_sha: None,
            session_id: Uuid::new_v4(),
            last_session: None,
            cost: Cost::ZERO,
            ready_at: None,
            drafted_at: None,
            published_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn column(&self) -> ReviewColumn {
        self.status.column()
    }

    /// How long this PR has been waiting: when it first became ready for
    /// review, or — when the forge never told us — when usine first saw it.
    /// The board's sort and its age badge both read this so they agree.
    pub fn ready_since(&self) -> i64 {
        self.ready_at.unwrap_or(self.created_at)
    }

    /// The local branch a review checkout lands on. Stable per PR, so the diff
    /// viewer and the review run agree on what to read without coordinating.
    pub fn local_branch(&self) -> String {
        format!("usine-review/{}", self.pr_number)
    }

    /// The base to diff this PR against, falling back to the project's default
    /// when GitHub reported none.
    pub fn diff_base(&self, project_default: &str) -> String {
        if self.base_ref.is_empty() {
            project_default.to_string()
        } else {
            self.base_ref.clone()
        }
    }
}

// ---------------------------------------------------------------------------
// Project & card
// ---------------------------------------------------------------------------

/// A project is a local folder (expected to be a git repo).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: Uuid,
    pub name: String,
    pub path: PathBuf,
    pub config: crate::domain::config::ProjectConfig,
}

impl Project {
    /// Whether a PR opened on this project will get CI checks. Prefers what has
    /// actually been observed on this project's PRs
    /// ([`ProjectConfig::ci_checks`](crate::domain::config::ProjectConfig::ci_checks));
    /// until anything has been, falls back to asking the checkout whether it
    /// carries CI configuration for its forge at all (GitHub Actions workflows,
    /// Azure Pipelines YAML). Drives the optimistic "CI is in flight" the merge
    /// gate needs in the seconds after a push, before the forge has registered
    /// the run.
    pub fn expects_ci(&self) -> bool {
        self.config
            .ci_checks
            .unwrap_or_else(|| self.config.effective_forge().expects_ci_offline(&self.path))
    }

    pub fn new(
        name: impl Into<String>,
        path: PathBuf,
        config: crate::domain::config::ProjectConfig,
    ) -> Self {
        Project {
            id: Uuid::new_v4(),
            name: name.into(),
            path,
            config,
        }
    }
}

/// How long an optimistic "CI is in flight" survives an empty `statusCheckRollup`
/// before it is taken at face value. GitHub registers a push's workflow runs
/// within seconds, so this is generous — it only has to outlast the race, and a
/// real status landing clears it early either way.
pub const CI_REGISTER_GRACE: std::time::Duration = std::time::Duration::from_secs(90);

/// How long a locally-invalidated mergeability distrusts a `CONFLICTING` read
/// from the forge. Pushing a merge commit cures a conflict locally seconds
/// before GitHub recomputes the PR's mergeability, so the first poll after the
/// push routinely reports the conflict the push just fixed. Taking that at face
/// value re-gated the merge button — and re-offered a resolve run — for the
/// whole five minutes until the next tick. A `MERGEABLE` read is good news and
/// is never distrusted, so this only has to outlast the recompute.
pub const MERGEABILITY_RECOMPUTE_GRACE: std::time::Duration = std::time::Duration::from_secs(90);

/// Where a card was filed from. Informational: reported by the MCP read tools.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardOrigin {
    /// Filed by the user in the app (and every record written before this
    /// field existed).
    #[default]
    Board,
    /// Filed by the MCP `create_card` tool.
    Mcp,
}

/// A unit of work moving across the board.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Card {
    pub id: Uuid,
    pub project_id: Uuid,
    pub title: String,
    /// The task prompt handed to the agent.
    pub description: String,
    pub state: CardState,
    pub config: CardConfig,
    /// A stable id minted at card creation and surfaced to providers via
    /// [`crate::agent::provider::RunConfig`]. The real CLIs derive and report their own
    /// session id through the run's init event (captured in `last_session`); the
    /// simulator uses this one directly.
    pub session_id: Uuid,
    /// The provider (Claude) session id of the most recent run, captured from
    /// its init event. Used to `--resume` that conversation on a Resume or when
    /// answering a mid-run question.
    pub last_session: Option<String>,
    pub worktree_path: Option<PathBuf>,
    pub branch: Option<String>,
    pub pr: Option<PrInfo>,
    #[serde(rename = "cost_usd", default)]
    pub cost: Cost,
    /// Clarifying questions answered and change requests made during this card's
    /// runs. Captured so "send back to the starting block" can fold them into the
    /// prompt for a clean restart. Each entry is a self-contained, readable block.
    /// `#[serde(default)]` keeps records written before this field existed loadable.
    #[serde(default)]
    pub qa_log: Vec<String>,
    /// How many review comments this card's PR has from the **assigned** reviewer
    /// (the one requested on the PR, or the project default), as of the last
    /// background poll or manual refresh. Drives the dock badge for a
    /// `PrReview(Idle)` card, so *only* the assigned reviewer's feedback nags — a
    /// comment from another reviewer is surfaced through [`Self::comment_count`]
    /// (the panel's triage button) without lighting the badge.
    /// `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pub reviewer_comment_count: usize,
    /// How many review comments this card's PR has in total, across *all*
    /// reviewers, as of the last background poll or manual refresh. Gates the
    /// panel's triage button so feedback from any reviewer — not just the assigned
    /// one — can be read and addressed, even when (per [`Self::reviewer_comment_count`])
    /// it doesn't badge the card. `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pub comment_count: usize,
    /// How many review *threads* on this card's PR still await an answer from
    /// us (unresolved, with the reviewer having the last word — see
    /// [`ReviewThread::is_unanswered`]), as of the last background poll or
    /// refresh. Unlike the raw comment counts this goes back to zero once a
    /// triage pass fixes or replies to everything, so it can gate the merge
    /// gate's "reevaluate comments" offer: it is non-zero exactly when comments
    /// landed after (or survived) the last pass. `#[serde(default)]` keeps
    /// older records loadable.
    #[serde(default)]
    pub unanswered_count: usize,
    /// The reviews submitted on this card's PR (who reviewed, and their verdict),
    /// as of the last background poll or manual refresh. Kept on the card — rather
    /// than fetched by the panel on open — so the same poll that refreshes
    /// [`Self::reviewer_comment_count`] keeps this list in step with it.
    /// `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pub reviews: Vec<ReviewSummary>,
    /// The [`ReviewSummary::body_key`]s of review bodies already handled — via
    /// a triage pass whose picker was applied, or the panel's explicit "Mark
    /// as read". A body-only review counts as feedback (badge, triage offer,
    /// merge-gate block) exactly until its key lands here; keys of reviews no
    /// longer in [`Self::reviews`] are harmless leftovers. `#[serde(default)]`
    /// keeps older records loadable.
    #[serde(default)]
    pub triaged_review_bodies: Vec<String>,
    /// The rolled-up CI state of this card's PR, as of the last background poll
    /// or manual refresh. Gates the merge button: a red or still-running build
    /// blocks the merge (with an explicit "merge anyway" override), and a red
    /// one offers an agent fix. `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pub checks: CheckStatus,
    /// When this card's PR last had CI optimistically marked in flight (the PR
    /// was opened, or a push landed, on a project that runs CI), in epoch
    /// millis. GitHub takes a few seconds to register a push's workflow runs,
    /// and taking that empty rollup at face value is what made a freshly-opened
    /// PR go green — and badge — before its build existed. Cleared as soon as a
    /// real status lands, or once [`CI_REGISTER_GRACE`] has passed with nothing
    /// reported (see [`Card::settle_checks`]). `#[serde(default)]` keeps older
    /// records loadable.
    #[serde(default)]
    pub ci_awaited_since: Option<i64>,
    /// Whether this card's PR merges cleanly into its base, as of the last
    /// background poll or manual refresh. Gates the merge button: a conflicting
    /// PR can't be merged server-side at all, so the board offers a resolve run
    /// instead of a merge that would only fail. `#[serde(default)]` keeps older
    /// records loadable.
    #[serde(default)]
    pub mergeable: Mergeable,
    /// When this card's cached mergeability was last invalidated by a push of
    /// ours (a resolve run's merge commit, or any run pushing onto the PR), in
    /// epoch millis. The forge keeps answering with the pre-push mergeability
    /// until it recomputes, so within [`MERGEABILITY_RECOMPUTE_GRACE`] a
    /// `Conflicting` read is treated as "not recomputed yet" rather than as the
    /// conflict returning (see [`Card::settle_mergeable`]). Cleared as soon as a
    /// read is taken at face value. `#[serde(default)]` keeps older records
    /// loadable.
    #[serde(default)]
    pub mergeable_stale_since: Option<i64>,
    /// Set when a no-PR merge ("Merge into <base>") was refused because the
    /// branch conflicts with the base. Only meaningful in `ReadyForPr`: the
    /// board and panel then lead with "Update from base" instead of Create PR.
    /// Cleared whenever the card leaves `ReadyForPr` (an update run, a PR, a
    /// revision…) and on `BackToStart`. `#[serde(default)]` keeps older records
    /// loadable.
    #[serde(default)]
    pub local_merge_conflict: bool,
    /// A user-set "waiting on something outside Usine" marker. Purely cosmetic:
    /// the board tints the card and shows a "blocked" chip, and the card stops
    /// counting toward the attention badges — no run, poll, or transition looks
    /// at it. Only the user toggles it (it survives `BackToStart` / `MarkDone`).
    /// `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pub blocked: bool,
    /// The optional message the user typed when marking the card blocked
    /// ("waiting on the design review"). Shown on the board card and in the
    /// panel header; `None` when they didn't type one. Cleared with the marker,
    /// so a stale reason can't outlive the block. `#[serde(default)]` keeps
    /// older records loadable.
    #[serde(default)]
    pub blocked_note: Option<String>,
    /// The parked state this card was in when its current designing /
    /// investigating / implementing run was entered (the plan awaiting
    /// approval, a review-gate state, the conclusion), so Stop can step back to
    /// it instead of to the starting block. `None` for a run started from the
    /// starting block. Only meaningful while in one of those three phases;
    /// survives a crash + Retry (which re-enters via `Failed`). Maintained by
    /// [`note_entry`](crate::domain::state_machine::note_entry).
    /// `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pub entered_from: Option<CardState>,
    /// The earlier rounds of an investigation, oldest first: each conclusion the
    /// user followed up on, with what they sent back. Recorded when "Investigate
    /// further" launches, so the panel can keep them next to the current round's
    /// questions. Cleared on a fresh first round, a conversion to an
    /// implementation, and `BackToStart`. `#[serde(default)]` keeps older
    /// records loadable.
    #[serde(default)]
    pub investigation_rounds: Vec<InvestigationRound>,
    /// The card's scenario script: a bash script the agent wrote to add the
    /// test data the repo's seed lacks, replayed on every fresh preview start
    /// right after the setup script (see `executor::scenario`). Kept here
    /// rather than only in the worktree — where it lives as the git-excluded
    /// [`crate::agent::testing::SCENARIO_FILE`] — so it survives a rebuilt
    /// worktree. Cleared by `BackToStart` and the panel's "Remove".
    /// `#[serde(default)]` keeps older records loadable.
    #[serde(default)]
    pub scenario_script: Option<String>,
    /// Who filed the card — see [`CardOrigin`]. Set once at creation and never
    /// rewritten. `#[serde(default)]` loads older records as `Board`.
    #[serde(default)]
    pub origin: CardOrigin,
    /// When the card's underlying state ([`CardState::effective`]) last
    /// changed, epoch millis: a question run, a fault or an update wrapping it
    /// leaves it alone, so a plan keeps its "drafted" time through a chat
    /// question. Stamped by the store's card write path (see
    /// [`Card::stamp_transition`]), so every transition is covered without
    /// each call site minding it. `0` for records written before it existed
    /// (the UI then shows no time).
    #[serde(default)]
    pub state_since: i64,
    /// When the current wrapper state (`Answering`, `Failed`, `Updating`)
    /// was entered or changed sub-state, epoch millis; `None` outside one.
    #[serde(default)]
    pub wrapped_since: Option<i64>,
    /// When the card last went from not running to running (an agent run, a
    /// validation…), epoch millis. Answering a mid-run question restarts the
    /// run, so this is the earliest moment whose input the latest run's
    /// output can have seen. An Agent Chat question run doesn't count: it
    /// produces no plan or code. Stamped with `state_since`.
    #[serde(default)]
    pub run_started_at: Option<i64>,
    /// When the plan was approved (the card left `AwaitingApproval` for
    /// `Implementing`), epoch millis. Cleared on back-to-start.
    #[serde(default)]
    pub plan_approved_at: Option<i64>,
    /// When the PR's status (CI, mergeability, reviews) was last fetched from
    /// the forge by the background poll or a manual refresh, epoch millis.
    #[serde(default)]
    pub pr_polled_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// One finished investigation round the user followed up on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvestigationRound {
    /// The round's conclusion, verbatim (findings block included), so the panel
    /// can re-render its Conclusion / Findings tabs.
    pub conclusion: String,
    /// What the user sent back: their answers to the round's questions plus the
    /// dig-deeper note, as one combined feedback.
    pub follow_up: String,
    /// When the follow-up was launched, in epoch millis.
    pub at: i64,
}

impl Card {
    pub fn new(
        project_id: Uuid,
        title: impl Into<String>,
        description: impl Into<String>,
        config: CardConfig,
    ) -> Self {
        let now = now_millis();
        Card {
            id: Uuid::new_v4(),
            project_id,
            title: title.into(),
            description: description.into(),
            state: CardState::StartingBlock,
            config,
            session_id: Uuid::new_v4(),
            last_session: None,
            worktree_path: None,
            branch: None,
            pr: None,
            cost: Cost::ZERO,
            qa_log: Vec::new(),
            reviewer_comment_count: 0,
            comment_count: 0,
            unanswered_count: 0,
            reviews: Vec::new(),
            triaged_review_bodies: Vec::new(),
            checks: CheckStatus::None,
            ci_awaited_since: None,
            mergeable: Mergeable::Unknown,
            mergeable_stale_since: None,
            local_merge_conflict: false,
            blocked: false,
            blocked_note: None,
            entered_from: None,
            investigation_rounds: Vec::new(),
            scenario_script: None,
            origin: CardOrigin::Board,
            state_since: now,
            wrapped_since: None,
            run_started_at: None,
            plan_approved_at: None,
            pr_polled_at: 0,
            created_at: now,
            updated_at: now,
        }
    }

    /// Stamp the time fields a write from `old` to `self` implies:
    /// [`Self::state_since`] when the state changed, [`Self::run_started_at`]
    /// when the card started running, and [`Self::plan_approved_at`] when a
    /// plan awaiting approval went to implementation. `old` is `None` for a
    /// first write, which only fills a missing `state_since` — a card copied
    /// into a fresh database keeps its times. Called by the store on every
    /// card write.
    pub fn stamp_transition(&mut self, old: Option<&Card>, now: i64) {
        let Some(old) = old else {
            if self.state_since <= 0 {
                self.state_since = now;
            }
            return;
        };
        if old.state.same_phase(&self.state) {
            return;
        }
        if !old.state.effective().same_phase(self.state.effective()) {
            self.state_since = now;
        }
        self.wrapped_since = self.state.is_wrapper().then_some(now);
        if self.state.is_running()
            && !old.state.is_running()
            && !matches!(self.state, CardState::Answering { .. })
        {
            self.run_started_at = Some(now);
        }
        match (&old.state, &self.state) {
            (
                CardState::Designing(DesignSub::AwaitingApproval { .. }),
                CardState::Implementing(_),
            ) => self.plan_approved_at = Some(now),
            (_, CardState::StartingBlock) => self.plan_approved_at = None,
            _ => {}
        }
    }

    /// When the card entered the state its status badge names: the wrapper
    /// (question run, fault, update) when in one, else the underlying state.
    pub fn status_since(&self) -> i64 {
        self.wrapped_since.unwrap_or(self.state_since)
    }

    /// Set (or clear) the user's blocked marker and its message. A blank message
    /// is the same as none, and unmarking always drops it.
    pub fn set_blocked(&mut self, blocked: bool, note: Option<String>) {
        self.blocked = blocked;
        self.blocked_note = normalize_blocked_note(blocked, note);
    }

    pub fn column(&self) -> Column {
        self.state.column()
    }

    /// Whether this card should light the dock badge. Delegates to
    /// [`CardState::needs_attention`], with three corrections the state alone
    /// can't make: two turn on what the PR poll found, the third on a marker the
    /// user set by hand.
    ///
    /// A PR parked in `PrReview(Idle)` only counts once a review has actually
    /// landed — either the assigned reviewer left comments
    /// ([`Self::reviewer_comment_count`]), a submitted review carries an
    /// actionable verdict ([`ReviewSummary::is_actionable`]), or an unread
    /// review *body* awaits ([`Self::pending_review_bodies`] — any author, same
    /// stance as the verdicts: a body-only review is feedback that would
    /// otherwise be invisible). The verdict path is what catches an approval or
    /// change request that came in with no inline comments, which the count
    /// alone would miss. The background poll keeps all of these fresh, so a
    /// freshly opened PR awaiting review still doesn't nag on its own.
    ///
    /// And a card at the merge gate stops counting while its build is in flight —
    /// see [`Self::merge_gate_waits_on_ci`].
    ///
    /// A card the user marked [`blocked`](Self::blocked) never counts, whatever
    /// its state: the marker means "waiting on something outside Usine", so
    /// nagging about it would be nagging for an action nobody can take here.
    pub fn needs_attention(&self) -> bool {
        if self.blocked || self.merge_gate_waits_on_ci() {
            return false;
        }
        self.state.needs_attention()
            || (matches!(self.state, CardState::PrReview(PrReviewSub::Idle))
                && (self.reviewer_comment_count > 0
                    || self.reviews.iter().any(ReviewSummary::is_actionable)
                    || !self.pending_review_bodies().is_empty()))
    }

    /// True when `ReadyToMerge` is waiting on CI rather than on the user: the
    /// build is still running and no review thread is outstanding.
    ///
    /// The merge gate offers nothing but "refresh" and the explicit "merge
    /// anyway" override in that window — the executor refuses a plain merge while
    /// checks are pending — so badging it nags for an action the user can't
    /// usefully take. Same reasoning that keeps `PrReview(Idle)` out of
    /// [`CardState::needs_attention`]. The poll refreshes checks on
    /// `ReadyToMerge` cards, so the badge returns on its own once the build goes
    /// green or red.
    ///
    /// Deliberately narrow on both sides. Only `Pending` suppresses:
    /// [`CheckStatus::None`] — no checks configured, or nothing polled yet —
    /// badges as before, and since a failed `pr_checks` leaves the last-known
    /// status on the card, a broken `gh` can't silence a mergeable card. An
    /// unanswered review thread keeps the badge lit regardless, because that one
    /// *is* actionable while CI runs (the gate's "reevaluate comments" offer) and
    /// it's exactly the late comment the poll covers `ReadyToMerge` cards to
    /// catch. And a known merge conflict keeps it lit too: resolving is
    /// user-actionable while CI runs (the board's "Resolve conflicts" offer),
    /// and no green build will make a conflicting PR mergeable.
    fn merge_gate_waits_on_ci(&self) -> bool {
        matches!(self.state, CardState::ReadyToMerge)
            && self.checks == CheckStatus::Pending
            && self.unanswered_count == 0
            && !self.mergeable.is_conflicting()
    }

    /// What a freshly-read rollup means for this card. A *reported* status is
    /// always the truth. An **empty** rollup only means "this PR has no checks"
    /// once the registration grace has passed — inside it, a PR we know is on a
    /// CI project has simply not had its runs registered yet, so keep saying the
    /// build is in flight rather than flipping the card green and badging it.
    pub fn settle_checks(&self, read: CheckStatus, now: i64) -> CheckStatus {
        if read != CheckStatus::None {
            return read;
        }
        match self.ci_awaited_since {
            Some(t) if now.saturating_sub(t) < CI_REGISTER_GRACE.as_millis() as i64 => {
                CheckStatus::Pending
            }
            _ => CheckStatus::None,
        }
    }

    /// What a freshly-read mergeability means for this card. Mirrors
    /// [`Self::settle_checks`]: a definite `Clean` (and an honest `Unknown`) is
    /// always taken as-is, but a `Conflicting` read inside the recompute grace
    /// that follows one of our own pushes is the forge's pre-push answer — the
    /// merge commit that push carried is exactly what cured the conflict — so it
    /// reads as "not recomputed yet" instead of resurrecting the conflict the
    /// card just shed.
    pub fn settle_mergeable(&self, read: Mergeable, now: i64) -> Mergeable {
        if read != Mergeable::Conflicting {
            return read;
        }
        match self.mergeable_stale_since {
            Some(t) if now.saturating_sub(t) < MERGEABILITY_RECOMPUTE_GRACE.as_millis() as i64 => {
                Mergeable::Unknown
            }
            _ => read,
        }
    }

    /// The urgent slice of [`Self::needs_attention`]. Delegates to
    /// [`CardState::needs_urgent_attention`]: a landed review on a parked PR is
    /// "waiting", never urgent. A [`blocked`](Self::blocked) card is never
    /// urgent either, keeping urgent a subset of attention here rather than
    /// relying on every caller to check both.
    pub fn needs_urgent_attention(&self) -> bool {
        !self.blocked && self.state.needs_urgent_attention()
    }

    /// Whether an approval has landed with nothing left to triage, so the card
    /// can go straight to the merge gate.
    ///
    /// The comment-triage chain (`FetchComments` → … → `AgentFixesDone`) is the
    /// other route into `ReadyToMerge` (besides [`Self::no_reviewer_clears_merge`]),
    /// and it needs a comment to chew on: an approval submitted with no inline
    /// comments leaves the card parked in `PrReview(Idle)` badging for attention
    /// that the panel offers no action for. This is the predicate that unsticks
    /// it — see
    /// [`Transition::ReviewApproved`](crate::domain::state_machine::Transition).
    ///
    /// Deliberately conservative on both sides. Any comment at all (from the
    /// assigned reviewer or another one) means triage still has work to do, so
    /// the user reads it before merging rather than having the card slide past.
    /// An unread review *body* blocks for the same reason — feedback that lives
    /// in a review's summary text must be read (triaged, or marked read) before
    /// the card slides to the merge gate; in the common bot-then-approve flow
    /// this self-heals, since `latestReviews` keeps one review per author and
    /// the later approval replaces the body-carrying COMMENTED. And a change
    /// request anywhere blocks: `latestReviews` reports one verdict per
    /// reviewer, so an approval from one reviewer must not clear a second
    /// reviewer's outstanding objection.
    pub fn approval_clears_merge(&self) -> bool {
        matches!(self.state, CardState::PrReview(PrReviewSub::Idle))
            && self.comment_count == 0
            && self.pending_review_bodies().is_empty()
            && self.reviews.iter().any(ReviewSummary::is_approved)
            && !self.reviews.iter().any(ReviewSummary::requests_changes)
    }

    /// The submitted reviews whose body still awaits the user: body feedback
    /// (see [`ReviewSummary::has_body_feedback`]) not yet recorded in
    /// [`Self::triaged_review_bodies`]. What the badge, the triage offer, and
    /// the merge-clear predicates all read, so one definition of "pending".
    pub fn pending_review_bodies(&self) -> Vec<&ReviewSummary> {
        self.reviews
            .iter()
            .filter(|r| {
                r.has_body_feedback() && !self.triaged_review_bodies.contains(&r.body_key())
            })
            .collect()
    }

    /// Whether a triage pass has anything to chew on: an inline comment from
    /// any reviewer, or an unread review body. Gates the panel's and board's
    /// "Evaluate the review" offer.
    pub fn has_triageable_feedback(&self) -> bool {
        self.comment_count > 0 || !self.pending_review_bodies().is_empty()
    }

    /// Short human label for the card's status, for the board badge and the
    /// panel header. [`CardState::status_label`] is the base; this overrides the
    /// gate states whose name alone lies about what the card is waiting on — a
    /// `ReadyToMerge` card with conflicts, a red build or untriaged comments is
    /// not "ready to merge", and the button beside the badge already says so.
    /// First match wins, most blocking first.
    pub fn status_label(&self) -> &'static str {
        match self.state {
            CardState::ReadyToMerge => {
                // Same order the board's merge-gate buttons gate on, so the
                // badge names what the one offered button is about: a draft PR
                // is unmergeable whatever its build says, and "Mark ready" is
                // the only thing on offer — reading "waiting on CI" beside it
                // pointed at a wait that isn't the blocker.
                if self.pr.as_ref().is_some_and(|p| p.state == PrState::Draft) {
                    "draft PR"
                } else if self.mergeable.is_conflicting() {
                    "conflicts"
                } else if self.unanswered_count > 0 || !self.pending_review_bodies().is_empty() {
                    "comments to triage"
                } else if self.checks == CheckStatus::Failing {
                    "CI failing"
                } else if self.checks == CheckStatus::Pending {
                    "waiting on CI"
                } else {
                    self.state.status_label()
                }
            }
            CardState::PrReview(PrReviewSub::Idle) if self.has_triageable_feedback() => {
                "comments to read"
            }
            _ => self.state.status_label(),
        }
    }

    /// The reviewers whose latest review approves this card's PR.
    /// `latestReviews` keeps one verdict per reviewer, so this is the set of
    /// standing approvals — what the board badge and the merge panel restate,
    /// so the approval that carried the card to the merge gate stays visible
    /// there. Empty when none has landed (including the no-reviewer route to
    /// `ReadyToMerge`).
    pub fn approved_by(&self) -> Vec<&str> {
        self.reviews
            .iter()
            .filter(|r| r.is_approved())
            .map(|r| r.author.as_str())
            .collect()
    }

    /// Whether a PR with no reviewer to wait on can go straight to the merge
    /// gate. A project without a configured reviewer opens PRs nobody is asked
    /// to review: no approval will ever land, so [`Self::approval_clears_merge`]
    /// never fires and the card would strand at the PR gate forever.
    ///
    /// `reviewer` is the *effective* reviewer — see
    /// [`PrInfo::effective_reviewer`], which every caller goes through. Same
    /// conservatism as the approval route: any comment from anyone
    /// means the user triages it before merging, an unread review body
    /// likewise, and an unsolicited CHANGES_REQUESTED review blocks even
    /// though nobody was asked for it.
    pub fn no_reviewer_clears_merge(&self, reviewer: Option<&str>) -> bool {
        matches!(self.state, CardState::PrReview(PrReviewSub::Idle))
            && reviewer.is_none()
            && self.comment_count == 0
            && self.pending_review_bodies().is_empty()
            && !self.reviews.iter().any(ReviewSummary::requests_changes)
    }
}

/// The stored form of a blocked marker's message, shared by cards and
/// sessions: trimmed, blank is the same as none, and unmarking drops it.
pub(crate) fn normalize_blocked_note(blocked: bool, note: Option<String>) -> Option<String> {
    blocked
        .then(|| {
            note.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_record_without_an_origin_loads_as_board() {
        let card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        let mut v = serde_json::to_value(&card).unwrap();
        assert_eq!(v["origin"], "board");
        v.as_object_mut().unwrap().remove("origin");
        let back: Card = serde_json::from_value(v).unwrap();
        assert_eq!(back.origin, CardOrigin::Board);

        let mut mcp = card.clone();
        mcp.origin = CardOrigin::Mcp;
        let v = serde_json::to_value(&mcp).unwrap();
        assert_eq!(v["origin"], "mcp");
        assert_eq!(
            serde_json::from_value::<Card>(v).unwrap().origin,
            CardOrigin::Mcp
        );
    }

    fn plan_card() -> Card {
        let mut c = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        c.state = CardState::Designing(DesignSub::AwaitingApproval { plan: "p".into() });
        c.state_since = 100;
        c.run_started_at = Some(50);
        c
    }

    /// Step `card` to `state` the way the store does, at time `now`.
    fn step(card: &Card, state: CardState, now: i64) -> Card {
        let mut next = card.clone();
        next.state = state;
        next.stamp_transition(Some(card), now);
        next
    }

    #[test]
    fn state_since_moves_only_when_the_state_does() {
        let card = plan_card();
        // An in-place edit (same state) leaves it alone…
        let same = step(&card, card.state.clone(), 200);
        assert_eq!(same.state_since, 100);
        // …as does a payload edit in the same phase (the picker's checkboxes).
        let mut picking = card.clone();
        picking.state = CardState::AwaitingReview(ReviewSub::SelectingFixes { verdicts: vec![] });
        picking.state_since = 300;
        let toggled = step(
            &picking,
            CardState::AwaitingReview(ReviewSub::SelectingFixes {
                verdicts: vec![FixVerdict {
                    comment: ReviewComment {
                        id: 1,
                        author: "a".into(),
                        path: String::new(),
                        line: None,
                        body: String::new(),
                        review_body_of: None,
                        created_at: 0,
                    },
                    worth_fixing: true,
                    severity: String::new(),
                    rationale: String::new(),
                    selected: false,
                    reply: String::new(),
                    instruction: String::new(),
                }],
            }),
            400,
        );
        assert_eq!(toggled.state_since, 300);
        // A real transition stamps it.
        let back = step(&card, CardState::Designing(DesignSub::Running), 500);
        assert_eq!(back.state_since, 500);
    }

    #[test]
    fn run_started_at_is_set_only_when_a_run_starts() {
        let card = plan_card();
        let running = step(&card, CardState::Designing(DesignSub::Running), 200);
        assert_eq!(running.run_started_at, Some(200));
        // Running → parked keeps the start.
        let parked = step(
            &running,
            CardState::Designing(DesignSub::AwaitingApproval { plan: "q".into() }),
            300,
        );
        assert_eq!(parked.run_started_at, Some(200));
        assert_eq!(parked.state_since, 300);
    }

    #[test]
    fn answering_a_mid_run_question_restarts_the_run() {
        let mut card = plan_card();
        card.state = CardState::Designing(DesignSub::Intervention(Intervention {
            request_id: "r".into(),
            question: "which?".into(),
            options: vec![],
        }));
        let resumed = step(&card, CardState::Designing(DesignSub::Running), 700);
        assert_eq!(resumed.run_started_at, Some(700));
    }

    #[test]
    fn a_chat_question_keeps_the_plan_times() {
        let card = plan_card();
        let asking = step(
            &card,
            CardState::Answering {
                previous: Box::new(card.state.clone()),
                question: "why?".into(),
            },
            200,
        );
        assert_eq!(asking.state_since, 100, "the plan is still the plan");
        assert_eq!(asking.wrapped_since, Some(200));
        assert_eq!(asking.status_since(), 200);
        assert_eq!(
            asking.run_started_at,
            Some(50),
            "a question run drafts nothing"
        );
        let answered = step(&asking, card.state.clone(), 300);
        assert_eq!(answered.state_since, 100);
        assert_eq!(answered.wrapped_since, None);
        assert_eq!(answered.run_started_at, Some(50));
    }

    #[test]
    fn approving_a_plan_stamps_it_and_back_to_start_clears_it() {
        let card = plan_card();
        let implementing = step(&card, CardState::Implementing(RunSub::Running), 200);
        assert_eq!(implementing.plan_approved_at, Some(200));
        let reset = step(&implementing, CardState::StartingBlock, 300);
        assert_eq!(reset.plan_approved_at, None);
    }

    #[test]
    fn a_first_write_keeps_a_card_s_own_state_since() {
        let mut card = plan_card();
        card.stamp_transition(None, 999);
        assert_eq!(card.state_since, 100);
        card.state_since = 0;
        card.stamp_transition(None, 999);
        assert_eq!(card.state_since, 999);
    }

    #[test]
    fn a_card_without_the_time_fields_loads() {
        let card = plan_card();
        let mut v = serde_json::to_value(&card).unwrap();
        for k in [
            "state_since",
            "wrapped_since",
            "run_started_at",
            "plan_approved_at",
            "pr_polled_at",
        ] {
            v.as_object_mut().unwrap().remove(k);
        }
        let back: Card = serde_json::from_value(v).unwrap();
        assert_eq!(back.state_since, 0);
        assert_eq!(back.run_started_at, None);
        assert_eq!(back.pr_polled_at, 0);
    }

    #[test]
    fn forge_timestamps_parse_to_millis() {
        assert_eq!(iso8601_millis("2026-08-21T13:58:00Z"), 1_787_320_680_000);
        assert_eq!(
            iso8601_millis("2026-08-21T13:58:00.1234567Z"),
            1_787_320_680_000
        );
        assert_eq!(iso8601_millis(""), 0);
        assert_eq!(iso8601_millis("garbage"), 0);
    }

    #[test]
    fn a_review_task_without_ready_at_loads_and_falls_back_to_created_at() {
        let task = ReviewTask::new(Uuid::new_v4(), 7, "t", "a", "u", "h", "main");
        let mut v = serde_json::to_value(&task).unwrap();
        v.as_object_mut().unwrap().remove("ready_at");
        let back: ReviewTask = serde_json::from_value(v).unwrap();
        assert_eq!(back.ready_at, None);
        assert_eq!(back.ready_since(), back.created_at);

        let mut ready = back.clone();
        ready.ready_at = Some(1_000);
        let v = serde_json::to_value(&ready).unwrap();
        let back: ReviewTask = serde_json::from_value(v).unwrap();
        assert_eq!(back.ready_since(), 1_000);
    }

    #[test]
    fn fable_5_1_takes_the_full_range_up_to_max_but_not_ultra() {
        let efforts = supported_efforts(Provider::Claude, "claude-fable-5-1");
        assert_eq!(efforts.last(), Some(&Effort::Max));
        assert!(!efforts.contains(&Effort::Ultra));
        // A spec carried over from a Codex model must land on max, not blank.
        assert_eq!(Effort::Ultra.clamp_to(efforts), Effort::Max);
    }

    #[test]
    fn opus_5_x_takes_the_full_range_by_alias_or_pinned_id() {
        for model in ["opus", "claude-opus-5-5", "claude-opus-5-6"] {
            let efforts = supported_efforts(Provider::Claude, model);
            assert_eq!(efforts.last(), Some(&Effort::Max), "{model}");
            assert!(!efforts.contains(&Effort::Ultra), "{model}");
            // Switching a card over from a Codex model that reaches `ultra` must
            // land on max, not blank out the effort dropdown.
            assert_eq!(Effort::Ultra.clamp_to(efforts), Effort::Max, "{model}");
        }
    }

    #[test]
    fn haiku_has_no_effort_tiers_by_alias_or_pinned_id() {
        assert_eq!(
            supported_efforts(Provider::Claude, "haiku"),
            &[Effort::Medium]
        );
        assert_eq!(
            supported_efforts(Provider::Claude, "claude-haiku-4-5"),
            &[Effort::Medium]
        );
    }

    #[test]
    fn cost_rounds_serializes_deterministically_and_reads_both_forms() {
        // Provider dollar amounts round to the nearest cent.
        assert_eq!(Cost::from_usd(10.125_862_999_999_999).cents(), 1013);
        assert_eq!(Cost::from_usd(0.004).cents(), 0);
        assert_eq!(Cost::from_usd(-1.0), Cost::ZERO);

        // On disk it's a cent-valued dollars float...
        let c = Cost::from_cents(1013);
        let json = serde_json::to_string(&c).unwrap();
        assert_eq!(json, "10.13");
        // ...which round-trips byte-for-byte — the fixed-point property native_db's
        // update/remove depend on, and which a drifted f64 like 10.125862999999999
        // (re-serializes to 10.125863) did NOT have.
        assert_eq!(serde_json::from_str::<Cost>(&json).unwrap(), c);
        let reparsed =
            serde_json::to_string(&serde_json::from_str::<Cost>(&json).unwrap()).unwrap();
        assert_eq!(reparsed, json);

        // A messy legacy float loads (rounded) and then serializes to that same
        // canonical, stable form.
        let from_legacy = serde_json::from_str::<Cost>("10.125862999999999").unwrap();
        assert_eq!(from_legacy, c);
        assert_eq!(serde_json::to_string(&from_legacy).unwrap(), "10.13");
        assert_eq!(serde_json::from_str::<Cost>("0.0").unwrap(), Cost::ZERO);
        // A bare integer is accepted as cents (defensive).
        assert_eq!(serde_json::from_str::<Cost>("1013").unwrap(), c);

        // Accumulation is exact integer addition, not f64 drift.
        let mut total = Cost::ZERO;
        for _ in 0..3 {
            total += Cost::from_usd(0.10);
        }
        assert_eq!(total.cents(), 30);
        assert_eq!(total.to_string(), "$0.30");
    }

    fn intervention() -> Intervention {
        Intervention {
            request_id: "r1".into(),
            question: "?".into(),
            options: vec![],
        }
    }

    #[test]
    fn needs_attention_covers_user_action_states() {
        // States where the user must act → badge.
        for s in [
            CardState::Designing(DesignSub::Intervention(intervention())),
            CardState::Implementing(RunSub::Intervention(intervention())),
            CardState::Designing(DesignSub::AwaitingApproval { plan: "p".into() }),
            CardState::PrReview(PrReviewSub::SelectingFixes { verdicts: vec![] }),
            CardState::Investigating(RunSub::Intervention(intervention())),
            CardState::Concluded {
                conclusion: "the cache is bounded".into(),
            },
            CardState::AwaitingReview(ReviewSub::ReadyForReview),
            CardState::AwaitingReview(ReviewSub::SelectingFixes { verdicts: vec![] }),
            CardState::AwaitingReview(ReviewSub::ReadyForPr),
            CardState::ReadyToMerge,
            CardState::Failed {
                previous: Box::new(CardState::Implementing(RunSub::Running)),
                message: "boom".into(),
            },
        ] {
            assert!(s.needs_attention(), "{s:?} should need attention");
        }
    }

    #[test]
    fn needs_attention_excludes_running_unstarted_and_done() {
        // Running, freshly-created, and terminal states → no badge.
        for s in [
            CardState::StartingBlock,
            CardState::Designing(DesignSub::Running),
            CardState::Investigating(RunSub::Running),
            CardState::Implementing(RunSub::Running),
            CardState::AwaitingReview(ReviewSub::Reviewing),
            CardState::AwaitingReview(ReviewSub::ApplyingFixes),
            CardState::PrReview(PrReviewSub::FetchingComments),
            CardState::PrReview(PrReviewSub::ApplyingFixes),
            // Idle by itself is not attention-worthy — only once the assigned
            // reviewer has left comments (see `card_idle_pr_badges_only_with_reviewer_comments`).
            CardState::PrReview(PrReviewSub::Idle),
            CardState::Done,
        ] {
            assert!(!s.needs_attention(), "{s:?} should not need attention");
        }
    }

    #[test]
    fn urgent_attention_is_the_broken_subset_of_attention() {
        // Faulted, exhausted validation, and agent questions → red tier.
        let urgent = [
            CardState::Designing(DesignSub::Intervention(intervention())),
            CardState::Investigating(RunSub::Intervention(intervention())),
            CardState::Implementing(RunSub::Intervention(intervention())),
            CardState::AwaitingReview(ReviewSub::ValidationFailed {
                attempt: 3,
                output: "boom".into(),
            }),
            CardState::Failed {
                previous: Box::new(CardState::Implementing(RunSub::Running)),
                message: "boom".into(),
            },
        ];
        for s in urgent {
            assert!(s.needs_urgent_attention(), "{s:?} should be urgent");
            // Urgent ⊆ attention.
            assert!(s.needs_attention(), "{s:?} urgent implies attention");
        }

        // Routine hand-offs badge but stay in the accent "waiting" tier.
        for s in [
            CardState::Designing(DesignSub::AwaitingApproval { plan: "p".into() }),
            CardState::PrReview(PrReviewSub::SelectingFixes { verdicts: vec![] }),
            CardState::AwaitingReview(ReviewSub::SelectingFixes { verdicts: vec![] }),
            CardState::AwaitingReview(ReviewSub::ReadyForReview),
            CardState::AwaitingReview(ReviewSub::ReadyForPr),
            CardState::ReadyToMerge,
        ] {
            assert!(s.needs_attention(), "{s:?} should need attention");
            assert!(!s.needs_urgent_attention(), "{s:?} should not be urgent");
        }
    }

    #[test]
    fn validation_states_membership_and_serde() {
        let validating = CardState::AwaitingReview(ReviewSub::Validating { attempt: 1 });
        let fixing = CardState::AwaitingReview(ReviewSub::FixingValidation {
            attempt: 1,
            output: "boom".into(),
        });
        let parked = CardState::AwaitingReview(ReviewSub::ValidationFailed {
            attempt: 3,
            output: "boom".into(),
        });

        // The check and the fix run behave as running states; the exhausted
        // failure is a park that badges but is not a fix-picker intervention.
        assert!(validating.is_running() && fixing.is_running());
        assert!(!parked.is_running());
        assert!(parked.needs_attention() && !parked.needs_intervention());
        assert!(!validating.needs_attention() && !fixing.needs_attention());

        // All three live in the self-review column, like the rest of the gate.
        for s in [&validating, &fixing, &parked] {
            assert_eq!(s.column(), Column::SelfReview);
        }

        // The new variants round-trip through the store's JSON codec shape.
        for s in [validating, fixing, parked] {
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(serde_json::from_str::<CardState>(&json).unwrap(), s);
        }
    }

    #[test]
    fn investigation_states_membership_columns_and_serde() {
        let running = CardState::Investigating(RunSub::Running);
        let parked = CardState::Investigating(RunSub::Intervention(intervention()));
        let concluded = CardState::Concluded {
            conclusion: "the auth flow re-validates on every request".into(),
        };

        // The run behaves like any other agent run; the conclusion is a park
        // that badges (it *is* the notification) without being an intervention.
        assert!(running.is_running() && !running.needs_attention());
        assert!(parked.needs_intervention());
        assert_eq!(parked.intervention().unwrap().request_id, "r1");
        assert!(concluded.needs_attention() && !concluded.needs_intervention());
        assert!(!concluded.is_running());

        // Investigating renders with Designing; the conclusion parks in the
        // Review column with the other work awaiting the user's read.
        assert_eq!(running.column(), Column::Designing);
        assert_eq!(parked.column(), Column::Designing);
        assert_eq!(concluded.column(), Column::SelfReview);

        // The new variants round-trip through the store's JSON codec shape.
        for s in [running, parked, concluded] {
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(serde_json::from_str::<CardState>(&json).unwrap(), s);
        }
    }

    #[test]
    fn answering_state_membership_columns_and_serde() {
        // A question run wraps the state it was asked from; membership and
        // column delegate to it, like `Failed`.
        let entries = [
            (
                CardState::Designing(DesignSub::AwaitingApproval { plan: "p".into() }),
                Column::Designing,
            ),
            (
                CardState::AwaitingReview(ReviewSub::ReadyForReview),
                Column::SelfReview,
            ),
            (
                CardState::AwaitingReview(ReviewSub::ValidationFailed {
                    attempt: 3,
                    output: "boom".into(),
                }),
                Column::SelfReview,
            ),
            (CardState::PrReview(PrReviewSub::Idle), Column::PrReview),
            (CardState::ReadyToMerge, Column::ReadyToMerge),
        ];
        for (previous, column) in entries {
            let s = CardState::Answering {
                previous: Box::new(previous.clone()),
                question: "why this approach?".into(),
            };
            // It's a running state — no attention tier badges while it runs —
            // and `effective` looks through it so diff/preview stay reachable.
            assert!(s.is_running(), "{s:?} should be running");
            assert!(!s.needs_attention(), "{s:?} should not need attention");
            assert!(!s.needs_intervention() && !s.needs_urgent_attention());
            assert!(s.intervention().is_none());
            assert_eq!(s.column(), column);
            assert_eq!(*s.effective(), previous);
            assert_eq!(s.status_label(), "agent replying…");

            // Round-trips through the store's JSON codec shape.
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(serde_json::from_str::<CardState>(&json).unwrap(), s);
        }
    }

    #[test]
    fn updating_state_membership_columns_and_serde() {
        // An update wraps the parked state it was started from, like
        // `Answering`; column/effective delegate, the sub drives the rest.
        let entries = [
            (
                CardState::AwaitingReview(ReviewSub::ReadyForPr),
                Column::SelfReview,
            ),
            (CardState::PrReview(PrReviewSub::Idle), Column::PrReview),
            (CardState::ReadyToMerge, Column::ReadyToMerge),
        ];
        for (previous, column) in entries {
            let running = CardState::Updating {
                previous: Box::new(previous.clone()),
                sub: RunSub::Running,
            };
            assert!(running.is_running());
            assert!(!running.needs_attention());
            assert!(running.intervention().is_none());
            assert_eq!(running.column(), column);
            assert_eq!(*running.effective(), previous);
            assert_eq!(running.status_label(), "updating from base…");

            let parked = CardState::Updating {
                previous: Box::new(previous.clone()),
                sub: RunSub::Intervention(intervention()),
            };
            assert!(!parked.is_running());
            assert!(parked.needs_intervention() && parked.needs_urgent_attention());
            assert_eq!(parked.intervention(), Some(&intervention()));
            assert_eq!(parked.column(), column);
            assert_eq!(*parked.effective(), previous);
            assert_eq!(parked.status_label(), "needs answer");

            for s in [running, parked] {
                let json = serde_json::to_string(&s).unwrap();
                assert_eq!(serde_json::from_str::<CardState>(&json).unwrap(), s);
            }
        }
    }

    #[test]
    fn blocked_card_never_badges() {
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        card.state = CardState::Designing(DesignSub::AwaitingApproval { plan: "p".into() });
        assert!(card.needs_attention());
        assert!(!card.needs_urgent_attention());

        // The marker silences a waiting card…
        card.blocked = true;
        assert!(!card.needs_attention());

        // …and an urgent one, keeping urgent a subset of attention.
        card.state = CardState::Failed {
            previous: Box::new(CardState::Implementing(RunSub::Running)),
            message: "boom".into(),
        };
        assert!(!card.needs_attention());
        assert!(!card.needs_urgent_attention());

        // Purely cosmetic and reversible: unmarking restores both.
        card.blocked = false;
        assert!(card.needs_attention());
        assert!(card.needs_urgent_attention());
    }

    #[test]
    fn card_without_investigation_rounds_still_loads() {
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        card.investigation_rounds.push(InvestigationRound {
            conclusion: "c".into(),
            follow_up: "f".into(),
            at: 1,
        });
        let mut json = serde_json::to_value(&card).unwrap();
        let back: Card = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back.investigation_rounds, card.investigation_rounds);

        json.as_object_mut().unwrap().remove("investigation_rounds");
        let legacy: Card = serde_json::from_value(json).unwrap();
        assert!(legacy.investigation_rounds.is_empty());
    }

    #[test]
    fn local_merge_conflict_round_trips_and_defaults_off() {
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        card.local_merge_conflict = true;
        let mut json = serde_json::to_value(&card).unwrap();
        let back: Card = serde_json::from_value(json.clone()).unwrap();
        assert!(back.local_merge_conflict);

        json.as_object_mut().unwrap().remove("local_merge_conflict");
        let legacy: Card = serde_json::from_value(json).unwrap();
        assert!(!legacy.local_merge_conflict);
    }

    #[test]
    fn set_blocked_normalizes_and_clears_the_note() {
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        card.state = CardState::Designing(DesignSub::AwaitingApproval { plan: "p".into() });

        // A real message is kept, trimmed.
        card.set_blocked(true, Some("  waiting on design  ".into()));
        assert!(card.blocked);
        assert_eq!(card.blocked_note.as_deref(), Some("waiting on design"));
        assert!(!card.needs_attention());

        // Re-marking an already-blocked card replaces the message in place —
        // that's the "edit blocked message" path from the card menu.
        card.set_blocked(true, Some("waiting on review".into()));
        assert!(card.blocked);
        assert_eq!(card.blocked_note.as_deref(), Some("waiting on review"));

        // Blank is the same as none.
        card.set_blocked(true, Some("   ".into()));
        assert!(card.blocked);
        assert_eq!(card.blocked_note, None);

        card.set_blocked(true, None);
        assert_eq!(card.blocked_note, None);

        // Unmarking drops the message, whatever was passed.
        card.set_blocked(true, Some("stale".into()));
        card.set_blocked(false, Some("ignored".into()));
        assert!(!card.blocked);
        assert_eq!(card.blocked_note, None);
        assert!(card.needs_attention());
    }

    #[test]
    fn card_idle_pr_badges_on_reviewer_comments_or_a_verdict() {
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        card.state = CardState::PrReview(PrReviewSub::Idle);

        // PR open, nothing back from the reviewer yet → no badge.
        assert_eq!(card.reviewer_comment_count, 0);
        assert!(card.reviews.is_empty());
        assert!(!card.needs_attention());

        // A review that landed with no inline comments — the count alone stays 0,
        // but a bare `COMMENTED`/`DISMISSED` verdict still isn't actionable.
        card.reviews = vec![
            ReviewSummary::new("bot", "COMMENTED"),
            ReviewSummary::new("old", "DISMISSED"),
        ];
        assert!(!card.needs_attention());

        // An approval with no inline comments → badge (this is the case the
        // comment count misses entirely).
        card.reviews.push(ReviewSummary::new("octocat", "APPROVED"));
        assert!(card.needs_attention());

        // And the comment path still stands on its own.
        card.reviews.clear();
        card.reviewer_comment_count = 2;
        assert!(card.needs_attention());
    }

    #[test]
    fn review_bodies_count_as_feedback_until_handled() {
        let body_review = |author: &str, state: &str| ReviewSummary {
            author: author.into(),
            state: state.into(),
            body: "## Report\n\npass · high confidence".into(),
            submitted_at: "2026-08-21T13:58:00Z".into(),
        };

        // An APPROVED body ("LGTM 🚀") is display-only, never feedback.
        assert!(!body_review("octocat", "APPROVED").has_body_feedback());
        // A blank or whitespace body carries nothing, whatever the state.
        assert!(!ReviewSummary::new("bot", "COMMENTED").has_body_feedback());
        // COMMENTED and CHANGES_REQUESTED bodies are the real thing.
        assert!(body_review("bot", "COMMENTED").has_body_feedback());
        assert!(body_review("bot", "CHANGES_REQUESTED").has_body_feedback());

        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        card.state = CardState::PrReview(PrReviewSub::Idle);
        card.reviews = vec![body_review("bot", "COMMENTED")];

        // Pending body: badge lit, triage offered, merge-clear blocked even
        // alongside an approval from another reviewer.
        assert_eq!(card.pending_review_bodies().len(), 1);
        assert!(card.needs_attention());
        assert!(card.has_triageable_feedback());
        card.reviews.push(ReviewSummary::new("octocat", "APPROVED"));
        assert!(!card.approval_clears_merge());
        assert!(!card.no_reviewer_clears_merge(None));

        // Handled (triaged or marked read) by key: everything clears.
        card.triaged_review_bodies = vec![card.reviews[0].body_key()];
        assert!(card.pending_review_bodies().is_empty());
        assert!(!card.has_triageable_feedback());
        assert!(card.approval_clears_merge());

        // A newer body from the same author (new timestamp) nags afresh.
        card.reviews[0].submitted_at = "2026-08-22T09:00:00Z".into();
        assert_eq!(card.pending_review_bodies().len(), 1);
        assert!(!card.approval_clears_merge());
    }

    #[test]
    fn body_key_without_a_timestamp_falls_back_to_the_body_text() {
        // A forge that omits submittedAt must not collapse every review from
        // an author onto one `author@` key — marking one body read would then
        // swallow all future ones.
        let mut r = ReviewSummary::new("Bot", "COMMENTED");
        r.body = "first report".into();
        let first = r.body_key();
        assert!(first.starts_with("bot@body:"), "got: {first}");

        r.body = "second report".into();
        assert_ne!(r.body_key(), first, "a different body gets a new key");
        // Stable for the same body — persisted keys must keep matching.
        r.body = "first report".into();
        assert_eq!(r.body_key(), first);

        // With a timestamp, the key is the timestamp form as before.
        r.submitted_at = "2026-08-21T13:58:00Z".into();
        assert_eq!(r.body_key(), "bot@2026-08-21T13:58:00Z");
    }

    #[test]
    fn card_status_label_reflects_gate_blockers() {
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        card.state = CardState::ReadyToMerge;
        // Nothing in the way: the state's own label stands.
        assert_eq!(card.status_label(), "ready to merge");

        card.checks = CheckStatus::Pending;
        assert_eq!(card.status_label(), "waiting on CI");
        card.checks = CheckStatus::Failing;
        assert_eq!(card.status_label(), "CI failing");

        // Untriaged comments outrank a red build — that's what the button offers.
        card.unanswered_count = 1;
        assert_eq!(card.status_label(), "comments to triage");
        card.unanswered_count = 0;

        // An unread review body counts as untriaged too.
        let mut r = ReviewSummary::new("Bot", "COMMENTED");
        r.body = "a note".into();
        card.reviews = vec![r];
        assert_eq!(card.status_label(), "comments to triage");
        card.reviews.clear();

        // Conflicts outrank everything but the draft check below.
        card.mergeable = Mergeable::Conflicting;
        card.unanswered_count = 2;
        assert_eq!(card.status_label(), "conflicts");

        // A draft PR outranks the lot: "Mark ready" is the only button the
        // board offers, so the badge must not name a different blocker.
        card.pr = Some(PrInfo {
            number: 1,
            url: "u".into(),
            title: "t".into(),
            state: "draft".into(),
            reviewer: None,
            reviewer_recorded: false,
        });
        assert_eq!(card.status_label(), "draft PR");
        card.mergeable = Mergeable::Clean;
        card.unanswered_count = 0;
        card.checks = CheckStatus::Pending;
        assert_eq!(card.status_label(), "draft PR");

        // The PR gate says so when there is feedback waiting to be read.
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        card.state = CardState::PrReview(PrReviewSub::Idle);
        assert_eq!(card.status_label(), "PR open");
        card.comment_count = 3;
        assert_eq!(card.status_label(), "comments to read");
    }

    #[test]
    fn merge_gate_does_not_badge_while_checks_are_running() {
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        card.state = CardState::ReadyToMerge;

        // Nothing polled yet — the state alone badges, as it always has.
        assert_eq!(card.checks, CheckStatus::None);
        assert!(card.needs_attention());

        // Build in flight: waiting on CI, not on the user.
        card.checks = CheckStatus::Pending;
        assert!(!card.needs_attention());

        // Every settled outcome badges again — green means merge, red means fix.
        for status in [CheckStatus::Passing, CheckStatus::Failing] {
            card.checks = status;
            assert!(card.needs_attention(), "{status:?} should badge");
        }

        // A thread left unanswered is actionable while the build runs, so it
        // outranks the suppression.
        card.checks = CheckStatus::Pending;
        card.unanswered_count = 1;
        assert!(card.needs_attention());

        // Suppressed or not, the merge gate is never the urgent tier.
        card.unanswered_count = 0;
        assert!(!card.needs_urgent_attention());
    }

    #[test]
    fn an_empty_rollup_only_means_no_ci_once_the_grace_expires() {
        let now = now_millis();
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());

        // Nothing is awaited: an empty rollup is the honest "no checks here".
        assert_eq!(card.ci_awaited_since, None);
        assert_eq!(
            card.settle_checks(CheckStatus::None, now),
            CheckStatus::None
        );

        // A PR whose build was just marked in flight: GitHub hasn't registered
        // the run yet, so an empty rollup must not turn the card green.
        card.ci_awaited_since = Some(now);
        assert_eq!(
            card.settle_checks(CheckStatus::None, now),
            CheckStatus::Pending
        );
        // A *reported* status is always the truth, grace or not.
        for status in [
            CheckStatus::Pending,
            CheckStatus::Passing,
            CheckStatus::Failing,
        ] {
            assert_eq!(card.settle_checks(status, now), status);
        }

        // Past the grace with still nothing reported: this PR really has no
        // checks, so stop waiting on a build that will never appear.
        let late = now + CI_REGISTER_GRACE.as_millis() as i64 + 1;
        assert_eq!(
            card.settle_checks(CheckStatus::None, late),
            CheckStatus::None
        );
        assert_eq!(
            card.settle_checks(CheckStatus::Passing, late),
            CheckStatus::Passing
        );
    }

    #[test]
    fn a_conflict_read_right_after_our_push_waits_for_the_recompute() {
        let now = now_millis();
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());

        // Nothing of ours is in flight: every read is the forge's truth.
        assert_eq!(card.mergeable_stale_since, None);
        for read in [Mergeable::Unknown, Mergeable::Clean, Mergeable::Conflicting] {
            assert_eq!(card.settle_mergeable(read, now), read);
        }

        // A push of ours just landed: its merge commit is what cures a
        // conflict, so a `Conflicting` answer is the forge's pre-push one.
        card.mergeable_stale_since = Some(now);
        assert_eq!(
            card.settle_mergeable(Mergeable::Conflicting, now),
            Mergeable::Unknown
        );
        // Good news needs no grace, and an honest `Unknown` passes through.
        assert_eq!(
            card.settle_mergeable(Mergeable::Clean, now),
            Mergeable::Clean
        );
        assert_eq!(
            card.settle_mergeable(Mergeable::Unknown, now),
            Mergeable::Unknown
        );

        // Past the grace the forge has had every chance to recompute, so a
        // conflict now is a real one — the base moved again.
        let late = now + MERGEABILITY_RECOMPUTE_GRACE.as_millis() as i64 + 1;
        assert_eq!(
            card.settle_mergeable(Mergeable::Conflicting, late),
            Mergeable::Conflicting
        );
    }

    #[test]
    fn a_project_expects_ci_from_what_it_learned_before_the_workflow_probe() {
        // No workflows on a path that doesn't exist, and nothing learned yet.
        let mut project = Project::new(
            "p",
            PathBuf::from("/nonexistent/usine-expects-ci"),
            crate::domain::config::ProjectConfig::default(),
        );
        assert!(!project.expects_ci());

        // A learned answer wins over the probe in both directions.
        project.config.ci_checks = Some(true);
        assert!(project.expects_ci());
        project.config.ci_checks = Some(false);
        assert!(!project.expects_ci());
    }

    #[test]
    fn approval_clears_merge_only_when_there_is_nothing_left_to_triage() {
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        card.state = CardState::PrReview(PrReviewSub::Idle);

        // Open PR, no verdict yet → stay put and wait for the reviewer.
        assert!(!card.approval_clears_merge());

        // A non-verdict review doesn't clear anything either.
        card.reviews = vec![ReviewSummary::new("bot", "COMMENTED")];
        assert!(!card.approval_clears_merge());

        // Approval, no inline comments → the case with no triage chain to ride.
        card.reviews.push(ReviewSummary::new("octocat", "APPROVED"));
        assert!(card.approval_clears_merge());

        // Any comment at all means triage has work; the user reads it first.
        card.comment_count = 1;
        assert!(!card.approval_clears_merge());
        card.comment_count = 0;

        // A second reviewer still requesting changes blocks the approval —
        // `latestReviews` carries one verdict per reviewer.
        card.reviews
            .push(ReviewSummary::new("hubot", "CHANGES_REQUESTED"));
        assert!(!card.approval_clears_merge());
        card.reviews.pop();

        // Only from the idle PR gate: mid-triage the chain is already driving.
        for s in [
            CardState::PrReview(PrReviewSub::FetchingComments),
            CardState::PrReview(PrReviewSub::ApplyingFixes),
            CardState::ReadyToMerge,
            CardState::Done,
        ] {
            card.state = s.clone();
            assert!(
                !card.approval_clears_merge(),
                "{s:?} should not auto-advance"
            );
        }
    }

    #[test]
    fn no_reviewer_clears_merge_only_when_nobody_is_asked_and_nothing_landed() {
        let mut card = Card::new(Uuid::new_v4(), "t", "d", CardConfig::default());
        card.state = CardState::PrReview(PrReviewSub::Idle);

        // Nobody to wait on, nothing landed → straight to the merge gate.
        assert!(card.no_reviewer_clears_merge(None));

        // An effective reviewer means the PR gate waits for their verdict.
        assert!(!card.no_reviewer_clears_merge(Some("octocat")));

        // Any comment at all means triage has work; the user reads it first.
        card.comment_count = 1;
        assert!(!card.no_reviewer_clears_merge(None));
        card.comment_count = 0;

        // A non-blocking drive-by review doesn't hold the card back...
        card.reviews = vec![
            ReviewSummary::new("bot", "COMMENTED"),
            ReviewSummary::new("octocat", "APPROVED"),
        ];
        assert!(card.no_reviewer_clears_merge(None));

        // ...but an unsolicited change request does.
        card.reviews
            .push(ReviewSummary::new("hubot", "CHANGES_REQUESTED"));
        assert!(!card.no_reviewer_clears_merge(None));
        card.reviews.pop();

        // Only from the idle PR gate.
        for s in [
            CardState::PrReview(PrReviewSub::FetchingComments),
            CardState::PrReview(PrReviewSub::ApplyingFixes),
            CardState::ReadyToMerge,
            CardState::Done,
        ] {
            card.state = s.clone();
            assert!(
                !card.no_reviewer_clears_merge(None),
                "{s:?} should not auto-advance"
            );
        }
    }

    #[test]
    fn a_thread_is_unanswered_only_while_the_reviewer_has_the_last_word() {
        let thread = ReviewThread {
            id: "T_1".into(),
            resolved: false,
            comment_ids: vec![10],
            last_by_viewer: false,
        };
        assert!(thread.is_unanswered());

        // Resolved (a fix landed, or someone resolved it by hand) → answered.
        let resolved = ReviewThread {
            resolved: true,
            ..thread.clone()
        };
        assert!(!resolved.is_unanswered());

        // We (or the agent replying as us) spoke last → answered...
        let replied = ReviewThread {
            last_by_viewer: true,
            ..thread.clone()
        };
        assert!(!replied.is_unanswered());

        // ...until the reviewer follows up after our reply.
        let followed_up = ReviewThread {
            comment_ids: vec![10, 11, 12],
            last_by_viewer: false,
            ..thread.clone()
        };
        assert!(followed_up.is_unanswered());

        // A thread with no comments (GraphQL hiccup) never demands attention.
        let empty = ReviewThread {
            comment_ids: vec![],
            ..thread
        };
        assert!(!empty.is_unanswered());
    }

    #[test]
    fn retired_review_states_decode_into_ready_for_review() {
        // Cards written under the retired hand-checkout states must still load
        // (the store's JSON codec matches enum variants by name, and the serde
        // aliases fold the old names into the single `ReadyForReview`).
        for old in ["PreCheckout", "AwaitingCommit", "CheckingOut"] {
            let json = format!("{{\"AwaitingReview\":\"{old}\"}}");
            let state: CardState = serde_json::from_str(&json).unwrap();
            assert!(
                matches!(state, CardState::AwaitingReview(ReviewSub::ReadyForReview)),
                "{old} should decode into ReadyForReview, got {state:?}"
            );
        }
        // The current name still decodes to itself.
        let state: CardState =
            serde_json::from_str("{\"AwaitingReview\":\"ReadyForReview\"}").unwrap();
        assert!(matches!(
            state,
            CardState::AwaitingReview(ReviewSub::ReadyForReview)
        ));
    }

    #[test]
    fn pre_pr_gate_is_one_review_column() {
        // Every pre-PR sub-state — the freshly-implemented work awaiting the
        // user's read as much as the active self-review pass — sits in the one
        // Review column, so the near-transient `ReadyForReview` no longer costs
        // a lane of its own.
        for s in [
            ReviewSub::ReadyForReview,
            ReviewSub::Reviewing,
            ReviewSub::SelectingFixes { verdicts: vec![] },
            ReviewSub::ApplyingFixes,
            ReviewSub::ReadyForPr,
        ] {
            assert_eq!(
                CardState::AwaitingReview(s.clone()).column(),
                Column::SelfReview,
                "{s:?} → Review"
            );
        }
    }

    #[test]
    fn merged_without_review_membership_columns_and_serde() {
        for (state, label) in [
            (
                CardState::MergedWithoutReview { merged: true },
                "merged w/o review",
            ),
            (
                CardState::MergedWithoutReview { merged: false },
                "PR closed",
            ),
        ] {
            // A parked hand-off: badges like `ReadyToMerge`, but never the
            // urgent tier and never an intervention.
            assert!(state.needs_attention(), "{state:?}");
            assert!(!state.needs_urgent_attention() && !state.needs_intervention());
            assert!(!state.is_running());
            assert_eq!(state.column(), Column::MergedWithoutReview);
            assert_eq!(state.status_label(), label);
            // Round-trips through the store's JSON codec shape.
            let json = serde_json::to_string(&state).unwrap();
            assert_eq!(serde_json::from_str::<CardState>(&json).unwrap(), state);
        }
        // The column sits between the merge gate and Done on the board.
        let board = Column::board();
        let i = board
            .iter()
            .position(|c| *c == Column::MergedWithoutReview)
            .unwrap();
        assert_eq!(board[i - 1], Column::ReadyToMerge);
        assert_eq!(board[i + 1], Column::Done);

        for (status, label) in [
            (
                ReviewStatus::MergedWithoutReview { merged: true },
                "merged w/o review",
            ),
            (
                ReviewStatus::MergedWithoutReview { merged: false },
                "PR closed",
            ),
        ] {
            assert!(status.needs_attention(), "{status:?}");
            assert!(!status.is_running() && !status.is_failed());
            assert_eq!(status.column(), ReviewColumn::MergedWithoutReview);
            assert_eq!(status.status_label(), label);
            let json = serde_json::to_string(&status).unwrap();
            assert_eq!(serde_json::from_str::<ReviewStatus>(&json).unwrap(), status);
        }
        assert_eq!(
            *ReviewColumn::board().last().unwrap(),
            ReviewColumn::MergedWithoutReview
        );
    }

    #[test]
    fn review_status_maps_to_the_right_column() {
        assert_eq!(ReviewStatus::ToReview.column(), ReviewColumn::ToReview);
        assert_eq!(ReviewStatus::Reviewing.column(), ReviewColumn::Reviewing);
        assert_eq!(
            ReviewStatus::AwaitingValidation {
                drafts: vec![],
                summary: String::new(),
                event: ReviewEvent::Comment,
            }
            .column(),
            ReviewColumn::AwaitingValidation
        );
        assert_eq!(ReviewStatus::Reviewed.column(), ReviewColumn::Reviewed);
        // Failed keeps the column of the state it came from.
        let failed = ReviewStatus::Failed {
            previous: Box::new(ReviewStatus::Reviewing),
            message: "boom".into(),
        };
        assert_eq!(failed.column(), ReviewColumn::Reviewing);
    }

    #[test]
    fn review_status_attention_and_running() {
        // The user must act on these → badge.
        assert!(ReviewStatus::ToReview.needs_attention());
        assert!(ReviewStatus::AwaitingValidation {
            drafts: vec![],
            summary: String::new(),
            event: ReviewEvent::Comment,
        }
        .needs_attention());
        assert!(ReviewStatus::Failed {
            previous: Box::new(ReviewStatus::Reviewing),
            message: "x".into(),
        }
        .needs_attention());
        // These don't.
        assert!(!ReviewStatus::Reviewing.needs_attention());
        assert!(!ReviewStatus::Reviewed.needs_attention());
        // Only Reviewing is a running state (drives startup reconciliation).
        assert!(ReviewStatus::Reviewing.is_running());
        assert!(!ReviewStatus::ToReview.is_running());
    }
}

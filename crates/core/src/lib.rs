//! usine-core: UI-agnostic domain logic for the Usine agent-workflow board.
//!
//! The crate has no UI dependencies. It owns the domain model, the pure card
//! state machine, typed persistence, the provider abstraction, git/forge
//! integration, and the async executor that ties them together.
//!
//! The modules are grouped by role: [`domain`] (pure types + state machine),
//! [`infra`] (storage, paths, git/forge), and [`agent`] (the provider
//! abstraction, executor, agent-I/O protocol, and reconciliation). [`error`] is
//! cross-cutting and lives at the crate root. The re-exports below are the flat
//! public surface the UI and CLI consume, so the internal grouping is free to
//! change without touching them.

pub mod agent;
pub mod diff;
pub mod domain;
pub mod error;
pub mod infra;
// Unix-only: the server's transport is a Unix domain socket.
#[cfg(all(feature = "mcp", unix))]
pub mod mcp;

pub use agent::events::{
    AdoptProbe, AgentEvent, DirtyAction, ExecutorCommand, ExecutorEvent, ExecutorEventKind,
    OpenTarget, PlanWindow, PlanWindowUsage, QueuedTarget, RunControl, Severity,
};
pub use agent::executor::{
    fix_prompt, spawn as spawn_executor, spawn_with_forges as spawn_executor_with_forges,
    ExecutorConfig, ExecutorHandle, CONFLICT_INTERVENTION_ID,
};
pub use agent::fixes::{
    comment_location, fixes_block_malformed, parse_fix_outcomes, strip_fixes_block, FixItem,
    FixOutcome, FixReport, FixRow, Outcome, FIX_RECAP_INSTRUCTION, PR_CONVERSATION_PATH,
    REVIEW_BODY_PATH,
};
pub use agent::handoff::{
    change_recap_instruction, fix_revision_instruction, handoff_block_malformed,
    handoff_instruction, parse_handoff, parse_revision_block, revise_handoff,
    revision_block_malformed, strip_handoff_block, strip_revision_block, Change, Handoff,
    HandoffRevision, TestItem,
};
pub use agent::investigate::parse_findings;
pub use agent::investigate::{
    conclusion_prose, findings_malformed, investigate_instruction, Evidence, Finding, Findings,
    INVESTIGATE_INSTRUCTION,
};
pub use agent::no_work::{parse_no_work, strip_no_work_block, NoWork, NO_WORK_TAG};
pub use agent::plan::{
    parse_plan, parse_plan_outline, parse_questions, plan_block_malformed, plan_instruction,
    plan_outline_malformed, PlanOutline, PlanQuestion, PlanStep, PLAN_QUESTIONS_INSTRUCTION,
};
pub use agent::provider::claude::ClaudeProvider;
pub use agent::provider::codex::CodexProvider;
pub use agent::provider::sim::SimFactory;
pub use agent::provider::stream::THINKING_PROGRESS_PREFIX;
pub use agent::provider::{
    AgentProvider, ClaudeAuth, ProviderFactory, RealFactory, RunConfig, RunHandle, RunMode,
    UsageSource,
};
pub use agent::review::{
    find_review_prompt, normalize_severity, parse_pr_review, parse_self_review, parse_triage,
    severity_marker, severity_prefix, severity_rank, NO_VERDICT_RATIONALE, PR_REVIEW_INSTRUCTION,
    REVIEW_TRIAGE_INSTRUCTION, SELF_REVIEW_INSTRUCTION, SEVERITY_LEVELS,
};
pub use agent::startup::{
    auto_archive_stale_sessions, binary_on_path, reconcile_interrupted_reviews,
    reconcile_interrupted_runs, reconcile_interrupted_sessions, reconcile_orphaned_worktree_stacks,
    repair_session_costs, seed_default_provider, sweep_orphan_attachments, sync_base_branches,
    SESSION_AUTO_ARCHIVE_DAYS,
};
pub use agent::testing::SCENARIO_FILE;
pub use agent::usage::{
    ClaudeBilling, CreditBalance, ProviderUsage, RateLimitWindow, UsageSnapshot,
};
pub use diff::{
    anchor_drafts, compute_branch_diff, compute_card_diff, diff_palette, fold_unanchorable,
    snapshot_blob, DiffData, DiffFile, DiffHunk, DiffLine, DiffLineKind, DiffState, DraftAnchors,
    FileStatus, Token,
};
pub use domain::config::{
    AppSettings, CardConfig, CardKind, ForgeKind, PreviewPort, ProjectConfig, SessionDefaults,
};
pub use domain::model::{
    iso8601_millis, now_millis, supported_efforts, Card, CardAnswers, CardOrigin, CardState,
    CheckStatus, Column, Cost, DesignSub, DraftComment, Effort, ExchangeKind, FixVerdict,
    Intervention, InvestigationRound, Mergeable, ModelSpec, NoWorkKind, NoWorkPhase, PrInfo,
    PrReviewSub, PrState, PreviewStatus, PreviewUrl, Project, Provider, QaExchange, ReviewColumn,
    ReviewComment, ReviewEvent, ReviewStatus, ReviewSub, ReviewSummary, ReviewTask, ReviewThread,
    RunSub, StoredDraft, StoredReviewEdits, UiDrafts, Usage, CI_REGISTER_GRACE,
    MERGEABILITY_RECOMPUTE_GRACE,
};
pub use domain::session::{
    derive_title as derive_session_title, strip_status_lines, truncate_chars, BgTask, BgTaskKind,
    BgTaskStatus, CutOffRound, Session, SessionAccess, SessionStatus, SessionTransition,
    SessionTurn, SessionTurnKind, StatusNote, TaskEvent, STATUS_PREFIX, TURN_REPLY_SEPARATOR,
};
pub use domain::state_machine::{
    stop_can_return_to, stop_target, stop_transition, transition, Transition,
    MAX_VALIDATION_ATTEMPTS,
};
pub use error::{CoreError, Result};
pub use infra::forge::{
    detect_forge, normalize_azure_identity, normalize_login, parse_remote, AzureForges, AzureRepo,
    FailedCheck, Forge, ForgeFactory, ForgeRegistry, GhForge, LivePrState, OpenPr, PrImage,
    PrPushTarget, PrSummary, RemoteForge, ReviewScope, SimForge, AZURE_DEVOPS_PAT_ENV,
};
pub use infra::git::{
    origin_url, remote_tracking_base, sanitize_branch_name, GitOps, MergeOutcome, RealGit, SimGit,
    UpstreamChanges,
};
pub use infra::persistence::{rebuild_database, CreditLedger, SessionCost, Store, StoreHealth};
pub use infra::secrets::SecretString;

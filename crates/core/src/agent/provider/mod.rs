//! The provider abstraction: one trait both agent CLIs (and the simulator)
//! implement, so the executor never knows which backend it's driving.
//!
//! A run is started with a [`RunConfig`] and returns a [`RunHandle`]: a stream
//! of normalized [`AgentEvent`]s plus a control channel to answer mid-flight
//! questions or cancel. Model + effort are expressed uniformly via
//! [`crate::domain::model::ModelSpec`]; each provider clamps effort to what it supports.

pub mod claude;
pub mod codex;
pub mod sim;
pub mod stream;

use std::path::PathBuf;
use std::sync::Arc;

use futures::channel::mpsc::UnboundedSender;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::agent::events::{AgentEvent, RunControl};
use crate::domain::model::{ModelSpec, Provider};
use crate::error::Result;
use crate::infra::secrets::SecretString;

/// Which phase a run represents. Determines permission/sandbox level and which
/// [`ModelSpec`] applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunMode {
    Plan,
    Implement,
    ApplyFixes,
    /// Read-only self-review over the committed diff; emits structured verdicts.
    Review,
    /// Read-only triage of PR review comments; emits structured verdicts.
    Triage,
    /// Read-only Q&A about the card's current work: the agent inspects and
    /// answers in prose, never editing files. Changes go through the request-
    /// changes flows instead.
    Question,
    /// Read-only investigation/audit in a throwaway detached worktree cut at a
    /// freshly fetched `origin/<base>`; the final response is the conclusion the
    /// card parks on.
    Investigate,
    /// A one-off session turn with full access (edits and commands, no
    /// prompts), in the user's chosen folder. The prompt is the user's own.
    SessionFull,
    /// A one-off session turn that may only inspect its folder.
    SessionReadOnly,
}

impl RunMode {
    /// Whether a run in this mode counts against (and queues behind) the global
    /// concurrency cap (`AppSettings::max_concurrent_runs`). The long-running
    /// autonomous modes do; `Question` (Agent Chat) and `Triage` (PR-comment
    /// triage) are exempt — both are short, read-only, spawn only the bare CLI
    /// (no preview/worktree build/validation), and are user-blocking, so parking
    /// them behind implement runs would make the app feel broken. Sessions are
    /// exempt too: a quick terminal-style session must not sit behind a busy
    /// board.
    pub fn is_capped(&self) -> bool {
        !matches!(
            self,
            RunMode::Question | RunMode::Triage | RunMode::SessionFull | RunMode::SessionReadOnly
        )
    }

    /// Whether the agent may write files in this mode (a card's implement /
    /// fix runs and full-access sessions); every other mode is read-only.
    pub fn can_write(&self) -> bool {
        matches!(
            self,
            RunMode::Implement | RunMode::ApplyFixes | RunMode::SessionFull
        )
    }

    /// Whether this is a one-off session turn (see [`RunMode::SessionFull`]).
    pub fn is_session(&self) -> bool {
        matches!(self, RunMode::SessionFull | RunMode::SessionReadOnly)
    }
}

/// What a session's agent is told about reporting progress: Claude gets it as
/// an appended system prompt on every turn, Codex after the user's message.
/// The session actor shows the latest line and strips them from the reply.
/// It also keeps subagents from backgrounding their own builds: once one ends
/// its turn on such a command, the CLI counts it done and kills the command
/// when the run exits.
pub const SESSION_STATUS_PROMPT: &str = "While you work, at each meaningful step write one \
    line on its own: `usine-status: <what you are doing now, 80 chars max>`. Never include it \
    in your final answer. When you launch subagents, tell each to run builds and tests in the \
    foreground (with a long timeout) and never to end its turn while a command it started in \
    the background is still running — the session ends when its agents do, killing that \
    command.";

/// Everything a provider needs to launch one run.
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub provider: Provider,
    /// Working directory: the card's isolated worktree for write runs, a
    /// throwaway detached scratch worktree for the read-only ones (a fresh
    /// `origin/<base>` cut for design, the branch HEAD for self-review).
    pub project_dir: PathBuf,
    pub spec: ModelSpec,
    pub mode: RunMode,
    /// Stable session id reused across phases to support resume.
    pub session_id: Uuid,
    /// The task prompt (sent as the first message, not as an argv flag).
    pub prompt: String,
    /// Extra context appended to the prompt (e.g. the approved plan, or the
    /// selected review fixes).
    pub extra_prompt: Option<String>,
    /// When set, resume this provider session (`claude --resume <id>` /
    /// `codex exec resume <id>`) to continue the conversation instead of
    /// starting fresh.
    pub resume_session: Option<String>,
    /// The card's attached files (absolute paths to the managed copies). The
    /// prompt lists them for the agent to read; the Codex provider additionally
    /// passes image attachments via `codex exec -i` (its shell tools can read
    /// text but not see images, unlike Claude's vision-capable Read tool).
    pub attachments: Vec<PathBuf>,
    /// How a Claude run is billed (ignored by Codex and the simulator).
    pub claude_auth: ClaudeAuth,
    /// Where the agent saves media it embeds in its output (`![…](path)`),
    /// owned by the card / session / review (`paths::media_dir`). When set,
    /// the provider creates it, exports it as `$USINE_MEDIA_DIR` and tells the
    /// agent how to embed (`agent::media`).
    pub media_dir: Option<PathBuf>,
}

/// How a Claude run authenticates, which decides what it bills against.
///
/// Runs use the CLI's own plan login by default. Once the plan's usage limit
/// is hit and the user saved an Anthropic API key, runs go to that key until
/// the limit resets, billing the plan's monthly API credits instead (see
/// `executor/billing.rs`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ClaudeAuth {
    /// The `claude` login (subscription usage). Any `ANTHROPIC_API_KEY` the app
    /// inherited is stripped, so credits are never billed behind the user's back.
    #[default]
    Subscription,
    /// Bill to this API key (`ANTHROPIC_API_KEY`).
    ApiKey(SecretString),
}

impl ClaudeAuth {
    pub fn is_api_key(&self) -> bool {
        matches!(self, ClaudeAuth::ApiKey(_))
    }
}

impl RunConfig {
    /// The full prompt text handed to the agent (prompt + any extra context).
    pub fn full_prompt(&self) -> String {
        match &self.extra_prompt {
            Some(extra) if !extra.is_empty() => format!("{}\n\n{}", self.prompt, extra),
            _ => self.prompt.clone(),
        }
    }
}

/// A live run: a normalized event stream plus a control channel.
pub struct RunHandle {
    pub events: BoxStream<'static, AgentEvent>,
    pub control: UnboundedSender<RunControl>,
}

/// A backend that can run an agent.
#[async_trait::async_trait]
pub trait AgentProvider: Send + Sync {
    fn provider(&self) -> Provider;
    async fn start(&self, cfg: RunConfig) -> Result<RunHandle>;

    /// Whether a live run can absorb a [`RunControl::Answer`](crate::agent::events::RunControl::Answer)
    /// over its control channel and keep going (`true`), or is one-shot and must
    /// be *resumed* with a fresh run to incorporate an answer (`false`). The real
    /// CLIs are one-shot; only the simulator is interactive. The executor uses
    /// this to decide whether to forward an answer or resume the session.
    fn interactive(&self) -> bool {
        false
    }
}

/// Builds a provider implementation for a given [`Provider`]. The executor is
/// constructed with a factory so Phase A can inject the simulator and Phase B
/// can inject the real CLIs without touching the executor.
pub trait ProviderFactory: Send + Sync {
    fn make(&self, provider: Provider) -> Arc<dyn AgentProvider>;

    /// Where the usage bar's numbers come from for this factory. `None` by
    /// default so test factories never shell out to `claude` and never emit a
    /// usage event.
    fn usage_source(&self) -> UsageSource {
        UsageSource::None
    }
}

/// Where the usage bar's numbers come from for a given [`ProviderFactory`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageSource {
    /// No usage at all (test factories): the poll loop isn't spawned and a
    /// stray `RefreshUsage` is a no-op.
    None,
    /// Shell out to the real CLIs / read the codex rollouts.
    Cli,
    /// Made-up numbers for the demo board — no network, no processes.
    Simulated,
}

/// Factory producing the real CLI-backed providers (`claude` / `codex`).
pub struct RealFactory;

impl ProviderFactory for RealFactory {
    fn usage_source(&self) -> UsageSource {
        UsageSource::Cli
    }

    fn make(&self, provider: Provider) -> Arc<dyn AgentProvider> {
        match provider {
            Provider::Claude => Arc::new(claude::ClaudeProvider),
            Provider::Codex => Arc::new(codex::CodexProvider),
        }
    }
}

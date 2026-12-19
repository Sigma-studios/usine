//! Claude provider: drives the `claude` binary in headless stream-json mode.
//!
//! Each phase is a one-shot run: we pass the prompt as a positional arg, stream
//! the NDJSON stdout through [`super::stream::parse_claude_line`], and exit when
//! the process does. A run ends when the process exits, not at its first
//! `result` line: that line only closes a *turn*, and while background work
//! (`Monitor`, `Bash run_in_background`) is pending the CLI keeps the process
//! alive and wakes the agent for further turns. The last `result` is the run's
//! answer — except in sessions, which get each turn's answer as it arrives
//! and only the run's end held (see [`TurnGate`]). The plan phase runs read-only (`--permission-mode plan`);
//! implement/fix phases run autonomously (`--dangerously-skip-permissions`) in
//! the card's worktree. Relies on the user's existing `claude` auth.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::mpsc;
use futures::StreamExt;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::time::{sleep_until, timeout, Instant};

use crate::agent::block;
use crate::agent::events::{AgentEvent, RunControl};
use crate::agent::media::{media_instruction, MEDIA_DIR_ENV};
use crate::domain::model::{supported_efforts, Provider, Usage};
use crate::domain::session::{strip_status_lines, BgTaskStatus, TaskEvent};
use crate::error::{CoreError, Result};
use crate::infra::process::{kill_tree, track_agent};

use super::stream::{
    errored_tool_result_ids, exit_plan_mode_tool_id, init_capabilities, is_rate_limited_result,
    is_usage_limit_message, parse_claude_line, parse_rate_limit_event, replayed_user_text,
    send_now_reply, RateLimitInfo,
};
use super::{AgentProvider, ClaudeAuth, RunConfig, RunHandle, RunMode, SESSION_STATUS_PROMPT};

/// Build the argv for a `claude` headless run, **excluding** the binary name and
/// the prompt (the prompt is appended as the final positional arg by `start`).
///
/// - Plan → `--permission-mode plan` (read-only) + a caller-supplied
///   `--session-id`.
/// - Implement / ApplyFixes → `--dangerously-skip-permissions` so the agent can
///   edit files and run commands autonomously inside the isolated worktree. The
///   approved plan / fix list rides along in the prompt, so no resume is needed.
///
/// - SessionFull / SessionReadOnly → the same two permission levels, for a
///   one-off session in the user's folder.
///
/// Every card mode also denies the background-orchestration tools (`Agent`, `Task`,
/// `ScheduleWakeup`, `Workflow`): a one-shot `claude -p` run is single-turn, but
/// those tools let the agent launch async sub-agents and end its turn early, so
/// the run reports that interim turn as its result instead of the real
/// plan/edits. Denying them forces the agent to finish in one turn. (Interim
/// turns from the tools we *do* allow — `Monitor`, background `Bash` — are
/// handled in [`pump`] by [`TurnGate`], which waits for the process to exit.)
/// Sessions allow `Agent`/`Task` and rely on that same gate, plus a raised CLI
/// background-wait ceiling (see [`cli_env`]).
///
/// Sessions also take their input as stream-json on stdin (`start` writes the
/// prompt there instead of appending it), echoed back with
/// `--replay-user-messages`, so the user can write to the agent mid-turn (see
/// [`LiveInput`]), and get [`SESSION_STATUS_PROMPT`] appended to the system
/// prompt on every turn.
pub fn build_args(cfg: &RunConfig) -> Vec<String> {
    // Claude Code clamps an unsupported `--effort` itself, but we clamp here too so
    // the flag we pass reflects the model's real capability (e.g. Haiku, which has
    // no effort tiers).
    let effort = cfg
        .spec
        .effort
        .clamp_to(supported_efforts(Provider::Claude, &cfg.spec.model));
    let mut args = vec![
        "-p".to_string(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--model".into(),
        cfg.spec.model.clone(),
        "--effort".into(),
        effort.claude_flag().into(),
    ];

    // Resume continues an existing conversation (full memory). We never pass a
    // fixed --session-id (which *creates* a session and would collide on re-run).
    if let Some(session) = &cfg.resume_session {
        args.push("--resume".into());
        args.push(session.clone());
    }

    // Session-only options, each taking exactly one value, kept ahead of the
    // variadic `--disallowedTools` below.
    if cfg.mode.is_session() {
        args.extend([
            "--input-format".into(),
            "stream-json".into(),
            "--replay-user-messages".into(),
        ]);
    }

    // One appended system prompt, whatever goes in it: the session status
    // protocol and/or how to embed media (see `agent::media`). Also ahead of
    // `--disallowedTools`.
    let mut system = Vec::new();
    if cfg.mode.is_session() {
        system.push(SESSION_STATUS_PROMPT.to_string());
    }
    if let Some(dir) = &cfg.media_dir {
        system.push(media_instruction(dir, cfg.mode.can_write()));
    }
    if !system.is_empty() {
        args.push("--append-system-prompt".into());
        args.push(system.join("\n\n"));
    }

    // Single-turn guard: deny the tools that let the agent spawn background work
    // or schedule a later turn. Pushed *before* the mode flag below so this
    // variadic option is bounded by the next flag and can't swallow the trailing
    // prompt positional that `start` appends.
    // Sessions keep `Agent`/`Task`: a terminal-style session is expected to
    // use subagents, and [`TurnGate`] already holds the result until the
    // process exits — which, with the CLI's background-wait ceiling raised
    // by [`cli_env`], is when the subagents are done or, past that ceiling,
    // stopped by the CLI.
    args.push("--disallowedTools".into());
    args.push(if cfg.mode.is_session() {
        "ScheduleWakeup,Workflow".into()
    } else {
        "Agent,Task,ScheduleWakeup,Workflow".into()
    });

    match cfg.mode {
        // Read-only phases (planning, self-review, comment triage, Q&A,
        // investigation): restrict to read-only tools so the agent can inspect
        // but never edit.
        RunMode::Plan
        | RunMode::Review
        | RunMode::Triage
        | RunMode::Question
        | RunMode::Investigate
        | RunMode::SessionReadOnly => {
            args.push("--permission-mode".into());
            args.push("plan".into());
        }
        RunMode::Implement | RunMode::ApplyFixes | RunMode::SessionFull => {
            args.push("--dangerously-skip-permissions".into());
        }
    }

    // Terminate option parsing so the prompt `start` appends is always read as a
    // positional. Without it a prompt starting with `-` — a description opening
    // on a markdown bullet — is taken for a flag ("error: unknown option '- fix
    // the thing'") and the run dies before it begins. Also belt-and-braces for
    // the variadic-option hazard the ordering above already guards against.
    args.push("--".into());
    args
}

/// Environment variables for the `claude` process.
///
/// With `-p`, the CLI waits only `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS`
/// (default 10 minutes) after the last turn's `result` for background tasks,
/// then stops them — a session's long `run_in_background` subagent was cut
/// off mid-work at exactly that mark. Sessions raise it to
/// [`SESSION_BG_WAIT_CEILING`] (a day less 5 minutes), just under our own
/// [`SESSION_HELD_RESULT_GRACE`], so the CLI stops the subagent cleanly before
/// we would hard-kill the process — and the session then sees it cut off and
/// resumes it (see [`TaskTracker`]). Card runs deny `Agent`/`Task`,
/// and their background `Bash`/`Monitor` have their own 10-minute cap.
///
/// Auth (see [`ClaudeAuth`]): an API-key run sets `ANTHROPIC_API_KEY` and
/// removes the variables that would outrank it (`ANTHROPIC_AUTH_TOKEN`,
/// `CLAUDE_CODE_OAUTH_TOKEN`); a subscription run removes any inherited
/// `ANTHROPIC_API_KEY`/`ANTHROPIC_AUTH_TOKEN`, so a key in the user's shell
/// can never silently bill credits.
fn cli_env(cfg: &RunConfig) -> CliEnv {
    let mut env = CliEnv::default();
    if let Some(dir) = &cfg.media_dir {
        env.set
            .push((MEDIA_DIR_ENV, dir.to_string_lossy().into_owned()));
    }
    if cfg.mode.is_session() {
        env.set.push((
            "CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS",
            SESSION_BG_WAIT_CEILING.as_millis().to_string(),
        ));
    }
    match &cfg.claude_auth {
        ClaudeAuth::ApiKey(key) => {
            env.set
                .push(("ANTHROPIC_API_KEY", key.expose().to_string()));
            env.remove
                .extend(["ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"]);
        }
        ClaudeAuth::Subscription => env.remove.extend(SUBSCRIPTION_STRIPPED_ENV),
    }
    env
}

/// The variables a plan-billed `claude` must not inherit: either would bill
/// API usage instead of the subscription. Also stripped by the usage probe.
pub(crate) const SUBSCRIPTION_STRIPPED_ENV: [&str; 2] =
    ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"];

/// What [`cli_env`] does to the inherited environment.
#[derive(Default)]
struct CliEnv {
    set: Vec<(&'static str, String)>,
    remove: Vec<&'static str>,
}

pub struct ClaudeProvider;

#[async_trait]
impl AgentProvider for ClaudeProvider {
    fn provider(&self) -> Provider {
        Provider::Claude
    }

    async fn start(&self, cfg: RunConfig) -> Result<RunHandle> {
        let session = cfg.mode.is_session();
        let mut args = build_args(&cfg);
        if !session {
            args.push(cfg.full_prompt());
        }

        if let Some(dir) = &cfg.media_dir {
            // Best effort: a missing folder only costs the agent a mkdir.
            let _ = std::fs::create_dir_all(dir);
        }
        let env = cli_env(&cfg);
        let mut command = Command::new("claude");
        for name in &env.remove {
            command.env_remove(name);
        }
        command
            .args(&args)
            .envs(env.set)
            .current_dir(&cfg.project_dir)
            .stdin(if session {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Own process group so a Stop reaps the tools it runs too.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|e| {
                CoreError::provider(format!("failed to spawn `claude` (is it installed?): {e}"))
            })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CoreError::provider("claude stdout unavailable"))?;
        let stderr = child.stderr.take();
        let live = match child.stdin.take() {
            Some(stdin) => Some(
                LiveInput::open(stdin, &cfg.full_prompt())
                    .await
                    .map_err(|e| CoreError::provider(format!("could not write to claude: {e}")))?,
            ),
            None => None,
        };

        let (evt_tx, evt_rx) = mpsc::unbounded::<AgentEvent>();
        let (ctl_tx, ctl_rx) = mpsc::unbounded::<RunControl>();

        let grace = if session {
            SESSION_HELD_RESULT_GRACE
        } else {
            HELD_RESULT_GRACE
        };
        let keep_answer = matches!(cfg.mode, RunMode::Implement | RunMode::ApplyFixes);
        tokio::spawn(pump(
            child,
            stdout,
            stderr,
            evt_tx,
            ctl_rx,
            grace,
            live,
            keep_answer,
        ));

        Ok(RunHandle {
            events: evt_rx.boxed(),
            control: ctl_tx,
        })
    }
}

/// A session run's stdin, kept open so the user can write to the agent while
/// it works (`--input-format stream-json`).
///
/// Verified live on CLI 2.1.303: a message written mid-turn is picked up at the
/// next tool boundary (its `--replay-user-messages` echo arrives right after
/// the running tool's result) and handled before that turn's `result`; once
/// stdin closes the process still finishes pending background subagents and
/// exits. So stdin is closed at a `result` with no written message still
/// unechoed and no top-level background task still running — that is what
/// lets the process end, and [`TurnGate`] keeps ending the run at process exit
/// as before. While a background task runs, stdin stays open so a message
/// still reaches the agent (rather than being queued for after the run); it
/// closes when the last one ends, or after [`LIVE_IDLE_CLOSE`] of silence.
/// "Finishes" holds only up to the CLI's background-wait ceiling after the
/// last `result` (10 minutes by default, raised for sessions by [`cli_env`]);
/// past it the CLI stops the subagents.
///
/// "Send now" (CLI 2.1.332, `@internal`, so only used when `system/init`
/// advertises [`SEND_NOW_CAPABILITY`]): after the message, an `interrupt`
/// control request with `send_now: true` asks the CLI to move what the turn
/// waits on to the background so the turn takes the message in — or, when it
/// can't, to stop the turn so the message runs as the next one. That stopped
/// turn ends on an error `result`, which [`LiveInput::observe`] flags as cut
/// so it doesn't fail the run.
struct LiveInput {
    /// `None` once closed: later messages are refused (and get queued).
    stdin: Option<ChildStdin>,
    /// Messages written whose echo hasn't come back yet.
    pending: usize,
    /// Whether the turn's own prompt has been echoed: later echoes are the
    /// user's live messages.
    seen_prompt: bool,
    /// Whether the CLI can push a message in early: `None` until its
    /// `system/init` line says.
    send_now: Option<bool>,
    /// A send-now request went out and its message hasn't been taken in
    /// yet: an error `result` now is the turn it stopped, not a failure.
    pushed: bool,
    /// The CLI answered `delivering`: the message joins the running turn,
    /// so its echo (not a `result`) settles the push.
    delivering: bool,
    /// Send-now requests written, for their `request_id`s.
    requests: u64,
}

/// After a `result` with a written message still unechoed, how long stdout
/// may stay quiet before stdin is closed anyway, so a lost echo can't keep
/// the process (and the session) alive.
const UNECHOED_CLOSE: Duration = Duration::from_secs(60);

/// After a `result`, with stdin kept open only for background tasks still
/// running, how long stdout may stay quiet before stdin is closed anyway, so
/// a missed task-end line can't keep the session alive until the held-result
/// grace runs out. A message sent after that is queued, as before.
const LIVE_IDLE_CLOSE: Duration = Duration::from_secs(30 * 60);

/// The `system/init` capability that says the CLI takes `send_now`.
const SEND_NOW_CAPABILITY: &str = "interrupt_send_now_v1";

/// Prefix of our send-now control requests' ids, to tell their replies apart.
const SEND_NOW_REQUEST_PREFIX: &str = "usine-send-now-";

/// What one stdout line meant to the live input.
#[derive(Default)]
struct LiveObserved {
    /// An activity note to show (a picked-up message, a send-now outcome).
    note: Option<AgentEvent>,
    /// The line's error `result` is the turn a send-now stopped.
    cut: bool,
}

impl LiveInput {
    /// Write the turn's prompt as the first message.
    async fn open(stdin: ChildStdin, prompt: &str) -> std::io::Result<Self> {
        let mut live = LiveInput {
            stdin: Some(stdin),
            pending: 0,
            seen_prompt: false,
            send_now: None,
            pushed: false,
            delivering: false,
            requests: 0,
        };
        live.write(prompt).await?;
        Ok(live)
    }

    async fn write_line(&mut self, value: serde_json::Value) -> std::io::Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        };
        let mut line = value.to_string();
        line.push('\n');
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await
    }

    async fn write(&mut self, text: &str) -> std::io::Result<()> {
        self.write_line(serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": [{"type": "text", "text": text}]},
        }))
        .await?;
        self.pending += 1;
        Ok(())
    }

    /// Write a live message; whether the agent will get it this run, and a
    /// note to show when `now` was asked but can't be honoured. The send-now
    /// request follows the message: the CLI only pushes in what it has.
    async fn send(&mut self, text: &str, now: bool) -> (bool, Option<AgentEvent>) {
        if self.stdin.is_none() {
            return (false, None);
        }
        if self.write(text).await.is_err() {
            self.stdin = None;
            return (false, None);
        }
        if !now {
            return (true, None);
        }
        let at_next_step = || {
            Some(AgentEvent::Progress {
                text: "This claude can't push a message in early; the agent reads it at its next step"
                    .into(),
            })
        };
        if self.send_now != Some(true) {
            return (true, at_next_step());
        }
        self.requests += 1;
        let request = serde_json::json!({
            "type": "control_request",
            "request_id": format!("{SEND_NOW_REQUEST_PREFIX}{}", self.requests),
            "request": {"subtype": "interrupt", "send_now": true},
        });
        match self.write_line(request).await {
            Ok(()) => {
                self.pushed = true;
                self.delivering = false;
                (
                    true,
                    Some(AgentEvent::Progress {
                        text: "⚡ asking the agent to take it in now".into(),
                    }),
                )
            }
            // The message itself went in: it is read at the next step.
            Err(_) => (true, at_next_step()),
        }
    }

    /// Track one stdout line: echoes settle written messages, and a turn's
    /// `result` closes stdin once nothing written is still in flight and no
    /// background task (`tasks_running`) still runs.
    fn observe(&mut self, line: &str, events: &[AgentEvent], tasks_running: bool) -> LiveObserved {
        if let Some(caps) = init_capabilities(line) {
            self.send_now = Some(caps.iter().any(|c| c == SEND_NOW_CAPABILITY));
        }
        if let Some(outcome) = send_now_reply(line, SEND_NOW_REQUEST_PREFIX) {
            let text = match outcome.as_str() {
                "delivering" => {
                    // Taken into the running turn, which goes on: no turn
                    // will be cut. If its echo already came, that's settled.
                    if self.pending == 0 {
                        self.pushed = false;
                    } else {
                        self.delivering = true;
                    }
                    "⚡ moving the running step to the background to take your message"
                }
                "stopped" => "⚡ turn stopped to take your message",
                // Already taken in (or nothing waited): nothing to say, and
                // no turn will be cut.
                _ => {
                    self.pushed = false;
                    self.delivering = false;
                    return LiveObserved::default();
                }
            };
            return LiveObserved {
                note: Some(AgentEvent::Progress { text: text.into() }),
                cut: false,
            };
        }
        if let Some(text) = replayed_user_text(line) {
            self.pending = self.pending.saturating_sub(1);
            if self.delivering && self.pending == 0 {
                // The pushed message is in the running turn: a later error
                // `result` is a real failure of that turn.
                self.pushed = false;
                self.delivering = false;
            }
            if !self.seen_prompt {
                self.seen_prompt = true;
                return LiveObserved::default();
            }
            let first = text.lines().map(str::trim).find(|l| !l.is_empty());
            return LiveObserved {
                note: first.map(|first| AgentEvent::Progress {
                    text: format!(
                        "↪ picked up: {}",
                        crate::domain::session::truncate_chars(first, 60)
                    ),
                }),
                cut: false,
            };
        }
        let error = events.iter().any(|e| matches!(e, AgentEvent::Error { .. }));
        let done = events.iter().any(|e| matches!(e, AgentEvent::Done { .. }));
        // The turn a send-now stopped: the message runs next, in this
        // process, so stdin must stay open for it to be read.
        // A `delivering` push is settled by the message's echo (the turn
        // goes on, so a later error is real); a `stopped` one by this result,
        // whether its echo came before or after.
        let cut = error && self.pushed;
        if error || done {
            self.pushed = false;
            self.delivering = false;
        }
        if (error || done) && !cut && self.pending == 0 && !tasks_running {
            self.close();
        }
        LiveObserved { note: None, cut }
    }

    fn is_open(&self) -> bool {
        self.stdin.is_some()
    }

    fn close(&mut self) {
        self.stdin = None;
    }
}

/// Buffers an `ExitPlanMode` plan until its approve/reject verdict is known, so
/// a headless-rejected plan can't pre-empt the agent's real final answer.
///
/// A headless plan run (`--permission-mode plan`, no interactive approver) can't
/// approve an `ExitPlanMode` call, so the CLI rejects it and the agent
/// re-presents its real plan — including any `usine-questions` block — as the
/// run's final `result`. Forwarding the `ExitPlanMode` draft the instant it
/// arrives fires a premature `PlanReady`, moving the card to "awaiting approval"
/// so the executor then discards that later, authoritative result (the one
/// carrying the questions) as a no-op `Done`. So we hold the draft until the
/// terminal `Done`: if the call was rejected we surface the final result
/// instead; only an un-rejected call is trusted verbatim.
#[derive(Default)]
struct PlanGate {
    /// `(tool_use id, draft plan)` from an `ExitPlanMode` call not yet resolved.
    pending: Option<(String, String)>,
    /// Whether the buffered call's `tool_result` came back errored (rejected).
    rejected: bool,
}

impl PlanGate {
    /// Note a rejection verdict for the buffered plan if `line` is the errored
    /// `tool_result` for it. Call once per line, before [`PlanGate::gate`].
    fn observe(&mut self, line: &str) {
        if let Some((id, _)) = &self.pending {
            if errored_tool_result_ids(line).iter().any(|e| e == id) {
                self.rejected = true;
            }
        }
    }

    /// Transform one line's parsed events, holding an `ExitPlanMode` plan back
    /// and re-emitting it (resolved against its verdict) at the terminal `Done`.
    fn gate(&mut self, line: &str, events: Vec<AgentEvent>) -> Vec<AgentEvent> {
        let mut out = Vec::with_capacity(events.len() + 1);
        for evt in events {
            match evt {
                AgentEvent::PlanReady { plan } => {
                    // Hold, don't forward: the verdict isn't known yet.
                    self.pending = Some((exit_plan_mode_tool_id(line).unwrap_or_default(), plan));
                    self.rejected = false;
                }
                AgentEvent::Done { .. } => {
                    if let Some(plan) = self.resolve(&evt) {
                        out.push(AgentEvent::PlanReady { plan });
                    }
                    out.push(evt);
                }
                AgentEvent::Error { .. } => {
                    // The run failed outright; the buffered plan is moot.
                    self.pending = None;
                    out.push(evt);
                }
                other => out.push(other),
            }
        }
        out
    }

    /// Resolve the buffered plan at `Done`: a rejected call yields the run's
    /// final result (the agent's authoritative re-presentation), falling back to
    /// the tool draft only if that result is empty. An un-rejected call is
    /// trusted as-is. Returns `None` when no plan was buffered.
    fn resolve(&mut self, done: &AgentEvent) -> Option<String> {
        let (_, draft) = self.pending.take()?;
        let result = match done {
            AgentEvent::Done { result, .. } => result.as_str(),
            _ => "",
        };
        Some(if self.rejected && !result.trim().is_empty() {
            result.to_string()
        } else {
            draft
        })
    }

    /// Flush any plan still buffered at end-of-stream — e.g. an un-rejected plan
    /// whose run produced no trailing `result` line.
    fn finish(&mut self) -> Option<AgentEvent> {
        self.pending
            .take()
            .map(|(_, draft)| AgentEvent::PlanReady { plan: draft })
    }
}

/// Tells a run cut off by the plan's usage limit apart from a real failure.
///
/// The CLI reports the plan's rate-limit state as `rate_limit_event` lines; a
/// `rejected` one with no paid extra usage behind it means the next request
/// fails. If the run then ends on an error, [`LimitWatch::classify`] turns it
/// into [`AgentEvent::LimitReached`] so the executor can continue it on API
/// credits. An error `result` the API rejected as rate-limited (429) whose
/// text reads like a usage limit counts too, in case the event never came.
///
/// Each event is about one window (`rateLimitType`), so the state is kept per
/// window: only a later event for the SAME window lifts its rejection, and
/// events about other windows (a per-model `allowed`, say) leave it alone.
#[derive(Default)]
struct LimitWatch {
    /// The latest rate-limit state the CLI reported, per `rateLimitType`
    /// (`None` = the event named no window).
    windows: BTreeMap<Option<String>, RateLimitInfo>,
    /// Whether the latest error `result` was an API 429.
    rate_limited_result: bool,
}

impl LimitWatch {
    /// Note `line`; for a `rate_limit_event` carrying window readings, return
    /// them as the [`AgentEvent::PlanUsage`] the executor's early switch to
    /// API credits reads.
    fn observe(&mut self, line: &str) -> Option<AgentEvent> {
        if let Some(info) = parse_rate_limit_event(line) {
            let usage = (!info.windows.is_empty()).then(|| AgentEvent::PlanUsage {
                windows: info.windows.clone(),
            });
            self.windows.insert(info.limit_type.clone(), info);
            return usage;
        }
        if line.contains("\"result\"") {
            self.rate_limited_result = is_rate_limited_result(line);
        }
        None
    }

    /// The run's terminal event, an `Error` re-cast as `LimitReached` when the
    /// plan's limit is what ended it.
    ///
    /// A refusal from the plan's session or weekly window carries that
    /// window's reset, which blocks the plan until then. A refusal from a
    /// per-model bucket only (e.g. `seven_day_opus`) carries none: the plan
    /// still covers the other models, so the executor makes only a short,
    /// guessed block of it, which its next usage poll lifts, instead of
    /// billing every Claude run to credits until that bucket resets.
    fn classify(&self, evt: AgentEvent) -> AgentEvent {
        let AgentEvent::Error { message } = evt else {
            return evt;
        };
        let blocking = || self.windows.values().filter(|i| i.is_blocking());
        let plan_blocked = blocking().any(RateLimitInfo::is_plan_wide);
        let model_blocked = blocking().any(|i| !i.is_plan_wide());
        let usage_limit = self.rate_limited_result && is_usage_limit_message(&message);
        if !(plan_blocked || model_blocked || usage_limit) {
            return AgentEvent::Error { message };
        }
        // The plan window's reset: a refused one's, else (the 429 fallback)
        // that of one the CLI warned about. None for a per-model refusal.
        let resets_at = if plan_blocked {
            blocking()
                .filter(|i| i.is_plan_wide())
                .filter_map(|i| i.resets_at)
                .max()
        } else if model_blocked {
            None
        } else {
            self.windows
                .values()
                .filter(|i| i.is_plan_wide() && i.status != "allowed")
                .filter_map(|i| i.resets_at)
                .max()
        };
        AgentEvent::LimitReached { resets_at, message }
    }
}

/// Whether a turn's result says nothing once its `usine-status:` lines are
/// gone — such a turn is not worth joining into the session reply.
fn is_blank_reply(result: &str) -> bool {
    strip_status_lines(result).trim().is_empty()
}

/// Holds the run's terminal event until the `claude` process exits.
///
/// A `result` line ends a *turn*, not the run: when the agent ended its turn
/// waiting on background work (`Monitor`, `Bash run_in_background`), the CLI
/// keeps the process alive, wakes the agent when that work reports, and emits a
/// fresh `result` per turn. Forwarding the first one as `Done` finalized the
/// card on an interim "waiting for…" message and dropped the real answer (with
/// its `usine-commit`/`usine-handoff` blocks). So every `Done`/`Error` is held,
/// each later one replaces it, and [`TurnGate::finish`] releases the last at EOF.
///
/// Session runs set `join_turns`: there each turn's answer is a real reply
/// (the agent answers, then a background subagent wakes it and it answers
/// again, or it answers a live message), so every non-empty result is also
/// forwarded at once as an [`AgentEvent::TurnReply`] — the session shows it as
/// a reply while the run goes on. Only the run's end is held: the final `Done`
/// carries the run's cost and usage with an empty result, every answer having
/// already gone out. Card runs keep "last wins" — their parsers read the
/// commit/handoff blocks from the final reply. Write runs (`keep_answer`) are
/// the exception: their prompt requires a `usine-commit`/`usine-handoff` (or
/// `usine-no-work`) block, so a last turn with no `usine-*` block after an
/// earlier one that had some only acknowledged a wake-up (a `Monitor` or
/// background command reporting after the hand-off), and the earlier one is
/// released instead. It is released as is, not joined with the acknowledgement:
/// `usine-no-work` must stay the reply's trailing block. Read-only runs (plan,
/// investigate, review…) don't get this: their blocks are optional, so a
/// block-less last turn there can be the real, revised answer.
#[derive(Default)]
struct TurnGate {
    /// Forward every turn's non-empty result as a `TurnReply` (sessions).
    join_turns: bool,
    /// Write runs: release the latest block-carrying turn over a block-less
    /// final one (see above).
    keep_answer: bool,
    /// The latest terminal event (`Done`/`Error`) seen, not yet forwarded.
    held: Option<AgentEvent>,
    /// Sessions: the last turn answer forwarded as a `TurnReply` since the
    /// user last wrote, so a wake-up turn repeating it isn't posted twice.
    /// Cleared by [`TurnGate::message_sent`]: an answer to a new message is
    /// posted even when its text matches an earlier one ("Done.").
    last_reply: Option<String>,
    /// Whether the next event is the agent picking up a live message written
    /// before `held` was read, rather than resuming after background work
    /// (see [`TurnGate::expect_message_turn`]).
    held_kept: bool,
    /// Write runs: the latest turn result carrying a `usine-*` block — the
    /// agent's real answer, kept in case a later wake-up turn only acknowledges it.
    answer: Option<String>,
    /// Token usage summed over every turn's `result` (each reports its own turn).
    usage: Usage,
    /// Whether the current resumption has been announced in the activity log.
    resumed_announced: bool,
    /// The latest `total_cost_usd` any turn reported (cumulative for the
    /// session), from a `Done` or a failed result's `RunCost`.
    cost_usd: f64,
}

impl TurnGate {
    /// Hold back terminal events, passing everything else through. The first
    /// event after a held result means the agent resumed: say so once.
    fn hold(&mut self, events: Vec<AgentEvent>) -> Vec<AgentEvent> {
        let mut out = Vec::with_capacity(events.len());
        for evt in events {
            match evt {
                AgentEvent::Done {
                    result,
                    cost_usd,
                    usage,
                } => {
                    self.usage += usage;
                    self.cost_usd = self.cost_usd.max(cost_usd);
                    // Sessions post each turn's answer as it arrives.
                    if self.join_turns
                        && !is_blank_reply(&result)
                        && self.last_reply.as_deref().map(str::trim) != Some(result.trim())
                    {
                        self.last_reply = Some(result.clone());
                        out.push(AgentEvent::TurnReply {
                            text: result.clone(),
                        });
                    }
                    if self.keep_answer && block::has_any_usine_block(&result) {
                        self.answer = Some(result.clone());
                    }
                    // `total_cost_usd` is cumulative for the process: the last wins.
                    // It also spans earlier runs on `--resume`; the executor's
                    // billing meter subtracts those.
                    self.held = Some(AgentEvent::Done {
                        result,
                        cost_usd,
                        usage: self.usage,
                    });
                    self.resumed_announced = false;
                    self.held_kept = false;
                }
                AgentEvent::Error { .. } => {
                    self.held = Some(evt);
                    self.resumed_announced = false;
                    self.held_kept = false;
                }
                // Part of the failed result that follows: held with it (see
                // `error_cost`), and not the agent resuming.
                AgentEvent::RunCost { cost_usd } => {
                    self.cost_usd = self.cost_usd.max(cost_usd);
                }
                // A subagent's progress isn't the agent resuming: it works
                // while the parent waits.
                AgentEvent::Task(_) => out.push(evt),
                other => {
                    if self.held.is_some() && !self.resumed_announced && !self.held_kept {
                        self.resumed_announced = true;
                        out.push(AgentEvent::Progress {
                            text: "Previous turn ended; agent resumed after background work".into(),
                        });
                    }
                    out.push(other);
                }
            }
        }
        out
    }

    /// What the run spent, when it is ending on an error: the billing reads
    /// it ([`AgentEvent::RunCost`]) since a failed run's `Error` carries no
    /// cost of its own. `None` when it ends on a `Done` (whose cost rides on
    /// it), on nothing, or spent nothing.
    fn error_cost(&self) -> Option<f64> {
        matches!(self.held, Some(AgentEvent::Error { .. }))
            .then_some(self.cost_usd)
            .filter(|c| *c > 0.0)
    }

    /// Whether a turn's result is waiting for the run to end.
    fn is_holding(&self) -> bool {
        self.held.is_some()
    }

    /// Whether the agent sits between turns: its last turn ended and nothing
    /// has woken it since. A task stopped now wasn't stopped by the agent.
    fn is_idle(&self) -> bool {
        self.held.is_some() && !self.resumed_announced && !self.held_kept
    }

    /// A live message was written before the held result was read: the CLI
    /// takes it as a next turn, so the next activity is the agent picking it
    /// up, not resuming after background work. (Sessions only — the held
    /// result's answer has already gone out as a `TurnReply`.)
    fn expect_message_turn(&mut self) {
        if matches!(self.held, Some(AgentEvent::Done { .. })) {
            self.held_kept = true;
        }
        self.message_sent();
    }

    /// A live message went to the agent: its answer is a reply of its own,
    /// never a repeat of one posted before.
    fn message_sent(&mut self) {
        self.last_reply = None;
    }

    /// The run's final terminal event, released once the run has ended.
    fn finish(&mut self) -> Option<AgentEvent> {
        match self.held.take()? {
            // Sessions: every answer already went out as a `TurnReply`.
            AgentEvent::Done {
                cost_usd, usage, ..
            } if self.join_turns => Some(AgentEvent::Done {
                result: String::new(),
                cost_usd,
                usage,
            }),
            // Write run whose last turn only acknowledged a wake-up: release
            // the earlier answer, with this turn's usage and cumulative cost.
            AgentEvent::Done {
                result,
                cost_usd,
                usage,
            } if self.keep_answer && !block::has_any_usine_block(&result) => {
                let result = self.answer.take().unwrap_or(result);
                Some(AgentEvent::Done {
                    result,
                    cost_usd,
                    usage,
                })
            }
            evt => Some(evt),
        }
    }
}

/// Follows a session run's background tasks to say, when the run ends, whose
/// work it cut short (see [`BgTaskStatus::CutOff`]).
///
/// The CLI ends a `-p` run once the parent agent has nothing left to wait
/// for, and stops whatever still runs then: a subagent past the wait
/// ceiling, or — verified live on CLI 2.1.307 — a subagent's own
/// `run_in_background` command once that subagent ended its turn (the CLI
/// reports the subagent `completed`, "waiting on its own background work",
/// and then kills the command at exit). Its status line can't tell that from
/// a deliberate stop, so the timing does: a command stopped after its owner
/// had already ended, or a top-level task stopped while the parent sat idle
/// between turns, was stopped by the CLI.
#[derive(Default)]
struct TaskTracker {
    tasks: Vec<TrackedTask>,
}

struct TrackedTask {
    id: String,
    parent: Option<String>,
    status: BgTaskStatus,
    /// Ended by the CLI rather than by the agent (see [`TaskTracker`]).
    cut: bool,
}

/// Stop reasons that mean the CLI ended a task before its work was done.
const CUT_OFF_REASONS: &[&str] = &["deadline", "memory_pressure"];

impl TaskTracker {
    /// Note the task events among `events`; `idle` is whether the parent
    /// agent sat between turns when they arrived.
    fn observe(&mut self, events: &[AgentEvent], idle: bool) {
        for evt in events {
            let AgentEvent::Task(task) = evt else {
                continue;
            };
            match task {
                TaskEvent::Started { id, parent, .. } => {
                    self.tasks.retain(|t| t.id != *id);
                    self.tasks.push(TrackedTask {
                        id: id.clone(),
                        parent: parent.clone(),
                        status: BgTaskStatus::Running,
                        cut: false,
                    });
                }
                TaskEvent::Status {
                    id, status, reason, ..
                } => {
                    let parent = self
                        .tasks
                        .iter()
                        .find(|t| t.id == *id)
                        .map(|t| t.parent.as_deref());
                    let owner_ended = parent
                        .flatten()
                        .and_then(|p| self.tasks.iter().find(|o| o.id == p))
                        .is_some_and(|o| o.status.is_terminal());
                    // Only the parent's own tasks: a subagent works while the
                    // parent idles, so it stopping its own command then is
                    // deliberate.
                    let idle_own = idle && parent.is_some_and(|p| p.is_none());
                    let Some(t) = self.tasks.iter_mut().find(|t| t.id == *id) else {
                        continue;
                    };
                    if t.status.is_terminal() {
                        continue;
                    }
                    t.status = *status;
                    t.cut = *status == BgTaskStatus::Stopped
                        && (idle_own
                            || owner_ended
                            || reason
                                .as_deref()
                                .is_some_and(|r| CUT_OFF_REASONS.contains(&r)));
                }
                TaskEvent::Progress { .. } | TaskEvent::CutOff { .. } => {}
            }
        }
    }

    /// Whether one of the parent agent's own background tasks still runs (a
    /// subagent's commands end with it, so they don't count).
    fn has_running(&self) -> bool {
        self.tasks
            .iter()
            .any(|t| t.parent.is_none() && !t.status.is_terminal())
    }

    /// The tasks the run's end cut short: those still running, and those the
    /// CLI stopped. (Their owners follow in [`Session::apply_task`].)
    fn cut_off(&self) -> Vec<String> {
        self.tasks
            .iter()
            .filter(|t| t.cut || !t.status.is_terminal())
            .map(|t| t.id.clone())
            .collect()
    }
}

/// How long a run may stay silent with a turn's `result` held before that
/// result is taken as final and the process is killed.
///
/// The end of a run is normally stdout EOF, but EOF can be held off forever: a
/// long, quiet background task, or a grandchild still holding the CLI's stdout
/// after `claude` has exited. Without this, the executor's idle watchdog would
/// cancel the run and fail the card, throwing away a complete answer. It must be
/// longer than the CLI's 10-minute cap on `Monitor`/background `Bash` (those
/// wake the agent when they expire) and shorter than the executor's
/// `RUN_IDLE_TIMEOUT`, which is asserted there. Both measure time since the last
/// event forwarded to the executor.
pub(crate) const HELD_RESULT_GRACE: Duration = Duration::from_secs(12 * 60);

/// [`HELD_RESULT_GRACE`] for one-off sessions. Sessions allow `Agent`/`Task`,
/// and a `run_in_background` subagent has no 10-minute cap: the parent's
/// interim result ("waiting on the subagent") is followed by a wait until the
/// subagent reports back. Releasing it early would mark the session Finished
/// and kill the subagent mid-work — the exact failure sessions exist to avoid.
/// A day, because real subagents routinely work 2–4 hours (a 2-hour window
/// cut them off), and because the subagents' own task events reset this
/// clock, so it only measures true silence. The user can always Stop a
/// session, so a long wait costs little. Must stay below the session actor's
/// `SESSION_IDLE_TIMEOUT`, asserted there. Waiting is only useful if the CLI
/// waits too: it stops background tasks `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS`
/// after the last `result` (10 minutes by default, parsed with no upper
/// clamp), which sessions raise to [`SESSION_BG_WAIT_CEILING`].
pub(crate) const SESSION_HELD_RESULT_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// The CLI background-wait ceiling for sessions ([`cli_env`]). Kept below
/// [`SESSION_HELD_RESULT_GRACE`] so the CLI always stops a runaway subagent
/// itself — recording it as stopped, so a later turn can resume it — before
/// we hard-kill the process: the CLI's clock starts at the `result`, ours at
/// that result or a later event.
pub(crate) const SESSION_BG_WAIT_CEILING: Duration =
    Duration::from_secs(SESSION_HELD_RESULT_GRACE.as_secs() - 5 * 60);
const _: () = assert!(SESSION_BG_WAIT_CEILING.as_secs() < SESSION_HELD_RESULT_GRACE.as_secs());

/// How long to keep reading stdout once `claude` itself has exited, for lines
/// still in the pipe. A grandchild holding the pipe open won't delay us longer.
const EXIT_DRAIN: Duration = Duration::from_secs(2);

/// Read the NDJSON stream to completion, forwarding normalized events. The run's
/// `Done`/`Error` is sent only at the end — earlier `result` lines are interim
/// turns (see [`TurnGate`]; a session gets each turn's answer at once as a
/// `TurnReply`). The end is stdout EOF, `claude` exiting, or
/// `grace` of silence after a turn's result ([`HELD_RESULT_GRACE`], or
/// [`SESSION_HELD_RESULT_GRACE`] for sessions). Reacts to Cancel by killing the
/// child. A session run (`live`) writes `Message` controls to the agent's
/// stdin while it is open; other runs refuse them. (Questions can't be
/// answered mid-flight, so `Answer` controls are ignored.) `keep_answer` marks a
/// write run (see [`TurnGate`]).
#[allow(clippy::too_many_arguments)]
async fn pump(
    mut child: Child,
    stdout: tokio::process::ChildStdout,
    stderr: Option<tokio::process::ChildStderr>,
    evt_tx: mpsc::UnboundedSender<AgentEvent>,
    mut ctl_rx: mpsc::UnboundedReceiver<RunControl>,
    grace: Duration,
    mut live: Option<LiveInput>,
    keep_answer: bool,
) {
    // Reaped on app quit while it runs (see `ExecutorHandle::shutdown`).
    let _tracked = track_agent(&child);
    // Drain stderr concurrently so a useful message survives a non-zero exit.
    let stderr_task = tokio::spawn(async move {
        let mut buf = String::new();
        if let Some(mut err) = stderr {
            let _ = err.read_to_string(&mut buf).await;
        }
        buf
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut saw_terminal = false;
    let mut cancelled = false;
    // Disable the control branch once its channel closes, otherwise `next()`
    // returns `Ready(None)` forever and the select spins at 100% CPU.
    let mut ctl_open = true;
    // Holds an ExitPlanMode plan until its approve/reject verdict is known.
    let mut gate = PlanGate::default();
    // Holds each turn's result until the run ends: sessions (the only runs
    // with live input) post every turn's answer as it comes, other runs keep
    // the last.
    let mut limit = LimitWatch::default();
    let mut turns = TurnGate {
        join_turns: live.is_some(),
        keep_answer: keep_answer && live.is_none(),
        ..Default::default()
    };
    // When the executor last received an event: its idle watchdog counts from
    // here, so the held-result grace does too.
    let mut last_sent = Instant::now();
    // Which background tasks the run's end will have cut short.
    let mut tasks = TaskTracker::default();
    let mut exit_status = None;
    let mut timed_out = false;

    // When stdout last produced a line (for closing a stuck live stdin).
    let mut last_line = Instant::now();

    let forward = |line: &str,
                   gate: &mut PlanGate,
                   limit: &mut LimitWatch,
                   turns: &mut TurnGate,
                   tasks: &mut TaskTracker,
                   live: &mut Option<LiveInput>,
                   last_sent: &mut Instant| {
        gate.observe(line);
        // Window readings go straight out: they are billing telemetry, not
        // agent output, so they neither wait behind a held result nor count
        // as activity for the held-result grace (`last_sent`).
        if let Some(usage) = limit.observe(line) {
            let _ = evt_tx.unbounded_send(usage);
        }
        let mut events = parse_claude_line(line).unwrap_or_default();
        let was_running = tasks.has_running();
        tasks.observe(&events, turns.is_idle());
        let running = tasks.has_running();
        if let Some(l) = live.as_mut() {
            let seen = l.observe(line, &events, running);
            if let Some(note) = seen.note {
                *last_sent = Instant::now();
                let _ = evt_tx.unbounded_send(note);
            }
            if seen.cut {
                // The turn a send-now stopped to take the message: not a
                // failure (the request's `stopped` reply already said so).
                // Its cost stays, held with the next result.
                events.retain(|e| !matches!(e, AgentEvent::Error { .. }));
            }
            // The last background task ended while the agent sat between
            // turns with nothing in flight: let the process end.
            if was_running
                && !running
                && l.is_open()
                && l.pending == 0
                && turns.is_idle()
            {
                l.close();
            }
        }
        // A result read while a live message is still unechoed answers the
        // turn before it: the CLI takes the message as a next turn in this
        // process, so that answer must not be replaced by the next result.
        let late_message = live.as_ref().is_some_and(|l| l.pending > 0)
            && events.iter().any(|e| matches!(e, AgentEvent::Done { .. }));
        // Terminal events (Done/Error, and the PlanReady resolved against
        // them) are held until the end, so none pass here.
        let passed = turns.hold(events);
        if late_message {
            turns.expect_message_turn();
        }
        for evt in gate.gate(line, passed) {
            *last_sent = Instant::now();
            let _ = evt_tx.unbounded_send(evt);
        }
    };

    loop {
        let stdin_open = live.as_ref().is_some_and(LiveInput::is_open);
        let live_close_after = if live.as_ref().is_some_and(|l| l.pending > 0) {
            UNECHOED_CLOSE
        } else {
            LIVE_IDLE_CLOSE
        };
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    last_line = Instant::now();
                    forward(&line, &mut gate, &mut limit, &mut turns, &mut tasks, &mut live, &mut last_sent)
                }
                _ => break, // EOF or read error
            },
            status = child.wait(), if exit_status.is_none() => {
                exit_status = Some(status);
                // `claude` is gone; read what's left in the pipe, but don't wait
                // on a grandchild (a background task) that still holds it open.
                while let Ok(Ok(Some(line))) = timeout(EXIT_DRAIN, lines.next_line()).await {
                    forward(&line, &mut gate, &mut limit, &mut turns, &mut tasks, &mut live, &mut last_sent);
                }
                break;
            },
            _ = sleep_until(last_line + live_close_after), if stdin_open && turns.is_holding() => {
                // A written message's echo never came, or the background
                // task stdin stayed open for went quiet: stop waiting so the
                // process can end.
                if let Some(l) = live.as_mut() {
                    l.close();
                }
            },
            _ = sleep_until(last_sent + grace), if turns.is_holding() => {
                timed_out = true;
                break;
            },
            ctl = ctl_rx.next(), if ctl_open => match ctl {
                Some(RunControl::Cancel) | Some(RunControl::Interrupt) => {
                    cancelled = true;
                    break;
                }
                Some(RunControl::Message { text, now, accepted }) => {
                    let (ok, note) = match live.as_mut() {
                        Some(l) => l.send(&text, now).await,
                        None => (false, None),
                    };
                    if ok {
                        turns.message_sent();
                    }
                    let _ = accepted.send(ok);
                    if let Some(note) = note {
                        last_sent = Instant::now();
                        let _ = evt_tx.unbounded_send(note);
                    }
                }
                Some(RunControl::Answer { .. }) => { /* no question to answer mid-flight */ }
                None => ctl_open = false,
            },
        }
    }

    if exit_status.is_none() && (cancelled || timed_out) {
        kill_tree(&mut child).await;
    }
    if timed_out {
        let _ = evt_tx.unbounded_send(AgentEvent::Progress {
            text: format!(
                "No output for {} min since the agent's last turn; using that turn's result",
                grace.as_secs() / 60
            ),
        });
    }

    // End of run: release the final turn's result, resolving any held plan
    // against it; failing that, surface a plan still held by the gate (an
    // un-rejected plan whose run produced no trailing `result` line). A
    // cancelled run forwards neither.
    if !cancelled {
        // Before the result, so the session knows what was lost when it
        // settles the turn. A user's Stop cuts nothing off: they meant it.
        let cut = tasks.cut_off();
        if !cut.is_empty() {
            let _ = evt_tx.unbounded_send(AgentEvent::Task(TaskEvent::CutOff { ids: cut }));
        }
        if let Some(cost_usd) = turns.error_cost() {
            let _ = evt_tx.unbounded_send(AgentEvent::RunCost { cost_usd });
        }
        let tail = match turns.finish() {
            // `line` is only read for PlanReady tool ids; none arrive here.
            Some(evt) => gate.gate("", vec![limit.classify(evt)]),
            None => gate.finish().into_iter().collect(),
        };
        for evt in tail {
            saw_terminal = true;
            let _ = evt_tx.unbounded_send(evt);
        }
    }

    let status = match exit_status {
        Some(status) => status.ok(),
        None => child.wait().await.ok(),
    };
    // A grandchild may still hold stderr open too; don't wait on it for a run
    // that already has its answer.
    let stderr_text = if saw_terminal {
        stderr_task.abort();
        String::new()
    } else {
        stderr_task.await.unwrap_or_default()
    };

    if !saw_terminal && !cancelled {
        let code = status.and_then(|s| s.code()).unwrap_or(-1);
        let detail = stderr_text.trim();
        let message = if detail.is_empty() {
            format!("claude exited with code {code} before producing a result")
        } else {
            format!("claude failed (code {code}): {detail}")
        };
        let _ = evt_tx.unbounded_send(AgentEvent::Error { message });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::events::{PlanWindow, PlanWindowUsage};
    use crate::domain::model::{Effort, ModelSpec, Provider};
    use std::path::PathBuf;
    use uuid::Uuid;

    fn cfg(mode: RunMode) -> RunConfig {
        RunConfig {
            provider: Provider::Claude,
            project_dir: PathBuf::from("/repo"),
            spec: ModelSpec::new("opus", Effort::High),
            mode,
            session_id: Uuid::nil(),
            prompt: "do it".into(),
            extra_prompt: None,
            resume_session: None,
            attachments: Vec::new(),
            claude_auth: Default::default(),
            media_dir: None,
        }
    }

    fn pair(args: &[String], flag: &str) -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .map(|i| args[i + 1].clone())
    }

    #[test]
    fn session_runs_raise_the_cli_background_wait_ceiling() {
        let expected = vec![(
            "CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS",
            (24 * 60 * 60 * 1000 - 5 * 60 * 1000).to_string(),
        )];
        assert_eq!(cli_env(&cfg(RunMode::SessionFull)).set, expected);
        assert_eq!(cli_env(&cfg(RunMode::SessionReadOnly)).set, expected);
        assert!(cli_env(&cfg(RunMode::Implement)).set.is_empty());
        assert!(cli_env(&cfg(RunMode::Plan)).set.is_empty());
    }

    #[test]
    fn a_subscription_run_strips_inherited_api_credentials() {
        let env = cli_env(&cfg(RunMode::Implement));
        assert!(env.set.iter().all(|(k, _)| *k != "ANTHROPIC_API_KEY"));
        assert_eq!(
            env.remove,
            vec!["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
        );
    }

    #[test]
    fn an_api_key_run_sets_the_key_and_drops_what_would_outrank_it() {
        let mut c = cfg(RunMode::Implement);
        c.claude_auth = ClaudeAuth::ApiKey(crate::infra::secrets::SecretString::new("sk-test"));
        let env = cli_env(&c);
        assert_eq!(env.set, vec![("ANTHROPIC_API_KEY", "sk-test".to_string())]);
        assert_eq!(
            env.remove,
            vec!["ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"]
        );
        // Sessions keep their background-wait ceiling alongside the key.
        c.mode = RunMode::SessionFull;
        assert_eq!(cli_env(&c).set.len(), 2);
    }

    #[test]
    fn plan_args_are_read_only_without_fixed_session() {
        let args = build_args(&cfg(RunMode::Plan));
        assert_eq!(pair(&args, "--permission-mode").as_deref(), Some("plan"));
        assert_eq!(pair(&args, "--model").as_deref(), Some("opus"));
        assert_eq!(pair(&args, "--effort").as_deref(), Some("high"));
        // No fixed --session-id, so re-runs (Resume/Reject) don't collide.
        assert!(!args.contains(&"--session-id".to_string()));
        assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));
        assert_eq!(
            pair(&args, "--output-format").as_deref(),
            Some("stream-json")
        );
    }

    #[test]
    fn a_pinned_fable_5_1_id_is_forwarded_verbatim_with_its_effort_clamped() {
        // The CLI only resolves the bare aliases, so a pinned id must reach it
        // unrewritten.
        let mut c = cfg(RunMode::Implement);
        c.spec = ModelSpec::new("claude-fable-5-1", Effort::Max);
        let args = build_args(&c);
        assert_eq!(pair(&args, "--model").as_deref(), Some("claude-fable-5-1"));
        assert_eq!(pair(&args, "--effort").as_deref(), Some("max"));

        // Fable 5.1 has no `ultra` tier — clamp down rather than let the CLI
        // reject the flag.
        c.spec = ModelSpec::new("claude-fable-5-1", Effort::Ultra);
        assert_eq!(pair(&build_args(&c), "--effort").as_deref(), Some("max"));
    }

    #[test]
    fn question_args_are_read_only() {
        let args = build_args(&cfg(RunMode::Question));
        assert_eq!(pair(&args, "--permission-mode").as_deref(), Some("plan"));
        assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));
    }

    #[test]
    fn investigate_args_are_read_only() {
        // Investigations must never be able to edit: same read-only plan
        // permission mode as the other inspect-only phases.
        let args = build_args(&cfg(RunMode::Investigate));
        assert_eq!(pair(&args, "--permission-mode").as_deref(), Some("plan"));
        assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));
    }

    #[test]
    fn implement_args_skip_permissions() {
        let args = build_args(&cfg(RunMode::Implement));
        assert!(args.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(!args.contains(&"--permission-mode".to_string()));
    }

    #[test]
    fn resume_adds_resume_flag() {
        let mut c = cfg(RunMode::Implement);
        c.resume_session = Some("sess-123".into());
        let args = build_args(&c);
        assert!(args.windows(2).any(|w| w == ["--resume", "sess-123"]));
    }

    #[test]
    fn denies_background_orchestration_before_the_mode_flag() {
        for (mode, mode_flag) in [
            (RunMode::Plan, "--permission-mode"),
            (RunMode::Implement, "--dangerously-skip-permissions"),
        ] {
            let args = build_args(&cfg(mode));
            let di = args
                .iter()
                .position(|a| a == "--disallowedTools")
                .expect("--disallowedTools present");
            // The denied set rides as one comma-separated value (not variadic args).
            assert!(args[di + 1].contains("Agent"));
            assert!(args[di + 1].contains("ScheduleWakeup"));
            // Must precede the mode flag so the variadic option can't eat the prompt.
            let mf = args.iter().position(|a| a == mode_flag).unwrap();
            assert!(di < mf, "disallowedTools must come before {mode_flag}");
        }
    }

    #[test]
    fn sessions_allow_subagents_with_their_access_level() {
        for (mode, flag) in [
            (RunMode::SessionFull, "--dangerously-skip-permissions"),
            (RunMode::SessionReadOnly, "--permission-mode"),
        ] {
            let mut c = cfg(mode);
            c.resume_session = Some("sess-1".into());
            let args = build_args(&c);
            let denied = pair(&args, "--disallowedTools").unwrap();
            assert_eq!(denied, "ScheduleWakeup,Workflow");
            assert!(!denied.contains("Agent"));
            let di = args.iter().position(|a| a == "--disallowedTools").unwrap();
            let mf = args.iter().position(|a| a == flag).unwrap();
            assert!(di < mf);
            assert!(args.windows(2).any(|w| w == ["--resume", "sess-1"]));
            assert_eq!(args.last().map(String::as_str), Some("--"));
        }
        assert_eq!(
            pair(
                &build_args(&cfg(RunMode::SessionReadOnly)),
                "--permission-mode"
            )
            .as_deref(),
            Some("plan")
        );
    }

    #[test]
    fn sessions_take_stream_input_and_the_status_prompt_before_the_variadic_option() {
        for mode in [RunMode::SessionFull, RunMode::SessionReadOnly] {
            let args = build_args(&cfg(mode));
            assert_eq!(
                pair(&args, "--input-format").as_deref(),
                Some("stream-json")
            );
            assert!(args.contains(&"--replay-user-messages".to_string()));
            assert_eq!(
                pair(&args, "--append-system-prompt").as_deref(),
                Some(SESSION_STATUS_PROMPT)
            );
            let at = |flag: &str| args.iter().position(|a| a == flag).unwrap();
            assert!(at("--append-system-prompt") < at("--disallowedTools"));
            assert!(at("--input-format") < at("--disallowedTools"));
            assert!(at("--append-system-prompt") < at("--"));
        }
        // Card runs keep the prompt on argv and get no status instruction —
        // and no appended system prompt at all without a media folder.
        let args = build_args(&cfg(RunMode::Implement));
        assert!(!args.contains(&"--input-format".to_string()));
        assert!(!args.contains(&"--append-system-prompt".to_string()));
    }

    #[test]
    fn a_media_folder_adds_one_system_prompt_in_every_mode() {
        let dir = std::path::PathBuf::from("/data/media/card");
        for mode in [
            RunMode::Plan,
            RunMode::Implement,
            RunMode::ApplyFixes,
            RunMode::Review,
            RunMode::Triage,
            RunMode::Question,
            RunMode::Investigate,
            RunMode::SessionFull,
            RunMode::SessionReadOnly,
        ] {
            let mut c = cfg(mode);
            c.media_dir = Some(dir.clone());
            let args = build_args(&c);
            assert_eq!(
                args.iter()
                    .filter(|a| *a == "--append-system-prompt")
                    .count(),
                1,
                "{mode:?}"
            );
            let system = pair(&args, "--append-system-prompt").unwrap();
            assert_eq!(
                system,
                {
                    let media = media_instruction(&dir, mode.can_write());
                    if mode.is_session() {
                        format!("{SESSION_STATUS_PROMPT}\n\n{media}")
                    } else {
                        media
                    }
                },
                "{mode:?}"
            );
            assert_eq!(system.contains("/data/media/card"), mode.can_write());
            let at = |flag: &str| args.iter().position(|a| a == flag).unwrap();
            assert!(at("--append-system-prompt") < at("--disallowedTools"));
            assert_eq!(
                cli_env(&c)
                    .set
                    .iter()
                    .find(|(k, _)| *k == MEDIA_DIR_ENV)
                    .map(|(_, v)| v.as_str()),
                Some("/data/media/card")
            );
        }
    }

    /// The prompt is appended by `start`, so argv must end with `--`: a
    /// description opening on a markdown bullet would otherwise be parsed as a
    /// flag and the run would die at "unknown option '- ...'".
    #[test]
    fn every_mode_terminates_options_before_the_prompt() {
        for mode in [
            RunMode::Plan,
            RunMode::Implement,
            RunMode::ApplyFixes,
            RunMode::Review,
            RunMode::Triage,
            RunMode::Question,
            RunMode::Investigate,
            RunMode::SessionFull,
            RunMode::SessionReadOnly,
        ] {
            let args = build_args(&cfg(mode));
            assert_eq!(
                args.last().map(String::as_str),
                Some("--"),
                "{mode:?} must end with the option terminator"
            );
        }
        let mut c = cfg(RunMode::Implement);
        c.resume_session = Some("sess-123".into());
        assert_eq!(build_args(&c).last().map(String::as_str), Some("--"));
    }

    /// Drive a `TurnGate` + `PlanGate` over the raw lines of a run, returning the
    /// forwarded events — mirrors exactly what `pump` does per line and at EOF.
    fn drive_gate(lines: &[&str]) -> Vec<AgentEvent> {
        drive_gate_with(TurnGate::default(), lines)
    }

    fn drive_gate_with(mut turns: TurnGate, lines: &[&str]) -> Vec<AgentEvent> {
        let mut gate = PlanGate::default();
        let mut out = Vec::new();
        for line in lines {
            gate.observe(line);
            out.extend(gate.gate(line, turns.hold(parse_claude_line(line).unwrap())));
        }
        if let Some(cost_usd) = turns.error_cost() {
            out.push(AgentEvent::RunCost { cost_usd });
        }
        match turns.finish() {
            Some(evt) => out.extend(gate.gate("", vec![evt])),
            None => out.extend(gate.finish()),
        }
        out
    }

    fn kinds(events: &[AgentEvent]) -> Vec<&'static str> {
        events
            .iter()
            .map(|e| match e {
                AgentEvent::PlanReady { .. } => "plan",
                AgentEvent::Done { .. } => "done",
                AgentEvent::Error { .. } => "error",
                AgentEvent::Progress { .. } => "progress",
                _ => "other",
            })
            .collect()
    }

    fn resumed_notes(events: &[AgentEvent]) -> usize {
        events
            .iter()
            .filter(
                |e| matches!(e, AgentEvent::Progress { text } if text.contains("agent resumed")),
            )
            .count()
    }

    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s1"}"#;

    fn plans(events: &[AgentEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::PlanReady { plan } => Some(plan.clone()),
                _ => None,
            })
            .collect()
    }

    // A rejected ExitPlanMode: the buffered draft is dropped and the plan that
    // surfaces is the agent's real final result — the one carrying the questions.
    /// A `rate_limit_event` line as CLI 2.1.330 writes it (captured live,
    /// `status`/`overageStatus` varied per test).
    fn rate_limit_line(status: &str, overage: &str) -> String {
        format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"{status}","resetsAt":1795730400,"rateLimitType":"five_hour","utilization":1.0,"overageStatus":"{overage}","overageDisabledReason":"org_level_disabled","isUsingOverage":false}},"uuid":"u","session_id":"s"}}"#
        )
    }

    const LIMIT_RESULT: &str = r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"result":"You've hit your session limit · resets 3pm","total_cost_usd":0.0}"#;

    fn classify(lines: &[&str]) -> AgentEvent {
        let mut watch = LimitWatch::default();
        let mut last = None;
        for line in lines {
            watch.observe(line);
            for evt in parse_claude_line(line).unwrap() {
                if matches!(evt, AgentEvent::Done { .. } | AgentEvent::Error { .. }) {
                    last = Some(evt);
                }
            }
        }
        watch.classify(last.expect("a terminal event"))
    }

    #[test]
    fn rate_limit_events_report_the_plan_windows() {
        // `unifiedWindows` (every window): the per-model bucket is left out.
        let line = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1795730400,"rateLimitType":"seven_day","utilization":0.9,"unifiedWindows":{"five_hour":{"utilization":0.96,"resetsAt":1795700000,"status":"allowed_warning"},"seven_day":{"utilization":0.9,"resetsAt":1795730400},"seven_day_overage_included":{"utilization":1.0,"resetsAt":1795730400}}}}"#;
        let mut watch = LimitWatch::default();
        match watch.observe(line) {
            Some(AgentEvent::PlanUsage { windows }) => assert_eq!(
                windows,
                vec![
                    PlanWindowUsage {
                        window: PlanWindow::Session,
                        utilization: 0.96,
                        resets_at: Some(1_795_700_000),
                    },
                    PlanWindowUsage {
                        window: PlanWindow::Weekly,
                        utilization: 0.9,
                        resets_at: Some(1_795_730_400),
                    },
                ]
            ),
            other => panic!("expected PlanUsage, got {other:?}"),
        }
        // No `unifiedWindows`: the top-level reading of the limiting window.
        match watch.observe(&rate_limit_line("allowed_warning", "rejected")) {
            Some(AgentEvent::PlanUsage { windows }) => {
                assert_eq!(windows.len(), 1);
                assert_eq!(windows[0].window, PlanWindow::Session);
                assert_eq!(windows[0].utilization, 1.0);
            }
            other => panic!("expected PlanUsage, got {other:?}"),
        }
        // A per-model limit alone reports nothing; other lines neither.
        let opus = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","rateLimitType":"seven_day_opus","utilization":0.99}}"#;
        assert!(watch.observe(opus).is_none());
        assert!(watch.observe(LIMIT_RESULT).is_none());
    }

    #[test]
    fn a_rejected_plan_limit_turns_the_error_into_limit_reached() {
        let rejected = rate_limit_line("rejected", "rejected");
        match classify(&[&rejected, LIMIT_RESULT]) {
            AgentEvent::LimitReached { resets_at, message } => {
                assert_eq!(resets_at, Some(1_795_730_400));
                assert!(message.contains("session limit"));
            }
            other => panic!("expected LimitReached, got {other:?}"),
        }
        // Any error after the rejection counts, whatever its text.
        let generic = r#"{"type":"result","is_error":true,"result":"API Error"}"#;
        assert!(matches!(
            classify(&[&rejected, generic]),
            AgentEvent::LimitReached { .. }
        ));
    }

    #[test]
    fn paid_extra_usage_or_a_lifted_limit_is_not_a_block() {
        let generic = r#"{"type":"result","is_error":true,"result":"boom"}"#;
        for overage in ["allowed", "allowed_warning"] {
            let line = rate_limit_line("rejected", overage);
            assert!(matches!(
                classify(&[&line, generic]),
                AgentEvent::Error { .. }
            ));
        }
        // A warning alone, or a rejection a later `allowed` lifted, isn't one either.
        let warn = rate_limit_line("allowed_warning", "rejected");
        assert!(matches!(
            classify(&[&warn, generic]),
            AgentEvent::Error { .. }
        ));
        let rejected = rate_limit_line("rejected", "rejected");
        let allowed = rate_limit_line("allowed", "rejected");
        assert!(matches!(
            classify(&[&rejected, &allowed, generic]),
            AgentEvent::Error { .. }
        ));
    }

    #[test]
    fn a_per_model_refusal_carries_no_plan_reset() {
        // The CLI names the per-model bucket in `rateLimitType`: its reset
        // must not become the whole plan's block.
        let opus = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1796000000,"rateLimitType":"seven_day_opus","utilization":1.0,"overageStatus":"rejected"}}"#;
        let generic = r#"{"type":"result","is_error":true,"result":"API Error"}"#;
        match classify(&[opus, generic]) {
            AgentEvent::LimitReached { resets_at, .. } => assert_eq!(resets_at, None),
            other => panic!("expected LimitReached, got {other:?}"),
        }
        // A plan-wide refusal alongside it wins, with its own reset.
        let session = rate_limit_line("rejected", "rejected");
        match classify(&[opus, &session, generic]) {
            AgentEvent::LimitReached { resets_at, .. } => {
                assert_eq!(resets_at, Some(1_795_730_400))
            }
            other => panic!("expected LimitReached, got {other:?}"),
        }
    }

    #[test]
    fn only_the_same_window_lifts_a_rejection() {
        let rejected = rate_limit_line("rejected", "rejected");
        let generic = r#"{"type":"result","is_error":true,"result":"API Error"}"#;
        // A later event about another window leaves the session refusal be.
        let opus_ok = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1796000000,"rateLimitType":"seven_day_opus","utilization":0.2}}"#;
        let weekly_ok = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1796000000,"rateLimitType":"seven_day","utilization":0.4}}"#;
        match classify(&[&rejected, opus_ok, weekly_ok, generic]) {
            AgentEvent::LimitReached { resets_at, .. } => {
                assert_eq!(resets_at, Some(1_795_730_400))
            }
            other => panic!("expected LimitReached, got {other:?}"),
        }
    }

    #[test]
    fn a_usage_limit_429_counts_even_without_the_event() {
        match classify(&[LIMIT_RESULT]) {
            AgentEvent::LimitReached { resets_at, .. } => assert_eq!(resets_at, None),
            other => panic!("expected LimitReached, got {other:?}"),
        }
        // A 429 that doesn't read like a usage limit stays an error.
        let throttled = r#"{"type":"result","is_error":true,"api_error_status":429,"result":"Overloaded, try again"}"#;
        assert!(matches!(classify(&[throttled]), AgentEvent::Error { .. }));
    }

    #[test]
    fn a_successful_run_is_never_reclassified() {
        let rejected = rate_limit_line("rejected", "rejected");
        let ok = r#"{"type":"result","is_error":false,"result":"done","total_cost_usd":0.1}"#;
        assert!(matches!(
            classify(&[&rejected, ok]),
            AgentEvent::Done { .. }
        ));
    }

    #[test]
    fn plan_gate_prefers_final_result_when_exit_plan_rejected() {
        let events = drive_gate(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"ExitPlanMode","input":{"plan":"early draft — see questions below"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","is_error":true,"content":"rejected"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Full plan.\n```usine-questions\n[{\"question\":\"A?\"}]\n```","total_cost_usd":0.1}"#,
        ]);
        let plans = plans(&events);
        assert_eq!(plans.len(), 1, "exactly one plan should surface");
        assert!(
            plans[0].contains("usine-questions"),
            "surfaced plan must be the final result (with questions)"
        );
        assert!(
            !plans[0].contains("early draft"),
            "the pre-empted tool draft must not be surfaced"
        );
        // PlanReady is emitted *before* the terminal Done so the executor sees
        // AwaitingApproval before the Done lands.
        let kinds: Vec<_> = events
            .iter()
            .map(|e| match e {
                AgentEvent::PlanReady { .. } => "plan",
                AgentEvent::Done { .. } => "done",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, vec!["plan", "done"]);
    }

    // An approved (un-rejected) ExitPlanMode is trusted verbatim, not replaced by
    // the (possibly terse) trailing result.
    #[test]
    fn plan_gate_trusts_approved_exit_plan_draft() {
        let events = drive_gate(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"ExitPlanMode","input":{"plan":"the approved plan"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"User has approved your plan."}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"ok, starting","total_cost_usd":0.1}"#,
        ]);
        assert_eq!(plans(&events), vec!["the approved plan".to_string()]);
    }

    // A rejected ExitPlanMode whose run then produced no usable final text falls
    // back to the buffered draft rather than surfacing an empty plan.
    #[test]
    fn plan_gate_falls_back_to_draft_when_rejected_result_is_empty() {
        let events = drive_gate(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"ExitPlanMode","input":{"plan":"the draft plan"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","is_error":true,"content":"rejected"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"","total_cost_usd":0.1}"#,
        ]);
        assert_eq!(plans(&events), vec!["the draft plan".to_string()]);
    }

    // No ExitPlanMode: ordinary events pass through untouched.
    #[test]
    fn plan_gate_passes_through_runs_without_a_plan() {
        let events = drive_gate(&[
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.1}"#,
        ]);
        assert!(plans(&events).is_empty());
        assert!(matches!(events.last(), Some(AgentEvent::Done { .. })));
    }

    // A turn that ends waiting on background work is interim: the run's single
    // Done is the *last* result, with usage summed and the last cost.
    #[test]
    fn turn_gate_forwards_only_the_final_result() {
        let events = drive_gate(&[
            INIT,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Waiting for the app to come up…","total_cost_usd":0.5,"usage":{"input_tokens":10,"output_tokens":1}}"#,
            INIT,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"app is up, testing"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Waiting on the preview file.","total_cost_usd":0.8,"usage":{"input_tokens":20,"output_tokens":2}}"#,
            INIT,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Done.\n```usine-handoff\n{}\n```","total_cost_usd":1.2,"usage":{"input_tokens":30,"output_tokens":3}}"#,
        ]);
        let dones: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Done {
                    result,
                    cost_usd,
                    usage,
                } => Some((result.clone(), *cost_usd, *usage)),
                _ => None,
            })
            .collect();
        assert_eq!(dones.len(), 1, "exactly one Done per process");
        let (result, cost, usage) = &dones[0];
        assert!(
            result.contains("usine-handoff"),
            "Done must carry the final answer"
        );
        assert_eq!(*cost, 1.2);
        assert_eq!(
            *usage,
            Usage {
                input_tokens: 60,
                output_tokens: 6
            }
        );
        assert_eq!(kinds(&events).last(), Some(&"done"));
        // One note per resumption.
        assert_eq!(resumed_notes(&events), 2);
    }

    // The stream shape of the Monitor wake-up: hand-off first, then a resumed
    // turn whose result has no block. One Done, carrying the hand-off, with
    // usage summed and the last cumulative cost.
    #[test]
    fn turn_gate_releases_the_handoff_over_a_wakeup_acknowledgement() {
        let events = drive_gate_with(
            write_gate(),
            &[
                INIT,
                r#"{"type":"result","subtype":"success","is_error":false,"result":"Done.\n```usine-handoff\n{}\n```","total_cost_usd":1.0,"usage":{"input_tokens":30,"output_tokens":3}}"#,
                INIT,
                r#"{"type":"result","subtype":"success","is_error":false,"result":"My hand-off above still stands.","total_cost_usd":1.1,"usage":{"input_tokens":5,"output_tokens":1}}"#,
            ],
        );
        let dones: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Done {
                    result,
                    cost_usd,
                    usage,
                } => Some((result.clone(), *cost_usd, *usage)),
                _ => None,
            })
            .collect();
        assert_eq!(dones.len(), 1);
        let (result, cost, usage) = &dones[0];
        assert!(result.contains("usine-handoff"));
        assert_eq!(*cost, 1.1);
        assert_eq!(
            *usage,
            Usage {
                input_tokens: 35,
                output_tokens: 4
            }
        );
        assert_eq!(resumed_notes(&events), 1);
    }

    // The plan is resolved against the *final* result, even when the
    // ExitPlanMode rejection happened in an earlier turn.
    #[test]
    fn plan_gate_resolves_against_the_last_turn() {
        let events = drive_gate(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"ExitPlanMode","input":{"plan":"early draft"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","is_error":true,"content":"rejected"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Waiting on the build.","total_cost_usd":0.1}"#,
            INIT,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Full plan.\n```usine-questions\n[{\"question\":\"A?\"}]\n```","total_cost_usd":0.2}"#,
        ]);
        let plans = plans(&events);
        assert_eq!(plans.len(), 1);
        assert!(plans[0].contains("usine-questions"));
        let tail: Vec<_> = kinds(&events)
            .into_iter()
            .filter(|k| *k != "progress" && *k != "other")
            .collect();
        assert_eq!(tail, vec!["plan", "done"]);
    }

    // An interim failed turn followed by a successful one: the run succeeded.
    #[test]
    fn turn_gate_a_later_success_supersedes_an_interim_error() {
        let events = drive_gate(&[
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"tool blew up"}"#,
            INIT,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"recovered","total_cost_usd":0.3}"#,
        ]);
        let k = kinds(&events);
        assert!(!k.contains(&"error"));
        assert_eq!(k.iter().filter(|k| **k == "done").count(), 1);
    }

    // A failed run's cost is held with its error and released just before
    // it — never mid-stream, never as a resumption — and covers the earlier
    // turns (the CLI's figure is cumulative).
    #[test]
    fn turn_gate_releases_a_failed_runs_cost_before_its_error() {
        let events = drive_gate(&[
            INIT,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"first","total_cost_usd":0.1}"#,
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"boom","total_cost_usd":0.25}"#,
        ]);
        assert_eq!(resumed_notes(&events), 0);
        let tail: Vec<_> = events.iter().rev().take(2).collect();
        assert!(matches!(tail[0], AgentEvent::Error { .. }), "{events:?}");
        assert!(
            matches!(tail[1], AgentEvent::RunCost { cost_usd } if (*cost_usd - 0.25).abs() < 1e-9),
            "{events:?}"
        );
        // An error with no cost of its own still carries the earlier turn's.
        let events = drive_gate(&[
            INIT,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"first","total_cost_usd":0.1}"#,
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"boom"}"#,
        ]);
        assert!(events.iter().any(
            |e| matches!(e, AgentEvent::RunCost { cost_usd } if (*cost_usd - 0.1).abs() < 1e-9)
        ));
        // A run ending on a success sends none: `Done` carries the cost.
        let events = drive_gate(&[
            INIT,
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"x","total_cost_usd":0.2}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","total_cost_usd":0.3}"#,
        ]);
        assert!(!events
            .iter()
            .any(|e| matches!(e, AgentEvent::RunCost { .. })));
    }

    // A single-turn run gets no resumption note.
    #[test]
    fn turn_gate_single_turn_has_no_resumption_note() {
        let events = drive_gate(&[
            INIT,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.1}"#,
        ]);
        assert_eq!(resumed_notes(&events), 0);
        assert_eq!(kinds(&events), vec!["other", "progress", "done"]);
    }

    // A held result is only released by `finish`; a cancelled run never calls
    // it, so nothing terminal is forwarded mid-stream.
    #[test]
    fn turn_gate_holds_terminal_events_until_finish() {
        let mut turns = TurnGate::default();
        let line = r#"{"type":"result","subtype":"success","is_error":false,"result":"interim","total_cost_usd":0.1}"#;
        assert!(turns.hold(parse_claude_line(line).unwrap()).is_empty());
        assert!(matches!(turns.finish(), Some(AgentEvent::Done { .. })));
        assert!(turns.finish().is_none());
    }

    // A result read while a live message was unechoed answered the turn
    // before it: its answer goes out at once, the reply to the late message
    // follows as its own, and the agent picking that message up is not taken
    // for a background resumption.
    #[test]
    fn turn_gate_posts_a_result_read_before_a_late_live_message() {
        let mut turns = session_gate();
        let first = r#"{"type":"result","subtype":"success","is_error":false,"result":"main answer","total_cost_usd":0.1}"#;
        let next = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"on it"}]}}"#;
        let second = r#"{"type":"result","subtype":"success","is_error":false,"result":"steer reply","total_cost_usd":0.2}"#;
        let mut posted = replies(&turns.hold(parse_claude_line(first).unwrap()));
        turns.expect_message_turn();
        let passed = turns.hold(parse_claude_line(next).unwrap());
        assert_eq!(resumed_notes(&passed), 0);
        posted.extend(replies(&turns.hold(parse_claude_line(second).unwrap())));
        assert_eq!(posted, ["main answer", "steer reply"]);
        assert_eq!(finished_text(&mut turns), "");
    }

    fn result_line(text: &str, cost: f64) -> String {
        serde_json::json!({
            "type": "result", "subtype": "success", "is_error": false,
            "result": text, "total_cost_usd": cost,
            "usage": {"input_tokens": 10, "output_tokens": 5},
        })
        .to_string()
    }

    fn write_gate() -> TurnGate {
        TurnGate {
            keep_answer: true,
            ..Default::default()
        }
    }

    fn session_gate() -> TurnGate {
        TurnGate {
            join_turns: true,
            ..Default::default()
        }
    }

    fn finished_text(turns: &mut TurnGate) -> String {
        match turns.finish() {
            Some(AgentEvent::Done { result, .. }) => result,
            other => panic!("expected Done, got {other:?}"),
        }
    }

    /// The `TurnReply` texts among `events`.
    fn replies(events: &[AgentEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::TurnReply { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// Hold each line's events in a session gate, collecting the replies
    /// posted on the way.
    fn session_replies(turns: &mut TurnGate, lines: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for line in lines {
            out.extend(replies(&turns.hold(parse_claude_line(line).unwrap_or_default())));
        }
        out
    }

    // A session agent answered, then a background subagent woke it and it
    // answered again: each answer is posted as its turn ends, and the run's
    // end only carries the cost and usage.
    #[test]
    fn turn_gate_posts_each_turn_result_in_sessions() {
        let mut turns = session_gate();
        let first = turns.hold(parse_claude_line(&result_line("first answer", 0.1)).unwrap());
        assert_eq!(replies(&first), ["first answer"]);
        assert!(turns.is_holding(), "the run's end is still held");
        let back = turns.hold(vec![AgentEvent::Progress {
            text: "back".into(),
        }]);
        assert_eq!(resumed_notes(&back), 1);
        let second = turns.hold(parse_claude_line(&result_line("follow-up", 0.2)).unwrap());
        assert_eq!(replies(&second), ["follow-up"]);
        match turns.finish() {
            Some(AgentEvent::Done {
                result,
                usage,
                cost_usd,
            }) => {
                assert_eq!(result, "", "every answer already went out");
                assert_eq!(usage.input_tokens, 20, "usage summed over both turns");
                assert_eq!(cost_usd, 0.2, "cumulative cost: the last wins");
            }
            other => panic!("expected Done, got {other:?}"),
        }
    }

    // Card runs parse commit/handoff blocks from the final reply: last wins.
    #[test]
    fn turn_gate_last_result_wins_outside_sessions() {
        let mut turns = TurnGate::default();
        turns.hold(parse_claude_line(&result_line("first answer", 0.1)).unwrap());
        turns.hold(parse_claude_line(&result_line("follow-up", 0.2)).unwrap());
        assert_eq!(finished_text(&mut turns), "follow-up");
    }

    // The agent handed off, then a Monitor it left running reported and woke
    // it for a turn that only said "my hand-off above still stands": the run's
    // answer is the hand-off, not the acknowledgement.
    #[test]
    fn turn_gate_card_run_keeps_the_answer_over_a_blockless_wakeup() {
        let answer = "Done.\n```usine-commit\nfeat: x\n```\n```usine-handoff\n{\"v\":2,\"summary\":\"s\"}\n```";
        let mut turns = write_gate();
        turns.hold(parse_claude_line(&result_line(answer, 0.1)).unwrap());
        turns.hold(vec![AgentEvent::Progress {
            text: "back".into(),
        }]);
        turns
            .hold(parse_claude_line(&result_line("My hand-off above still stands.", 0.2)).unwrap());
        let result = finished_text(&mut turns);
        assert_eq!(result, answer);
        assert_eq!(
            crate::agent::commit::parse_commit_message(&result).as_deref(),
            Some("feat: x")
        );
        assert!(!crate::agent::handoff::handoff_from_reply(&result).is_empty());
    }

    // Read-only runs' blocks are optional: a plan whose first turn asked
    // questions and whose woken turn wrote a revised plan without any keeps
    // the revised plan, not the stale one.
    #[test]
    fn turn_gate_read_only_run_keeps_a_blockless_revised_answer() {
        let mut turns = TurnGate::default();
        turns.hold(
            parse_claude_line(&result_line(
                "Plan v1.\n```usine-questions\n[\"Which table?\"]\n```",
                0.1,
            ))
            .unwrap(),
        );
        turns.hold(parse_claude_line(&result_line("Plan v2, questions settled.", 0.2)).unwrap());
        assert_eq!(finished_text(&mut turns), "Plan v2, questions settled.");
    }

    // A later turn that carries blocks is a fresh answer: last wins.
    #[test]
    fn turn_gate_card_run_later_blocks_win() {
        let mut turns = write_gate();
        turns.hold(
            parse_claude_line(&result_line("A.\n```usine-commit\nfeat: a\n```", 0.1)).unwrap(),
        );
        turns.hold(
            parse_claude_line(&result_line("B.\n```usine-commit\nfeat: b\n```", 0.2)).unwrap(),
        );
        assert_eq!(
            finished_text(&mut turns),
            "B.\n```usine-commit\nfeat: b\n```"
        );
    }

    // The no-work block must stay trailing, so the earlier answer is released
    // as is rather than joined with the acknowledgement.
    #[test]
    fn turn_gate_card_run_no_work_stays_trailing() {
        let answer = "Nothing to do.\n```usine-no-work\n{\"v\":1,\"kind\":\"already_done\",\"explanation\":\"x\"}\n```";
        let mut turns = write_gate();
        turns.hold(parse_claude_line(&result_line(answer, 0.1)).unwrap());
        turns.hold(parse_claude_line(&result_line("Still stands.", 0.2)).unwrap());
        let result = finished_text(&mut turns);
        assert!(crate::agent::no_work::parse_no_work(&result).is_some());
    }

    // A failed final turn stays a failure even after an earlier answer.
    #[test]
    fn turn_gate_card_run_final_error_is_kept() {
        let mut turns = write_gate();
        turns.hold(
            parse_claude_line(&result_line("A.\n```usine-commit\nfeat: a\n```", 0.1)).unwrap(),
        );
        turns.hold(vec![AgentEvent::Error {
            message: "boom".into(),
        }]);
        assert!(matches!(turns.finish(), Some(AgentEvent::Error { .. })));
    }

    #[test]
    fn turn_gate_skips_empty_and_repeated_turn_results() {
        let mut turns = session_gate();
        let posted = session_replies(
            &mut turns,
            &[result_line("  ", 0.1), result_line("answer", 0.2)],
        );
        assert_eq!(posted, ["answer"]);

        let mut turns = session_gate();
        let posted = session_replies(
            &mut turns,
            &[result_line("answer", 0.1), result_line("answer\n", 0.2)],
        );
        assert_eq!(posted, ["answer"]);

        let mut turns = session_gate();
        let posted = session_replies(
            &mut turns,
            &[result_line("answer", 0.1), result_line("", 0.2)],
        );
        assert_eq!(posted, ["answer"]);
        assert_eq!(finished_text(&mut turns), "");
    }

    // An answer to a live message is posted even when it repeats an earlier
    // reply word for word; a repeat within the same exchange still isn't.
    #[test]
    fn turn_gate_posts_a_repeated_answer_to_a_new_message() {
        let mut turns = session_gate();
        let mut posted = session_replies(&mut turns, &[result_line("Done.", 0.1)]);
        turns.message_sent();
        posted.extend(session_replies(
            &mut turns,
            &[result_line("Done.", 0.2), result_line("Done.", 0.3)],
        ));
        assert_eq!(posted, ["Done.", "Done."]);

        let mut turns = session_gate();
        let mut posted = session_replies(&mut turns, &[result_line("OK", 0.1)]);
        turns.expect_message_turn();
        posted.extend(session_replies(&mut turns, &[result_line("OK", 0.2)]));
        assert_eq!(posted, ["OK", "OK"]);
    }

    // A turn that only posted a status line isn't an answer worth posting.
    #[test]
    fn turn_gate_skips_status_only_turn_results() {
        let mut turns = session_gate();
        let posted = session_replies(
            &mut turns,
            &[
                result_line("usine-status: waiting", 0.1),
                result_line("real answer", 0.2),
            ],
        );
        assert_eq!(posted, ["real answer"]);
    }

    // After a late live message, the agent picking it up isn't announced as
    // resuming after background work; a later background wake still is.
    #[test]
    fn turn_gate_message_turn_is_not_a_background_resume() {
        let mut turns = session_gate();
        let mut posted =
            replies(&turns.hold(parse_claude_line(&result_line("main answer", 0.1)).unwrap()));
        turns.expect_message_turn();
        let pickup = turns.hold(vec![AgentEvent::Progress {
            text: "on it".into(),
        }]);
        assert_eq!(resumed_notes(&pickup), 0);
        posted.extend(replies(
            &turns.hold(parse_claude_line(&result_line("steer reply", 0.2)).unwrap()),
        ));
        let wake = turns.hold(vec![AgentEvent::Progress {
            text: "back".into(),
        }]);
        assert_eq!(resumed_notes(&wake), 1);
        posted.extend(replies(
            &turns.hold(parse_claude_line(&result_line("subagent report", 0.3)).unwrap()),
        ));
        assert_eq!(posted, ["main answer", "steer reply", "subagent report"]);
        assert_eq!(finished_text(&mut turns), "");
    }

    // Card runs never post per-turn replies.
    #[test]
    fn turn_gate_card_runs_post_no_turn_replies() {
        let mut turns = TurnGate::default();
        let posted = session_replies(
            &mut turns,
            &[result_line("first", 0.1), result_line("second", 0.2)],
        );
        assert!(posted.is_empty());
        assert_eq!(finished_text(&mut turns), "second");
    }

    // The recorded two-result run: a session posts the interim turn, then the
    // real answer.
    #[test]
    fn turn_gate_posts_the_fixture_turns_in_sessions() {
        let text = std::fs::read_to_string(fixture_path("claude_task_events.ndjson")).unwrap();
        let mut turns = session_gate();
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        let posted = session_replies(&mut turns, &lines);
        assert_eq!(posted.len(), 2, "{posted:?}");
        assert!(posted[1].starts_with("DONE"), "{posted:?}");
        assert_eq!(finished_text(&mut turns), "");
    }

    const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"final answer","total_cost_usd":0.1}"#;

    /// Run `pump_with_grace` over a `sh -c script` child and collect what it
    /// forwards, failing if the run doesn't end within `limit`.
    async fn pump_script(script: &str, grace: Duration, limit: Duration) -> Vec<AgentEvent> {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take();
        let (evt_tx, evt_rx) = mpsc::unbounded();
        let (_ctl_tx, ctl_rx) = mpsc::unbounded();
        timeout(
            limit,
            pump(child, stdout, stderr, evt_tx, ctl_rx, grace, None, false),
        )
        .await
        .expect("run should have ended");
        evt_rx.collect().await
    }

    const REPLAY_PROMPT: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"do it"}]},"isReplay":true}"#;
    const REPLAY_STEER: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"also this"}]},"isReplay":true}"#;

    /// Start a session-style run over a fake `claude` (`sh -c script`) whose
    /// stdin is piped and already carries the prompt, as `start` does.
    async fn live_script(
        script: &str,
    ) -> (
        tokio::task::JoinHandle<()>,
        mpsc::UnboundedSender<RunControl>,
        mpsc::UnboundedReceiver<AgentEvent>,
    ) {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let live = LiveInput::open(child.stdin.take().unwrap(), "do it")
            .await
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take();
        let (evt_tx, evt_rx) = mpsc::unbounded();
        let (ctl_tx, ctl_rx) = mpsc::unbounded();
        let task = tokio::spawn(pump(
            child,
            stdout,
            stderr,
            evt_tx,
            ctl_rx,
            Duration::from_secs(60),
            Some(live),
            false,
        ));
        (task, ctl_tx, evt_rx)
    }

    async fn message(ctl: &mpsc::UnboundedSender<RunControl>, text: &str) -> bool {
        send_message(ctl, text, false).await
    }

    async fn send_message(ctl: &mpsc::UnboundedSender<RunControl>, text: &str, now: bool) -> bool {
        let (tx, rx) = futures::channel::oneshot::channel();
        ctl.unbounded_send(RunControl::Message {
            text: text.into(),
            now,
            accepted: tx,
        })
        .unwrap();
        rx.await.unwrap_or(false)
    }

    const INIT_SEND_NOW: &str = r#"{"type":"system","subtype":"init","session_id":"s1","capabilities":["interrupt_send_now_v1"]}"#;
    const INIT_PLAIN: &str = r#"{"type":"system","subtype":"init","session_id":"s1"}"#;
    const REPLY_DELIVERING: &str = r#"{"type":"control_response","response":{"subtype":"success","request_id":"usine-send-now-1","response":{"send_now":"delivering"}}}"#;
    const REPLY_STOPPED: &str = r#"{"type":"control_response","response":{"subtype":"success","request_id":"usine-send-now-1","response":{"send_now":"stopped"}}}"#;
    const ERROR_RESULT: &str = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"aborted","total_cost_usd":0.05}"#;
    const TASK_START: &str = r#"{"type":"system","subtype":"task_started","task_id":"t1","description":"bg","is_backgrounded":true,"task_type":"local_agent"}"#;
    const TASK_END: &str = r#"{"type":"system","subtype":"task_notification","task_id":"t1","status":"completed","summary":"bg"}"#;
    const INTERIM: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"waiting on the subagent","total_cost_usd":0.05}"#;

    fn notes(events: &[AgentEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Progress { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    // A CLI that advertises send-now gets the interrupt request right after
    // the message (the fake checks the second line), and its `delivering`
    // reply is shown.
    #[tokio::test]
    async fn send_now_writes_the_interrupt_request_after_the_message() {
        let script = format!(
            "echo '{INIT_SEND_NOW}'; read p; echo '{REPLAY_PROMPT}'; read m; read c; \
             case \"$c\" in *'\"subtype\":\"interrupt\"'*'\"send_now\":true'*|*'\"send_now\":true'*'\"subtype\":\"interrupt\"'*) \
               echo '{REPLY_DELIVERING}'; echo '{REPLAY_STEER}'; echo '{RESULT}';; \
               *) echo '{ERROR_RESULT}';; esac; cat >/dev/null"
        );
        let (task, ctl, events) = live_script(&script).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(send_message(&ctl, "also this", true).await);
        timeout(Duration::from_secs(10), task).await.unwrap().unwrap();
        let events: Vec<AgentEvent> = events.collect().await;
        assert!(final_done(&events), "{:?}", kinds(&events));
        let notes = notes(&events);
        assert!(
            notes.iter().any(|n| n.starts_with("⚡ moving the running step")),
            "{notes:?}"
        );
        assert!(notes.contains(&"↪ picked up: also this"), "{notes:?}");
    }

    // Without the capability no request is written (anything after the
    // message would fail the fake's run), and the user is told the message
    // waits for the next step.
    #[tokio::test]
    async fn send_now_falls_back_to_the_next_step_without_the_capability() {
        let script = format!(
            "echo '{INIT_PLAIN}'; read p; echo '{REPLAY_PROMPT}'; read m; echo '{REPLAY_STEER}'; \
             echo '{RESULT}'; rest=$(cat); [ -n \"$rest\" ] && echo '{ERROR_RESULT}'; exit 0"
        );
        let (task, ctl, events) = live_script(&script).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(send_message(&ctl, "also this", true).await);
        timeout(Duration::from_secs(10), task).await.unwrap().unwrap();
        let events: Vec<AgentEvent> = events.collect().await;
        assert!(final_done(&events), "{:?}", kinds(&events));
        assert!(
            notes(&events).iter().any(|n| n.contains("can't push a message in early")),
            "{:?}",
            notes(&events)
        );
    }

    // When send-now stops the turn, that turn's error result isn't the run
    // failing, nor the end of the turn's input: stdin stays open (a second
    // message still goes live) and the message's own answer ends the run.
    #[tokio::test]
    async fn a_turn_stopped_by_send_now_does_not_fail_the_run() {
        let script = format!(
            "echo '{INIT_SEND_NOW}'; read p; echo '{REPLAY_PROMPT}'; read m; read c; \
             echo '{REPLY_STOPPED}'; echo '{REPLAY_STEER}'; echo '{ERROR_RESULT}'; \
             read m2; echo '{REPLAY_STEER}'; echo '{RESULT}'; cat >/dev/null"
        );
        let (task, ctl, events) = live_script(&script).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(send_message(&ctl, "also this", true).await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(message(&ctl, "and this").await, "stdin closed at the stopped turn");
        timeout(Duration::from_secs(10), task)
            .await
            .expect("stdin should close at the message's result")
            .unwrap();
        let events: Vec<AgentEvent> = events.collect().await;
        assert!(final_done(&events), "{:?}", kinds(&events));
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })));
        assert!(notes(&events).contains(&"⚡ turn stopped to take your message"));
    }

    // A `delivering` push is settled once its message is echoed: the turn
    // went on, so its later error result is a real failure — reported, and
    // stdin closes so the process ends instead of waiting for input.
    #[tokio::test]
    async fn an_error_after_a_delivered_send_now_still_fails_the_run() {
        let script = format!(
            "echo '{INIT_SEND_NOW}'; read p; echo '{REPLAY_PROMPT}'; read m; read c; \
             echo '{REPLY_DELIVERING}'; echo '{REPLAY_STEER}'; echo '{ERROR_RESULT}'; cat >/dev/null"
        );
        let (task, ctl, events) = live_script(&script).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(send_message(&ctl, "also this", true).await);
        timeout(Duration::from_secs(10), task)
            .await
            .expect("stdin should close at the failed turn's result")
            .unwrap();
        let events: Vec<AgentEvent> = events.collect().await;
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::Error { .. })),
            "{:?}",
            kinds(&events)
        );
    }

    // A result with a background task still running leaves stdin open, so a
    // message still goes live; it closes once the task and the turn are done.
    #[tokio::test]
    async fn stdin_stays_open_while_a_background_task_runs() {
        let script = format!(
            "read p; echo '{REPLAY_PROMPT}'; echo '{TASK_START}'; echo '{INTERIM}'; \
             read m; echo '{REPLAY_STEER}'; echo '{TASK_END}'; echo '{RESULT}'; cat >/dev/null"
        );
        let (task, ctl, events) = live_script(&script).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(message(&ctl, "also this").await);
        timeout(Duration::from_secs(10), task)
            .await
            .expect("stdin should close once the task and the turn ended")
            .unwrap();
        let events: Vec<AgentEvent> = events.collect().await;
        assert!(
            replies(&events).last().is_some_and(|r| r == "final answer"),
            "{:?}",
            kinds(&events)
        );
        assert!(
            matches!(events.last(), Some(AgentEvent::Done { result, .. }) if result.is_empty()),
            "{:?}",
            kinds(&events)
        );
    }

    // The task ending while the agent sits idle after its result closes
    // stdin on its own, so the process can exit.
    #[tokio::test]
    async fn stdin_closes_when_the_last_background_task_ends() {
        let script = format!(
            "read p; echo '{REPLAY_PROMPT}'; echo '{TASK_START}'; echo '{RESULT}'; \
             sleep 0.3; echo '{TASK_END}'; cat >/dev/null"
        );
        let (task, _ctl, events) = live_script(&script).await;
        timeout(Duration::from_secs(10), task)
            .await
            .expect("stdin should close when the task ends")
            .unwrap();
        let events: Vec<AgentEvent> = events.collect().await;
        assert!(final_done(&events), "{:?}", kinds(&events));
    }

    // A live message is written while stdin is open, its echo is noted, and
    // the turn's result then closes stdin — which is what lets the CLI exit
    // (the fake waits on `cat` for EOF).
    #[tokio::test]
    async fn pump_writes_live_messages_and_closes_stdin_at_the_result() {
        let script = format!(
            "read p; echo '{REPLAY_PROMPT}'; read m; echo '{REPLAY_STEER}'; \
             echo '{RESULT}'; cat >/dev/null; exit 0"
        );
        let (task, ctl, events) = live_script(&script).await;
        assert!(message(&ctl, "also this").await);
        timeout(Duration::from_secs(10), task)
            .await
            .expect("stdin should close at the result so the run ends")
            .unwrap();
        let events: Vec<AgentEvent> = events.collect().await;
        assert!(final_done(&events), "{:?}", kinds(&events));
        let picked: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Progress { text } if text.starts_with("↪ picked up") => Some(text),
                _ => None,
            })
            .collect();
        // The turn's own prompt is echoed too, but only the live message is noted.
        assert_eq!(picked, vec!["↪ picked up: also this"]);
    }

    // Once the result closed stdin, a later message is refused (the caller
    // queues it), even though the process is still finishing up.
    #[tokio::test]
    async fn pump_refuses_live_messages_once_stdin_is_closed() {
        let script =
            format!("read p; echo '{REPLAY_PROMPT}'; echo '{RESULT}'; cat >/dev/null; sleep 1");
        let (task, ctl, events) = live_script(&script).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!message(&ctl, "too late").await);
        timeout(Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap();
        let events: Vec<AgentEvent> = events.collect().await;
        assert!(final_done(&events), "{:?}", kinds(&events));
    }

    // Non-session runs have no stdin to write to.
    #[tokio::test]
    async fn pump_refuses_live_messages_without_live_input() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("sleep 1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (evt_tx, _evt_rx) = mpsc::unbounded();
        let (ctl_tx, ctl_rx) = mpsc::unbounded();
        let task = tokio::spawn(pump(
            child,
            stdout,
            None,
            evt_tx,
            ctl_rx,
            Duration::from_secs(60),
            None,
            false,
        ));
        assert!(!message(&ctl_tx, "hi").await);
        ctl_tx.unbounded_send(RunControl::Cancel).unwrap();
        task.await.unwrap();
    }

    /// The run ended on "final answer": a card run's `Done` carries it, a
    /// session's came as its last `TurnReply`, ahead of an empty `Done`.
    fn final_done(events: &[AgentEvent]) -> bool {
        match events.last() {
            Some(AgentEvent::Done { result, .. }) if result.is_empty() => {
                replies(events).last().is_some_and(|r| r == "final answer")
            }
            Some(AgentEvent::Done { result, .. }) => result == "final answer",
            _ => false,
        }
    }

    // `claude` exited but a background grandchild still holds stdout: the run
    // ends at the process exit with its result, not at a never-coming EOF.
    #[tokio::test]
    async fn pump_ends_when_claude_exits_even_if_a_grandchild_holds_stdout() {
        let script = format!("echo '{RESULT}'; sleep 30 & exit 0");
        let events = pump_script(&script, Duration::from_secs(60), Duration::from_secs(10)).await;
        assert!(final_done(&events), "{:?}", kinds(&events));
    }

    // A held result and then silence: after the grace the result is released
    // rather than left for the executor's watchdog to fail the run.
    #[tokio::test]
    async fn pump_releases_a_held_result_after_the_quiet_grace() {
        let script = format!("echo '{RESULT}'; exec sleep 30");
        let events =
            pump_script(&script, Duration::from_millis(300), Duration::from_secs(10)).await;
        assert!(final_done(&events), "{:?}", kinds(&events));
        assert!(events.iter().any(
            |e| matches!(e, AgentEvent::Progress { text } if text.contains("using that turn's result"))
        ));
    }

    // The grace only runs while a result is held: a slow first turn isn't cut
    // short.
    #[tokio::test]
    async fn pump_grace_does_not_apply_before_any_result() {
        let script = format!("sleep 1; echo '{RESULT}'");
        let events =
            pump_script(&script, Duration::from_millis(100), Duration::from_secs(10)).await;
        assert!(final_done(&events), "{:?}", kinds(&events));
    }

    fn fixture_path(name: &str) -> String {
        format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
    }

    fn cut_offs(events: &[AgentEvent]) -> Vec<Vec<String>> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Task(TaskEvent::CutOff { ids }) => Some(ids.clone()),
                _ => None,
            })
            .collect()
    }

    // The live capture of a subagent that backgrounded its own command and
    // ended its turn: the CLI killed the command after the parent's last
    // result. The run reports it cut off, just before its result, and the
    // subagents' task lines never pass for the parent resuming.
    #[tokio::test]
    async fn a_subagents_command_killed_at_exit_is_cut_off() {
        let script = format!("cat '{}'", fixture_path("claude_task_cutoff.ndjson"));
        let events = pump_script(&script, Duration::from_secs(5), Duration::from_secs(10)).await;
        assert_eq!(cut_offs(&events), vec![vec!["b64qntfst".to_string()]]);
        let n = events.len();
        assert!(matches!(
            &events[n - 2],
            AgentEvent::Task(TaskEvent::CutOff { .. })
        ));
        assert!(matches!(&events[n - 1], AgentEvent::Done { .. }));
        assert_eq!(resumed_notes(&events), 0);
    }

    #[tokio::test]
    async fn a_run_whose_tasks_all_finished_cuts_nothing_off() {
        let script = format!("cat '{}'", fixture_path("claude_task_events.ndjson"));
        let events = pump_script(&script, Duration::from_secs(5), Duration::from_secs(10)).await;
        assert!(cut_offs(&events).is_empty());
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Task(_))));
        assert!(
            matches!(events.last(), Some(AgentEvent::Done { result, .. }) if result.starts_with("DONE"))
        );
    }

    fn task_started(id: &str, parent: Option<&str>) -> AgentEvent {
        AgentEvent::Task(TaskEvent::Started {
            id: id.into(),
            parent: parent.map(str::to_string),
            kind: if parent.is_some() {
                crate::domain::session::BgTaskKind::Command
            } else {
                crate::domain::session::BgTaskKind::Agent
            },
            description: id.into(),
            subagent_type: None,
            backgrounded: true,
        })
    }

    fn task_status(id: &str, status: BgTaskStatus, reason: Option<&str>) -> AgentEvent {
        AgentEvent::Task(TaskEvent::Status {
            id: id.into(),
            status,
            reason: reason.map(str::to_string),
            summary: None,
            tool_uses: None,
        })
    }

    #[test]
    fn task_tracker_cut_off_rules() {
        let mut t = TaskTracker::default();
        // Mid-turn, while the parent works.
        t.observe(
            &[
                task_started("live", None),
                task_started("timed-out", None),
                task_started("done", None),
                task_started("own-cmd", Some("done")),
                task_started("killed-on-purpose", None),
                task_started("busy", None),
                task_started("busy-cmd", Some("busy")),
            ],
            false,
        );
        t.observe(
            &[
                task_status("killed-on-purpose", BgTaskStatus::Stopped, None),
                task_status("done", BgTaskStatus::Completed, None),
                task_status("timed-out", BgTaskStatus::Stopped, Some("deadline")),
                // Its owner still works: the subagent stopped it itself.
                task_status("busy-cmd", BgTaskStatus::Stopped, None),
                task_status("busy", BgTaskStatus::Completed, None),
            ],
            false,
        );
        // Its owner already ended: the CLI killed it.
        t.observe(
            &[task_status("own-cmd", BgTaskStatus::Stopped, None)],
            false,
        );
        assert_eq!(t.cut_off(), vec!["live", "timed-out", "own-cmd"]);

        // A top-level task stopped while the parent sits between turns was
        // the CLI; a subagent stopping its own command then was deliberate.
        let mut idle = TaskTracker::default();
        idle.observe(
            &[
                task_started("a", None),
                task_started("worker", None),
                task_started("dev-server", Some("worker")),
            ],
            false,
        );
        idle.observe(
            &[
                task_status("a", BgTaskStatus::Stopped, None),
                task_status("dev-server", BgTaskStatus::Stopped, None),
                task_status("worker", BgTaskStatus::Completed, None),
            ],
            true,
        );
        assert_eq!(idle.cut_off(), vec!["a"]);
    }

    #[test]
    fn turn_gate_task_events_are_not_a_resumption() {
        let mut turns = TurnGate::default();
        let line = r#"{"type":"result","subtype":"success","is_error":false,"result":"waiting on the agent","total_cost_usd":0.1}"#;
        turns.hold(parse_claude_line(line).unwrap());
        assert!(turns.is_idle());
        let out = turns.hold(vec![task_started("a", None)]);
        assert_eq!(out.len(), 1, "passed through, no note");
        assert!(turns.is_idle(), "the parent still waits");
        let out = turns.hold(vec![AgentEvent::Progress {
            text: "back".into(),
        }]);
        assert_eq!(out.len(), 2, "a real resumption is announced");
        assert!(!turns.is_idle());
    }
}

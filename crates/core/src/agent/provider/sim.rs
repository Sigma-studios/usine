//! A simulated provider used in Phase A so the whole board — interventions,
//! plan approval, implementing, fixes — is fully navigable without spawning a
//! real agent. It exercises the exact same executor code path the real
//! providers will use.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures::channel::mpsc;
use futures::StreamExt;

use crate::agent::events::{AgentEvent, RunControl};
use crate::agent::usage::{ProviderUsage, RateLimitWindow, UsageSnapshot};
use crate::domain::model::{Provider, Usage};
use crate::domain::session::{BgTaskKind, BgTaskStatus, TaskEvent};
use crate::error::Result;

use super::{AgentProvider, ProviderFactory, RunConfig, RunHandle, RunMode, UsageSource};

const SAMPLE_PLAN: &str = "\
## Plan

1. Add the new module and wire it into the app.
2. Implement the core logic with unit tests.
3. Update the docs and changelog.

_Estimated: ~120 lines across 4 files._

```usine-questions
[
  {\"question\": \"Which storage backend should this use?\", \"options\": [\"SQLite\", \"In-memory\", \"Postgres\"]},
  {\"question\": \"Should the feature be on by default?\", \"options\": [\"Yes\", \"No, behind a flag\"]}
]
```

```usine-plan
{\"v\": 1,
 \"tldr\": [\"Add the module behind a flag\", \"Adapt at the boundary so no call site moves\"],
 \"steps\": [
   {\"title\": \"Add the new module\", \"detail\": \"Setup, teardown and one public entry point.\", \"files\": [\"crates/core/src/newmod.rs\"]},
   {\"title\": \"Wire it into the app\", \"detail\": \"Behind the flag, at startup.\", \"files\": [\"crates/app/src/main.rs\"]},
   {\"title\": \"Cover it with tests\", \"detail\": \"Setup runs once; old records still load.\", \"files\": [\"crates/core/tests/newmod.rs\"]}
 ],
 \"files\": [\"crates/core/src/newmod.rs\", \"crates/app/src/main.rs\", \"crates/core/tests/newmod.rs\", \"README.md\"],
 \"verification\": [\"cargo test -p usine-core\", \"Launch the app and create a card\"],
 \"risks\": [\"The flag's default changes behaviour for existing installs.\"]}
```";

pub struct SimProvider {
    provider: Provider,
}

impl SimProvider {
    pub fn new(provider: Provider) -> Self {
        SimProvider { provider }
    }
}

#[async_trait::async_trait]
impl AgentProvider for SimProvider {
    fn provider(&self) -> Provider {
        self.provider
    }

    /// The simulator keeps its task alive and answers questions over the control
    /// channel, so it's interactive (unlike the one-shot real CLIs).
    fn interactive(&self) -> bool {
        true
    }

    async fn start(&self, cfg: RunConfig) -> Result<RunHandle> {
        let (evt_tx, evt_rx) = mpsc::unbounded::<AgentEvent>();
        let (ctl_tx, ctl_rx) = mpsc::unbounded::<RunControl>();
        let session = if cfg.mode.is_session() {
            // A CLI-style session id, so the executor's resume bookkeeping
            // looks the same as with a real provider.
            format!("sim-session-{}", &cfg.session_id.simple().to_string()[..8])
        } else {
            cfg.session_id.to_string()
        };
        let costs_for = session.clone();
        tokio::spawn(simulate(cfg, session, evt_tx, ctl_rx));
        Ok(RunHandle {
            events: evt_rx
                .map(move |evt| session_total_cost(&costs_for, evt))
                .boxed(),
            control: ctl_tx,
        })
    }
}

/// Each simulated session's spend so far, across its runs.
static SESSION_COSTS: LazyLock<Mutex<HashMap<String, f64>>> = LazyLock::new(Default::default);

/// Report a `Done`'s cost the way the real CLI's `total_cost_usd` does: as the
/// session's running total (the CLI restores it on `--resume`), so the
/// executor's API-credit counter sees the same figures in a demo.
fn session_total_cost(session: &str, evt: AgentEvent) -> AgentEvent {
    match evt {
        AgentEvent::Done {
            result,
            cost_usd,
            usage,
        } => {
            let mut costs = SESSION_COSTS.lock().unwrap_or_else(|e| e.into_inner());
            let total = costs.entry(session.to_string()).or_insert(0.0);
            *total += cost_usd;
            AgentEvent::Done {
                result,
                cost_usd: *total,
                usage,
            }
        }
        other => other,
    }
}

async fn simulate(
    cfg: RunConfig,
    session: String,
    evt_tx: mpsc::UnboundedSender<AgentEvent>,
    mut ctl_rx: mpsc::UnboundedReceiver<RunControl>,
) {
    macro_rules! emit {
        ($e:expr) => {
            let _ = evt_tx.unbounded_send($e);
        };
    }
    macro_rules! pause {
        ($ms:expr) => {
            tokio::time::sleep(Duration::from_millis($ms)).await;
        };
    }

    emit!(AgentEvent::Started {
        session_id: session
    });

    // `[near-limit]` in the task: a plan-billed Claude run reports the plan's
    // session window 96% used (resetting in 2h), the way the real CLI's
    // `rate_limit_event` `unifiedWindows` do, then carries on normally: the
    // padding moves the next runs onto API credits while this one finishes.
    if cfg.full_prompt().contains("[near-limit]")
        && cfg.provider == Provider::Claude
        && !cfg.claude_auth.is_api_key()
    {
        emit!(AgentEvent::PlanUsage {
            windows: vec![crate::agent::events::PlanWindowUsage {
                window: crate::agent::events::PlanWindow::Session,
                utilization: 0.96,
                resets_at: Some(crate::agent::usage::now_secs() + 2 * 60 * 60),
            }],
        });
    }

    // `[limit]` in the task: a plan-billed Claude run is cut off by the plan's
    // usage limit (resetting in 2h), the way the real CLI's `rate_limit_event`
    // + error result surface. The run continued on API credits goes through.
    if cfg.full_prompt().contains("[limit]")
        && cfg.provider == Provider::Claude
        && !cfg.claude_auth.is_api_key()
    {
        emit!(AgentEvent::Progress {
            text: "📖 Reading project files…".into()
        });
        pause!(400);
        emit!(AgentEvent::LimitReached {
            resets_at: Some(crate::agent::usage::now_secs() + 2 * 60 * 60),
            message: "You've hit your session limit · resets in 2h (simulated)".into(),
        });
        return;
    }

    match cfg.mode {
        RunMode::Plan => {
            emit!(AgentEvent::Progress {
                text: "📖 Reading project files…".into()
            });
            pause!(500);
            // `[no-work]` in the task: conclude there's nothing to plan (see
            // `no_work`) — unless the user already overruled that verdict.
            let prompt = cfg.full_prompt();
            if prompt.contains("[no-work]") && !prompt.contains("wants you to proceed anyway") {
                emit!(AgentEvent::Done {
                    result: "This already exists: the card menu offers **Mark done** in \
                             `crates/app/src/ui/cardmenu.rs:235`, wired to \
                             `ExecutorCommand::MarkDone`.\n\n```usine-no-work\n{\
                             \"v\":1,\"kind\":\"already_done\",\
                             \"explanation\":\"The card menu already offers Mark done \
                             (`crates/app/src/ui/cardmenu.rs:235`), so there is nothing to \
                             add.\"}\n```"
                        .into(),
                    cost_usd: 0.01,
                    usage: Usage {
                        input_tokens: 800,
                        output_tokens: 120,
                    },
                });
                return;
            }
            emit!(AgentEvent::Progress {
                text: "🤔 Considering the approach…".into()
            });
            pause!(500);
            emit!(AgentEvent::NeedsInput {
                request_id: "sim-q1".into(),
                question: "Should I optimize this change for speed or for simplicity?".into(),
                options: vec!["Speed".into(), "Simplicity".into()],
            });
            // Block until the user answers (or cancels).
            match ctl_rx.next().await {
                Some(RunControl::Answer { text }) => {
                    emit!(AgentEvent::Progress {
                        text: format!("✅ Got it — going with: {text}")
                    });
                }
                Some(RunControl::Cancel) | None => {
                    emit!(AgentEvent::Error {
                        message: "run cancelled".into()
                    });
                    return;
                }
                Some(RunControl::Interrupt) | Some(RunControl::Message { .. }) => {}
            }
            pause!(700);
            emit!(AgentEvent::PlanReady {
                plan: SAMPLE_PLAN.into()
            });
        }
        RunMode::Implement => {
            emit!(AgentEvent::Progress {
                text: "🌿 Working in an isolated worktree…".into()
            });
            pause!(500);
            emit!(AgentEvent::Progress {
                text: "✍️  Editing files…".into()
            });
            pause!(600);
            emit!(AgentEvent::Progress {
                text: "🧪 Running tests… all green".into()
            });
            pause!(500);
            // The hand-off block feeds the awaiting-review panel's recap.
            emit!(AgentEvent::Done {
                result: "Implemented the change.\n\n```usine-handoff\n{\
                    \"v\":2,\
                    \"summary\":\"TL;DR: wired the new module into the app behind a flag.\\n- The \
                    adapter keeps every existing call site untouched.\\n- Docs updated; the \
                    changelog is generated, so it was left alone.\",\
                    \"changes\":[\
                    {\"path\":\"crates/core/src/newmod.rs\",\"what\":\"New module: setup, teardown \
                    and the one public entry point.\",\"kind\":\"feat\"},\
                    {\"path\":\"crates/app/src/main.rs\",\"what\":\"Wires the module in at startup \
                    behind the flag.\",\"kind\":\"feat\"},\
                    {\"path\":\"README.md\",\"what\":\"Documents the flag.\",\"kind\":\"docs\"}],\
                    \"tests\":[\
                    {\"scenario\":\"Sign in as the seeded owner (owner@example.test / password) \
                    and open /projects/demo\",\"expect\":\"the new module's panel renders with \
                    the seeded project's three cards\",\"verified\":true},\
                    {\"scenario\":\"Still signed in as that owner, open /projects/demo/settings \
                    and turn the flag off\",\"expect\":\"the panel disappears and the seeded \
                    cards still load\",\"verified\":false}],\
                    \"risks\":[\"The flag defaults to on, so an existing install changes behaviour \
                    on upgrade.\"],\
                    \"questions\":[\"The flag defaults to on — should it ship behind an opt-in instead?\"]\
                    }\n```".into(),
                cost_usd: 0.42,
                usage: Usage {
                    input_tokens: 12_000,
                    output_tokens: 3_400,
                },
            });
        }
        RunMode::ApplyFixes => {
            emit!(AgentEvent::Progress {
                text: "🩹 Applying the selected review fixes…".into()
            });
            pause!(500);
            emit!(AgentEvent::Progress {
                text: "🧪 Re-running tests…".into()
            });
            pause!(500);
            // The `usine-fixes` block reports per-finding outcomes against the
            // ids the fix prompt carried — id 0 is the first self-review
            // finding above, the one checked by default.
            emit!(AgentEvent::Done {
                result: "TL;DR: extracted the duplicated helper.\n- The shared logic now lives in                          `util.rs`; both call sites use it.\n- Left the naming nit alone, it                          reads fine in context.\n\n```usine-fixes\n{\
                    \"v\":1,\
                    \"outcomes\":[{\"id\":0,\"outcome\":\"partial\",\"note\":\"Extracted                     the helper, but the second call site still passes its own buffer — worth a                     follow-up.\"}]}\n```"
                    .into(),
                cost_usd: 0.12,
                usage: Usage {
                    input_tokens: 4_000,
                    output_tokens: 900,
                },
            });
        }
        RunMode::Review => {
            emit!(AgentEvent::Progress {
                text: "🔎 Reviewing the committed diff…".into()
            });
            pause!(500);
            // The `issue`/`opinion` fields feed self-review parsing; `body` feeds
            // PR-review parsing (both flows use RunMode::Review). Extra fields are
            // ignored by whichever parser doesn't use them.
            emit!(AgentEvent::Done {
                result: "Self-review complete.\n\n```usine-review\n[\
                    {\"path\":\"src/lib.rs\",\"line\":12,\"issue\":\"This helper duplicates logic in util.rs\",\"body\":\"This helper duplicates logic in util.rs — consider extracting it.\",\"severity\":\"medium\",\"worth_fixing\":true,\"opinion\":\"Worth extracting to avoid drift.\"},\
                    {\"path\":\"src/main.rs\",\"line\":5,\"issue\":\"Unclear variable name `x`\",\"body\":\"Unclear variable name `x`.\",\"severity\":\"low\",\"worth_fixing\":false,\"opinion\":\"Optional nit.\"}\
                    ]\n```".into(),
                cost_usd: 0.08,
                usage: Usage {
                    input_tokens: 6_000,
                    output_tokens: 1_200,
                },
            });
        }
        RunMode::Question => {
            emit!(AgentEvent::Progress {
                text: "📖 Reading the work in this worktree…".into()
            });
            pause!(400);
            emit!(AgentEvent::Progress {
                text: "💬 Writing an answer…".into()
            });
            pause!(400);
            // Read-only by contract: a prose answer, no file writes.
            emit!(AgentEvent::Done {
                result: "Good question. The change keeps the existing call sites untouched by \
                         adapting at the boundary, so nothing downstream needs to migrate; the \
                         flag currently defaults to on. No defect found while checking this."
                    .into(),
                cost_usd: 0.03,
                usage: Usage {
                    input_tokens: 2_000,
                    output_tokens: 400,
                },
            });
        }
        RunMode::Investigate => {
            emit!(AgentEvent::Progress {
                text: "🔎 Reading the code paths in question…".into()
            });
            pause!(500);
            emit!(AgentEvent::Progress {
                text: "🧵 Tracing call sites…".into()
            });
            pause!(500);
            emit!(AgentEvent::Done {
                result: "## Findings\n\n\
                    - The request cache in `src/cache.rs:42` is keyed by URL and never evicted; \
                    it grows unboundedly under varied traffic.\n\
                    - `src/handler.rs:118` clones the whole response body into the cache even for \
                    streaming responses.\n\n\
                    ## Verdict\n\n\
                    The cache is NOT bounded. Adding an LRU cap (~1k entries) at the insert site \
                    in `src/cache.rs:42` would fix both issues; the streaming clone should be \
                    skipped outright.\n\n\
                    If you want, a follow-up could size the cap against production traffic.\n\n\
                    ```usine-findings\n{\
                    \"v\":1,\
                    \"verdict\":\"The cache is NOT bounded; an LRU cap at the insert site fixes it.\",\
                    \"findings\":[\
                    {\"claim\":\"The request cache is keyed by URL and never evicted.\",\
                    \"evidence\":[{\"path\":\"src/cache.rs\",\"line\":42}],\"confidence\":\"high\"},\
                    {\"claim\":\"Streaming responses are cloned into the cache in full.\",\
                    \"evidence\":[{\"path\":\"src/handler.rs\",\"line\":118}],\"confidence\":\"medium\"}],\
                    \"open_questions\":[\"The right cap depends on production traffic, which is not \
                    visible from the code.\"]}\n```\n\n\
                    ```usine-questions\n[{\"question\":\"How should the cache be bounded?\",\
                    \"options\":[\"LRU, ~1k entries\",\"Time-based eviction\",\"Both\"]}]\n```"
                    .into(),
                cost_usd: 0.06,
                usage: Usage {
                    input_tokens: 5_000,
                    output_tokens: 900,
                },
            });
        }
        RunMode::SessionFull | RunMode::SessionReadOnly => {
            if !cfg.attachments.is_empty() {
                emit!(AgentEvent::Progress {
                    text: format!("📎 Reading {} attached file(s)…", cfg.attachments.len())
                });
                pause!(300);
            }
            emit!(AgentEvent::Progress {
                text: format!(
                    "📂 Looking around {}…\nusine-status: Looking around the folder",
                    cfg.project_dir.display()
                )
            });
            pause!(400);
            // A thought and a tool call, as a real run streams them.
            emit!(AgentEvent::Progress {
                text: format!(
                    "{}The request is small; reading the entry point first.",
                    crate::agent::provider::stream::THINKING_PROGRESS_PREFIX
                )
            });
            emit!(AgentEvent::Progress {
                text: format!("→ Read {}/README.md", cfg.project_dir.display())
            });
            pause!(300);
            let prompt = cfg.full_prompt();
            if prompt.contains("[ask]") {
                emit!(AgentEvent::NeedsInput {
                    request_id: "sim-s1".into(),
                    question: "Should I go ahead and make the change?".into(),
                    options: vec!["Yes, go ahead".into(), "No, just explain".into()],
                });
                match ctl_rx.next().await {
                    Some(RunControl::Answer { text }) => {
                        emit!(AgentEvent::Progress {
                            text: format!("✅ Got it — {text}")
                        });
                    }
                    Some(RunControl::Cancel) | None => {
                        emit!(AgentEvent::Error {
                            message: "run cancelled".into()
                        });
                        return;
                    }
                    Some(RunControl::Interrupt) | Some(RunControl::Message { .. }) => {}
                }
            }
            // `[slow]` stretches the work over several seconds, long enough to
            // queue or steer by hand. A simulated Claude takes live messages
            // like the real CLI does; a simulated Codex refuses them.
            let steps = if prompt.contains("[slow]") { 8 } else { 1 };
            let steerable = cfg.provider == Provider::Claude;
            let mut picked: Vec<String> = Vec::new();
            for step in 1..=steps {
                emit!(AgentEvent::Progress {
                    text: format!(
                        "🛠️ Working on it…\nusine-status: Working on it (step {step} of {steps})"
                    )
                });
                let pause =
                    tokio::time::sleep(Duration::from_millis(if steps > 1 { 1500 } else { 600 }));
                tokio::pin!(pause);
                loop {
                    tokio::select! {
                        _ = &mut pause => break,
                        ctl = ctl_rx.next() => match ctl {
                            Some(RunControl::Message { text, accepted, .. }) => {
                                let _ = accepted.send(steerable);
                                if steerable {
                                    emit!(AgentEvent::Progress {
                                        text: format!("↪ picked up: {text}")
                                    });
                                    picked.push(text);
                                }
                            }
                            Some(RunControl::Cancel) | None => {
                                emit!(AgentEvent::Error {
                                    message: "run cancelled".into()
                                });
                                return;
                            }
                            Some(_) => {}
                        },
                    }
                }
            }
            if steerable && prompt.contains("[bg-reply]") {
                simulate_bg_reply(&prompt, &evt_tx, &mut ctl_rx).await;
                return;
            }
            simulate_bg_tasks(&prompt, &evt_tx).await;
            let first_line = prompt
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("your request");
            let mut result = format!(
                "usine-status: Wrapping up\nDone. I looked into \"{first_line}\" in `{}` and \
                 everything checks out — no changes were needed.",
                cfg.project_dir.display()
            );
            if !picked.is_empty() {
                result.push_str("\n\nWhile working I also took into account: ");
                result.push_str(&picked.join("; "));
            }
            emit!(AgentEvent::Done {
                result,
                cost_usd: 0.02,
                usage: Usage {
                    input_tokens: 1_500,
                    output_tokens: 300,
                },
            });
        }
        RunMode::Triage => {
            emit!(AgentEvent::Progress {
                text: "🧭 Triaging review comments…".into()
            });
            pause!(500);
            emit!(AgentEvent::Done {
                result: "Triage complete.\n\n```usine-review\n[\
                    {\"id\":1,\"severity\":\"medium\",\"worth_fixing\":true,\"opinion\":\"Valid — extracting improves clarity.\",\"reply\":\"\"},\
                    {\"id\":2,\"severity\":\"low\",\"worth_fixing\":false,\"opinion\":\"Just a nit.\",\"reply\":\"Thanks — leaving this as-is; it reads clearly enough.\"},\
                    {\"id\":3,\"severity\":\"critical\",\"worth_fixing\":true,\"opinion\":\"Real panic risk.\",\"reply\":\"\"}\
                    ]\n```".into(),
                cost_usd: 0.05,
                usage: Usage {
                    input_tokens: 3_000,
                    output_tokens: 700,
                },
            });
        }
    }
}

/// Factory that produces simulators for every provider (Phase A).
pub struct SimFactory;

impl ProviderFactory for SimFactory {
    fn make(&self, provider: Provider) -> Arc<dyn AgentProvider> {
        Arc::new(SimProvider::new(provider))
    }

    fn usage_source(&self) -> UsageSource {
        UsageSource::Simulated
    }
}

/// Mock rate-limit usage for the demo board's bar: no CLI, no network. The
/// numbers wobble with the clock so the bar's refresh button visibly does
/// something, and every window stays well above 0% — a 0% window renders no
/// gauge, which would make the demo bar look broken.
pub fn simulated_usage(now_secs: i64) -> UsageSnapshot {
    // Claude reports a pre-formatted local time, Codex a unix timestamp, so
    // the mock exercises both of the bar's reset-rendering branches.
    UsageSnapshot {
        claude: Some(ProviderUsage {
            session: Some(RateLimitWindow {
                used_percent: wobble(now_secs, 1, 8.0, 37.0),
                resets_text: Some("today at 8pm".into()),
                ..Default::default()
            }),
            weekly: Some(RateLimitWindow {
                used_percent: wobble(now_secs, 2, 45.0, 64.0),
                resets_text: Some("Sun at 9am".into()),
                ..Default::default()
            }),
            // Fable's separate weekly cap, so the demo bar shows the per-model
            // gauge too.
            weekly_model: Some((
                "Fable".into(),
                RateLimitWindow {
                    used_percent: wobble(now_secs, 5, 12.0, 29.0),
                    resets_text: Some("Sun at 9am".into()),
                    ..Default::default()
                },
            )),
        }),
        codex: Some(ProviderUsage {
            session: Some(RateLimitWindow {
                used_percent: wobble(now_secs, 3, 30.0, 54.0),
                resets_at: Some(now_secs + 2 * 3_600 + 15 * 60),
                ..Default::default()
            }),
            weekly: Some(RateLimitWindow {
                used_percent: wobble(now_secs, 4, 72.0, 91.0),
                resets_at: Some(now_secs + 3 * 86_400),
                ..Default::default()
            }),
            weekly_model: None,
        }),
        // Stamped by the executor, which knows when the "poll" happened.
        refreshed_at: None,
    }
}

/// A deterministic percentage inside `[lo, hi]` from the clock and a per-window
/// salt — a cheap scramble, not randomness; it only has to move between ticks.
fn wobble(now_secs: i64, salt: u64, lo: f64, hi: f64) -> f64 {
    let mut h = (now_secs as u64)
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(salt);
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 29;
    lo + (h % 1_000) as f64 / 1_000.0 * (hi - lo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulated_windows_stay_visible_and_in_band() {
        for now in [0_i64, 1, 1_800_000_000, 1_800_000_037, 2_100_000_000] {
            let snap = simulated_usage(now);
            let claude = snap.claude.expect("claude usage");
            let codex = snap.codex.expect("codex usage");
            for (window, lo, hi) in [
                (claude.session.unwrap(), 8.0, 37.0),
                (claude.weekly.unwrap(), 45.0, 64.0),
                (codex.session.clone().unwrap(), 30.0, 54.0),
                (codex.weekly.clone().unwrap(), 72.0, 91.0),
            ] {
                // > 0 matters on its own: a 0% window renders no gauge, which
                // would drop the demo bar into its "No usage data" branch.
                assert!(window.used_percent > 0.0, "{window:?} at {now}");
                assert!(
                    (lo..=hi).contains(&window.used_percent),
                    "{window:?} outside [{lo}, {hi}] at {now}"
                );
            }
            for window in [codex.session.unwrap(), codex.weekly.unwrap()] {
                assert!(window.resets_at.is_some_and(|at| at > now), "{window:?}");
            }
        }
    }
}

/// `[bg-reply]` (a Claude session): the agent replies while a background
/// subagent keeps working, replies to live messages sent meanwhile, and
/// replies again once the subagent reports — each a turn's
/// [`AgentEvent::TurnReply`], with a final `Done` that carries no answer, the
/// way the Claude provider sends a session's turns. `[slow]` stretches the
/// subagent's work to about 20 s, long enough to chat by hand.
async fn simulate_bg_reply(
    prompt: &str,
    evt_tx: &mpsc::UnboundedSender<AgentEvent>,
    ctl_rx: &mut mpsc::UnboundedReceiver<RunControl>,
) {
    let step = Duration::from_millis(if prompt.contains("[slow]") { 5000 } else { 400 });
    let emit = |e: AgentEvent| {
        let _ = evt_tx.unbounded_send(e);
    };
    let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    emit(AgentEvent::Task(TaskEvent::Started {
        id: id.clone(),
        parent: None,
        kind: BgTaskKind::Agent,
        description: "Research the question".into(),
        subagent_type: Some("general-purpose".into()),
        backgrounded: true,
    }));
    emit(AgentEvent::TurnReply {
        text: "I've started a background agent to dig into this; I'll report back when it's \
               done. Feel free to keep chatting meanwhile."
            .into(),
    });
    for n in 1..=4u64 {
        let pause = tokio::time::sleep(step);
        tokio::pin!(pause);
        loop {
            tokio::select! {
                _ = &mut pause => break,
                ctl = ctl_rx.next() => match ctl {
                    Some(RunControl::Message { text, accepted, .. }) => {
                        let _ = accepted.send(true);
                        emit(AgentEvent::Progress {
                            text: format!("↪ picked up: {text}"),
                        });
                        // A real reply takes a moment: it lands after the
                        // message is recorded.
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        emit(AgentEvent::TurnReply {
                            text: format!(
                                "Noted: \"{}\". The background agent is still at it; I'll \
                                 fold this in when it reports.",
                                text.trim()
                            ),
                        });
                    }
                    Some(RunControl::Cancel) | None => {
                        emit(AgentEvent::Error {
                            message: "run cancelled".into(),
                        });
                        return;
                    }
                    Some(_) => {}
                },
            }
        }
        emit(AgentEvent::Task(TaskEvent::Progress {
            id: id.clone(),
            last_tool: Some("Read".into()),
            summary: Some(format!("Reading sources ({n} of 4)")),
            tool_uses: Some(n),
        }));
    }
    emit(AgentEvent::Task(TaskEvent::Status {
        id,
        status: BgTaskStatus::Completed,
        reason: None,
        summary: Some("Found the answer".into()),
        tool_uses: None,
    }));
    emit(AgentEvent::Progress {
        text: "Previous turn ended; agent resumed after background work".into(),
    });
    emit(AgentEvent::Progress {
        text: "The background agent reported back; writing it up.".into(),
    });
    emit(AgentEvent::TurnReply {
        text: "The background agent finished: everything checks out, no changes needed.".into(),
    });
    emit(AgentEvent::Done {
        result: String::new(),
        cost_usd: 0.03,
        usage: Usage {
            input_tokens: 2_000,
            output_tokens: 400,
        },
    });
}

/// The background-agent scenarios of a simulated session turn, picked by a
/// tag in its prompt (`[slow]` stretches them):
///
/// - `[bg-agent]`: a subagent runs a command and completes.
/// - `[bg-cutoff]`: a subagent backgrounds its tests and "completes"; the run
///   ends cutting it off. The auto-resume relaunches it, and it completes.
/// - `[bg-cutoff-stuck]`: every run's subagent is cut off with no progress.
/// - `[bg-rounds]`: cut off with progress twice, then done on round three.
///
/// The resumes find their tag again in the notice, which names the agents.
async fn simulate_bg_tasks(prompt: &str, evt_tx: &mpsc::UnboundedSender<AgentEvent>) {
    let step = Duration::from_millis(if prompt.contains("[slow]") { 1500 } else { 150 });
    let emit = |t: TaskEvent| {
        let _ = evt_tx.unbounded_send(AgentEvent::Task(t));
    };
    let new_id = || uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    let agent = |id: &str, description: &str| TaskEvent::Started {
        id: id.into(),
        parent: None,
        kind: BgTaskKind::Agent,
        description: description.into(),
        subagent_type: Some("general-purpose".into()),
        backgrounded: true,
    };
    let command = |id: &str, owner: &str, description: &str, backgrounded: bool| {
        TaskEvent::Started {
            id: id.into(),
            parent: Some(owner.into()),
            kind: BgTaskKind::Command,
            description: description.into(),
            subagent_type: None,
            backgrounded,
        }
    };
    let progress = |id: &str, tool: &str, summary: &str, uses: u64| TaskEvent::Progress {
        id: id.into(),
        last_tool: Some(tool.into()),
        summary: Some(summary.into()),
        tool_uses: Some(uses),
    };
    let status = |id: &str, status: BgTaskStatus, summary: &str| TaskEvent::Status {
        id: id.into(),
        status,
        reason: None,
        summary: Some(summary.into()),
        tool_uses: None,
    };
    let resuming = prompt.contains("cut off when the CLI exited");

    if prompt.contains("[bg-cutoff-stuck]") {
        let a = new_id();
        emit(agent(&a, "Stuck worker [bg-cutoff-stuck]"));
        tokio::time::sleep(step).await;
        emit(TaskEvent::CutOff { ids: vec![a] });
    } else if prompt.contains("[bg-rounds]") {
        let done = (1..=3)
            .rev()
            .find(|n| prompt.contains(&format!("finished round {n}")))
            .unwrap_or(0);
        let round = done + 1;
        let a = new_id();
        emit(agent(&a, "Round worker [bg-rounds]"));
        tokio::time::sleep(step).await;
        let summary = format!("finished round {round}");
        emit(progress(&a, "Edit", &summary, 3));
        tokio::time::sleep(step).await;
        if round < 3 {
            emit(TaskEvent::CutOff { ids: vec![a] });
        } else {
            emit(status(&a, BgTaskStatus::Completed, "All three rounds done"));
        }
    } else if prompt.contains("[bg-cutoff]") || prompt.contains("[bg-agent]") || resuming {
        let cutoff = prompt.contains("[bg-cutoff]") && !resuming;
        let description = if cutoff || resuming {
            "Integrate the walls"
        } else {
            "Survey the codebase"
        };
        let a = new_id();
        emit(agent(&a, description));
        tokio::time::sleep(step).await;
        emit(progress(&a, "Read", "Reading the module layout", 1));
        tokio::time::sleep(step).await;
        emit(progress(&a, "Edit", "Editing the integration", 2));
        tokio::time::sleep(step).await;
        let c = new_id();
        emit(command(&c, &a, "cargo test --workspace", cutoff));
        tokio::time::sleep(step).await;
        if cutoff {
            // Ends its turn on its own background command, which the run's
            // exit then kills.
            emit(status(
                &a,
                BgTaskStatus::Completed,
                "Waiting for the test run to finish.",
            ));
            tokio::time::sleep(step).await;
            emit(TaskEvent::CutOff { ids: vec![c] });
        } else {
            emit(progress(&a, "Bash", "Running cargo test --workspace", 3));
            emit(status(&c, BgTaskStatus::Completed, "cargo test --workspace"));
            tokio::time::sleep(step).await;
            emit(status(&a, BgTaskStatus::Completed, "All 42 tests pass"));
        }
    }
}

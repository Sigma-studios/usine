//! Card run lifecycle: starting a card, launching provider runs, answering
//! mid-run questions, revising, retrying/relaunching, and resetting to start.

use super::actor::run_actor;
use super::*;
use crate::agent::testing::ScenarioSupport;

impl Executor {
    /// Start a card. An investigation card runs its read-only investigate phase;
    /// a task enters the design/plan phase by default, or goes straight to
    /// implementing from its description if it is marked "skip plan".
    pub(super) async fn start(&self, card_id: Uuid) -> Result<()> {
        let card = self.store.get_card(card_id)?;
        if card.config.kind == CardKind::Investigation {
            return self.start_investigate(card_id, None).await;
        }
        if self.store.get_skip_plan(card_id).unwrap_or(false) {
            self.start_implement(card_id).await
        } else {
            self.start_run(card_id, RunMode::Plan, Transition::StartPlan, None)
                .await
        }
    }

    /// Launch a read-only investigation run: no worktree and no branch on the
    /// card — it reads a throwaway scratch tree cut at a fresh `origin/<base>`,
    /// like a plan run. Shared by the initial start (from the
    /// starting block) and the follow-up loop (from `Concluded`, with the prior
    /// rounds riding in `extra`).
    pub(super) async fn start_investigate(
        &self,
        card_id: Uuid,
        extra: Option<String>,
    ) -> Result<()> {
        // Transition first, and wipe the history of a fresh first round in the
        // same mutation: a stray `Start` on a card that can't start must fail
        // before it erases anything.
        let card = self.store.mutate_card(card_id, |c| {
            let next = transition(&c.state, Transition::StartInvestigate)?;
            note_entry(&c.state, &next, &mut c.entered_from);
            c.state = next;
            c.updated_at = now_millis();
            if extra.is_none() {
                c.investigation_rounds.clear();
            }
            Ok(())
        })?;
        // Stash this round's context so a retry of a faulted run re-launches
        // the SAME round (`relaunch` reads it back) instead of silently
        // re-answering the original description. The initial round (`None`)
        // clears any stale stash from an earlier life of the card.
        self.store
            .set_investigation_extra(card_id, extra.as_deref())?;
        let _ = self
            .evt_tx
            .unbounded_send(ExecutorEvent::updated(card.clone()));
        self.launch(card, RunMode::Investigate, extra, None).await
    }

    /// From `Concluded`: re-run the investigation with the prior conclusion, all
    /// earlier rounds, and the user's follow-up as context. Mirrors the
    /// reject-plan loop: the re-run is a fresh conversation, so without this it
    /// has no memory of what it concluded or what the user already asked.
    pub(super) async fn follow_up_investigation(
        &self,
        card_id: Uuid,
        feedback: String,
    ) -> Result<()> {
        let card = self.store.get_card(card_id)?;
        let prev = match &card.state {
            // The prose only: the panel's own blocks must not be quoted back
            // into the next round's prompt.
            CardState::Concluded { conclusion } => {
                Some(crate::agent::investigate::conclusion_prose(conclusion))
            }
            _ => None,
        };
        // Build the extra from the qa_log BEFORE recording this round, so it
        // holds exactly the earlier rounds (same ordering as RejectPlan).
        let extra = followup_extra(prev.as_deref(), &card.qa_log, &feedback);
        // Keep the round being followed up on, so the panel can still show it
        // next to the next round's questions.
        let _ = self.store.mutate_card(card_id, |c| {
            if let CardState::Concluded { conclusion } = &c.state {
                c.investigation_rounds.push(InvestigationRound {
                    conclusion: conclusion.clone(),
                    follow_up: feedback.trim().to_string(),
                    at: now_millis(),
                });
            }
            c.qa_log.push(format!("Follow-up: {}", feedback.trim()));
            Ok(())
        });
        self.start_investigate(card_id, Some(extra)).await
    }

    /// From `Concluded`: convert the card, in place, into an implementation. A
    /// promotion, not a discard — unlike `back_to_start` there is no worktree,
    /// branch, PR, plan, or hand-off to tear down (investigations own none), the
    /// cost is kept (the investigation was real spend on this card's life), and
    /// the whole investigation is folded into the description under a marked
    /// investigation-history section: every round's conclusion and follow-up
    /// (oldest first), the final round's questions with any answers, mid-run
    /// Q&A and the unsent note. Plain text afterward, so the user can trim it in
    /// the editor; the design phase then merges the rounds into one plan.
    pub(super) async fn convert_to_implementation(
        &self,
        card_id: Uuid,
        answers: Vec<String>,
        note: String,
    ) -> Result<()> {
        let mut converted = false;
        let updated = self.store.mutate_card(card_id, |c| {
            // Tolerate a double-click race: only a concluded card converts.
            let CardState::Concluded { conclusion } = c.state.clone() else {
                return Ok(());
            };
            let (_, questions) = crate::agent::plan::parse_questions(&conclusion);
            let extra_qa = conversion_extra_qa(&c.qa_log, &c.investigation_rounds, &note);
            c.description = fold_investigation(
                &c.description,
                &c.investigation_rounds,
                &conclusion,
                &questions,
                &answers,
                &extra_qa,
            );
            c.qa_log.clear();
            c.investigation_rounds.clear();
            c.config.kind = CardKind::Task;
            c.state = transition(&c.state, Transition::ResetToStart)?;
            // The next run is a fresh conversation with the findings in-prompt.
            c.last_session = None;
            c.entered_from = None;
            c.updated_at = now_millis();
            converted = true;
            Ok(())
        })?;
        if converted {
            // The stashed round context described the investigation being
            // promoted away from; the findings now live in the description.
            let _ = self.store.set_investigation_extra(card_id, None);
            // Land on the default "design + implement" mode; the selector stays
            // editable in the starting block, including back to Investigate.
            self.store.set_skip_plan(card_id, false)?;
            let _ = self
                .evt_tx
                .unbounded_send(ExecutorEvent::skip_plan_changed(card_id, false));
            let _ = self.evt_tx.unbounded_send(ExecutorEvent::updated(updated));
        }
        Ok(())
    }

    /// The "no plan" path: create the worktree + branch up front (normally done
    /// at plan-approval) and launch the implement run straight from the
    /// description, with no plan to inject.
    pub(super) async fn start_implement(&self, card_id: Uuid) -> Result<()> {
        let card = self.store.get_card(card_id)?;
        if !matches!(card.state, CardState::StartingBlock) {
            return Err(CoreError::IllegalTransition(
                "can only start implementing from the starting block".into(),
            ));
        }
        self.ensure_worktree(card_id).await?;
        let card = self.apply(card_id, Transition::StartImplement)?;
        self.launch(card, RunMode::Implement, None, None).await
    }

    pub(super) async fn start_run(
        &self,
        card_id: Uuid,
        mode: RunMode,
        t: Transition,
        extra: Option<String>,
    ) -> Result<()> {
        let card = self.apply(card_id, t)?;
        self.launch(card, mode, extra, None).await
    }

    /// Build the run config, start the provider, register its control channel,
    /// and spawn the actor that pumps its events.
    pub(super) async fn launch(
        &self,
        card: Card,
        mode: RunMode,
        extra: Option<String>,
        resume_session: Option<String>,
    ) -> Result<()> {
        self.launch_admitted(card, mode, extra, resume_session, None)
            .await
    }

    /// `launch` behind the concurrency gate. `admitted` is the queue pump's
    /// pre-claimed slot (run id + guard, claimed at pop time so a dequeued
    /// entry can't lose a re-admit race and forfeit its FIFO position); every
    /// other caller passes `None` and admits here.
    pub(super) async fn launch_admitted(
        &self,
        card: Card,
        mode: RunMode,
        extra: Option<String>,
        resume_session: Option<String>,
        admitted: Option<(Uuid, super::gate::SlotGuard)>,
    ) -> Result<()> {
        // The concurrency gate, before any setup work: a capped launch either
        // takes a slot now or parks in the queue untouched — the card just
        // stays in the running state its command already put it in, and the
        // pump re-enters this function when a slot frees. The run id doubles
        // as the slot's admission generation (see `gate.rs`).
        let (run_id, slot) = match admitted {
            Some((run_id, guard)) => (run_id, Some(guard)),
            None => {
                let run_id = Uuid::new_v4();
                let slot = if mode.is_capped() {
                    let entry = super::gate::QueuedRun::Card {
                        card_id: card.id,
                        mode,
                        extra: extra.clone(),
                        resume_session: resume_session.clone(),
                    };
                    match self.admit_or_enqueue(run_id, entry) {
                        Some(guard) => Some(guard),
                        None => return Ok(()),
                    }
                } else {
                    None
                };
                (run_id, slot)
            }
        };
        let project = self.store.get_project(card.project_id)?;
        let spec = match mode {
            // Investigations run on the plan spec — the "thinking" phase's model.
            RunMode::Plan | RunMode::Investigate => card.config.plan.clone(),
            // The read-only phases share the review spec, which falls back to
            // `implement` when the card has no override.
            RunMode::Review | RunMode::Triage | RunMode::Question => card.config.review_spec(),
            RunMode::Implement | RunMode::ApplyFixes => card.config.implement.clone(),
            RunMode::SessionFull | RunMode::SessionReadOnly => {
                return Err(card_cannot_run_session_mode())
            }
        };
        let project_dir = match mode {
            // Read-only pre-work runs (plan, investigate) read a throwaway
            // DETACHED worktree cut at a freshly fetched `origin/<base>` — the
            // same cut point the implement phase uses. The main checkout sits
            // wherever the last pull left it, and a plan written against a stale
            // tree rides verbatim into the implement prompt. No fallback: a run
            // that can't get a fresh tree fails loudly rather than quietly
            // planning against stale code.
            RunMode::Plan | RunMode::Investigate => {
                self.design_dir_or_fault(&card, &project, resume_session.is_some())
                    .await?
            }
            // Self-review is read-only, so run it in a throwaway DETACHED worktree
            // at the branch's committed HEAD. The card's own worktree is a valid
            // place too, but the detached scratch gives a clean view of exactly
            // what's committed (ignoring any stray edits) and can't leave anything
            // behind in it. Falls back to the card's worktree if it can't be created.
            RunMode::Review => self
                .setup_self_review_worktree(&card, &project)
                .await
                .unwrap_or_else(|_| {
                    card.worktree_path
                        .clone()
                        .unwrap_or_else(|| project.path.clone())
                }),
            // Triage and Q&A are read-only. Once the card has its own worktree
            // they read that; before it exists (starting-block Agent Chat) they
            // get the same fresh design scratch tree as a plan run, rather than
            // whatever state the user's main checkout is in.
            // A finished card's recorded worktree may be gone from disk (cleaned
            // up by hand); its questions get the scratch tree too, matching
            // the stage sentence `question_context` wrote for them.
            RunMode::Triage | RunMode::Question => match card.worktree_path.clone() {
                Some(wt)
                    if wt.exists()
                        || !matches!(
                            card.state.effective(),
                            CardState::Done | CardState::MergedWithoutReview { .. }
                        ) =>
                {
                    wt
                }
                _ => {
                    self.design_dir_or_fault(&card, &project, resume_session.is_some())
                        .await?
                }
            },
            // Write agents (implement / all fixes) must NEVER run in the user's main
            // working tree — they'd clobber it. Callers guarantee an isolated
            // worktree via `ensure_branch_worktree`; if one is somehow missing,
            // REFUSE rather than silently fall back to `project.path`. This is the
            // hard guarantee that a fix can't mangle the working copy. (A stale
            // worktree path is fine here — the run just fails to start cleanly, and
            // `relaunch` re-establishes it on retry.)
            RunMode::Implement | RunMode::ApplyFixes => {
                let dir = card.worktree_path.clone().ok_or_else(|| {
                    CoreError::other(
                        "refusing to run a write agent in the main working tree — this card has \
                         no isolated worktree. Retry the action to set one up.",
                    )
                })?;
                if dir == project.path {
                    return Err(CoreError::other(
                        "refusing to run a write agent in the main working tree",
                    ));
                }
                dir
            }
            RunMode::SessionFull | RunMode::SessionReadOnly => {
                return Err(card_cannot_run_session_mode())
            }
        };
        // Register the preview artifacts' exclude guard before the run starts:
        // finalize's `git add -A` must never sweep a late-touched request
        // sentinel (or the preview info / port-offset files) onto the branch.
        // This is the one choke point every write run passes through — new,
        // rebuilt, and adopted worktrees alike, including ones created before
        // these files existed, which creation-site-only registration misses.
        //
        // The card's scenario script is synced at the same point (restored into
        // a rebuilt worktree, or a hand edit saved), before the in-run preview
        // below can replay it. Whether the agent may write one at all depends
        // on there being a setup script — no isolated environment, nothing to
        // seed.
        let scenario = if matches!(mode, RunMode::Implement | RunMode::ApplyFixes) {
            crate::infra::git::ensure_excluded(&project_dir, super::preview::PREVIEW_EXCLUDES)
                .await;
            let existing =
                super::scenario::sync_scenario(&self.store, &self.evt_tx, card.id, &project_dir);
            let has_setup = super::preview::resolve_script(
                &project.config.worktree_setup_script,
                &project_dir,
                super::preview::SETUP_CANDIDATES,
            )
            .is_some();
            match (has_setup, existing) {
                (false, _) => ScenarioSupport::Unavailable,
                (true, Some(_)) => ScenarioSupport::Existing,
                (true, None) => ScenarioSupport::Available,
            }
        } else {
            ScenarioSupport::Unavailable
        };
        // Always send the full task description. `--resume` adds conversation
        // continuity when the session has saved state, but claude only persists
        // at turn boundaries — a run killed mid-turn resumes with an empty
        // context, so the run must be able to stand on its own from the prompt.
        // Plan runs also get the instruction to surface decisions as structured
        // questions.
        // Point the agent at the managed attachment copies: the prompt lists
        // the paths for both providers (Claude's Read tool is vision-capable;
        // Codex reads text files with its shell tools), and the provider layer
        // additionally attaches images via `codex exec -i` for Codex.
        let mut base = card.description.clone();
        let attachments = self.store.get_attachments(card.id).unwrap_or_default();
        if !attachments.is_empty() {
            base = append_attachments(base, &attachments);
        }
        let prompt = match mode {
            // A plan run may also conclude there's nothing to plan (see
            // `no_work`).
            RunMode::Plan => format!(
                "{}\n\n{}\n\n{}",
                base,
                crate::agent::plan::plan_instruction(card.config.provider),
                crate::agent::no_work::plan_instruction()
            ),
            RunMode::Investigate => format!(
                "{}\n\n{}",
                base,
                crate::agent::investigate::investigate_instruction(card.config.provider)
            ),
            _ => base,
        };
        // Write runs author their own commit message in the repo's own style; the
        // executor uses it when committing the worktree (see `finalize_run`), so
        // commits aren't a repeated generic `usine: <title>`. When the project can
        // run (a `run_script` is set), they are also told to verify their work
        // against the app in this worktree — eagerly started by the
        // `EnsurePreview` below when the project's `auto_preview` is on, or
        // available on request via the sentinel watcher when it's off. Both the
        // variant choice and the dispatch below key off the same conditions, so
        // the agent is never told to test against an app that can't exist. An
        // implement run also hands off to the human who reviews it next — a
        // recap, its open questions, and what to test, that last list written
        // against the card's seeded preview when there is one — which the
        // awaiting-review panel renders. Fix runs report through their own recap
        // instead, and are told their final message is it. A "Request changes"
        // run (implement or post-PR) writes a change recap of its own instead
        // of either: it lands in the Agent Chat log under the request, and the
        // original hand-off / fixes recap stay as they were. Decided here, off
        // the stashed request, so retries and resumes get it too. The request
        // is what tells a post-PR change apart: from the merge gate it runs in
        // `ApplyingFixes`, the same state as a comment-fix run.
        let is_change_run = matches!(
            card.state,
            CardState::Implementing(_)
                | CardState::PrReview(PrReviewSub::ApplyingChange | PrReviewSub::ApplyingFixes)
                | CardState::Updating { .. }
        ) && self
            .store
            .get_pending_change(card.id)
            .unwrap_or(None)
            .is_some();
        let extra = match mode {
            RunMode::Implement | RunMode::ApplyFixes => {
                let mut tail = String::new();
                let run = super::preview::run_command(&project.config);
                if let Some(run) = &run {
                    let has_ports = !project.config.preview_ports.is_empty();
                    let shot = project.config.screenshot_command();
                    let instruction = if project.config.auto_preview {
                        crate::agent::testing::testing_instruction(run, has_ports, shot, scenario)
                    } else {
                        crate::agent::testing::testing_instruction_on_request(
                            run, has_ports, shot, scenario,
                        )
                    };
                    tail.push_str(&instruction);
                    tail.push_str("\n\n");
                }
                tail.push_str(crate::agent::commit::COMMIT_MESSAGE_INSTRUCTION);
                // The hand-off as it stands: a later run that changes code is
                // shown its tests, risks and questions so it can revise what
                // it falsified (see `finalize_run`).
                let handoff = self
                    .store
                    .get_handoff(card.id)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                if is_change_run {
                    tail.push_str("\n\n");
                    tail.push_str(&crate::agent::handoff::change_recap_instruction(
                        run.is_some(),
                        scenario.is_available(),
                        &handoff,
                    ));
                } else if mode == RunMode::Implement {
                    tail.push_str("\n\n");
                    tail.push_str(&crate::agent::handoff::handoff_instruction(
                        run.is_some(),
                        scenario.is_available(),
                    ));
                    // A first implementation may find there's nothing to do.
                    // Change runs and fix runs are left out: their branch
                    // already carries work, and a no-op there advances with a
                    // warning instead (see `finalize_run`).
                    tail.push_str("\n\n");
                    tail.push_str(&crate::agent::no_work::implement_instruction());
                } else {
                    // Every fix path (self-review, validation, PR comments,
                    // update / conflict resolution) runs as `ApplyFixes`. A
                    // card with no hand-off (adopted branch, older card) has
                    // nothing to revise.
                    tail.push_str("\n\n");
                    tail.push_str(crate::agent::fixes::FIX_RECAP_INSTRUCTION);
                    if !handoff.is_empty() {
                        tail.push_str("\n\n");
                        tail.push_str(&crate::agent::handoff::fix_revision_instruction(
                            run.is_some(),
                            scenario.is_available(),
                            &handoff,
                        ));
                    }
                }
                Some(match extra {
                    Some(e) => format!("{e}\n\n{tail}"),
                    None => tail,
                })
            }
            _ => extra,
        };
        let is_resume = resume_session.is_some();
        // Kept for the preview dispatch below (a write run's `project_dir` is
        // its isolated worktree); `RunConfig` moves the original.
        let run_dir = project_dir.clone();
        let claude_auth = self.billing.auth_for(card.config.provider);
        let cfg = RunConfig {
            provider: card.config.provider,
            project_dir,
            spec,
            mode,
            session_id: card.session_id,
            prompt,
            extra_prompt: extra,
            resume_session,
            attachments,
            claude_auth: claude_auth.clone(),
            media_dir: Some(crate::infra::paths::media_dir(card.id)),
        };

        let provider = self.providers.make(card.config.provider);
        let interactive = provider.interactive();
        let handle = match provider.start(cfg).await {
            Ok(handle) => handle,
            Err(e) => {
                return Err(self
                    .fault_run(&card, format!("failed to start run: {e}"))
                    .await);
            }
        };
        lock(&self.runs).insert(card.id, (run_id, handle.control));
        // Any run that can change the work supersedes the Agent Chat log — the
        // exchanges stay readable, but none is resurfaced expanded, since they
        // describe work that no longer exists. Marked only once the run really
        // started; the read-only runs (question/review/triage) leave it alone
        // (a question appends to it itself in `finalize_question`).
        if matches!(
            mode,
            RunMode::Plan | RunMode::Implement | RunMode::ApplyFixes
        ) {
            let _ = self.store.supersede_answers(card.id);
            if let Ok(answers) = self.store.get_answers(card.id) {
                let _ = self
                    .evt_tx
                    .unbounded_send(ExecutorEvent::answers_updated(card.id, answers));
            }
        }

        // Card runs continue on API credits when the plan's limit cuts them
        // off (see `run_actor`).
        let events = self.billing.meter(handle.events, &claude_auth, true);
        tokio::spawn(run_actor(
            card.id,
            run_id,
            mode,
            events,
            self.store.clone(),
            self.evt_tx.clone(),
            self.runs.clone(),
            self.git.clone(),
            is_resume,
            interactive,
            self.cmd_tx.clone(),
            self.self_ref.clone(),
            slot,
        ));
        // Bring the worktree's app up alongside every write run (setup script,
        // then `run_script`, executor-owned like any preview) so the agent can
        // verify its work in the running app. It lives for the automated
        // pipeline: the finalizers stop it when the card parks
        // (`reap_idle_preview`), tearing the worktree's isolated infra down with
        // it so a parked card holds no containers. Routed through the command channel — this
        // launch usually runs inside an exclusive command, and a slow setup
        // (deps, docker) must not hold the card busy or delay the agent.
        //
        // With the project's `auto_preview` off, nothing starts eagerly;
        // instead a watcher lets the agent request the app mid-run via the
        // sentinel file. The watcher runs with the toggle on too: it is how an
        // agent restarts an eager start that failed (say, on its own scenario
        // script) once it has fixed the cause — while the app is up a request
        // finds the slot claimed and no-ops. No run script means no watcher
        // either — a preview could never start, and the prompt above omits the
        // testing instruction on that same condition.
        if matches!(mode, RunMode::Implement | RunMode::ApplyFixes) {
            self.clear_stale_preview_status(card.id, &run_dir);
            if project.config.auto_preview {
                let _ = self
                    .cmd_tx
                    .unbounded_send(ExecutorCommand::EnsurePreview { card_id: card.id });
            }
            if super::preview::run_command(&project.config).is_some() {
                super::preview::spawn_preview_request_watcher(
                    run_dir,
                    card.id,
                    run_id,
                    self.runs.clone(),
                    self.cmd_tx.clone(),
                );
            }
        }
        Ok(())
    }

    pub(super) async fn approve_plan(&self, card_id: Uuid) -> Result<()> {
        let card = self.store.get_card(card_id)?;
        // Capture the plan text before transitioning away from AwaitingApproval.
        let plan = match &card.state {
            CardState::Designing(DesignSub::AwaitingApproval { plan }) => plan.clone(),
            _ => {
                return Err(CoreError::IllegalTransition(
                    "can only approve a plan that is awaiting approval".into(),
                ))
            }
        };
        // Refuse approval while the agent still has unanswered questions: the user
        // must answer them (which re-plans into a question-free plan) first. This
        // is the real invariant behind the UI's disabled "Approve" button, and it
        // also keeps the raw `usine-questions` block from leaking into the
        // implementer's plan context below.
        let (plan, questions) = crate::agent::plan::parse_plan(&plan);
        if !questions.is_empty() {
            return Err(CoreError::other(
                "This plan still has unanswered questions — answer them to refine the plan before approving.",
            ));
        }
        // Persist the plan so a later Resume can re-inject it.
        self.store.save_plan(card_id, &plan)?;

        // Create the worktree + branch before entering Implementing.
        self.ensure_worktree(card_id).await?;

        let card = self.apply(card_id, Transition::ApprovePlan)?;
        // Label the plan the same way the resume/revise/answer paths do
        // (`resume_extra` & co.), so the agent can tell where the task
        // description ends and the plan it should follow begins.
        self.launch(
            card,
            RunMode::Implement,
            Some(format!("Approved plan:\n{plan}")),
            None,
        )
        .await
    }

    /// One-time startup reconciliation: re-establish the isolated worktree for any
    /// post-implement card (review / PR / ready-to-merge) whose worktree is gone,
    /// healing a crash that removed the worktree dir. Best-effort: a card that
    /// can't be reconciled (e.g. its branch is checked out elsewhere) is left
    /// untouched — the main working copy is never modified.
    pub(super) async fn reconcile_worktrees(&self) {
        let Ok(cards) = self.store.list_cards() else {
            return;
        };
        for card in cards {
            if !matches!(
                card.state,
                CardState::AwaitingReview(_) | CardState::PrReview(_) | CardState::ReadyToMerge
            ) {
                continue;
            }
            let Some(branch) = card.branch.clone() else {
                continue;
            };
            // A live worktree already? Nothing to do (the common case).
            if card.worktree_path.as_ref().is_some_and(|p| p.exists()) {
                continue;
            }
            let Ok(project) = self.store.get_project(card.project_id) else {
                continue;
            };
            let wt = worktree_path(&project.path, card.id);
            if wt.exists() {
                let _ = self.git.remove_worktree(&project.path, &wt).await;
                let _ = std::fs::remove_dir_all(&wt);
            }
            if self
                .git
                .worktree_add_existing(&project.path, &branch, &wt)
                .await
                .is_ok()
            {
                if let Ok(updated) = self.store.mutate_card(card.id, |c| {
                    c.worktree_path = Some(wt.clone());
                    c.updated_at = now_millis();
                    Ok(())
                }) {
                    let _ = self.evt_tx.unbounded_send(ExecutorEvent::updated(updated));
                }
            }
        }
    }

    /// Park a card whose launch failed before any run backed it. The caller
    /// already moved it into a running state (`start_run` applies the transition
    /// before `launch`), so a bare `Err` would strand it mid-column with nothing
    /// running. `AgentError` is legal from every running state, so the card lands
    /// in `Failed { previous }` and Retry recovers it. Returns the error to
    /// return, which the dispatch loop turns into an error toast.
    pub(super) async fn fault_run(&self, card: &Card, message: String) -> CoreError {
        let demoted = apply_transition(
            &self.store,
            &self.evt_tx,
            card.id,
            Transition::AgentError {
                message: message.clone(),
            },
        )
        .is_ok();
        // A `Failed` park `run_actor` never sees: a mid-gate launch (e.g. a
        // validation fix run) deliberately kept the previous run's preview
        // alive, so light-stop it here.
        if demoted {
            self.reap_idle_preview(card.id).await;
        }
        CoreError::other(message)
    }

    /// Fetch `origin` before a cut point is computed. Failure is non-fatal — the
    /// last-fetched tracking ref (or the local branch) still lets work start —
    /// but it must not be silent: an installed launch nulls stdout/stderr, so a
    /// stale cut had no user-visible signal at all.
    pub(super) async fn fetch_origin_or_toast(&self, card: &Card, project: &Project) {
        let Err(e) = self.git.fetch(&project.path, "origin").await else {
            return;
        };
        tracing::warn!("card {}: fetching origin failed: {e}", card.id);
        // A project with no `origin` at all is a local-only repo, not a failed
        // refresh: the fetch "failing" there is the steady state, and the toast's
        // text ("branching from the last fetched origin/…") would be false. Keep
        // the log line, skip the toast — otherwise every single run leaves a
        // persisting warning for the user to dismiss.
        if !self.has_origin(&project.path).await {
            return;
        }
        // The app's reducer drops `card_id` and pushes toasts onto one global
        // queue, so the text has to name the card itself. `Warning` persists
        // until dismissed; info/success auto-dismiss.
        let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
            card.id,
            Severity::Warning,
            format!(
                "\u{201c}{}\u{201d}: couldn't refresh origin \u{2014} branching from the last \
                 fetched origin/{}, which may be behind. {e}",
                card.title,
                project.config.effective_base_branch(),
            ),
        ));
    }

    /// [`Self::ensure_design_worktree`] for a launch: no fallback to the main
    /// checkout — a design run that can't get a fresh tree parks the card in
    /// `Failed` (recoverable with Retry) rather than quietly planning against
    /// stale code. Shared by the plan/investigate and pre-worktree Q&A arms.
    async fn design_dir_or_fault(
        &self,
        card: &Card,
        project: &Project,
        resume: bool,
    ) -> Result<PathBuf> {
        match self.ensure_design_worktree(card, project, resume).await {
            Ok(wt) => Ok(wt),
            Err(e) => Err(self
                .fault_run(
                    card,
                    format!("couldn't prepare a fresh design worktree: {e}"),
                )
                .await),
        }
    }

    /// Whether the repo has an `origin` remote configured. Backends that don't
    /// model remotes report an empty URL and are treated as having none.
    async fn has_origin(&self, repo: &Path) -> bool {
        self.git
            .remote_url(repo, "origin")
            .await
            .map(|u| !u.trim().is_empty())
            .unwrap_or(false)
    }

    /// Create a throwaway DETACHED worktree at a freshly fetched `origin/<base>`
    /// for a read-only design run (plan / investigate / pre-worktree Q&A) to
    /// read. The user's main checkout sits wherever their last pull left it, and
    /// a plan written against a stale tree rides verbatim into the implement
    /// prompt — so the design phase takes the same cut point the implement phase
    /// does. Not persisted on the card: it's torn down when the run ends.
    ///
    /// Deliberately does NOT run the project's worktree setup script — design
    /// runs are read-only and stay fast.
    pub(super) async fn ensure_design_worktree(
        &self,
        card: &Card,
        project: &Project,
        resume: bool,
    ) -> Result<PathBuf> {
        let wt = design_worktree_path(&project.path, card.id);
        // A `--resume` turn must land in the same cwd its conversation started
        // in, so an existing tree is reused as-is rather than re-cut.
        if resume && wt.exists() {
            return Ok(wt);
        }
        self.fetch_origin_or_toast(card, project).await;
        let base = crate::infra::git::remote_tracking_base(
            &project.path,
            project.config.effective_base_branch(),
        );
        // Clear any stale tree left by a run that never got to tear its own down.
        // Retrying, like the card-worktree pre-clean: a dev server or indexer
        // briefly holding the tree would otherwise leave a registered stale
        // worktree and fail the run outright.
        if wt.exists() {
            let _ = self.remove_worktree_retrying(&project.path, &wt).await;
            let _ = std::fs::remove_dir_all(&wt);
        }
        // DETACHED: the local counterpart of `origin/<base>` is normally checked
        // out in the main tree, so a branch-claiming add would fail.
        self.git
            .worktree_add_detached(&project.path, &wt, &base)
            .await?;
        Ok(wt)
    }

    /// Create the card's isolated worktree + branch and persist them onto the
    /// card. Shared by plan-approval and the "no plan" start path.
    ///
    /// The branch is cut from `origin/<base>` (freshly fetched) when that
    /// remote-tracking ref exists, not from the local base: the local checkout
    /// can sit arbitrarily far behind the remote, and the PR this card becomes
    /// targets the remote base. Only a repo with no `origin/<base>` at all
    /// falls back to the local branch name.
    pub(super) async fn ensure_worktree(&self, card_id: Uuid) -> Result<Card> {
        let card = self.store.get_card(card_id)?;
        let project = self.store.get_project(card.project_id)?;
        // Refresh origin so the cut point is the *current* remote base, not
        // wherever it sat at the last pull. Non-fatal: offline, the last-fetched
        // remote-tracking ref (or the local branch) still lets work start — but
        // the user gets a toast, since a silently stale cut is invisible.
        self.fetch_origin_or_toast(&card, &project).await;
        let base = crate::infra::git::remote_tracking_base(
            &project.path,
            project.config.effective_base_branch(),
        );
        let (branch, worktree) = self.cut_card_worktree(&project, &card, &base).await?;
        self.store.mutate_card(card_id, |c| {
            c.branch = Some(branch.clone());
            c.worktree_path = Some(worktree.clone());
            c.updated_at = now_millis();
            Ok(())
        })
    }

    /// Cut the card's own `usine/` branch at `cut_point` in a fresh worktree —
    /// the shared middle of [`Self::ensure_worktree`] and branch adoption.
    /// Persists nothing; the caller decides what lands on the card.
    pub(super) async fn cut_card_worktree(
        &self,
        project: &Project,
        card: &Card,
        cut_point: &str,
    ) -> Result<(String, PathBuf)> {
        let branch = format!("usine/{}", slug(&card.title, card.id));
        let worktree = worktree_path(&project.path, card.id);
        // Pre-clean any stale worktree/dir and lingering same-named branch from a
        // discarded attempt (e.g. a `back_to_start` whose worktree resisted
        // removal). The branch name is derived deterministically from the card, so
        // without this the `git worktree add -b <branch> <path>` below would fail
        // with "branch already exists" / "path already exists" and wedge the card
        // in the starting block. The branch is freshly cut from `cut_point` here,
        // so nothing of value is discarded.
        if worktree.exists() {
            let _ = self
                .remove_worktree_retrying(&project.path, &worktree)
                .await;
            let _ = std::fs::remove_dir_all(&worktree);
        }
        let _ = self.git.delete_branch(&project.path, &branch).await;
        self.git
            .create_worktree(&project.path, &branch, &worktree, cut_point)
            .await?;
        Ok((branch, worktree))
    }

    /// Answer a pending intervention. An interactive run (the simulator) gets the
    /// answer forwarded over its live control channel and continues in place. A
    /// one-shot real run is already gone by the time the user answers, so we
    /// instead resume its session (`claude --resume` / `codex exec resume`) —
    /// or relaunch with the answer in-context (no session) — as a fresh turn.
    pub(super) async fn answer(&self, card_id: Uuid, text: String) -> Result<()> {
        let card = self.store.get_card(card_id)?;
        let pending = card.state.intervention().cloned();
        // Record the clarifying exchange for a possible later "back to start".
        if let Some(iv) = &pending {
            self.record_qa(card_id, format!("Q: {}\nA: {}", iv.question, text.trim()));
        }
        let has_live = lock(&self.runs).contains_key(&card_id);
        // Move the card back to Running.
        let card = self.apply(card_id, Transition::AnswerIntervention)?;

        if has_live {
            if let Some((_, control)) = lock(&self.runs).get(&card_id) {
                let _ = control.unbounded_send(RunControl::Answer { text });
            }
            return Ok(());
        }

        // One-shot provider: resume with the answer as the next turn.
        let mode = match &card.state {
            CardState::Designing(_) => RunMode::Plan,
            CardState::Investigating(_) => RunMode::Investigate,
            CardState::Implementing(_) => RunMode::Implement,
            // A conflict-resolution run that asked rather than guessing. The
            // merge is still in progress in the worktree — deliberately NOT
            // re-established here: re-cutting it would destroy that merge, and
            // `launch`'s tripwire already errors clearly if it went missing.
            CardState::PrReview(PrReviewSub::ApplyingFixes) => RunMode::ApplyFixes,
            // An update (or a conflict resolution run as one) that asked: same
            // story, the merge and its brief are still in place.
            CardState::Updating {
                sub: RunSub::Running,
                ..
            } => RunMode::ApplyFixes,
            _ => return Ok(()),
        };
        let resume = card.last_session.clone();
        let plan = if mode == RunMode::Implement {
            self.store.get_plan(card_id).unwrap_or(None)
        } else {
            None
        };
        let answer = answer_extra(pending.as_ref(), &text, plan.as_deref(), mode);
        // A fix run's task lives entirely in its launch extra, and a resumed
        // process may be a fresh one — restate the stashed conflict brief ahead
        // of the answer, exactly as `relaunch` does for a retry.
        let extra = match mode {
            RunMode::ApplyFixes => match self.store.get_fix_extra(card_id).unwrap_or(None) {
                Some(task) => format!("{task}\n\n{answer}"),
                None => answer,
            },
            _ => answer,
        };
        self.launch(card, mode, Some(extra), resume).await
    }

    pub(super) async fn cancel(&self, card_id: Uuid) -> Result<()> {
        // A queued launch has no runs-map entry to cancel — drop it from the
        // queue first, or the pump would later start a run for the card this
        // cancel is about to park.
        self.purge_queued(card_id);
        let prior = self.store.get_card(card_id)?.state;
        // Stopping an update — live, parked on a question, or faulted — rolls
        // the merge back. Matched on the raw state: `effective()` would see
        // through the wrapper to the parked gate underneath.
        let is_update = match &prior {
            CardState::Updating { .. } => true,
            CardState::Failed { previous, .. } => matches!(**previous, CardState::Updating { .. }),
            _ => false,
        };
        // The rollback runs well after the card is back at its gate (it waits
        // for the old process first), and Cancel itself is never claimed — so
        // a fresh "Update from base" clicked meanwhile could merge, only for
        // this rollback to reset its merge or forget its origin. Claim the
        // card *before* it leaves `Updating` and hold it through the rollback:
        // a command clicked in that window is dropped as a duplicate. Taken
        // best-effort — an exclusive command already holding it can't be the
        // new update (its state guard sees `Updating`), so go on without.
        let _update_claim = is_update
            .then(|| super::claim(&self.in_flight, &self.evt_tx, card_id))
            .flatten();
        let update_origin = if is_update {
            self.store.get_update_origin(card_id).unwrap_or(None)
        } else {
            None
        };
        let run_id = lock(&self.runs).get(&card_id).map(|(rid, control)| {
            let _ = control.unbounded_send(RunControl::Cancel);
            *rid
        });
        // Step back to where the run was entered from (the plan, the review
        // gate, the conclusion) when that's recorded, else to the starting
        // block. Read and applied in one mutation so the target can't be stale.
        // Tolerate the race where the run finished (and transitioned) a beat
        // before the cancel landed: there's simply nothing to cancel.
        let landed = match self.store.mutate_card(card_id, |c| {
            c.state = transition(&c.state, stop_transition(c))?;
            c.entered_from = None;
            unrecord_abandoned_round(c);
            c.updated_at = now_millis();
            Ok(())
        }) {
            Ok(card) => card,
            Err(CoreError::IllegalTransition(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let _ = self
            .evt_tx
            .unbounded_send(ExecutorEvent::updated(landed.clone()));
        // An abandoned change request must not mark a later, unrelated run as
        // a change run. Dropped only once the cancel has actually landed: a
        // finalize racing this cancel still reads the note after its commit,
        // and a run that just failed keeps it for its Retry. A cancelled run
        // never finalizes, so nothing needs it gone any sooner.
        if matches!(
            prior.effective(),
            CardState::Implementing(_)
                | CardState::PrReview(
                    PrReviewSub::ApplyingChange
                        | PrReviewSub::ApplyingFixes
                        | PrReviewSub::AwaitingAnswer(_)
                )
        ) {
            let _ = self.store.set_pending_change(card_id, "");
        }
        // A cancelled fix/change run dies mid-write, leaving half-applied edits
        // uncommitted in the worktree. Discard them: the next fix run's
        // `commit_all` (a `git add -A`) would otherwise sweep them into its own
        // commit — and, on an open PR, push them.
        // A stopped implementing run never commits either, so discarding puts
        // the worktree back at the commit it started from — the review gate's,
        // when Stop steps back there.
        if matches!(
            prior,
            CardState::Implementing(_)
                | CardState::AwaitingReview(
                    ReviewSub::ApplyingFixes | ReviewSub::FixingValidation { .. }
                )
                | CardState::PrReview(
                    PrReviewSub::ApplyingFixes
                    | PrReviewSub::ApplyingChange
                    // Abandoning an outstanding conflict question: unwind the
                    // half-resolved merge rather than leaving it for the next
                    // run's `git add -A` to sweep up.
                    | PrReviewSub::AwaitingAnswer(_)
                )
        ) {
            self.discard_cancelled_run_edits(card_id, run_id).await;
        }
        if is_update {
            let _ = self.store.set_pending_change(card_id, "");
            let _ = self.store.set_fix_extra(card_id, None);
            let _ = self.store.take_pending_fix_qa(card_id);
            self.roll_back_update(card_id, run_id, update_origin.as_deref())
                .await;
            // Only forget the origin this cancel rolled back from: one that
            // changed meanwhile belongs to a newer update, whose own Cancel
            // still needs it.
            if self.store.get_update_origin(card_id).unwrap_or(None) == update_origin {
                let _ = self.store.set_update_origin(card_id, None);
                let _ = self
                    .evt_tx
                    .unbounded_send(ExecutorEvent::update_progress(card_id, ""));
            }
            self.reap_idle_preview(card_id).await;
        }
        if matches!(prior, CardState::Implementing(_)) {
            // An implementing run auto-starts the card's preview and nothing
            // else stops it on a cancel; park it like the pipeline does.
            self.reap_idle_preview(card_id).await;
            if matches!(
                landed.state,
                CardState::Designing(DesignSub::AwaitingApproval { .. })
            ) {
                self.undo_plan_approval(card_id).await;
            }
        }
        // A one-shot design run parked on a question already dropped its runs-map
        // entry when it tore down, so no actor is left to sweep its detached
        // scratch tree — and `ensure_design_worktree` deliberately keeps an
        // existing tree alive for the resumed answer. Cancelling abandons that
        // conversation, so the tree is dead: remove it here. Skipped while a run
        // is still live — that actor owns the path and cleans up itself.
        if run_id.is_none()
            && matches!(
                prior,
                CardState::Designing(_) | CardState::Investigating(_) | CardState::Answering { .. }
            )
        {
            cleanup_design_worktree(&self.store, &self.git, card_id).await;
        }
        Ok(())
    }

    /// Stop stepped an implementing run back to its plan: undo what
    /// `approve_plan` set up (the saved plan, the worktree and branch), so
    /// approving again starts from a clean cut. The worktree is forgotten only
    /// once it's actually gone, like `back_to_start`; a leftover is cleared by
    /// the next approval's `cut_card_worktree` anyway.
    ///
    /// Runs well after Stop landed (the wait for the old process, the preview
    /// stop), and Stop holds no claim — so a re-Approve may have got in first.
    /// Take the card's claim for the teardown (a re-Approve clicked meanwhile
    /// is dropped as a duplicate), then back off unless the card is still
    /// parked on its plan with no run in the slot: the worktree and branch
    /// would otherwise be a live run's. Backing off leaves the leftovers to the
    /// next approval's re-cut.
    async fn undo_plan_approval(&self, card_id: Uuid) {
        let Some(_claim) = super::claim(&self.in_flight, &self.evt_tx, card_id) else {
            return;
        };
        let parked = |c: &Card| {
            matches!(
                c.state,
                CardState::Designing(DesignSub::AwaitingApproval { .. })
            )
        };
        let Ok(card) = self.store.get_card(card_id) else {
            return;
        };
        if !parked(&card) || lock(&self.runs).contains_key(&card_id) {
            return;
        }
        let _ = self.store.delete_plan(card_id);
        let worktree_gone = match self.store.get_project(card.project_id) {
            Ok(project) => {
                self.teardown_card_worktrees(&project.path, &card, true)
                    .await
            }
            Err(_) => true,
        };
        if !worktree_gone {
            let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Warning,
                "Back to the plan, but its worktree couldn't be removed — \
                 it will be cleared out on the next approval.",
            ));
            return;
        }
        if let Ok(updated) = self.store.mutate_card(card_id, |c| {
            if !parked(c) {
                return Err(CoreError::IllegalTransition(
                    "card left its plan during the undo".into(),
                ));
            }
            c.worktree_path = None;
            c.branch = None;
            c.updated_at = now_millis();
            Ok(())
        }) {
            let _ = self.evt_tx.unbounded_send(ExecutorEvent::updated(updated));
        }
    }

    /// After cancelling a write run, wait for its child to actually die (the
    /// runs-map slot clears when the actor ends), then discard whatever
    /// uncommitted edits it left in the card's isolated worktree. Backs off if
    /// the slot is still held after the grace period or a newer run has claimed
    /// it — never reset a tree a live run may be writing to. Also drops the
    /// stashed "Fix applied" log lines: the cancelled run fixed nothing.
    async fn discard_cancelled_run_edits(&self, card_id: Uuid, cancelled: Option<Uuid>) {
        let _ = self.store.take_pending_fix_qa(card_id);
        if !self.await_run_exit(card_id, cancelled).await {
            return;
        }
        let Ok(card) = self.store.get_card(card_id) else {
            return;
        };
        let Ok(project) = self.store.get_project(card.project_id) else {
            return;
        };
        // Only ever reset the card's ISOLATED worktree — never the main
        // working copy (same guard as `finalize_run`'s commit).
        let Some(dir) = card.worktree_path.filter(|d| *d != project.path) else {
            return;
        };
        if let Err(e) = self.git.discard_changes(&dir).await {
            let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Warning,
                format!("couldn't discard the cancelled run's edits: {e}"),
            ));
        }
    }

    /// Wait for the cancelled run `cancelled` to release the card's runs-map
    /// slot (its actor ends once the child dies). `false` when the slot is
    /// still held after the grace period, or a newer run holds it — the
    /// worktree may be a live run's, so the caller must not touch it.
    async fn await_run_exit(&self, card_id: Uuid, cancelled: Option<Uuid>) -> bool {
        if cancelled.is_none() {
            return true;
        }
        for _ in 0..100 {
            if lock(&self.runs)
                .get(&card_id)
                .map(|(rid, _)| Some(*rid) != cancelled)
                .unwrap_or(true)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        !lock(&self.runs).contains_key(&card_id)
    }

    /// Undo a stopped (or abandoned) update from the base: rewind the branch
    /// to its pre-merge commit, so no orphan merge commit is left behind —
    /// but only when nothing past it has been published (see
    /// [`GitOps::rewind_unpublished`]); nothing is ever force-pushed. Otherwise
    /// fall back to discarding the run's uncommitted edits, which also aborts
    /// a merge still in progress, and say why a committed merge was kept.
    async fn roll_back_update(&self, card_id: Uuid, cancelled: Option<Uuid>, origin: Option<&str>) {
        if !self.await_run_exit(card_id, cancelled).await {
            return;
        }
        // A newer update took over the worktree meanwhile (see `cancel`'s
        // claim): its merge is not ours to undo.
        if self
            .store
            .get_update_origin(card_id)
            .unwrap_or(None)
            .as_deref()
            != origin
        {
            return;
        }
        let Ok(card) = self.store.get_card(card_id) else {
            return;
        };
        let Ok(project) = self.store.get_project(card.project_id) else {
            return;
        };
        // Only ever reset the card's ISOLATED worktree (see `finalize_run`).
        let Some(dir) = card.worktree_path.clone().filter(|d| *d != project.path) else {
            return;
        };
        if let (Some(origin), Some(branch)) = (origin, &card.branch) {
            if let Ok(true) = self.git.rewind_unpublished(&dir, branch, origin).await {
                return;
            }
        }
        if let Err(e) = self.git.discard_changes(&dir).await {
            let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Warning,
                format!("couldn't discard the cancelled update's edits: {e}"),
            ));
            return;
        }
        let head = self.git.head_sha(&dir).await.unwrap_or_default();
        let kept_merge = match origin {
            // Backends that don't model history report no head: no claim.
            Some(origin) => !head.is_empty() && !same_commit(&head, origin),
            None => false,
        };
        if kept_merge {
            let base = project.config.effective_base_branch();
            let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Warning,
                format!(
                    "Kept the merge of {base}: it's already on the remote, so rolling it back \
                     would rewrite shared history."
                ),
            ));
        }
    }

    /// Send a card back to the starting block for a clean re-run. Any live run is
    /// cancelled and the isolated worktree torn down so a fresh start can't
    /// collide with the existing branch; the captured clarifying Q&A and change
    /// requests are folded into the description so the re-run keeps that context.
    pub(super) async fn back_to_start(&self, card_id: Uuid) -> Result<()> {
        // Stop any active run + preview so nothing keeps mutating (or writing into)
        // the card underneath us — the preview first, so its dev server stops
        // writing into the worktree we're about to discard (else git can leave it
        // "Directory not empty").
        self.teardown_card_runtime(card_id).await;
        let card = self.store.get_card(card_id)?;
        // Best-effort teardown of the discarded attempt's git artifacts (worktree,
        // then branch — git refuses to delete a branch still checked out). If the
        // worktree resisted removal, keep the card pointing at it and its branch
        // rather than orphaning them: `ensure_worktree` pre-cleans the stale
        // worktree on the next start, and keeping the reference lets a later
        // delete/merge find it. On success we clear both below.
        let worktree_gone = match self.store.get_project(card.project_id) {
            Ok(project) => {
                self.teardown_card_worktrees(&project.path, &card, true)
                    .await
            }
            // No project to remove anything in — treat as nothing to keep.
            Err(_) => true,
        };
        // The plan describes the attempt being discarded. Dropping it with the rest
        // of the run artifacts keeps a stale plan out of the next run's prompt (a
        // re-plan saves a fresh one; a "skip plan" re-run rightly has none). The
        // hand-off recaps that same discarded attempt, so it goes too.
        let _ = self.store.delete_plan(card_id);
        // The Agent Chat log describes the discarded attempt too.
        let _ = self.store.delete_answer(card_id);
        let _ = self.evt_tx.unbounded_send(ExecutorEvent::answers_updated(
            card_id,
            CardAnswers::default(),
        ));
        // Same for a discarded investigation's stashed round context, and for a
        // discarded fix run's stashed task and not-yet-earned "Fix applied"
        // log lines.
        let _ = self.store.set_investigation_extra(card_id, None);
        let _ = self.store.set_fix_extra(card_id, None);
        let _ = self.store.take_pending_fix_qa(card_id);
        let _ = self.store.take_pending_fix_items(card_id);
        let _ = self
            .store
            .set_fix_report(card_id, &crate::agent::fixes::FixReport::default());
        let _ = self
            .evt_tx
            .unbounded_send(ExecutorEvent::fix_report_updated(
                card_id,
                crate::agent::fixes::FixReport::default(),
            ));
        // A worktree that resisted removal keeps its scenario file; drop it so
        // the next start's sync can't resurrect the discarded attempt's data.
        if let Some(wt) = card.worktree_path.as_deref() {
            let _ = std::fs::remove_file(wt.join(crate::agent::testing::SCENARIO_FILE));
        }
        let _ = self.store.set_handoff(card_id, &Handoff::default());
        let _ = self
            .evt_tx
            .unbounded_send(ExecutorEvent::handoff_updated(card_id, Handoff::default()));
        let updated = self.store.mutate_card(card_id, |c| {
            if !c.qa_log.is_empty() {
                c.description = fold_qa(&c.description, &c.qa_log);
                c.qa_log.clear();
            }
            c.investigation_rounds.clear();
            // The scenario data was written for the implementation being
            // discarded (the worktree file goes with the worktree).
            c.scenario_script = None;
            c.state = transition(&c.state, Transition::ResetToStart)?;
            // A genuine do-over: drop the run artifacts so the next Start is fresh.
            c.last_session = None;
            c.entered_from = None;
            c.pr = None;
            // The PR-derived caches describe the PR just dropped; kept, a
            // brand-new PR from the next attempt would inherit them — e.g.
            // reach `ReadyToMerge` still wearing the old PR's `Conflicting`
            // and offer "Resolve conflicts" instead of Merge.
            c.reviewer_comment_count = 0;
            c.comment_count = 0;
            c.unanswered_count = 0;
            c.reviews.clear();
            c.triaged_review_bodies.clear();
            c.checks = CheckStatus::None;
            c.ci_awaited_since = None;
            c.mergeable = Mergeable::Unknown;
            c.mergeable_stale_since = None;
            c.pr_polled_at = 0;
            c.local_merge_conflict = false;
            c.cost = crate::Cost::ZERO;
            // Only forget the worktree/branch once they're actually gone, so a
            // worktree that resisted removal isn't leaked out of the card's memory.
            if worktree_gone {
                c.worktree_path = None;
                c.branch = None;
            }
            c.updated_at = now_millis();
            Ok(())
        })?;
        let _ = self.evt_tx.unbounded_send(ExecutorEvent::updated(updated));
        if !worktree_gone {
            let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Warning,
                "Reset to the starting block, but the previous worktree couldn't be removed — \
                 it will be cleared out on the next start.",
            ));
        }
        Ok(())
    }

    /// Stop a card's live activity ahead of tearing down (or discarding) its
    /// artifacts: cancel any active agent run and reap any running preview (and its
    /// isolated infra). Shared by `back_to_start`, `mark_done`, and card deletion.
    pub(super) async fn teardown_card_runtime(&self, card_id: Uuid) {
        self.purge_queued(card_id);
        if let Some((_, control)) = lock(&self.runs).get(&card_id) {
            let _ = control.unbounded_send(RunControl::Cancel);
        }
        let _ = self.stop_preview(card_id).await;
    }

    /// Remove a card's git worktrees — its isolated one plus any leftover detached
    /// scratch trees (design, self-review) — and, when `delete_branch` is set and the isolated
    /// worktree is actually gone, its branch. Returns whether the isolated worktree
    /// is now removed, so callers can decide whether to keep pointing at it.
    /// Best-effort throughout; keyed off deterministic paths so it finds the
    /// scratch tree even though it's never persisted on the card.
    pub(super) async fn teardown_card_worktrees(
        &self,
        repo: &Path,
        card: &Card,
        delete_branch: bool,
    ) -> bool {
        // A design or self-review run interrupted by a cancel/crash/quit can strand
        // its detached scratch tree; nothing references it, so clean it by its
        // known path.
        for scratch in [
            self_review_worktree_path(repo, card.id),
            design_worktree_path(repo, card.id),
            local_merge_worktree_path(repo, card.id),
        ] {
            if scratch.exists() {
                let _ = self.git.remove_worktree(repo, &scratch).await;
                let _ = std::fs::remove_dir_all(&scratch);
            }
        }
        let mut worktree_gone = true;
        if let Some(worktree) = card.worktree_path.clone() {
            if self
                .remove_worktree_retrying(repo, &worktree)
                .await
                .is_err()
            {
                worktree_gone = false;
            }
        }
        // The branch can only be deleted once nothing has it checked out.
        if delete_branch && worktree_gone {
            if let Some(branch) = card.branch.clone() {
                let _ = self.git.delete_branch(repo, &branch).await;
            }
        }
        worktree_gone
    }

    /// Remove a card's worktree, retrying once after a short pause. Even with the
    /// preview reaped first, a dev server can have in-flight writes (or a stray
    /// watcher) that momentarily re-populate a directory git just emptied, which
    /// surfaces as "Directory not empty"; a second attempt once the writes settle
    /// clears it. Callers stop the preview first — this only covers the tail.
    pub(super) async fn remove_worktree_retrying(
        &self,
        repo: &Path,
        worktree: &Path,
    ) -> Result<()> {
        if self.git.remove_worktree(repo, worktree).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        self.git.remove_worktree(repo, worktree).await
    }

    /// Mark a card done (terminal) from any state. Cancels any active run and reaps
    /// any running preview; the card's branch/worktree/PR are left intact (the work
    /// may still be wanted). The preview must be stopped here: once the card is
    /// `Done` its inline preview controls disappear, so a dev server left running
    /// would have no stop path (and would keep holding ports + infra).
    pub(super) async fn mark_done(&self, card_id: Uuid) -> Result<()> {
        self.teardown_card_runtime(card_id).await;
        let prior = self.store.get_card(card_id)?;
        self.apply(card_id, Transition::MarkDone)?;
        // An implement run that concluded "nothing to do" — by verdict, or by
        // failing "without changing any files" (whose message suggests Mark
        // done) — left an empty worktree and `usine/` branch behind. Agreeing
        // with it means they'll never be used, so remove them — but only when
        // they really are empty: an edit the user made in the meantime, or an
        // earlier attempt's commits, are never thrown away.
        if matches!(
            prior.state,
            CardState::NothingToDo {
                phase: NoWorkPhase::Implement,
                ..
            }
        ) || matches!(&prior.state, CardState::Failed { previous, .. }
            if matches!(previous.as_ref(), CardState::Implementing(_)))
        {
            self.drop_empty_worktree(&prior).await;
        }
        let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
            card_id,
            Severity::Success,
            "Marked done",
        ));
        Ok(())
    }

    /// Remove `card`'s worktree and branch when they hold nothing: a clean
    /// tree (a missing worktree dir counts as clean) and no commits beyond the
    /// base. Anything uncertain (a git error) keeps them. Clears the card's pointers once they're gone.
    async fn drop_empty_worktree(&self, card: &Card) {
        let Ok(project) = self.store.get_project(card.project_id) else {
            return;
        };
        let Some(dir) = card.worktree_path.clone().filter(|d| *d != project.path) else {
            return;
        };
        let base = crate::infra::git::remote_tracking_base(
            &project.path,
            project.config.effective_base_branch(),
        );
        let (clean, empty) = if dir.exists() {
            (
                matches!(self.git.uncommitted_patch(&dir).await, Ok(p) if p.is_empty())
                    && matches!(self.git.untracked_files(&dir).await, Ok(f) if f.is_empty()),
                matches!(self.git.branch_has_commits(&dir, &base).await, Ok(false)),
            )
        } else {
            // The worktree dir was removed by hand (or lost to a crash): there
            // is no tree to hold edits, so only the branch itself can carry
            // work — read it from the main repo.
            let Some(branch) = card.branch.as_deref() else {
                return;
            };
            (
                true,
                matches!(
                    self.git.ref_has_commits(&project.path, branch, &base).await,
                    Ok(false)
                ),
            )
        };
        if !(clean && empty) {
            return;
        }
        if self
            .teardown_card_worktrees(&project.path, card, true)
            .await
        {
            if let Ok(updated) = self.store.mutate_card(card.id, |c| {
                c.worktree_path = None;
                c.branch = None;
                c.updated_at = now_millis();
                Ok(())
            }) {
                let _ = self.evt_tx.unbounded_send(ExecutorEvent::updated(updated));
            }
        }
    }

    /// Re-run the phase that reached a `NothingToDo` verdict, with the verdict
    /// and the user's note as context: overruling it (`reconsider: false`), or
    /// asking the agent to re-evaluate with the user's message (`true`).
    pub(super) async fn proceed_anyway(
        &self,
        card_id: Uuid,
        note: String,
        reconsider: bool,
    ) -> Result<()> {
        let card = self.store.get_card(card_id)?;
        let CardState::NothingToDo {
            phase, explanation, ..
        } = card.state.clone()
        else {
            return Err(CoreError::IllegalTransition(
                "can only proceed anyway from a \"nothing to do\" verdict".into(),
            ));
        };
        let extra = if reconsider {
            if note.trim().is_empty() {
                return Err(CoreError::IllegalTransition(
                    "nothing to send: write a message for the agent first".into(),
                ));
            }
            // Read the log before recording this round so it isn't listed
            // twice (once as an earlier round, once as the reply).
            super::reconsider_extra(phase, &explanation, &card.qa_log, &note)
        } else {
            super::proceed_extra(&explanation, &card.qa_log, &note)
        };
        // Keep the user's note — paired with the verdict it answers, so a later
        // round sees what the agent already said about it — for the next
        // round's prompt and a later "back to start" fold.
        if !note.trim().is_empty() {
            self.record_qa(card_id, super::no_work_round_entry(&explanation, &note));
        }
        match phase {
            NoWorkPhase::Plan => {
                self.start_run(
                    card_id,
                    RunMode::Plan,
                    Transition::ProceedAnyway,
                    Some(extra),
                )
                .await
            }
            NoWorkPhase::Implement => {
                // Reuse the empty worktree the verdict left behind; re-cut it
                // when it's gone (an app restart, a manual removal).
                let has_worktree = card.branch.is_some()
                    && card.worktree_path.as_ref().is_some_and(|p| p.exists());
                if !has_worktree {
                    self.ensure_worktree(card_id).await?;
                }
                let card = self.apply(card_id, Transition::ProceedAnyway)?;
                let plan = self.store.get_plan(card_id).unwrap_or(None);
                let extra = match plan {
                    Some(plan) => format!("Approved plan:\n{plan}\n\n{extra}"),
                    None => extra,
                };
                self.launch(card, RunMode::Implement, Some(extra), None)
                    .await
            }
        }
    }

    /// Append a clarifying exchange to the card's restart log (best-effort: the
    /// log is context — handed to later change, question, review and triage
    /// runs and folded in by "back to start" — so a failure is benign).
    pub(super) fn record_qa(&self, card_id: Uuid, entry: String) {
        let _ = self.store.mutate_card(card_id, |c| {
            c.qa_log.push(entry.clone());
            Ok(())
        });
    }

    pub(super) async fn retry(&self, card_id: Uuid) -> Result<()> {
        let card = self.apply(card_id, Transition::Retry)?;
        // Both real CLIs can resume the actual conversation via the session /
        // thread id captured at Started (`claude --resume` / `codex exec
        // resume`); with no session this stays None and the run simply
        // re-launches with full context. A resume that errors falls back to a
        // fresh run (see `run_actor`'s is_resume arm).
        let resume = card.last_session.clone();
        self.relaunch(card, resume).await
    }

    /// Re-launch the card's current (running) phase, optionally `--resume`-ing
    /// the agent session. The run always carries full context (plan + a
    /// continue-from-worktree note) so it's correct even when the killed session
    /// saved nothing. Read-only phases (plan / self-review / triage) are stateless
    /// single turns, so they re-run fresh.
    pub(super) async fn relaunch(&self, card: Card, resume: Option<String>) -> Result<()> {
        self.relaunch_inner(card, resume, false).await
    }

    /// Continue the card's running phase after its usage source cut the run
    /// off (see `run_actor`): `relaunch`, but `resume` (the cut-off run's own
    /// session) is kept in every mode — a read-only run is mid-thought, not a
    /// stateless turn to redo — and the run is told why it stopped. The scratch
    /// trees sit at a fixed path per card, so the resumed conversation lands in
    /// the cwd it began in; a resume that fails still falls back to a fresh run
    /// (`run_actor`'s is_resume arm).
    pub(super) async fn continue_cut_off(&self, card: Card, resume: Option<String>) -> Result<()> {
        self.relaunch_inner(card, resume, true).await
    }

    async fn relaunch_inner(
        &self,
        mut card: Card,
        resume: Option<String>,
        cut_off: bool,
    ) -> Result<()> {
        let card_id = card.id;
        // A cut-off run is told why it stopped, on top of its usual extra.
        let with_note = |extra: Option<String>| -> Option<String> {
            if !cut_off {
                return extra;
            }
            Some(match extra {
                Some(e) => format!("{e}\n\n{}", super::billing::LIMIT_CONTINUE_PROMPT),
                None => super::billing::LIMIT_CONTINUE_PROMPT.to_string(),
            })
        };
        // The validation check is a script, not an agent turn: re-run it
        // directly (the handler continues the gate at the restored attempt).
        if matches!(
            card.state,
            CardState::AwaitingReview(ReviewSub::Validating { .. })
        ) {
            return self.run_validation(card_id).await;
        }
        // An interrupted question run: the payload (question + the state it was
        // asked from) lives in `Answering`, so rebuild the exact prompt
        // `ask_question` built and re-run it fresh — read-only single turn, no
        // resume, same policy as the other read-only phases below.
        if let CardState::Answering { previous, question } = card.state.clone() {
            if matches!(
                *previous,
                CardState::PrReview(PrReviewSub::Idle) | CardState::ReadyToMerge
            ) {
                // Mirror `ask_question`: the agent must look at the PR's
                // actual branch, re-established here in case it went missing.
                self.ensure_branch_worktree(card_id).await?;
                card = self.store.get_card(card_id)?;
            }
            let stored_plan = self.store.get_plan(card_id).unwrap_or(None);
            let project = self.store.get_project(card.project_id)?;
            let base = project.config.effective_base_branch();
            let Some((stage, plan)) = question_context(&card, &previous, base, stored_plan) else {
                // No prompt can be rebuilt from this `previous` (it should
                // always be a legal question entry point — see `ask_question`).
                // Restore it rather than leaving the card parked in a running
                // `Answering` with no run behind it and no way out but Cancel.
                self.apply(card_id, Transition::QuestionAnswered)?;
                let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
                    card_id,
                    Severity::Warning,
                    "Couldn't re-run the interrupted question; the card was restored to where \
                     it was asked from.",
                ));
                return Ok(());
            };
            let extra = question_extra(&stage, plan.as_deref(), &card.qa_log, &question);
            let resume = if cut_off { resume } else { None };
            return self
                .launch(card, RunMode::Question, with_note(Some(extra)), resume)
                .await;
        }
        let mode = match &card.state {
            CardState::Designing(_) => RunMode::Plan,
            CardState::Investigating(_) => RunMode::Investigate,
            CardState::Implementing(_) => RunMode::Implement,
            CardState::AwaitingReview(ReviewSub::Reviewing) => RunMode::Review,
            CardState::AwaitingReview(ReviewSub::ApplyingFixes) => RunMode::ApplyFixes,
            // The interrupted validation fix re-launches through the same
            // handler that started it, which rebuilds the fix prompt from the
            // output stored in the state.
            CardState::AwaitingReview(ReviewSub::FixingValidation { .. }) => {
                return self.fix_validation(card_id).await;
            }
            CardState::PrReview(PrReviewSub::FetchingComments) => RunMode::Triage,
            CardState::PrReview(PrReviewSub::ApplyingFixes) => RunMode::ApplyFixes,
            CardState::PrReview(PrReviewSub::ApplyingChange) => RunMode::ApplyFixes,
            // The stashed update brief restates the task below; an existing
            // worktree (with its merge in progress) is left as it is.
            CardState::Updating {
                sub: RunSub::Running,
                ..
            } => RunMode::ApplyFixes,
            _ => return Ok(()),
        };
        // Write runs must have an isolated worktree (the launch tripwire refuses to
        // run them in the main tree). Re-establish it before retrying/resuming in
        // case it went missing; a no-op when one already exists.
        if matches!(mode, RunMode::Implement | RunMode::ApplyFixes) {
            self.ensure_branch_worktree(card_id).await?;
            card = self.store.get_card(card_id)?;
        }
        let resume = if !cut_off
            && matches!(
                mode,
                RunMode::Plan
                    | RunMode::Review
                    | RunMode::Triage
                    | RunMode::Investigate
                    | RunMode::Question
            ) {
            None
        } else {
            resume
        };
        let extra = match mode {
            RunMode::Plan => None,
            // Re-run the round that faulted, not just the original question: a
            // follow-up round's context (prior conclusion + earlier rounds +
            // the user's ask) was stashed at launch, so a retried follow-up
            // doesn't silently overwrite it with a re-answer of round one.
            RunMode::Investigate => self.store.get_investigation_extra(card_id).unwrap_or(None),
            // A retried "Request changes" run restates the request: the resume
            // note alone would have the agent find finished work and change
            // nothing, the request forgotten.
            RunMode::Implement => {
                let plan = self.store.get_plan(card_id).unwrap_or(None);
                Some(
                    match self.store.get_pending_change(card_id).unwrap_or(None) {
                        Some(fb) => {
                            // `revise` already logged this request; keep it out
                            // of the "earlier exchanges" it is restated after.
                            let current = format!("Requested change: {}", fb.trim());
                            let prior = prior_exchanges_excluding(&card.qa_log, Some(&current));
                            format!(
                                "{}\n\n{}",
                                revise_extra(plan.as_deref(), &prior, &fb),
                                resume_extra(None)
                            )
                        }
                        None => resume_extra(plan.as_deref()),
                    },
                )
            }
            // A fix run's task lives entirely in its launch extra (the conflict
            // prompt, the picked review comments, a requested change, the
            // failing-checks logs) — restore the copy stashed at launch so the
            // retry can restate it. Without it the resumed agent finds finished
            // work, changes nothing, and the no-commit guard fails the run
            // again: an unwinnable retry loop.
            RunMode::ApplyFixes => Some(match self.store.get_fix_extra(card_id).unwrap_or(None) {
                Some(task) => format!("{task}\n\n{}", resume_extra(None)),
                None => resume_extra(None),
            }),
            RunMode::Review => {
                let project = self.store.get_project(card.project_id)?;
                let guide = crate::agent::review::find_review_prompt(&project.path);
                Some(format!(
                    "{guide}\n\n{}",
                    crate::agent::review::SELF_REVIEW_INSTRUCTION
                ))
            }
            RunMode::Triage => {
                let comments = self.store.get_pending_comments(card_id).unwrap_or_default();
                Some(triage_prompt(&comments))
            }
            // Unreachable: an interrupted question (`Answering`) is handled by
            // the early return above, which rebuilds its extra itself.
            RunMode::Question => None,
            RunMode::SessionFull | RunMode::SessionReadOnly => {
                return Err(card_cannot_run_session_mode())
            }
        };
        self.launch(card, mode, with_note(extra), resume).await
    }
}

/// Session modes belong to one-off sessions (`executor/session.rs`), never to
/// a card's launch path.
fn card_cannot_run_session_mode() -> CoreError {
    CoreError::other("a card can't run in a session mode")
}

/// Whether two (possibly abbreviated) shas name the same commit.
/// After Stop stepped a follow-up investigation back to its conclusion: forget
/// the round that follow-up recorded at launch. Kept, the restored conclusion
/// would show both as the current one and as an earlier round, and the
/// abandoned follow-up would reach the next round as already addressed.
fn unrecord_abandoned_round(c: &mut Card) {
    let CardState::Concluded { conclusion } = &c.state else {
        return;
    };
    let Some(round) = c.investigation_rounds.last() else {
        return;
    };
    if &round.conclusion != conclusion {
        return;
    }
    let entry = format!("Follow-up: {}", round.follow_up);
    if let Some(i) = c.qa_log.iter().rposition(|e| *e == entry) {
        c.qa_log.remove(i);
    }
    c.investigation_rounds.pop();
}

fn same_commit(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && (a.starts_with(b) || b.starts_with(a))
}

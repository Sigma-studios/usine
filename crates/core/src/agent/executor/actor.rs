//! The card run event loop: the actor task that pumps a provider's event
//! stream and the finalizers that commit/parse a completed run.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_actor(
    card_id: Uuid,
    run_id: Uuid,
    mode: RunMode,
    mut events: BoxStream<'static, AgentEvent>,
    store: Store,
    evt_tx: UnboundedSender<ExecutorEvent>,
    runs: RunMap,
    git: Arc<dyn GitOps>,
    is_resume: bool,
    interactive: bool,
    cmd_tx: UnboundedSender<ExecutorCommand>,
    executor: Weak<Executor>,
    // The run's concurrency slot (None for exempt modes). Held until the actor
    // ends (released just before a cut-off continuation); dropping it — however the run ends, including the mid-loop
    // NeedsInput teardown below — releases the slot and pumps the run queue.
    slot: Option<gate::SlotGuard>,
) {
    // Set when the usage source the run billed cut it off and the other one
    // can take over (see `Billing::meter`): the run is continued there once
    // this actor has cleaned up (see below).
    let mut continue_cut_off = false;
    // This run's own provider session, for that continuation to resume.
    // Read-only runs don't record theirs on the card (see `handle_event`).
    let mut run_session: Option<String> = None;
    // Whether the run has said anything yet: only an error before that is a
    // failed --resume (as in sessions). One after it — a usage limit or
    // credits running out mid-run — is the run's own failure, not a reason
    // to drop the conversation and redo the phase.
    let mut saw_output = false;
    loop {
        // One-shot runs get an idle watchdog: a hung child that never emits a
        // terminal event nor closes stdout would otherwise leak this actor + its
        // pump and park the card forever. Interactive (sim) runs idle on purpose
        // while parked on a question, so they're exempt.
        let evt = if interactive {
            match events.next().await {
                Some(evt) => evt,
                None => break,
            }
        } else {
            match tokio::time::timeout(RUN_IDLE_TIMEOUT, events.next()).await {
                Ok(Some(evt)) => evt,
                Ok(None) => break,
                Err(_) => {
                    cancel_run(&runs, card_id, run_id);
                    AgentEvent::Error {
                        message: format!(
                            "run timed out after {} min with no output",
                            RUN_IDLE_TIMEOUT.as_secs() / 60
                        ),
                    }
                }
            }
        };

        if let AgentEvent::Started { session_id } = &evt {
            run_session = Some(session_id.clone());
        }
        if matches!(
            evt,
            AgentEvent::Progress { .. } | AgentEvent::Task(_) | AgentEvent::PlanReady { .. }
        ) {
            saw_output = true;
        }

        // The usage source this run billed cut it off, and the metering
        // wrapped around this stream (`Billing::meter`) only lets that
        // through when the other source can take over — its message says
        // which. Stay in the running state and continue the run there once
        // this actor has released the card.
        if let AgentEvent::LimitReached { message, .. } = &evt {
            let note = message.trim().to_string();
            transcript(&store, &evt_tx, card_id, format!("⚠ {note}"));
            let _ = evt_tx.unbounded_send(ExecutorEvent::toast(card_id, Severity::Warning, note));
            continue_cut_off = true;
            break;
        }

        // A failed --resume run (an error before any output) falls back to a
        // fresh run: stay in the running state (no Failed flicker), warn, and
        // re-dispatch as RetryFresh.
        if is_resume && !saw_output && matches!(evt, AgentEvent::Error { .. }) {
            let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Warning,
                "Resume failed — retrying with a fresh run.",
            ));
            let _ = cmd_tx.unbounded_send(ExecutorCommand::RetryFresh { card_id });
            break;
        }

        // A mid-run question parks the card. An interactive run stays attached
        // (its answer arrives over the control channel and it continues); a
        // one-shot run can't be answered in place, so we tear it down here — the
        // user's eventual answer starts a fresh resumed run (Executor::answer).
        if let AgentEvent::NeedsInput {
            request_id,
            question,
            options,
        } = evt
        {
            let t = Transition::AgentNeedsInput(Intervention {
                request_id,
                question,
                options,
            });
            match apply_transition(&store, &evt_tx, card_id, t) {
                Ok(_) => {}
                Err(CoreError::NotFound(_)) => break,
                Err(e) => {
                    let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                        card_id,
                        Severity::Error,
                        e.to_string(),
                    ));
                }
            }
            if interactive {
                continue;
            }
            cancel_run(&runs, card_id, run_id);
            // Drop the runs-map entry now rather than at the end-of-loop
            // cleanup below (see `release_run`).
            release_run(&runs, card_id, run_id);
            break;
        }

        // Route a completion by run mode: code runs (implement / fix) need async
        // git and are finalized here; read-only review/triage runs parse their
        // structured verdicts; everything else (plan Done, progress, …) goes to
        // the synchronous `handle_event`.
        //
        // A `Done` in a finalized mode is terminal: the run is over and the
        // provider emits nothing after it. If *finalizing* that completion fails
        // (e.g. the post-commit transition doesn't land), the error arm below
        // must demote the card to Failed — otherwise it's stranded in its running
        // sub-state with no run behind it (plan Done is excluded: `handle_event`
        // owns its own Failed-demotion for an abandoned plan turn).
        let is_terminal_finalize =
            matches!(&evt, AgentEvent::Done { .. }) && !matches!(mode, RunMode::Plan);
        // A provider error can park the card at `Failed` (via `handle_event`'s
        // Error arm) — remembered so the reap below can key off it after `evt`
        // has been consumed.
        let was_error = matches!(&evt, AgentEvent::Error { .. });
        let result = match (&evt, mode) {
            (AgentEvent::Done { .. }, RunMode::Implement | RunMode::ApplyFixes) => {
                finalize_run(
                    &store, &evt_tx, &git, &cmd_tx, &executor, &runs, card_id, run_id, evt,
                )
                .await
            }
            (AgentEvent::Done { .. }, RunMode::Review) => {
                finalize_self_review(&store, &evt_tx, &executor, card_id, evt).await
            }
            (AgentEvent::Done { .. }, RunMode::Triage) => {
                finalize_triage(&store, &evt_tx, card_id, evt)
            }
            (AgentEvent::Done { .. }, RunMode::Question) => {
                finalize_question(&store, &evt_tx, card_id, evt)
            }
            (AgentEvent::Done { .. }, RunMode::Investigate) => {
                finalize_investigation(&store, &evt_tx, card_id, evt)
            }
            // A stray PlanReady in investigate mode (an ExitPlanMode the
            // instruction failed to head off) is the agent's conclusion, not a
            // plan — `AgentPlanReady` would be an illegal move here anyway. A
            // draft under the conclusion floor (e.g. a trivial "done") is
            // ignored outright: the run continues past the rejected tool call,
            // and its final result goes through the same floor in
            // `finalize_investigation`, failing retryably if it's also trivial —
            // rather than parking the card on a useless conclusion here.
            (AgentEvent::PlanReady { .. }, RunMode::Investigate) => {
                let AgentEvent::PlanReady { plan } = evt else {
                    unreachable!()
                };
                if plan.trim().chars().count() < MIN_CONCLUSION_CHARS {
                    Ok(())
                } else {
                    conclude_investigation(&store, &evt_tx, card_id, plan)
                }
            }
            _ => handle_event(&store, &evt_tx, card_id, mode, evt),
        };
        let mut demoted = false;
        match result {
            Ok(()) => {}
            // The card was deleted mid-run — stop quietly, no error toast.
            Err(CoreError::NotFound(_)) => break,
            Err(e) => {
                let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                    card_id,
                    Severity::Error,
                    e.to_string(),
                ));
                // Finalizing a finished run failed (e.g. the commit landed but the
                // transition to AwaitingReview didn't). The run is over, so nothing
                // will re-drive the card: demote it from its now-runnerless running
                // sub-state to Failed so Retry/Resume can recover it. Guarded on
                // is_running so a card whose state already advanced is left alone
                // (AgentError is only a legal move from a running state anyway).
                if is_terminal_finalize
                    && store
                        .get_card(card_id)
                        .map(|c| c.state.is_running())
                        .unwrap_or(false)
                {
                    let _ = apply_transition(
                        &store,
                        &evt_tx,
                        card_id,
                        Transition::AgentError {
                            message: e.to_string(),
                        },
                    );
                    demoted = true;
                }
            }
        }
        // An agent error (or the demotion above) parked the card — light-stop
        // its preview. Keyed on the *resulting* `Failed` state so a cancel the
        // sim surfaces as an Error event (the cancel handler already re-parked
        // the card elsewhere) stays a user-driven stop, out of scope here.
        if (was_error || demoted)
            && store
                .get_card(card_id)
                .map(|c| c.state.is_failed())
                .unwrap_or(false)
        {
            reap_idle_preview_direct(&executor, card_id);
        }
    }
    // Is the card's current run still ours? A newer run may have already replaced
    // it. Only *peeked* here: the slot is cleared after the scratch cleanup below,
    // so a relaunch can't slip in between the two and have its fresh tree deleted
    // by this outgoing actor.
    let still_ours = lock(&runs)
        .get(&card_id)
        .map(|(rid, _)| *rid == run_id)
        .unwrap_or(false);
    // The read-only runs (self-review, design) run in a throwaway detached scratch
    // worktree that only this actor knows the path to. Tear it down however the run
    // ended (done, cancel, error, timeout) so it can't leak — a no-op for every
    // other mode. Gated on the run still being ours: the scratch path is
    // deterministic per card, so a retry can already have re-cut the same path for
    // run N+1 while run N's actor is still unwinding, and an unguarded cleanup
    // would delete the new run's tree out from under it.
    if still_ours {
        match mode {
            RunMode::Review => cleanup_self_review_worktree(&store, &git, card_id).await,
            RunMode::Plan | RunMode::Investigate | RunMode::Triage | RunMode::Question => {
                cleanup_design_worktree(&store, &git, card_id).await
            }
            _ => {}
        }
        // Release the slot last, and only if it's *still* ours after the awaited
        // cleanup — a relaunch that claimed the card meanwhile owns the entry.
        let mut map = lock(&runs);
        if map
            .get(&card_id)
            .map(|(rid, _)| *rid == run_id)
            .unwrap_or(false)
        {
            map.remove(&card_id);
        }
    }
    // Only now, with the scratch tree gone and the runs-map slot released,
    // so the continued run can't have its fresh tree torn down by this
    // outgoing actor.
    // Free the slot before the continuation asks for one (as the PR-review
    // actor does), so it doesn't queue behind this outgoing run.
    drop(slot);
    if continue_cut_off && still_ours {
        continue_cut_off_direct(&executor, &store, &evt_tx, card_id, run_session);
    }
}

/// Continue a card run its usage source cut off, on the other source: the
/// relaunch Retry uses, minus the Retry transition (the card never left its
/// running state), `--resume`-ing the cut-off run's own conversation in every
/// mode, read-only ones included (see `Executor::continue_cut_off`). A DIRECT
/// executor call, never a re-dispatched command (see `Executor::self_ref`).
/// If the card can't be relaunched right now it is failed instead, so it
/// never sits in a running state with no run behind it.
fn continue_cut_off_direct(
    executor: &Weak<Executor>,
    store: &Store,
    evt_tx: &UnboundedSender<ExecutorEvent>,
    card_id: Uuid,
    run_session: Option<String>,
) {
    let Some(exec) = executor.upgrade() else {
        return;
    };
    let store = store.clone();
    let evt_tx = evt_tx.clone();
    tokio::spawn(async move {
        let fail = |message: String| {
            if store
                .get_card(card_id)
                .map(|c| c.state.is_running())
                .unwrap_or(false)
            {
                let _ =
                    apply_transition(&store, &evt_tx, card_id, Transition::AgentError { message });
            }
        };
        let Some(_guard) = claim(&exec.in_flight, &evt_tx, card_id) else {
            // Another command owns the card (the user just acted on it).
            fail("A usage limit cut this run off. Retry to continue it.".into());
            return;
        };
        let card = match store.get_card(card_id) {
            Ok(card) if card.state.is_running() => card,
            _ => return,
        };
        let resume = run_session.or_else(|| card.last_session.clone());
        if let Err(e) = exec.continue_cut_off(card, resume).await {
            let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Error,
                e.to_string(),
            ));
            fail(format!(
                "Couldn't continue the run after a usage limit: {e}"
            ));
        }
    });
}

/// Finalize an implement/fix run: record cost, commit + push the worktree (so
/// the branch is PR-ready), then advance the card. Git failures are surfaced as
/// warnings but don't block the transition.
#[allow(clippy::too_many_arguments)]
async fn finalize_run(
    store: &Store,
    evt_tx: &UnboundedSender<ExecutorEvent>,
    git: &Arc<dyn GitOps>,
    cmd_tx: &UnboundedSender<ExecutorCommand>,
    executor: &Weak<Executor>,
    runs: &RunMap,
    card_id: Uuid,
    run_id: Uuid,
    evt: AgentEvent,
) -> Result<()> {
    let (result_text, cost) = match evt {
        AgentEvent::Done {
            result, cost_usd, ..
        } => (result, cost_usd),
        _ => return Ok(()),
    };

    // Pick the next state from the card's *current* running state. This also
    // guards the cancel/supersede race: a card no longer in a code-run running
    // state lost the race (a Cancel landed just ahead of this Done), so we skip
    // committing/transitioning a run the user abandoned. Both PR-review fixes and
    // pre-PR self-review fixes are `ApplyFixes` runs but resolve differently.
    let prior = store.get_card(card_id)?.state;
    let transition = match &prior {
        CardState::Implementing(RunSub::Running) => Transition::AgentImplementDone,
        CardState::AwaitingReview(ReviewSub::ApplyingFixes) => Transition::SelfFixesDone,
        // A validation-fix run: committing routes back into the check
        // (`Validating{n+1}`), closing the gate's fix loop.
        CardState::AwaitingReview(ReviewSub::FixingValidation { .. }) => {
            Transition::ValidationFixDone
        }
        CardState::PrReview(PrReviewSub::ApplyingFixes) => Transition::AgentFixesDone,
        // A reprompt on an open PR: same commit + push, but the state machine
        // routes `AgentFixesDone` back to `PrReview(Idle)` (not `ReadyToMerge`).
        CardState::PrReview(PrReviewSub::ApplyingChange) => Transition::AgentFixesDone,
        // An update from the base (or a conflict resolution, which runs as
        // one): back to the gate it was started from.
        CardState::Updating {
            sub: RunSub::Running,
            ..
        } => Transition::UpdateDone,
        _ => return Ok(()),
    };
    let is_update = matches!(transition, Transition::UpdateDone);
    // The stashed brief tells a conflict resolution or an update apart from
    // every other fix run (see `is_conflict_brief`). Filtered by transition
    // so a stale stash can't gate an implement or validation run.
    let brief = if matches!(
        transition,
        Transition::AgentFixesDone | Transition::UpdateDone
    ) {
        store.get_fix_extra(card_id)?.unwrap_or_default()
    } else {
        String::new()
    };
    let conflict_brief = is_conflict_brief(&brief);
    let update_brief = is_update_brief(&brief);

    let card = store.mutate_card(card_id, |c| {
        c.cost += crate::Cost::from_usd(cost);
        c.updated_at = now_millis();
        Ok(())
    })?;

    // A conflict-resolution or update run gets a gate before the commit,
    // because here committing *completes the merge* and pushes it to the open
    // PR — there is no later step that could take it back.
    //
    //  - It asked a question (`usine-questions`, the channel `conflict_prompt`
    //    hands it): park with nothing published, so the answering run inherits
    //    the half-resolved tree.
    //  - It tried to ask but garbled the block: fault rather than silently drop
    //    the question and ship a resolution it didn't stand behind.
    //  - It left conflict markers behind: fault rather than commit them. `git
    //    add -A` would happily stage `<<<<<<<` into the PR.
    //
    // Identified by the stashed brief, NOT by the worktree still being
    // mid-merge: an agent that ends with its own `git add -A && git commit`
    // (a common habit, and nothing in the brief forbids it) leaves no
    // `MERGE_HEAD`, and the checks matter just as much there — the local merge
    // commit is pushed to the PR either way.
    if conflict_brief || update_brief {
        let project = store.get_project(card.project_id)?;
        if let Some(dir) = card.worktree_path.clone().filter(|d| *d != project.path) {
            let (clean, questions) = crate::agent::plan::parse_questions(&result_text);
            if !questions.is_empty() {
                let recap = crate::agent::fixes::strip_fixes_block(
                    &crate::agent::handoff::strip_revision_block(
                        &crate::agent::handoff::strip_handoff_block(
                            &crate::agent::commit::strip_commit_block(&clean),
                        ),
                    ),
                );
                // Kept on the update, not as the fixes recap: that one belongs
                // to the gate underneath, and a parked update must neither
                // overwrite it nor be shown it as its own progress. Written
                // even when empty, so an earlier park's text can't linger.
                let _ = store.set_update_progress(card_id, &recap);
                let _ = evt_tx.unbounded_send(ExecutorEvent::update_progress(card_id, recap));
                // The stashed conflict brief and pending fix Q&A stay put:
                // the answering run restates the brief, and the fixes it
                // logs are only true once it commits.
                // The run is over: release its slot BEFORE the park is
                // announced, so an answer sent on seeing it resumes a fresh
                // run rather than being forwarded into this finished one.
                release_run(runs, card_id, run_id);
                apply_transition(
                    store,
                    evt_tx,
                    card_id,
                    Transition::AgentNeedsInput(super::conflict_intervention(
                        &questions,
                        if update_brief {
                            super::UPDATE_QUESTION_LEAD
                        } else {
                            super::CONFLICT_QUESTION_LEAD
                        },
                    )),
                )?;
                reap_idle_preview_direct(executor, card_id);
                return Ok(());
            }
            // A question block that doesn't parse leaves `questions` empty, so
            // without this the run would fall through and be reported as if it
            // had never tried to ask.
            let fault = if crate::agent::plan::plan_block_malformed(&result_text) {
                let about = if update_brief {
                    "tried to ask a question"
                } else {
                    "tried to ask about a conflict"
                };
                Some(format!(
                    "The run {about}, but its `usine-questions` block wasn't valid JSON, so the \
                     question was lost — nothing was committed or pushed. Retry to run it again."
                ))
            } else {
                let unresolved = git.unresolved_conflicts(&dir).await.unwrap_or_default();
                (!unresolved.is_empty()).then(|| {
                    format!(
                        "The run left conflict markers in {} — nothing was committed or pushed. \
                         Retry to let the agent try again, or resolve them yourself in {} \
                         first and then retry.",
                        unresolved.join(", "),
                        dir.display()
                    )
                })
            };
            if let Some(message) = fault {
                apply_transition(
                    store,
                    evt_tx,
                    card_id,
                    Transition::AgentError {
                        message: message.clone(),
                    },
                )?;
                let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                    card_id,
                    Severity::Warning,
                    message,
                ));
                reap_idle_preview_direct(executor, card_id);
                return Ok(());
            }
        }
    }

    // Commit in the card's ISOLATED worktree, and ONLY there. A write run reaches
    // here via `launch`, which refuses to start without a worktree, so one is our
    // guarantee that `git commit_all` lands on this card's branch and sweeps up
    // only this card's changes. If it's somehow gone, REFUSE to commit in the
    // shared main working copy: `commit_all` (a `git add -A`) there would sweep
    // whatever the repo has drifted to — another card's checked-out branch and/or
    // its uncommitted work — into this card's commit. That is exactly the
    // cross-card contamination this isolation exists to prevent (a filter card's
    // finalize once committed a licensee-export card's tree onto its branch). The
    // branch is only *pushed* once a PR exists — before that the pre-PR branch
    // stays local for the user to review, edit, and rename.
    //
    // Did this run actually land a commit on the branch? A write run that reaches
    // review MUST have produced one; the guard below demotes it to Failed if not,
    // rather than advancing an empty branch that looks done. `None` means we
    // couldn't even attempt a commit (no branch, or the worktree was missing so
    // the contamination guard refused) — also "nothing landed".
    let project = store.get_project(card.project_id)?;
    let committed = if let Some(branch) = card.branch.clone() {
        match card.worktree_path.clone().filter(|d| *d != project.path) {
            Some(dir) => {
                // Prefer the agent's own message (authored in the repo's style).
                // Fall back to a Conventional-Commits-style default keyed to the
                // run (implement → `feat`, a fix run → `fix`) — never `usine:`.
                let kind = match &transition {
                    Transition::AgentImplementDone => "feat",
                    _ => "fix",
                };
                let message = crate::agent::commit::parse_commit_message(&result_text)
                    .unwrap_or_else(|| format!("{kind}: {}", card.title));
                // Save the scenario script the run left (or drop the one it
                // deleted) onto the card. The file is git-excluded, so the
                // commit below never carries it.
                super::scenario::capture_scenario(store, evt_tx, card_id, &dir);
                match git.commit_all(&dir, &message).await {
                    Ok(true) => {
                        if card.pr.is_some() {
                            if let Err(e) = git.push(&dir, &branch).await {
                                let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                                    card_id,
                                    Severity::Warning,
                                    format!("push failed: {e}"),
                                ));
                            } else if project.expects_ci()
                                || card.checks != CheckStatus::None
                                || card.mergeable != Mergeable::Unknown
                            {
                                // The push re-triggers CI, so whatever status the
                                // card cached (say, the `Failing` a fix run set out
                                // to cure) is stale the moment it lands. Show
                                // `Pending` now instead of leaving the red layout —
                                // and its re-offered fix — up until the next poll.
                                // The cached mergeability is stale the same way (a
                                // conflict-resolve run's merge commit just cured
                                // the `Conflicting` the card shows), and needs the
                                // reset even on a no-CI repo.
                                let expects_ci = project.expects_ci();
                                if let Ok(updated) = store.mutate_card(card_id, |c| {
                                    super::pr::mark_ci_in_flight(c, expects_ci);
                                    super::pr::mark_mergeable_stale(c);
                                    Ok(())
                                }) {
                                    let _ = evt_tx.unbounded_send(ExecutorEvent::updated(updated));
                                }
                            }
                        }
                        true
                    }
                    // A clean tree — the run wrote nothing. Handled by the guard.
                    Ok(false) => false,
                    Err(e) => {
                        let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                            card_id,
                            Severity::Warning,
                            format!("commit failed: {e}"),
                        ));
                        false
                    }
                }
            }
            None => {
                let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                    card_id,
                    Severity::Error,
                    "Skipped auto-commit: this card has no isolated worktree, and committing in \
                     the shared working copy could sweep another card's changes onto this branch. \
                     Retry the action to re-establish an isolated worktree."
                        .to_string(),
                ));
                false
            }
        }
    } else {
        false
    };

    // Guard: an implement run that committed nothing onto an EMPTY branch produced
    // no work. Advancing it to review strands that empty branch — it looks done
    // but the diff is empty and any PR opened from it would be empty too. Demote
    // to Failed (a running state's only escape hatch here) with a clear reason so
    // Retry/Resume can recover it. This is the common "the agent answered in prose
    // without ever editing files" case: `git add -A` finds nothing to stage, `git
    // commit` reports nothing to commit, and without this the card would sail
    // through review to "ready for PR".
    //
    // A clean tree is not proof of that once work exists, though — demoting then
    // re-arms the same retry with the same restored context, an unwinnable loop:
    //  - An implement retry whose earlier attempt already committed finds the work
    //    finished and — exactly as `resume_extra` instructs — verifies and stops.
    //    The branch carrying commits beyond the base separates it from the empty
    //    case, so it advances.
    //  - A fix run's branch is never empty (the empty-PR disaster can't happen),
    //    and every fix transition lands at a gate that re-checks the result: the
    //    ReadyForPr diff, the re-run validation check, the PR the user merges by
    //    hand. A no-op fix run therefore advances with a warning — its recap says
    //    what the agent concluded — dropping the stashed "Fix applied" lines so
    //    it leaves no false claim on the log.
    // For display, drop the machine-facing blocks the agent appended — including
    // a questions block that got this far (a fix run that asked but whose merge
    // had already been completed, say), which must never render raw as a recap.
    let summary = crate::agent::no_work::strip_no_work_block(
        &crate::agent::fixes::strip_fixes_block(&crate::agent::handoff::strip_revision_block(
            &crate::agent::handoff::strip_handoff_block(&crate::agent::commit::strip_commit_block(
                &crate::agent::plan::parse_questions(&result_text).0,
            )),
        )),
    );

    if !committed {
        if matches!(transition, Transition::AgentImplementDone) {
            let prior_work = card.branch.is_some()
                && match card.worktree_path.clone().filter(|d| *d != project.path) {
                    Some(dir) => {
                        let base = crate::infra::git::remote_tracking_base(
                            &project.path,
                            project.config.effective_base_branch(),
                        );
                        git.branch_has_commits(&dir, &base).await.unwrap_or(false)
                    }
                    None => false,
                };
            if !prior_work {
                // The agent said so itself: this card needs no code change.
                // Park on its verdict instead of failing — the (empty)
                // worktree stays for a possible "Implement anyway".
                if let Some(verdict) = crate::agent::no_work::parse_no_work(&result_text) {
                    park_no_work(store, evt_tx, card_id, verdict)?;
                    reap_idle_preview_direct(executor, card_id);
                    return Ok(());
                }
                // No verdict: still a fault, but quote what the agent said so
                // the user isn't left guessing why nothing changed.
                let message = match first_sentence(
                    &crate::domain::session::strip_status_lines(&summary),
                    300,
                ) {
                    said if said.is_empty() => "The run finished without changing any files, \
                                                so nothing was committed to the branch. Retry \
                                                to run it again."
                        .to_string(),
                    said => format!(
                        "The run finished without changing any files, so nothing was \
                         committed to the branch. The agent said: \"{said}\" Retry to run it \
                         again, or Mark done if nothing was needed."
                    ),
                };
                apply_transition(
                    store,
                    evt_tx,
                    card_id,
                    Transition::AgentError {
                        message: message.clone(),
                    },
                )?;
                let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                    card_id,
                    Severity::Warning,
                    message,
                ));
                // The card parked at `Failed` — light-stop the preview this run
                // brought up.
                reap_idle_preview_direct(executor, card_id);
                return Ok(());
            }
            let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Info,
                "The run changed no files, but the branch already carries this card's work \
                 from an earlier attempt — advancing it to review."
                    .to_string(),
            ));
        } else {
            let _ = store.take_pending_fix_qa(card_id);
            // An earlier attempt may have landed its commit and died before the
            // push (an app restart between the two) — idempotent when there is
            // nothing new to send.
            if card.pr.is_some() {
                if let (Some(branch), Some(dir)) = (
                    card.branch.clone(),
                    card.worktree_path.clone().filter(|d| *d != project.path),
                ) {
                    // Asked *before* the push, while the remote-tracking ref
                    // still describes what the forge has. `push` reports only
                    // success, and on this path it usually sends nothing at all
                    // — so without this a green card would be flipped to
                    // `Pending`, with a fresh registration grace, for a build
                    // that never starts.
                    let sends_commits = git
                        .branch_ahead_of_remote(&dir, &branch)
                        .await
                        .unwrap_or(false);
                    if let Err(e) = git.push(&dir, &branch).await {
                        let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                            card_id,
                            Severity::Warning,
                            format!("push failed: {e}"),
                        ));
                    } else if sends_commits {
                        // Commits did go out, so they re-trigger CI: mirror the
                        // committed path's reset rather than leaving this one
                        // catch-up path claiming a green the build has just
                        // invalidated.
                        // The mergeability is just as stale: an update's
                        // merge commit is what went out.
                        let expects_ci = project.expects_ci();
                        if let Ok(updated) = store.mutate_card(card_id, |c| {
                            super::pr::mark_ci_in_flight(c, expects_ci);
                            super::pr::mark_mergeable_stale(c);
                            Ok(())
                        }) {
                            let _ = evt_tx.unbounded_send(ExecutorEvent::updated(updated));
                        }
                    }
                }
            }
            if is_update {
                // "Nothing to adapt" is an allowed outcome of an update: the
                // merge itself is the work, and the agent says why it stopped
                // there. A clean tree alone doesn't show it — the agent may
                // have committed its adaptations (or, after conflicts, the
                // merge) itself — so it's only claimed while HEAD is still the
                // merge usine committed on top of the recorded origin.
                let base = project.config.effective_base_branch();
                let merge_untouched = super::is_clean_update_brief(&brief)
                    && merge_still_head(git, &card, &project, store).await;
                let message = if merge_untouched {
                    match first_sentence(&summary, 200) {
                        reason if reason.is_empty() => format!("Merged {base}; nothing to adapt."),
                        reason => format!("Merged {base}; nothing to adapt — {reason}"),
                    }
                } else {
                    format!("Updated from {base}.")
                };
                let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                    card_id,
                    Severity::Success,
                    message,
                ));
            } else {
                let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                    card_id,
                    Severity::Warning,
                    "The fix run finished without changing any files — the agent judged nothing \
                     needed changing. Advancing so the next step can verify that."
                        .to_string(),
                ));
            }
        }
    }

    // A fix run's commit is real, so the stashed "Fix applied per review
    // comment" lines are now true — put them on the restart log. Stashed (not
    // recorded) at launch by `apply_fixes` / `apply_self_fixes`, so a run that
    // never lands leaves no false claim behind; a faulted run keeps its stash
    // for a retry. Keyed off the transition so an implement run can't sweep up
    // a stale stash. An update stashes none, and must not consume one.
    if !matches!(
        transition,
        Transition::AgentImplementDone | Transition::UpdateDone
    ) {
        let fix_qa = store.take_pending_fix_qa(card_id).unwrap_or_default();
        if !fix_qa.is_empty() {
            let _ = store.mutate_card(card_id, |c| {
                c.qa_log.extend(fix_qa.iter().cloned());
                Ok(())
            });
        }
    }

    // A "Request changes" run (implement, or a change on an open PR) reports
    // under its request in the Agent Chat log, and leaves the original
    // hand-off / fixes recap alone. The stashed request is what marks it — a
    // merge-gate change runs in the same `ApplyingFixes` state as a PR
    // comment-fix run, which never stashes one. Recorded before the
    // transition, like the hand-off below, and even when the recap is empty so
    // the request itself stays visible.
    // An update without a note gets an entry of its own, titled after the
    // base it merged (a conflict resolution keeps the fixes recap below).
    let is_change_run = matches!(
        transition,
        Transition::AgentImplementDone | Transition::AgentFixesDone | Transition::UpdateDone
    ) && store.get_pending_change(card_id).unwrap_or(None).is_some();
    let logs_update = is_update && !is_change_run && update_brief;
    if is_change_run || logs_update {
        let _ = if is_change_run {
            store.record_change(card_id, &summary)
        } else {
            store.record_update(card_id, project.config.effective_base_branch(), &summary)
        };
        if let Ok(answers) = store.get_answers(card_id) {
            let _ = evt_tx.unbounded_send(ExecutorEvent::answers_updated(card_id, answers));
        }
    }

    // Every run that changes code after the first implement run may have
    // falsified the hand-off's tests, risks or questions, so it was shown them
    // and may send back a revision. No block means they still hold. A garbled
    // block keeps them too, but flags the note so the panel says it may be
    // stale. Applied even when the run committed nothing: the agent may have
    // answered a question in prose alone.
    let stored_handoff = store.get_handoff(card_id).ok().flatten();
    let revises_handoff = is_change_run
        || (matches!(
            transition,
            Transition::SelfFixesDone
                | Transition::ValidationFixDone
                | Transition::AgentFixesDone
                | Transition::UpdateDone
        ) && stored_handoff.as_ref().is_some_and(|h| !h.is_empty()));
    if revises_handoff {
        if let Some(mut handoff) =
            crate::agent::handoff::revise_handoff(stored_handoff.clone(), &result_text)
        {
            let now = crate::now_millis();
            // A revision with nothing stored before is the note's first write.
            if handoff.written_at == 0 && stored_handoff.as_ref().is_none_or(|h| h.is_empty()) {
                handoff.written_at = now;
            } else {
                handoff.revised_at = Some(now);
            }
            let _ = store.set_handoff(card_id, &handoff);
            let _ = evt_tx.unbounded_send(ExecutorEvent::handoff_updated(card_id, handoff));
        } else if crate::agent::handoff::revision_block_malformed(&result_text) {
            if let Some(mut handoff) = stored_handoff.filter(|h| !h.is_empty()) {
                handoff.revision_malformed = true;
                let _ = store.set_handoff(card_id, &handoff);
                let _ = evt_tx.unbounded_send(ExecutorEvent::handoff_updated(card_id, handoff));
            }
            let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Warning,
                "The agent sent a malformed revision of the hand-off (tests/risks/questions); \
                 the previous note was kept and may be out of date."
                    .to_string(),
            ));
        }
    }

    // A commit changed the branch, so the card's cached diff (the Changes
    // tab's diffstats and "not in the diff" check) is stale — recompute it.
    // An update moved the tip and fork point with its own merge commit before
    // the run started, so `commit_all` may report nothing new (the agent
    // changed nothing, or committed itself) — refresh after it regardless.
    if committed || is_update {
        refresh_diff_direct(executor, card_id);
    }

    // An implement run hands off to whoever reviews it next. Store it (and emit it)
    // before the transition, so the card arrives at the awaiting-review gate with
    // its recap already in hand. A run that emitted no block clears the field
    // rather than leaving the previous attempt's recap describing this one.
    if matches!(transition, Transition::AgentImplementDone) && !is_change_run {
        let mut handoff = crate::agent::handoff::handoff_from_reply(&result_text);
        if !handoff.is_empty() {
            handoff.written_at = crate::now_millis();
        }
        // Say so now rather than let the user find an empty review panel.
        // A garbled block isn't empty: the panel already flags it.
        if handoff.is_empty() {
            let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Warning,
                "The agent's reply had no hand-off block; the review panel will be empty."
                    .to_string(),
            ));
        }
        let _ = store.set_handoff(card_id, &handoff);
        let _ = evt_tx.unbounded_send(ExecutorEvent::handoff_updated(card_id, handoff));
    }

    // A fix run's per-finding outcomes, joined to the findings it was launched
    // with. Stored on the same "only once the commit is real" rule as the
    // restart-log lines above, and for every fix path (PR comments, self-review,
    // validation) — the checklist is what makes an under-reported run visible.
    // An update has no findings, and must not wipe the merge gate's checklist.
    if !matches!(
        transition,
        Transition::AgentImplementDone | Transition::UpdateDone
    ) {
        let items = store.take_pending_fix_items(card_id).unwrap_or_default();
        // An empty report clears the field: a later fix run that stashed nothing
        // (or reported nothing) must not leave the previous run's checklist
        // describing it.
        let mut report = crate::agent::fixes::fix_report(items, &result_text);
        if !report.is_empty() {
            report.at = crate::now_millis();
        }
        let _ = store.set_fix_report(card_id, &report);
        let _ = evt_tx.unbounded_send(ExecutorEvent::fix_report_updated(card_id, report));
    }

    // A PR fix run: keep the agent's summary as the fixes recap so the user can
    // react (e.g. if a fix was uncertain) before merging.
    // A conflict resolution without a note keeps that recap too, as it did
    // before it ran as an update.
    let is_pr_fix = matches!(transition, Transition::AgentFixesDone);
    let keeps_recap = is_pr_fix || (is_update && conflict_brief);
    if keeps_recap && !is_change_run && !summary.is_empty() {
        let _ = store.set_review_recap(card_id, &summary);
        let _ = evt_tx.unbounded_send(ExecutorEvent::recap_updated(card_id, summary.clone()));
    }
    // Runs that land on (or head back toward) `ReadyForPr` go through the
    // validation gate: a finished self-review fix enters it, a finished
    // validation fix re-runs the check. A DIRECT call, not a re-dispatched
    // command: `ValidationFixDone` lands on `Validating` (a running state), and
    // a dispatched command can be dropped by a concurrently claimed in-flight
    // slot — which would strand the card running with no check behind it.
    // An update started from the pre-PR gate re-enters it the same way.
    let needs_validation = match transition {
        Transition::SelfFixesDone | Transition::ValidationFixDone => true,
        Transition::UpdateDone => matches!(
            &prior,
            CardState::Updating { previous, .. } if matches!(
                **previous,
                CardState::AwaitingReview(
                    ReviewSub::ReadyForPr | ReviewSub::ValidationFailed { .. }
                )
            )
        ),
        _ => false,
    };
    let is_implement_done = matches!(transition, Transition::AgentImplementDone);
    // The fix run committed its task — drop the stashed copy so a later,
    // unrelated retry can't resurrect it (best-effort; a stale stash is
    // overwritten at the next fix launch anyway).
    if !is_implement_done {
        let _ = store.set_fix_extra(card_id, None);
    }
    // The update landed: there is no pre-merge state left to rewind to.
    if is_update {
        let _ = store.set_update_origin(card_id, None);
        let _ = evt_tx.unbounded_send(ExecutorEvent::update_progress(card_id, ""));
    }
    // The fix run replied to every declined comment and resolved every fixed one
    // (see `apply_fixes`), so no thread the picker saw is still unanswered. Land
    // that before the transition: otherwise the merge gate renders the pre-fix
    // count for the seconds `ResolveFixedComments` spends talking to GitHub, and
    // keeps it until the 5-minute poll if that call fails. The `list_reviews` in
    // `resolve_fixed_comments` stays authoritative — a comment that landed
    // mid-run comes back with it.
    if is_pr_fix {
        let _ = store.mutate_card(card_id, |c| {
            c.unanswered_count = 0;
            Ok(())
        });
    }
    apply_transition(store, evt_tx, card_id, transition)?;
    // The card just parked (`ReadyForReview`, `ReadyToMerge`, or PR-review
    // idle): light-stop the preview this run brought up. The validation routes
    // keep it — the gate continues and reaps at its own end.
    if !needs_validation {
        reap_idle_preview_direct(executor, card_id);
    }
    // The fix has committed + pushed above, so ask the executor to mark the fixed
    // comments' GitHub threads resolved. Routed back through the command channel
    // (rather than blocking here) since it's a best-effort forge call.
    if is_pr_fix {
        let _ = cmd_tx.unbounded_send(ExecutorCommand::ResolveFixedComments { card_id });
    }
    if needs_validation {
        run_validation_direct(executor, evt_tx, card_id);
    }
    // A finished implementation flows straight into the self-review pass — no
    // manual step between "implemented" and the fix picker. `ReadyForReview` is
    // now transient, but stays the parking spot for a cancelled or failed review,
    // and the resting place for cards whose per-card toggle opted out of the
    // auto-start (its manual Self-review / Skip review buttons still work).
    if is_implement_done && store.get_auto_review(card_id).unwrap_or(true) {
        start_self_review_direct(executor, evt_tx, card_id);
    }
    if !summary.is_empty() {
        transcript(store, evt_tx, card_id, format!("✔ {summary}"));
    }
    Ok(())
}

/// Finalize a read-only self-review run: record cost, parse the agent's
/// structured verdicts, and park the card for the user to pick which to apply.
/// A clean review (no findings) advances straight to `ReadyForPr`, which enters
/// the validation gate.
async fn finalize_self_review(
    store: &Store,
    evt_tx: &UnboundedSender<ExecutorEvent>,
    executor: &Weak<Executor>,
    card_id: Uuid,
    evt: AgentEvent,
) -> Result<()> {
    let (result_text, cost) = match evt {
        AgentEvent::Done {
            result, cost_usd, ..
        } => (result, cost_usd),
        _ => return Ok(()),
    };
    let card = store.get_card(card_id)?;
    // Skip if the card left the reviewing state (cancel/supersede race).
    if !matches!(card.state, CardState::AwaitingReview(ReviewSub::Reviewing)) {
        return Ok(());
    }
    store.mutate_card(card_id, |c| {
        c.cost += crate::Cost::from_usd(cost);
        c.updated_at = now_millis();
        Ok(())
    })?;
    let verdicts = crate::agent::review::parse_self_review(&result_text);
    let n = verdicts.len();
    let card = apply_transition(
        store,
        evt_tx,
        card_id,
        Transition::SelfReviewReady { verdicts },
    )?;
    transcript(
        store,
        evt_tx,
        card_id,
        format!("✔ self-review: {n} finding(s)"),
    );
    // No findings → the card advanced to `ReadyForPr`: run the validation gate
    // (a no-op without a validate command).
    if matches!(card.state, CardState::AwaitingReview(ReviewSub::ReadyForPr)) {
        run_validation_direct(executor, evt_tx, card_id);
    }
    // Findings park the card at `SelectingFixes` with no reap: a review run
    // never dispatches `EnsurePreview`, and every route into `Reviewing` passed
    // through a park that already reaped the pipeline's preview — so anything
    // alive here was started by the user, who's about to pick fixes and wants
    // the app up.
    //
    // The throwaway detached scratch worktree is torn down when the actor exits
    // (see `run_actor`), which covers this happy path and every abnormal one.
    Ok(())
}

/// Light-stop a parked card's preview from an actor task that only holds a
/// `Weak<Executor>` (mirrors [`run_validation_direct`]). Best-effort: a dead
/// executor means shutdown, which reaps all previews itself.
pub(super) fn reap_idle_preview_direct(executor: &Weak<Executor>, card_id: Uuid) {
    if let Some(exec) = executor.upgrade() {
        tokio::spawn(async move { exec.reap_idle_preview(card_id).await });
    }
}

/// Recompute a card's diff from an actor task that only holds a
/// `Weak<Executor>` (mirrors [`reap_idle_preview_direct`]), so the app's
/// cached diff follows the commit a run just made. Best-effort.
pub(super) fn refresh_diff_direct(executor: &Weak<Executor>, card_id: Uuid) {
    if let Some(exec) = executor.upgrade() {
        tokio::spawn(async move {
            let _ = exec.compute_diff(card_id).await;
        });
    }
}

/// The first sentence of `text` (up to the first `. `, `! `, `? ` or line
/// break), capped at `max` characters with an ellipsis.
/// Whether `card`'s HEAD is still the merge an update committed before its
/// run: a two-parent commit whose first parent is the recorded pre-merge
/// origin. Anything else — a commit on top, a merge the agent made — or a
/// backend that can't tell, is `false`.
async fn merge_still_head(
    git: &Arc<dyn GitOps>,
    card: &crate::Card,
    project: &crate::Project,
    store: &Store,
) -> bool {
    let Some(dir) = card.worktree_path.clone().filter(|d| *d != project.path) else {
        return false;
    };
    let Some(origin) = store.get_update_origin(card.id).unwrap_or(None) else {
        return false;
    };
    match git.head_parents(&dir).await.unwrap_or_default().as_slice() {
        [first, _theirs] => first.starts_with(&origin) || origin.starts_with(first.as_str()),
        _ => false,
    }
}

fn first_sentence(text: &str, max: usize) -> String {
    let text = text.trim();
    let end = text
        .char_indices()
        .find(|&(i, c)| {
            c == '\n'
                || (matches!(c, '.' | '!' | '?')
                    && text[i + c.len_utf8()..].starts_with(char::is_whitespace))
        })
        .map(|(i, c)| if c == '\n' { i } else { i + c.len_utf8() })
        .unwrap_or(text.len());
    let sentence = text[..end].trim();
    if sentence.chars().count() <= max {
        sentence.to_string()
    } else {
        let cut: String = sentence.chars().take(max).collect();
        format!("{}…", cut.trim_end())
    }
}

/// Park a plan/implement run on the agent's "no work needed" verdict, with a
/// transcript line and an info toast carrying the gist of its explanation.
/// Tolerates losing a race to a cancel (the card already left the run).
fn park_no_work(
    store: &Store,
    evt_tx: &UnboundedSender<ExecutorEvent>,
    card_id: Uuid,
    verdict: crate::agent::no_work::NoWork,
) -> Result<()> {
    let kind = verdict.kind;
    let gist = first_sentence(&verdict.explanation, 200);
    match apply_transition(
        store,
        evt_tx,
        card_id,
        Transition::AgentNoWork {
            kind,
            explanation: verdict.explanation,
        },
    ) {
        Ok(_) => {}
        Err(CoreError::IllegalTransition(_)) => return Ok(()),
        Err(e) => return Err(e),
    }
    transcript(
        store,
        evt_tx,
        card_id,
        format!("✔ nothing to do — {}", kind.label()),
    );
    let toast = if gist.is_empty() {
        format!("Nothing to do: {}.", kind.label())
    } else {
        format!("Nothing to do: {gist}")
    };
    let _ = evt_tx.unbounded_send(ExecutorEvent::toast(card_id, Severity::Info, toast));
    Ok(())
}

/// Continue the validation gate from an actor task with a direct executor call
/// (never a re-dispatched command — see `finalize_run`). An error here can
/// leave the card in a running state with nothing behind it, so it demotes to
/// `Failed` (retryable) rather than stranding.
pub(super) fn run_validation_direct(
    executor: &Weak<Executor>,
    evt_tx: &UnboundedSender<ExecutorEvent>,
    card_id: Uuid,
) {
    let Some(exec) = executor.upgrade() else {
        return;
    };
    let evt_tx = evt_tx.clone();
    tokio::spawn(async move {
        if let Err(e) = exec.run_validation(card_id).await {
            let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Error,
                e.to_string(),
            ));
            if exec
                .store
                .get_card(card_id)
                .map(|c| c.state.is_running())
                .unwrap_or(false)
            {
                let demoted = apply_transition(
                    &exec.store,
                    &evt_tx,
                    card_id,
                    Transition::AgentError {
                        message: e.to_string(),
                    },
                )
                .is_ok();
                // The demotion parked the card at `Failed` outside `run_actor`'s
                // reach — light-stop the preview the pipeline left up.
                if demoted {
                    exec.reap_idle_preview(card_id).await;
                }
            }
        }
    });
}

/// Auto-start the pre-PR self-review from the actor that just finalized an
/// implement run. A DIRECT executor call, never a re-dispatched command — a
/// command sent from here races the in-flight claim still held by whatever
/// drove the implement run and would be silently dropped (see `Executor::self_ref`).
fn start_self_review_direct(
    executor: &Weak<Executor>,
    evt_tx: &UnboundedSender<ExecutorEvent>,
    card_id: Uuid,
) {
    let Some(exec) = executor.upgrade() else {
        return;
    };
    let evt_tx = evt_tx.clone();
    tokio::spawn(async move {
        // Hold the exclusive in-flight claim across the launch, exactly as a
        // dispatched `SelfReview` command would. Without it, the window between
        // the `StartSelfReview` transition and the runs-map insert (a git
        // worktree add + provider spawn) is unguarded: a Cancel/BackToStart/
        // MarkDone landing there finds no run to kill, so the state transition
        // sticks while the just-spawning review runs on as an orphan. The claim
        // makes the dispatcher drop concurrent exclusive commands and — via
        // `CardBusy` — has the UI disable the card's buttons for that window.
        let Some(_guard) = claim(&exec.in_flight, &evt_tx, card_id) else {
            // Another exclusive command owns the card right now (e.g. the user
            // hit "Back to start" just as the implementation finished) — let it
            // win; the card rests at `ReadyForReview` with the manual buttons.
            return;
        };
        match exec.self_review(card_id).await {
            Ok(()) => {}
            // The user beat the auto-start to the gate (Skip review, Back to
            // start, Mark done…) — their choice stands, nothing to report.
            Err(CoreError::IllegalTransition(_)) => {}
            // A failed launch already demoted the card to Failed (retryable);
            // an earlier failure leaves it parked at `ReadyForReview`, where the
            // manual Self-review / Skip review buttons remain. Just surface it.
            Err(e) => {
                let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                    card_id,
                    Severity::Error,
                    e.to_string(),
                ));
            }
        }
    });
}

/// Finalize a read-only PR-comment triage run: parse the agent's verdicts and
/// join them back to the stashed comments by id, then park for the user's picks.
fn finalize_triage(
    store: &Store,
    evt_tx: &UnboundedSender<ExecutorEvent>,
    card_id: Uuid,
    evt: AgentEvent,
) -> Result<()> {
    let (result_text, cost) = match evt {
        AgentEvent::Done {
            result, cost_usd, ..
        } => (result, cost_usd),
        _ => return Ok(()),
    };
    if !matches!(
        store.get_card(card_id)?.state,
        CardState::PrReview(PrReviewSub::FetchingComments)
    ) {
        return Ok(());
    }
    store.mutate_card(card_id, |c| {
        c.cost += crate::Cost::from_usd(cost);
        c.updated_at = now_millis();
        Ok(())
    })?;
    let comments = store.get_pending_comments(card_id).unwrap_or_default();
    let verdicts = crate::agent::review::parse_triage(&result_text, &comments);
    apply_transition(
        store,
        evt_tx,
        card_id,
        Transition::CommentsFetched { verdicts },
    )?;
    Ok(())
}

/// Finalize a read-only Agent Chat question run: record cost, persist + emit
/// the prose answer, and unwrap `Answering` back to the state the question was
/// asked from. Never touches git — a question run changes no files by
/// contract, so the no-commit guard in `finalize_run` must not see it — and
/// never touches the hand-off or the fixes recap.
fn finalize_question(
    store: &Store,
    evt_tx: &UnboundedSender<ExecutorEvent>,
    card_id: Uuid,
    evt: AgentEvent,
) -> Result<()> {
    let (answer, cost) = match evt {
        AgentEvent::Done {
            result, cost_usd, ..
        } => (result, cost_usd),
        _ => return Ok(()),
    };
    // Any state other than `Answering` means a cancel/supersede raced the
    // run's completion — skip quietly, the card already moved on.
    if !matches!(store.get_card(card_id)?.state, CardState::Answering { .. }) {
        return Ok(());
    }
    let question = store
        .get_question(card_id)
        .unwrap_or(None)
        .unwrap_or_default();
    store.mutate_card(card_id, |c| {
        c.cost += crate::Cost::from_usd(cost);
        c.updated_at = now_millis();
        // Only the *answered* exchange goes on the restart log — a bare
        // question folded into a later prompt would read as a standing
        // directive. Same "Q:/A:" shape the intervention answers use.
        if !question.is_empty() && !answer.is_empty() {
            c.qa_log.push(format!("Q: {question}\nA: {answer}"));
        }
        Ok(())
    })?;
    // An empty result is a run that produced no prose, not an exchange: record
    // nothing, and clear the stashed question so the next answer can't inherit
    // it. Same guard the `qa_log` push and the transcript line use.
    if answer.is_empty() {
        let _ = store.set_question(card_id, "");
    } else {
        let _ = store.set_answer(card_id, &answer);
    }
    // Unwrap `Answering` in the store BEFORE announcing the answer: the panel
    // re-enables its ask box on the answer, so a card still recorded as
    // `Answering` when that event lands refuses the next question as an
    // illegal transition. The card update still trails the answer, which is
    // the order the panel renders in.
    let card = persist_transition(store, card_id, Transition::QuestionAnswered)?;
    if let Ok(answers) = store.get_answers(card_id) {
        let _ = evt_tx.unbounded_send(ExecutorEvent::answers_updated(card_id, answers));
    }
    let _ = evt_tx.unbounded_send(ExecutorEvent::updated(card));
    if !answer.is_empty() {
        transcript(store, evt_tx, card_id, format!("✔ {answer}"));
    }
    Ok(())
}

/// The floor under an investigation conclusion: anything shorter is the agent
/// bailing mid-thought on a dangling status line, not a verdict. Much lower
/// than a plan's, since a one-sentence verdict is a legitimate conclusion.
/// Shared by the run's final result and a stray in-run ExitPlanMode draft.
const MIN_CONCLUSION_CHARS: usize = 40;

/// Park an investigation on its conclusion, with the transcript line the
/// concluded panel's history keys off. Tolerates losing a race (a cancel landed
/// first, or a stray PlanReady already concluded the card).
fn conclude_investigation(
    store: &Store,
    evt_tx: &UnboundedSender<ExecutorEvent>,
    card_id: Uuid,
    conclusion: String,
) -> Result<()> {
    match apply_transition(
        store,
        evt_tx,
        card_id,
        Transition::AgentConcluded { conclusion },
    ) {
        Ok(_) => {
            transcript(store, evt_tx, card_id, "✔ investigation concluded".into());
            Ok(())
        }
        Err(CoreError::IllegalTransition(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Finalize a read-only investigation run: record cost and park the card on its
/// conclusion. A result under [`MIN_CONCLUSION_CHARS`] fails the run (retryable)
/// instead.
pub(super) fn finalize_investigation(
    store: &Store,
    evt_tx: &UnboundedSender<ExecutorEvent>,
    card_id: Uuid,
    evt: AgentEvent,
) -> Result<()> {
    let (result_text, cost) = match evt {
        AgentEvent::Done {
            result, cost_usd, ..
        } => (result, cost_usd),
        _ => return Ok(()),
    };
    let card = store.get_card(card_id)?;
    // Already concluded: a stray PlanReady carried the conclusion (see
    // `run_actor`); just record this run's cost. Any other state lost a
    // cancel/supersede race — skip entirely.
    let already_concluded = matches!(card.state, CardState::Concluded { .. });
    if !matches!(card.state, CardState::Investigating(_)) && !already_concluded {
        return Ok(());
    }
    store.mutate_card(card_id, |c| {
        c.cost += crate::Cost::from_usd(cost);
        c.updated_at = now_millis();
        Ok(())
    })?;
    if already_concluded {
        return Ok(());
    }
    if result_text.trim().chars().count() < MIN_CONCLUSION_CHARS {
        let message = "The investigation ended without producing a conclusion — the agent \
                       stopped mid-turn. Retry to investigate again."
            .to_string();
        apply_transition(
            store,
            evt_tx,
            card_id,
            Transition::AgentError {
                message: message.clone(),
            },
        )?;
        let _ = evt_tx.unbounded_send(ExecutorEvent::toast(card_id, Severity::Warning, message));
        return Ok(());
    }
    conclude_investigation(store, evt_tx, card_id, result_text)
}

/// Handle the non-finalizing events of a run. `NeedsInput` (parking) and
/// implement/fix `Done` (which need git side effects) are handled in `run_actor`
/// and `finalize_run` respectively, so the only `Done` that reaches here is a
/// plan-mode completion.
pub(super) fn handle_event(
    store: &Store,
    evt_tx: &UnboundedSender<ExecutorEvent>,
    card_id: Uuid,
    mode: RunMode,
    evt: AgentEvent,
) -> Result<()> {
    match evt {
        AgentEvent::Started { session_id } => {
            // Remember the provider session so a later Resume can --resume it —
            // but only for the modes a retry actually resumes (see `relaunch`).
            // The read-only side runs (question/review/triage) must not claim
            // `last_session`: they are stateless single turns that a retry
            // re-runs fresh, and a stale claim here would leak their read-only
            // conversation into a later write run's --resume.
            if matches!(
                mode,
                RunMode::Plan | RunMode::Implement | RunMode::ApplyFixes
            ) {
                let _ = store.mutate_card(card_id, |c| {
                    if c.last_session.as_deref() != Some(session_id.as_str()) {
                        c.last_session = Some(session_id.clone());
                        c.updated_at = now_millis();
                    }
                    Ok(())
                });
            }
            transcript(store, evt_tx, card_id, format!("● session {session_id}"));
        }
        AgentEvent::Progress { text } => {
            transcript(store, evt_tx, card_id, text);
        }
        // Card runs deny the background-agent tools.
        // Billing telemetry, swallowed by `Billing::meter`.
        // `TurnReply`: only session runs emit it.
        AgentEvent::Task(_) | AgentEvent::TurnReply { .. } | AgentEvent::PlanUsage { .. } => {}
        // A failed run's own spend (see `Billing::meter`): the run resumed
        // after it reports only what it adds, so count it now.
        AgentEvent::RunCost { cost_usd } => {
            let updated = store.mutate_card(card_id, |c| {
                c.cost += crate::Cost::from_usd(cost_usd);
                c.updated_at = now_millis();
                Ok(())
            })?;
            let _ = evt_tx.unbounded_send(ExecutorEvent::updated(updated));
        }
        AgentEvent::PlanReady { plan } => {
            // A plan run whose ExitPlanMode draft is a no-work verdict parks on
            // the verdict, not on an approvable "plan".
            let designing = matches!(store.get_card(card_id)?.state, CardState::Designing(_));
            match crate::agent::no_work::parse_no_work(&plan).filter(|_| designing) {
                Some(verdict) => park_no_work(store, evt_tx, card_id, verdict)?,
                None => {
                    apply_transition(store, evt_tx, card_id, Transition::AgentPlanReady { plan })?;
                }
            }
        }
        AgentEvent::Done {
            result, cost_usd, ..
        } => {
            // Only plan-mode completions reach here. Record cost first.
            store.mutate_card(card_id, |c| {
                c.cost += crate::Cost::from_usd(cost_usd);
                c.updated_at = now_millis();
                Ok(())
            })?;
            // Reaching here still in Designing(Running) is the *normal* ending
            // for a plan run: the headless CLI does not expose ExitPlanMode (it
            // is absent from the tool list and from ToolSearch's deferred
            // registry), so the agent writes its plan out as the run's final
            // result and no PlanReady ever fires. Promote that result. Only a
            // result too short to be a plan is treated as an abandoned turn —
            // the agent bailing mid-thought on a status line like "I'll wait for
            // the findings", which a one-shot run can never follow up on — and
            // that stays retryable rather than becoming an approvable plan.
            // (A run that *did* emit PlanReady already left Designing(Running),
            // so it skips this branch entirely.)
            const MIN_PLAN_CHARS: usize = 200;
            let fresh = store.get_card(card_id)?;
            if matches!(fresh.state, CardState::Designing(DesignSub::Running)) {
                // The agent concluded there's nothing to plan: park on its
                // verdict — checked before the floor below, since a "this is
                // already implemented" reply is legitimately short.
                if let Some(verdict) = crate::agent::no_work::parse_no_work(&result) {
                    park_no_work(store, evt_tx, card_id, verdict)?;
                    return Ok(());
                }
                // Measure the plan *prose*: the machine-facing outline block is
                // stripped by `parse_plan`, so a bailed turn can't clear the
                // floor on block payload alone.
                let (clean, questions) = crate::agent::plan::parse_plan(&result);
                let trimmed = clean.trim();
                if questions.is_empty() && trimmed.chars().count() < MIN_PLAN_CHARS {
                    let message = "The plan phase ended without producing a plan — the agent \
                                   stopped mid-turn. Retry to re-plan."
                        .to_string();
                    apply_transition(
                        store,
                        evt_tx,
                        card_id,
                        Transition::AgentError {
                            message: message.clone(),
                        },
                    )?;
                    let _ = evt_tx.unbounded_send(ExecutorEvent::toast(
                        card_id,
                        Severity::Warning,
                        message,
                    ));
                } else {
                    apply_transition(
                        store,
                        evt_tx,
                        card_id,
                        Transition::AgentPlanReady { plan: result },
                    )?;
                }
            }
        }
        // NeedsInput is intercepted in run_actor; nothing to do here.
        AgentEvent::NeedsInput { .. } => {}
        // `run_actor` resumes a `LimitReached` on credits before it gets here;
        // a stray one fails like any error.
        AgentEvent::Error { message } | AgentEvent::LimitReached { message, .. } => {
            apply_transition(
                store,
                evt_tx,
                card_id,
                Transition::AgentError {
                    message: message.clone(),
                },
            )?;
            let _ = evt_tx.unbounded_send(ExecutorEvent::toast(card_id, Severity::Error, message));
        }
    }
    Ok(())
}

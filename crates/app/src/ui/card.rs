use dioxus::prelude::*;
use usine_core::{
    Card, CardKind, CardState, CheckStatus, DesignSub, ExecutorCommand, PrReviewSub, PreviewStatus,
    ReviewSub,
};
use uuid::Uuid;

use super::icons::{IconExternal, IconPlay, IconStop, IconUnlock};
use crate::state::AppState;

/// What the card's preview controls offer, from its live preview status.
#[derive(Clone, PartialEq)]
enum PreviewTools {
    /// Not eligible: no committed worktree yet, or no run command configured.
    Hidden,
    /// Stopped or never started — offer to launch it.
    Idle,
    /// The last start failed (or the app crashed) — offer a retry, flagged red
    /// with the reason in its tooltip.
    Failed { reason: String },
    /// Running the setup script; nothing to click yet.
    Starting,
    /// Up — offer to open it (if it reported a URL) and to stop it.
    Running { url: Option<String> },
}

/// One card on the board, with the action buttons appropriate to its state.
/// Buttons that need extra input (Answer, Review plan, Create PR, Select fixes)
/// just open the detail panel; the rest dispatch a command directly.
#[component]
pub fn CardView(card: Card) -> Element {
    let state = use_context::<AppState>();
    let id = card.id;
    let forge = state.forge_of(card.project_id);
    let host = forge.display_name();
    let selected = *state.selected_card.read() == Some(id);
    // An Agent Chat answer landed while the card was closed. Opening the card
    // (see `AppState::select_card`) reads it. Only offered where the panel
    // renders the chat log, so there is something to scroll to — finished
    // (Done/merged) cards included, since they keep the chat.
    let unread_answer = super::detail::renders_chat(&card.state)
        && state.answers.read().get(&id).is_some_and(|l| l.unread);

    // A lifecycle command is in flight for this card. Its git/forge work runs
    // before the transition, so the card's own state still reads as idle —
    // without this the Approve button would sit there looking unclicked for the
    // whole worktree build, which is what invited the duplicate clicks the
    // executor now has to drop.
    let busy = state.busy.read().contains(&id);

    // The card's launch is parked in the run queue waiting for a concurrency
    // slot: the card sits in a running state, but nothing is executing — show
    // its place in line instead of a spinner.
    let queued_pos = state.queue_position(id);

    let running = card.state.is_running();
    // Only a running card shows Stop; `stop_destination` clones the state, so
    // skip it for every idle card on the board.
    let stop_message = match running.then(|| super::stop_destination(&card)).flatten() {
        Some(dest) => {
            format!("Stop the agent's current run? Its progress is discarded and the card returns to {dest}.")
        }
        None => "Stop the agent's current run? Its progress is discarded.".to_string(),
    };
    let failed = card.state.is_failed();
    // The buttons dispatch on the state seen THROUGH a question run: asking
    // something used to strip the card of every action (and reflow the column)
    // for the duration. They stay put and read disabled instead — `frozen`
    // adds `.is-busy`, whose `.btn` rule is exactly the "a command wouldn't
    // land right now" treatment. A fault keeps its Retry-only board treatment:
    // a faulted card is acted on in the panel. An update from the base wraps
    // its gate the same way.
    let frozen = matches!(
        card.state,
        CardState::Answering { .. } | CardState::Updating { .. }
    );
    let st = match &card.state {
        CardState::Answering { previous, .. } | CardState::Updating { previous, .. } => {
            previous.effective()
        }
        s => s,
    };
    let recover_label = match st {
        CardState::Failed { message, .. } if message.starts_with("Interrupted") => "Resume",
        _ => "Retry",
    };
    // An update's question lives on the wrapper, not the gate underneath.
    let needs_answer = card.state.intervention().is_some() || st.intervention().is_some();

    let can_start = matches!(st, CardState::StartingBlock);
    let awaiting_approval = matches!(st, CardState::Designing(DesignSub::AwaitingApproval { .. }));
    // Approval is only offered once the agent has no outstanding questions —
    // until then the way forward is to open the panel and answer them. Mirrors
    // the guard in the detail panel (and the server-side check in approve_plan).
    let can_approve = matches!(
        st,
        CardState::Designing(DesignSub::AwaitingApproval { plan })
            if usine_core::parse_plan(plan).1.is_empty()
    );
    // Only the parked review sub-states get a board button, labelled for what
    // opening the panel actually offers there; the running ones just spin.
    // Each carries the panel anchor it promises to land on: these buttons only
    // open the card, which clicking it already does, so they must at least take
    // you to the section they name.
    let review_action = match st {
        CardState::AwaitingReview(ReviewSub::ReadyForReview) => Some(("Review", "pr-create")),
        CardState::AwaitingReview(ReviewSub::SelectingFixes { .. }) => {
            Some(("Select fixes", "fix-selection"))
        }
        // The panel offers three ways forward (fix, skip, re-run), not just a
        // fix — say "Validation failed" and let the panel present them.
        CardState::AwaitingReview(ReviewSub::ValidationFailed { .. }) => {
            Some(("Validation failed", "pr-create"))
        }
        // A no-PR merge just conflicted: the way forward is bringing the base
        // in first (Create PR is still in the panel, below).
        CardState::AwaitingReview(ReviewSub::ReadyForPr) if card.local_merge_conflict => {
            Some(("Update from base", "pr-create"))
        }
        CardState::AwaitingReview(ReviewSub::ReadyForPr) => Some(("Create PR", "pr-create")),
        _ => None,
    };
    // Validation gave up — urgent tier (`needs_urgent_attention`), so the badge
    // must read broken, not routine.
    let validation_failed = matches!(
        st,
        CardState::AwaitingReview(ReviewSub::ValidationFailed { .. })
    );
    // A PR closed without merging is closer to "something went wrong" than a
    // routine hand-off, so its badge borrows the intervention styling; the
    // merged-without-review variant keeps the neutral status badge.
    let externally_closed = matches!(st, CardState::MergedWithoutReview { merged: false });
    let is_investigation = card.config.kind == CardKind::Investigation;
    // An investigation finished: its conclusion is the deliverable — the primary
    // action is to read it (in the detail panel, where follow-up/convert live).
    let concluded = matches!(st, CardState::Concluded { .. });
    // The agent concluded there's nothing to do: not an error, but the user
    // has to read its verdict and decide (mark done / proceed anyway).
    let nothing_to_do = matches!(st, CardState::NothingToDo { .. });
    // Nothing to triage until someone has actually left comments — the background
    // poll keeps the count fresh while the card sits in `Idle`. Keyed off the
    // *total*, matching the detail panel's `can_triage`: a comment from a
    // non-assigned reviewer is still worth reading, and gating this on the
    // narrower `reviewer_comment_count` left the panel offering a triage the card
    // itself hid. Which count lights the dock badge is a separate question — that
    // one stays the assigned reviewer's job (see `Card::needs_attention`).
    // ...and an unread review *body* (a body-only review's summary text) counts
    // like a comment: it's feedback the triage pass can read.
    let can_read =
        matches!(st, CardState::PrReview(PrReviewSub::Idle)) && card.has_triageable_feedback();
    let selecting = matches!(st, CardState::PrReview(PrReviewSub::SelectingFixes { .. }));
    let can_merge = matches!(st, CardState::ReadyToMerge);
    // The merge button is a promise the executor must keep, so don't show it
    // when the merge would be refused: a conflicting PR gets a resolve run, a
    // red build gets a fix run (both self-guarding — they re-read the forge and
    // no-op with a toast if the problem healed since), and a still-running
    // build gets nothing at all — the "• CI" badge explains the wait and the
    // poll brings the button back on its own. The detail panel keeps the
    // explicit "Merge anyway" override for the states that can use one.
    // Conflicts win over failing checks: the resolve pushes a merge commit
    // that re-runs CI anyway.
    let conflicting = can_merge && card.mergeable.is_conflicting();
    let ci_failing = can_merge && !conflicting && card.checks == CheckStatus::Failing;
    let ci_pending = can_merge && !conflicting && card.checks == CheckStatus::Pending;
    // Comments can land after triage already carried the card to the merge
    // gate; offer another pass alongside Merge — but only while some thread
    // still awaits an answer (the poll keeps the count fresh here too), or a
    // review body landed unread.
    let can_reevaluate =
        can_merge && (card.unanswered_count > 0 || !card.pending_review_bodies().is_empty());
    // A ready-to-merge card whose PR is still a draft must be marked ready before
    // GitHub will merge it — offer that instead of a merge that would fail.
    let pr_is_draft = card
        .pr
        .as_ref()
        .map(|p| p.state == usine_core::PrState::Draft)
        .unwrap_or(false);
    // Surface the PR from the board itself — until now only the detail panel
    // showed it, while the review board already prefixes its cards with #N.
    let pr_link = card.pr.as_ref().map(|p| (p.number, p.url.clone()));
    // Who approved the PR, for the badge tooltip. Empty = no approval landed,
    // no badge.
    let approved_by = card.approved_by().join(", ");
    // Reviewers whose review *body* awaits reading — a body-only review (e.g.
    // a bot's report) leaves no comment count, so this is its board-level
    // visibility. Informational: no state change rides on it. Only shown while
    // the card is at the PR or merge gate — the states whose panels offer a way
    // to read and dismiss it; past the merge (Done) it would nag forever with
    // no dismissal path.
    let body_actionable = matches!(st, CardState::PrReview(_) | CardState::ReadyToMerge);
    let commented_by = if body_actionable {
        card.pending_review_bodies()
            .iter()
            .map(|r| r.author.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        String::new()
    };
    // The worktree holds committed, reviewable work from just-implemented through
    // PR review until merge. "Show diff" lives in the card actions menu; the
    // preview controls sit inline on the card and need a run command configured.
    // Key off the *effective* state so a faulted run (wrapped as `Failed`) still
    // exposes the diff and the preview's stop control — its worktree is intact.
    let reviewable = matches!(
        st.effective(),
        CardState::AwaitingReview(_) | CardState::PrReview(_) | CardState::ReadyToMerge
    );
    // The executor brings the app up alongside every write run, but that
    // preview is the *agent's* tool for testing its own work — surfacing Stop
    // there would let the user yank the app out from under a mid-run agent.
    // Controls only appear once the pipeline parks and it's the user's turn to
    // test (previews are light-stopped at every automated park, so they'll read
    // Idle and offer a warm restart).
    let previewable = reviewable && !running;
    let run_configured = state
        .projects
        .read()
        .iter()
        .find(|p| p.id == card.project_id)
        .map(|p| p.config.run_script.is_some())
        .unwrap_or(false);
    let can_diff = reviewable;
    let preview = if previewable && run_configured {
        match state.preview(id) {
            Some((PreviewStatus::SettingUp, _)) => PreviewTools::Starting,
            Some((PreviewStatus::Running, urls)) => PreviewTools::Running {
                url: urls.first().map(|u| u.url.clone()),
            },
            Some((PreviewStatus::Failed(reason), _)) => PreviewTools::Failed { reason },
            // Stopped or never started.
            _ => PreviewTools::Idle,
        }
    } else {
        PreviewTools::Hidden
    };

    let card_class = if failed {
        "card failed"
    } else if selected {
        "card selected"
    } else {
        "card"
    };
    let card_class = if busy {
        format!("{card_class} is-busy")
    } else {
        card_class.to_string()
    };
    // Appended last so the blocked tint wins the border on a failed card, while
    // `.card.selected`'s ring still shows.
    let card_class = if card.blocked {
        format!("{card_class} blocked")
    } else {
        card_class
    };
    // Kept in step with the marker by `Card::set_blocked`: a note only
    // exists while the card is blocked.
    let blocked_note = card.blocked_note.clone();
    let unblock_in_tools = card.blocked && blocked_note.is_none();
    // From the card, not the state alone — "ready to merge" must not sit on a
    // card whose button says "Resolve conflicts". While a lifecycle command is
    // in flight the card is doing something its state can't show yet, so say so
    // and keep the real state on the tooltip.
    let status = if busy && !running {
        "working…"
    } else {
        card.status_label()
    };
    // The tooltip adds how long the card has sat in this state; the
    // [`StatusBadge`] child reads the ticking clock, so a tick re-renders only
    // the badge, not the whole card.
    let status_label = card.status_label().to_string();
    let status_since = card.status_since();
    let title = if card.title.trim().is_empty() {
        "Untitled".to_string()
    } else {
        card.title.clone()
    };
    let menu_title = title.clone();
    let menu_note = blocked_note.clone();
    let is_done = matches!(st, CardState::Done);
    // Non-done cards keep the open-project fallback (useful even with no
    // worktree yet); a done card whose worktree was reaped has nothing to open.
    let can_open = !is_done
        || card
            .worktree_path
            .as_ref()
            .map(|p| p.exists())
            .unwrap_or(false);

    // Counts from the hand-off, shown only where they are actionable: once the
    // card is merged the questions and the test list are history, not a to-do.
    let handoff_chips: Vec<String> = if matches!(card.state, CardState::Done) {
        Vec::new()
    } else {
        state
            .handoffs
            .read()
            .get(&card.id)
            .map(handoff_chips)
            .unwrap_or_default()
    };

    rsx! {
        div {
            class: "{card_class}",
            tabindex: "0",
            "role": "button",
            // Clicking the open card closes its panel — the same toggle every
            // other "selected" affordance in the app has, and the board's only
            // way back to full width besides the panel's ×.
            onclick: move |_| state.select_card((!selected).then_some(id)),
            onkeydown: move |e: KeyboardEvent| {
                if e.key() == Key::Enter || e.key() == Key::Character(" ".to_string()) {
                    e.prevent_default();
                    state.select_card((!selected).then_some(id));
                }
            },
            div { class: "card-top",
                // Keep keyboard activation of the nested buttons working: stop their
                // keydowns from bubbling to the card handler above (which prevents the
                // default action and would otherwise cancel a button's Enter activation).
                onkeydown: move |e| e.stop_propagation(),
                div { class: "card-title", "{title}" }
                div { class: "card-menu-wrap",
                    button {
                        class: "card-menu-btn",
                        title: "Card actions",
                        "aria-label": "Card actions",
                        onclick: move |e| {
                            e.stop_propagation();
                            let c = e.client_coordinates();
                            super::cardmenu::open_card_menu(super::cardmenu::CardMenuRequest {
                                // Hide actions that don't apply to the current state.
                                kind: super::cardmenu::MenuKind::Card {
                                    can_reset: !can_start,
                                    can_done: !is_done,
                                    can_diff,
                                    can_open,
                                    blocked: card.blocked,
                                    blocked_note: menu_note.clone(),
                                },
                                target_id: id,
                                title: menu_title.clone(),
                                x: c.x,
                                y: c.y,
                            });
                        },
                        svg {
                            width: "16",
                            height: "16",
                            view_box: "0 0 24 24",
                            fill: "none",
                            stroke: "currentColor",
                            stroke_width: "2",
                            stroke_linecap: "round",
                            stroke_linejoin: "round",
                            polyline { points: "6 9 12 15 18 9" }
                        }
                    }
                }
            }
            div { class: "card-meta",
                // `busy` covers the gap the card's own state can't: the command
                // is working, but hasn't transitioned the card yet.
                if (running || busy) && queued_pos.is_none() {
                    span { class: "spinner" }
                }
                if is_investigation {
                    span { class: "badge kind", "Investigation" }
                }
                // Sits beside the status badge rather than replacing it: the
                // marker is an annotation, and the real state still matters.
                if card.blocked {
                    span {
                        class: "badge blocked",
                        title: "Marked blocked — this card doesn't count toward the attention badge",
                        "blocked"
                    }
                }
                // Beside the status badge, not instead of it: a queued card
                // still has a state, and losing it left the card saying only
                // where it stood in line.
                if let Some(n) = queued_pos {
                    span {
                        class: "badge queued",
                        title: "Waiting for a free run slot (see max concurrent runs in Settings)",
                        "queued #{n}"
                    }
                }
                if needs_answer {
                    span { class: "badge intervention", "needs answer" }
                } else if externally_closed || validation_failed {
                    StatusBadge { class: "badge intervention", label: status_label.clone(), since: status_since, text: status.to_string() }
                } else if concluded {
                    StatusBadge { class: "badge concluded", label: status_label.clone(), since: status_since, text: status.to_string() }
                } else if nothing_to_do {
                    StatusBadge { class: "badge nothing", label: status_label.clone(), since: status_since, text: status.to_string() }
                } else {
                    StatusBadge { class: "badge status", label: status_label.clone(), since: status_since, text: status.to_string() }
                }
                if let Some((number, url)) = pr_link {
                    a {
                        class: "badge pr-link",
                        href: "{url}",
                        target: "_blank",
                        rel: "noreferrer",
                        title: "Open pull request on {host}",
                        // Don't let a click on the link also select the card, and
                        // shield its Enter activation from the card's onkeydown
                        // (which prevents the default action).
                        onclick: move |e| e.stop_propagation(),
                        onkeydown: move |e: KeyboardEvent| e.stop_propagation(),
                        "{forge.pr_ref(number)}"
                    }
                }
                // The PR's CI state, once it has one and any check reported —
                // a red build is worth seeing from the board, before reaching
                // for Merge.
                if card.pr.is_some() && card.checks.is_reportable() {
                    span {
                        class: "badge {card.checks.css_class()}",
                        title: "{card.checks.label()}",
                        "{card.checks.glyph()} CI"
                    }
                }
                // A standing approval on the PR — the fact that carries a card
                // to the merge gate, so it's worth seeing from the board.
                if card.pr.is_some() && !approved_by.is_empty() {
                    span {
                        class: "badge approved",
                        title: "Approved by {approved_by}",
                        "✓ approved"
                    }
                }
                // What the implement run left for its reviewer, as counts: the
                // point of the hand-off is that it tells you whether a card
                // needs your attention before you open it.
                for (i, chip) in handoff_chips.iter().enumerate() {
                    span { key: "{i}", class: "badge kind", title: "From the run's hand-off", "{chip}" }
                }
                // An unread review body — feedback with no inline comments to
                // count, worth seeing from the board until read or triaged.
                if card.pr.is_some() && !commented_by.is_empty() {
                    span {
                        class: "badge commented",
                        title: "Review comment from {commented_by} — open the card to read it",
                        "💬 commented"
                    }
                }
            }
            // The reason the user left when marking the card blocked. Clamped to
            // three lines so a long note can't stretch the column; the title
            // attribute keeps the whole thing readable on hover.
            // The unblock icon sits at the end of the note's row rather than in
            // the actions row, so it costs a blocked card no extra height. With
            // no note there's no row to borrow: it joins the tools corner instead.
            if let Some(note) = blocked_note {
                div { class: "blocked-row",
                    div { class: "blocked-note", title: "{note}", "{note}" }
                    UnblockButton { card_id: id }
                }
            }
            div { class: if frozen { "card-actions is-busy" } else { "card-actions" },
                // Shield the action buttons' keydowns from the card handler too.
                onkeydown: move |e| e.stop_propagation(),
                // A blocked card is waiting on something outside Usine, so hide
                // the actions that would advance it. The preview controls below
                // stay; the unblock icon (by the note, or in the tools corner
                // when there's none) or the chevron menu lifts the marker.
                if !card.blocked {
                    if can_start {
                        button {
                            class: "btn primary",
                            onclick: move |e| { e.stop_propagation(); state.send(ExecutorCommand::Start { card_id: id }); },
                            "Start"
                        }
                    }
                    if needs_answer {
                        button {
                            class: "btn primary",
                            onclick: move |e| {
                                e.stop_propagation();
                                super::open_card_at(state, id, "intervention-answer");
                            },
                            "Answer"
                        }
                    }
                    if awaiting_approval {
                        if can_approve {
                            button {
                                class: "btn primary",
                                onclick: move |e| { e.stop_propagation(); state.send(ExecutorCommand::ApprovePlan { card_id: id }); },
                                "Approve"
                            }
                        }
                        button {
                            class: "btn",
                            // "Review" is the self-review pass; reading a plan is
                            // a different thing and gets a different verb.
                            onclick: move |e| {
                                e.stop_propagation();
                                super::open_card_at(state, id, "plan-approval");
                            },
                            "Read plan"
                        }
                    }
                    if let Some((label, anchor)) = review_action {
                        button {
                            class: "btn primary",
                            onclick: move |e| { e.stop_propagation(); super::open_card_at(state, id, anchor); },
                            "{label}"
                        }
                    }
                    if concluded {
                        button {
                            class: "btn primary",
                            onclick: move |e| { e.stop_propagation(); super::open_card_at(state, id, "conclusion"); },
                            "Read conclusion"
                        }
                    }
                    if nothing_to_do {
                        button {
                            class: "btn primary",
                            onclick: move |e| { e.stop_propagation(); super::open_card_at(state, id, "nothing-to-do"); },
                            "Review"
                        }
                    }
                    if can_read {
                        button {
                            class: "btn primary",
                            title: "The agent reads the review, triages each comment and proposes which to fix",
                            onclick: move |e| { e.stop_propagation(); state.send(ExecutorCommand::FetchComments { card_id: id }); },
                            "Read the review"
                        }
                    }
                    if selecting {
                        button {
                            class: "btn primary",
                            onclick: move |e| { e.stop_propagation(); super::open_card_at(state, id, "fix-selection"); },
                            "Select fixes"
                        }
                    }
                    // Sits beside the green Merge, so it is explicitly the
                    // secondary of the two — nothing else said which one the
                    // merge gate wants you to press.
                    if can_reevaluate {
                        button {
                            class: "btn subtle",
                            title: "Feedback landed after the last pass — have the agent read and triage it before merging",
                            onclick: move |e| { e.stop_propagation(); state.send(ExecutorCommand::FetchComments { card_id: id }); },
                            "Re-read the review"
                        }
                    }
                    if can_merge && pr_is_draft {
                        button {
                            class: "btn primary",
                            onclick: move |e| {
                                e.stop_propagation();
                                state.send(ExecutorCommand::MarkPrReady { card_id: id });
                            },
                            "Mark ready"
                        }
                    }
                    if can_merge && !pr_is_draft {
                        if conflicting {
                            button {
                                class: "btn primary",
                                onclick: move |e| {
                                    e.stop_propagation();
                                    state.send(ExecutorCommand::ResolveConflicts { card_id: id });
                                },
                                "Resolve conflicts"
                            }
                        } else if ci_failing {
                            button {
                                class: "btn primary",
                                onclick: move |e| {
                                    e.stop_propagation();
                                    state.send(ExecutorCommand::FixChecks { card_id: id });
                                },
                                "Fix checks"
                            }
                        } else if ci_pending {
                            // Was nothing at all, which left an actionable-looking
                            // card with no button and only the "• CI" badge's
                            // tooltip to explain the wait. The panel keeps the
                            // "Merge anyway" override.
                            // `aria-disabled`, not `disabled`: a disabled
                            // control gets no pointer events, so the tooltip
                            // that explains the wait would never show. Inert
                            // to the eye, and the click falls through to the
                            // card — which opens the panel, where the
                            // "Merge anyway" override lives.
                            button {
                                class: "btn success",
                                "aria-disabled": "true",
                                title: "Waiting on CI — the poll re-enables this within ~20s. Open the card to merge without waiting.",
                                "Merge"
                            }
                        } else {
                            button {
                                class: "btn success",
                                onclick: move |e| {
                                    e.stop_propagation();
                                    super::confirm_then_send(
                                        state,
                                        "Merge pull request",
                                        // The board button has always deleted the
                                        // branch (the panel offers a checkbox);
                                        // say so, since the action can't be undone.
                                        format!("Merge this pull request into the base branch on {host} and delete its branch? This can't be undone."),
                                        "Merge",
                                        ExecutorCommand::Merge { card_id: id, delete_branch: true, force: false },
                                    );
                                },
                                "Merge"
                            }
                        }
                    }
                    // A run in flight had no board-level way out at all — the
                    // only Stop lived in the panel. A question run is excluded:
                    // its Cancel is on the panel's banner, and the row is frozen.
                    if running && !frozen && queued_pos.is_none() {
                        button {
                            class: "btn subtle",
                            title: "Stop the agent's current run",
                            onclick: move |e| {
                                e.stop_propagation();
                                super::request_confirm(super::ConfirmRequest {
                                    title: "Stop the run?".into(),
                                    message: stop_message.clone(),
                                    confirm_label: "Stop".into(),
                                    danger: true,
                                    action: super::ConfirmAction::Send(ExecutorCommand::Cancel { card_id: id }),
                                });
                            },
                            "Stop"
                        }
                    }
                    if failed {
                        button {
                            class: "btn",
                            onclick: move |e| { e.stop_propagation(); state.send(ExecutorCommand::Retry { card_id: id }); },
                            "{recover_label}"
                        }
                    }
                }
                // Outside the blocked gate: reading an answer doesn't advance
                // the card.
                if unread_answer {
                    button {
                        class: "btn",
                        title: "The agent answered your question — open the card to read it",
                        onclick: move |e| { e.stop_propagation(); super::open_card_at(state, id, "agent-chat"); },
                        "Read unread answer"
                    }
                }
                // Pushed to the bottom-right corner, away from the state's primary action.
                if unblock_in_tools || preview != PreviewTools::Hidden {
                    div { class: "card-tools",
                        if unblock_in_tools {
                            UnblockButton { card_id: id }
                        }
                        if preview != PreviewTools::Hidden {
                            PreviewControls { card_id: id, tools: preview }
                        }
                    }
                }
            }
        }
    }
}

/// One-click lift of a card's blocked marker. Its click and Enter are stopped
/// from reaching the card, which would select it.
#[component]
fn UnblockButton(card_id: Uuid) -> Element {
    let state = use_context::<AppState>();
    rsx! {
        button {
            class: "card-icon-btn unblock",
            title: "Mark unblocked",
            "aria-label": "Mark unblocked",
            onclick: move |e| {
                e.stop_propagation();
                state.send(ExecutorCommand::SetBlocked { card_id, blocked: false, note: None });
            },
            onkeydown: move |e: KeyboardEvent| e.stop_propagation(),
            IconUnlock {}
        }
    }
}

/// The card's inline preview controls: launch the project's app straight from the
/// card's worktree, watch it come up, then open or stop it. Every click is
/// stopped from bubbling — the card itself is a button that selects it.
#[component]
fn PreviewControls(card_id: Uuid, tools: PreviewTools) -> Element {
    let state = use_context::<AppState>();

    match tools {
        PreviewTools::Hidden => rsx! {},
        PreviewTools::Idle => rsx! {
            button {
                class: "card-icon-btn",
                title: "Run app",
                "aria-label": "Run app",
                onclick: move |e| {
                    e.stop_propagation();
                    state.send(ExecutorCommand::StartPreview { card_id });
                },
                IconPlay {}
            }
        },
        PreviewTools::Failed { reason } => rsx! {
            button {
                class: "card-icon-btn is-failed",
                title: "App failed to start — click to retry\n\n{reason}",
                "aria-label": "App failed to start — retry",
                onclick: move |e| {
                    e.stop_propagation();
                    state.send(ExecutorCommand::StartPreview { card_id });
                },
                IconPlay {}
            }
        },
        // The setup script is running. Show a spinner, but keep a stop control so a
        // hung setup (e.g. a slow `docker compose pull`) can still be interrupted —
        // `StopPreview` reaps the setup process too.
        PreviewTools::Starting => rsx! {
            span {
                class: "card-icon-btn is-busy",
                title: "Starting app…",
                "aria-label": "Starting app",
                span { class: "spinner" }
            }
            button {
                class: "card-icon-btn",
                title: "Stop app",
                "aria-label": "Stop app",
                onclick: move |e| {
                    e.stop_propagation();
                    state.send(ExecutorCommand::StopPreview { card_id });
                },
                IconStop {}
            }
        },
        PreviewTools::Running { url } => rsx! {
            if let Some(url) = url {
                a {
                    class: "card-icon-btn",
                    href: "{url}",
                    target: "_blank",
                    rel: "noreferrer",
                    title: "Open app",
                    "aria-label": "Open app",
                    onclick: move |e| e.stop_propagation(),
                    IconExternal {}
                }
            }
            button {
                class: "card-icon-btn",
                title: "Stop app",
                "aria-label": "Stop app",
                onclick: move |e| {
                    e.stop_propagation();
                    state.send(ExecutorCommand::StopPreview { card_id });
                },
                IconStop {}
            }
        },
    }
}

/// The hand-off's counts as board chips — "2 questions · 3 to test · 1 risk" —
/// omitting whatever is zero. Empty when the run left nothing worth counting,
/// so an ordinary card's meta row is unchanged.
fn handoff_chips(handoff: &usine_core::Handoff) -> Vec<String> {
    [
        (handoff.questions.len(), "question", "questions"),
        (handoff.tests.len(), "to test", "to test"),
        (handoff.risks.len(), "risk", "risks"),
    ]
    .into_iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, one, many)| format!("{n} {}", if n == 1 { one } else { many }))
    .collect()
}

/// A status badge's tooltip: "{label} · 3 h ago" and, on the next line, the
/// exact time the state was entered. Just the label when that time is unknown.
fn status_tooltip(label: &str, since: i64, now: i64) -> String {
    if since <= 0 {
        return label.to_string();
    }
    let ago = crate::ui::time::ago(since, now);
    format!("{label} · {ago}\n{}", crate::ui::time::stamp_title(since))
}

/// A board status badge. Its own component so the relative part of the
/// tooltip follows the app clock ([`crate::ui::time::NOW`]) without a tick
/// re-rendering the whole card.
#[component]
fn StatusBadge(class: &'static str, label: String, since: i64, text: String) -> Element {
    let title = status_tooltip(&label, since, crate::ui::time::NOW());
    rsx! {
        span { class: "{class}", title: "{title}", "{text}" }
    }
}

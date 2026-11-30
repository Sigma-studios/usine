//! The "awaiting review" panel: read the implement run's hand-off, run a
//! self-review pass over the finished work in the card's worktree (or send it
//! back for revisions), then open the pull request. Testing the app and
//! inspecting the diff live in the card actions menu. Nothing here checks the
//! branch out into the main working copy.

use dioxus::prelude::*;
use usine_core::{Card, CardState, ExecutorCommand, ReviewSub, MAX_VALIDATION_ATTEMPTS};

use crate::state::AppState;
use crate::ui::drafts;

#[component]
pub(super) fn PrCreateForm(card: Card) -> Element {
    let state = use_context::<AppState>();
    let id = card.id;
    let project_id = card.project_id;
    let forge = state.forge_of(project_id);
    let host = forge.display_name();
    let embeds_images = forge.embeds_pr_images();
    // A body image paste still being read: creating or merging now would send
    // the body without its placeholder and outrun the attach.
    let pasting = super::edit::paste_pending(id);
    let identity_label = forge.identity_label();
    // The form fields are drafts: typed-but-unsent text survives deselects and
    // the card moving between the parked states. The seeded ones (title,
    // reviewer) stay live-fresh until actually touched, per the seed rule.
    let mut title = drafts::use_draft(id, "pr.title", || card.title.clone());
    // Start the PR description blank rather than echoing the original task prompt.
    let mut body = drafts::use_draft(id, "pr.body", String::new);
    let project = state
        .projects
        .read()
        .iter()
        .find(|p| p.id == card.project_id)
        .cloned();
    let default_reviewer = project
        .as_ref()
        .and_then(|p| p.config.reviewer.clone())
        .unwrap_or_default();
    let mut reviewer = drafts::use_draft(id, "pr.reviewer", || default_reviewer);
    let branch = card.branch.clone().unwrap_or_default();
    // The PR branch name is required and starts blank: the user must deliberately
    // choose one rather than shipping the auto-generated `usine/…` name.
    let mut branch_name = drafts::use_draft(id, "pr.branch", String::new);
    // Sanitise for display and for the command, but keep the raw text in the
    // signal — rewriting the field on every keystroke would fight the user (a
    // trailing `.` gets trimmed, so `feat.x` becomes untypeable).
    let typed = branch_name.read().trim().to_string();
    let clean_branch = usine_core::sanitize_branch_name(&typed);
    let branch_rewritten = !clean_branch.is_empty() && clean_branch != typed;
    let branch_unusable = !typed.is_empty() && clean_branch.is_empty();
    let branch_ready = !clean_branch.is_empty();
    let has_branch = !branch.is_empty();
    let worktree_display = card
        .worktree_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let has_worktree = card.worktree_path.is_some();

    // Populate the reviewer dropdown once on first view; the refresh button
    // re-runs the lookup on demand.
    use_hook(move || {
        if state.reviewers.peek().get(&project_id).is_none() {
            state.fetch_reviewers(project_id);
        }
    });
    let people = state
        .reviewers
        .read()
        .get(&project_id)
        .cloned()
        .unwrap_or_default();
    let has_people = !people.is_empty();

    // The parked sub-states dispatch through a question or a fault, like
    // `CardPanel` does: asking a question from `ReadyForPr` must not take the
    // create-PR form, the self-review buttons and the Q&A log the answer lands
    // in off screen. The banner in `CardDetail` freezes the body instead.
    let st = card.state.effective();
    let is_ready_for_review = matches!(st, CardState::AwaitingReview(ReviewSub::ReadyForReview));
    // The live-run faces below keep reading the raw state — they describe a run
    // that is actually in flight, which a fault or a question is not.
    let is_self_reviewing = matches!(
        card.state,
        CardState::AwaitingReview(ReviewSub::Reviewing | ReviewSub::ApplyingFixes)
    );
    let is_selecting_fixes = matches!(
        st,
        CardState::AwaitingReview(ReviewSub::SelectingFixes { .. })
    );
    let is_ready_for_pr = matches!(st, CardState::AwaitingReview(ReviewSub::ReadyForPr));
    // The validation gate's three faces: the check running, the agent fixing a
    // failure, and the parked exhausted-budget failure.
    let validating_attempt = match &card.state {
        CardState::AwaitingReview(ReviewSub::Validating { attempt }) => Some(*attempt),
        _ => None,
    };
    let fixing_attempt = match &card.state {
        CardState::AwaitingReview(ReviewSub::FixingValidation { attempt, .. }) => Some(*attempt),
        _ => None,
    };
    let validation_failure = match st {
        CardState::AwaitingReview(ReviewSub::ValidationFailed { attempt, output }) => {
            Some((*attempt, output.clone()))
        }
        _ => None,
    };
    let handoff = state.handoffs.read().get(&id).cloned();
    let base = state.base_branch_of(project_id);
    // Opens the repo, so once per mount rather than on every keystroke.
    let has_origin = use_hook(|| state.has_origin(project_id));
    let merge_target = if has_origin {
        format!("origin/{base}")
    } else {
        base.clone()
    };
    let mut delete_branch = use_signal(|| true);
    // A requested change lands here via the auto self-review, and so do the
    // validation passes after it — none of which render the chat section. Keep
    // its recap (and any answers) in view through them, read-only: no send box
    // and no attach control, so `renders_chat` still holds.
    let running_face =
        is_self_reviewing || validating_attempt.is_some() || fixing_attempt.is_some();
    let show_log = running_face
        && state
            .answers
            .read()
            .get(&id)
            .is_some_and(|log| !log.exchanges.is_empty());

    rsx! {
        if let Some(handoff) = handoff {
            super::HandoffPanel { card_id: id, handoff }
        }

        if has_branch {
            div { class: "section",
                h3 { "Branch" }
                div { class: "wt-path", "{branch}" }
                if has_worktree {
                    div { class: "wt-path", "worktree: {worktree_display}" }
                }
            }
        }

        // 1) The recovery gate: the self-review normally auto-starts when the
        //    implementation finishes, so a card only rests here after a cancelled
        //    review or a failed auto-start. Re-run it, skip it, or send the work
        //    back to the agent to revise.
        if is_ready_for_review {
            div { class: "section",
                h3 { "Self-review" }
                div { class: "hint", "The self-review didn't run — it was cancelled or failed to start." }
                div { class: "row",
                    button {
                        class: "btn primary",
                        title: "Runs the review pass over the committed diff, guided by the project's review.md (or a default prompt)",
                        onclick: move |_| state.send(ExecutorCommand::SelfReview { card_id: id }),
                        "Self-review"
                    }
                    button {
                        class: "btn",
                        title: "Goes straight to the create-PR form with no review pass",
                        onclick: move |_| state.send(ExecutorCommand::SkipReview { card_id: id }),
                        "Skip review"
                    }
                }
            }
            super::AgentChatSection {
                card_id: id,
                request_title: "The agent picks the work back up in the card's worktree and re-runs the self-review afterwards",
                on_request: move |fb: String| {
                    state.send(ExecutorCommand::ReviseImplementation { card_id: id, feedback: fb });
                },
            }
        }

        // Self-review agent running. Cancelling parks the card back at the
        // manual gate with all its options.
        if is_self_reviewing {
            div { class: "section",
                div { class: "hint", "Self-review in progress…" }
                button {
                    class: "btn",
                    onclick: move |_| state.send(ExecutorCommand::Cancel { card_id: id }),
                    "Cancel"
                }
            }
        }

        // The fix picker (rendered separately) is where an auto-reviewed card
        // first parks, so the send-back affordance must be reachable from it too.
        if is_selecting_fixes {
            super::AgentChatSection {
                card_id: id,
                request_title: "The agent picks the work back up in the card's worktree and re-runs the self-review afterwards",
                on_request: move |fb: String| {
                    state.send(ExecutorCommand::ReviseImplementation { card_id: id, feedback: fb });
                },
            }
        }

        // Validation gate: the check running…
        if let Some(attempt) = validating_attempt {
            div { class: "section",
                h3 { "Validation" }
                div { class: "hint",
                    "Running the project's validate command (attempt {attempt.min(MAX_VALIDATION_ATTEMPTS)}/{MAX_VALIDATION_ATTEMPTS})…"
                }
                button {
                    class: "btn",
                    // Sends `Cancel`: it stops the check that is running, it does
                    // not mark validation skipped (that is "Create PR anyway",
                    // below, once the check has parked).
                    title: "Stops the validate command; the card returns to the create-PR gate",
                    onclick: move |_| state.send(ExecutorCommand::Cancel { card_id: id }),
                    "Stop validation"
                }
            }
        }

        // …the agent fixing a failure…
        if let Some(attempt) = fixing_attempt {
            div { class: "section",
                h3 { "Validation" }
                div { class: "hint",
                    "Validation failed — the agent is fixing it (attempt {attempt.min(MAX_VALIDATION_ATTEMPTS)}/{MAX_VALIDATION_ATTEMPTS})…"
                }
                button {
                    class: "btn",
                    onclick: move |_| state.send(ExecutorCommand::Cancel { card_id: id }),
                    "Cancel fix"
                }
            }
        }

        // …and the parked exhausted-budget failure.
        if let Some((attempt, output)) = validation_failure {
            div { class: "section",
                h3 { "Validation failed" }
                div { class: "hint",
                    "The validate command still fails after {attempt} attempt(s). The output ends with:"
                }
                pre { class: "validation-output", "{output}" }
                div { class: "row",
                    button {
                        class: "btn primary",
                        onclick: move |_| state.send(ExecutorCommand::RunValidation { card_id: id }),
                        "Run validation again"
                    }
                    button {
                        class: "btn",
                        onclick: move |_| state.send(ExecutorCommand::FixValidation { card_id: id }),
                        "Send to agent again"
                    }
                    button {
                        class: "btn",
                        onclick: move |_| state.send(ExecutorCommand::SkipValidation { card_id: id }),
                        "Create PR anyway"
                    }
                }
            }
            // The failure may come from the base having moved on.
            super::UpdateFromBase { card_id: id, project_id, base: base.clone() }
            // The parked failure can also bounce the work back wholesale.
            super::AgentChatSection {
                card_id: id,
                request_title: "The agent picks the work back up in the card's worktree and re-runs the self-review afterwards",
                on_request: move |fb: String| {
                    state.send(ExecutorCommand::ReviseImplementation { card_id: id, feedback: fb });
                },
            }
        }

        if show_log {
            div { class: "section",
                h3 { "Agent Chat" }
                super::ChatLog { card_id: id }
            }
        }

        // 2) Ready to open the pull request.
        if is_ready_for_pr {
            // "Merge into <base>" conflicted: lead with the way out. Opening a
            // PR is still possible (it would just open conflicting), so the
            // form stays below.
            if card.local_merge_conflict {
                div { class: "section",
                    h3 { "Merge conflicts" }
                    div { class: "hint warn",
                        "Merging into {merge_target} conflicted — bring {base} in first, then merge again."
                    }
                    div { class: "option-row",
                        button {
                            class: "btn primary",
                            title: "The agent merges {base} into this branch in the card's worktree, resolves the conflicts and adapts the work. The card comes back here afterwards.",
                            onclick: move |_| state.send(ExecutorCommand::UpdateFromBase { card_id: id, note: None }),
                            "Update from {base}"
                        }
                    }
                }
            }
            div { class: "section", "data-submit-scope": "1",
                h3 { "Create pull request" }
                // The self-review / validation fix checklist. It is written on
                // the way here, and this is where the user decides to ship — the
                // merge gate is too late to learn a picked finding was skipped.
                super::FixOutcomes { card_id: id }
                div { class: "field",
                    label { r#for: "pr-branch", "Branch (required)" }
                    input {
                        id: "pr-branch",
                        placeholder: "e.g. feat/licensee-export",
                        initial_value: "{branch_name.peek()}",
                        oninput: move |e| branch_name.set(e.value()),
                    }
                    if branch_rewritten {
                        div { class: "hint", "Will be created as {clean_branch}" }
                    } else if branch_unusable {
                        div { class: "hint warn", "Not a usable branch name." }
                    } else {
                        div { class: "hint", "Choose the branch name the PR opens from." }
                    }
                }
                div { class: "field",
                    label { r#for: "pr-title", "Title" }
                    input {
                        id: "pr-title",
                        initial_value: "{title.peek()}",
                        oninput: move |e| title.set(e.value()),
                    }
                }
                div { class: "field",
                    label { r#for: "pr-body", "Description" }
                    textarea {
                        id: "pr-body",
                        initial_value: "{body.peek()}",
                        oninput: move |e| body.set(e.value()),
                        onpaste: move |_| {
                            if embeds_images {
                                super::edit::paste_image_into(state, id, "pr-body");
                            }
                        },
                    }
                    if embeds_images {
                        // Pasted images are card attachments: preview or drop
                        // them here (a dropped one must leave the text too).
                        super::edit::AttachmentChips { card_id: id }
                        div { class: "hint", "Paste a screenshot to embed it in the PR." }
                    }
                }
                div { class: "field",
                    label { r#for: "pr-reviewer", "Reviewer" }
                    div { class: "row",
                        if has_people {
                            select {
                                id: "pr-reviewer",
                                value: "{reviewer}",
                                onchange: move |e| reviewer.set(e.value()),
                                option {
                                    value: "",
                                    selected: reviewer.read().is_empty(),
                                    "— no reviewer —"
                                }
                                for login in people.iter() {
                                    option {
                                        key: "{login}",
                                        value: "{login}",
                                        selected: *reviewer.read() == *login,
                                        "{login}"
                                    }
                                }
                            }
                        } else {
                            input {
                                id: "pr-reviewer",
                                placeholder: "{identity_label}",
                                initial_value: "{reviewer.peek()}",
                                oninput: move |e| reviewer.set(e.value()),
                            }
                        }
                        button {
                            class: "btn icon",
                            title: "Refresh collaborators",
                            "aria-label": "Refresh collaborators",
                            onclick: move |_| state.fetch_reviewers(project_id),
                            "↻"
                        }
                    }
                }
                div { class: "row",
                    button {
                        class: "btn primary",
                        "data-submit": "1",
                        title: format!("Create PR ({})", crate::ui::shortcuts::submit_hint()),
                        disabled: !branch_ready || pasting,
                        onclick: {
                            let branch = clean_branch.clone();
                            move |_| {
                                let r = reviewer.read().trim().to_string();
                                crate::ui::confirm_then_send(
                                    state,
                                    "Create pull request",
                                    format!(
                                        "Rename the branch (if changed), push it, and open a pull request \
                                         ready for review on {host}?"
                                    ),
                                    "Create PR",
                                    ExecutorCommand::CreatePr {
                                        card_id: id,
                                        branch: branch.clone(),
                                        title: title.read().clone(),
                                        body: body.read().clone(),
                                        reviewer: if r.is_empty() { None } else { Some(r) },
                                        draft: false,
                                    },
                                );
                            }
                        },
                        "Create PR"
                    }
                    button {
                        class: "btn",
                        disabled: !branch_ready || pasting,
                        onclick: {
                            let branch = clean_branch.clone();
                            move |_| {
                                let r = reviewer.read().trim().to_string();
                                crate::ui::confirm_then_send(
                                    state,
                                    "Create draft pull request",
                                    format!(
                                        "Rename the branch (if changed), push it, and open a draft pull request \
                                         on {host}? You can add screenshots and mark it ready afterwards."
                                    ),
                                    "Create draft PR",
                                    ExecutorCommand::CreatePr {
                                        card_id: id,
                                        branch: branch.clone(),
                                        title: title.read().clone(),
                                        body: body.read().clone(),
                                        reviewer: if r.is_empty() { None } else { Some(r) },
                                        draft: true,
                                    },
                                );
                            }
                        },
                        "Create draft PR"
                    }
                }
            }

            // …or land the work on the base branch with no PR at all.
            div { class: "section",
                h3 { "Or merge without a pull request" }
                label { class: "checkbox-row",
                    input {
                        r#type: "checkbox",
                        checked: delete_branch(),
                        onchange: move |_| {
                            let v = !delete_branch();
                            delete_branch.set(v);
                        },
                    }
                    "Delete the local branch after merging"
                }
                button {
                    class: "btn",
                    title: "Squashes the branch into one commit on {merge_target}, using the title and description above as its message",
                    disabled: !has_branch || pasting,
                    onclick: {
                        let base = base.clone();
                        let merge_target = merge_target.clone();
                        move |_| {
                            let message = if has_origin {
                                format!(
                                    "Squash this card's branch into {base} and push it to origin — no pull \
                                     request, no review on {host}. The card's worktree is removed."
                                )
                            } else {
                                format!(
                                    "Squash this card's branch into your local {base} — this repo has no \
                                     origin, nothing is pushed. If {base} is checked out, it's \
                                     fast-forwarded there. The card's worktree is removed."
                                )
                            };
                            crate::ui::confirm_then_send(
                                state,
                                "Merge without a pull request",
                                message,
                                &format!("Merge into {merge_target}"),
                                ExecutorCommand::MergeLocally {
                                    card_id: id,
                                    title: title.read().clone(),
                                    body: body.read().clone(),
                                    delete_branch: delete_branch(),
                                },
                            );
                        }
                    },
                    "Merge into {merge_target}"
                }
            }

            // Catch up with the base before opening the PR.
            super::UpdateFromBase { card_id: id, project_id, base: base.clone() }
            // Still bounce the work back to the agent before opening the PR.
            super::AgentChatSection {
                card_id: id,
                request_title: "The agent picks the work back up in the card's worktree, before anything is pushed to {host}",
                on_request: move |fb: String| {
                    state.send(ExecutorCommand::ReviseImplementation { card_id: id, feedback: fb });
                },
            }
        }
    }
}

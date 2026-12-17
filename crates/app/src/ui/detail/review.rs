//! The right-hand detail panel for a PR under review — the review-board
//! counterpart of [`super::CardDetail`]. Same shell (header, badges, body,
//! transcript), and the drafted comments use the same checkbox-list markup as
//! the card board's fix selection.

use crate::ui::dropdown::{Dropdown, DropdownItem};
use dioxus::prelude::*;
use usine_core::{CheckStatus, DraftComment, ReviewEvent, ReviewStatus, ReviewTask};
use uuid::Uuid;

use super::transcript::TranscriptView;
use crate::state::AppState;
use crate::ui::diffdialog::{event_value, open_review_diff, open_review_diff_at, parse_event};
use crate::ui::icons::IconDiff;
use crate::ui::reviewdraft;
use crate::ui::textfield::use_push_back;
use crate::ui::time::Stamp;
use crate::ui::widgets::{ArtifactText, SeverityPicker};
use crate::ui::{Panel, PanelResizer};

/// The detail panel for the selected review task.
#[component]
pub fn ReviewDetail() -> Element {
    let state = use_context::<AppState>();
    let sel = *state.selected_review.read();
    let task = sel.and_then(|id| state.review_task(id));

    match task {
        // Collapsed: no panel at all when nothing is selected, so the board gets
        // the full width.
        None => rsx! {},
        Some(task) => {
            let id = task.id;
            let project = state.project_name(task.project_id);
            let forge = state.forge_of(task.project_id);
            let host = forge.display_name();
            let status = task.status.status_label();
            let cost = task.cost;
            let status_key = status_discriminant(&task.status);
            let url = task.url.clone();
            let busy = state.busy.read().contains(&id);

            rsx! {
                div { class: "detail",
                    PanelResizer { panel: Panel::Detail }
                    div { class: "detail-header",
                        div { class: "detail-title-row",
                            h2 { "{task.pr_title}" }
                            button {
                                class: "card-icon-btn",
                                title: "Show the diff",
                                "aria-label": "Show the diff",
                                onclick: move |_| open_review_diff(id),
                                IconDiff {}
                            }
                            button {
                                class: "detail-close",
                                "aria-label": "Close panel",
                                onclick: move |_| state.select_review(None),
                                "×"
                            }
                        }
                        div { class: "card-meta",
                            if busy {
                                span { class: "spinner" }
                            }
                            span { class: "badge", "{project}" }
                            a {
                                class: "badge pr-link",
                                href: "{url}",
                                target: "_blank",
                                rel: "noreferrer",
                                title: "Open pull request on {host}",
                                "{forge.pr_ref(task.pr_number)}"
                            }
                            span { class: "badge", "@{task.author}" }
                            span { class: "badge status", "{status}" }
                            if task.checks.is_reportable() {
                                span { class: "badge {task.checks.css_class()}",
                                    "{task.checks.glyph()} {task.checks.label()}"
                                }
                            }
                            if task.mergeable.is_conflicting() {
                                span { class: "badge conflict", "conflicts" }
                            }
                            if !cost.is_zero() {
                                span { class: "badge cost", "{cost}" }
                            }
                        }
                    }
                    // Remount on every status change so the draft editor's signals
                    // (checkboxes, edited bodies, verdict) reset instead of leaking
                    // the previous review's input. Dioxus only honors `key` for
                    // siblings in a *list*, hence the single-item `for` — see the
                    // same trick in `super::CardDetail`. The key is on the
                    // `.detail-body` scroll container itself so its `scrollTop`
                    // (which the WebView preserves on reused nodes) resets too.
                    for t in [task.clone()] {
                        div { key: "{id}:{status_key}", class: "detail-body",
                            ReviewPanel { task: t }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn ReviewPanel(task: ReviewTask) -> Element {
    let state = use_context::<AppState>();
    let id = task.id;
    let host = state.forge_of(task.project_id).display_name();
    // Steering for the run this panel can start, seeded from what the last one
    // used so a retry starts from the same instruction instead of a blank box.
    // A draft, so a half-typed instruction survives deselects and the panel's
    // remount-on-status-change; starting the run forgets it explicitly.
    let mut guidance =
        crate::ui::drafts::use_draft(id, "review.guidance", || task.guidance.clone());
    // Once the run is under way the box is gone, but the instruction still
    // explains why the drafts read the way they do — so it's shown back.
    let steering = task.guidance.trim().to_string();
    let show_steering = !steering.is_empty()
        && matches!(
            task.status,
            ReviewStatus::Reviewing | ReviewStatus::AwaitingValidation { .. }
        );

    rsx! {
        div { class: "section",
            // The diff is reachable from the panel header's icon (always) and,
            // where it's the obvious next step, from a labelled button in the
            // state's own section — no third entry point here.
            h3 { "Pull request" }
            div { class: "hint", "{task.head_ref} → {task.base_ref}" }
            if task.checks == CheckStatus::Failing {
                div { class: "hint error", "CI is failing on this PR." }
            }
            if task.mergeable.is_conflicting() {
                div { class: "hint error", "This PR conflicts with {task.base_ref}." }
            }
        }

        // The author's own account of the change. Reviewing a diff without the
        // stated intent means guessing at what it was *meant* to do, so this sits
        // above the review controls rather than behind a trip to GitHub.
        if !task.body.trim().is_empty() {
            div { class: "section",
                h3 { "Description" }
                div { class: "pr-body", "{task.body}" }
            }
        }

        if show_steering {
            div { class: "section",
                h3 { "Steering" }
                div { class: "pr-body", "{steering}" }
            }
        }

        match &task.status {
            ReviewStatus::ToReview => rsx! {
                div { class: "section", "data-submit-scope": "1",
                    h3 { "Review" }
                    div { class: "hint",
                        "Check out the PR in a worktree and have an agent draft review comments — you approve each one before anything is posted. Already read the PR yourself? Approve it directly, no agent pass needed."
                    }
                    div { class: "field",
                        label { "Steer this review (optional)" }
                        textarea {
                            placeholder: "What should this pass focus on? e.g. \"the migration and its rollback path\"",
                            // Uncontrolled (see `detail/chat.rs`): a controlled `value` re-emits a
                            // DOM patch a frame after each keystroke, which parks the caret at the
                            // end whenever macOS splits one keystroke into two mutations (dead
                            // keys, smart quotes). Nothing but this field writes it while mounted.
                            initial_value: "{guidance.peek()}",
                            oninput: move |e| guidance.set(e.value()),
                        }
                    }
                    div { class: "row",
                        button {
                            class: "btn primary",
                            "data-submit": "1",
                            title: format!("Review this PR ({})", crate::ui::shortcuts::submit_hint()),
                            onclick: move |_| {
                                state.start_review(id, guidance.read().clone());
                                // Consumed by the run (it becomes `task.guidance`,
                                // the next mount's seed). The seed rule can't
                                // clear this one: its seed is nonempty.
                                crate::ui::drafts::forget(id, "review.guidance");
                            },
                            "Review this PR"
                        }
                        button {
                            class: "btn",
                            title: "Approve on {host} without running the review agent",
                            onclick: move |_| crate::ui::confirm_approve_review(state, id, task.pr_number),
                            "Approve"
                        }
                        button {
                            class: "btn",
                            title: "Read the diff without running an agent",
                            onclick: move |_| open_review_diff(id),
                            "Show diff"
                        }
                        button {
                            class: "btn subtle",
                            title: "Dismiss this PR from the review board",
                            onclick: move |_| crate::ui::confirm_dismiss_review(id, task.pr_number),
                            "Dismiss"
                        }
                    }
                }
            },
            ReviewStatus::Reviewing => rsx! {
                div { class: "section", div { class: "hint", "Reading the diff and drafting comments…" } }
            },
            ReviewStatus::AwaitingValidation { drafts, summary, event } => rsx! {
                if let Some(at) = task.drafted_at {
                    div { class: "section-stamp",
                        Stamp { ts: at, prefix: "Review drafted" }
                    }
                }
                DraftSelection {
                    review_id: id,
                    drafts: drafts.clone(),
                    summary: summary.clone(),
                    event: *event,
                }
            },
            ReviewStatus::Reviewed => rsx! {
                div { class: "section",
                    h3 { "Review" }
                    div { class: "reviewed-tag", "✓ published" }
                    div { class: "hint",
                        "This review was submitted to {host}. "
                        Stamp {
                            ts: task.published_at.unwrap_or(0),
                            prefix: "Published",
                            extra: vec![("Drafted".to_string(), task.drafted_at.unwrap_or(0))],
                        }
                    }
                }
            },
            ReviewStatus::Fixing { comments, .. } => rsx! {
                div { class: "section",
                    h3 { "Fixing" }
                    div { class: "reviewed-tag", "✓ published" }
                    Stamp { ts: task.published_at.unwrap_or(0), prefix: "Published" }
                    div { class: "hint",
                        "The review is already on {host} — each comment says you'll fix it yourself.                          An agent is applying the {comments.len()} comment(s) you took on, in the PR's                          own checkout. Nothing is pushed until you've read the diff."
                    }
                }
            },
            ReviewStatus::FixReady { comments, summary, .. } => rsx! {
                FixGate {
                    review_id: id,
                    head_ref: task.head_ref.clone(),
                    comment_count: comments.len(),
                    summary: summary.clone(),
                    pushable: true,
                    failure: None,
                }
            },
            ReviewStatus::MergedWithoutReview { merged } => rsx! {
                div { class: "section",
                    h3 { "Review" }
                    div { class: "hint",
                        if *merged {
                            "This PR was merged on {host} before the review finished — nothing left to review. Dismiss it once acknowledged; if the PR is reopened, it returns to the queue on the next refresh."
                        } else {
                            "This PR was closed on {host} without merging — nothing left to review. Dismiss it once acknowledged; if the PR is reopened, it returns to the queue on the next refresh."
                        }
                    }
                    button {
                        class: "btn subtle",
                        title: "Dismiss this PR from the review board",
                        onclick: move |_| crate::ui::confirm_dismiss_review(id, task.pr_number),
                        "Dismiss"
                    }
                }
            },
            // A fault carried over from a fix run is not a review to retry: the
            // review is published, and the checkout (with any commits already
            // made) is still there. Offer the gate's actions instead.
            ReviewStatus::Failed { message, previous } if previous.fix_gate().is_some() => {
                let (comments, _) = previous.fix_gate().unwrap();
                rsx! {
                    FixGate {
                        review_id: id,
                        head_ref: task.head_ref.clone(),
                        comment_count: comments.len(),
                        summary: String::new(),
                        // Only a fix that got as far as committing can be
                        // pushed; a run that faulted before that has nothing
                        // on the branch, so Redo is the way out.
                        pushable: previous.fix_gate_ready(),
                        failure: Some(message.clone()),
                    }
                }
            },
            ReviewStatus::Failed { message, .. } => rsx! {
                div { class: "section",
                    div { class: "question", "Review failed: {message}" }
                    div { class: "field",
                        label { "Steer this review (optional)" }
                        textarea {
                            placeholder: "What should this pass focus on? e.g. \"the migration and its rollback path\"",
                            // Uncontrolled (see `detail/chat.rs`): a controlled `value` re-emits a
                            // DOM patch a frame after each keystroke, which parks the caret at the
                            // end whenever macOS splits one keystroke into two mutations (dead
                            // keys, smart quotes). Nothing but this field writes it while mounted.
                            initial_value: "{guidance.peek()}",
                            oninput: move |e| guidance.set(e.value()),
                        }
                    }
                    div { class: "row",
                        button {
                            class: "btn",
                            onclick: move |_| {
                                state.start_review(id, guidance.read().clone());
                                crate::ui::drafts::forget(id, "review.guidance");
                            },
                            "Retry"
                        }
                        button {
                            class: "btn subtle",
                            onclick: move |_| crate::ui::confirm_dismiss_review(id, task.pr_number),
                            "Dismiss"
                        }
                    }
                }
            },
        }

        TranscriptView { id }
    }
}

/// The awaiting-validation index: every drafted comment, with its severity and
/// location, as a scannable list.
///
/// The *validation* proper happens in the diff viewer, where each comment sits
/// against the code it's about — so this list leads with the button that opens it
/// and each row can jump straight to its own comment there. The controls here are
/// the same shared buffer, though, so a review can still be finished entirely
/// from the panel when the diff isn't wanted.
#[component]
fn DraftSelection(
    review_id: Uuid,
    drafts: Vec<DraftComment>,
    summary: String,
    event: ReviewEvent,
) -> Element {
    let state = use_context::<AppState>();

    // Both surfaces edit one buffer, so unchecking a comment in the diff shows up
    // here and vice versa. Seeding is idempotent and keyed by review id.
    reviewdraft::ensure_seeded(review_id, &drafts, &summary, event);
    let edits = reviewdraft::edits_for(review_id);
    // Before the early return below: hooks must run on every render.
    let mut pushback = use_push_back(
        edits
            .as_ref()
            .map(|e| e.summary.clone())
            .unwrap_or_default(),
    );
    let Some(edits) = edits else {
        return rsx! {};
    };
    // Publishing is an exclusive executor command, so the review is busy from the
    // moment it's sent until its status update lands (busy is released after it).
    // The buffer outlives the click on purpose — see `reviewdraft` — so this is
    // what keeps the submitted values on screen, locked, while they upload.
    let publishing = state.busy.read().contains(&review_id);
    // `inert` locks the fields (custom dropdowns included), but any value of the
    // attribute — even "false" — would, so it's only emitted while publishing.
    let inert = publishing.then_some("");

    // A summary-only review is a legitimate outcome, so the button stays live
    // with nothing checked — it just says what it will actually post. With no
    // summary either (and a non-Approve verdict) there is nothing to post: the
    // forge would reject the empty body, so it's disabled until one is written.
    let needs_summary = reviewdraft::needs_summary(&edits.comments, &edits.summary, edits.verdict);
    let checked_count = edits.comments.iter().filter(|c| c.selected).count();
    let publish_label = reviewdraft::publish_label(&edits.comments, &edits.summary, edits.verdict);
    let verdict = edits.verdict;
    let comments_for_publish = edits.comments.clone();
    let summary_for_publish = edits.summary.clone();
    let comments_for_fix = edits.comments.clone();
    let summary_for_fix = edits.summary.clone();

    // Grow each comment box to fit its text: a review comment is meant to be read
    // in full, not scrolled inside a two-row window. Runs once after mount; the
    // script it installs keeps sizing on every keystroke and picks up boxes that
    // mount later. Without JS the boxes fall back to their `rows` estimate.
    use_effect(move || {
        dioxus::document::eval(AUTOGROW_JS);
    });

    rsx! {
        div {
            class: if publishing { "section is-busy" } else { "section" },
            "data-submit-scope": "1",
            div { class: "row",
                h3 { "Drafted comments" }
                span { class: "badge", "{checked_count}/{edits.comments.len()}" }
            }
            div { class: "hint",
                "Review these against the code — each one opens at the line it's about."
            }
            button {
                class: "btn primary",
                onclick: move |_| open_review_diff(review_id),
                "Review in diff"
            }
            if edits.comments.is_empty() {
                div { class: "hint", "No inline comments — publish a summary-only review below." }
            }
            div { class: "draft-list", "inert": inert,
                for (i, d) in edits.comments.iter().enumerate() {
                    {
                        let checked = d.selected;
                        let loc = match d.line {
                            Some(l) => format!("{}:{}", d.path, l),
                            None => d.path.clone(),
                        };
                        // The maintainer's rating, editable — it is published with the comment.
                        let sev = d.severity.clone();
                        let body_text = d.body.clone();
                        let rows = fallback_rows(&body_text);
                        rsx! {
                            div { key: "{i}", class: "comment",
                                input {
                                    r#type: "checkbox",
                                    checked,
                                    onchange: move |_| reviewdraft::toggle(i),
                                }
                                div { class: "comment-main",
                                    // Open by default — the comment is the thing being
                                    // reviewed. Collapsing leaves its severity and location
                                    // visible so a long list stays scannable.
                                    details { class: "draft", open: true,
                                        summary {
                                            // `summary` toggles the `details` on click; changing
                                            // the level shouldn't also collapse the row. The
                                            // toggle is the summary's default action, so it
                                            // takes `prevent_default` as well as stopping the
                                            // bubble.
                                            div {
                                                onclick: move |e| {
                                                    e.stop_propagation();
                                                    e.prevent_default();
                                                },
                                                SeverityPicker {
                                                    severity: sev.clone(),
                                                    on_change: move |s| reviewdraft::set_severity(i, s),
                                                }
                                            }
                                            span { class: "path", "{loc}" }
                                            button {
                                                class: "draft-jump",
                                                title: "Show this comment in the diff",
                                                "aria-label": "Show this comment in the diff",
                                                // `summary` toggles the `details` on click;
                                                // jumping shouldn't also collapse the row.
                                                onclick: move |e| {
                                                    e.stop_propagation();
                                                    e.prevent_default();
                                                    open_review_diff_at(review_id, i);
                                                },
                                                "jump ↗"
                                            }
                                        }
                                        ReviewCommentEdit { index: i, body: body_text.clone(), rows }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            div { class: "field", "inert": inert,
                label { "Overall summary" }
                // Uncontrolled (see `ui/textfield.rs`): the diff dialog's publish
                // bar edits the same `reviewdraft` summary while this panel stays
                // mounted underneath it, so its edits must be pushed back in.
                for g in [pushback.key()] {
                    textarea {
                        key: "{g}",
                        class: "review-summary-edit autogrow",
                        rows: "{fallback_rows(&edits.summary)}",
                        placeholder: "The overall review comment posted with the verdict…",
                        initial_value: "{edits.summary}",
                        oninput: move |e| {
                            pushback.typed(&e.value());
                            reviewdraft::set_summary(e.value());
                        },
                    }
                }
            }
            div { class: "field", "inert": inert,
                label { "Verdict" }
                Dropdown {
                    value: event_value(verdict).to_string(),
                    items: ReviewEvent::all()
                    .into_iter()
                    .map(|ev| DropdownItem::opt(event_value(ev), ev.label()))
                    .collect::<Vec<_>>(),
                    on_change: move |v: String| reviewdraft::set_verdict(parse_event(&v)),
                }
            }
            div { class: "row",
                button {
                    class: "btn primary",
                    "data-submit": "1",
                    // `disabled`, not just `.is-busy`'s pointer-events: keyboard
                    // focus and the ⌘↩ submit shortcut (which bails on
                    // `btn.disabled`) must not reach these either.
                    disabled: publishing || needs_summary,
                    title: format!("{publish_label} ({})", crate::ui::shortcuts::submit_hint()),
                    onclick: move |_| {
                        crate::ui::confirm_publish_review(
                            state,
                            review_id,
                            comments_for_publish.clone(),
                            verdict,
                            summary_for_publish.clone(),
                        );
                    },
                    if publishing {
                        span { class: "spinner" }
                        " Publishing…"
                    } else {
                        "{publish_label}"
                    }
                }
                if checked_count > 0 {
                    button {
                        class: "btn",
                        disabled: publishing,
                        title: "Post the review saying you'll fix these yourself, then have an agent do it",
                        onclick: move |_| {
                            crate::ui::confirm_publish_and_fix_review(
                                state,
                                review_id,
                                comments_for_fix.clone(),
                                verdict,
                                summary_for_fix.clone(),
                            );
                        },
                        "Publish & fix"
                    }
                }
                button {
                    class: "btn subtle",
                    disabled: publishing,
                    title: "Discard this review",
                    onclick: move |_| crate::ui::confirm_discard_review(review_id),
                    "Discard"
                }
            }
        }
    }
}

/// The fix gate: the fix is committed in the PR's checkout and nothing has been
/// pushed. Read the diff, then push it, send it back with feedback, or abandon
/// it (which retracts the pledge on the PR).
///
/// `failure` is set when a fix run or a push faulted: the gate stays open, since
/// the checkout and any commits it already carries are still there.
#[component]
fn FixGate(
    review_id: Uuid,
    head_ref: String,
    comment_count: usize,
    summary: String,
    /// Whether a commit is actually waiting to be pushed (see the `Failed` arm).
    pushable: bool,
    failure: Option<String>,
) -> Element {
    let state = use_context::<AppState>();
    let host = state
        .review_task(review_id)
        .map(|t| state.forge_of(t.project_id))
        .unwrap_or_default()
        .display_name();
    // The redo note. A draft so a half-typed instruction survives a deselect;
    // the panel remounts (and so reseeds this to empty) when the status changes.
    let mut note = crate::ui::drafts::use_draft(review_id, "review.fixnote", String::new);
    let push_ref = head_ref.clone();

    rsx! {
        div { class: "section",
            h3 { "Fix" }
            div { class: "reviewed-tag", "✓ published" }
            if let Some(message) = failure.clone() {
                div { class: "question", "The fix run failed: {message}" }
            }
            div { class: "hint",
                "The review is on {host} and says you'll fix these {comment_count} comment(s)                  yourself. The fix is committed in the PR's checkout — nothing has been pushed."
            }
            if !summary.trim().is_empty() {
                div { class: "fix-summary", ArtifactText { text: summary.clone() } }
            }
            div { class: "row",
                button {
                    class: "btn primary",
                    title: "Read the fix as committed, before it's pushed",
                    onclick: move |_| open_review_diff(review_id),
                    "Review the fix"
                }
                if pushable {
                    button {
                        class: "btn",
                        title: "Push the fix onto the contributor's PR branch",
                        onclick: move |_| {
                            crate::ui::confirm_push_review_fix(state, review_id, push_ref.clone());
                        },
                        "Push to {head_ref}"
                    }
                }
            }
            div { class: "field",
                label { "Send it back with feedback" }
                textarea {
                    placeholder: "What should the agent do differently? e.g. \"keep the helper private\"",
                    // Uncontrolled (see `detail/chat.rs`): a controlled `value` re-emits a
                    // DOM patch a frame after each keystroke, which parks the caret at the
                    // end whenever macOS splits one keystroke into two mutations (dead
                    // keys, smart quotes). Nothing but this field writes it while mounted.
                    initial_value: "{note.peek()}",
                    oninput: move |e| note.set(e.value()),
                }
            }
            div { class: "row",
                button {
                    class: "btn",
                    title: "Run the agent again, keeping the commits it already made",
                    onclick: move |_| {
                        state.revise_review_fix(review_id, note.read().clone());
                        crate::ui::drafts::clear(review_id, "review.fixnote", note, String::new());
                    },
                    "Redo with feedback"
                }
                button {
                    class: "btn subtle",
                    title: "Abandon the fix and tell the author it isn't coming",
                    onclick: move |_| crate::ui::confirm_discard_review_fix(review_id),
                    "Discard the fix"
                }
            }
        }
    }
}

/// Install the auto-grow behaviour for `textarea.autogrow`, then size whatever
/// is on the page right now. Installed once per document (`__usineAutogrow`):
/// one delegated `input` listener, and a `MutationObserver` that sizes boxes
/// added later — a toggled reply box, or the fresh node a push-back remount
/// mints (sized on the next frame, since the interpreter may still be filling
/// the node in when the observer sees it). Per-element `onmounted` hooks would
/// instead re-run this whole sweep — measuring *every* box, a forced layout
/// each — on every keystroke typed into a field the diff dialog and the panel
/// both render.
pub(super) const AUTOGROW_JS: &str = "(function(){var fit=function(el){el.style.height='auto';\
     el.style.height=el.scrollHeight+'px';};\
     if(!window.__usineAutogrow){window.__usineAutogrow=1;\
     document.addEventListener('input',function(e){var t=e.target;\
     if(t&&t.matches&&t.matches('textarea.autogrow'))fit(t);},true);\
     var soon=function(el){requestAnimationFrame(function(){fit(el);});};\
     new MutationObserver(function(ms){ms.forEach(function(m){\
     m.addedNodes.forEach(function(n){if(n.nodeType!==1)return;\
     if(n.matches('textarea.autogrow'))soon(n);\
     else n.querySelectorAll('textarea.autogrow').forEach(soon);});});})\
     .observe(document.body,{childList:true,subtree:true});}\
     document.querySelectorAll('textarea.autogrow').forEach(fit);})();";

/// The editable body of one drafted comment. A component of its own only
/// because it needs a hook, and hooks cannot be called inside the `for` over
/// the comments.
#[component]
fn ReviewCommentEdit(index: usize, body: String, rows: usize) -> Element {
    // Uncontrolled (see `ui/textfield.rs`): the diff dialog edits the same
    // `reviewdraft` comment while this panel is mounted underneath it.
    let mut pushback = use_push_back(body.clone());
    rsx! {
        for g in [pushback.key()] {
            textarea {
                key: "{g}",
                class: "review-comment-edit autogrow",
                rows: "{rows}",
                initial_value: "{body}",
                // A remount mints a fresh node; the panel-level script's
                // observer sizes it, so there is nothing to do here.
                oninput: move |e| {
                    pushback.typed(&e.value());
                    reviewdraft::set_body(index, e.value());
                },
            }
        }
    }
}

/// A `rows` estimate used only until the autogrow script measures the box for
/// real — and as the final height if scripting is unavailable. Counts hard line
/// breaks and allows one wrapped line per ~72 characters.
pub(super) fn fallback_rows(body: &str) -> usize {
    let rows: usize = body.lines().map(|l| 1 + l.len() / 72).sum();
    rows.clamp(2, 24)
}

/// Keys the panel remount (see `ReviewDetail`).
fn status_discriminant(s: &ReviewStatus) -> &'static str {
    match s {
        ReviewStatus::ToReview => "to-review",
        ReviewStatus::Reviewing => "reviewing",
        ReviewStatus::AwaitingValidation { .. } => "validate",
        ReviewStatus::Reviewed => "reviewed",
        ReviewStatus::Fixing { .. } => "fixing",
        ReviewStatus::FixReady { .. } => "fix-ready",
        ReviewStatus::MergedWithoutReview { merged: true } => "ext-merged",
        ReviewStatus::MergedWithoutReview { merged: false } => "ext-closed",
        ReviewStatus::Failed { .. } => "failed",
    }
}

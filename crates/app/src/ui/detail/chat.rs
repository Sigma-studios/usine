//! The shared "Agent Chat" section: one textarea, two ways to use it. "Request
//! changes" bounces the work back through the panel's own dispatch (each call
//! site wires its command); "Ask questions" runs a read-only Q&A turn that
//! returns the card to where it sits, with the answer rendered here.

use dioxus::prelude::*;
use usine_core::{CardState, DesignSub, ExchangeKind, ExecutorCommand, PrReviewSub, ReviewSub};
use uuid::Uuid;

use super::edit::{attach_from_clipboard, paste_pending, AttachButton, AttachmentChips};
use crate::state::AppState;
use crate::ui::diffdialog::open_diff_dialog_at;
use crate::ui::drafts;
use crate::ui::time::Stamp;
use crate::ui::widgets::ArtifactText;

/// The one line above the box, at every gate that renders this section. It used
/// to be a two-line paragraph rewritten per stage — five near-identical
/// variants saying the same thing the two buttons already say. What differs per
/// stage is what "request changes" *does*, which now rides on that button's
/// tooltip.
pub(super) const CHAT_HINT: &str = "Send this back to the agent, or just ask about the work.";

/// Props: `hint` overrides [`CHAT_HINT`] (only the plan panel needs to, since
/// its request button also carries the answered questions);
/// `on_request` dispatches the panel-specific change command with the typed
/// text; `None` (the finished `Done` / merged panels, whose PR is gone) drops
/// the request button and leaves only "Ask questions". `request_enabled_when_blank` lets the plan panel submit answered
/// questions with no free-form text (its request folds both), and
/// `request_label` lets it retitle the button to what the send actually does
/// (e.g. "Send answers") — with `request_label_nonblank` overriding it while
/// the box holds text, for sends that fold the typed feedback in. The textarea
/// is a draft: typed-but-unsent text survives deselects, state changes, and
/// moves between the parked states that all render this section.
#[component]
pub(super) fn AgentChatSection(
    card_id: Uuid,
    #[props(default = CHAT_HINT.to_string())] hint: String,
    on_request: Option<EventHandler<String>>,
    #[props(default = false)] request_enabled_when_blank: bool,
    request_label: Option<String>,
    request_label_nonblank: Option<String>,
    /// What the request button actually does at this stage — the per-stage
    /// specifics the shared hint no longer spells out.
    request_title: Option<String>,
) -> Element {
    let state = use_context::<AppState>();
    // The other half of the `renders_chat` coupling: this section carries the
    // card's only attach control at the states that render it, so if a gate ever
    // renders one that `renders_chat` doesn't list, the panel drops its top-level
    // attachments section and the card is left with no way to attach at all.
    debug_assert!(
        state
            .cards
            // `peek`, not `read`: this check must not subscribe the section to
            // the card list, or a debug build would re-render on edits a release
            // build ignores.
            .peek()
            .iter()
            .find(|c| c.id == card_id)
            .is_none_or(|c| renders_chat(&c.state)),
        "AgentChatSection rendered at a state `renders_chat` says has none — \
         the panel-top Attachments section is being dropped for nothing",
    );
    let mut text = drafts::use_draft(card_id, "chat", String::new);
    // The box is *uncontrolled* (`initial_value` → `defaultValue`), so a
    // re-render can never rewind what has been typed since the keystroke that
    // caused it — see `src/stress.rs`. The cost is that clearing the signal no
    // longer clears the DOM: `defaultValue` doesn't touch a user-dirtied field.
    // Both sends therefore bump this generation, and the element is keyed with
    // it, so the clear lands as a fresh, empty element.
    let mut generation = use_signal(|| 0u32);
    let blank = text.read().trim().is_empty();
    // An image paste still being read: sending now would outrun its attach.
    let pasting = paste_pending(card_id);
    let request_title = request_title
        .unwrap_or_else(|| "Sends the work back to the agent with this text".to_string());
    let request_label = match (blank, request_label_nonblank) {
        (false, Some(l)) => l,
        _ => request_label.unwrap_or_else(|| "Request changes".to_string()),
    };
    let placeholder = if on_request.is_some() {
        "What should change — or what do you want to know?"
    } else {
        "What do you want to know about this work?"
    };

    rsx! {
        div { class: "section",
            h3 { "Agent Chat" }
            div { class: "hint", "{hint}" }
            ChatLog { card_id }
            AttachmentChips { card_id }
            // The attach control lives in the box it is evidence for: the
            // screenshot you paste at a gate belongs to the change you are
            // requesting, not to the card's opening prompt.
            div { class: "field attach-field",
                if crate::stress::fix_a() {
                    // A lone child's `key` is ignored — Dioxus only honors keys
                    // among siblings in a list — so the single-item `for` is what
                    // makes the generation bump actually remount the element.
                    for g in [generation()] {
                        textarea {
                            key: "{g}",
                            // Stable hook for the debug keystroke-drop harness.
                            id: "chat-input",
                            placeholder,
                            initial_value: "{text.peek()}",
                            oninput: move |e| {
                                let v = e.value();
                                crate::stress::record_chat_input(&v);
                                text.set(v);
                            },
                            onpaste: move |_| attach_from_clipboard(state, card_id),
                        }
                    }
                } else {
                    textarea {
                        id: "chat-input",
                        placeholder,
                        value: "{text}",
                        oninput: move |e| {
                            let v = e.value();
                            crate::stress::record_chat_input(&v);
                            text.set(v);
                        },
                        onpaste: move |_| attach_from_clipboard(state, card_id),
                    }
                }
                AttachButton { card_id, icon: true }
            }
            div { class: "row",
                if let Some(on_request) = on_request {
                    button {
                        class: "btn",
                        disabled: (blank && !request_enabled_when_blank) || pasting,
                        onclick: move |_| {
                            let t = text.read().trim().to_string();
                            if !t.is_empty() || request_enabled_when_blank {
                                on_request.call(t);
                                drafts::clear(card_id, "chat", text, String::new());
                                generation += 1;
                            }
                        },
                        title: "{request_title}",
                        "{request_label}"
                    }
                }
                button {
                    class: "btn",
                    disabled: blank || pasting,
                    title: "A read-only run: the agent answers here and the card stays exactly where it is",
                    onclick: move |_| {
                        let q = text.read().trim().to_string();
                        if !q.is_empty() {
                            state.send(ExecutorCommand::AskQuestion { card_id, question: q });
                            drafts::clear(card_id, "chat", text, String::new());
                            generation += 1;
                        }
                    },
                    "Ask questions"
                }
            }
        }
    }
}

/// The card's Agent Chat log — answered questions and requested changes, one
/// list: newest expanded, earlier ones collapsed behind a one-line summary.
/// A write run marks the log superseded, which collapses a stale answer
/// without dropping it; the latest change (or update) recap stays open through it, since
/// a later fix run doesn't make "what your request changed" any less true.
/// Renders nothing for an empty log. Read-only, so it can also sit on the
/// running self-review / validation faces, which have no send box.
#[component]
pub(super) fn ChatLog(card_id: Uuid) -> Element {
    let state = use_context::<AppState>();
    let log = state
        .answers
        .read()
        .get(&card_id)
        .cloned()
        .unwrap_or_default();
    let newest_open = log
        .exchanges
        .last()
        .is_some_and(|ex| !log.superseded || ex.kind != ExchangeKind::Question);
    if log.exchanges.is_empty() {
        return rsx! {};
    }
    rsx! {
        // The board's "Read unread answer" scrolls here.
        div { class: "qa-log", id: "agent-chat",
            // Newest first, and only it is ever rendered `open` — an older row
            // the user expanded keeps `open: false` in the vdom, so no
            // re-render force-collapses it.
            for (i , ex) in log.exchanges.iter().rev().enumerate() {
                details {
                    key: "{ex.asked_at}",
                    class: "qa-item",
                    open: i == 0 && newest_open,
                    summary { title: "{ex.question}",
                        if ex.kind == ExchangeKind::Change {
                            span { class: "badge kind qa-kind", "Change" }
                        }
                        if ex.kind == ExchangeKind::Update {
                            span { class: "badge kind qa-kind", "Update" }
                        }
                        "{summary_line(&ex.question)}"
                        ExchangeStamp { sent_at: ex.sent_at, done_at: ex.asked_at, kind: ex.kind }
                    }
                    if ex.kind == ExchangeKind::Update {
                        // Titled after the base it merged; there is no request
                        // to restate, only what the agent adapted (or why
                        // nothing needed to).
                        div { class: "hint", "What changed" }
                        if ex.answer.trim().is_empty() {
                            div { class: "hint", "No recap — see the transcript." }
                        } else {
                            ArtifactText {
                                text: ex.answer.clone(),
                                on_path: move |path: String| open_diff_dialog_at(card_id, path),
                            }
                        }
                    } else if ex.kind == ExchangeKind::Change {
                        if !ex.question.is_empty() {
                            div { class: "hint", "You requested" }
                            div { class: "plan-box", "{ex.question}" }
                        }
                        div { class: "hint", "What changed" }
                        if ex.answer.trim().is_empty() {
                            div { class: "hint", "No recap — see the transcript." }
                        } else {
                            ArtifactText {
                                text: ex.answer.clone(),
                                on_path: move |path: String| open_diff_dialog_at(card_id, path),
                            }
                        }
                    } else {
                        if !ex.question.is_empty() {
                            div { class: "hint", "You asked" }
                            div { class: "plan-box", "{ex.question}" }
                        }
                        div { class: "hint", "Answer" }
                        ArtifactText { text: ex.answer.clone() }
                    }
                }
            }
        }
    }
}

/// When an exchange was sent and answered: "asked 3 h ago · answered 2 h
/// ago", both exact times on hover. Exchanges recorded before the send time
/// was kept show only when they landed.
#[component]
fn ExchangeStamp(sent_at: i64, done_at: i64, kind: ExchangeKind) -> Element {
    let (sent, done) = match kind {
        ExchangeKind::Question => ("asked", "answered"),
        ExchangeKind::Change => ("requested", "done"),
        ExchangeKind::Update => ("started", "done"),
    };
    if sent_at > 0 {
        rsx! {
            Stamp { ts: sent_at, prefix: sent, inline: vec![(done.to_string(), done_at)] }
        }
    } else {
        rsx! {
            Stamp { ts: done_at, prefix: done }
        }
    }
}

/// The collapsed row's label: the text on one line, capped. A legacy entry
/// recorded before questions were kept falls back to a neutral label. Shared
/// with the panel's collapsed task, which wants the same one-line treatment.
pub(super) fn summary_line(question: &str) -> String {
    let flat = question.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return "Answer".to_string();
    }
    if flat.chars().count() > 90 {
        format!("{}…", flat.chars().take(89).collect::<String>())
    } else {
        flat
    }
}

/// The states whose panel renders an [`AgentChatSection`] — i.e. the ones that
/// carry their own attach control, so the panel-top attachments section would
/// duplicate it. Mirrors the call sites in `plan.rs`, `pr_create.rs`,
/// `pr_review.rs`, the merge gate and the finished (`Done` / merged) panels; computed from `effective()` so the
/// `Failed`/`Answering` wrappers resolve exactly as those panels do.
///
/// Deliberately exhaustive — no `_` arm — so a new state or sub-state has to be
/// classified here rather than silently defaulting. That covers one direction of
/// drift; the other (a gate quietly dropping its chat box, leaving the card with
/// no attach affordance at all) is caught by the `debug_assert!` below, which
/// fires whenever a state renders this section while this function says it
/// doesn't.
pub(in crate::ui) fn renders_chat(state: &CardState) -> bool {
    match state.effective() {
        CardState::Designing(DesignSub::AwaitingApproval { .. })
        | CardState::AwaitingReview(
            ReviewSub::ReadyForReview
            | ReviewSub::SelectingFixes { .. }
            | ReviewSub::ValidationFailed { .. }
            | ReviewSub::ReadyForPr,
        )
        | CardState::PrReview(PrReviewSub::Idle)
        | CardState::ReadyToMerge
        // The finished panels render it too, ask-only: the chat log survives
        // the merge and questions keep working there.
        | CardState::MergedWithoutReview { .. }
        | CardState::Done => true,

        // The running phases and the two panels with a send box of their own
        // (the intervention answer, the conclusion's "dig deeper", the
        // no-work verdict's "keep talking"): these keep
        // the panel-top attachments section.
        CardState::StartingBlock
        | CardState::Designing(DesignSub::Running | DesignSub::Intervention(_))
        | CardState::Investigating(_)
        | CardState::Concluded { .. }
        // Its own note box (the "keep talking" textarea) sends the text.
        | CardState::NothingToDo { .. }
        | CardState::Implementing(_)
        | CardState::AwaitingReview(
            ReviewSub::Reviewing
            | ReviewSub::ApplyingFixes
            | ReviewSub::Validating { .. }
            | ReviewSub::FixingValidation { .. },
        )
        | CardState::PrReview(
            PrReviewSub::FetchingComments
            | PrReviewSub::SelectingFixes { .. }
            | PrReviewSub::ApplyingFixes
            | PrReviewSub::ApplyingChange
            | PrReviewSub::AwaitingAnswer(_),
        ) => false,

        // Unreachable: `effective()` unwrapped both of these above.
        CardState::Failed { .. } | CardState::Answering { .. } | CardState::Updating { .. } => {
            false
        }
    }
}

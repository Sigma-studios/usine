//! The concluded-investigation panel: renders the conclusion, offers a
//! follow-up round ("dig deeper"), and can convert the card — in place — into
//! an implementation whose prompt carries the findings.

use dioxus::prelude::*;
use usine_core::{ExecutorCommand, InvestigationRound};
use uuid::Uuid;

use crate::state::AppState;
use crate::ui::drafts;
use crate::ui::textfield::use_push_back;
use crate::ui::time::Stamp;
use crate::ui::widgets::{ArtifactTabs, ArtifactText};

#[component]
pub(super) fn ConclusionPanel(
    card_id: Uuid,
    conclusion: String,
    rounds: Vec<InvestigationRound>,
    /// When the conclusion landed, epoch millis.
    at: i64,
) -> Element {
    let state = use_context::<AppState>();
    // The prose conclusion is the payload — it is what a follow-up quotes back
    // and what "turn into implementation" folds into the description — so the
    // blocks are views over it, stripped for display exactly as for the prompt.
    let prose = usine_core::conclusion_prose(&conclusion);
    let findings = usine_core::parse_findings(&conclusion);
    let findings_malformed = usine_core::findings_malformed(&conclusion);
    let (_, questions) = usine_core::parse_questions(&conclusion);
    let has_questions = !questions.is_empty();
    let n = questions.len();
    // Keyed on the conclusion they answer, like the plan panel's: a follow-up
    // round lands a new conclusion whose questions are different.
    let answers = drafts::use_draft_of(card_id, "investigate.answers", &conclusion, || {
        vec![String::new(); n]
    });
    let questions_for_submit = questions.clone();
    let mut follow_up = drafts::use_draft(card_id, "investigate.followup", String::new);
    // Nothing to send is nothing to do — same rule the chat section's two
    // buttons already follow, rather than a live button that no-ops.
    let blank =
        follow_up.read().trim().is_empty() && answers.read().iter().all(|a| a.trim().is_empty());
    // Uncontrolled (see `ui/textfield.rs`), so clearing the box after a send
    // only reaches the DOM through a remount.
    let mut pushback = use_push_back(follow_up.read().clone());

    rsx! {
        div { class: "section",
            h3 {
                "Conclusion"
                Stamp { ts: at }
            }
            ConclusionTabs { card_id, prose: prose.clone(), findings: findings.clone() }
            if findings_malformed {
                div { class: "hint",
                    "The agent attached a malformed findings block; the conclusion above is unaffected."
                }
            }
        }

        if has_questions {
            div { class: "section",
                h3 { "Questions" }
                div { class: "hint",
                    "Answer these, then investigate further or turn this into an implementation; your answers go along either way."
                }
                super::plan::QuestionList { questions: questions.clone(), answers }
            }
        }

        if !rounds.is_empty() {
            EarlierRounds { card_id, rounds }
        }

        div { class: "section", "data-submit-scope": "1",
            h3 { "Dig deeper" }
            div { class: "field",
                for g in [pushback.key()] {
                    textarea {
                        key: "{g}",
                        placeholder: "What should the agent look into next?",
                        initial_value: "{follow_up.peek()}",
                        oninput: move |e| {
                            pushback.typed(&e.value());
                            follow_up.set(e.value());
                        },
                        onpaste: move |_| super::edit::attach_from_clipboard(state, card_id),
                    }
                }
            }
            button {
                class: "btn",
                disabled: blank || super::edit::paste_pending(card_id),
                "data-submit": "1",
                title: format!(
                    "The agent re-investigates with this conclusion and every earlier round as context ({})",
                    crate::ui::shortcuts::submit_hint()
                ),
                onclick: move |_| {
                    // Answers and free-form text are one blob, same as the plan
                    // panel's send-back: neither input is lost.
                    let cur: Vec<String> = answers.read().clone();
                    let mut parts: Vec<String> = Vec::new();
                    if cur.iter().any(|a| !a.trim().is_empty()) {
                        parts.push(super::plan::build_answers_feedback(&questions_for_submit, &cur));
                    }
                    let text = follow_up.read().trim().to_string();
                    if !text.is_empty() {
                        parts.push(text);
                    }
                    let combined = parts.join("\n\n");
                    if !combined.is_empty() {
                        state.send(ExecutorCommand::FollowUpInvestigation { card_id, feedback: combined });
                        drafts::clear(card_id, "investigate.followup", follow_up, String::new());
                        drafts::clear(card_id, "investigate.answers", answers, vec![String::new(); n]);
                    }
                },
                "Investigate further"
            }
        }

        div { class: "section",
            h3 { "Turn into implementation" }
            button {
                class: "btn primary",
                disabled: super::edit::paste_pending(card_id),
                title: "Continues this card as an implementation: every round's conclusion, your follow-ups, answers and any unsent note are folded into the task description; press Start and the design agent merges them into one plan.",
                onclick: move |_| {
                    // Whatever is typed on the panel goes along — the core pairs
                    // the answers with the conclusion's questions.
                    let cur: Vec<String> = answers.read().clone();
                    let note = follow_up.read().trim().to_string();
                    state.send(ExecutorCommand::ConvertToImplementation { card_id, answers: cur, note });
                    drafts::clear(card_id, "investigate.followup", follow_up, String::new());
                    drafts::clear(card_id, "investigate.answers", answers, vec![String::new(); n]);
                },
                "Turn into implementation"
            }
        }
    }
}

/// The investigation's earlier rounds, newest first, each collapsed to its
/// verdict: what was concluded then and what the user sent back, kept within
/// reach while answering the current round's questions.
#[component]
pub(super) fn EarlierRounds(card_id: Uuid, rounds: Vec<InvestigationRound>) -> Element {
    rsx! {
        div { class: "section",
            h3 { "Earlier rounds" }
            div { class: "hint", "What earlier rounds concluded, and what you sent back." }
            div { class: "qa-log",
                for (n , round) in rounds.iter().enumerate().rev() {
                    details { key: "{round.at}", class: "qa-item",
                        {
                            let prose = usine_core::conclusion_prose(&round.conclusion);
                            let findings = usine_core::parse_findings(&round.conclusion);
                            let verdict = findings
                                .as_ref()
                                .map(|f| f.verdict.trim().to_string())
                                .filter(|v| !v.is_empty())
                                .or_else(|| {
                                    // `summary_line` reads "Answer" on empty
                                    // input — meaningless for a round.
                                    (!prose.trim().is_empty())
                                        .then(|| super::chat::summary_line(&prose))
                                });
                            let label = match &verdict {
                                Some(v) => format!("Round {} — {v}", n + 1),
                                None => format!("Round {}", n + 1),
                            };
                            let verdict = verdict.unwrap_or_default();
                            rsx! {
                                summary {
                                    span { title: "{verdict}", "{label}" }
                                    Stamp { ts: round.at, prefix: "followed up" }
                                }
                                div { class: "round-body",
                                    ConclusionTabs { card_id, prose, findings }
                                }
                                if !round.follow_up.is_empty() {
                                    div { class: "hint", "You followed up with" }
                                    div { class: "plan-box", "{round.follow_up}" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The conclusion, plus the agent's structured findings when it emitted them:
/// each claim as its own row with the `file:line` it rests on, instead of
/// references buried in prose.
#[component]
fn ConclusionTabs(card_id: Uuid, prose: String, findings: Option<usine_core::Findings>) -> Element {
    let state = use_context::<AppState>();
    // An investigation has no branch and no diff, so a file reference opens the
    // file in the configured editor rather than a diff view.
    let open_path = move |path: String| {
        state.send(ExecutorCommand::OpenPath { card_id, path });
    };
    let has_findings = findings.as_ref().is_some_and(|f| !f.findings.is_empty());
    let mut on_findings = use_signal(|| false);
    let showing_findings = has_findings && on_findings();
    rsx! {
        if has_findings {
            ArtifactTabs {
                labels: vec!["Conclusion".to_string(), "Findings".to_string()],
                active: if showing_findings { 1 } else { 0 },
                onselect: move |i: usize| on_findings.set(i == 1),
            }
        }
        if showing_findings {
            {
                let f = findings.clone().unwrap_or_default();
                rsx! {
                    if !f.verdict.is_empty() {
                        div { class: "conclusion-verdict", "{f.verdict}" }
                    }
                    div { class: "change-list",
                        for (i, finding) in f.findings.iter().enumerate() {
                            div { key: "{i}", class: "change-row finding-row",
                                div { class: "change-head",
                                    if !finding.confidence.is_empty() {
                                        span { class: "badge kind", "{finding.confidence}" }
                                    }
                                    for (j, e) in finding.evidence.iter().enumerate() {
                                        button {
                                            key: "{j}",
                                            class: "change-path link",
                                            onclick: {
                                                let label = evidence_label(e);
                                                move |_| open_path(label.clone())
                                            },
                                            "{evidence_label(e)}"
                                        }
                                    }
                                }
                                div { class: "change-what", "{finding.claim}" }
                            }
                        }
                    }
                    if !f.open_questions.is_empty() {
                        div { class: "hint", "Still open" }
                        ul { class: "handoff-list",
                            for (i, q) in f.open_questions.iter().enumerate() {
                                li { key: "{i}", "{q}" }
                            }
                        }
                    }
                }
            }
        } else {
            ArtifactText { text: prose.clone(), on_path: open_path }
        }
    }
}

/// A piece of evidence as `path:line` (or just the path when unnumbered).
fn evidence_label(e: &usine_core::Evidence) -> String {
    match e.line {
        Some(line) => format!("{}:{}", e.path, line),
        None => e.path.clone(),
    }
}

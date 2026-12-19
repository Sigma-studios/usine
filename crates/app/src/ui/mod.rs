//! UI components. Each reads `AppState` from context and renders signals; every
//! action (agent runs and direct CRUD alike) goes to the executor via the
//! `AppState` command helpers — the UI never touches the store itself.

mod adoptdialog;
mod board;
mod card;
mod cardmenu;
mod confirm;
mod dbhealth;
mod detail;
mod diffdialog;
pub(crate) mod drafts;
mod dropdown;
mod icons;
pub(crate) mod media;
mod newcard;
mod resize;
mod reviewboard;
pub(crate) mod reviewdraft;
mod search;
pub(crate) mod sessions;
mod settings;
mod shortcuts;
mod sidebar;
mod textfield;
pub(crate) mod time;
mod update;
mod usagebar;
mod widgets;

pub use adoptdialog::AdoptDialogHost;
pub use board::BoardArea;
pub use cardmenu::CardMenuHost;
pub use confirm::ConfirmHost;
pub use dbhealth::DbHealthBanner;
pub use detail::DetailArea;
#[cfg(debug_assertions)]
pub(crate) use diffdialog::open_diff_dialog;
pub(crate) use diffdialog::recompute_if_showing as recompute_diff_if_showing;
pub use diffdialog::DiffDialogHost;
pub use media::MediaPreviewHost;
pub use newcard::NewCardHost;
pub use resize::{Panel, PanelResizeHost, PanelResizer};
pub use reviewboard::ReviewBoard;
pub use search::SearchHost;
pub(crate) use sessions::NewSessionHost;
pub use settings::{ProjectSettingsModal, SettingsModal};
pub use shortcuts::ShortcutHost;
pub use sidebar::Sidebar;
pub use usagebar::UsageBar;

/// Where Stop would land `card`, as a phrase for the Stop confirms ("…and the
/// card returns to {phrase}"). Both Stop buttons share it so they name the
/// same destination the state machine picks.
pub(crate) fn stop_destination(card: &usine_core::Card) -> Option<&'static str> {
    use usine_core::{CardState, DesignSub, PrReviewSub, ReviewSub};
    Some(match usine_core::stop_target(card)? {
        CardState::StartingBlock => "the starting block",
        CardState::Designing(DesignSub::AwaitingApproval { .. }) => {
            "the plan awaiting your approval"
        }
        CardState::AwaitingReview(ReviewSub::ReadyForReview) => "review",
        CardState::AwaitingReview(ReviewSub::SelectingFixes { .. }) => "the self-review picker",
        CardState::AwaitingReview(ReviewSub::ReadyForPr) => "ready for PR",
        CardState::AwaitingReview(ReviewSub::ValidationFailed { .. }) => "the failed validation",
        CardState::Concluded { .. } => "its conclusion",
        CardState::NothingToDo { .. } => "its verdict",
        CardState::PrReview(PrReviewSub::Idle) => "the PR gate",
        CardState::ReadyToMerge => "the merge gate",
        // A question asked on a finished card.
        CardState::Done => "Done",
        CardState::MergedWithoutReview { .. } => "the merged-without-review column",
        _ => return None,
    })
}

use usine_core::{DraftComment, ExecutorCommand, ReviewEvent, SEVERITY_LEVELS};
use uuid::Uuid;

use crate::state::AppState;
// Re-exported so the event reducer in `state` can raise a dialog of its own (a
// merge conflict is discovered by the executor, not by a click).
pub(crate) use confirm::{request_confirm, request_quit_confirm, ConfirmAction, ConfirmRequest};

/// Scroll the detail panel to the section a board button names, so a button
/// whose card is already open does something visible instead of re-selecting an
/// already-selected card. Best-effort: a missing anchor (the panel is still
/// mounting, or the state moved on) is simply a no-op.
fn focus_section(anchor: &str) {
    dioxus::document::eval(&format!(
        // On a timeout, not a single `requestAnimationFrame`: the caller has
        // just selected the card, and the panel that owns the anchor has not
        // rendered yet when the next frame runs.
        "setTimeout(function(){{\
           var el = document.getElementById('{anchor}');\
           if (el) el.scrollIntoView({{ block: 'center', behavior: 'smooth' }});\
         }}, 80);"
    ));
}

/// Open a card and land on the section the caller's button names.
pub(crate) fn open_card_at(state: AppState, id: Uuid, anchor: &'static str) {
    state.select_card(Some(id));
    focus_section(anchor);
}

/// Run an irreversible, outward-facing command (Create PR / Merge) behind a
/// themed confirm dialog. In demo mode nothing real happens, so it fires
/// immediately without a prompt.
fn confirm_then_send(
    state: AppState,
    title: &str,
    message: String,
    confirm_label: &str,
    cmd: ExecutorCommand,
) {
    if crate::state::demo_mode() {
        state.send(cmd);
        return;
    }
    request_confirm(ConfirmRequest {
        title: title.to_string(),
        message,
        confirm_label: confirm_label.to_string(),
        danger: false,
        action: ConfirmAction::Send(cmd),
    });
}

/// The criticality of what is about to be posted, as " (1 critical, 2 medium)",
/// most severe first with unrated comments last.
///
/// Publishing is irreversible and the level rides out with each comment, so the
/// dialog names it — including how many comments carry no judgement at all.
/// Empty when nothing is selected.
fn severity_breakdown(drafts: &[DraftComment]) -> String {
    // One pass over the drafts, normalising each severity once: counts land in
    // `SEVERITY_LEVELS` order, with anything unrated in the trailing slot.
    let mut counts = [0usize; SEVERITY_LEVELS.len() + 1];
    for d in drafts.iter().filter(|d| d.selected) {
        counts[usine_core::severity_rank(&d.severity).unwrap_or(SEVERITY_LEVELS.len())] += 1;
    }
    let mut parts: Vec<String> = SEVERITY_LEVELS
        .iter()
        .zip(counts)
        .filter(|&(_, n)| n > 0)
        .map(|(level, n)| format!("{n} {level}"))
        .collect();
    if let n @ 1.. = counts[SEVERITY_LEVELS.len()] {
        parts.push(format!("{n} untagged"));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!(" ({})", parts.join(", "))
}

/// Publish a drafted review to GitHub behind a confirm dialog, from either
/// validation surface (the detail panel's list or the diff viewer).
///
/// Posting a review is outward-facing and effectively irreversible — the comments
/// land on someone else's PR under the user's name — so it gets the same gate as
/// Create PR and Merge. The dialog states exactly what will be sent, because the
/// verdict (approve vs. request changes) matters as much as the comment count.
///
/// On confirm the diff viewer is closed. The shared draft buffer is *kept*: the
/// review stays `AwaitingValidation` until the upload finishes, during which the
/// panel shows the submitted values locked ("Publishing…"), and a failed publish
/// leaves them in place to retry. It's dropped once the status moves on
/// (`AppState`'s `ReviewTaskUpdated` handler → `reviewdraft::clear_for`).
fn confirm_publish_review(
    state: AppState,
    review_id: Uuid,
    drafts: Vec<DraftComment>,
    event: ReviewEvent,
    body: String,
) {
    // Nothing to post (the buttons are disabled for this; guard anyway): the
    // forge rejects a non-approve review with an empty body.
    if reviewdraft::needs_summary(&drafts, &body, event) {
        return;
    }
    // Approve with nothing else attached: say so plainly rather than describing
    // a "summary-only review" whose summary doesn't exist.
    let bare = reviewdraft::is_bare_approval(&drafts, &body, event);
    let selected = drafts.iter().filter(|d| d.selected).count();
    let what = match selected {
        0 => "a summary-only review".to_string(),
        1 => format!("1 inline comment{}", severity_breakdown(&drafts)),
        n => format!("{n} inline comments{}", severity_breakdown(&drafts)),
    };
    let cmd = ExecutorCommand::PublishReview {
        review_id,
        drafts,
        event,
        body,
    };
    if crate::state::demo_mode() {
        state.send(cmd);
        close_review_validation();
        return;
    }
    let host = state
        .review_task(review_id)
        .map(|t| state.forge_of(t.project_id))
        .unwrap_or_default()
        .display_name();
    let (title, message, confirm_label) = if bare {
        (
            "Approve PR",
            format!(
                "Approve this pull request on {host}? This posts an approval under \
                 your account and can't be undone from here."
            ),
            "Approve",
        )
    } else {
        (
            "Publish review",
            format!(
                "Submit {what} to {host} as “{}”? This posts on the contributor's pull \
                 request under your account and can't be undone from here.",
                event.label()
            ),
            "Publish",
        )
    };
    request_confirm(ConfirmRequest {
        title: title.into(),
        message,
        confirm_label: confirm_label.into(),
        danger: false,
        action: ConfirmAction::PublishReview(cmd),
    });
}

/// Publish the drafted review *and* have an agent fix its comments, behind the
/// same confirm as a plain publish — it posts the same review, and then some.
///
/// The dialog is explicit about both halves: the comments go out carrying a
/// promise the user is making on their own behalf, and the fix that follows
/// touches someone else's branch. It also states the part that makes this safe
/// to accept — nothing is pushed until the diff has been approved.
fn confirm_publish_and_fix_review(
    state: AppState,
    review_id: Uuid,
    drafts: Vec<DraftComment>,
    event: ReviewEvent,
    body: String,
) {
    let n = drafts.iter().filter(|d| d.selected).count();
    let breakdown = severity_breakdown(&drafts);
    let cmd = ExecutorCommand::PublishReviewAndFix {
        review_id,
        drafts,
        event,
        body,
    };
    if crate::state::demo_mode() {
        state.send(cmd);
        close_review_validation();
        return;
    }
    request_confirm(ConfirmRequest {
        title: "Publish & fix".into(),
        message: format!(
            "Submit {n} inline comment(s){breakdown} as “{}”, each saying you'll fix it yourself, then have              an agent fix all {n} in the PR's checkout? Nothing is pushed until you approve the              diff.",
            event.label()
        ),
        confirm_label: "Publish & fix".into(),
        // Same handling as a plain publish: close the diff viewer, keep the
        // edits until the review leaves `AwaitingValidation`.
        action: ConfirmAction::PublishReview(cmd),
        danger: false,
    });
}

/// Push a committed fix onto the contributor's own PR branch. Outward-facing and
/// not undoable from here — it rewrites what their branch points at — so it
/// names the branch it will write to.
pub(crate) fn confirm_push_review_fix(state: AppState, review_id: Uuid, head_ref: String) {
    confirm_then_send(
        state,
        "Push the fix",
        format!(
            "Push the committed fix to `{head_ref}` on the contributor's pull request? It lands              under your account, and a comment on the PR will say so."
        ),
        "Push",
        ExecutorCommand::PushReviewFix { review_id },
    );
}

/// Abandon a committed fix. Destructive (the commits go with the checkout) *and*
/// outward-facing: a retraction is posted so the author isn't left waiting.
pub(crate) fn confirm_discard_review_fix(review_id: Uuid) {
    request_confirm(ConfirmRequest {
        title: "Discard the fix".into(),
        message: "Throw away the committed fix and its checkout? A comment is posted on the PR                   telling the author the fix isn't coming, so the comments become theirs to                   address."
            .into(),
        confirm_label: "Discard".into(),
        danger: true,
        action: ConfirmAction::Send(ExecutorCommand::DiscardReviewFix { review_id }),
    });
}

/// Approve a PR outright, skipping the review agent — for the PRs the user has
/// already read and judged fine on their own. Same outward-facing gate as
/// publishing a drafted review: it's the same POST, just with no comments and
/// no summary.
pub(crate) fn confirm_approve_review(state: AppState, review_id: Uuid, pr_number: u64) {
    let pr = state
        .review_task(review_id)
        .map(|t| state.forge_of(t.project_id))
        .unwrap_or_default()
        .pr_ref(pr_number);
    confirm_then_send(
        state,
        "Approve pull request",
        format!(
            "Approve PR {pr} without running a review agent? The approval posts \
             on the contributor's pull request under your account and can't be undone \
             from here."
        ),
        "Approve",
        ExecutorCommand::PublishReview {
            review_id,
            drafts: Vec::new(),
            event: ReviewEvent::Approve,
            body: String::new(),
        },
    );
}

/// Close the diff viewer once a review has been submitted. The edit buffer is
/// left alone — see `confirm_publish_review` for why and when it's dropped.
pub(crate) fn close_review_validation() {
    diffdialog::dismiss_dialog();
}

/// Dismiss a PR from the review board, behind a confirm.
///
/// This is permanent in a way the label doesn't suggest: the PR number is
/// recorded as dismissed forever, so no later scan will ever surface it again.
/// There is no undo, which is exactly why it asks first.
pub(crate) fn confirm_dismiss_review(review_id: Uuid, pr_number: u64) {
    request_confirm(ConfirmRequest {
        title: "Dismiss pull request".into(),
        message: format!(
            "Remove PR #{pr_number} from the review board? It won't come back on a \
             later scan, and any checkout made for it is torn down."
        ),
        confirm_label: "Dismiss".into(),
        danger: true,
        action: ConfirmAction::Send(ExecutorCommand::DismissReview { review_id }),
    });
}

/// Discard a drafted review that's awaiting validation. Same command as dismiss —
/// and the same permanence — but phrased for the case where the agent's work is
/// what's being thrown away.
pub(crate) fn confirm_discard_review(review_id: Uuid) {
    request_confirm(ConfirmRequest {
        title: "Discard review".into(),
        message: "Throw away these drafted comments and drop the PR from the board? \
                  Nothing is posted on the PR, and it won't reappear on a later scan."
            .into(),
        confirm_label: "Discard".into(),
        danger: true,
        action: ConfirmAction::Send(ExecutorCommand::DismissReview { review_id }),
    });
}

//! The detail panel of one session: its conversation, the answer panel when
//! the agent asked something, and the composer for the next message.

use std::path::{Path, PathBuf};

use dioxus::html::HasFileData;
use dioxus::prelude::*;
use usine_core::{
    BgTask, BgTaskKind, BgTaskStatus, ExecutorCommand, OpenTarget, Provider, Session, SessionAccess,
    SessionStatus, SessionTurn, SessionTurnKind,
};
use uuid::Uuid;

use super::work::{section_bounds, WorkSection};
use super::{ago, home_dir, open_file, request_block_session, reveal, shorten_home, turn_stamp};
use crate::state::AppState;
use crate::ui::confirm::{
    request_confirm, request_confirm_with_note, ConfirmAction, ConfirmRequest,
};
use crate::ui::detail::{
    attach_from_clipboard, paste_pending, AttachButton, AttachmentChips, InterventionPanel,
};
use crate::ui::drafts;
use crate::ui::media::{open_media_preview, MediaItem};
use crate::ui::widgets::{model_label, provider_value, ArtifactText};
use crate::ui::{Panel, PanelResizer};

/// Tooltip of the composer's paperclip.
const SESSION_ATTACH_TITLE: &str = "Sent with your next message — Claude reads images and files \
    by path; Codex also receives images directly";

#[component]
pub(crate) fn SessionDetail() -> Element {
    let state = use_context::<AppState>();
    let sel = *state.selected_session.read();
    let Some(session) = sel.and_then(|id| state.session(id)) else {
        return rsx! {};
    };
    let id = session.id;
    let home = home_dir();
    let folder = session.folder.clone();
    let folder_label = shorten_home(&folder, home.as_deref());
    let provider = session.provider.label();
    let provider_class = provider_value(session.provider);
    let model = model_label(&session.spec.model).to_string();
    let effort = session.spec.effort.label();
    let access = session.access;
    let status = session.status.label();
    let status_class = match &session.status {
        SessionStatus::NotStarted => "badge status",
        SessionStatus::Running => "badge status",
        SessionStatus::NeedsAnswer(_) => "badge status warn",
        SessionStatus::Finished => "badge status",
        SessionStatus::Failed { .. } => "badge status danger",
    };
    let cost = session.cost;
    let running = session.is_running();
    let failed = matches!(session.status, SessionStatus::Failed { .. });
    // The access badge switches it; a running turn keeps the one it started
    // with.
    let other_access = match access {
        SessionAccess::ReadOnly => SessionAccess::FullAccess,
        SessionAccess::FullAccess => SessionAccess::ReadOnly,
    };
    let access_title = format!(
        "{}. Click to switch to {}{}",
        match access {
            SessionAccess::ReadOnly => "The agent can only read this folder",
            SessionAccess::FullAccess => "The agent can edit files and run commands without asking",
        },
        other_access.label(),
        if running { " (applies from the next turn)" } else { "" },
    );
    let archived = session.archived;
    let blocked = session.blocked;
    let blocked_note = session.blocked_note.clone();
    // Only point at the note when there is one to read.
    let blocked_title = if blocked_note.is_some() {
        "Out of the attention counts until you unblock it; the message below is your own note"
    } else {
        "Out of the attention counts until you unblock it"
    };
    let note_label = if blocked_note.is_some() {
        "Edit blocked message"
    } else {
        "Add blocked message"
    };
    let block_title = session.title.clone();
    // A saved session has nothing to clear: nothing was sent yet.
    let can_clear = !running && !session.is_not_started() && !session.turns.is_empty();
    let crowded = folder_in_use(&state, &session);

    rsx! {
        div { class: "detail session-detail",
            PanelResizer { panel: Panel::Detail }
            div { class: "detail-header",
                div { class: "detail-title-row",
                    // Keyed per session so switching sessions remounts the input
                    // (and drops a half-typed rename of the previous one).
                    for t in [session.title.clone()] {
                        input {
                            key: "{id}",
                            class: "detail-title-input",
                            initial_value: "{t}",
                            "aria-label": "Session title",
                            onchange: move |e| {
                                let title = e.value();
                                if !title.trim().is_empty() {
                                    state.send(ExecutorCommand::RenameSession { session_id: id, title });
                                }
                            },
                        }
                    }
                    button {
                        class: "detail-close",
                        "aria-label": "Close panel",
                        onclick: move |_| state.select_session(None),
                        "×"
                    }
                }
                div { class: "session-folder-row",
                    span { class: "session-folder-path", title: "{folder.display()}", "{folder_label}" }
                    button {
                        class: "btn subtle small",
                        title: "Reveal in Finder",
                        onclick: {
                            let folder = folder.clone();
                            move |_| reveal(&folder)
                        },
                        "Reveal"
                    }
                    button {
                        class: "btn subtle small",
                        title: "Open this folder in your terminal (set the command in Settings)",
                        onclick: move |_| state.send(ExecutorCommand::OpenSessionFolder { session_id: id, target: OpenTarget::Terminal }),
                        "Terminal"
                    }
                    button {
                        class: "btn subtle small",
                        title: "Open this folder in your editor (set the command in Settings)",
                        onclick: move |_| state.send(ExecutorCommand::OpenSessionFolder { session_id: id, target: OpenTarget::Editor }),
                        "Editor"
                    }
                    button {
                        class: "btn subtle small",
                        title: "Copy the folder path",
                        onclick: {
                            let folder = folder.clone();
                            move |_| {
                                if let Ok(mut cb) = arboard::Clipboard::new() {
                                    let _ = cb.set_text(folder.display().to_string());
                                    crate::toast::push_toast(usine_core::Severity::Info, "Path copied");
                                }
                            }
                        },
                        "Copy path"
                    }
                }
                div { class: "card-meta",
                    if running {
                        span { class: "spinner" }
                    }
                    span { class: "badge provider {provider_class}", "{provider}" }
                    span { class: "badge", "{model} · {effort}" }
                    button {
                        class: if access == SessionAccess::ReadOnly { "badge badge-toggle" } else { "badge warn badge-toggle" },
                        title: "{access_title}",
                        onclick: move |_| state.send(ExecutorCommand::SetSessionAccess { session_id: id, access: other_access }),
                        "{access.label()}"
                    }
                    span { class: "{status_class}", "{status}" }
                    if blocked {
                        span { class: "badge blocked", title: "{blocked_title}", "Blocked" }
                    }
                    if !cost.is_zero() {
                        span { class: "badge cost", "{cost}" }
                    }
                }
                if blocked {
                    if let Some(note) = blocked_note.clone() {
                        div { class: "blocked-note", "{note}" }
                    }
                }
                div { class: "row session-actions",
                    if failed {
                        button {
                            class: "btn primary",
                            title: "Re-send your last message",
                            onclick: move |_| state.send(ExecutorCommand::RetrySession { session_id: id }),
                            "Retry"
                        }
                    }
                    if !archived {
                        button {
                            class: "btn subtle",
                            onclick: {
                                let block_title = block_title.clone();
                                move |_| {
                                    if blocked {
                                        state.send(ExecutorCommand::SetSessionBlocked { session_id: id, blocked: false, note: None });
                                    } else {
                                        request_block_session(id, &block_title);
                                    }
                                }
                            },
                            if blocked { "Mark unblocked" } else { "Mark blocked" }
                        }
                    }
                    // Unmarking drops the message, so this is the only way to
                    // fix it in place. Saving blank keeps the session blocked.
                    if blocked && !archived {
                        button {
                            class: "btn subtle",
                            onclick: {
                                let block_title = block_title.clone();
                                let blocked_note = blocked_note.clone();
                                move |_| {
                                    request_confirm_with_note(
                                        ConfirmRequest {
                                            title: note_label.into(),
                                            message: format!(
                                                "Message shown on “{block_title}” while it stays blocked. Leave it empty to drop the message.",
                                            ),
                                            confirm_label: "Save".into(),
                                            danger: false,
                                            action: ConfirmAction::BlockSession(id),
                                        },
                                        blocked_note.clone().unwrap_or_default(),
                                    );
                                }
                            },
                            "{note_label}"
                        }
                    }
                    if can_clear {
                        button {
                            class: "btn subtle",
                            title: "Start over with a fresh agent — wipes this conversation",
                            onclick: {
                                let block_title = block_title.clone();
                                move |_| {
                                    request_confirm(ConfirmRequest {
                                        title: "Clear session".into(),
                                        message: format!(
                                            "Wipe “{block_title}” and start over with a fresh agent? The conversation and its work log are deleted and can't be recovered.",
                                        ),
                                        confirm_label: "Clear".into(),
                                        danger: true,
                                        action: ConfirmAction::Send(ExecutorCommand::ClearSession { session_id: id }),
                                    });
                                }
                            },
                            "Clear session"
                        }
                    }
                    if !running {
                        button {
                            class: "btn subtle",
                            onclick: move |_| state.send(ExecutorCommand::ArchiveSession { session_id: id, archived: !archived }),
                            if archived { "Unarchive" } else { "Archive" }
                        }
                    }
                }
                if crowded {
                    div { class: "hint warn", "Another agent is working in this folder." }
                }
            }
            // Keyed on the scroll container so another session starts at the top
            // with fresh per-session form state (see `CardDetail`).
            for k in [id] {
                div { key: "{k}", class: "detail-body",
                    Conversation { session: session.clone() }
                }
            }
            for k in [id] {
                div { key: "{k}", class: "session-footer",
                    if let SessionStatus::NeedsAnswer(iv) = &session.status {
                        div { class: "session-answer",
                            InterventionPanel {
                                card_id: id,
                                question: iv.question.clone(),
                                options: iv.options.clone(),
                                on_answer: move |text: String| state.answer_session(id, text),
                            }
                            AttachmentChips { card_id: id }
                            div { class: "row",
                                AttachButton { card_id: id, title: SESSION_ATTACH_TITLE.to_string() }
                            }
                        }
                    } else {
                        Composer {
                            session_id: id,
                            running,
                            not_started: session.is_not_started(),
                            steerable: running && session.provider == Provider::Claude,
                            has_queue: !session.queued.is_empty(),
                            wrapping_up: session.is_wrapping_up(),
                            awaiting: session.awaiting_background,
                        }
                    }
                }
            }
        }
    }
}

/// Whether another agent works in this session's folder right now: a running
/// session, or a running card whose project or worktree is that folder.
fn folder_in_use(state: &AppState, session: &Session) -> bool {
    let same = |p: &Path| p == session.folder;
    let other_session = state
        .sessions
        .read()
        .values()
        .any(|s| s.id != session.id && s.is_running() && same(&s.folder));
    if other_session {
        return true;
    }
    let projects = state.projects.read();
    state.cards.read().iter().any(|c| {
        c.state.is_running()
            && (c.worktree_path.as_deref().is_some_and(same)
                || projects
                    .iter()
                    .any(|p| p.id == c.project_id && same(&p.path)))
    })
}

#[component]
fn Conversation(session: Session) -> Element {
    let folder = session.folder.clone();
    // Scroll to the newest turn as the conversation grows.
    let n = session.turns.len();
    let id = session.id;
    let state = use_context::<AppState>();
    // Lines are persisted but only streamed while a run is live: ask for the
    // stored ones once, so earlier work blocks fill in (see `TranscriptView`).
    use_hook(move || {
        if !state.transcripts_loaded.peek().contains(&id) {
            state.send(ExecutorCommand::LoadTranscript { card_id: id });
        }
    });
    let running = session.is_running();
    let now = usine_core::now_millis();
    let bounds = section_bounds(&session.turns);
    let last_bound = bounds.len().checked_sub(1);
    // A new turn (or opening the session) jumps to the end; the follow
    // controller then keeps it pinned through every height change.
    use_effect(use_reactive!(|n| {
        let _ = n;
        dioxus::document::eval(&format!(
            "setTimeout(function(){{{}\
             var t=document.getElementById('session-turns-{id}');\
             var b=t&&t.closest('.detail-body');if(b&&b._follow)b._follow.settle(true);}},0);",
            follow_js(id)
        ));
    }));
    rsx! {
        div { id: "session-turns-{id}", class: "session-turns",
            for (i , turn) in session.turns.iter().enumerate() {
                {
                    let work_folder = folder.clone();
                    let folder = folder.clone();
                    let open_path = move |p: String| {
                        let path = folder.join(p.split(':').next().unwrap_or(&p));
                        if path.exists() {
                            reveal(&path);
                        }
                    };
                    // The work block this turn opens, if any (see `section_bounds`).
                    let work = bounds.iter().position(|b| b.after_turn == i).map(|w| rsx! {
                        WorkSection {
                            key: "w{i}",
                            id,
                            folder: work_folder.clone(),
                            start: bounds[w].start,
                            end: bounds[w].end,
                            live: running && Some(w) == last_bound,
                            final_text: bounds[w].final_text.clone(),
                        }
                    });
                    match turn.kind {
                        SessionTurnKind::User | SessionTurnKind::Answer | SessionTurnKind::Notice => {
                            let (head, rest) = notice_parts(&turn.text);
                            rsx! {
                                if turn.kind == SessionTurnKind::Notice {
                                    details { key: "{i}", class: "turn turn-notice",
                                        summary { title: "Usine sent this to the agent",
                                            "{head}"
                                            TurnTime { ts: turn.ts, now }
                                        }
                                        div { class: "turn-text", "{rest}" }
                                    }
                                } else {
                                    div { key: "{i}", class: "turn turn-user",
                                        if turn.kind == SessionTurnKind::Answer {
                                            div { class: "turn-label", "Your answer" }
                                        }
                                        if !turn.text.is_empty() {
                                            div { class: "turn-text", "{turn.text}" }
                                        }
                                        TurnAttachments { paths: turn.attachments.clone() }
                                        TurnTime { ts: turn.ts, now }
                                    }
                                }
                                {work}
                            }
                        }
                        SessionTurnKind::Agent => rsx! {
                            div { key: "{i}", class: "turn turn-agent",
                                if turn.text.trim().is_empty() {
                                    div { class: "hint", "The agent finished without a reply." }
                                } else {
                                    ArtifactText { text: turn.text.clone(), on_path: open_path }
                                }
                                TurnTime { ts: turn.ts, now }
                            }
                            // What the run did after this reply (background
                            // agents reporting, the agent resuming).
                            {work}
                        },
                        SessionTurnKind::Question => rsx! {
                            div { key: "{i}", class: "turn turn-question",
                                div { class: "turn-label",
                                    "The agent asks"
                                    TurnTime { ts: turn.ts, now }
                                }
                                ArtifactText { text: turn.text.clone(), on_path: open_path, bare: true }
                            }
                        },
                        SessionTurnKind::Error => rsx! {
                            div { key: "{i}", class: "turn turn-error",
                                "{turn.text}"
                                TurnTime { ts: turn.ts, now }
                            }
                        },
                        SessionTurnKind::Interrupted => rsx! {
                            div { key: "{i}", class: "turn turn-interrupted",
                                "■ {turn.text}"
                                TurnTime { ts: turn.ts, now }
                            }
                        },
                    }
                }
            }
            if session.is_not_started() {
                div { class: "session-empty",
                    "Not started — nothing has been sent to {session.provider.label()} yet."
                }
            } else if session.turns.is_empty() && !running {
                div { class: "session-empty", "Send a message to start a fresh conversation." }
            }
            if running {
                div { class: "turn-live",
                    if let Some(waiting) = waiting_line(&session) {
                        // The agent replied and only its background work goes
                        // on: nothing to wait for before writing back.
                        div { class: "turn turn-waiting",
                            span { class: "waiting-dot" }
                            span { "{waiting}" }
                        }
                    } else {
                    div { class: "turn turn-working",
                        span { class: "spinner" }
                        if let Some(note) = &session.status_note {
                            span { class: "status-note", "{note.text}" }
                            span { class: "status-note-age", "· {ago(note.ts, usine_core::now_millis())}" }
                        } else {
                            span { "Working…" }
                        }
                    }
                    }
                    BackgroundTasks { tasks: session.bg_tasks.clone(), running: true }
                }
            } else if !session.bg_tasks.is_empty() {
                BackgroundTasks { tasks: session.bg_tasks.clone(), running: false }
            }
            if !session.queued.is_empty() {
                // A pending question counts as in flight: the queue follows the
                // answer's turn.
                QueuedTurns {
                    session_id: id,
                    turns: session.queued.clone(),
                    running: matches!(session.status, SessionStatus::Running | SessionStatus::NeedsAnswer(_)),
                }
            }
        }
    }
}

/// Installs (once per scroll container) the controller that keeps a session's
/// conversation pinned to its bottom. It sets `.detail-body`'s `scrollTop`
/// directly — `scrollIntoView` would also scroll the `overflow: hidden` window —
/// and re-settles whenever the turns or the panel change height: a Working
/// block folding when a run ends, the footer swapping to the question panel,
/// the composer being resized.
///
/// - Following only applies while the reader is within 120px of the bottom;
///   otherwise a settle just clamps a now-too-large `scrollTop`.
/// - Only the reader's own scrolls change that: the scroll event a settle's
///   own write fires (a frame later, maybe after more content landed) is
///   skipped.
/// - Growth the reader causes — clicking inside the turns to open a Working
///   block, "show all", a notice — is not followed: the clicked header stays
///   put, and following resumes only if the reader is still near the bottom.
/// - A settle writes nothing when nothing moved; a programmatic write cancels
///   a smooth/touchpad scroll in progress. When the scroll range shrank (or the
///   position had to be clamped) it steps 1px short first: WebKitGTK can keep
///   painting a stale offset then (a blank gap, the last message cut at the
///   top, no scrolling), and a real scroll change forces the repaint.
///
/// Re-running it for another session's turns (same panel) re-targets the
/// observer.
fn follow_js(id: Uuid) -> String {
    format!(
        "(function(){{\
         var turns=document.getElementById('session-turns-{id}');if(!turns)return;\
         var body=turns.closest('.detail-body');if(!body)return;\
         var f=body._follow;\
         if(f){{if(f.turns!==turns){{f.ro.unobserve(f.turns);f.turns=turns;f.ro.observe(turns);}}return;}}\
         f=body._follow={{stick:true,turns:turns,max:0,wrote:-1,userAt:-1e9}};\
         var gap=function(){{return body.scrollHeight-body.scrollTop-body.clientHeight;}};\
         var put=function(t){{body.scrollTop=t;f.wrote=t;}};\
         f.settle=function(force){{if(force)f.stick=true;\
         var max=Math.max(0,body.scrollHeight-body.clientHeight),cur=body.scrollTop;\
         var shrank=max<f.max;f.max=max;\
         var user=!force&&performance.now()-f.userAt<600;\
         var t=f.stick&&!user?max:Math.min(cur,max);\
         if(force||shrank||cur>max){{if(t>0)body.scrollTop=t-1;put(t);}}\
         else if(Math.abs(t-cur)>=1)put(t);\
         if(user)f.stick=gap()<120;}};\
         body.addEventListener('scroll',function(){{\
         var own=f.wrote>=0&&Math.abs(body.scrollTop-f.wrote)<1;f.wrote=-1;\
         if(!own)f.stick=gap()<120;}},{{passive:true}});\
         body.addEventListener('click',function(e){{\
         if(e.target.closest&&e.target.closest('.session-turns'))f.userAt=performance.now();}},true);\
         f.ro=new ResizeObserver(function(){{requestAnimationFrame(function(){{f.settle(false);}});}});\
         f.ro.observe(turns);f.ro.observe(body);f.settle(true);\
         }})();"
    )
}

/// When a turn happened, in local time; the full date and seconds on hover.
#[component]
fn TurnTime(ts: i64, now: i64) -> Element {
    let Some((short, full)) = turn_stamp(ts, now) else {
        return rsx! {};
    };
    rsx! {
        span { class: "stamp", title: "{full}", "{short}" }
    }
}

/// The live strip's line while the agent sits between turns of a live run,
/// replied, with only its background work still going (see
/// `Session::awaiting_background`); `None` while it works itself.
pub(crate) fn waiting_line(session: &Session) -> Option<String> {
    if !session.awaiting_background {
        return None;
    }
    session
        .running_bg_summary()
        .map(|work| format!("{work} working — you can keep chatting"))
}

/// A notice's first line (its row) and the rest (shown when unfolded).
fn notice_parts(text: &str) -> (String, String) {
    let mut lines = text.trim().splitn(2, '\n');
    let head = lines
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches(':')
        .to_string();
    let head = format!("{head} — auto-resumed");
    (head, lines.next().unwrap_or("").trim().to_string())
}

/// `ms` as a short duration: "45 s", "12 min", "2 h 05".
fn short_duration(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    match secs {
        0..=59 => format!("{secs} s"),
        60..=3599 => format!("{} min", secs / 60),
        _ => format!("{} h {:02}", secs / 3600, secs % 3600 / 60),
    }
}

/// "3 agents · 2 done · 1 cut off": the agents' count, then each status's.
pub(crate) fn agents_summary(tasks: &[BgTask]) -> String {
    let agents: Vec<&BgTask> = tasks.iter().filter(|t| t.kind == BgTaskKind::Agent).collect();
    let n = agents.len();
    let mut out = format!("{n} agent{}", if n == 1 { "" } else { "s" });
    for status in [
        BgTaskStatus::Running,
        BgTaskStatus::Completed,
        BgTaskStatus::CutOff,
        BgTaskStatus::Relaunched,
        BgTaskStatus::Failed,
        BgTaskStatus::Stopped,
    ] {
        let k = agents.iter().filter(|t| t.status == status).count();
        if k > 0 {
            out.push_str(&format!(" · {k} {}", status.label()));
        }
    }
    out
}

/// The agent's background tasks: one row per subagent with its commands
/// under it, and the parent's own background commands. Open while the turn
/// runs; afterwards folded to a one-line tally.
#[component]
fn BackgroundTasks(tasks: Vec<BgTask>, running: bool) -> Element {
    let shown = |t: &&BgTask| t.parent.is_none();
    let top: Vec<BgTask> = tasks.iter().filter(shown).cloned().collect();
    if top.is_empty() {
        return rsx! {};
    }
    let now = usine_core::now_millis();
    let summary = agents_summary(&tasks);
    let cut = tasks
        .iter()
        .any(|t| t.kind == BgTaskKind::Agent && t.status == BgTaskStatus::CutOff);
    let rows = rsx! {
        div { class: "bg-tasks-rows",
            for t in top {
                {
                    let children: Vec<BgTask> = tasks
                        .iter()
                        .filter(|c| c.parent.as_deref() == Some(t.id.as_str()))
                        .cloned()
                        .collect();
                    rsx! {
                        BgTaskRow { key: "{t.id}", task: t.clone(), now, nested: false }
                        for c in children {
                            BgTaskRow { key: "{c.id}", task: c, now, nested: true }
                        }
                    }
                }
            }
        }
    };
    rsx! {
        if running {
            div { class: "bg-tasks", {rows} }
        } else {
            details { class: if cut { "bg-tasks folded cut" } else { "bg-tasks folded" },
                summary { "{summary}" }
                {rows}
            }
        }
    }
}

#[component]
fn BgTaskRow(task: BgTask, now: i64, nested: bool) -> Element {
    let status = match task.status {
        BgTaskStatus::Running => "running",
        BgTaskStatus::Completed => "done",
        BgTaskStatus::Failed | BgTaskStatus::Stopped => "stopped",
        BgTaskStatus::CutOff => "cut",
        BgTaskStatus::Relaunched => "relaunched",
    };
    let class = format!(
        "bg-task {status}{}",
        if nested { " nested" } else { "" }
    );
    let end = if task.status == BgTaskStatus::Running {
        now
    } else {
        task.updated_at
    };
    let elapsed = short_duration(end - task.started_at);
    let activity = task
        .summary
        .as_deref()
        .or(task.last_tool.as_deref())
        .map(|s| s.lines().next().unwrap_or("").trim().to_string())
        .unwrap_or_default();
    let icon = if task.kind == BgTaskKind::Agent { "⧉" } else { "›_" };
    let label = task.status.label();
    let tools = task.tool_uses;
    let title = task.reason.clone().map(|r| format!("Stopped: {r}")).unwrap_or_default();
    rsx! {
        div { class: "{class}", title: "{title}",
            span { class: "bg-task-dot" }
            span { class: "bg-task-icon", "{icon}" }
            span { class: "bg-task-desc", "{task.description}" }
            if let Some(kind) = &task.subagent_type {
                span { class: "badge", "{kind}" }
            }
            span { class: "bg-task-activity", "{activity}" }
            span { class: "bg-task-meta",
                "{label} · {elapsed}"
                if tools > 0 {
                    " · {tools} tools"
                }
            }
        }
    }
}

/// Messages sent while a turn ran, waiting to go out together as the next
/// turn; each can be taken back.
#[component]
fn QueuedTurns(session_id: Uuid, turns: Vec<SessionTurn>, running: bool) -> Element {
    let state = use_context::<AppState>();
    let now = usine_core::now_millis();
    rsx! {
        div { class: "queued-turns",
            div { class: "turn-label",
                if running { "Queued — sent when this turn ends" } else { "Queued — will be sent with your next message" }
            }
            for turn in turns {
                {
                    let ts = turn.ts;
                    rsx! {
                        div { key: "{ts}", class: "turn turn-user queued",
                            div { class: "queued-row",
                                div { class: "queued-body",
                                    if !turn.text.is_empty() {
                                        div { class: "turn-text", "{turn.text}" }
                                    }
                                    TurnAttachments { paths: turn.attachments.clone() }
                                    TurnTime { ts, now }
                                }
                                button {
                                    class: "chip-remove",
                                    title: "Remove from the queue",
                                    "aria-label": "Remove from the queue",
                                    onclick: move |_| state.send(ExecutorCommand::UnqueueSessionMessage { session_id, ts }),
                                    "×"
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The files sent with one turn: images, videos and audio preview in-app, other
/// files open in their default app, and any existing file can be revealed.
/// Read-only — a sent file can't be taken back.
#[component]
fn TurnAttachments(paths: Vec<PathBuf>) -> Element {
    if paths.is_empty() {
        return rsx! {};
    }
    rsx! {
        div { class: "chips turn-attachments",
            for path in paths {
                {
                    let label = usine_core::infra::paths::attachment_label(&path);
                    let exists = path.exists();
                    let preview = exists
                        .then(|| MediaItem::local(path.clone(), label.clone()))
                        .flatten();
                    let to_reveal = path.clone();
                    let to_open = path.clone();
                    rsx! {
                        span { key: "{path.display()}", class: if exists { "chip" } else { "chip missing" },
                            if let Some(item) = preview {
                                span {
                                    class: "chip-label clickable",
                                    title: "Preview",
                                    onclick: move |_| open_media_preview(item.clone()),
                                    "{label}"
                                }
                            } else if exists {
                                span {
                                    class: "chip-label clickable",
                                    title: "Open",
                                    onclick: move |_| open_file(&to_open),
                                    "{label}"
                                }
                            } else {
                                span { class: "chip-label", title: "{path.display()}", "{label}" }
                            }
                            if exists {
                                button {
                                    class: "chip-remove",
                                    title: "Reveal in Finder",
                                    onclick: move |_| reveal(&to_reveal),
                                    "↗"
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Map dropped files to their paths and stage them under `id`. A platform
/// that hands no native paths makes this a no-op; paste and the picker still
/// work.
pub(crate) fn drop_files(state: AppState, id: Uuid, e: &DragEvent) {
    let paths: Vec<PathBuf> = e
        .files()
        .iter()
        .map(|f| f.path())
        .filter(|p| p.is_file())
        .collect();
    if !paths.is_empty() {
        state.attach_images(id, paths);
    }
}

/// The message box: text (draft-backed), pasted/picked/dropped files staged
/// as chips, ⌘↩ to send. While a turn runs it stays open: a text-only message
/// to a Claude run goes to the agent live — "Send" at its next step, "Send
/// now" (⌘⇧↩) at once, moving what it waits on to the background — and
/// anything else is queued for when the turn ends. A running Claude turn also
/// gets "Wrap up", the soft stop read at the agent's next step, beside Stop.
#[component]
fn Composer(
    session_id: Uuid,
    running: bool,
    /// The session was saved without starting: the button starts it with the
    /// saved message (plus whatever is typed here), so it is always enabled.
    #[props(default)]
    not_started: bool,
    steerable: bool,
    has_queue: bool,
    /// Wrap up was already asked this turn (nothing sent since).
    #[props(default)]
    wrapping_up: bool,
    /// The agent replied and only its background agents still work.
    #[props(default)]
    awaiting: bool,
) -> Element {
    let state = use_context::<AppState>();
    let mut text = drafts::use_draft(session_id, "session-message", String::new);
    // Uncontrolled field (see `chat.rs`); a send clears it via a remount.
    let mut generation = use_signal(|| 0u32);
    let mut dragging = use_signal(|| false);
    let has_files = !state.card_attachments(session_id).is_empty();
    let blank = text.read().trim().is_empty();
    // An image paste still being read: sending now would outrun its attach
    // (and pick live steering over queueing, which files rule out).
    let can_send = !paste_pending(session_id)
        && (not_started || !blank || has_files || (!running && has_queue));
    let live = steerable && !has_files;
    let (label, tip, placeholder) = if not_started {
        (
            "Start session",
            "Send the message above to the agent",
            "Add to the message before starting (optional)…",
        )
    } else if live && awaiting {
        (
            "Send",
            "The agent answers at once; its background agents keep working",
            "Message the agent while its background agents work",
        )
    } else if live {
        (
            "Send",
            "The agent reads it at its next step",
            "Message the agent — it reads this at its next step",
        )
    } else if running {
        (
            "Queue",
            "Sent when the agent finishes this turn",
            "Add a follow-up — sent when the agent finishes this turn",
        )
    } else {
        (
            "Send",
            "",
            "Reply, or ask for something else… (paste or drop files to attach)",
        )
    };
    let hint = crate::ui::shortcuts::submit_hint();
    let now_hint = crate::ui::shortcuts::submit_now_hint();
    let mut submit = move |now: bool| {
        if !can_send {
            return;
        }
        let t = text.read().trim().to_string();
        state.send_session_message(session_id, t, now);
        drafts::clear(session_id, "session-message", text, String::new());
        generation += 1;
    };
    let field_class = if dragging() {
        "field attach-field drop-active"
    } else {
        "field attach-field"
    };

    rsx! {
        div {
            class: "session-composer",
            "data-submit-scope": "1",
            ondragover: move |e| {
                e.prevent_default();
                dragging.set(true);
            },
            ondragleave: move |_| dragging.set(false),
            ondrop: move |e| {
                e.prevent_default();
                dragging.set(false);
                drop_files(state, session_id, &e);
            },
            AttachmentChips { card_id: session_id }
            div { class: "{field_class}",
                for g in [generation()] {
                    textarea {
                        key: "{g}",
                        id: "session-input",
                        placeholder: "{placeholder}",
                        initial_value: "{text.peek()}",
                        oninput: move |e| text.set(e.value()),
                        onpaste: move |_| attach_from_clipboard(state, session_id),
                    }
                }
                AttachButton { card_id: session_id, icon: true, title: SESSION_ATTACH_TITLE.to_string() }
            }
            div { class: "row",
                if running && has_files && steerable {
                    span { class: "hint", "Files can't reach a running agent — this will be queued." }
                }
                div { class: "spacer" }
                // The soft stop: the agent finishes the step it's on, sums up
                // and ends its turn. Only a live (Claude) run can be told.
                if steerable {
                    button {
                        class: "btn",
                        title: if wrapping_up {
                            "The agent was asked to wrap up — Stop ends it now"
                        } else {
                            "Let the agent finish its current step, sum up and stop"
                        },
                        disabled: wrapping_up,
                        onclick: move |_| state.wrap_up_session(session_id),
                        if wrapping_up { "Wrapping up…" } else { "Wrap up" }
                    }
                }
                // Like the CLI's interrupt: stops the turn at once, no confirm.
                // The draft stays for the next message.
                if running {
                    button {
                        class: "btn stop-btn",
                        title: "Stop the agent now",
                        onclick: move |_| state.send(ExecutorCommand::CancelSession { session_id }),
                        crate::ui::icons::IconStop {}
                        "Stop"
                    }
                }
                if live {
                    button {
                        class: "btn",
                        "data-submit-now": "1",
                        title: "Pushes what the agent is waiting on (a long command, a subagent) to the background so it reads this right away. Nothing is killed. ({now_hint})",
                        disabled: !can_send,
                        onclick: move |_| submit(true),
                        "⚡ Send now"
                    }
                }
                button {
                    class: "btn primary",
                    "data-submit": "1",
                    title: if tip.is_empty() { format!("Send ({hint})") } else { format!("{tip} ({hint})") },
                    disabled: !can_send,
                    onclick: move |_| submit(false),
                    "{label}"
                }
            }
        }
    }
}

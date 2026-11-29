//! `usine/show`: how a second `usine` launch hands off to the one already
//! running instead of opening a window of its own.
//!
//! A second instance can't open the board — redb's single-writer lock leaves it
//! an empty in-memory fallback — so the useful thing for it to do is ask the
//! running one to come to the front, optionally with a card open, and exit. The
//! socket is already the running instance's one listening ear, so the request
//! travels over it.
//!
//! It is a JSON-RPC method of its own rather than an MCP tool, and is
//! deliberately absent from `tools/list`: the agent-facing surface stays the
//! narrow set described in the module docs. A client that calls it anyway gets
//! nothing more than a raised window.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

use serde_json::{json, Value};

use super::{jsonrpc, tools, Ctx, LIVENESS_TIMEOUT};
use crate::domain::session::{Session, SessionStatus};
use crate::ExecutorCommand;

/// Serve `usine/show`. `params.card` or `params.session` (not both), when
/// present, is resolved the same way the tools resolve a card (full id, exact
/// title, or an id prefix of at least four characters). A reference that
/// doesn't resolve is refused before anything happens, so the caller can
/// report it instead of raising a window that shows something else.
pub(super) fn handle(ctx: &Ctx, id: Value, params: &Value) -> Value {
    let refs = tools::opt_str(params, "card")
        .and_then(|card| tools::opt_str(params, "session").map(|session| (card, session)));
    let (card, session) = match refs {
        Ok((Some(_), Some(_))) => {
            return jsonrpc::err(
                id,
                jsonrpc::INVALID_PARAMS,
                "give a card or a session, not both",
            );
        }
        Ok(refs) => refs,
        Err(message) => return jsonrpc::err(id, jsonrpc::INVALID_PARAMS, message),
    };
    let card = match card
        .map(|needle| tools::resolve_card(&ctx.store, &needle))
        .transpose()
    {
        Ok(card) => card,
        Err(message) => return jsonrpc::err(id, jsonrpc::INVALID_PARAMS, message),
    };
    let session = match session
        .map(|needle| tools::resolve_session(&ctx.store, &needle))
        .transpose()
    {
        Ok(session) => session,
        Err(message) => return jsonrpc::err(id, jsonrpc::INVALID_PARAMS, message),
    };
    match (&card, &session) {
        (Some(c), _) => tracing::info!("mcp: show requested for card {} ({})", c.id, c.title),
        (_, Some(s)) => tracing::info!("mcp: show requested for session {} ({})", s.id, s.title),
        _ => tracing::info!("mcp: show requested"),
    }
    // Through the executor, like every write: its echo is the only channel the
    // UI drains, and the window can only be touched from the UI thread.
    if let Err(message) = ctx.send(ExecutorCommand::Show {
        card_id: card.as_ref().map(|c| c.id),
        session_id: session.as_ref().map(|s| s.id),
    }) {
        return jsonrpc::err(id, jsonrpc::INTERNAL_ERROR, message);
    }
    jsonrpc::ok(
        id,
        json!({
            "shown": true,
            "card": card.map(|c| json!({ "id": c.id, "title": c.title })),
            "session": session.map(|s| json!({ "id": s.id, "title": s.title })),
        }),
    )
}

/// Serve `usine/sessions`: the one-off sessions that count toward the
/// attention badge ([`Session::needs_attention`]: idle, not archived, not
/// blocked), most recently active first — what the desktop's bar lists next to
/// the cards. Read-only and, like `usine/show`, not a tool: agents have no
/// business reading the user's other conversations.
pub(super) fn sessions(ctx: &Ctx, id: Value) -> Value {
    let mut sessions = match ctx.store.list_sessions() {
        Ok(sessions) => sessions,
        Err(e) => return jsonrpc::err(id, jsonrpc::INTERNAL_ERROR, e.to_string()),
    };
    sessions.retain(Session::needs_attention);
    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_activity_at));
    let listed: Vec<Value> = sessions
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "title": s.title,
                "folder": s.folder,
                "status": status_label(&s.status),
                "needs_answer": s.needs_answer(),
                "unread": s.unread,
                "last_activity_at": s.last_activity_at,
            })
        })
        .collect();
    jsonrpc::ok(id, json!({ "sessions": listed }))
}

fn status_label(status: &SessionStatus) -> &'static str {
    match status {
        SessionStatus::NotStarted => "not started",
        SessionStatus::Running => "running",
        SessionStatus::NeedsAnswer(_) => "needs an answer",
        SessionStatus::Finished => "finished",
        SessionStatus::Failed { .. } => "failed",
    }
}

/// What a second launch asks the running instance to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Open<'a> {
    Card(&'a str),
    Session(&'a str),
}

/// What became of a hand-off attempt.
#[derive(Debug, PartialEq, Eq)]
pub enum HandOff {
    /// Nothing answered on the socket: no instance is running (or none that
    /// owns this data dir), so the caller should start the app itself.
    NoInstance,
    /// The running instance took the request and is coming to the front.
    Shown,
    /// The running instance answered but refused — an unknown or ambiguous
    /// card, typically. The message is the server's, ready to print.
    Refused(String),
}

/// Ask the instance serving `socket` to come to the front, with `open`'s card
/// or session open when given.
///
/// Blocking and runtime-free on purpose: it runs at the very top of `main`,
/// before there is any reason to build a runtime. Every way the request can
/// fail to get an answer — no socket, a refused connect, a stale socket that
/// accepts and then breaks (macOS), silence past the timeout, garbage — counts
/// as [`HandOff::NoInstance`]: starting normally is what happened before this
/// existed, so it is the safe thing to fall back to.
pub fn hand_off(socket: &std::path::Path, open: Option<Open<'_>>) -> HandOff {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return HandOff::NoInstance;
    };
    let _ = stream.set_read_timeout(Some(LIVENESS_TIMEOUT));
    let _ = stream.set_write_timeout(Some(LIVENESS_TIMEOUT));
    let params = match open {
        Some(Open::Card(card)) => json!({ "card": card }),
        Some(Open::Session(session)) => json!({ "session": session }),
        None => json!({}),
    };
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "usine/show", "params": params });
    if stream
        .write_all(format!("{request}\n").as_bytes())
        .and_then(|()| stream.flush())
        .is_err()
    {
        return HandOff::NoInstance;
    }
    let mut line = String::new();
    if BufReader::new(&stream).read_line(&mut line).is_err() {
        return HandOff::NoInstance;
    }
    let Ok(response) = serde_json::from_str::<Value>(&line) else {
        return HandOff::NoInstance;
    };
    if response.get("result").is_some() {
        return HandOff::Shown;
    }
    match response.pointer("/error/message").and_then(Value::as_str) {
        Some(message) => HandOff::Refused(message.to_string()),
        None => HandOff::NoInstance,
    }
}

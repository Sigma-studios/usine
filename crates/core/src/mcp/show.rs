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
use crate::ExecutorCommand;

/// Serve `usine/show`. `params.card`, when present, is resolved the same way
/// the tools resolve a card (full id, exact title, or an id prefix of at least
/// four characters). A reference that doesn't resolve is refused before
/// anything happens, so the caller can report it instead of raising a window
/// that shows something else.
pub(super) fn handle(ctx: &Ctx, id: Value, params: &Value) -> Value {
    let card = match tools::opt_str(params, "card") {
        Ok(None) => None,
        Ok(Some(needle)) => match tools::resolve_card(&ctx.store, &needle) {
            Ok(card) => Some(card),
            Err(message) => return jsonrpc::err(id, jsonrpc::INVALID_PARAMS, message),
        },
        Err(message) => return jsonrpc::err(id, jsonrpc::INVALID_PARAMS, message),
    };
    match &card {
        Some(c) => tracing::info!("mcp: show requested for card {} ({})", c.id, c.title),
        None => tracing::info!("mcp: show requested"),
    }
    // Through the executor, like every write: its echo is the only channel the
    // UI drains, and the window can only be touched from the UI thread.
    if let Err(message) = ctx.send(ExecutorCommand::Show {
        card_id: card.as_ref().map(|c| c.id),
    }) {
        return jsonrpc::err(id, jsonrpc::INTERNAL_ERROR, message);
    }
    jsonrpc::ok(
        id,
        json!({
            "shown": true,
            "card": card.map(|c| json!({ "id": c.id, "title": c.title })),
        }),
    )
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

/// Ask the instance serving `socket` to come to the front, with `card` open
/// when given.
///
/// Blocking and runtime-free on purpose: it runs at the very top of `main`,
/// before there is any reason to build a runtime. Every way the request can
/// fail to get an answer — no socket, a refused connect, a stale socket that
/// accepts and then breaks (macOS), silence past the timeout, garbage — counts
/// as [`HandOff::NoInstance`]: starting normally is what happened before this
/// existed, so it is the safe thing to fall back to.
pub fn hand_off(socket: &std::path::Path, card: Option<&str>) -> HandOff {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return HandOff::NoInstance;
    };
    let _ = stream.set_read_timeout(Some(LIVENESS_TIMEOUT));
    let _ = stream.set_write_timeout(Some(LIVENESS_TIMEOUT));
    let mut params = json!({});
    if let Some(card) = card {
        params["card"] = json!(card);
    }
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

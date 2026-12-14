//! OS notifications ("your session finished"), so a long-running session
//! doesn't have to be watched.
//!
//! macOS posts through `osascript`'s `display notification`, which needs no
//! bundle or entitlement. Clicking such a notification focuses nothing —
//! deep-linking back into a session needs `UNUserNotificationCenter` from a
//! bundled app, which is a follow-up. Other platforms are a no-op for now.

use usine_core::{truncate_chars, Session, SessionStatus, SessionTurnKind};

/// Longest notification body, in chars.
const BODY_MAX: usize = 140;

/// Post a notification titled "Usine" with `subtitle` and `body`. Fire and
/// forget: it runs on its own thread, and a failure is logged, never toasted.
pub fn notify(subtitle: String, body: String) {
    #[cfg(target_os = "macos")]
    std::thread::spawn(move || {
        let script = format!(
            "display notification \"{}\" with title \"Usine\" subtitle \"{}\" sound name \"Glass\"",
            applescript_escape(&body),
            applescript_escape(&subtitle)
        );
        match std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .output()
        {
            Ok(out) if !out.status.success() => tracing::warn!(
                "notification failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(e) => tracing::warn!("notification failed: {e}"),
            Ok(_) => {}
        }
    });
    #[cfg(not(target_os = "macos"))]
    let _ = (subtitle, body);
}

/// Escape a string for an AppleScript string literal: backslashes first, then
/// quotes. Newlines become spaces — a notification shows one or two lines.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\n', '\r'], " ")
}

/// What [`session_notification`] needs of a session's previous state.
#[derive(Debug, Clone, PartialEq)]
pub struct PrevSession {
    pub status: SessionStatus,
    /// The latest reply, as [`last_reply`] gives it.
    pub last_reply: Option<(usize, i64)>,
    /// Whether it sat waiting on its background agents, its latest reply
    /// announced as "Replied".
    pub awaiting: bool,
}

impl PrevSession {
    pub fn of(s: &Session) -> Self {
        PrevSession {
            status: s.status.clone(),
            last_reply: last_reply(s),
            awaiting: s.awaiting_background,
        }
    }
}

/// The latest `Agent` turn's index and stamp: which reply it is.
pub fn last_reply(s: &Session) -> Option<(usize, i64)> {
    s.turns
        .iter()
        .rposition(|t| t.kind == SessionTurnKind::Agent)
        .map(|i| (i, s.turns[i].ts))
}

/// The notification a session's update calls for: `Some((subtitle, body))`
/// when a turn just ended (the status moved off `Running`) or a live run
/// posted a reply while its background agents keep working, `None`
/// otherwise.
pub fn session_notification(
    previous: Option<&PrevSession>,
    session: &Session,
) -> Option<(String, String)> {
    let prev = previous.filter(|p| matches!(p.status, SessionStatus::Running))?;
    let title = &session.title;
    let reply = last_reply(session);
    let (subtitle, body) = match &session.status {
        // A reply while the run goes on: the agent waits for you, though its
        // background agents still work.
        SessionStatus::Running if session.awaiting_background && reply != prev.last_reply => {
            let Some(work) = session.running_bg_summary() else {
                return None;
            };
            let subtitle = format!("Replied · {title} · {work} still working");
            let text = session
                .last_turn_of(SessionTurnKind::Agent)
                .map(|t| t.text.clone())
                .unwrap_or_default();
            (subtitle, text)
        }
        // Never reached from Running; a saved session pings nobody.
        SessionStatus::NotStarted | SessionStatus::Running => return None,
        // The run's last reply was already announced as "Replied" while it
        // waited on its background agents: its end adds nothing new. (A
        // plain turn's reply, posted just before its run ends, wasn't.)
        SessionStatus::Finished if prev.awaiting && reply.is_some() && reply == prev.last_reply => {
            return None
        }
        SessionStatus::NeedsAnswer(iv) => {
            (format!("Needs an answer · {title}"), iv.question.clone())
        }
        SessionStatus::Finished => {
            // A user's Stop also lands on Finished; that one needs no ping.
            // (Error: sessions stopped before the Interrupted kind existed.)
            if session.turns.last().is_some_and(|t| {
                matches!(t.kind, SessionTurnKind::Interrupted | SessionTurnKind::Error)
            })
            {
                return None;
            }
            let last = session
                .last_turn_of(SessionTurnKind::Agent)
                .map(|t| t.text.clone())
                .unwrap_or_default();
            (format!("Finished · {title}"), last)
        }
        SessionStatus::Failed { message } => (format!("Failed · {title}"), message.clone()),
    };
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    Some((subtitle, truncate_chars(&body, BODY_MAX)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use usine_core::{Effort, Intervention, ModelSpec, Provider, SessionAccess, SessionTurn};
    use uuid::Uuid;

    fn session() -> Session {
        Session::new(
            Uuid::new_v4(),
            PathBuf::from("/tmp"),
            Provider::Claude,
            ModelSpec::new("opus", Effort::High),
            SessionAccess::FullAccess,
            "Fix it",
            vec![],
        )
    }

    /// `s` as it was while running, before its latest turns: no reply yet.
    fn running() -> PrevSession {
        PrevSession {
            status: SessionStatus::Running,
            last_reply: None,
            awaiting: false,
        }
    }

    fn with_agent(s: &mut Session) {
        s.apply_task(&usine_core::TaskEvent::Started {
            id: "a".into(),
            parent: None,
            kind: usine_core::BgTaskKind::Agent,
            description: "Dig".into(),
            subagent_type: None,
            backgrounded: true,
        });
    }

    // A live run's reply pings at once; the run's end then has nothing new
    // to say, unless it added a reply of its own.
    #[test]
    fn a_reply_while_background_agents_work_notifies_once() {
        let mut s = session();
        with_agent(&mut s);
        let before = PrevSession::of(&s);
        s.push_turn(SessionTurn::new(
            SessionTurnKind::Agent,
            "Started an agent;  back soon",
        ));
        s.awaiting_background = true;
        assert_eq!(
            session_notification(Some(&before), &s),
            Some((
                "Replied · Fix it · 1 background agent still working".into(),
                "Started an agent; back soon".into()
            ))
        );
        // The same reply seen again (a task update): no second ping.
        let replied = PrevSession::of(&s);
        assert_eq!(session_notification(Some(&replied), &s), None);

        // It ends on that same reply: already announced.
        s.status = SessionStatus::Finished;
        assert_eq!(session_notification(Some(&replied), &s), None);

        // A reply the run's end added (a cut-off warning) is news.
        s.push_turn(SessionTurn::new(SessionTurnKind::Agent, "⚠ cut off"));
        assert_eq!(
            session_notification(Some(&replied), &s),
            Some(("Finished · Fix it".into(), "⚠ cut off".into()))
        );
    }

    // A plain turn's reply is posted just before its run ends: no "Replied"
    // then, and the end still pings "Finished" with it.
    #[test]
    fn a_plain_turn_reply_pings_finished_not_replied() {
        let mut s = session();
        let before = running();
        s.push_turn(SessionTurn::new(SessionTurnKind::Agent, "All done"));
        assert_eq!(session_notification(Some(&before), &s), None);
        let replied = PrevSession::of(&s);
        assert!(!replied.awaiting);
        s.status = SessionStatus::Finished;
        assert_eq!(
            session_notification(Some(&replied), &s),
            Some(("Finished · Fix it".into(), "All done".into()))
        );

        // Flagged as waiting with nothing running (a stale flag): no ping.
        let mut s = session();
        s.push_turn(SessionTurn::new(SessionTurnKind::Agent, "Hm"));
        s.awaiting_background = true;
        assert_eq!(session_notification(Some(&running()), &s), None);
    }

    #[test]
    fn escapes_backslashes_before_quotes() {
        assert_eq!(applescript_escape(r#"a\"b"#), r#"a\\\"b"#);
        assert_eq!(applescript_escape("a\nb"), "a b");
    }

    #[test]
    fn only_a_turn_ending_notifies() {
        let mut s = session();
        s.status = SessionStatus::Finished;
        s.push_turn(SessionTurn::new(SessionTurnKind::Agent, "All   done\nhere"));
        assert_eq!(
            session_notification(Some(&running()), &s),
            Some(("Finished · Fix it".into(), "All done here".into()))
        );
        // Already finished, or a fresh insert: no ping.
        assert_eq!(
            session_notification(
                Some(&PrevSession {
                    status: SessionStatus::Finished,
                    last_reply: None,
                    awaiting: false,
                }),
                &s
            ),
            None
        );
        assert_eq!(session_notification(None, &s), None);
    }

    // A turn ending straight into the queued messages' turn stays Running:
    // one ping, at the very end.
    #[test]
    fn a_turn_continuing_into_queued_messages_does_not_notify() {
        let mut s = session();
        s.push_turn(SessionTurn::new(SessionTurnKind::Agent, "first part"));
        s.push_turn(SessionTurn::new(SessionTurnKind::User, "queued"));
        assert_eq!(
            session_notification(Some(&running()), &s),
            None
        );
    }

    #[test]
    fn questions_and_failures_notify_but_a_stop_does_not() {
        let mut s = session();
        s.status = SessionStatus::NeedsAnswer(Intervention {
            request_id: "r".into(),
            question: "q".repeat(300),
            options: vec![],
        });
        let (sub, body) = session_notification(Some(&running()), &s).unwrap();
        assert_eq!(sub, "Needs an answer · Fix it");
        assert_eq!(body.chars().count(), BODY_MAX);

        s.status = SessionStatus::Failed {
            message: "boom".into(),
        };
        assert_eq!(
            session_notification(Some(&running()), &s)
                .unwrap()
                .1,
            "boom"
        );

        s.status = SessionStatus::Finished;
        s.push_turn(SessionTurn::new(SessionTurnKind::Interrupted, "Interrupted by user"));
        assert_eq!(
            session_notification(Some(&running()), &s),
            None
        );
    }
}

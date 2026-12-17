//! The activity transcript feed for a card or a review task (the transcript map
//! is keyed by either entity's id), with bottom-stick autoscroll.

use dioxus::prelude::*;
use usine_core::ExecutorCommand;
use uuid::Uuid;

use crate::state::AppState;
use crate::ui::time::stamp_title;

#[component]
pub(crate) fn TranscriptView(id: Uuid) -> Element {
    let state = use_context::<AppState>();

    // Lines are persisted but only streamed to the UI while a run is live, so a
    // card from an earlier session starts with nothing here — and a card whose
    // run streamed before it was ever opened has only that run's tail. Ask for
    // the stored ones once, keyed on `transcripts_loaded` rather than on the map
    // having an entry: a streamed line creates the entry without the earlier
    // history, and only a completed load (even an empty one) marks the id, so a
    // load that errored out is retried on the next mount. `peek` rather than
    // `read`: this must not subscribe the feed to the whole set.
    use_hook(move || {
        if !state.transcripts_loaded.peek().contains(&id) {
            state.send(ExecutorCommand::LoadTranscript { card_id: id });
        }
    });

    // Keep the feed pinned to the bottom as new lines arrive, unless the user has
    // scrolled up. A small bit of JS tracks "at bottom" on scroll and tails the
    // feed when it is. This effect re-runs whenever the transcript changes.
    use_effect(move || {
        let _ = state.transcripts.read().get(&id).map(|v| v.len());
        let js = format!(
            "(function(){{var el=document.getElementById('transcript-{id}');if(!el)return;\
             if(!el.dataset.stickInit){{el.dataset.stickInit='1';el.dataset.stick='1';\
             el.addEventListener('scroll',function(){{el.dataset.stick=((el.scrollHeight-el.scrollTop-el.clientHeight)<30)?'1':'0';}});}}\
             if(el.dataset.stick==='1'){{el.scrollTop=el.scrollHeight;}}}})();"
        );
        dioxus::document::eval(&js);
    });

    // Only the tail is rendered. A long run's transcript reaches tens of
    // thousands of lines, and cloning *and* re-diffing all of them on every
    // arriving line is O(n) work per line on the main thread — which is what
    // pushes the input round trip past the typing interval (see `src/stress.rs`).
    // Cloning the window rather than the whole vec bounds that cost, and the
    // absolute line number as key means an append slides the window by one node
    // instead of rebuilding it.
    let cap = crate::stress::transcript_cap();
    let (hidden, lines) = {
        let map = state.transcripts.read();
        let all = map.get(&id).map(Vec::as_slice).unwrap_or_default();
        let hidden = if cap == 0 {
            0
        } else {
            all.len().saturating_sub(cap)
        };
        (hidden, all[hidden..].to_vec())
    };
    if lines.is_empty() {
        return rsx! {};
    }
    // Not the ticking clock: a day prefix only needs to be right when the
    // feed renders, and subscribing every line to the tick would re-render
    // the whole window twice a minute.
    let now = usine_core::now_millis();
    rsx! {
        div { class: "section",
            h3 { "Activity" }
            div { class: "transcript", id: "transcript-{id}",
                if cap > 0 {
                    if hidden > 0 {
                        div { class: "line", span { class: "ts", "… {hidden} earlier lines" } }
                    }
                    for (i, (ts, line)) in lines.iter().enumerate() {
                        div { key: "{hidden + i}", class: line_class(line),
                            span { class: "ts log-time", title: stamp_title(*ts), "{fmt_time(*ts, now)} " }
                            span { "{line}" }
                        }
                    }
                } else {
                    // Unkeyed, uncapped: the pre-fix rendering, kept so the
                    // harness can measure against the real baseline.
                    for (ts, line) in lines.iter() {
                        div { class: "line",
                            span { class: "ts log-time", title: stamp_title(*ts), "{fmt_time(*ts, now)} " }
                            span { "{line}" }
                        }
                    }
                }
            }
        }
    }
}

/// Claude's thinking reads dimmed among the rest.
fn line_class(line: &str) -> &'static str {
    if line.starts_with(usine_core::THINKING_PROGRESS_PREFIX) {
        "line thinking"
    } else {
        "line"
    }
}

/// A line's local clock time: `HH:MM:SS` today, with a day prefix
/// ("Yesterday 14:32:07", "Mon 14:32:07", …) for older lines.
fn fmt_time(ms: i64, now: i64) -> String {
    crate::ui::time::log_stamp(ms, now).unwrap_or_default()
}

//! The "database writes are failing" banner across the top of the window.
//!
//! The store heals itself (it reopens redb after a storage I/O failure such
//! as a full disk), so there is nothing to click: the banner only says why
//! things are failing while they are, and disappears on its own after the
//! next successful database call. It reacts to failures that already
//! happened — it does not watch disk space.

use std::time::Duration;

use dioxus::prelude::*;

use crate::state::AppState;

const POLL: Duration = Duration::from_secs(2);

#[component]
pub fn DbHealthBanner() -> Element {
    let state = use_context::<AppState>();
    let mut failing = use_signal(|| None::<String>);
    use_future(move || async move {
        loop {
            let (healthy, cause) = state.db_health();
            let next = (!healthy).then(|| cause.unwrap_or_else(|| "unknown error".into()));
            // Write only on change so a steady state never re-renders.
            if *failing.peek() != next {
                failing.set(next);
            }
            tokio::time::sleep(POLL).await;
        }
    });

    let Some(cause) = failing() else {
        return rsx! {};
    };
    rsx! {
        div { class: "db-health-banner", role: "alert",
            strong { "Database writes are failing: " }
            span { class: "db-health-cause", "{cause}" }
            span { ". Usine will recover automatically once the problem is fixed." }
        }
    }
}

//! Shared time display: relative labels ("3 h ago") with the exact local time
//! on hover, and the app-wide clock that keeps them current.
//!
//! Only the small [`Stamp`] spans read [`NOW`], so a tick re-renders those
//! spans and nothing around them.

use dioxus::prelude::*;

/// The app's clock, in epoch millis, advanced every [`TICK`] by
/// [`use_clock`]. Read it (rather than `now_millis()`) in anything that should
/// stay current while the panel sits open.
pub(crate) static NOW: GlobalSignal<i64> = Signal::global(usine_core::now_millis);

/// How often [`NOW`] advances. Labels are minute-grained at best.
const TICK: std::time::Duration = std::time::Duration::from_secs(30);

/// Advance [`NOW`] every [`TICK`]. Mount once, at the app root.
pub(crate) fn use_clock() {
    use_future(|| async {
        loop {
            tokio::time::sleep(TICK).await;
            *NOW.write() = usine_core::now_millis();
        }
    });
}

/// A short relative time ("just now", "5 min ago", "3 h ago", "2 d ago").
pub(crate) fn ago(ts: i64, now: i64) -> String {
    let secs = (now - ts).max(0) / 1000;
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

/// The local date for `ts`, `None` when it isn't a valid time.
fn local(ts: i64) -> Option<chrono::DateTime<chrono::Local>> {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ts).single()
}

/// `fmt` with a day prefix, shorter the more recent `at` is: "{fmt}",
/// "Yesterday {fmt}", "Mon {fmt}", "Dec 3, {fmt}", "Dec 3 2025, {fmt}". A
/// future time (clock skew) reads as today.
fn day_prefixed(at: chrono::NaiveDateTime, now: chrono::NaiveDateTime, fmt: &str) -> String {
    use chrono::Datelike;
    let days = (now.date() - at.date()).num_days();
    let full = if days <= 0 {
        fmt.to_string()
    } else if days == 1 {
        format!("Yesterday {fmt}")
    } else if days < 7 {
        format!("%a {fmt}")
    } else if at.date().year() == now.date().year() {
        format!("%b %-d, {fmt}")
    } else {
        format!("%b %-d %Y, {fmt}")
    };
    at.format(&full).to_string()
}

/// A turn's stamp, shorter the more recent it is: "14:32", "Yesterday 14:32",
/// "Mon 14:32", "Dec 3, 14:32", "Dec 3 2025, 14:32".
pub(crate) fn stamp_label(at: chrono::NaiveDateTime, now: chrono::NaiveDateTime) -> String {
    day_prefixed(at, now, "%H:%M")
}

/// The exact local time, to the second: "Wed Dec 16 2026, 14:32:07". `None`
/// when `ts` isn't a valid time.
pub(crate) fn full_stamp(ts: i64) -> Option<String> {
    Some(local(ts)?.format("%a %b %-d %Y, %H:%M:%S").to_string())
}

/// A turn's local-time stamp (see `stamp_label`) and its full form for the
/// tooltip; `None` when `ts` isn't a valid time.
pub(crate) fn turn_stamp(ts: i64, now: i64) -> Option<(String, String)> {
    let at = local(ts)?;
    let now = local(now)?;
    Some((
        stamp_label(at.naive_local(), now.naive_local()),
        full_stamp(ts)?,
    ))
}

/// An activity-log line's clock time: "14:32:07" today, with a day prefix
/// ("Yesterday 14:32:07", "Mon 14:32:07", …) for older lines.
pub(crate) fn log_stamp(ts: i64, now: i64) -> Option<String> {
    let at = local(ts)?;
    let now = local(now)?;
    Some(day_prefixed(
        at.naive_local(),
        now.naive_local(),
        "%H:%M:%S",
    ))
}

/// The tooltip for a single moment: its exact time, or empty for none.
pub(crate) fn stamp_title(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    full_stamp(ts).unwrap_or_default()
}

/// The tooltip lines of a [`Stamp`]: the main moment (labelled with `prefix`
/// when there is one), then each `extra` moment that is set.
fn stamp_lines(ts: i64, prefix: Option<&str>, extra: &[(String, i64)]) -> String {
    let mut lines = Vec::new();
    if let Some(full) = full_stamp(ts) {
        lines.push(match prefix {
            Some(p) if !p.is_empty() => format!("{p} {full}"),
            _ => full,
        });
    }
    for (label, at) in extra.iter().filter(|(_, at)| *at > 0) {
        if let Some(full) = full_stamp(*at) {
            lines.push(format!("{label} {full}"));
        }
    }
    lines.join("\n")
}

/// The visible label of a [`Stamp`]: "3 h ago", or "Drafted 3 h ago" with a
/// prefix, followed by each `inline` moment ("· run started 4 h ago").
fn stamp_text(ts: i64, now: i64, prefix: Option<&str>, inline: &[(String, i64)]) -> String {
    let mut text = match prefix {
        Some(p) if !p.is_empty() => format!("{p} {}", ago(ts, now)),
        _ => ago(ts, now),
    };
    for (label, at) in inline.iter().filter(|(_, at)| *at > 0) {
        text.push_str(&format!(" · {label} {}", ago(*at, now)));
    }
    text
}

/// When something happened, as a relative label that stays current ("Drafted
/// 3 h ago"), with the exact time on hover. Renders nothing for `ts <= 0` —
/// records written before the moment was kept simply show no time.
///
/// `inline` moments are appended to the label *and* listed in the tooltip
/// ("· run started 4 h ago"); `extra` ones only appear in the tooltip.
#[component]
pub(crate) fn Stamp(
    ts: i64,
    #[props(into)] prefix: Option<String>,
    #[props(default)] inline: Vec<(String, i64)>,
    #[props(default)] extra: Vec<(String, i64)>,
) -> Element {
    if ts <= 0 {
        return rsx! {};
    }
    let now = NOW();
    let text = stamp_text(ts, now, prefix.as_deref(), &inline);
    let all: Vec<(String, i64)> = inline.iter().chain(extra.iter()).cloned().collect();
    let title = stamp_lines(ts, prefix.as_deref(), &all);
    rsx! {
        span { class: "stamp", title: "{title}", "{text}" }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, min, 7)
            .unwrap()
    }

    #[test]
    fn relative_times() {
        assert_eq!(ago(0, 30_000), "just now");
        assert_eq!(ago(0, 5 * 60_000), "5 min ago");
        assert_eq!(ago(0, 3 * 3_600_000), "3 h ago");
        assert_eq!(ago(0, 49 * 3_600_000), "2 d ago");
    }

    #[test]
    fn stamps_shorten_with_recency() {
        use chrono::NaiveDate;
        let at = |y, m, d, h, mi| {
            NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(h, mi, 0)
                .unwrap()
        };
        // Tuesday, Dec 15 2026.
        let now = at(2026, 12, 15, 10, 0);
        assert_eq!(stamp_label(at(2026, 12, 15, 0, 5), now), "00:05");
        assert_eq!(
            stamp_label(at(2026, 12, 14, 23, 59), now),
            "Yesterday 23:59"
        );
        assert_eq!(stamp_label(at(2026, 12, 9, 8, 3), now), "Wed 08:03");
        assert_eq!(stamp_label(at(2026, 12, 8, 14, 32), now), "Dec 8, 14:32");
        assert_eq!(
            stamp_label(at(2025, 12, 31, 14, 32), now),
            "Dec 31 2025, 14:32"
        );
        // Clock skew: a turn from the future reads as today.
        assert_eq!(stamp_label(at(2026, 12, 16, 9, 0), now), "09:00");
        // Across New Year: yesterday still says so.
        let jan = at(2027, 1, 1, 9, 0);
        assert_eq!(stamp_label(at(2026, 12, 31, 22, 0), jan), "Yesterday 22:00");
        assert_eq!(
            stamp_label(at(2026, 12, 20, 22, 0), jan),
            "Dec 20 2026, 22:00"
        );
    }

    #[test]
    fn log_lines_get_a_day_prefix_only_when_older_than_today() {
        use chrono::TimeZone;
        let ms = |t: chrono::NaiveDateTime| {
            chrono::Local
                .from_local_datetime(&t)
                .single()
                .unwrap()
                .timestamp_millis()
        };
        let now = ms(at(2026, 12, 17, 15, 0));
        assert_eq!(
            log_stamp(ms(at(2026, 12, 17, 9, 5)), now).unwrap(),
            "09:05:07"
        );
        assert_eq!(
            log_stamp(ms(at(2026, 12, 16, 9, 5)), now).unwrap(),
            "Yesterday 09:05:07"
        );
        assert_eq!(
            log_stamp(ms(at(2026, 12, 14, 9, 5)), now).unwrap(),
            "Mon 09:05:07"
        );
    }

    #[test]
    fn full_stamp_is_the_exact_local_time() {
        use chrono::TimeZone;
        let ts = chrono::Local
            .from_local_datetime(&at(2026, 12, 16, 14, 32))
            .single()
            .unwrap()
            .timestamp_millis();
        assert_eq!(full_stamp(ts).unwrap(), "Wed Dec 16 2026, 14:32:07");
        assert_eq!(stamp_title(0), "");
    }

    #[test]
    fn stamp_text_and_tooltip_list_every_moment() {
        let h = 3_600_000;
        let inline = vec![("run started".to_string(), 7 * h)];
        assert_eq!(
            stamp_text(8 * h, 10 * h, Some("Drafted"), &inline),
            "Drafted 2 h ago · run started 3 h ago"
        );
        assert_eq!(stamp_text(8 * h, 10 * h, None, &[]), "2 h ago");
        // Unset extra moments are left out of both.
        let unset = vec![("revised".to_string(), 0)];
        assert_eq!(stamp_text(8 * h, 10 * h, None, &unset), "2 h ago");
        let title = stamp_lines(8 * h, Some("Drafted"), &inline);
        assert_eq!(title.lines().count(), 2);
        assert!(title.starts_with("Drafted "));
        assert!(title.lines().nth(1).unwrap().starts_with("run started "));
        assert_eq!(stamp_lines(8 * h, None, &unset).lines().count(), 1);
    }
}

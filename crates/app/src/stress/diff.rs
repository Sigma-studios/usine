//! `USINE_STRESS_DIFF=1` — the diff-dialog probe.
//!
//! Big diffs (10k+ rows) made the dialog feel sluggish, and the cost lives in
//! three different places — the Rust render and VirtualDom diff, the IPC to the
//! webview, and WebKit's own layout — none of which a unit test sees. This
//! drives the *real* dialog on a synthetic diff of known shape and prints one
//! line per measurement, so a change to the dialog can be judged by numbers:
//!
//! - `open` — from opening the dialog with the diff ready to the second frame
//!   after the first hunk is in the DOM, plus the dialog's DOM node count.
//! - `filter` — one keystroke in the file filter, until the file list changed.
//! - `collapse` — one click on the first file's header, until its hunks left
//!   (or came back to) the DOM.
//! - `scroll` — the diff scrolled top to bottom in 60 jumps, one per frame:
//!   main-thread stalls and long webview frames while doing it.
//! - `churn` — 5 s of a `CardUpdated` every 100 ms for the diffed card (what a
//!   running agent does): main-thread stalls and long webview frames.
//!
//! Main-thread stalls are measured on the Rust side by a 10 ms heartbeat on the
//! same thread as the VirtualDom: any overshoot is time the UI thread spent
//! rendering instead of waking it. Long frames are measured in the webview with
//! `requestAnimationFrame`.
//!
//! Knobs: `USINE_STRESS_DIFF_ROWS` (default 10000), `USINE_STRESS_DIFF_FILES`
//! (default 40), `USINE_STRESS_DIFF_TRIALS` (default 5);
//! `USINE_STRESS_DIFF_REPO`/`_BASE`/`_BRANCH` to probe a real range instead;
//! `USINE_STRESS_DIFF_CSS` to inject a stylesheet first (attribute webview
//! cost to a rule by switching it off). The run exits when done. Use a
//! throwaway `USINE_DATA_DIR`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dioxus::prelude::*;
use usine_core::{
    Card, CardConfig, CardState, DiffData, DiffFile, DiffHunk, DiffLine, DiffLineKind, DiffState,
    ExecutorEvent, ExecutorEventKind, FileStatus, Token,
};
use uuid::Uuid;

use super::{eval_str, flag, now_ms, num, pause, JS_SLEEP, SWALLOW_SENDS};
use crate::state::AppState;

/// `USINE_STRESS_DIFF_REPO` / `_BASE` / `_BRANCH`: probe a real diff instead
/// of the synthetic one (same arguments as `compute_branch_diff`).
fn real_diff_args() -> Option<(std::path::PathBuf, String, String)> {
    let repo = std::env::var("USINE_STRESS_DIFF_REPO").ok()?;
    let base = std::env::var("USINE_STRESS_DIFF_BASE").ok()?;
    let branch = std::env::var("USINE_STRESS_DIFF_BRANCH").ok()?;
    Some((repo.into(), base, branch))
}

pub fn enabled() -> bool {
    flag("USINE_STRESS_DIFF")
}

/// Rows per synthetic hunk — roughly what a large real change produces.
const HUNK_ROWS: usize = 60;

/// Build a diff of `rows` lines spread over `files` files, each line split into
/// 12 colored runs, no two adjacent ones sharing a color. That is deliberately
/// heavier than real output: a real 9k-row diff measured 7.6 runs per row as
/// syntect emits them, 3.2 once same-colored neighbours are merged — so the
/// probe measures the dialog's structure, not the merge.
pub fn synthetic_diff(rows: usize, files: usize) -> DiffData {
    let per_file = rows.div_ceil(files.max(1));
    let mut out = Vec::with_capacity(files);
    let mut left = rows;
    for fi in 0..files {
        let n = per_file.min(left);
        left -= n;
        let mut hunks = Vec::new();
        let (mut old_no, mut new_no) = (1u32, 1u32);
        let (mut added, mut removed) = (0u32, 0u32);
        let mut done = 0;
        while done < n {
            let len = HUNK_ROWS.min(n - done);
            let (old_start, new_start) = (old_no, new_no);
            let mut lines = Vec::with_capacity(len);
            for li in 0..len {
                // 60% context, 25% added, 15% removed.
                let kind = match li % 20 {
                    0..=11 => DiffLineKind::Context,
                    12..=16 => DiffLineKind::Added,
                    _ => DiffLineKind::Removed,
                };
                let (o, n) = match kind {
                    DiffLineKind::Context => {
                        old_no += 1;
                        new_no += 1;
                        (Some(old_no - 1), Some(new_no - 1))
                    }
                    DiffLineKind::Added => {
                        added += 1;
                        new_no += 1;
                        (None, Some(new_no - 1))
                    }
                    DiffLineKind::Removed => {
                        removed += 1;
                        old_no += 1;
                        (Some(old_no - 1), None)
                    }
                };
                lines.push(DiffLine {
                    kind,
                    old_no: o,
                    new_no: n,
                    tokens: line_tokens(done + li),
                });
            }
            hunks.push(DiffHunk {
                header: format!(
                    "@@ -{old_start},{} +{new_start},{} @@ fn synthetic_{fi}()",
                    old_no - old_start,
                    new_no - new_start
                ),
                old_start,
                new_start,
                lines,
            });
            // A gap between hunks, as in a real diff.
            old_no += 20;
            new_no += 20;
            done += len;
        }
        out.push(DiffFile {
            old_path: Some(format!("src/module_{fi}/file_{fi}.rs")),
            new_path: Some(format!("src/module_{fi}/file_{fi}.rs")),
            status: FileStatus::Modified,
            binary: false,
            highlighted: true,
            added,
            removed,
            hunks,
            preview: None,
            blob: None,
        });
    }
    DiffData { files: out }
}

/// One synthetic line's runs, colored with base16-ocean foregrounds.
fn line_tokens(n: usize) -> Vec<Token> {
    const FG: &str = "#c0c5ce";
    const KW: &str = "#b48ead";
    const FUNC: &str = "#8fa1b3";
    const NUM: &str = "#d08770";
    const STR: &str = "#a3be8c";
    const VAR: &str = "#bf616a";
    const COMMENT: &str = "#65737e";
    let runs: [(String, &str); 12] = [
        ("    ".into(), FG),
        ("let".into(), KW),
        (" ".into(), FG),
        (format!("value_{n}"), VAR),
        (" ".into(), FG),
        ("=".into(), KW),
        (" ".into(), FG),
        ("compute".into(), FUNC),
        ("(\"alpha\", ".into(), STR),
        (format!("{n}"), NUM),
        (");".into(), FG),
        (format!(" // note {n}"), COMMENT),
    ];
    // Colors as the core emits them: palette indices. A color the theme lacks
    // still gets *a* color, so every run renders as a colored span.
    let pal = usine_core::diff_palette();
    runs.into_iter()
        .enumerate()
        .map(|(i, (text, c))| Token {
            text,
            color: Some(
                pal.iter()
                    .position(|p| p == c)
                    .unwrap_or(i % pal.len().max(1)) as u8,
            ),
        })
        .collect()
}

/// Main-thread stall recorder: a task on the VirtualDom's thread that sleeps
/// 10 ms at a time and records how late each wake-up was.
#[derive(Clone, Default)]
struct Heartbeat(Rc<RefCell<Vec<u64>>>);

impl Heartbeat {
    fn start() -> Self {
        let hb = Heartbeat::default();
        let samples = hb.0.clone();
        spawn(async move {
            loop {
                let t = Instant::now();
                tokio::time::sleep(Duration::from_millis(10)).await;
                let late = t.elapsed().saturating_sub(Duration::from_millis(10));
                samples.borrow_mut().push(late.as_millis() as u64);
            }
        });
        hb
    }

    fn reset(&self) {
        self.0.borrow_mut().clear();
    }

    /// `stalls>50ms=<n> worst=<ms> total_stalled=<ms>` since the last reset.
    fn summary(&self) -> String {
        let s = self.0.borrow();
        let over = s.iter().filter(|&&l| l > 50).count();
        let worst = s.iter().copied().max().unwrap_or(0);
        let total: u64 = s.iter().filter(|&&l| l > 16).sum();
        format!("stalls>50ms={over} worst={worst}ms stalled>16ms_total={total}ms")
    }
}

/// Webview frame recorder: counts frames over 50 ms until `window.__stopFrames`
/// is set, then reports `frames>50ms=<n> worst=<ms>`.
const FRAMES_JS: &str = r#"
window.__stopFrames = false;
let last = performance.now(), over = 0, worst = 0, n = 0;
await new Promise((done) => {
  const tick = (t) => {
    const d = t - last; last = t; n++;
    if (d > 50) over++;
    if (d > worst) worst = d;
    if (window.__stopFrames) done(); else requestAnimationFrame(tick);
  };
  requestAnimationFrame(tick);
});
dioxus.send("frames=" + n + " frames>50ms=" + over + " worst_frame=" + Math.round(worst) + "ms");
"#;

/// Run `measure` while recording frames and stalls; returns both summaries.
async fn with_frames<F: std::future::Future<Output = ()>>(
    hb: &Heartbeat,
    measure: F,
) -> (String, String) {
    hb.reset();
    let mut frames = dioxus::document::eval(&format!("{JS_SLEEP}{FRAMES_JS}"));
    measure.await;
    let _ = dioxus::document::eval("window.__stopFrames = true; dioxus.send('ok');")
        .recv::<String>()
        .await;
    let frames = frames
        .recv::<String>()
        .await
        .unwrap_or_else(|e| format!("<eval error: {e}>"));
    (hb.summary(), frames)
}

/// A running agent's footprint: a `CardUpdated` for `card` every 100 ms.
async fn churn(state: AppState, card: &Card, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        let mut c = card.clone();
        c.updated_at = now_ms();
        state.apply_event(ExecutorEvent {
            card_id: c.id,
            kind: ExecutorEventKind::CardUpdated(Box::new(c)),
        });
        pause(100).await;
    }
}

/// Median and max of a list of millisecond timings.
fn med_max(v: &mut [f64]) -> String {
    if v.is_empty() {
        return "n/a".into();
    }
    v.sort_by(|a, b| a.total_cmp(b));
    format!(
        "median={:.0}ms max={:.0}ms (n={})",
        v[v.len() / 2],
        v[v.len() - 1],
        v.len()
    )
}

fn parse_times(raw: &str) -> Vec<f64> {
    raw.split(',').filter_map(|s| s.parse().ok()).collect()
}

pub async fn run(state: AppState) {
    let rows = num("USINE_STRESS_DIFF_ROWS", 10_000) as usize;
    let files = num("USINE_STRESS_DIFF_FILES", 40) as usize;
    let trials = num("USINE_STRESS_DIFF_TRIALS", 5);

    // The dialog asks the executor to recompute on open; the synthetic card
    // isn't in the store, so keep that (and anything else) out of it.
    SWALLOW_SENDS.store(true, std::sync::atomic::Ordering::Relaxed);
    pause(1200).await;

    let project_id = state
        .projects
        .read()
        .first()
        .map(|p| p.id)
        .unwrap_or_else(Uuid::new_v4);
    let mut card = Card::new(project_id, "diff probe", "", CardConfig::default());
    card.state = CardState::ReadyToMerge;
    let card_id = card.id;
    state.apply_event(ExecutorEvent {
        card_id,
        kind: ExecutorEventKind::CardUpdated(Box::new(card.clone())),
    });

    let t = Instant::now();
    let data = match real_diff_args() {
        // A real range, computed by the same code a card's diff uses.
        Some((repo, base, branch)) => {
            match tokio::task::spawn_blocking(move || {
                usine_core::compute_branch_diff(&repo, &base, &branch)
            })
            .await
            {
                Ok(Ok(d)) => d,
                other => {
                    println!("[diff] FATAL: real diff failed: {other:?}");
                    std::process::exit(2);
                }
            }
        }
        None => synthetic_diff(rows, files),
    };
    let (files, rows) = (
        data.files.len(),
        data.files
            .iter()
            .flat_map(|f| &f.hunks)
            .map(|h| h.lines.len())
            .sum::<usize>(),
    );
    let tokens: usize = data
        .files
        .iter()
        .flat_map(|f| &f.hunks)
        .flat_map(|h| &h.lines)
        .map(|l| l.tokens.len())
        .sum();
    println!(
        "[diff] diff: files={files} rows={rows} runs={tokens} built in {:?}",
        t.elapsed()
    );
    pause(500).await;
    let hb = Heartbeat::start();

    // Reference: the same churn with no dialog open — what card updates cost
    // the rest of the app, so the dialog's share can be told apart.
    let (stalls, frames) = with_frames(&hb, churn(state, &card, 3)).await;
    println!("[diff] churn, dialog closed (10 updates/s, 3s): {stalls} {frames}");

    // Experiment knob: inject extra CSS (e.g. to switch an effect off) before
    // opening, to attribute webview frame time to a rule.
    if let Ok(css) = std::env::var("USINE_STRESS_DIFF_CSS") {
        let _ = eval_str(&format!(
            "const s = document.createElement('style'); s.textContent = {css:?}; \
             document.head.appendChild(s); dioxus.send('ok');"
        ))
        .await;
        println!("[diff] extra css: {css}");
    }

    // --- open ---------------------------------------------------------------
    hb.reset();
    let t = Instant::now();
    crate::ui::open_diff_dialog(card_id);
    let mut diffs = state.diffs;
    diffs
        .write()
        .insert(card_id, DiffState::Ready(Arc::new(data)));
    let out = eval_str(&format!(
        r#"{JS_SLEEP}
while (!document.querySelector(".diff .diff-hunk")) await sleep(2);
await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
const modal = document.querySelector(".modal");
// Pending hunks' sentinels stick out 1200px past the content. Both must be 0:
// how far `.diff` itself scrolls (`.diff-main` must be the only scroller), and
// the blank space `.diff-main` scrolls past the end of the diff.
const main = document.querySelector(".diff-main");
const inner = document.querySelector(".diff-main .diff");
let innerScroll = -1, mainTail = -1;
if (main && inner) {{
  inner.scrollTop = 1e9; innerScroll = inner.scrollTop; inner.scrollTop = 0;
  const bottom = inner.getBoundingClientRect().bottom - main.getBoundingClientRect().top + main.scrollTop;
  mainTail = Math.round(main.scrollHeight - bottom);
}}
dioxus.send("dom_nodes=" + (modal ? modal.querySelectorAll("*").length : -1)
  + " rows_in_dom=" + document.querySelectorAll(".diff-line").length
  + " inner_scroll=" + innerScroll + " main_tail=" + mainTail);"#
    ))
    .await;
    println!(
        "[diff] open: {}ms {out} {}",
        t.elapsed().as_millis(),
        hb.summary()
    );
    pause(1500).await;

    // --- filter keystroke ------------------------------------------------------
    let out = eval_str(&format!(
        r#"{JS_SLEEP}
const box = document.querySelector(".diff-filelist-search input");
if (!box) {{ dioxus.send("missing:filter"); return; }}
const count = () => document.querySelectorAll(".diff-fileitem").length;
// The first file's full path: narrows the list without emptying it, whatever
// the file names are.
const q = document.querySelector(".diff-fileitem").title;
const times = [];
box.focus();
for (let i = 0; i < {trials}; i++) {{
  for (const v of [q, ""]) {{
    const before = count();
    const t = performance.now();
    box.value = v;
    box.dispatchEvent(new InputEvent("input", {{ bubbles: true }}));
    while (count() === before) {{
      if (performance.now() - t > 5000) {{ dioxus.send("timeout"); return; }}
      await sleep(1);
    }}
    await new Promise((r) => requestAnimationFrame(r));
    times.push(performance.now() - t);
    await sleep(150);
  }}
}}
dioxus.send(times.map((t) => t.toFixed(1)).join(","));"#
    ))
    .await;
    println!(
        "[diff] filter keystroke: {}",
        med_max(&mut parse_times(&out))
    );

    // --- collapse toggle -------------------------------------------------------
    let out = eval_str(&format!(
        r##"{JS_SLEEP}
// The first file that has hunks: collapsing it changes what's in the DOM.
const file = document.querySelector(".diff-hunk")?.closest(".diff-file");
if (!file) {{ dioxus.send("missing:file"); return; }}
const id = file.id;
const hunks = () => document.querySelectorAll("#" + id + " .diff-hunk").length;
const times = [];
for (let i = 0; i < {trials}; i++) {{
  for (let k = 0; k < 2; k++) {{
    const before = hunks();
    const t = performance.now();
    document.querySelector("#" + id + " .diff-file-head").click();
    while (hunks() === before) {{
      if (performance.now() - t > 5000) {{ dioxus.send("timeout"); return; }}
      await sleep(1);
    }}
    await new Promise((r) => requestAnimationFrame(r));
    times.push(performance.now() - t);
    await sleep(150);
  }}
}}
dioxus.send(times.map((t) => t.toFixed(1)).join(","));"##
    ))
    .await;
    println!(
        "[diff] collapse toggle: {}",
        med_max(&mut parse_times(&out))
    );

    // --- scroll ----------------------------------------------------------------
    let (stalls, frames) = with_frames(&hb, async {
        let out = eval_str(&format!(
            r#"{JS_SLEEP}
const main = document.querySelector(".diff-main");
if (!main) {{ dioxus.send("missing:diff-main"); return; }}
main.scrollTop = 0;
await sleep(200);
const t = performance.now();
// 60 jumps spread over the whole diff, one per frame: bounded however slow
// a frame is, and every region of the diff gets scrolled into view.
for (let i = 1; i <= 60; i++) {{
  main.scrollTop = (main.scrollHeight - main.clientHeight) * i / 60;
  await new Promise((r) => requestAnimationFrame(r));
}}
await sleep(300);
dioxus.send("took=" + Math.round(performance.now() - t) + "ms height=" + main.scrollHeight
  + " rows_in_dom=" + document.querySelectorAll(".diff-line").length);"#
        ))
        .await;
        println!("[diff] scroll: {out}");
    })
    .await;
    println!("[diff] scroll: {stalls} {frames}");

    // --- card churn --------------------------------------------------------------
    let (stalls, frames) = with_frames(&hb, churn(state, &card, 5)).await;
    println!("[diff] churn (10 updates/s, 5s): {stalls} {frames}");

    // Idle reference: the same window with nothing happening.
    let (stalls, frames) = with_frames(&hb, pause(2000)).await;
    println!("[diff] idle (2s): {stalls} {frames}");

    println!("[diff] DONE");
    std::process::exit(0);
}

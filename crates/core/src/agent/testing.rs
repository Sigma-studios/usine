//! In-app self-testing for write runs: the prompt-side half of the merged
//! implement-and-preview flow.
//!
//! When a write run (implement / apply-fixes) launches on a project whose
//! `auto_preview` is on, the executor also brings the card's preview up in the
//! same worktree (see `executor::preview::ensure_preview_for_run`): setup
//! script, then the project's `run_script` as an executor-owned process. The
//! agent is told about it via [`testing_instruction`] and discovers the app's
//! URLs from [`PREVIEW_INFO_FILE`], which the executor writes into the worktree
//! root once the app process is launched. With `auto_preview` off, nothing
//! starts eagerly; instead the agent gets [`testing_instruction_on_request`]
//! and can ask for the app mid-run by creating [`PREVIEW_REQUEST_FILE`] in the
//! worktree root — a watcher bound to the run's lifetime picks it up and
//! starts the same preview (the watcher runs with `auto_preview` on too, so
//! an agent can restart a failed eager start once it fixed the cause; a failed
//! in-run start writes `{"status":"failed","error":…}` into the info file).
//!
//! When the worktree has a setup script, the agent may also write a
//! [`SCENARIO_FILE`] to add test data the seed lacks; the executor stores it
//! on the card and replays it after setup on every fresh start (see
//! `executor::scenario`). All these files are git-excluded (shared
//! `info/exclude`, registered before the run starts), so neither the finalize
//! commit's `git add -A` nor a commit the agent makes itself can sweep them
//! onto the branch.
//!
//! The agent never owns the server: it must not start, stop, or restart it —
//! the executor's preview machinery is the only thing that can reap the process
//! tree (see the merge/teardown history in `executor::preview`). The server
//! stays up only while the automated pipeline runs: when the card parks, the
//! finalizers stop it (`reap_idle_preview`), tearing the worktree's isolated
//! infra down with it.

use crate::agent::media::MEDIA_DIR_ENV;
use crate::domain::config::OPEN_PATH_PLACEHOLDER;
use crate::domain::model::PreviewUrl;

/// Name of the JSON file the executor writes into a worktree's root once its
/// preview app is up, listing the app's local URLs for the agent to test
/// against. Removed when the preview stops or its process exits.
pub const PREVIEW_INFO_FILE: &str = ".usine-preview.json";

/// Sentinel file an agent creates in its worktree root to request the app when
/// the project's `auto_preview` is off. The executor's request watcher deletes
/// it and starts the preview.
pub const PREVIEW_REQUEST_FILE: &str = ".usine-preview-request";

/// The card's optional scenario script, in the worktree root: a bash script
/// the agent writes to add the test data the repo's seed lacks. Git-excluded
/// like the other runtime files, mirrored into the card's store record
/// (`Card::scenario_script`) so it survives a rebuilt worktree, and replayed
/// after the setup script on every fresh preview start (see
/// `executor::scenario`).
pub const SCENARIO_FILE: &str = ".usine-scenario.sh";

/// Whether the agent may write a [`SCENARIO_FILE`] for this run, and whether
/// the card already has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScenarioSupport {
    /// No setup script resolves in the worktree, so there is no isolated
    /// environment to seed: a scenario script would write into whatever
    /// database the app shares, and the preview skips it anyway.
    Unavailable,
    /// The agent may write one.
    Available,
    /// The card already has one, restored into the worktree for this run.
    Existing,
}

impl ScenarioSupport {
    /// Whether the agent may use a scenario script at all.
    pub fn is_available(self) -> bool {
        self != ScenarioSupport::Unavailable
    }
}

/// Appended to write runs when the project has a `run_script` and starts the
/// app eagerly (`auto_preview` on). Kept provider-agnostic and self-contained,
/// like its siblings in [`crate::agent::commit`] and [`crate::agent::handoff`].
/// `has_ports` picks the observation route: declared preview ports mean the
/// agent exercises URLs; none means a windowed app it should screenshot, using
/// the project's `screenshot` command when it has one — which a ported project
/// is offered too, for the windowed app that fronts its own dev server.
pub fn testing_instruction(
    run_script: &str,
    has_ports: bool,
    screenshot: Option<&str>,
    scenario: ScenarioSupport,
) -> String {
    format!(
        "The project's app is being started for you in this worktree (its command: `{run_script}`), \
         owned by the tool that launched you. Do NOT start your own instance and do NOT stop or \
         restart it — it watch-reloads your edits. Once the app is up, `{PREVIEW_INFO_FILE}` in the \
         worktree root lists its local URLs. Setup (dependency install, an isolated database, port \
         allocation) can take a few minutes and the file only appears when the app process is \
         launched, so if it is missing, keep working and check again later.\n{}\n{}\n\
         Leave the app running when you finish — the tool that launched you stops it once the work \
         parks.",
        observation_route(has_ports, screenshot),
        seed_data(scenario)
    )
}

/// The on-request twin of [`testing_instruction`]: appended to write runs when
/// the project has a `run_script` but `auto_preview` is off. The app is not
/// started eagerly; the agent asks for it via [`PREVIEW_REQUEST_FILE`].
pub fn testing_instruction_on_request(
    run_script: &str,
    has_ports: bool,
    screenshot: Option<&str>,
    scenario: ScenarioSupport,
) -> String {
    format!(
        "The project's app (its command: `{run_script}`) is NOT started automatically for this \
         run. If your change has behaviour observable in the running app, request the app NOW — \
         its setup (dependency install, an isolated database, port allocation) takes minutes — by \
         creating an empty `{PREVIEW_REQUEST_FILE}` file in the worktree root, then keep working \
         while it comes up and watch for `{PREVIEW_INFO_FILE}` in the worktree root, which lists \
         its local URLs once the app process is launched. The tool that launched you owns that \
         process: do NOT start your own instance and do NOT stop or restart it — it watch-reloads \
         your edits.\n{}\n{}\n\
         Leave the app running when you finish — the tool that launched you stops it once the work \
         parks.",
        observation_route(has_ports, screenshot),
        seed_data(scenario)
    )
}

/// The environment half of the in-app check, shared by both instruction
/// variants: the worktree's app comes up on the project's own seed data, so
/// that is what the agent must sign in with — inventing an account or poking
/// the database by hand produces a scenario the reviewer cannot repeat, since
/// `reap_idle_preview` tears the environment down and the next start re-creates
/// it. Naming what it used is what makes the seeded `tests` list the hand-off
/// asks for (see [`crate::agent::handoff::handoff_instruction`]) writable — but
/// the ask is phrased mode-neutrally ("your report"), because
/// `executor::lifecycle` appends this to fix runs too, and those report through
/// [`crate::agent::fixes::FIX_RECAP_INSTRUCTION`] and emit no hand-off at all.
/// The seed is hedged for the same reason as the hand-off's seeded `tests`
/// bullet: a runnable app does not imply a setup script, let alone one that
/// seeds.
const SEED_DATA: &str = "The worktree's environment is created fresh for this run, seed data \
     included if the project seeds any. When the app needs an account or existing records, use the \
     repo's own seed/fixture data — find where it is defined (a seed script, fixtures, factories) \
     and use those exact credentials and records rather than inventing an account or editing the \
     database by hand. Note in your report which account and records you used, so the reviewer can \
     repeat what you did.";

/// The scenario-script half of the environment text, offered when the
/// worktree has a setup script (so an isolated environment to seed). The seed
/// stays the first choice and hand-editing the database stays off-limits: the
/// script is the one *repeatable* way to add data, because the executor replays
/// it on every fresh start (`executor::scenario`). Phrased mode-neutrally like
/// [`SEED_DATA`] — fix runs get it too.
const SCENARIO_DATA: &str = "If the seed lacks a state worth testing (a record in a particular \
     status, data that normally arrives through an import or an external system), you MAY write \
     `.usine-scenario.sh` in the worktree root: a bash script that adds just that data on top of \
     the seed, using the project's own tooling (its ORM or database client, and the env files the \
     setup script writes). It is saved with this card and replayed on every fresh start of the app, \
     after setup and before the app launches — it is never committed. Make it safe to run twice, \
     rely only on what setup provides, give the records it creates recognisable names, and run it \
     once yourself to check it works. If it fails, the app does not start. Only write one if the \
     tests genuinely need it; editing the database by hand outside it is still off-limits. If \
     `.usine-preview.json` shows `\"status\": \"failed\"`, read its `error`: a failing scenario \
     script is yours to fix — fix it, then create an empty `.usine-preview-request` file in the \
     worktree root to restart the app.";

/// Added on top of [`SCENARIO_DATA`] when the card already has a script.
const SCENARIO_EXISTING: &str = "This card already has a `.usine-scenario.sh`; it runs on every \
     fresh start of the app. If your change breaks it or the tests need more data, update it and run it again.";

/// The environment text for this run: [`SEED_DATA`], plus the scenario-script
/// offer when the worktree has an isolated environment to seed.
fn seed_data(scenario: ScenarioSupport) -> String {
    match scenario {
        ScenarioSupport::Unavailable => SEED_DATA.to_string(),
        ScenarioSupport::Available => format!("{SEED_DATA} {SCENARIO_DATA}"),
        ScenarioSupport::Existing => format!("{SEED_DATA} {SCENARIO_DATA} {SCENARIO_EXISTING}"),
    }
}

/// The default way to capture a single window on the platform Usine is running
/// on, used when the project names no screenshot command of its own.
/// Deliberately hedged: none of these is dependable enough to promise — which is
/// exactly why [`crate::domain::config::ProjectConfig::screenshot_script`]
/// exists.
#[cfg(target_os = "macos")]
const PLATFORM_CAPTURE: &str = "On this machine (macOS): `screencapture -l <window-id>` to a \
     png, resolving the window id first (e.g. via `osascript` or `GetWindowID`).";
#[cfg(target_os = "linux")]
const PLATFORM_CAPTURE: &str = "On this machine (Linux) it depends on the session: under \
     X11/XWayland, resolve the window with `xdotool search --name` and capture just it with \
     `import -window <id>`; under Wayland use the compositor's own tool (e.g. `spectacle -a -o`, \
     `grim` with a region) or the desktop portal. If none of them is installed or none can scope \
     the capture to the window, that is a reason to report a failure — not to grab the display.";
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const PLATFORM_CAPTURE: &str = "On this machine (Windows): capture the window's rect via \
     PowerShell (`GetWindowRect` plus `Graphics.CopyFromScreen`), never the whole desktop.";

/// Where a screenshot taken with the platform tool goes, and what becomes of
/// it: the media folder is outside the worktree (finalize's `git add -A` never
/// sees it) and the reader is shown the image (see [`crate::agent::media`]).
const SAVE_SHOT: &str = "Save the png under `$USINE_MEDIA_DIR` (outside the worktree, so it is \
     never committed) and embed the screenshot that shows the change working in your report \
     with `![…](<absolute path>)`.";

/// The embed half of [`SAVE_SHOT`], for the configured command.
const EMBED_SHOT: &str = "Embed the screenshot that shows the change working in your report \
     with `![…](<absolute path>)`";

/// The configured screenshot command, spelled out for the agent: where the
/// destination path goes (including when the template has no
/// [`OPEN_PATH_PLACEHOLDER`] — same trailing-argument rule as
/// [`crate::domain::config::resolve_open_command`]) and, crucially, that the
/// image must land outside the worktree: finalize's auto-commit is a
/// `git add -A`, and unlike the runtime artifacts in `PREVIEW_EXCLUDES` a
/// screenshot has no fixed name to exclude, so keeping it out of the tree is
/// the only guard.
fn configured_capture(cmd: &str) -> String {
    format!(
        "run `{cmd}` with `{OPEN_PATH_PLACEHOLDER}` replaced by a .png path under \
         `${MEDIA_DIR_ENV}` (outside the worktree, so it is never committed) — if the command has \
         no `{OPEN_PATH_PLACEHOLDER}`, pass that path as its last argument instead — then read \
         that image. Do not write it inside the worktree: it would be swept into the commit. \
         {EMBED_SHOT}"
    )
}

/// How the agent should actually observe its change in the running app, shared
/// by both instruction variants.
///
/// With declared preview ports the app is URL-reachable — plus its window, when
/// the project configured a command for that. Without them it's a
/// windowed program, so the only observation is a screenshot — of the app's
/// window ONLY, never the full display: the rest of the screen is the user's
/// other windows (mail, chats, secrets), which must not enter the agent's
/// context. A project can name the command for that, and should: how you
/// capture one window depends on the OS and, on Linux, on the compositor, and a
/// project whose preview runs on a private display is the only thing that knows
/// how to reach it. Without one we fall back to [`PLATFORM_CAPTURE`]. Either
/// way, a failure to capture must be reported, not guessed around — and not
/// worked around with a full-screen grab.
fn observation_route(has_ports: bool, screenshot: Option<&str>) -> String {
    if has_ports {
        let urls = "After implementing, if the change has behaviour observable in the running \
                    app, verify it there before you finish: exercise those URLs (curl, or the \
                    project's own scripts), check the change works end to end, fix what you find, \
                    and re-verify. If the app never comes up, or the change is not observable this \
                    way, skip the in-app check and say so in your hand-off.";
        // A project can declare ports *and* a screenshot command — a windowed
        // app fronting its own dev server. The command was configured
        // deliberately, so offer it alongside the URLs rather than dropping it.
        return match screenshot {
            Some(cmd) => format!(
                "{urls} If the change is also visible in a window, screenshot the app's window \
                 ONLY and read the image: {}. NEVER capture the full display: the rest of the \
                 screen is the user's other windows and their contents, which must not enter your \
                 context.",
                configured_capture(cmd)
            ),
            None => urls.to_string(),
        };
    }
    let capture = match screenshot {
        Some(cmd) => format!(
            "This project provides the command for it: {}.",
            configured_capture(cmd)
        ),
        None => format!("{PLATFORM_CAPTURE} {SAVE_SHOT}"),
    };
    format!(
        "The app has no declared URLs — it runs as a windowed program. After implementing, if the \
         change is visible in the app, verify it by capturing a screenshot of the app's window \
         ONLY and reading the image. {capture} NEVER capture the full display: the rest of the \
         screen is the user's other windows and their contents, which must not enter your context \
         — and the app may be obscured or on another workspace anyway. Fix what you find and \
         re-verify. If you can't capture the app's window specifically, don't fall back to a \
         full-screen grab and don't guess — say exactly what failed in your hand-off."
    )
}

/// The contents of [`PREVIEW_INFO_FILE`]: the running app's URLs. `urls` can be
/// empty (no ports declared, or no port offset yet) — the file's existence still
/// tells the agent the app process is up.
pub fn preview_info_json(urls: &[PreviewUrl]) -> String {
    let urls: Vec<serde_json::Value> = urls
        .iter()
        .map(|u| serde_json::json!({ "label": u.label, "url": u.url }))
        .collect();
    serde_json::json!({ "status": "running", "urls": urls }).to_string()
}

/// The contents of [`PREVIEW_INFO_FILE`] when an in-run preview failed to
/// start (setup or scenario script error): an agent waiting for the file
/// learns it is not coming, and why.
pub fn preview_failed_json(error: &str) -> String {
    serde_json::json!({ "status": "failed", "error": error }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruction_names_the_run_script_and_info_file() {
        let s = testing_instruction("pnpm dev", true, None, ScenarioSupport::Unavailable);
        assert!(s.contains("`pnpm dev`"));
        assert!(s.contains(PREVIEW_INFO_FILE));
        // Eager mode: the app is started for the agent, no sentinel involved.
        assert!(!s.contains(PREVIEW_REQUEST_FILE));
        // Ports declared → the URL route, not the screenshot route.
        assert!(s.contains("curl"));
        assert!(!s.contains("screenshot"));
    }

    #[test]
    fn portless_instruction_takes_the_screenshot_route() {
        let s = testing_instruction("cargo run", false, None, ScenarioSupport::Unavailable);
        assert!(s.contains("screenshot"));
        assert!(!s.contains("curl"));
        // Window-scoped capture only — a full-display grab would feed the
        // user's other windows into the agent's context.
        assert!(s.contains("NEVER capture the full display"));
        assert!(s.contains("don't fall back to a full-screen grab"));
        // With no configured command the agent gets the host platform's route,
        // not another platform's (which would be an instruction it cannot run).
        assert!(s.contains(PLATFORM_CAPTURE));
    }

    #[test]
    fn a_configured_screenshot_command_replaces_the_platform_guess() {
        let s = testing_instruction(
            "cargo run",
            false,
            Some("./shot.sh {path}"),
            ScenarioSupport::Unavailable,
        );
        assert!(s.contains("`./shot.sh {path}`"));
        assert!(s.contains(OPEN_PATH_PLACEHOLDER));
        // The platform fallback is exactly what it supersedes.
        assert!(!s.contains(PLATFORM_CAPTURE));
        // The privacy floor holds either way.
        assert!(s.contains("NEVER capture the full display"));
    }

    /// A project with URLs leads with them — exercising the app is a better
    /// check than looking at it — but a screenshot command it deliberately
    /// configured is still offered: a windowed app can front a dev server.
    #[test]
    fn declared_ports_keep_an_offered_screenshot_command() {
        let s = testing_instruction(
            "pnpm dev",
            true,
            Some("./shot.sh {path}"),
            ScenarioSupport::Unavailable,
        );
        assert!(s.contains("curl"));
        assert!(s.contains("`./shot.sh {path}`"));
        assert!(s.contains("NEVER capture the full display"));
    }

    /// Wherever the capture command is offered, the image goes outside the
    /// worktree (finalize's `git add -A` would otherwise commit it) and a
    /// command without the placeholder still learns where the path goes.
    #[test]
    fn capture_keeps_the_image_out_of_the_worktree() {
        for s in [
            testing_instruction(
                "cargo run",
                false,
                Some("./shot.sh"),
                ScenarioSupport::Unavailable,
            ),
            testing_instruction(
                "pnpm dev",
                true,
                Some("./shot.sh"),
                ScenarioSupport::Unavailable,
            ),
        ] {
            assert!(s.contains("outside the worktree"));
            assert!(s.contains("$USINE_MEDIA_DIR"));
            assert!(s.contains("![…](<absolute path>)"));
            assert!(s.contains("as its last argument"));
        }
    }

    /// Without a configured command, the platform tool's screenshot still goes
    /// to the media folder and gets embedded.
    #[test]
    fn platform_capture_saves_to_the_media_folder() {
        let s = testing_instruction("cargo run", false, None, ScenarioSupport::Unavailable);
        assert!(s.contains("$USINE_MEDIA_DIR"));
        assert!(s.contains("never committed"));
        assert!(s.contains("![…](<absolute path>)"));
    }

    #[test]
    fn on_request_instruction_names_the_sentinel() {
        let s =
            testing_instruction_on_request("pnpm dev", true, None, ScenarioSupport::Unavailable);
        assert!(s.contains("`pnpm dev`"));
        assert!(s.contains(PREVIEW_REQUEST_FILE));
        assert!(s.contains(PREVIEW_INFO_FILE));
        assert!(s.contains("NOT started automatically"));
        // The ownership contract holds in both modes.
        assert!(s.contains("do NOT stop or restart it"));
        assert!(s.contains("curl"));
    }

    #[test]
    fn on_request_portless_takes_the_screenshot_route() {
        let s =
            testing_instruction_on_request("cargo run", false, None, ScenarioSupport::Unavailable);
        assert!(s.contains(PREVIEW_REQUEST_FILE));
        assert!(s.contains("screenshot"));
        assert!(!s.contains("curl"));
    }

    /// Whichever route the agent takes to the app, it gets there on the
    /// project's own seed data — the hand-off's `tests` list depends on it. The
    /// ask stays mode-neutral: fix runs get this text too and have no hand-off.
    #[test]
    fn every_variant_points_at_the_repos_seed_data() {
        for s in [
            testing_instruction("pnpm dev", true, None, ScenarioSupport::Unavailable),
            testing_instruction("cargo run", false, None, ScenarioSupport::Unavailable),
            testing_instruction_on_request("pnpm dev", true, None, ScenarioSupport::Unavailable),
            testing_instruction_on_request(
                "cargo run",
                false,
                Some("./shot.sh"),
                ScenarioSupport::Unavailable,
            ),
        ] {
            assert!(s.contains("seed/fixture data"));
            assert!(s.contains("exact credentials"));
            assert!(s.contains("rather than inventing an account"));
            assert!(s.contains("Note in your report which account and records you used"));
        }
    }

    /// Fix runs get this same text but emit a recap, never a hand-off block, so
    /// the seed ask must not point them at one (`fixes` asserts as much of its
    /// own instruction).
    #[test]
    fn the_seed_ask_is_mode_neutral() {
        for support in [
            ScenarioSupport::Unavailable,
            ScenarioSupport::Available,
            ScenarioSupport::Existing,
        ] {
            let s = seed_data(support);
            assert!(!s.contains("hand-off"), "{support:?}");
            assert!(!s.contains("`tests`"), "{support:?}");
        }
    }

    /// Without an isolated environment to seed, the scenario script is never
    /// offered — the text is today's seed-only ask, unchanged.
    #[test]
    fn no_setup_script_means_no_scenario_offer() {
        let s = testing_instruction("pnpm dev", true, None, ScenarioSupport::Unavailable);
        assert!(!s.contains(SCENARIO_FILE));
        assert!(s.contains(SEED_DATA));
        let s =
            testing_instruction_on_request("pnpm dev", true, None, ScenarioSupport::Unavailable);
        assert!(!s.contains(SCENARIO_FILE));
    }

    /// The offer: optional, seed first, replayed, never committed, safe to
    /// re-run, and recoverable from a failed start via the request sentinel —
    /// in both instruction variants (the eager one never mentions the
    /// sentinel otherwise).
    #[test]
    fn the_scenario_offer_explains_replay_and_recovery() {
        for s in [
            testing_instruction("pnpm dev", true, None, ScenarioSupport::Available),
            testing_instruction_on_request("pnpm dev", true, None, ScenarioSupport::Available),
        ] {
            assert!(s.contains(SCENARIO_FILE));
            assert!(s.contains("MAY write"));
            assert!(s.contains("seed/fixture data"), "the seed stays first");
            assert!(s.contains("replayed on every fresh start"));
            assert!(s.contains("never committed"));
            assert!(s.contains("safe to run twice"));
            assert!(s.contains("editing the database by hand outside it is still off-limits"));
            assert!(s.contains(PREVIEW_INFO_FILE));
            assert!(
                s.contains(PREVIEW_REQUEST_FILE),
                "how to restart after a fix"
            );
            assert!(s.contains("\"status\": \"failed\""));
            assert!(!s.contains("already has a"));
        }
    }

    #[test]
    fn an_existing_script_is_announced() {
        let s = testing_instruction("pnpm dev", true, None, ScenarioSupport::Existing);
        assert!(s.contains("already has a `.usine-scenario.sh`"));
        assert!(s.contains("update it and run it again"));
        assert!(s.contains("MAY write"));
    }

    /// The prose spells the file names out literally; keep them in step with
    /// the constants the executor uses.
    #[test]
    fn the_scenario_prose_uses_the_real_file_names() {
        assert!(SCENARIO_DATA.contains(&format!("`{SCENARIO_FILE}`")));
        assert!(SCENARIO_DATA.contains(&format!("`{PREVIEW_INFO_FILE}`")));
        assert!(SCENARIO_DATA.contains(&format!("`{PREVIEW_REQUEST_FILE}`")));
        assert!(SCENARIO_EXISTING.contains(&format!("`{SCENARIO_FILE}`")));
    }

    #[test]
    fn failed_json_round_trips() {
        let v: serde_json::Value =
            serde_json::from_str(&preview_failed_json("setup `x` failed:\n\"boom\"")).unwrap();
        assert_eq!(v["status"], "failed");
        assert_eq!(v["error"], "setup `x` failed:\n\"boom\"");
    }

    #[test]
    fn info_json_round_trips() {
        let urls = vec![PreviewUrl {
            label: "web".into(),
            url: "http://localhost:3100".into(),
        }];
        let v: serde_json::Value = serde_json::from_str(&preview_info_json(&urls)).unwrap();
        assert_eq!(v["status"], "running");
        assert_eq!(v["urls"][0]["url"], "http://localhost:3100");

        let v: serde_json::Value = serde_json::from_str(&preview_info_json(&[])).unwrap();
        assert!(v["urls"].as_array().unwrap().is_empty());
    }
}

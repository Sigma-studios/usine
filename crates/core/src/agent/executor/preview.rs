//! In-worktree preview: run the project's app straight from a card's worktree so
//! the user can test the change without the code ever leaving the worktree.
//!
//! The card's worktree already holds the committed work; a preview runs the
//! project's setup script (deps, an isolated per-worktree DB, free ports) and
//! then its `run_script` as a persistent process, surfacing the
//! clickable URLs. Nothing touches the user's main checkout.
//!
//! A preview auto-started for a write run lives only as long as the automated
//! pipeline: when the card parks, the finalizers stop it
//! ([`Executor::reap_idle_preview`]) — process tree killed *and* teardown
//! script run — so idle cards accumulate neither running apps nor the
//! containers and volumes their setup spun up. A restart is still fast: what
//! makes it fast (dependencies, build output, build caches) lives in the
//! worktree, which teardown leaves alone.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, Command};

use super::output::{drain, spawn_capture_reader, OutputTail, SharedTail};
use super::*;
use crate::domain::config::{resolve_open_command, PreviewPort, ProjectConfig};
use crate::domain::model::{PreviewStatus, PreviewUrl};
use crate::infra::process::{kill_group, KILL_GRACE};

/// Conventional setup/teardown script paths auto-detected in a worktree when the
/// project config names no explicit command (matches what the daedalus skill
/// generates and what `docker-compose.worktree.yml` expects).
pub(super) const SETUP_CANDIDATES: &[&str] = &["setup-worktree.sh", "scripts/setup-worktree.sh"];
const TEARDOWN_CANDIDATES: &[&str] = &["teardown-worktree.sh", "scripts/teardown-worktree.sh"];

/// How much of a preview process's output a failure quotes (toast, card
/// tooltip, persisted transcript line). Enough to hold the error and a little
/// context; the full stream is in the live transcript.
const FAILURE_TAIL_LINES: usize = 20;
const FAILURE_TAIL_BYTES: usize = 4 * 1024;

/// How often the request watcher polls a write run's worktree for the agent's
/// preview-request sentinel.
const PREVIEW_REQUEST_POLL: Duration = Duration::from_secs(3);

/// Every usine runtime artifact a worktree can carry that must never land on
/// the card's branch: the preview info file, the agent's preview-request
/// sentinel, the card's scenario script (stored on the card instead), the
/// setup script's port-offset file, and the info file's write-then-rename
/// staging copy (see [`write_preview_info`]). Registered in the repo's
/// shared `info/exclude` so a `git add -A` — finalize's auto-commit, or one
/// the agent runs itself — can't sweep them onto the branch.
pub(super) const PREVIEW_EXCLUDES: &[&str] = &[
    crate::agent::testing::PREVIEW_INFO_FILE,
    PREVIEW_INFO_STAGING,
    crate::agent::testing::PREVIEW_REQUEST_FILE,
    crate::agent::testing::SCENARIO_FILE,
    ".wt-offset",
    PREVIEW_SETUP_MARKER,
];

/// Dropped in a worktree as a preview launch starts (before its setup script
/// or, with none, its run script), and
/// removed once a teardown succeeds: "this worktree may hold infra a teardown
/// must take down". PR-review worktrees only run the teardown script when it
/// (or a live preview) is present — most reviews never start a preview, and a
/// teardown script can be far from free (one that re-execs itself inside
/// `nix develop` rebuilds the PR's dev shell just to stop a DB that never ran).
pub(super) const PREVIEW_SETUP_MARKER: &str = ".usine-preview-setup";

/// Upper bound on a teardown script. It runs inline on paths that must not
/// hang — publishing a review, the review poll's retire step, a card's park —
/// so past this it is killed (whole process tree) and reported as failed.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(300);

/// Where [`write_preview_info`] stages the info file before renaming it in.
const PREVIEW_INFO_STAGING: &str = ".usine-preview.json.tmp";

/// Outcome of the preview setup step: it either ran to completion, or a
/// concurrent [`Executor::stop_preview`] reaped it mid-run.
enum SetupOutcome {
    Completed,
    Stopped,
}

impl Executor {
    /// Atomically claim an entity's preview slot: one lock acquisition checks
    /// occupancy and reserves (`pid: None`) in the same breath, so two
    /// concurrent starts — a user click racing the write-run's `EnsurePreview`,
    /// or a double click — can never both pass an occupancy check and
    /// double-launch. Returns the claim's generation, which every later
    /// process registration and cleanup is keyed on; `None` means the slot is
    /// already taken (reserved or live).
    fn claim_preview(&self, id: Uuid) -> Option<Uuid> {
        let mut map = lock(&self.previews);
        if map.contains_key(&id) {
            return None;
        }
        let generation = Uuid::new_v4();
        map.insert(
            id,
            PreviewHandle {
                generation,
                pid: None,
            },
        );
        Some(generation)
    }

    /// Drop a preview slot iff it still belongs to `generation`. A concurrent
    /// stop (which removes the slot) or a later claim (new generation) must not
    /// be clobbered by a stale claimant cleaning up after itself.
    fn release_claim(&self, id: Uuid, generation: Uuid) {
        let mut map = lock(&self.previews);
        if map.get(&id).map(|h| h.generation) == Some(generation) {
            map.remove(&id);
        }
    }

    /// Release a failed claim and report the failure on the preview status
    /// channel — the single cleanup path for every entry point's error exit,
    /// so no failure can strand a reserved slot (which would refuse all
    /// later starts as "already running").
    ///
    /// The failure is also persisted to the transcript: the setup output that
    /// explains it streams live only, so this is what survives a restart.
    fn abandon_claim(&self, id: Uuid, generation: Uuid, error: &CoreError) {
        self.release_claim(id, generation);
        self.progress(id, &format!("✕ Preview failed: {error}"));
        self.emit_preview(id, PreviewStatus::Failed(error.to_string()), Vec::new());
    }

    /// Start a card's preview: make the worktree runnable (setup script), then
    /// launch the project's app and surface its URLs.
    pub(super) async fn start_preview(&self, card_id: Uuid) -> Result<()> {
        // Refuse to stack a second process on the same worktree.
        let Some(generation) = self.claim_preview(card_id) else {
            return Err(CoreError::other(
                "A preview is already running for this card — stop or relaunch it first.",
            ));
        };
        let result = self.start_preview_claimed(card_id, generation).await;
        if let Err(e) = &result {
            self.abandon_claim(card_id, generation, e);
        }
        result
    }

    /// The claimed body of [`Self::start_preview`], split out so its every `?`
    /// funnels through the caller's one abandon-claim exit.
    async fn start_preview_claimed(&self, card_id: Uuid, generation: Uuid) -> Result<()> {
        // Rebuild the worktree if a crash/cleanup removed it (normally a no-op).
        self.ensure_branch_worktree(card_id).await?;
        let card = self.store.get_card(card_id)?;
        let project = self.store.get_project(card.project_id)?;
        let worktree = card
            .worktree_path
            .clone()
            .ok_or_else(|| CoreError::other("this card has no worktree to run the app in"))?;
        // A parked card's worktree may have been rebuilt, or its scenario
        // script hand-edited: bring file and card copy in step before the
        // launch replays it. Not while a run is live: a write run synced at
        // its start and captures at its end, so a file missing now means the
        // agent just deleted it — restoring the card's copy would silently
        // undo that removal at the run's capture.
        if !card.state.is_running() {
            super::scenario::sync_scenario(&self.store, &self.evt_tx, card_id, &worktree);
        }
        self.launch_preview(card_id, &project.config, &worktree, generation, true)
            .await
    }

    /// Start a preview of a PR under review — the same in-worktree app launch a
    /// card gets, pointed at the contributor's checkout. Reviewing a UI change by
    /// running it beats reading the diff and imagining it, and the review
    /// worktree is already the isolated, disposable place to do that.
    ///
    /// The checkout is materialized on demand (`force: false` reuses one that's
    /// already there), so this works straight from `To review` without having
    /// spent an agent pass on the PR first.
    pub(super) async fn start_review_preview(&self, review_id: Uuid) -> Result<()> {
        let task = self.store.get_review_task(review_id)?;
        let project = self.store.get_project(task.project_id)?;
        // Check the run script before claiming or doing the (slow) checkout: a
        // project with no `run_script` can never preview, and the UI hides the
        // control anyway.
        if run_command(&project.config).is_none() {
            return Err(CoreError::other(
                "No run script is configured for this project — set its run command \
                 in the project settings to enable previews.",
            ));
        }
        let Some(generation) = self.claim_preview(review_id) else {
            return Err(CoreError::other(
                "A preview is already running for this PR — stop it first.",
            ));
        };
        let result = async {
            let worktree = self.prepare_review_worktree(review_id, false).await?;
            // Never a scenario script: it belongs to a card of ours, and a
            // contributor's checkout carries none (the file is git-excluded).
            self.launch_preview(review_id, &project.config, &worktree, generation, false)
                .await
        }
        .await;
        if let Err(e) = &result {
            self.abandon_claim(review_id, generation, e);
        }
        result
    }

    /// Stop a PR preview: the same kill + teardown a card's preview gets —
    /// except the teardown script only runs when a preview actually ran here
    /// (a live handle, or the setup marker left in the worktree). Review
    /// worktrees usually never start one, and every publish, dismiss and
    /// retire comes through here.
    pub(super) async fn stop_review_preview(&self, review_id: Uuid) -> Result<()> {
        let had_preview = self.kill_preview(review_id).await;
        let task = self.store.get_review_task(review_id)?;
        if let Some(wt) = task.worktree_path.as_deref() {
            clear_preview_info(wt);
        }
        let ran_setup = task
            .worktree_path
            .as_deref()
            .is_some_and(|wt| wt.join(PREVIEW_SETUP_MARKER).exists());
        if had_preview || ran_setup {
            if let Ok(project) = self.store.get_project(task.project_id) {
                self.teardown_preview(review_id, &project.config, task.worktree_path.as_deref())
                    .await;
            }
        }
        self.emit_preview(review_id, PreviewStatus::Stopped, Vec::new());
        Ok(())
    }

    /// Bring a card's preview up alongside a write run, so the agent can test its
    /// work against the running app (see [`crate::agent::testing`]). The app lives
    /// for the automated pipeline and is reaped when the card parks
    /// ([`Self::reap_idle_preview`]), which takes the worktree's isolated infra
    /// down with it; the setup script rebuilds it on the next start. Quietly a no-op
    /// when there is nothing to do: a preview already up (or setting up) is
    /// reused, and a project with no run script — or a card with no worktree —
    /// simply has no app to run (the agent's prompt omits the testing instruction
    /// on the same condition). A failure to start surfaces as a warning toast but
    /// never fails the run: the agent finds a `failed` preview-info file with the
    /// reason instead of the URLs, and can fix its scenario script and ask for a
    /// restart, or say so in its hand-off.
    pub(super) async fn ensure_preview_for_run(&self, card_id: Uuid) -> Result<()> {
        let Some(generation) = self.claim_preview(card_id) else {
            return Ok(());
        };
        // Resolve what to launch; any "nothing to do" hands the claim back
        // without having emitted a status (the UI never saw this attempt).
        let target = (|| {
            let card = self.store.get_card(card_id).ok()?;
            // The run this preview serves may already be over: a sentinel
            // consumed in its final instant queues an `EnsurePreview` that
            // lands *after* the park's `reap_idle_preview` — which found no
            // slot and did nothing — so launching now would strand an app (and
            // its worktree infra) on a parked card, with nothing left to reap
            // it. Mirror the reap's own guard: parked card, no preview. A park
            // racing in *after* this check is the covered case instead — the
            // reap then sees this claim and the launch self-reaps at its next
            // generation checkpoint.
            if !card.state.is_running() {
                return None;
            }
            let project = self.store.get_project(card.project_id).ok()?;
            run_command(&project.config)?;
            let worktree = card.worktree_path.filter(|w| w.exists())?;
            Some((project.config, worktree))
        })();
        let Some((config, worktree)) = target else {
            self.release_claim(card_id, generation);
            return Ok(());
        };
        if let Err(e) = self
            .launch_preview(card_id, &config, &worktree, generation, true)
            .await
        {
            self.abandon_claim(card_id, generation, &e);
            // Tell the agent waiting on the info file that it isn't coming,
            // and why — otherwise a failed setup or scenario script reads as
            // "still setting up" for the rest of the run. A later start (the
            // agent's restart request) clears it before running again.
            write_preview_info(
                &worktree,
                &crate::agent::testing::preview_failed_json(&e.to_string()),
            );
            let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
                card_id,
                Severity::Warning,
                format!("The app for in-run testing couldn't start: {e}"),
            ));
        }
        Ok(())
    }

    /// The entity-agnostic half of starting a preview: verify the project can run,
    /// run the setup script, then launch the app. `id` keys the preview slot and
    /// every event it emits — a card id or a review-task id, both of which the
    /// UI's per-id preview map handles the same way. `generation` is the caller's
    /// claim on that slot; every error return leaves cleanup (release + Failed
    /// status) to the claiming entry point.
    ///
    /// `scenario` lets the card's scenario script (see [`super::scenario`]) run
    /// between setup and app launch; review-task previews pass `false`.
    async fn launch_preview(
        &self,
        id: Uuid,
        config: &ProjectConfig,
        worktree: &Path,
        generation: Uuid,
        scenario: bool,
    ) -> Result<()> {
        if run_command(config).is_none() {
            return Err(CoreError::other(
                "No run script is configured for this project — set its run command \
                 in the project settings to enable previews.",
            ));
        }

        self.emit_preview(id, PreviewStatus::SettingUp, Vec::new());
        // A `failed` info file from an earlier attempt describes a launch that
        // is being retried right now.
        clear_preview_info(worktree);

        // From here on the worktree may hold infra a teardown must take down —
        // a setup that dies half-way (DB up, deps not), or a run script with no
        // setup script that starts its own stack. Marked before anything runs,
        // and excluded first so the marker can't be swept into a commit.
        crate::infra::git::ensure_excluded(worktree, PREVIEW_EXCLUDES).await;
        let _ = std::fs::write(worktree.join(PREVIEW_SETUP_MARKER), b"");

        // 1. Setup (deps, isolated DB, per-worktree ports). Its output streams
        //    live to the UI (not persisted — it can be voluminous). The setup
        //    child is registered on the claimed slot *while it runs*, so a hung
        //    setup can be reaped by `StopPreview` — otherwise a slow
        //    `docker compose pull` would leave a live child with no stop path.
        if let Some(cmd) = resolve_script(&config.worktree_setup_script, worktree, SETUP_CANDIDATES)
        {
            self.progress(id, "Setting up the worktree for preview…");
            match self
                .run_setup_script(id, worktree, &cmd, generation, "Preview setup")
                .await
            {
                Ok(SetupOutcome::Completed) => {}
                // The user stopped the preview mid-setup: `kill_preview` already
                // reaped the process and emitted nothing, so settle on Stopped.
                Ok(SetupOutcome::Stopped) => {
                    self.emit_preview(id, PreviewStatus::Stopped, Vec::new());
                    return Ok(());
                }
                Err(e) => return Err(e),
            }

            // 1b. The card's scenario data, on top of the freshly seeded
            //     environment. Same stop/stream/stale-run handling as setup;
            //     a failure fails the launch — an app missing the data its
            //     "Test it" checklist names would only mislead.
            let scenario_file = crate::agent::testing::SCENARIO_FILE;
            if scenario && worktree.join(scenario_file).is_file() {
                self.progress(
                    id,
                    &format!("Preparing this card's scenario data ({scenario_file})…"),
                );
                let cmd = format!("bash {scenario_file}");
                match self
                    .run_setup_script(id, worktree, &cmd, generation, "The card's scenario script")
                    .await
                {
                    Ok(SetupOutcome::Completed) => {}
                    Ok(SetupOutcome::Stopped) => {
                        self.emit_preview(id, PreviewStatus::Stopped, Vec::new());
                        return Ok(());
                    }
                    Err(e) => {
                        // Setup already built the isolated environment (e.g.
                        // the docker DB) and the abandoned claim leaves the
                        // park-time reap nothing to find — tear it down here,
                        // or it outlives the card's park.
                        self.teardown_preview(id, config, Some(worktree)).await;
                        return Err(CoreError::other(format!(
                            "{e}\nFix or remove the card's scenario script (Test it tab), then \
                             restart the preview."
                        )));
                    }
                }
            }
        } else if scenario
            && worktree
                .join(crate::agent::testing::SCENARIO_FILE)
                .is_file()
        {
            // Without a setup script there is no isolated environment: the
            // script would write into whatever database the app shares.
            self.progress(
                id,
                "⚠ scenario script skipped — no setup script, so no isolated environment to seed",
            );
        }

        // 2. Launch the app as a persistent process and publish its URLs.
        self.spawn_run_process(id, config, worktree, generation)
            .await
    }

    /// Run the project's teardown script (e.g. drop the isolated Docker DB) for
    /// whatever entity owns `worktree`. Best-effort: a teardown failure must never
    /// block stopping a preview.
    ///
    /// Clears [`PREVIEW_SETUP_MARKER`] once nothing is left to tear down (the
    /// script succeeded, or there is none); a failed teardown keeps it so a
    /// later stop tries again.
    async fn teardown_preview(&self, id: Uuid, config: &ProjectConfig, worktree: Option<&Path>) {
        let Some(worktree) = worktree else { return };
        if let Some(cmd) = resolve_script(
            &config.worktree_teardown_script,
            worktree,
            TEARDOWN_CANDIDATES,
        ) {
            self.progress(id, "Tearing down the preview…");
            if let Err(e) = self.run_blocking_script(id, worktree, &cmd).await {
                self.progress(id, &format!("⚠ {e}"));
                return;
            }
        }
        let _ = std::fs::remove_file(worktree.join(PREVIEW_SETUP_MARKER));
    }

    /// Open a card's working directory in the user's configured terminal or
    /// editor. Uses the card's isolated worktree when it has one, else the
    /// project's main checkout — so the action works before a worktree exists.
    ///
    /// The command comes from global settings (`{path}` → the directory); we
    /// tokenize it and spawn the program directly (no shell), detached. Errors
    /// surface as a toast rather than failing the command loop.
    pub(super) async fn open_worktree(&self, card_id: Uuid, target: OpenTarget) -> Result<()> {
        let card = self.store.get_card(card_id)?;
        let project = self.store.get_project(card.project_id)?;
        let dir = card.worktree_path.clone().unwrap_or(project.path);
        self.open_dir(card_id, &dir, target).await
    }

    /// Open one file of a card's working copy in the configured editor.
    ///
    /// The path is agent-written, so it is normalized and refused if it climbs
    /// out of the working copy — a `../` in a claim must not turn a click into
    /// an arbitrary file open. A path that doesn't exist falls back to opening
    /// the directory, which is more useful than a silent no-op (the agent may
    /// have named a file it planned rather than one it wrote).
    pub(super) async fn open_path(&self, card_id: Uuid, path: &str) -> Result<()> {
        let card = self.store.get_card(card_id)?;
        let project = self.store.get_project(card.project_id)?;
        let dir = card.worktree_path.clone().unwrap_or(project.path);
        let target = resolve_within(&dir, path).unwrap_or_else(|| dir.clone());
        self.open_dir(card_id, &target, OpenTarget::Editor).await
    }

    /// Open a PR-under-review's checkout in the terminal or editor.
    ///
    /// Unlike a card — whose worktree exists from the moment it starts — a review
    /// task may have none yet, and falling back to the project's main checkout
    /// would silently open the *wrong code* (the user's own branch, not the
    /// contributor's). So the checkout is materialized first; that is the whole
    /// point of the action.
    pub(super) async fn open_review_worktree(
        &self,
        review_id: Uuid,
        target: OpenTarget,
    ) -> Result<()> {
        let dir = self.prepare_review_worktree(review_id, false).await?;
        self.open_dir(review_id, &dir, target).await
    }

    /// Open a session's folder in the configured terminal or editor.
    ///
    /// The folder can be deleted after the session was created; opening a
    /// missing path would silently land the terminal/editor somewhere else, so
    /// that case is reported instead.
    pub(super) async fn open_session_folder(
        &self,
        session_id: Uuid,
        target: OpenTarget,
    ) -> Result<()> {
        let session = self.store.get_session(session_id)?;
        if !session.folder.is_dir() {
            let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
                session_id,
                Severity::Warning,
                format!(
                    "The session's folder {} no longer exists.",
                    session.folder.display()
                ),
            ));
            return Ok(());
        }
        self.open_dir(session_id, &session.folder, target).await
    }

    /// Launch the configured terminal/editor on `dir`, reporting failures as
    /// toasts against `id`.
    async fn open_dir(&self, id: Uuid, dir: &Path, target: OpenTarget) -> Result<()> {
        let settings = self.store.settings().unwrap_or_default();
        let (template, what) = match target {
            OpenTarget::Terminal => (settings.terminal_command, "terminal"),
            OpenTarget::Editor => (settings.editor_command, "editor"),
        };

        let Some(argv) = template
            .as_deref()
            .and_then(|t| resolve_open_command(t, dir))
        else {
            let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
                id,
                Severity::Warning,
                format!("No {what} command is set — add one in Settings (e.g. `zed {{path}}`)."),
            ));
            return Ok(());
        };

        // `resolve_open_command` never returns an empty argv.
        let (program, rest) = argv.split_first().expect("non-empty argv");
        // Detached: don't wait on the GUI app, and don't let it inherit our stdio.
        let spawned = Command::new(program)
            .args(rest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Err(e) = spawned {
            let _ = self.evt_tx.unbounded_send(ExecutorEvent::toast(
                id,
                Severity::Error,
                format!("Couldn't run the {what} command `{program}`: {e}"),
            ));
        }
        Ok(())
    }

    /// Restart the app in place to pick up code changes: reap the running process
    /// (leaving the worktree's DB/infra up), then relaunch `run_script`. No setup,
    /// no teardown — a fast iteration loop.
    pub(super) async fn relaunch_preview(&self, card_id: Uuid) -> Result<()> {
        self.kill_preview(card_id).await;
        let card = self.store.get_card(card_id)?;
        let project = self.store.get_project(card.project_id)?;
        let worktree = card
            .worktree_path
            .clone()
            .ok_or_else(|| CoreError::other("this card has no worktree to run the app in"))?;
        if run_command(&project.config).is_none() {
            return Err(CoreError::other(
                "No run script is configured for this project.",
            ));
        }
        // Re-claim the slot the kill just freed. Losing this claim means another
        // start slipped in between — that start owns the slot now, so bow out.
        let Some(generation) = self.claim_preview(card_id) else {
            return Err(CoreError::other(
                "A preview is already starting for this card.",
            ));
        };
        self.emit_preview(card_id, PreviewStatus::SettingUp, Vec::new());
        let result = self
            .spawn_run_process(card_id, &project.config, &worktree, generation)
            .await;
        if let Err(e) = &result {
            self.abandon_claim(card_id, generation, e);
        }
        result
    }

    /// Stop a card's preview: kill the process tree, then run the project's
    /// teardown script (e.g. drop the isolated Docker DB). Best-effort throughout.
    pub(super) async fn stop_preview(&self, card_id: Uuid) -> Result<()> {
        self.kill_preview(card_id).await;
        let card = self.store.get_card(card_id)?;
        if let Some(wt) = card.worktree_path.as_deref() {
            clear_preview_info(wt);
        }
        if let Ok(project) = self.store.get_project(card.project_id) {
            self.teardown_preview(card_id, &project.config, card.worktree_path.as_deref())
                .await;
        }
        self.emit_preview(card_id, PreviewStatus::Stopped, Vec::new());
        Ok(())
    }

    // --- helpers -----------------------------------------------------------

    /// Spawn `run_script` as a persistent, process-group-leading child in the
    /// worktree, register it on the caller's claimed slot, stream its output
    /// live, spawn a reaper that reports an unexpected exit, and emit `Running`
    /// with the preview URLs.
    async fn spawn_run_process(
        &self,
        card_id: Uuid,
        config: &ProjectConfig,
        worktree: &Path,
        generation: Uuid,
    ) -> Result<()> {
        let run = run_command(config).expect("callers guarantee a run script");
        let mut cmd = Command::new("sh");
        cmd.arg("-lc")
            .arg(&run)
            .current_dir(worktree)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // A new process group so `kill_preview` can reap the whole tree (the run
        // command plus everything it spawns: turbo, vite, nest, docker).
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd
            .spawn()
            .map_err(|e| CoreError::other(format!("failed to launch the app (`{run}`): {e}")))?;
        let pid = child
            .id()
            .ok_or_else(|| CoreError::other("preview process exited before it could be tracked"))?;
        // Register the app on our claim — unless a concurrent stop removed the
        // slot while we were spawning, in which case that stop could not have
        // seen this pid: reap it ourselves and settle on Stopped.
        if !self.register_claimed_pid(card_id, generation, pid) {
            kill_group(pid).await;
            self.emit_preview(card_id, PreviewStatus::Stopped, Vec::new());
            return Ok(());
        }

        // Stream both streams live to the UI (unpersisted — dev output is huge),
        // keeping the tail an unexpected exit quotes.
        let tail = OutputTail::shared(FAILURE_TAIL_LINES, FAILURE_TAIL_BYTES);
        let readers = self.capture_output(card_id, &mut child, &tail);

        let urls = compute_preview_urls(worktree, &config.preview_ports);
        // Surface the URLs to an agent working in this worktree too (see
        // `agent::testing`) — written before the reaper is spawned, so an app
        // that dies instantly can't have its reaper clear the file first and
        // then be overwritten by a stale "running". Write runs register the
        // exclude guard at launch already; this call is what covers
        // review-preview worktrees (which never pass through `launch`), and
        // it's idempotent.
        crate::infra::git::ensure_excluded(worktree, PREVIEW_EXCLUDES).await;
        write_preview_info(worktree, &crate::agent::testing::preview_info_json(&urls));

        let addrs = urls
            .iter()
            .map(|u| format!("{}: {}", u.label, u.url))
            .collect::<Vec<_>>()
            .join("  ");
        self.progress(
            card_id,
            &if addrs.is_empty() {
                "▶ preview started".to_string()
            } else {
                format!("▶ preview started — {addrs}")
            },
        );
        self.emit_preview(card_id, PreviewStatus::Running, urls);

        // Reaper: on exit, report Stopped/Failed iff this generation still owns the
        // slot, and toast a failure. An intentional stop/relaunch removes the entry
        // first, so the reaper stays quiet (no status, no toast) and doesn't clobber
        // the new run's status. Either way the worktree's preview-info file no
        // longer describes a live app, so drop it (a relaunch rewrites it).
        // Spawned only after `Running` went out, so an app that dies instantly
        // can't have its `Failed` overtaken by it.
        let previews = self.previews.clone();
        let evt_tx = self.evt_tx.clone();
        let store = self.store.clone();
        let wt = worktree.to_path_buf();
        tokio::spawn(async move {
            let status = child.wait().await;
            clear_preview_info(&wt);
            {
                let mut map = lock(&previews);
                if map.get(&card_id).map(|h| h.generation) != Some(generation) {
                    return;
                }
                map.remove(&card_id);
            }
            let update = match status {
                Ok(s) if s.success() => PreviewStatus::Stopped,
                Ok(s) => {
                    drain(readers).await;
                    PreviewStatus::Failed(script_failure("The app", &run, s, &lock(&tail).render()))
                }
                Err(e) => PreviewStatus::Failed(format!("the app process errored: {e}")),
            };
            // A crash can come long after the click that started the preview,
            // so the red button alone is easy to miss: toast it too, naming
            // the card (or the review task's PR) it belongs to.
            let toast = if let PreviewStatus::Failed(reason) = &update {
                transcript(
                    &store,
                    &evt_tx,
                    card_id,
                    format!("✕ Preview failed: {reason}"),
                );
                let title = store
                    .get_card(card_id)
                    .map(|c| c.title)
                    .or_else(|_| store.get_review_task(card_id).map(|t| t.pr_title))
                    .ok();
                Some(match title {
                    Some(title) => format!("Preview of “{title}” failed: {reason}"),
                    None => format!("Preview failed: {reason}"),
                })
            } else {
                None
            };
            let _ =
                evt_tx.unbounded_send(ExecutorEvent::preview_updated(card_id, update, Vec::new()));
            if let Some(message) = toast {
                let _ =
                    evt_tx.unbounded_send(ExecutorEvent::toast(card_id, Severity::Error, message));
            }
        });
        Ok(())
    }

    /// Set the pid on a claimed slot iff it still belongs to `generation`.
    /// Returns whether the registration took — `false` means a concurrent
    /// stop (or a superseding claim) owns the slot and the caller must reap
    /// the process it just spawned itself.
    fn register_claimed_pid(&self, id: Uuid, generation: Uuid, pid: u32) -> bool {
        let mut map = lock(&self.previews);
        match map.get_mut(&id) {
            Some(h) if h.generation == generation => {
                h.pid = Some(pid);
                true
            }
            _ => false,
        }
    }

    /// Stop a card's preview once its automated pipeline parks: kill the app's
    /// process tree *and* run the teardown script, so the worktree's isolated
    /// infra (DB container + volume) goes with it. Best-effort and infallible;
    /// called from every finalizer that leaves the card in a parked state.
    ///
    /// This used to skip the teardown to keep the infra "warm" for a fast
    /// restart, but that warmth is a fiction: a setup script owns bringing the
    /// infra up, and the conventional one recreates it from scratch every run
    /// (`docker compose down -v` then `up`, because a surviving volume would
    /// make its non-idempotent seeders fail on already-seeded data). So the
    /// container we kept alive was never read — the next start destroyed it
    /// first. What actually stays warm is everything the teardown does *not*
    /// touch: installed dependencies, build output and build caches, all of
    /// which live in the worktree's filesystem.
    ///
    /// Parking is also the overwhelmingly common way a card stops, so tearing
    /// down here is what bounds the infra's lifetime to a single run. The
    /// delete/merge paths reach it too, but a card that simply parks on the
    /// board would otherwise hold a database container indefinitely — and if
    /// its worktree is later removed without going through those paths, the
    /// teardown script goes with it and the stack is orphaned for good (see
    /// [`crate::agent::startup::reconcile_orphaned_worktree_stacks`], the
    /// backstop for the crash/force-quit window this cannot close).
    ///
    /// Race-safe by construction: bail when the card has no preview slot (no
    /// spurious `Stopped` for cards that never previewed), when the card is
    /// running again (the racing next run keeps its app), or when the slot
    /// changed hands since the snapshot (a concurrent stop already reaped it;
    /// a newer claim owns an app this park has no business killing). A slot
    /// still only reserved (`pid: None`) is just removed — the in-flight
    /// launcher self-reaps at its next registration checkpoint, the same
    /// contract as [`Self::kill_preview`].
    pub(super) async fn reap_idle_preview(&self, card_id: Uuid) {
        let Some(generation) = lock(&self.previews).get(&card_id).map(|h| h.generation) else {
            return;
        };
        let Ok(card) = self.store.get_card(card_id) else {
            return;
        };
        if card.state.is_running() {
            return;
        }
        let handle = {
            let mut map = lock(&self.previews);
            match map.get(&card_id) {
                Some(h) if h.generation == generation => map.remove(&card_id),
                _ => return,
            }
        };
        if let Some(PreviewHandle { pid: Some(pid), .. }) = handle {
            kill_group(pid).await;
        }
        if let Some(wt) = card.worktree_path.as_deref() {
            clear_preview_info(wt);
        }
        // Awaited, not detached: a detached `down -v` could still be running
        // when a restart's setup script issues its own `down -v` + `up`, and
        // the two would race over the same container. Parking is not
        // latency-critical the way starting a run is — the command channel that
        // keeps a slow *setup* off the card's critical path exists for the
        // opposite direction.
        if let Ok(project) = self.store.get_project(card.project_id) {
            self.teardown_preview(card_id, &project.config, card.worktree_path.as_deref())
                .await;
        }
        self.progress(
            card_id,
            "▷ preview stopped — card parked (restart it from the card)",
        );
        self.emit_preview(card_id, PreviewStatus::Stopped, Vec::new());
    }

    /// Reap a card's running preview (if any): drop its slot first so the reaper
    /// stays quiet, then SIGTERM→SIGKILL the whole process group. A slot that is
    /// only reserved (no pid yet) has no process to kill — removing it is
    /// enough: the launching task notices its claim is gone at the next
    /// registration checkpoint and reaps whatever it spawned meanwhile.
    ///
    /// Returns whether a slot was present at all (running or still setting up).
    async fn kill_preview(&self, card_id: Uuid) -> bool {
        let handle = lock(&self.previews).remove(&card_id);
        let present = handle.is_some();
        if let Some(PreviewHandle { pid: Some(pid), .. }) = handle {
            kill_group(pid).await;
        }
        present
    }

    /// Run the preview's setup script, registering it on the caller's claimed
    /// slot (as a process-group leader) while it runs so `kill_preview` can reap
    /// a hung setup. Returns [`SetupOutcome::Stopped`] if a concurrent stop
    /// reaped it (our claim was taken), or an error on a non-zero exit.
    async fn run_setup_script(
        &self,
        card_id: Uuid,
        worktree: &Path,
        cmd: &str,
        generation: Uuid,
        what: &str,
    ) -> Result<SetupOutcome> {
        let mut command = Command::new("sh");
        command
            .arg("-lc")
            .arg(cmd)
            .current_dir(worktree)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Own process group so `kill_group` reaps the setup command's whole tree.
        #[cfg(unix)]
        command.process_group(0);

        let mut child = command
            .spawn()
            .map_err(|e| CoreError::other(format!("failed to run `{cmd}`: {e}")))?;
        let pid = child
            .id()
            .ok_or_else(|| CoreError::other("setup process exited before it could be tracked"))?;
        // A stop that landed between the claim and this spawn removed our slot
        // without seeing this pid — reap it ourselves.
        if !self.register_claimed_pid(card_id, generation, pid) {
            kill_group(pid).await;
            return Ok(SetupOutcome::Stopped);
        }

        let tail = OutputTail::shared(FAILURE_TAIL_LINES, FAILURE_TAIL_BYTES);
        let readers = self.capture_output(card_id, &mut child, &tail);
        let status = child.wait().await;
        // A stop that landed while we were running took our slot (or cleared it)
        // and already reaped the process — report that rather than a spurious exit.
        if lock(&self.previews).get(&card_id).map(|h| h.generation) != Some(generation) {
            return Ok(SetupOutcome::Stopped);
        }
        match status {
            Ok(s) if s.success() => Ok(SetupOutcome::Completed),
            Ok(s) => {
                drain(readers).await;
                let tail = lock(&tail).render();
                Err(CoreError::other(script_failure(what, cmd, s, &tail)))
            }
            Err(e) => Err(CoreError::other(format!("{what} failed to run: {e}"))),
        }
    }

    /// Run a teardown script to completion in the worktree, streaming its output
    /// live to the UI. Errors on a non-zero exit — or after [`TEARDOWN_TIMEOUT`],
    /// once the script's whole process tree has been killed: its callers
    /// (publish, dismiss, the review poll, a card's park) wait on it inline.
    async fn run_blocking_script(&self, card_id: Uuid, worktree: &Path, cmd: &str) -> Result<()> {
        let mut command = Command::new("sh");
        command
            .arg("-lc")
            .arg(cmd)
            .current_dir(worktree)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Own process group so a timeout can reap the script's whole tree.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|e| CoreError::other(format!("failed to run `{cmd}`: {e}")))?;
        let tail = OutputTail::shared(FAILURE_TAIL_LINES, FAILURE_TAIL_BYTES);
        let readers = self.capture_output(card_id, &mut child, &tail);
        let Some(status) = wait_or_kill(&mut child, TEARDOWN_TIMEOUT)
            .await
            .map_err(|e| CoreError::other(format!("`{cmd}` failed to run: {e}")))?
        else {
            drain(readers).await;
            let tail = lock(&tail).render();
            let mins = TEARDOWN_TIMEOUT.as_secs() / 60;
            return Err(CoreError::other(format!(
                "Preview teardown timed out after {mins} min (`{cmd}`) — killed.\n{tail}"
            )));
        };
        if !status.success() {
            drain(readers).await;
            let tail = lock(&tail).render();
            return Err(CoreError::other(script_failure(
                "Preview teardown",
                cmd,
                status,
                &tail,
            )));
        }
        Ok(())
    }

    /// Stream a child's stdout and stderr live to the UI transcript (not
    /// persisted) while collecting their interleaved tail into `tail`. Returns
    /// the readers so a failure path can [`drain`] them before quoting it.
    fn capture_output(
        &self,
        id: Uuid,
        child: &mut Child,
        tail: &SharedTail,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(spawn_capture_reader(
                self.evt_tx.clone(),
                id,
                out,
                Arc::clone(tail),
            ));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(spawn_capture_reader(
                self.evt_tx.clone(),
                id,
                err,
                Arc::clone(tail),
            ));
        }
        readers
    }

    /// A new write run starts with a clean preview slate: a `Failed` left by an
    /// earlier attempt would otherwise keep showing (red retry, stale reason)
    /// on the card once this run parks, even if no preview ran this time.
    /// No-op while a preview is claimed — it owns the status. The lock is held
    /// across the send so a racing claim's `SettingUp` can't be overtaken.
    ///
    /// The same goes for a `failed` preview-info file an earlier run's in-run
    /// start left in `worktree`: its claim was already released, so the park's
    /// reap never cleared it, and this run's agent would read a stale failure.
    pub(super) fn clear_stale_preview_status(&self, card_id: Uuid, worktree: &Path) {
        let map = lock(&self.previews);
        if !map.contains_key(&card_id) {
            clear_preview_info(worktree);
            self.emit_preview(card_id, PreviewStatus::Stopped, Vec::new());
        }
    }

    fn emit_preview(&self, card_id: Uuid, status: PreviewStatus, urls: Vec<PreviewUrl>) {
        let _ = self
            .evt_tx
            .unbounded_send(ExecutorEvent::preview_updated(card_id, status, urls));
    }
}

/// Watch a write run's worktree for the agent's preview-request sentinel
/// ([`crate::agent::testing::PREVIEW_REQUEST_FILE`]) and, on hit, delete it
/// and dispatch `EnsurePreview` — the on-request half of the `auto_preview`
/// toggle, and the restart path for an agent that fixed the scenario script
/// behind a failed start. Spawned from `lifecycle::launch` for every write run
/// on a project with a run script, whatever the toggle.
///
/// Bound to the run's lifetime: the loop exits as soon as the runs map no
/// longer holds this exact run (end-of-run cleanup, the NeedsInput teardown,
/// or a newer run replacing it) — and only then, not after a trigger: if the
/// preview it started failed (setup script error, a transient port or docker
/// issue), the agent's re-touch of the sentinel must request another start,
/// not be silently ignored for the rest of the run. While a preview is up a
/// re-touch is harmless — `EnsurePreview` finds the slot claimed and no-ops.
/// A sentinel already present at spawn — e.g. touched in the previous run's
/// final poll gap — triggers on the first tick rather than being swept: the
/// agent did ask, and it makes tests deterministic.
pub(super) fn spawn_preview_request_watcher(
    worktree: PathBuf,
    card_id: Uuid,
    run_id: Uuid,
    runs: RunMap,
    cmd_tx: UnboundedSender<ExecutorCommand>,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(PREVIEW_REQUEST_POLL);
        loop {
            interval.tick().await;
            if lock(&runs).get(&card_id).map(|(rid, _)| *rid) != Some(run_id) {
                return;
            }
            let sentinel = worktree.join(crate::agent::testing::PREVIEW_REQUEST_FILE);
            if sentinel.exists() {
                let _ = std::fs::remove_file(&sentinel);
                let _ = cmd_tx.unbounded_send(ExecutorCommand::EnsurePreview { card_id });
            }
        }
    });
}

/// The project's launch command, trimmed to `None` if unset/blank. `pub(super)`
/// so `lifecycle::launch` keys the testing instruction off the same condition
/// that decides whether a preview can start at all.
pub(super) fn run_command(config: &ProjectConfig) -> Option<String> {
    config
        .run_script
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Wait for `child` (a process-group leader) for at most `timeout`. Past it,
/// kill its whole process tree, reap it, and return `None`.
async fn wait_or_kill(
    child: &mut Child,
    timeout: Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => status.map(Some),
        Err(_) => {
            if let Some(pid) = child.id() {
                kill_group(pid).await;
            }
            let _ = child.start_kill();
            let _ = child.wait().await;
            Ok(None)
        }
    }
}

/// The error for a preview process (`what`: "Preview setup", "The app", …)
/// that exited non-zero: which command, its exit status, and the tail of what
/// it printed. A script that printed nothing gets a hint instead — only the
/// script itself can say where it stopped.
fn script_failure(what: &str, cmd: &str, status: impl std::fmt::Display, tail: &str) -> String {
    if tail.is_empty() {
        format!(
            "{what} `{cmd}` failed ({status}) and printed nothing — add `set -x` or \
             `trap 'echo \"failed at line $LINENO: $BASH_COMMAND\" >&2' ERR` to the script \
             to see where it stops."
        )
    } else {
        format!("{what} `{cmd}` failed ({status}):\n{tail}")
    }
}

/// Best-effort write of a worktree's preview-info file, atomically: staged
/// next to it, then renamed in. The agent polls this file while the app comes
/// up, and a plain write — truncate, then fill — can be read in between as an
/// empty file that isn't JSON.
fn write_preview_info(worktree: &Path, contents: &str) {
    let staging = worktree.join(PREVIEW_INFO_STAGING);
    let info = worktree.join(crate::agent::testing::PREVIEW_INFO_FILE);
    if std::fs::write(&staging, contents).is_ok() && std::fs::rename(&staging, &info).is_err() {
        let _ = std::fs::remove_file(&staging);
    }
}

/// Best-effort removal of a worktree's preview-info file once the app it
/// describes is no longer running (stop, unexpected exit). A relaunch rewrites
/// it; a worktree teardown removes it with everything else.
fn clear_preview_info(worktree: &Path) {
    let _ = std::fs::remove_file(worktree.join(crate::agent::testing::PREVIEW_INFO_FILE));
}

/// Resolve a setup/teardown command: the configured value wins; otherwise a
/// conventional script committed in the worktree is auto-detected. `None` means
/// there is no step to run.
pub(super) fn resolve_script(
    configured: &Option<String>,
    worktree: &Path,
    candidates: &[&str],
) -> Option<String> {
    if let Some(cmd) = configured {
        let cmd = cmd.trim();
        return (!cmd.is_empty()).then(|| cmd.to_string());
    }
    candidates
        .iter()
        .find(|rel| worktree.join(rel).exists())
        .map(|rel| format!("bash {rel}"))
}

/// Compute the clickable preview URLs from the worktree's `.wt-offset` (written by
/// the setup script's free-port allocation) and the project's declared ports.
/// Empty when there are no ports or the offset file is missing/unparseable.
fn compute_preview_urls(worktree: &Path, ports: &[PreviewPort]) -> Vec<PreviewUrl> {
    if ports.is_empty() {
        return Vec::new();
    }
    let Some(offset) = std::fs::read_to_string(worktree.join(".wt-offset"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    else {
        return Vec::new();
    };
    ports
        .iter()
        .map(|p| PreviewUrl {
            label: p.label.clone(),
            url: format!("http://localhost:{}", p.base as u32 + offset),
        })
        .collect()
}

/// Synchronously reap several preview process trees at once — the app's
/// last-gasp cleanup on shutdown, where there is no async runtime to await on.
/// Snapshots each leader's descendants, `SIGTERM`s everything, waits one grace
/// period, then `SIGKILL`s. Passing all pids together bounds the blocking to a
/// single grace period no matter how many previews are up.
#[cfg(unix)]
pub(super) fn reap_all_blocking(leaders: &[u32]) {
    if leaders.is_empty() {
        return;
    }
    let mut targets: Vec<u32> = Vec::new();
    for &pid in leaders {
        targets.extend(descendants_blocking(pid));
        targets.push(pid);
    }
    signal_pids_blocking("-TERM", leaders, &targets);
    std::thread::sleep(KILL_GRACE);
    signal_pids_blocking("-KILL", leaders, &targets);
}

/// Blocking twin of [`signal_all`]: signal each process group (negated leader
/// pid) plus each individual target pid. The `--` matters — see [`signal_all`].
#[cfg(unix)]
fn signal_pids_blocking(sig: &str, leaders: &[u32], pids: &[u32]) {
    let mut args: Vec<String> = Vec::with_capacity(leaders.len() + pids.len() + 2);
    args.push(sig.to_string());
    args.push("--".to_string());
    args.extend(leaders.iter().map(|g| format!("-{g}")));
    args.extend(pids.iter().map(u32::to_string));
    let _ = std::process::Command::new("kill")
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Blocking twin of [`descendants`]: every descendant pid of `root` from one
/// synchronous `ps` snapshot. Empty if `ps` can't be read.
#[cfg(unix)]
fn descendants_blocking(root: u32) -> Vec<u32> {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-axo", "pid=,ppid="])
        .output()
    else {
        return Vec::new();
    };
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split_whitespace();
        if let (Some(pid), Some(ppid)) = (it.next(), it.next()) {
            if let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) {
                children.entry(ppid).or_default().push(pid);
            }
        }
    }
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        if let Some(kids) = children.get(&p) {
            for &k in kids {
                found.push(k);
                stack.push(k);
            }
        }
    }
    found
}

#[cfg(not(unix))]
pub(super) fn reap_all_blocking(_leaders: &[u32]) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_failure_quotes_the_output_tail() {
        let msg = script_failure(
            "Preview setup",
            "bash scripts/setup-worktree.sh",
            "exit status: 1",
            "step one\ndb: connection refused",
        );
        assert_eq!(
            msg,
            "Preview setup `bash scripts/setup-worktree.sh` failed (exit status: 1):\n\
             step one\ndb: connection refused"
        );
    }

    #[test]
    fn script_failure_without_output_suggests_tracing() {
        let msg = script_failure("Preview setup", "exit 1", "exit status: 1", "");
        assert!(
            msg.starts_with("Preview setup `exit 1` failed (exit status: 1) and printed nothing")
        );
        assert!(msg.contains("set -x"), "{msg}");
        assert!(msg.contains("ERR"), "{msg}");
    }

    #[test]
    fn urls_add_offset_to_each_port() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".wt-offset"), "100\n").unwrap();
        let ports = vec![
            PreviewPort {
                label: "web".into(),
                base: 3000,
            },
            PreviewPort {
                label: "api".into(),
                base: 3001,
            },
        ];
        let urls = compute_preview_urls(dir.path(), &ports);
        assert_eq!(urls[0].url, "http://localhost:3100");
        assert_eq!(urls[1].url, "http://localhost:3101");
    }

    #[test]
    fn urls_empty_without_offset_file() {
        let dir = tempfile::tempdir().unwrap();
        let ports = vec![PreviewPort {
            label: "web".into(),
            base: 3000,
        }];
        assert!(compute_preview_urls(dir.path(), &ports).is_empty());
    }

    #[test]
    fn resolve_prefers_configured_then_autodetects() {
        let dir = tempfile::tempdir().unwrap();
        // Configured wins.
        assert_eq!(
            resolve_script(&Some("pnpm setup".into()), dir.path(), SETUP_CANDIDATES),
            Some("pnpm setup".into())
        );
        // Blank configured → fall through to auto-detect (nothing present yet).
        assert_eq!(
            resolve_script(&Some("  ".into()), dir.path(), SETUP_CANDIDATES),
            None
        );
        // A conventional script on disk is picked up.
        std::fs::write(dir.path().join("setup-worktree.sh"), "#!/bin/bash\n").unwrap();
        assert_eq!(
            resolve_script(&None, dir.path(), SETUP_CANDIDATES),
            Some("bash setup-worktree.sh".into())
        );
    }
}

/// `dir` joined with a repo-relative `path`, or `None` when the path is absolute,
/// climbs out of `dir`, or names nothing that exists. Purely lexical — the input
/// is agent-written text, so it is never trusted to stay inside on its own.
fn resolve_within(dir: &Path, path: &str) -> Option<PathBuf> {
    let path = path.trim().trim_start_matches("./");
    // A trailing `:line` is how agents write references; the file is the part
    // before it.
    let path = match path.rsplit_once(':') {
        Some((p, l)) if !l.is_empty() && l.chars().all(|c| c.is_ascii_digit()) => p,
        _ => path,
    };
    if path.is_empty() || Path::new(path).is_absolute() {
        return None;
    }
    let mut out = dir.to_path_buf();
    for part in Path::new(path).components() {
        match part {
            std::path::Component::Normal(p) => out.push(p),
            // `.` is a no-op; anything else (`..`, a root, a prefix) is a way out.
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    out.exists().then_some(out)
}

#[cfg(all(test, unix))]
mod teardown_timeout_tests {
    use super::*;

    #[tokio::test]
    async fn a_hung_script_is_killed_with_its_children() {
        let dir = std::env::temp_dir().join(format!("usine-teardown-timeout-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("child.pid");
        // A grandchild like `nix develop`'s builds: `sleep` in the background,
        // its pid recorded, the shell blocked on it.
        let script = format!("sleep 60 & echo $! > '{}'; wait", pidfile.display());
        let mut command = Command::new("sh");
        command.arg("-c").arg(&script);
        command.process_group(0);
        let mut child = command.spawn().unwrap();

        let started = std::time::Instant::now();
        let out = wait_or_kill(&mut child, Duration::from_secs(1)).await.unwrap();
        assert!(out.is_none(), "a hung script must time out");
        assert!(started.elapsed() < Duration::from_secs(10));

        let pid = std::fs::read_to_string(&pidfile).unwrap().trim().to_string();
        // Orphaned, it is reaped by init — give that a moment.
        let alive = || {
            std::process::Command::new("kill")
                .args(["-0", &pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        for _ in 0..20 {
            if !alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!alive(), "the script's sleep {pid} must be killed too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_quick_script_returns_its_status() {
        let mut command = Command::new("sh");
        command.arg("-c").arg("exit 3");
        command.process_group(0);
        let mut child = command.spawn().unwrap();
        let status = wait_or_kill(&mut child, Duration::from_secs(5))
            .await
            .unwrap()
            .expect("finished in time");
        assert_eq!(status.code(), Some(3));
    }
}

#[cfg(test)]
mod open_path_tests {
    use super::*;

    #[test]
    fn a_relative_path_resolves_and_an_escaping_one_does_not() {
        let dir = std::env::temp_dir().join("usine-open-path-test");
        let _ = std::fs::create_dir_all(dir.join("src"));
        let file = dir.join("src/lib.rs");
        std::fs::write(&file, "x").unwrap();

        assert_eq!(resolve_within(&dir, "src/lib.rs"), Some(file.clone()));
        assert_eq!(resolve_within(&dir, "./src/lib.rs:42"), Some(file.clone()));
        assert_eq!(
            resolve_within(&dir, "../etc/passwd"),
            None,
            "no climbing out"
        );
        assert_eq!(
            resolve_within(&dir, "/etc/passwd"),
            None,
            "no absolute paths"
        );
        assert_eq!(resolve_within(&dir, "src/missing.rs"), None);
        assert_eq!(resolve_within(&dir, "  "), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

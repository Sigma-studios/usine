//! Configuration: per-card, per-project, and global defaults.
//!
//! Model defaults live in one place — the global [`AppSettings`] — and seed
//! each card's [`CardConfig`] at creation. There is deliberately no per-project
//! model layer: changing the global settings applies to the next card (and
//! contributor-PR review) in *every* project, existing cards keep their own
//! editable config. [`ProjectConfig`] holds only forge/preview/worktree
//! settings.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::domain::model::{Column, Effort, ModelSpec, Provider};
use crate::domain::session::SessionAccess;

/// The token replaced by a path in the configured commands that take one: the
/// target directory in an "open in terminal/editor" command (see
/// [`AppSettings::terminal_command`]), and the destination image in a project's
/// [`ProjectConfig::screenshot_script`]. One token across both so a user who has
/// learned it once doesn't have to learn a second.
pub const OPEN_PATH_PLACEHOLDER: &str = "{path}";

/// Split a user-configured open-command template into a program + argv, with
/// [`OPEN_PATH_PLACEHOLDER`] replaced by `dir`. When the template contains no
/// placeholder, `dir` is appended as the final argument — so a bare `zed` or
/// `code` works as well as `zed {path}`. Returns `None` for a blank template or
/// one that doesn't parse as a shell command.
///
/// Tokenizing here (rather than handing the string to a shell) keeps paths with
/// spaces intact and leaves no shell-injection surface: the caller spawns the
/// program directly with these args.
pub fn resolve_open_command(template: &str, dir: &Path) -> Option<Vec<String>> {
    let tokens = shlex::split(template.trim())?;
    if tokens.is_empty() {
        return None;
    }
    let path = dir.to_string_lossy();
    let mut substituted = false;
    let mut argv: Vec<String> = tokens
        .into_iter()
        .map(|tok| {
            if tok.contains(OPEN_PATH_PLACEHOLDER) {
                substituted = true;
                tok.replace(OPEN_PATH_PLACEHOLDER, &path)
            } else {
                tok
            }
        })
        .collect();
    if !substituted {
        argv.push(path.into_owned());
    }
    Some(argv)
}

/// What a card *is*: a change to implement, or a read-only investigation whose
/// deliverable is a conclusion. Investigations run in the main checkout with no
/// worktree/branch/PR, on the card's `plan` spec, and end parked on their
/// conclusion (see `CardState::Concluded`). A card can change kind while it sits
/// in the starting block — including a concluded investigation converted into an
/// implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CardKind {
    /// Implement a change (the default; every record written before this field
    /// existed is a task).
    #[default]
    Task,
    /// Read-only: investigate/audit and return a conclusion, no code changes.
    Investigation,
}

/// Per-card execution config. The plan, implement, and review phases are
/// configured independently (different model and/or effort), per the product spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardConfig {
    pub provider: Provider,
    /// Task vs. investigation — see [`CardKind`]. `#[serde(default)]` keeps
    /// records written before this field existed loadable (as tasks).
    #[serde(default)]
    pub kind: CardKind,
    pub plan: ModelSpec,
    pub implement: ModelSpec,
    /// Model for the read-only review phases — self-review and PR-comment
    /// triage. `None` means "run them on `implement`", which is both the default
    /// and what every record written before this field existed implies: those
    /// phases had no spec of their own and used the implement one. Read it
    /// through [`Self::review_spec`], never directly.
    #[serde(default)]
    pub review: Option<ModelSpec>,
}

impl CardConfig {
    /// Sensible defaults for a freshly chosen provider.
    pub fn default_for(provider: Provider) -> Self {
        match provider {
            Provider::Claude => CardConfig {
                provider,
                kind: CardKind::default(),
                plan: ModelSpec::new("opus", Effort::XHigh),
                implement: ModelSpec::new("opus", Effort::Medium),
                review: None,
            },
            // gpt-5.5, not the gpt-5.3-codex coding specialist: verified live
            // (Jul 2026), ChatGPT-account auth rejects the codex-branded models
            // and gpt-5.4 with "not supported when using Codex with a ChatGPT
            // account" — only gpt-5.5 and gpt-5.4-mini were accepted, and
            // Usine's codex provider only supports ChatGPT login.
            Provider::Codex => CardConfig {
                provider,
                kind: CardKind::default(),
                plan: ModelSpec::new("gpt-5.5", Effort::High),
                implement: ModelSpec::new("gpt-5.5", Effort::Medium),
                review: None,
            },
        }
    }

    /// The spec the review and triage phases actually run at: the explicit
    /// review override when set, else the implement spec.
    pub fn review_spec(&self) -> ModelSpec {
        self.review
            .clone()
            .unwrap_or_else(|| self.implement.clone())
    }
}

impl Default for CardConfig {
    fn default() -> Self {
        CardConfig::default_for(Provider::Claude)
    }
}

/// One service a project's preview exposes. Its clickable URL is
/// `http://localhost:{base + offset}`, where `offset` is read from the worktree's
/// `.wt-offset` file (written by the setup script's free-port allocation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewPort {
    /// Display label (e.g. "frontend", "backend").
    pub label: String,
    /// The service's port in the *main* checkout; the per-worktree offset is added.
    pub base: u16,
}

/// The code host a project's pull requests live on. Detected from the repo's
/// `origin` remote at every startup ([`ProjectConfig::detected_forge`]) and
/// overridable in settings ([`ProjectConfig::pinned_forge`]); read it through
/// [`ProjectConfig::effective_forge`]. GitHub is the default — every project
/// recorded before this existed deserializes to it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ForgeKind {
    #[default]
    #[serde(rename = "github")]
    GitHub,
    #[serde(rename = "azure_devops")]
    AzureDevOps,
}

impl ForgeKind {
    pub fn all() -> [ForgeKind; 2] {
        [ForgeKind::GitHub, ForgeKind::AzureDevOps]
    }

    /// The host's name as the UI says it ("Open on GitHub", "… on Azure DevOps").
    pub fn display_name(self) -> &'static str {
        match self {
            ForgeKind::GitHub => "GitHub",
            ForgeKind::AzureDevOps => "Azure DevOps",
        }
    }

    /// How the host itself writes a reference to PR `n` in text. On Azure
    /// DevOps `#n` links *work item* n, so PRs are `!n` there — a commit
    /// message or comment saying `#n` would link the wrong thing.
    pub fn pr_ref(self, n: u64) -> String {
        match self {
            ForgeKind::GitHub => format!("#{n}"),
            ForgeKind::AzureDevOps => format!("!{n}"),
        }
    }

    /// What a person's handle on this host looks like, for input placeholders.
    pub fn identity_label(self) -> &'static str {
        match self {
            ForgeKind::GitHub => "GitHub login",
            ForgeKind::AzureDevOps => "Azure DevOps email",
        }
    }
}

/// Per-project forge settings (reviewer, base branch) and the preview/worktree
/// scripts that let the app be run straight from a card's worktree. Model
/// defaults are *not* here — they come live from [`AppSettings`] (records
/// written when this struct carried `default_*` model fields still load: the
/// store's self-describing JSON codec ignores unknown fields, and
/// `#[serde(default)]` on the newer fields covers the other direction).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfig {
    /// The forge's handle (a GitHub login, an Azure DevOps email) of the
    /// person to request as reviewer on created PRs.
    pub reviewer: Option<String>,
    /// The code host detected from the repo's `origin` remote, refreshed at
    /// every startup like [`Self::base_branch`]. `None` when the remote is
    /// missing or unrecognized. Never read this directly — go through
    /// [`Self::effective_forge`], which lets a user pin win.
    #[serde(default)]
    pub detected_forge: Option<ForgeKind>,
    /// User-pinned code host, for a remote detection can't place (an SSH host
    /// alias, a proxy). Wins over [`Self::detected_forge`] when set. Pinned to
    /// Azure DevOps, the remote's *path* still has to name the repository
    /// (`v3/{org}/{project}/{repo}` or `{org}/{project}/_git/{repo}`), but on
    /// any host — see [`crate::infra::forge::parse_azure_remote`].
    #[serde(default)]
    pub pinned_forge: Option<ForgeKind>,
    /// Auto-detected base branch, refreshed from the repo at every startup.
    /// Never read this directly for git/PR operations — go through
    /// [`Self::effective_base_branch`], which lets a user pin win.
    pub base_branch: String,
    /// User-pinned base branch. When set (non-blank), it wins over the
    /// auto-detected `base_branch` everywhere: worktree cut point, PR target,
    /// conflict resolution, diffs. `None` or blank means auto-detect.
    #[serde(default)]
    pub pinned_base_branch: Option<String>,
    /// Whether this project's pull requests get CI checks, *learned* rather than
    /// configured: `Some(true)` once any check status has been observed on one of
    /// its PRs, `Some(false)` once a PR went a whole grace window with an empty
    /// rollup, `None` until either happens (fall back to
    /// [`crate::infra::forge::repo_has_workflows`]). Not user-editable — it
    /// exists so the merge gate can say "waiting on CI" in the seconds after a
    /// push, before GitHub has registered the run.
    #[serde(default)]
    pub ci_checks: Option<bool>,
    /// Forge handles (GitHub logins, Azure DevOps emails) whose open PRs should
    /// surface in the PR-review workflow.
    /// Picked from the same collaborator list as `reviewer`.
    #[serde(default)]
    pub review_contributors: Vec<String>,
    /// Track *every* open PR on the repo that isn't the current user's, instead
    /// of the pinned `review_contributors` list. The list is kept while this is
    /// on, so turning it back off restores the previous selection.
    #[serde(default)]
    pub review_all_contributors: bool,
    /// Command run in a freshly-created worktree to make it runnable — install
    /// deps, stand up an isolated DB, assign per-worktree ports, etc. When unset,
    /// a conventional `setup-worktree.sh` in the repo is auto-detected. It must
    /// write only gitignored paths so the worktree's `git status` stays clean.
    #[serde(default)]
    pub worktree_setup_script: Option<String>,
    /// Command that launches the app inside the worktree for preview/testing.
    /// When unset, the "Test app" action is unavailable.
    #[serde(default)]
    pub run_script: Option<String>,
    /// Command run in a card's worktree at the validation gate before a PR is
    /// opened (build, tests, linters). Non-zero exit means validation failed.
    /// When unset, the gate is skipped entirely. The setup command runs first,
    /// so the gate checks the same prepared worktree a preview would run in.
    #[serde(default)]
    pub validate_script: Option<String>,
    /// Wall-clock ceiling for one trip through the gate — setup and validate
    /// together — in minutes. Per-project because what counts as a hang depends
    /// entirely on the stack: a JS suite stuck past ten minutes is wedged, while
    /// a fresh worktree of a large native project can legitimately spend an hour
    /// compiling dependencies before the first test runs. Read it through
    /// [`Self::validate_timeout`] rather than directly.
    #[serde(default = "default_validate_timeout_minutes")]
    pub validate_timeout_minutes: u32,
    /// Command run in the worktree when a preview stops, before it's torn down
    /// (e.g. `docker compose down -v`). Auto-detected as `teardown-worktree.sh`
    /// when unset. Best-effort — a failure never blocks stopping the preview.
    #[serde(default)]
    pub worktree_teardown_script: Option<String>,
    /// Per-service ports the preview exposes, surfaced as clickable URLs.
    #[serde(default)]
    pub preview_ports: Vec<PreviewPort>,
    /// Start the app automatically alongside every write run so the agent can
    /// self-test (the default). When off, the agent can still request the app
    /// mid-run by creating the preview-request sentinel in its worktree (see
    /// `agent::testing::PREVIEW_REQUEST_FILE`).
    #[serde(default = "default_auto_preview")]
    pub auto_preview: bool,
    /// Command the *agent* runs to capture a screenshot of the running app's
    /// window, with [`OPEN_PATH_PLACEHOLDER`] standing in for the destination
    /// image. Only consulted for a windowed app (a project with no declared
    /// [`Self::preview_ports`]), where a screenshot is the agent's only way to
    /// observe its change.
    ///
    /// It exists because there is no portable answer: capturing one window
    /// depends on the OS and, on Linux, on the compositor — and a project that
    /// runs its app on a private display (a nested compositor, an Xvfb) is the
    /// only thing that knows how to reach it. Unset falls back to per-platform
    /// guidance, which may simply not work.
    #[serde(default)]
    pub screenshot_script: Option<String>,
    /// Leave this project out of the attention signals (dock badge, sidebar
    /// count/dot/review badge). Purely a UI preference; cards still park and
    /// sort by attention on the board as usual.
    #[serde(default)]
    pub notifications_muted: bool,
}

/// Serde default for [`ProjectConfig::auto_preview`]: a project config stored
/// before the field existed must keep today's eager-start behavior, not
/// silently flip every existing project to on-request.
pub(crate) fn default_auto_preview() -> bool {
    true
}

/// Serde default for [`ProjectConfig::validate_timeout_minutes`]: the fixed
/// ceiling the gate enforced before it was configurable, so a project record
/// written without the field keeps exactly today's behavior.
pub(crate) fn default_validate_timeout_minutes() -> u32 {
    30
}

impl ProjectConfig {
    /// The base branch every git/PR operation should use: the user's pin when
    /// one is set (blank counts as unset), else the auto-detected branch.
    /// Whether the review board should poll this project at all: either the
    /// user tracks everyone, or they pinned at least one contributor.
    pub fn tracks_contributor_prs(&self) -> bool {
        self.review_all_contributors || !self.review_contributors.is_empty()
    }

    /// The code host every PR operation on this project goes through: the
    /// user's pin when set, else what `origin` looks like, else GitHub.
    pub fn effective_forge(&self) -> ForgeKind {
        self.pinned_forge
            .or(self.detected_forge)
            .unwrap_or_default()
    }

    pub fn effective_base_branch(&self) -> &str {
        self.pinned_base_branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.base_branch)
    }

    /// The gate's wall-clock ceiling. `0` — what clearing the settings field
    /// stores — means the default, not a deadline that kills the check the
    /// instant it starts.
    pub fn validate_timeout(&self) -> Duration {
        let minutes = match self.validate_timeout_minutes {
            0 => default_validate_timeout_minutes(),
            n => n,
        };
        Duration::from_secs(u64::from(minutes) * 60)
    }

    /// The project's screenshot command, `None` when unset or blank.
    pub fn screenshot_command(&self) -> Option<&str> {
        self.screenshot_script
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

impl Default for ProjectConfig {
    fn default() -> Self {
        ProjectConfig {
            reviewer: None,
            detected_forge: None,
            pinned_forge: None,
            base_branch: "dev".to_string(),
            pinned_base_branch: None,
            ci_checks: None,
            review_contributors: Vec::new(),
            review_all_contributors: false,
            worktree_setup_script: None,
            run_script: None,
            validate_script: None,
            validate_timeout_minutes: default_validate_timeout_minutes(),
            worktree_teardown_script: None,
            preview_ports: Vec::new(),
            auto_preview: true,
            screenshot_script: None,
            notifications_muted: false,
        }
    }
}

/// Global app defaults: the models new cards start with (in every project) and
/// the spec contributor-PR reviews run at, plus app-wide commands and limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    pub default_provider: Provider,
    pub default_plan: ModelSpec,
    pub default_implement: ModelSpec,
    /// Review-phase default: seeds new cards' `review` and is the spec
    /// contributor-PR reviews run at (those have no card behind them). `None`
    /// means "same as `default_implement`" — see [`CardConfig::review`]. Read
    /// it through [`Self::review_spec`], never directly.
    #[serde(default)]
    pub default_review: Option<ModelSpec>,
    /// Command run for the "Open in terminal" action on cards, PR reviews and
    /// sessions. `{path}` is replaced by the card's worktree (or the project
    /// checkout), the review's checkout, or the session's folder; if absent
    /// it's appended.
    /// Cross-platform by construction — e.g. `open -a Terminal {path}` (macOS),
    /// `gnome-terminal --working-directory={path}` (Linux), `wt -d {path}`
    /// (Windows). `None`/blank disables the action. See [`resolve_open_command`].
    #[serde(default)]
    pub terminal_command: Option<String>,
    /// Command run for the "Open in editor" action on cards, PR reviews and
    /// sessions, same `{path}` rule as
    /// [`Self::terminal_command`] — e.g. `zed {path}`, `code {path}`, or just
    /// `code`. `None`/blank disables the action.
    #[serde(default)]
    pub editor_command: Option<String>,
    /// Global cap on concurrently running agent runs and validation checks
    /// (the memory/compute-heavy work) across all projects; further starts
    /// queue FIFO and launch as slots free. `0` = unlimited. Agent Chat
    /// questions, PR-comment triage, and previews are exempt (see
    /// `RunMode::is_capped`).
    #[serde(default = "default_max_concurrent_runs")]
    pub max_concurrent_runs: u32,
    /// Width of the projects sidebar in CSS px, as last left by a drag. Pure UI
    /// layout state; the view clamps it, so an out-of-range record is harmless.
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: u32,
    /// Width of the card/review detail panel in CSS px — same rules as
    /// [`Self::sidebar_width`].
    #[serde(default = "default_detail_width")]
    pub detail_width: u32,
    /// Board lanes the user folded to a rail, by column. Pure UI layout state
    /// like [`Self::sidebar_width`]; absent means every lane is open, so a
    /// settings record written before this field — and a fresh install — starts
    /// fully expanded.
    #[serde(default)]
    pub collapsed_columns: Vec<Column>,
    /// What the new-session dialog last started with, so the next one opens
    /// on the same provider/model/access. `None` until a session is created.
    #[serde(default)]
    pub session_defaults: Option<SessionDefaults>,
    /// Post an OS notification when a session finishes, fails or asks a
    /// question.
    #[serde(default = "default_true")]
    pub session_notifications: bool,
    /// Hold off system sleep while agents run and the machine is on AC power.
    /// Linux also blocks lid-close sleep; macOS blocks idle sleep only.
    #[serde(default = "default_true")]
    pub keep_awake: bool,
}

/// The new-session dialog's remembered choices (see
/// [`AppSettings::session_defaults`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDefaults {
    pub provider: Provider,
    pub spec: ModelSpec,
    #[serde(default)]
    pub access: SessionAccess,
}

fn default_true() -> bool {
    true
}

/// Serde default for [`AppSettings::max_concurrent_runs`]: a settings record
/// written before the field existed must load as the default cap, not as 0
/// (which would mean unlimited).
pub(crate) fn default_max_concurrent_runs() -> u32 {
    5
}

/// Serde default for [`AppSettings::sidebar_width`]: the width the sidebar had
/// before it became resizable.
pub(crate) fn default_sidebar_width() -> u32 {
    200
}

/// Serde default for [`AppSettings::detail_width`]: as above, for the detail
/// panel.
pub(crate) fn default_detail_width() -> u32 {
    380
}

impl Default for AppSettings {
    fn default() -> Self {
        AppSettings::default_for(Provider::Claude)
    }
}

impl AppSettings {
    /// Sensible global defaults for a freshly chosen provider — the provider's
    /// own model presets, not Claude's with the provider enum flipped.
    pub fn default_for(provider: Provider) -> Self {
        let base = CardConfig::default_for(provider);
        AppSettings {
            default_provider: base.provider,
            default_plan: base.plan,
            default_implement: base.implement,
            default_review: base.review,
            terminal_command: None,
            editor_command: None,
            max_concurrent_runs: default_max_concurrent_runs(),
            sidebar_width: default_sidebar_width(),
            detail_width: default_detail_width(),
            collapsed_columns: Vec::new(),
            session_defaults: None,
            session_notifications: true,
            keep_awake: true,
        }
    }

    /// Build the [`CardConfig`] a new card should start with — read from the
    /// *current* settings at creation time, so a global change applies to the
    /// next card in every project.
    pub fn new_card_config(&self) -> CardConfig {
        CardConfig {
            provider: self.default_provider,
            kind: CardKind::default(),
            plan: self.default_plan.clone(),
            implement: self.default_implement.clone(),
            review: self.default_review.clone(),
        }
    }

    /// The spec contributor-PR reviews run at, and the fallback behind
    /// [`CardConfig::review_spec`] for cards these settings seed.
    pub fn review_spec(&self) -> ModelSpec {
        self.default_review
            .clone()
            .unwrap_or_else(|| self.default_implement.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes_placeholder_and_preserves_spaces() {
        // A path with spaces must survive as a single argument.
        let argv = resolve_open_command("zed {path}", Path::new("/tmp/wt one")).unwrap();
        assert_eq!(argv, ["zed", "/tmp/wt one"]);

        // Placeholder embedded inside a token (e.g. a `--flag=value`).
        let argv =
            resolve_open_command("gnome-terminal --working-directory={path}", Path::new("/r"))
                .unwrap();
        assert_eq!(argv, ["gnome-terminal", "--working-directory=/r"]);
    }

    #[test]
    fn appends_path_when_no_placeholder() {
        let argv = resolve_open_command("code", Path::new("/repo")).unwrap();
        assert_eq!(argv, ["code", "/repo"]);
    }

    #[test]
    fn quoted_token_stays_intact() {
        let argv = resolve_open_command(r#"open -a "Visual Studio Code" {path}"#, Path::new("/r"))
            .unwrap();
        assert_eq!(argv, ["open", "-a", "Visual Studio Code", "/r"]);
    }

    #[test]
    fn blank_or_unparseable_template_is_none() {
        assert!(resolve_open_command("", Path::new("/r")).is_none());
        assert!(resolve_open_command("   ", Path::new("/r")).is_none());
        // An unterminated quote doesn't parse as a command.
        assert!(resolve_open_command("code \"unterminated", Path::new("/r")).is_none());
    }

    #[test]
    fn settings_without_command_fields_still_load() {
        // A settings record written before the terminal/editor fields existed
        // must deserialize (the store's JSON codec + `#[serde(default)]`).
        let json = r#"{
            "default_provider": "claude",
            "default_plan": {"model": "opus", "effort": "xhigh"},
            "default_implement": {"model": "opus", "effort": "medium"}
        }"#;
        let s: AppSettings = serde_json::from_str(json).expect("loads without new fields");
        assert_eq!(s.terminal_command, None);
        assert_eq!(s.editor_command, None);
        assert_eq!(s.default_review, None);
        // The concurrency cap defaults to 5, not 0 — 0 would mean unlimited.
        assert_eq!(s.max_concurrent_runs, 5);
        // No folded lanes recorded means every board lane starts open.
        assert!(s.collapsed_columns.is_empty());
    }

    #[test]
    fn project_config_without_new_fields_still_loads() {
        // A ProjectRecord written before `pinned_base_branch`/`validate_script`
        // existed must deserialize (JSON codec + `#[serde(default)]`). The
        // `default_*` model fields were later *removed* from ProjectConfig, so
        // this fixture also proves records that still carry them load — the
        // codec ignores unknown fields.
        let json = r#"{
            "default_provider": "claude",
            "default_plan": {"model": "opus", "effort": "xhigh"},
            "default_implement": {"model": "opus", "effort": "medium"},
            "reviewer": null,
            "base_branch": "main"
        }"#;
        let c: ProjectConfig = serde_json::from_str(json).expect("loads without new fields");
        assert_eq!(c.pinned_base_branch, None);
        assert_eq!(c.validate_script, None);
        assert_eq!(c.effective_base_branch(), "main");
        assert!(c.preview_ports.is_empty());
        // A record written before the gate's timeout was configurable keeps the
        // ceiling it ran under, not a zero deadline.
        assert_eq!(c.validate_timeout(), Duration::from_secs(30 * 60));
        assert_eq!(c.screenshot_command(), None);
        // Projects stored before muting existed start unmuted.
        assert!(!c.notifications_muted);
    }

    #[test]
    fn validate_timeout_treats_zero_as_the_default() {
        let mut c = ProjectConfig::default();
        assert_eq!(c.validate_timeout(), Duration::from_secs(30 * 60));

        c.validate_timeout_minutes = 90;
        assert_eq!(c.validate_timeout(), Duration::from_secs(90 * 60));

        // Clearing the settings field stores 0; that must mean "the default",
        // not a deadline that kills the check the instant it starts.
        c.validate_timeout_minutes = 0;
        assert_eq!(c.validate_timeout(), Duration::from_secs(30 * 60));
    }

    #[test]
    fn screenshot_command_ignores_a_blank_setting() {
        let mut c = ProjectConfig::default();
        assert_eq!(c.screenshot_command(), None);

        c.screenshot_script = Some("   ".to_string());
        assert_eq!(c.screenshot_command(), None);

        c.screenshot_script = Some("  ./shot.sh {path}  ".to_string());
        assert_eq!(c.screenshot_command(), Some("./shot.sh {path}"));
    }

    #[test]
    fn pinned_base_branch_wins_unless_blank() {
        let mut c = ProjectConfig {
            base_branch: "main".to_string(),
            ..ProjectConfig::default()
        };
        assert_eq!(c.effective_base_branch(), "main");

        c.pinned_base_branch = Some("release/v2".to_string());
        assert_eq!(c.effective_base_branch(), "release/v2");

        // Blank or whitespace pins count as "not pinned".
        c.pinned_base_branch = Some("   ".to_string());
        assert_eq!(c.effective_base_branch(), "main");
    }

    #[test]
    fn new_project_defaults_are_stack_neutral() {
        // No seeded preview port, no scripts: a new project makes no assumption
        // about what kind of app it hosts.
        let c = ProjectConfig::default();
        assert!(c.preview_ports.is_empty());
        assert_eq!(c.validate_script, None);
    }

    #[test]
    fn config_without_review_field_falls_back_to_implement() {
        // A card written before the review field existed ran its review/triage
        // phases on the implement spec. Loading it must preserve exactly that —
        // in particular it must NOT invent a Claude default on a Codex card,
        // which would hand the codex CLI an `opus` model id.
        let json = r#"{
            "provider": "codex",
            "plan": {"model": "gpt-5-codex", "effort": "high"},
            "implement": {"model": "gpt-5-codex", "effort": "medium"}
        }"#;
        let c: CardConfig = serde_json::from_str(json).expect("loads without the review field");
        assert_eq!(c.review, None);
        // Records written before the kind field existed load as tasks.
        assert_eq!(c.kind, CardKind::Task);
        assert_eq!(
            c.review_spec(),
            ModelSpec::new("gpt-5-codex", Effort::Medium)
        );

        // An explicit override wins over the implement spec.
        let c = CardConfig {
            review: Some(ModelSpec::new("gpt-5-mini", Effort::Low)),
            ..c
        };
        assert_eq!(c.review_spec(), ModelSpec::new("gpt-5-mini", Effort::Low));
    }

    #[test]
    fn app_settings_default_for_carries_provider_presets() {
        // Seeding Codex settings must bring Codex model ids along, not leave
        // Claude's `opus` presets behind a flipped provider enum.
        let codex = AppSettings::default_for(Provider::Codex);
        let base = CardConfig::default_for(Provider::Codex);
        assert_eq!(codex.default_provider, Provider::Codex);
        assert_eq!(codex.default_plan, base.plan);
        assert_eq!(codex.default_implement, base.implement);

        // The plain Default is still the Claude preset.
        assert_eq!(
            AppSettings::default(),
            AppSettings::default_for(Provider::Claude)
        );
    }

    #[test]
    fn review_default_cascades_from_settings_to_card() {
        let settings = AppSettings {
            default_review: Some(ModelSpec::new("sonnet", Effort::High)),
            ..AppSettings::default()
        };
        assert_eq!(
            settings.review_spec(),
            ModelSpec::new("sonnet", Effort::High)
        );
        let card = settings.new_card_config();
        assert_eq!(card.review_spec(), ModelSpec::new("sonnet", Effort::High));

        // With no override anywhere, both levels resolve to their implement spec.
        let settings = AppSettings::default();
        assert_eq!(settings.review_spec(), settings.default_implement);
        let card = settings.new_card_config();
        assert_eq!(card.review_spec(), card.implement);
    }
}

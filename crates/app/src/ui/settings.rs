//! Global settings modal (opened via the cog next to Home). Holds the default
//! models for new cards and contributor-PR reviews across every project, plus
//! app-wide config (open-in commands, run cap).

use super::dropdown::{Dropdown, DropdownItem};
use dioxus::prelude::*;
use usine_core::{CardConfig, ForgeKind, PreviewPort, Project, AZURE_DEVOPS_PAT_ENV};
use uuid::Uuid;

use super::widgets::{
    parse_provider, provider_value, ModelEffortPicker, OptionalModelEffortPicker,
};
use crate::state::AppState;
use crate::ui::textfield::use_push_back;

/// Upper bound (a day) on the validate timeout field, enforced on save as well
/// as by the input, since a typed value bypasses the input's `max`.
const MAX_VALIDATE_TIMEOUT_MINUTES: u32 = 1440;

static SETTINGS_OPEN: GlobalSignal<bool> = Signal::global(|| false);

/// Which project's settings modal is open (its review-contributors picker), if any.
static PROJECT_SETTINGS: GlobalSignal<Option<Uuid>> = Signal::global(|| None);

pub(crate) fn open_project_settings(id: Uuid) {
    *PROJECT_SETTINGS.write() = Some(id);
}

fn close_project_settings() {
    *PROJECT_SETTINGS.write() = None;
}

pub(crate) fn open_settings() {
    *SETTINGS_OPEN.write() = true;
}

fn close_settings() {
    *SETTINGS_OPEN.write() = false;
}

/// A copy-pasteable "open a terminal here" example for the current OS, shown as
/// the settings placeholder. Only a hint — any command with `{path}` works.
fn terminal_command_example() -> &'static str {
    if cfg!(target_os = "macos") {
        "open -a Terminal {path}"
    } else if cfg!(target_os = "windows") {
        "wt -d {path}"
    } else {
        "gnome-terminal --working-directory={path}"
    }
}

/// Which tab of the global settings modal is showing.
#[derive(Clone, Copy, PartialEq)]
enum SettingsTab {
    Models,
    Config,
}

#[component]
pub fn SettingsModal() -> Element {
    if !*SETTINGS_OPEN.read() {
        return rsx! {};
    }
    let state = use_context::<AppState>();
    let settings = state.settings.read().clone();
    let provider = settings.default_provider;
    let terminal_command = settings.terminal_command.clone().unwrap_or_default();
    let editor_command = settings.editor_command.clone().unwrap_or_default();
    let max_concurrent_runs = settings.max_concurrent_runs;
    let session_notifications = settings.session_notifications;
    let keep_awake = settings.keep_awake;
    let awake_status = keep_awake_status_label(&crate::keepawake::KEEP_AWAKE.read());
    let terminal_example = terminal_command_example();
    let mut tab = use_signal(|| SettingsTab::Models);

    rsx! {
        div { class: "modal-overlay", onclick: move |_| close_settings(),
            div {
                class: "modal settings-modal",
                "role": "dialog",
                "aria-modal": "true",
                tabindex: "-1",
                onclick: move |e| e.stop_propagation(),
                // Escape closes the modal (matches the overlay-click behaviour).
                onkeydown: move |e: KeyboardEvent| {
                    if e.key() == Key::Escape {
                        e.prevent_default();
                        close_settings();
                    }
                },
                // Focus the dialog on open so Escape works straight away.
                onmounted: move |e: MountedEvent| {
                    spawn(async move {
                        let _ = e.data().set_focus(true).await;
                    });
                },
                h3 { class: "modal-title", "Settings" }
                div { class: "settings-tabs",
                    button {
                        class: if tab() == SettingsTab::Models { "settings-tab active" } else { "settings-tab" },
                        onclick: move |_| tab.set(SettingsTab::Models),
                        "Models"
                    }
                    button {
                        class: if tab() == SettingsTab::Config { "settings-tab active" } else { "settings-tab" },
                        onclick: move |_| tab.set(SettingsTab::Config),
                        "Config"
                    }
                }
                if tab() == SettingsTab::Models {
                div { class: "section",
                    h3 { "Default models for new cards" }
                    div { class: "field",
                        label { r#for: "settings-provider", "Provider" }
                        Dropdown {
                            id: "settings-provider".to_string(),
                            value: provider_value(provider).to_string(),
                            items: vec![DropdownItem::opt("claude", "Claude"), DropdownItem::opt("codex", "Codex")],
                            on_change: {
                                let settings = settings.clone();
                                move |v: String| {
                                    let mut s = settings.clone();
                                    let p = parse_provider(&v);
                                    let defaults = CardConfig::default_for(p);
                                    s.default_provider = p;
                                    s.default_plan = defaults.plan;
                                    s.default_implement = defaults.implement;
                                    s.default_review = defaults.review;
                                    state.save_settings(s);
                                }
                            },
                        }
                    }
                    div { class: "field",
                        label { "Plan phase" }
                        ModelEffortPicker {
                            provider,
                            spec: settings.default_plan.clone(),
                            on_change: {
                                let settings = settings.clone();
                                move |spec| {
                                    let mut s = settings.clone();
                                    s.default_plan = spec;
                                    state.save_settings(s);
                                }
                            },
                        }
                    }
                    div { class: "field",
                        label { "Implement phase" }
                        ModelEffortPicker {
                            provider,
                            spec: settings.default_implement.clone(),
                            on_change: {
                                let settings = settings.clone();
                                move |spec| {
                                    let mut s = settings.clone();
                                    s.default_implement = spec;
                                    state.save_settings(s);
                                }
                            },
                        }
                    }
                    div { class: "field",
                        label { "Review phase" }
                        OptionalModelEffortPicker {
                            provider,
                            spec: settings.default_review.clone(),
                            inherit_label: "Same as implement",
                            on_change: {
                                let settings = settings.clone();
                                move |spec| {
                                    let mut s = settings.clone();
                                    s.default_review = spec;
                                    state.save_settings(s);
                                }
                            },
                        }
                        div { class: "hint", "Self-review, PR-comment triage, and contributor PR reviews." }
                    }
                    div { class: "hint", "Used for new cards and contributor PR reviews in every project. Existing cards keep their own models (editable on the card)." }
                }
                }
                if tab() == SettingsTab::Config {
                div { class: "section",
                    h3 { "Open in terminal / editor" }
                    div { class: "field",
                        label { r#for: "settings-terminal-command", "Terminal command" }
                        input {
                            id: "settings-terminal-command",
                            r#type: "text",
                            placeholder: "{terminal_example}",
                            value: "{terminal_command}",
                            onchange: {
                                let settings = settings.clone();
                                move |e: Event<FormData>| {
                                    let mut s = settings.clone();
                                    let v = e.value().trim().to_string();
                                    s.terminal_command = if v.is_empty() { None } else { Some(v) };
                                    state.save_settings(s);
                                }
                            },
                        }
                    }
                    div { class: "field",
                        label { r#for: "settings-editor-command", "Editor command" }
                        input {
                            id: "settings-editor-command",
                            r#type: "text",
                            placeholder: "zed {{path}}",
                            value: "{editor_command}",
                            onchange: {
                                let settings = settings.clone();
                                move |e: Event<FormData>| {
                                    let mut s = settings.clone();
                                    let v = e.value().trim().to_string();
                                    s.editor_command = if v.is_empty() { None } else { Some(v) };
                                    state.save_settings(s);
                                }
                            },
                        }
                    }
                    div { class: "hint", "Runs on the card's worktree (or the project checkout if it has none). {{path}} is replaced by the directory; if you leave it out it's added at the end, so `zed` or `code` alone works too. Blank disables the action." }
                }
                div { class: "section",
                    h3 { "Concurrency" }
                    div { class: "field",
                        label { r#for: "settings-max-runs", "Max concurrent runs" }
                        input {
                            id: "settings-max-runs",
                            r#type: "number",
                            min: "0",
                            step: "1",
                            value: "{max_concurrent_runs}",
                            onchange: {
                                let settings = settings.clone();
                                move |e: Event<FormData>| {
                                    if let Ok(v) = e.value().trim().parse::<u32>() {
                                        let mut s = settings.clone();
                                        s.max_concurrent_runs = v;
                                        state.save_settings(s);
                                    }
                                }
                            },
                        }
                    }
                    div { class: "hint", "Caps concurrently running agent runs and validation checks across all projects (default 5); further runs queue and start automatically. 0 = unlimited. Agent Chat questions, PR-comment triage, sessions and previews aren't counted." }
                }
                div { class: "section",
                    h3 { "Power" }
                    div { class: "field",
                        label { class: "adopt-choice",
                            input {
                                r#type: "checkbox",
                                checked: keep_awake,
                                onchange: {
                                    let settings = settings.clone();
                                    move |_| {
                                        let mut s = settings.clone();
                                        s.keep_awake = !keep_awake;
                                        state.save_settings(s);
                                    }
                                },
                            }
                            "Keep the computer awake while agents run"
                        }
                    }
                    div { class: "hint", "{KEEP_AWAKE_HINT}" }
                    div { class: "hint", "Status: {awake_status}" }
                }
                ApiCreditsSection {}
                div { class: "section",
                    h3 { "Sessions" }
                    div { class: "field",
                        label { class: "adopt-choice",
                            input {
                                r#type: "checkbox",
                                checked: session_notifications,
                                onchange: {
                                    let settings = settings.clone();
                                    move |_| {
                                        let mut s = settings.clone();
                                        s.session_notifications = !session_notifications;
                                        state.save_settings(s);
                                    }
                                },
                            }
                            "Notify me when a session finishes, fails or asks a question"
                        }
                    }
                    div { class: "hint", "A macOS notification, skipped while you're looking at that session." }
                }
                }
                div { class: "modal-actions",
                    button { class: "btn primary", onclick: move |_| close_settings(), "Done" }
                }
            }
        }
    }
}

/// What the keep-awake setting does on this platform.
const KEEP_AWAKE_HINT: &str = if cfg!(target_os = "macos") {
    "Only while plugged in. Prevents idle sleep while agents run. Closing the lid still puts the Mac to sleep unless an external display is connected."
} else if cfg!(target_os = "linux") {
    "Only while plugged in. Blocks sleep, including closing the lid, until 1 min after the last card run, PR review or session finishes. On battery the computer sleeps as usual. To suspend by hand while this is active, use `systemctl suspend -i`."
} else {
    "Not supported on this platform yet."
};

fn keep_awake_status_label(status: &crate::keepawake::AwakeStatus) -> String {
    use crate::keepawake::AwakeStatus;
    match status {
        AwakeStatus::Disabled => "Off".into(),
        AwakeStatus::Idle => "Idle: no agents running".into(),
        AwakeStatus::OnBattery => "On battery: not holding".into(),
        AwakeStatus::Holding => "Active now".into(),
        AwakeStatus::Unsupported(why) => format!("Unavailable: {why}"),
        AwakeStatus::Failed(err) => format!("Failed: {err}"),
    }
}

/// Where the plan's monthly API credits are claimed (by linking a Console
/// organization) and where that organization's API keys are created.
const CLAIM_CREDITS_URL: &str = "https://claude.ai/settings/billing";
const API_KEYS_URL: &str = "https://platform.claude.com/settings/keys";
/// Where the Console shows the organization's remaining credit balance.
const CONSOLE_BILLING_URL: &str = "https://platform.claude.com/settings/billing";

/// A dollar amount typed into the balance field: "$1,234.50", "42", "0.5".
/// `None` for anything else, or a negative amount.
fn parse_usd(text: &str) -> Option<f64> {
    let cleaned: String = text
        .trim()
        .trim_start_matches('$')
        .chars()
        .filter(|c| *c != ',' && !c.is_whitespace())
        .collect();
    cleaned
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// The Claude API-credits fallback: an Anthropic API key, saved to the OS
/// keychain through the executor and never read back, that Claude runs bill
/// only once the plan is nearly out (or cut a run off), until it resets.
#[component]
fn ApiCreditsSection() -> Element {
    let state = use_context::<AppState>();
    let billing = state.billing.read().clone();
    let mut draft = use_signal(String::new);
    let mut save = move || {
        let key = draft.peek().trim().to_string();
        if key.is_empty() {
            return;
        }
        state.send(usine_core::ExecutorCommand::SetAnthropicKey {
            key: usine_core::SecretString::new(key),
        });
        draft.set(String::new());
    };
    let status = if billing.fallback_configured {
        "Key saved"
    } else {
        "No key — runs stop at your plan's limit"
    };
    let has_draft = !draft().trim().is_empty();
    let mut balance_draft = use_signal(String::new);
    let mut set_balance = move || {
        let Some(usd) = parse_usd(&balance_draft.peek()) else {
            return;
        };
        state.send(usine_core::ExecutorCommand::SetCreditBalance { usd: Some(usd) });
        balance_draft.set(String::new());
    };
    let balance_valid = parse_usd(&balance_draft()).is_some();
    let balance_status = billing.credit_balance.as_ref().map(|b| {
        format!(
            "${:.2} left of ${:.2} set on {}",
            b.remaining(),
            b.set_usd,
            crate::ui::usagebar::set_on(b.set_at)
        )
    });

    rsx! {
        div { class: "section",
            h3 { "Claude API credits (fallback)" }
            div { class: "field",
                label { r#for: "settings-anthropic-key", "Anthropic API key" }
                div { class: "api-key-row",
                    input {
                        id: "settings-anthropic-key",
                        r#type: "password",
                        autocomplete: "off",
                        placeholder: if billing.fallback_configured { "Paste a new key to replace the saved one" } else { "sk-ant-…" },
                        value: "{draft}",
                        oninput: move |e: Event<FormData>| draft.set(e.value()),
                        onkeydown: move |e: KeyboardEvent| {
                            if e.key() == Key::Enter {
                                e.prevent_default();
                                save();
                            }
                        },
                    }
                    button {
                        class: "btn primary",
                        disabled: !has_draft,
                        onclick: move |_| save(),
                        "Save"
                    }
                    if billing.fallback_configured {
                        button {
                            class: "btn",
                            onclick: move |_| state.send(usine_core::ExecutorCommand::ClearAnthropicKey),
                            "Remove"
                        }
                    }
                }
                div { class: if billing.fallback_configured { "api-key-status saved" } else { "api-key-status" }, "{status}" }
            }
            if billing.fallback_configured {
                div { class: "field",
                    label { r#for: "settings-credit-balance", "Credit balance ($)" }
                    div { class: "api-key-row",
                        input {
                            id: "settings-credit-balance",
                            r#type: "text",
                            inputmode: "decimal",
                            autocomplete: "off",
                            placeholder: "e.g. 42.50 — copy it from Console → Billing",
                            value: "{balance_draft}",
                            oninput: move |e: Event<FormData>| balance_draft.set(e.value()),
                            onkeydown: move |e: KeyboardEvent| {
                                if e.key() == Key::Enter {
                                    e.prevent_default();
                                    set_balance();
                                }
                            },
                        }
                        button {
                            class: "btn primary",
                            disabled: !balance_valid,
                            onclick: move |_| set_balance(),
                            "Set"
                        }
                        if billing.credit_balance.is_some() {
                            button {
                                class: "btn",
                                onclick: move |_| state.send(usine_core::ExecutorCommand::SetCreditBalance { usd: None }),
                                "Clear"
                            }
                        }
                    }
                    match balance_status {
                        Some(status) => rsx! { div { class: "api-key-status saved", "{status}" } },
                        None => rsx! { div { class: "api-key-status", "No balance — the API credits badge won't show what's left" } },
                    }
                    div { class: "hint",
                        "A key can't read its balance, so copy it from "
                        a {
                            href: "#",
                            onclick: move |e: MouseEvent| {
                                e.prevent_default();
                                crate::ui::sessions::open_url(CONSOLE_BILLING_URL);
                            },
                            "Console → Billing"
                        }
                        ". While runs bill the key, the bar's API credits badge counts it down by what usine's runs on the key spend (the CLI's estimate). Spend from other apps using this key isn't seen: set the balance again to line it back up."
                    }
                }
            }
            div { class: "hint",
                "Used only once your plan is three-quarters used — 75% of the session or the weekly limit — until it resets: new Claude runs start on the key while runs already going finish on the plan, and any run a limit cuts off continues on the other source. Max and Ultra include monthly API credits — claim them by linking a Console organization in "
                a {
                    href: "#",
                    onclick: move |e: MouseEvent| {
                        e.prevent_default();
                        crate::ui::sessions::open_url(CLAIM_CREDITS_URL);
                    },
                    "claude.ai billing settings"
                }
                ", then create a key in that organization ("
                a {
                    href: "#",
                    onclick: move |e: MouseEvent| {
                        e.prevent_default();
                        crate::ui::sessions::open_url(API_KEYS_URL);
                    },
                    "Console API keys"
                }
                "). Stored in the system keychain."
            }
        }
    }
}

/// A small "ⓘ" glyph next to a field title; the explanatory text shows as a CSS
/// tooltip on hover, keeping the settings panel uncluttered. We render the tip as
/// a child element rather than the native `title` attribute, which macOS's
/// WKWebView (Dioxus desktop) doesn't surface.
#[component]
fn InfoIcon(tip: String) -> Element {
    rsx! {
        span { class: "info-icon",
            "ⓘ"
            span { class: "info-tip", "{tip}" }
        }
    }
}

/// Which tab of the per-project settings modal is showing.
#[derive(Clone, Copy, PartialEq)]
enum ProjectTab {
    Reviews,
    Commands,
    Notifications,
}

/// Per-project settings: a tabbed dialog over the PR-review workflow, the
/// worktree commands (setup/validate/run/teardown) configuration, and whether
/// the project's attention signals are muted.
#[component]
pub fn ProjectSettingsModal() -> Element {
    let Some(pid) = *PROJECT_SETTINGS.read() else {
        return rsx! {};
    };
    let state = use_context::<AppState>();
    let Some(project) = state.projects.read().iter().find(|p| p.id == pid).cloned() else {
        return rsx! {};
    };
    let name = project.name.clone();
    let mut tab = use_signal(|| ProjectTab::Reviews);

    rsx! {
        div { class: "modal-overlay", onclick: move |_| close_project_settings(),
            div {
                class: "modal settings-modal",
                "role": "dialog",
                "aria-modal": "true",
                tabindex: "-1",
                onclick: move |e| e.stop_propagation(),
                onkeydown: move |e: KeyboardEvent| {
                    if e.key() == Key::Escape {
                        e.prevent_default();
                        close_project_settings();
                    }
                },
                onmounted: move |e: MountedEvent| {
                    spawn(async move {
                        let _ = e.data().set_focus(true).await;
                    });
                },
                h3 { class: "modal-title", "{name} — project settings" }
                div { class: "settings-tabs",
                    button {
                        class: if tab() == ProjectTab::Reviews { "settings-tab active" } else { "settings-tab" },
                        onclick: move |_| tab.set(ProjectTab::Reviews),
                        "Reviews"
                    }
                    button {
                        class: if tab() == ProjectTab::Commands { "settings-tab active" } else { "settings-tab" },
                        onclick: move |_| tab.set(ProjectTab::Commands),
                        "Commands"
                    }
                    button {
                        class: if tab() == ProjectTab::Notifications { "settings-tab active" } else { "settings-tab" },
                        onclick: move |_| tab.set(ProjectTab::Notifications),
                        "Notifications"
                    }
                }
                if tab() == ProjectTab::Reviews {
                    ReviewsTab { pid }
                }
                if tab() == ProjectTab::Commands {
                    CommandsTab { pid }
                }
                if tab() == ProjectTab::Notifications {
                    NotificationsTab { pid }
                }
            }
        }
    }
}

/// Pin one more contributor whose open PRs the review board should track, then
/// scan straight away so the PR lands in seconds instead of at the next
/// 5-minute poll — `SaveProject` runs inline in the dispatcher, ahead of the
/// spawned scan, so the scan is guaranteed to see the saved config.
///
/// The input is normalized for the project's forge first and rejected if it
/// can't be a handle there. On GitHub (`@login` and pasted profile URLs are
/// accepted) it ends up interpolated into a `gh --search` query, where a space
/// would turn the rest into a free-text term and quietly empty the board; on
/// Azure DevOps it must be an email (or `DOMAIN\user`), since that is what
/// PR authors are matched on. `Err` carries the message to show; an
/// already-pinned handle is a silent no-op.
fn add_contributor(state: AppState, project: &Project, input: &str) -> Result<(), String> {
    let forge = project.config.effective_forge();
    let Some(login) = forge.normalize_identity(input) else {
        return Err(if input.trim().is_empty() {
            format!("Enter a {}.", forge.identity_label())
        } else {
            match forge {
                ForgeKind::GitHub => format!(
                    "“{}” isn’t a GitHub login — letters, digits and hyphens only.",
                    input.trim()
                ),
                ForgeKind::AzureDevOps => format!(
                    "“{}” isn’t an Azure DevOps user — enter their email address.",
                    input.trim()
                ),
            }
        });
    };
    if project
        .config
        .review_contributors
        .iter()
        .any(|c| c.eq_ignore_ascii_case(&login))
    {
        return Ok(());
    }
    let mut p = project.clone();
    p.config.review_contributors.push(login);
    state.save_project(p);
    state.scan_reviews(project.id);
    Ok(())
}

/// Submit whatever is in the manual login box: on success the box is cleared,
/// otherwise the text stays put with the reason underneath so it can be fixed
/// rather than retyped.
fn submit_manual(
    state: AppState,
    project: &Project,
    mut manual: Signal<String>,
    mut manual_err: Signal<String>,
) {
    let input = manual.peek().clone();
    match add_contributor(state, project, &input) {
        Ok(()) => {
            manual.set(String::new());
            manual_err.set(String::new());
        }
        Err(msg) => manual_err.set(msg),
    }
}

/// The "Reviews" tab: which contributors' PRs to surface on the review board, and
/// the reviewer requested by default when opening this project's own PRs.
#[component]
fn ReviewsTab(pid: Uuid) -> Element {
    let state = use_context::<AppState>();
    let Some(project) = state.projects.read().iter().find(|p| p.id == pid).cloned() else {
        return rsx! {};
    };

    // Populate both people lists once on open; the refresh button re-runs them.
    use_hook(move || {
        if state.reviewers.peek().get(&pid).is_none() {
            state.fetch_reviewers(pid);
        }
        if state.pr_authors.peek().get(&pid).is_none() {
            state.fetch_pr_authors(pid);
        }
    });
    let people = state
        .reviewers
        .read()
        .get(&pid)
        .cloned()
        .unwrap_or_default();
    let pr_authors = state
        .pr_authors
        .read()
        .get(&pid)
        .cloned()
        .unwrap_or_default();
    let forge = project.config.effective_forge();
    let identity_label = forge.identity_label();
    let collaborators_label = match forge {
        ForgeKind::GitHub => "Collaborators",
        ForgeKind::AzureDevOps => "Team members",
    };
    let contributors = project.config.review_contributors.clone();
    let track_all = project.config.review_all_contributors;
    let current_reviewer = project.config.reviewer.clone().unwrap_or_default();
    let selected = |l: &String| contributors.iter().any(|c| c.eq_ignore_ascii_case(l));
    // Two groups of suggestions, both minus what's already picked. PR authors
    // lead — they're the answer to "why isn't this contributor listed?" — and a
    // collaborator who also has an open PR is only offered once, up there.
    let author_opts: Vec<String> = pr_authors
        .iter()
        .filter(|l| !selected(l))
        .cloned()
        .collect();
    let collab_opts: Vec<String> = people
        .iter()
        .filter(|l| !selected(l) && !author_opts.iter().any(|a| a.eq_ignore_ascii_case(l)))
        .cloned()
        .collect();
    let mut manual = use_signal(String::new);
    let mut manual_err = use_signal(String::new);
    let mut manual_push = use_push_back(manual.read().clone());

    rsx! {
        CodeHostSection { project: project.clone() }
        div { class: "section",
            div { class: "field-header",
                div { class: "field-title",
                    h3 { "Contributors to review" }
                    InfoIcon { tip: "Usine polls every 5 minutes for these contributors' open PRs you haven't reviewed." }
                }
                button {
                    class: "btn icon",
                    title: "Refresh people",
                    onclick: move |_| {
                        state.fetch_reviewers(pid);
                        state.fetch_pr_authors(pid);
                    },
                    "↻"
                }
            }
            div { class: "field",
                label { class: "adopt-choice",
                    input {
                        r#type: "checkbox",
                        checked: track_all,
                        onchange: {
                            let project = project.clone();
                            move |_| {
                                let mut p = project.clone();
                                p.config.review_all_contributors = !track_all;
                                state.save_project(p);
                                // Turning it on shouldn't mean waiting out the
                                // 5-minute poll before anything shows up.
                                if !track_all {
                                    state.scan_reviews(pid);
                                }
                            }
                        },
                    }
                    "Track every contributor's open PRs"
                }
                div { class: "hint", "Every open PR that isn't yours lands on the review board. Bot PRs are skipped; dismiss anything you don't want." }
            }
            if track_all {
                if !contributors.is_empty() {
                    div { class: "hint", "{contributors.len()} pinned contributor(s) kept for when you turn this off." }
                }
            } else {
                // Selected contributors as removable chips.
                div { class: "chips",
                    if contributors.is_empty() {
                        span { class: "chips-empty", "None selected yet." }
                    }
                    for login in contributors.iter() {
                        {
                            let login = login.clone();
                            let project = project.clone();
                            let login_rm = login.clone();
                            rsx! {
                                span { key: "{login}", class: "chip",
                                    "{login}"
                                    button {
                                        class: "chip-remove",
                                        title: "Remove",
                                        "aria-label": "Remove {login}",
                                        onclick: move |_| {
                                            let mut p = project.clone();
                                            p.config.review_contributors.retain(|l| l != &login_rm);
                                            state.save_project(p);
                                        },
                                        "×"
                                    }
                                }
                            }
                        }
                    }
                }
                Dropdown {
                    class: "add-select".to_string(),
                    value: String::new(),
                    placeholder: if !author_opts.is_empty() || !collab_opts.is_empty() {
                        "+ Add contributor…".to_string()
                    } else if pr_authors.is_empty() && people.is_empty() {
                        // Nothing came back at all — an unauthenticated gh, or
                        // a repo with no open PRs. Don't claim the lists are
                        // exhausted by what's already selected.
                        "No one found — type one below".to_string()
                    } else {
                        "Everyone found is already selected".to_string()
                    },
                    items: {
                        let mut items = Vec::new();
                        if !author_opts.is_empty() {
                            items.push(DropdownItem::group("Open PR authors"));
                            items.extend(author_opts.iter().map(|l| DropdownItem::opt(l.clone(), l.clone())));
                        }
                        if !collab_opts.is_empty() {
                            items.push(DropdownItem::group(collaborators_label));
                            items.extend(collab_opts.iter().map(|l| DropdownItem::opt(l.clone(), l.clone())));
                        }
                        items
                    },
                    on_change: {
                        let project = project.clone();
                        // Every option is a login gh gave us, so this can't fail.
                        move |v: String| { let _ = add_contributor(state, &project, &v); }
                    },
                }
                // Always available, not just when the lists come back empty: a
                // fork contributor may have no open PR right now and is never a
                // collaborator, so there has to be a way to type a login.
                div { class: "add-row",
                    // Uncontrolled (see `ui/textfield.rs`): `submit_manual` clears
                    // the field on success, which only reaches the DOM by
                    // remounting.
                    for g in [manual_push.key()] {
                        input {
                            key: "{g}",
                            r#type: "text",
                            placeholder: "{identity_label}",
                            initial_value: "{manual.peek()}",
                            // The only push-back here is that clear, and it
                            // follows an Enter or a click in this row — so the
                            // remount would drop focus mid-flow, right when the
                            // user is likely adding a second login. Generation 0
                            // is the first mount, which must not steal focus.
                            onmounted: move |e: MountedEvent| {
                                if g > 0 {
                                    spawn(async move {
                                        let _ = e.data().set_focus(true).await;
                                    });
                                }
                            },
                            oninput: move |e: Event<FormData>| {
                                manual_push.typed(&e.value());
                                manual.set(e.value());
                                manual_err.set(String::new());
                            },
                            onkeydown: {
                                let project = project.clone();
                                move |e: Event<KeyboardData>| {
                                    if e.key() == Key::Enter {
                                        submit_manual(state, &project, manual, manual_err);
                                    }
                                }
                            },
                        }
                    }
                    button {
                        class: "btn",
                        onclick: {
                            let project = project.clone();
                            move |_| submit_manual(state, &project, manual, manual_err)
                        },
                        "Add"
                    }
                }
                if manual_err().is_empty() {
                    div { class: "hint",
                        match forge {
                            ForgeKind::GitHub => "Not listed? Type any GitHub login — fork contributors aren't repo collaborators.",
                            ForgeKind::AzureDevOps => "Not listed? Type their Azure DevOps email.",
                        }
                    }
                } else {
                    div { class: "hint error", "{manual_err}" }
                }
            }
        }
        div { class: "section",
            div { class: "field-header",
                div { class: "field-title",
                    h3 { "Default reviewer" }
                    InfoIcon { tip: "Pre-selected as the requested reviewer when opening a PR for this project's cards." }
                }
            }
            if people.is_empty() {
                div { class: "field",
                    input {
                        r#type: "text",
                        placeholder: "{identity_label}",
                        value: "{current_reviewer}",
                        onchange: {
                            let project = project.clone();
                            move |e: Event<FormData>| {
                                let mut p = project.clone();
                                let v = e.value().trim().to_string();
                                p.config.reviewer = if v.is_empty() { None } else { Some(v) };
                                state.save_project(p);
                            }
                        },
                    }
                }
            } else {
                Dropdown {
                    class: "add-select".to_string(),
                    value: current_reviewer.clone(),
                    items: std::iter::once(DropdownItem::opt("", "— no default reviewer —"))
                        .chain(people.iter().map(|l| DropdownItem::opt(l.clone(), l.clone())))
                        .collect::<Vec<_>>(),
                    on_change: {
                        let project = project.clone();
                        move |v: String| {
                            let mut p = project.clone();
                            p.config.reviewer = if v.is_empty() { None } else { Some(v) };
                            state.save_project(p);
                        }
                    },
                }
            }
        }
        div { class: "section",
            div { class: "field-header",
                div { class: "field-title",
                    h3 { "Pull request base" }
                    InfoIcon { tip: "The branch PRs target and card worktrees fork from. Leave blank to auto-detect." }
                }
            }
            div { class: "field",
                input {
                    r#type: "text",
                    placeholder: "auto ({project.config.base_branch})",
                    value: "{project.config.pinned_base_branch.clone().unwrap_or_default()}",
                    onchange: {
                        let project = project.clone();
                        move |e: Event<FormData>| {
                            let mut p = project.clone();
                            let v = e.value().trim().to_string();
                            p.config.pinned_base_branch = if v.is_empty() { None } else { Some(v) };
                            state.save_project(p);
                        }
                    },
                }
                div { class: "hint", "Leave blank to auto-detect (dev → main → master)." }
            }
        }
    }
}

/// Which code host the project's PRs live on: detected from `origin` at every
/// startup, with a pin for a remote detection can't place. Changing it
/// re-reads the people lists, which come from the host.
#[component]
fn CodeHostSection(project: Project) -> Element {
    let state = use_context::<AppState>();
    let pid = project.id;
    let detected = project
        .config
        .detected_forge
        .map(ForgeKind::display_name)
        .unwrap_or("not recognized");
    let pinned = project.config.pinned_forge;
    let value = |k: Option<ForgeKind>| match k {
        None => "auto",
        Some(ForgeKind::GitHub) => "github",
        Some(ForgeKind::AzureDevOps) => "azure_devops",
    };
    rsx! {
        div { class: "section",
            div { class: "field-header",
                div { class: "field-title",
                    h3 { "Code host" }
                    InfoIcon { tip: "Where this project's pull requests live. Detected from the repo's origin remote; pin it if detection can't place your remote." }
                }
            }
            div { class: "field",
                Dropdown {
                    class: "add-select".to_string(),
                    value: value(pinned).to_string(),
                    items: std::iter::once(DropdownItem::opt("auto", format!("Auto-detect (currently {detected})")))
                        .chain(ForgeKind::all().into_iter().map(|k| DropdownItem::opt(value(Some(k)), k.display_name())))
                        .collect::<Vec<_>>(),
                    on_change: {
                        let project = project.clone();
                        move |v: String| {
                            let mut p = project.clone();
                            p.config.pinned_forge = match v.as_str() {
                                "github" => Some(ForgeKind::GitHub),
                                "azure_devops" => Some(ForgeKind::AzureDevOps),
                                _ => None,
                            };
                            state.save_project(p);
                            state.fetch_reviewers(pid);
                            state.fetch_pr_authors(pid);
                        }
                    },
                }
                match project.config.effective_forge() {
                    ForgeKind::GitHub => rsx! {
                        div { class: "hint", "Uses your `gh` CLI login." }
                    },
                    ForgeKind::AzureDevOps => rsx! {
                        div { class: "hint",
                            "Uses a personal access token in {AZURE_DEVOPS_PAT_ENV} (Code: read & write), or the Azure CLI's `az login`."
                        }
                    },
                }
            }
        }
    }
}

/// The "Commands" tab: the commands Usine runs inside a card's worktree over
/// its lifecycle — setup, the validation gate, running the app for preview,
/// and teardown — plus the ports whose URLs the preview surfaces. All are
/// stack-agnostic shell commands; setup/teardown are auto-detected from the
/// repo when left blank.
#[component]
fn CommandsTab(pid: Uuid) -> Element {
    let state = use_context::<AppState>();
    let Some(project) = state.projects.read().iter().find(|p| p.id == pid).cloned() else {
        return rsx! {};
    };
    let run_script = project.config.run_script.clone().unwrap_or_default();
    let validate_script = project.config.validate_script.clone().unwrap_or_default();
    let setup_script = project
        .config
        .worktree_setup_script
        .clone()
        .unwrap_or_default();
    let teardown_script = project
        .config
        .worktree_teardown_script
        .clone()
        .unwrap_or_default();
    // 0 is the stored form of "cleared", which the config reads back as the
    // default — render it blank (the placeholder shows the default) rather than
    // as a `0` the gate never honours.
    let validate_timeout = match project.config.validate_timeout_minutes {
        0 => String::new(),
        n => n.to_string(),
    };
    let screenshot_script = project.config.screenshot_script.clone().unwrap_or_default();

    rsx! {
        div { class: "section",
            div { class: "field-header",
                div { class: "field-title",
                    h3 { "Worktree commands" }
                    InfoIcon { tip: "Commands Usine runs inside a card's isolated worktree — setting it up, validating the work before a PR, and running the app for preview. All run with sh -lc in the worktree." }
                }
            }
            div { class: "field",
                label { "Setup command (optional)" }
                input {
                    r#type: "text",
                    placeholder: "auto-detect setup-worktree.sh",
                    value: "{setup_script}",
                    onchange: {
                        let project = project.clone();
                        move |e: Event<FormData>| {
                            let mut p = project.clone();
                            let v = e.value().trim().to_string();
                            p.config.worktree_setup_script = if v.is_empty() { None } else { Some(v) };
                            state.save_project(p);
                        }
                    },
                }
                div { class: "hint", "Makes a fresh worktree runnable — install deps, isolated DB, per-worktree ports." }
            }
            div { class: "field",
                label { "Validate command (optional)" }
                input {
                    r#type: "text",
                    placeholder: "e.g. make check",
                    value: "{validate_script}",
                    onchange: {
                        let project = project.clone();
                        move |e: Event<FormData>| {
                            let mut p = project.clone();
                            let v = e.value().trim().to_string();
                            p.config.validate_script = if v.is_empty() { None } else { Some(v) };
                            state.save_project(p);
                        }
                    },
                }
                div { class: "hint", "Runs in the card's worktree before a PR is opened, after the setup command. Non-zero exit fails validation and sends the output to the agent to fix." }
            }
            div { class: "field",
                label { "Validate timeout (minutes)" }
                input {
                    class: "port-num",
                    r#type: "number",
                    min: "1",
                    max: "{MAX_VALIDATE_TIMEOUT_MINUTES}",
                    placeholder: "30",
                    value: "{validate_timeout}",
                    onchange: {
                        let project = project.clone();
                        move |e: Event<FormData>| {
                            let v = e.value().trim().to_string();
                            // Blank stores 0, which the config reads back as the
                            // default — that is how the field is reset. Anything
                            // unparseable is ignored and the field snaps back to
                            // the stored value on the next render.
                            let parsed = if v.is_empty() { Some(0) } else { v.parse::<u32>().ok() };
                            if let Some(n) = parsed {
                                let mut p = project.clone();
                                // Typed values bypass the input's max, so clamp.
                                p.config.validate_timeout_minutes = n.min(MAX_VALIDATE_TIMEOUT_MINUTES);
                                state.save_project(p);
                            }
                        }
                    },
                }
                div { class: "hint", "How long setup + validate may take before the card fails as timed out. Raise it for stacks whose first build in a fresh worktree is slow." }
            }
            div { class: "field",
                label { "Run command" }
                input {
                    r#type: "text",
                    placeholder: "e.g. ./run-dev.sh",
                    value: "{run_script}",
                    onchange: {
                        let project = project.clone();
                        move |e: Event<FormData>| {
                            let mut p = project.clone();
                            let v = e.value().trim().to_string();
                            p.config.run_script = if v.is_empty() { None } else { Some(v) };
                            state.save_project(p);
                        }
                    },
                }
                div { class: "hint", "Launches the app in the worktree. Required to enable the “Test app” button." }
            }
            div { class: "field",
                label { class: "adopt-choice",
                    input {
                        r#type: "checkbox",
                        checked: project.config.auto_preview,
                        onchange: {
                            let project = project.clone();
                            move |_| {
                                let mut p = project.clone();
                                p.config.auto_preview = !p.config.auto_preview;
                                state.save_project(p);
                            }
                        },
                    }
                    "Start the app automatically during agent runs"
                }
                div { class: "hint", "When off, the agent can still request the app mid-run when it needs to test in it." }
            }
            div { class: "field",
                label { "Screenshot command (optional)" }
                input {
                    r#type: "text",
                    placeholder: "e.g. ./screenshot.sh {{path}}",
                    value: "{screenshot_script}",
                    onchange: {
                        let project = project.clone();
                        move |e: Event<FormData>| {
                            let mut p = project.clone();
                            let v = e.value().trim().to_string();
                            p.config.screenshot_script = if v.is_empty() { None } else { Some(v) };
                            state.save_project(p);
                        }
                    },
                }
                div { class: "hint", "How the agent captures the running app's window, with {{path}} standing in for the image to write. Only used when no ports are declared below — a windowed app is the case where a screenshot is the only way to see the change." }
            }
            div { class: "field",
                label { "Preview ports" }
                div { class: "port-list",
                    if project.config.preview_ports.is_empty() {
                        div { class: "hint", "No ports yet — add one to get a clickable URL." }
                    }
                    for (i, port) in project.config.preview_ports.iter().enumerate() {
                        {
                            let label = port.label.clone();
                            let base = port.base;
                            let p_label = project.clone();
                            let p_port = project.clone();
                            let p_rm = project.clone();
                            rsx! {
                                div { key: "{i}", class: "port-row",
                                    input {
                                        class: "port-label",
                                        r#type: "text",
                                        placeholder: "label (e.g. app)",
                                        value: "{label}",
                                        onchange: move |e: Event<FormData>| {
                                            let mut p = p_label.clone();
                                            if let Some(pp) = p.config.preview_ports.get_mut(i) {
                                                pp.label = e.value().trim().to_string();
                                                state.save_project(p);
                                            }
                                        },
                                    }
                                    span { class: "port-colon", ":" }
                                    input {
                                        class: "port-num",
                                        r#type: "number",
                                        min: "1",
                                        max: "65535",
                                        placeholder: "3000",
                                        value: "{base}",
                                        onchange: move |e: Event<FormData>| {
                                            // Ignore an unparseable port; the field snaps back to
                                            // the stored value on the next render.
                                            if let Ok(n) = e.value().trim().parse::<u16>() {
                                                let mut p = p_port.clone();
                                                if let Some(pp) = p.config.preview_ports.get_mut(i) {
                                                    pp.base = n;
                                                    state.save_project(p);
                                                }
                                            }
                                        },
                                    }
                                    button {
                                        class: "btn icon port-remove",
                                        title: "Remove port",
                                        "aria-label": "Remove port",
                                        onclick: move |_| {
                                            let mut p = p_rm.clone();
                                            if i < p.config.preview_ports.len() {
                                                p.config.preview_ports.remove(i);
                                                state.save_project(p);
                                            }
                                        },
                                        "×"
                                    }
                                }
                            }
                        }
                    }
                }
                button {
                    class: "btn add-port",
                    onclick: {
                        let project = project.clone();
                        move |_| {
                            let mut p = project.clone();
                            p.config.preview_ports.push(PreviewPort {
                                label: String::new(),
                                base: 3000,
                            });
                            state.save_project(p);
                        }
                    },
                    "+ Add port"
                }
                div { class: "hint", "Each becomes a button opening localhost:(port + the worktree's port offset). The label is only the button text." }
            }
            div { class: "field",
                label { "Teardown command (optional)" }
                input {
                    r#type: "text",
                    placeholder: "auto-detect teardown-worktree.sh",
                    value: "{teardown_script}",
                    onchange: {
                        let project = project.clone();
                        move |e: Event<FormData>| {
                            let mut p = project.clone();
                            let v = e.value().trim().to_string();
                            p.config.worktree_teardown_script = if v.is_empty() { None } else { Some(v) };
                            state.save_project(p);
                        }
                    },
                }
            }
        }
    }
}

/// The "Notifications" tab: mute the project so its cards and PR reviews stop
/// lighting up the dock badge and the sidebar row.
#[component]
fn NotificationsTab(pid: Uuid) -> Element {
    let state = use_context::<AppState>();
    let Some(project) = state.projects.read().iter().find(|p| p.id == pid).cloned() else {
        return rsx! {};
    };

    rsx! {
        div { class: "section",
            div { class: "field-header",
                div { class: "field-title",
                    h3 { "Notifications" }
                }
            }
            div { class: "field",
                label { class: "adopt-choice",
                    input {
                        r#type: "checkbox",
                        checked: project.config.notifications_muted,
                        onchange: {
                            let project = project.clone();
                            move |e: FormEvent| {
                                let mut p = project.clone();
                                p.config.notifications_muted = e.checked();
                                state.save_project(p);
                            }
                        },
                    }
                    "Mute notifications for this project"
                }
                div { class: "hint", "Cards and PR reviews here stop counting toward the dock badge and sidebar badges. Unmute here to restore them." }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_usd;

    #[test]
    fn a_typed_balance_accepts_dollar_signs_and_thousands_separators() {
        assert_eq!(parse_usd("42"), Some(42.0));
        assert_eq!(parse_usd(" $1,234.50 "), Some(1234.5));
        assert_eq!(parse_usd("0.5"), Some(0.5));
        assert_eq!(parse_usd("0"), Some(0.0));
        assert_eq!(parse_usd(""), None);
        assert_eq!(parse_usd("-3"), None);
        assert_eq!(parse_usd("abc"), None);
        assert_eq!(parse_usd("inf"), None);
    }
}

//! Starting-block editing panels: task description, image attachments, and
//! the run configuration form. The title is edited in the panel header
//! (`EditableTitle` in the parent module), which works in every card state.

use std::collections::HashMap;
use std::path::PathBuf;

use base64::Engine as _;
use dioxus::prelude::*;
use usine_core::{Card, CardConfig, CardKind, ExecutorCommand};
use uuid::Uuid;

use crate::state::AppState;
use crate::ui::icons::IconPaperclip;
use crate::ui::sessions::open_file;
use crate::ui::widgets::{
    parse_provider, provider_value, ModelEffortPicker, OptionalModelEffortPicker,
};

#[component]
pub(super) fn EditableTask(card: Card) -> Element {
    let state = use_context::<AppState>();
    let id = card.id;
    // Local copy of the description, saved on blur; it also drives the
    // auto-grow wrapper (`data-replicated-value`).
    let mut desc = use_signal(|| card.description.clone());
    // The last description seen from the store: the mount-time value, then
    // each echo of our own saves and each outside edit (the MCP `update_card`
    // tool can rewrite it while the card sits in the starting block).
    let mut seen = use_signal(|| card.description.clone());
    // Uncontrolled textarea: only a remount pushes an outside edit into it.
    let mut generation = use_signal(|| 0u32);
    // Whether the field has focus, so a remount for an outside edit can hand
    // it back (`refocus`) — never set on the first mount, which must not
    // steal focus.
    let mut focused = use_signal(|| false);
    let mut refocus = use_signal(|| false);
    let incoming = use_memo(use_reactive!(|card| card.description.clone()));
    use_effect(move || {
        let d = incoming();
        if d == *seen.peek() {
            return;
        }
        // No unsaved typing: show the new description. Mid-edit, leave the
        // user's text alone — their blur-save wins (last write wins).
        if *desc.peek() == *seen.peek() {
            desc.set(d.clone());
            refocus.set(*focused.peek());
            generation += 1;
        }
        seen.set(d);
    });
    // Deselecting (or a state change) unmounts this panel before blur can fire,
    // which would silently drop whatever was typed — commit on unmount too.
    // Comparing against the last stored value keeps an untouched field from
    // writing back an older description; a blur-then-unmount double save is
    // idempotent.
    use_drop(move || {
        let d = desc.peek().clone();
        if d != *seen.peek() {
            state.update_card(id, |c| c.description = d);
        }
    });

    rsx! {
        div { class: "section",
            h3 { "Task" }
            div { class: "field",
                label { r#for: "task-desc", "Description" }
                div { class: "grow-wrap", "data-replicated-value": "{desc}",
                    if crate::stress::fix_c() {
                        for g in [generation()] {
                            textarea {
                                key: "{g}",
                                id: "task-desc",
                                // Uncontrolled (see `detail/chat.rs`): a controlled
                                // `value` re-emits a DOM patch a frame after every
                                // keystroke, and a keystroke macOS splits into two
                                // mutations (dead key `^e`, smart quotes) makes the
                                // first patch stale — WebKit then reparks the caret
                                // at the end. So the field is seeded through
                                // `defaultValue`, and an outside edit (MCP
                                // `update_card`) reaches it by bumping `generation`,
                                // which keys — and so remounts — the textarea.
                                initial_value: "{desc.peek()}",
                                placeholder: "What should the agent do? (paste a screenshot to attach it)",
                                oninput: move |e| desc.set(e.value()),
                                onchange: move |e| state.update_card(id, |c| c.description = e.value()),
                                // Paste an image from the clipboard to attach it.
                                onpaste: move |_| attach_from_clipboard(state, id),
                                onfocus: move |_| focused.set(true),
                                onblur: move |_| focused.set(false),
                                onmounted: move |_| {
                                    // A remount under the user's caret (outside
                                    // edit while focused) gives focus back.
                                    if *refocus.peek() {
                                        refocus.set(false);
                                        refocus_at_end("task-desc");
                                    }
                                },
                            }
                        }
                    } else {
                        // The pre-fix rendering, kept only so `USINE_STRESS_CARET`
                        // can show it failing (`USINE_STRESS_NO_FIX_C=1`).
                        textarea {
                            id: "task-desc",
                            value: "{desc}",
                            placeholder: "What should the agent do? (paste a screenshot to attach it)",
                            oninput: move |e| desc.set(e.value()),
                            onchange: move |e| state.update_card(id, |c| c.description = e.value()),
                            onpaste: move |_| attach_from_clipboard(state, id),
                        }
                    }
                }
            }
        }
    }
}

/// Focus field `id` with the caret at the end of its text: how a field
/// remounted under the user's caret (to show an outside edit) gets focus back.
/// The caret goes to the end since the text it sat in was just replaced.
pub(super) fn refocus_at_end(id: &str) {
    dioxus::document::eval(&format!(
        "(function(){{\
           var el = document.getElementById('{id}');\
           if (!el) return;\
           el.focus();\
           var n = el.value.length;\
           el.setSelectionRange(n, n);\
         }})();"
    ));
}

/// Image pastes still being read off the clipboard, counted per card (or
/// session / new-session draft) id. The attach lands after the paste handler
/// returns, so a send made in that window would reach the executor ahead of
/// its `AttachImageBytes` and miss the image: send buttons read
/// [`paste_pending`] and stay disabled until the count drops back to zero (the
/// submit shortcut skips a disabled button, so it is held too).
static PENDING_PASTES: GlobalSignal<HashMap<Uuid, u32>> = Signal::global(HashMap::new);

/// Whether a paste into one of `id`'s fields is still being checked for an
/// image. Reactive: a component reading it re-renders when the read finishes.
pub(crate) fn paste_pending(id: Uuid) -> bool {
    PENDING_PASTES.read().contains_key(&id)
}

fn begin_paste(id: Uuid) {
    *PENDING_PASTES.write().entry(id).or_default() += 1;
}

fn end_paste(id: Uuid) {
    let mut pending = PENDING_PASTES.write();
    if let Some(n) = pending.get_mut(&id) {
        *n -= 1;
        if *n == 0 {
            pending.remove(&id);
        }
    }
}

/// The `onpaste` handler every text field with an attach affordance uses: if
/// the clipboard holds an image, attach it to the card; a text paste is
/// unaffected, since the clipboard read finds no image and the webview's own
/// paste goes ahead untouched.
///
/// The read runs in the background ([`clipboard_image_png_async`]), never in
/// the handler itself: the webview waits on every event handler, so a blocking
/// read would hold the paste and the whole UI until it returned. The task is
/// spawned at the root (`spawn_forever`), not on the pasting component: closing
/// the dialog or switching card mid-read must not drop the pasted image, and
/// the attach only needs the id. While it runs, [`paste_pending`] holds sends.
pub(crate) fn attach_from_clipboard(state: AppState, card_id: Uuid) {
    begin_paste(card_id);
    dioxus::core::spawn_forever(async move {
        if let Some(png) = clipboard_image_png_async().await {
            state.attach_image_bytes(card_id, png, None);
        }
        end_paste(card_id);
    });
}

/// The `onpaste` handler of a field whose text embeds what is pasted (the PR
/// description): attach the clipboard image like [`attach_from_clipboard`],
/// under a chosen id, and insert `![pasted-N](usine-image:<id>)` at the caret
/// of textarea `textarea_id`. Creating the PR swaps the placeholder for the
/// hosted image. The insert dispatches `input`, so the field's draft follows.
/// The clipboard is read in the background, so the placeholder lands at the
/// caret as it stands once the read completes; sends stay held until the
/// insert's `input` has been handled, so the PR body read at send has it.
pub(super) fn paste_image_into(state: AppState, card_id: Uuid, textarea_id: &str) {
    let textarea_id = textarea_id.to_string();
    begin_paste(card_id);
    // Root-spawned like `attach_from_clipboard`; the desktop document (and so
    // `eval`) is provided at the root scope, and the script itself bails when
    // the textarea is gone.
    dioxus::core::spawn_forever(async move {
        if let Some(png) = clipboard_image_png_async().await {
            let id = Uuid::new_v4().to_string()[..8].to_string();
            // The number the executor will give the file, so the alt text
            // matches the chip (a second paste racing the first's echo can
            // repeat it — cosmetic).
            let n = usine_core::infra::paths::next_pasted_number(&state.card_attachments(card_id));
            state.attach_image_bytes(card_id, png, Some(id.clone()));
            // Awaited: the dispatched `input` reaches Rust synchronously inside
            // the script, so once it returns the field's signal has the text.
            let _ = dioxus::document::eval(&format!(
                "var el = document.getElementById('{textarea_id}');\
                 if (!el) return false;\
                 el.focus();\
                 el.setRangeText('![pasted-{n}](usine-image:{id})', el.selectionStart, el.selectionEnd, 'end');\
                 el.dispatchEvent(new Event('input', {{ bubbles: true }}));\
                 return true;"
            ))
            .await;
        }
        end_paste(card_id);
    });
}

/// [`clipboard_image_png`] on a blocking worker thread. On Linux usine is an
/// X11 client, and text copied inside usine is owned by usine's own UI thread:
/// a read made from that thread can't be answered and waits out arboard's 4 s
/// timeout. Off-thread, the UI loop stays free to answer it at once.
async fn clipboard_image_png_async() -> Option<Vec<u8>> {
    tokio::task::spawn_blocking(clipboard_image_png)
        .await
        .ok()
        .flatten()
}

/// Read an image off the OS clipboard and PNG-encode it, if one is present.
/// Returns `None` for a text paste (or when the clipboard has no image), so the
/// caller can try this on every paste — but blocking, so only off the UI
/// thread (see [`clipboard_image_png_async`]). Uses the native clipboard rather
/// than the webview paste payload, which doesn't reliably expose image bytes.
fn clipboard_image_png() -> Option<Vec<u8>> {
    let mut clipboard = arboard::Clipboard::new().ok()?;
    let img = clipboard.get_image().ok()?;
    let buf =
        image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.bytes.into_owned())?;
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(buf)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(png)
}

// ---------------------------------------------------------------------------
// Image attachments
// ---------------------------------------------------------------------------

/// Both providers can see attached images: Claude reads them with its
/// vision-capable Read tool, Codex receives them as `codex exec -i` flags. Non-
/// image files ride as prompt-listed paths either way (Codex's `-i` filter only
/// covers png/jpg/jpeg/gif/webp), which both CLIs read with their shell tools.
#[component]
pub(super) fn Attachments(card_id: Uuid) -> Element {
    let atts_empty = use_context::<AppState>()
        .card_attachments(card_id)
        .is_empty();

    rsx! {
        // Nothing attached: the section IS the button. A heading and a "No files
        // attached." line are two rows of panel telling you what isn't there.
        div { class: "section",
            if !atts_empty {
                h3 { "Attachments" }
            }
            AttachmentChips { card_id }
            AttachButton { card_id }
        }
    }
}

/// The attached files, as removable chips: images preview in-app, other files
/// open in their default app, and a deleted file is greyed out. Renders
/// nothing when the list is empty, so it can sit above a chat box unconditionally.
#[component]
pub(crate) fn AttachmentChips(card_id: Uuid) -> Element {
    let state = use_context::<AppState>();
    let atts = state.card_attachments(card_id);
    // Image chip clicked → preview it in a modal; None when the dialog is closed.
    let mut preview = use_signal(|| None::<PathBuf>);

    if atts.is_empty() {
        return rsx! {};
    }

    rsx! {
        div { class: "chips",
            for path in atts {
                {
                    let key = path.to_string_lossy().into_owned();
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let label = usine_core::infra::paths::attachment_label(&path);
                    let to_remove = path.clone();
                    let exists = path.exists();
                    let is_image = exists && image_mime(&path).is_some();
                    let to_preview = path.clone();
                    let to_open = path.clone();
                    rsx! {
                        span { key: "{key}", class: if exists { "chip" } else { "chip missing" },
                            if !exists {
                                span {
                                    class: "chip-label",
                                    title: "Missing: {path.display()}",
                                    "{label}"
                                }
                            } else if is_image {
                                span {
                                    class: "chip-label clickable",
                                    title: "Preview {name}",
                                    onclick: move |_| preview.set(Some(to_preview.clone())),
                                    "{label}"
                                }
                            } else {
                                span {
                                    class: "chip-label clickable",
                                    title: "Open {name}",
                                    onclick: move |_| open_file(&to_open),
                                    "{label}"
                                }
                            }
                            button {
                                class: "chip-remove",
                                title: "Remove",
                                onclick: move |_| state.detach_image(card_id, to_remove.clone()),
                                "×"
                            }
                        }
                    }
                }
            }
        }
        if let Some(path) = preview() {
            AttachmentPreview { path, on_close: move |_| preview.set(None) }
        }
    }
}

/// The file picker itself. `icon` swaps the labelled panel button for a small
/// paperclip, which is what sits in the corner of the chat box.
#[component]
pub(crate) fn AttachButton(
    card_id: Uuid,
    #[props(default = false)] icon: bool,
    /// Tooltip; defaults to what a card attachment does.
    title: Option<String>,
) -> Element {
    let state = use_context::<AppState>();
    let title = title.unwrap_or_else(|| ATTACH_TITLE.to_string());
    let pick = move |_| {
        spawn(async move {
            if let Some(handles) = rfd::AsyncFileDialog::new().pick_files().await {
                let paths = handles.iter().map(|h| h.path().to_path_buf()).collect();
                state.attach_images(card_id, paths);
            }
        });
    };

    rsx! {
        if icon {
            button {
                class: "attach-btn",
                aria_label: "Attach file",
                title: "{title}",
                onclick: pick,
                IconPaperclip {}
            }
        } else {
            button { class: "btn", title: "{title}", onclick: pick, "Attach file" }
        }
    }
}

/// Attachments are card-scoped and read at launch, so what they ride is the
/// *next* run — not one already going.
const ATTACH_TITLE: &str = "Images go out with the next run — Claude reads them, Codex receives them as -i flags; other files are listed to the agent by path";

/// The mime type for an attachment path, if its extension is a web-renderable
/// image — only those chips open the preview dialog.
pub(crate) fn image_mime(path: &std::path::Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

/// Simple modal previewing an image attachment (named to avoid colliding with
/// the card "preview" concept). Same dismiss/focus behaviour as `ConfirmHost`.
#[component]
pub(crate) fn AttachmentPreview(path: PathBuf, on_close: EventHandler<()>) -> Element {
    let label = usine_core::infra::paths::attachment_label(&path);
    // Attachments live outside any served root, so inline the bytes as a data
    // URL (the same trick as `LOGO_URI`). None = the file could not be read.
    let src = use_memo(use_reactive!(|path| {
        let mime = image_mime(&path)?;
        let bytes = std::fs::read(&path).ok()?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        Some(format!("data:{mime};base64,{b64}"))
    }));

    rsx! {
        div { class: "modal-overlay", onclick: move |_| on_close.call(()),
            div {
                class: "modal image-preview",
                "role": "dialog",
                "aria-modal": "true",
                tabindex: "-1",
                // Don't dismiss when clicking inside the dialog.
                onclick: move |e| e.stop_propagation(),
                // Escape closes the dialog (matches the overlay-click behaviour).
                onkeydown: move |e: KeyboardEvent| {
                    if e.key() == Key::Escape {
                        e.prevent_default();
                        on_close.call(());
                    }
                },
                // Focus the dialog on open so Escape works and focus is trapped here.
                onmounted: move |e: MountedEvent| {
                    spawn(async move {
                        let _ = e.data().set_focus(true).await;
                    });
                },
                h3 { class: "modal-title", "{label}" }
                div { class: "modal-body",
                    if let Some(src) = src() {
                        img { src: "{src}", alt: "{label}" }
                    } else {
                        div { class: "hint", "Could not read {label}." }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Config form
// ---------------------------------------------------------------------------

/// The three ways a card can run, folded from its kind + skip-plan flag. The
/// selector below writes both: `kind` on the card's config, `skip_plan` in its
/// persisted side flag.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Plan first, then implement (the default).
    Design,
    /// Implement straight from the description, no plan phase.
    Direct,
    /// Read-only investigation ending in a conclusion — no code changes.
    Investigate,
}

#[component]
pub(super) fn ConfigForm(card: Card) -> Element {
    let state = use_context::<AppState>();
    let id = card.id;
    let provider = card.config.provider;
    // "Skip plan" mark — persisted, settable only here (before the card starts).
    let mut skip = use_signal(|| state.card_skip_plan(id));
    // Auto self-review toggle — persisted like skip-plan, on by default.
    let mut auto_review = use_signal(|| state.card_auto_review(id));
    let mode = if card.config.kind == CardKind::Investigation {
        Mode::Investigate
    } else if skip() {
        Mode::Direct
    } else {
        Mode::Design
    };
    let start_label = match mode {
        Mode::Design => "Start designing",
        Mode::Direct => "Start implementing",
        Mode::Investigate => "Start investigation",
    };
    let mode_btn = |m: Mode| if mode == m { "btn primary" } else { "btn" };

    rsx! {
        div { class: "section",
            h3 { "Configuration" }
            div { class: "field",
                label { r#for: "config-provider", "Provider" }
                select {
                    id: "config-provider",
                    value: provider_value(provider),
                    onchange: move |e: Event<FormData>| {
                        // Switching provider resets the models to that provider's
                        // defaults so the selectors always show valid options —
                        // but keeps the chosen mode (kind) intact.
                        state.update_card(id, |c| {
                            let kind = c.config.kind;
                            c.config = CardConfig::default_for(parse_provider(&e.value()));
                            c.config.kind = kind;
                        });
                    },
                    option { value: "claude", selected: provider_value(provider) == "claude", "Claude" }
                    option { value: "codex", selected: provider_value(provider) == "codex", "Codex" }
                }
            }
            div { class: "field",
                label { "Mode" }
                div { class: "option-row",
                    button {
                        class: mode_btn(Mode::Design),
                        onclick: move |_| {
                            state.update_card(id, |c| c.config.kind = CardKind::Task);
                            skip.set(false);
                            state.set_card_skip_plan(id, false);
                        },
                        "Design + implement"
                    }
                    button {
                        class: mode_btn(Mode::Direct),
                        onclick: move |_| {
                            state.update_card(id, |c| c.config.kind = CardKind::Task);
                            skip.set(true);
                            state.set_card_skip_plan(id, true);
                        },
                        "Implement directly"
                    }
                    button {
                        class: mode_btn(Mode::Investigate),
                        onclick: move |_| {
                            state.update_card(id, |c| c.config.kind = CardKind::Investigation);
                        },
                        "Investigate only"
                    }
                }
                if mode == Mode::Investigate {
                    div { class: "hint",
                        "Read-only: the agent audits the code and returns a conclusion — no changes, no branch, no PR."
                    }
                }
            }
            if mode != Mode::Investigate {
                // Investigations are read-only: nothing to self-review.
                label { class: "checkbox-row",
                    input {
                        r#type: "checkbox",
                        checked: auto_review(),
                        onchange: move |_| {
                            let v = !auto_review();
                            auto_review.set(v);
                            state.set_card_auto_review(id, v);
                        },
                    }
                    span { "Self-review automatically when the implementation finishes" }
                }
            }
            if mode == Mode::Investigate {
                div { class: "field",
                    label { "Investigate phase" }
                    ModelEffortPicker {
                        provider,
                        spec: card.config.plan.clone(),
                        on_change: move |spec| state.update_card(id, |c| c.config.plan = spec),
                    }
                }
            } else {
                if mode == Mode::Design {
                    div { class: "field",
                        label { "Plan phase" }
                        ModelEffortPicker {
                            provider,
                            spec: card.config.plan.clone(),
                            on_change: move |spec| state.update_card(id, |c| c.config.plan = spec),
                        }
                    }
                }
                div { class: "field",
                    label { "Implement phase" }
                    ModelEffortPicker {
                        provider,
                        spec: card.config.implement.clone(),
                        on_change: move |spec| state.update_card(id, |c| c.config.implement = spec),
                    }
                }
                div { class: "field",
                    label { "Review phase" }
                    OptionalModelEffortPicker {
                        provider,
                        spec: card.config.review.clone(),
                        inherit_label: "Same as implement",
                        on_change: move |spec| state.update_card(id, |c| c.config.review = spec),
                    }
                    div { class: "hint", "Self-review and PR-comment triage." }
                }
            }
            button {
                class: "btn primary",
                // ⌘↩ from the description (a separate section) reaches this
                // through the `submit-scope` wrapper in `detail/mod.rs`.
                "data-submit": "1",
                // A description paste still being checked for an image.
                disabled: paste_pending(id),
                title: format!("{start_label} ({})", crate::ui::shortcuts::submit_hint()),
                onclick: move |_| state.send(ExecutorCommand::Start { card_id: id }),
                "{start_label}"
            }
        }
    }
}

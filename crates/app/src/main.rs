//! Usine desktop app (Dioxus). Thin reactive view over `usine-core`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod keepawake;
mod notify;
mod state;
#[cfg(debug_assertions)]
mod stress;
/// Release stand-in for the debug-only keystroke-drop harness: the fixes it
/// toggles are always on outside a measurement run.
#[cfg(not(debug_assertions))]
mod stress {
    pub fn fix_a() -> bool {
        true
    }
    pub fn fix_c() -> bool {
        true
    }
    pub fn transcript_cap() -> usize {
        500
    }
    pub fn use_stress(_state: crate::state::AppState) {}
    pub fn record_chat_input(_v: &str) {}
}
mod toast;
mod ui;
mod update;

use dioxus::prelude::*;
use futures::StreamExt;

use state::AppState;
use toast::ToastHost;
use ui::{
    AdoptDialogHost, BoardArea, CardMenuHost, ConfirmHost, DbHealthBanner, DetailArea,
    DiffDialogHost, MediaPreviewHost, NewCardHost, NewSessionHost, PanelResizeHost,
    ProjectSettingsModal, SearchHost, SettingsModal, ShortcutHost, Sidebar, UsageBar,
};

const CSS: &str = include_str!("style.css");

/// The in-app logo, embedded as a base64 `image/svg+xml` data URI. `logo.svg` is
/// the single source asset: the dock/taskbar PNG is rasterized from it at build
/// time (see `build.rs`), which adds the white interior disk. In the sidebar the
/// `filter: invert(1)` rule renders this transparent black art as white-on-clear.
pub static LOGO_URI: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(include_str!("../assets/logo.svg"));
    format!("data:image/svg+xml;base64,{b64}")
});

/// The filled icon PNG, rasterized from `logo.svg` by `build.rs` (dock + window
/// icon want raster pixels, not SVG).
const ICON_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/logo_filled.png"));

/// The user-visible app name. Sim/demo windows are labeled so a test instance
/// is never mistaken for the real one — in the window title, and in the macOS
/// Dock via `set_macos_display_name` (Windows/Linux taskbars show the window
/// title).
fn app_display_name() -> &'static str {
    if state::demo_mode() {
        "Usine (test)"
    } else {
        "Usine"
    }
}

fn main() {
    // Before anything can replace the binary on disk (see `update`).
    update::record_exe_path();
    // A relaunch after an update: the old instance still holds the database.
    update::wait_for_previous_instance();
    // Already running: hand off to that instance and exit, rather than open a
    // second window locked out of the database. Before the terminal detach, so
    // a shell sees the hand-off's exit status and nothing is spawned for it.
    #[cfg(all(feature = "mcp", unix))]
    hand_off_to_running_instance();
    // Installed `usine`, launched from a shell: re-exec once into a detached
    // background session so the prompt returns immediately and the window
    // outlives the terminal. No-op in dev/hot-reload builds and on the re-exec'd
    // child — see `detach_from_terminal`.
    detach_from_terminal();

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,usine_core=info,usine=info".into()),
        )
        .try_init();

    // Before the window (and any thread) exists — see the function.
    #[cfg(target_os = "linux")]
    disable_webkit_dmabuf_on_wayland();

    use dioxus::desktop::{Config, WindowBuilder};
    let mut window = WindowBuilder::new().with_title(app_display_name());
    if let Some(icon) = load_window_icon() {
        window = window.with_window_icon(Some(icon));
    }
    // On Wayland, tao gives every window its own stock GTK header bar (light
    // Adwaita, its own buttons), whatever the compositor prefers. Without
    // decorations GTK hides it, and the compositor's frame is all there is.
    // Under X11 the desktop draws the frame, so it stays decorated there.
    #[cfg(target_os = "linux")]
    if gtk_on_wayland() {
        window = window.with_decorations(false);
    }
    // Close requests are confirmed in-app while work is running — see the
    // CloseRequested handler in `App`.
    let cfg = Config::new()
        .with_window(window)
        .with_close_behaviour(dioxus::desktop::WindowCloseBehaviour::WindowStays)
        // Its GDK_BACKEND=x11 leaks into every child; we set the WebKit half
        // ourselves — see `disable_webkit_dmabuf_on_wayland`.
        .with_disable_dma_buf_on_wayland(false)
        // Local files embedded in agent output (`![…](/abs/path.png)`) and
        // attachment previews — only paths the renderer registered.
        .with_asynchronous_custom_protocol(ui::media::SCHEME, ui::media::serve)
        // Remote media embeds go out without a Referer (`<video>` and `<audio>`
        // have no per-element `referrerpolicy`, so it has to be document-wide).
        // The scripts make local videos and audio play on Linux, and define the
        // inline audio player (in that order).
        .with_custom_head(format!(
            "{}{}{}",
            ui::media::REFERRER_META,
            ui::media::MEDIA_FALLBACK,
            ui::media::AUDIO_PLAYER
        ));
    // Dioxus builds a default "Window / Edit" menu bar for every platform. On
    // macOS that lives in the system menu bar and carries the standard
    // Cmd+C/V/Q shortcuts, so it stays — as our copy, whose Quit goes through
    // the running-work check (`app_menu`); on Linux/Windows it is drawn *inside*
    // the window as a GTK/Win32 menu strip above our own chrome, which looks
    // out of place and does nothing the app doesn't already do (the webview
    // handles clipboard keys itself). Drop it there — except in debug builds,
    // where the same menu carries the Help entries for devtools and float on
    // top.
    #[cfg(all(not(target_os = "macos"), not(debug_assertions)))]
    let cfg = cfg.with_menu(None);
    #[cfg(target_os = "macos")]
    let cfg = cfg.with_menu(Some(app_menu()));
    dioxus::LaunchBuilder::desktop().with_cfg(cfg).launch(App);
}

/// Menu id of our Quit item (macOS), handled in `App`.
#[cfg(target_os = "macos")]
const QUIT_MENU_ID: &str = "usine-quit";

/// Dioxus's default macOS menu bar (`menubar.rs` in dioxus-desktop 0.7.9, which
/// keeps it private), with the predefined Quit — which sends AppKit's
/// `terminate:` straight past the app — swapped for a plain Cmd+Q item that goes
/// through `request_quit`. The Help ids are Dioxus's own, so it still handles
/// them.
#[cfg(target_os = "macos")]
fn app_menu() -> dioxus::desktop::muda::Menu {
    use dioxus::desktop::muda::accelerator::{Accelerator, Code, Modifiers};
    use dioxus::desktop::muda::{Menu, MenuItem, PredefinedMenuItem, Submenu};

    let menu = Menu::new();
    let quit = MenuItem::with_id(
        QUIT_MENU_ID,
        format!("Quit {}", app_display_name()),
        true,
        Some(Accelerator::new(Some(Modifiers::SUPER), Code::KeyQ)),
    );
    let window_menu = Submenu::new("Window", true);
    window_menu
        .append_items(&[
            &PredefinedMenuItem::fullscreen(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::hide(None),
            &PredefinedMenuItem::hide_others(None),
            &PredefinedMenuItem::show_all(None),
            &PredefinedMenuItem::maximize(None),
            &PredefinedMenuItem::minimize(None),
            &PredefinedMenuItem::close_window(None),
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .unwrap();

    let edit_menu = Submenu::new("Edit", true);
    edit_menu
        .append_items(&[
            &PredefinedMenuItem::undo(None),
            &PredefinedMenuItem::redo(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::cut(None),
            &PredefinedMenuItem::copy(None),
            &PredefinedMenuItem::paste(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::select_all(None),
        ])
        .unwrap();

    menu.append_items(&[&window_menu, &edit_menu]).unwrap();

    if cfg!(debug_assertions) {
        let help_menu = Submenu::new("Help", true);
        help_menu
            .append_items(&[
                &MenuItem::with_id(
                    "dioxus-toggle-dev-tools",
                    "Toggle Developer Tools",
                    true,
                    None,
                ),
                &MenuItem::with_id(
                    "dioxus-float-top",
                    "Float on Top (dev mode only)",
                    true,
                    None,
                ),
            ])
            .unwrap();
        _ = menu.append_items(&[&help_menu]);
        help_menu.set_as_help_menu_for_nsapp();
    }
    window_menu.set_as_windows_menu_for_nsapp();

    menu
}

/// Close/quit request from the window or the Quit menu item: quit at once when
/// nothing would be interrupted, otherwise ask first (`ConfirmAction::Quit`).
/// Asking again while the dialog is open just re-raises the same dialog.
fn request_quit(state: AppState, window: &dioxus::desktop::DesktopContext) {
    let titles = state.active_work();
    if titles.is_empty() {
        quit_app(&state.executor_handle(), window);
        return;
    }
    const SHOWN: usize = 5;
    let n = titles.len();
    let mut list: Vec<String> = titles
        .iter()
        .take(SHOWN)
        .map(|t| format!("• {t}"))
        .collect();
    if n > SHOWN {
        list.push(format!("…and {} more", n - SHOWN));
    }
    let what = if n == 1 { "item is" } else { "items are" };
    // The dialog lives inside the window: bring it back, or a Cmd+Q on a
    // minimized/hidden window would look like it did nothing.
    raise_window(window);
    ui::request_quit_confirm(ui::ConfirmRequest {
        title: "Quit Usine?".into(),
        message: format!(
            "{n} {what} still in progress:\n{}\n\nQuitting stops them; affected cards come back as interrupted with Resume.",
            list.join("\n")
        ),
        confirm_label: "Quit anyway".into(),
        danger: true,
        action: ui::ConfirmAction::Quit,
    });
}

/// Bring the window back from wherever it is — minimized, hidden, behind
/// other windows — and give it focus.
pub(crate) fn raise_window(window: &dioxus::desktop::DesktopContext) {
    window.set_minimized(false);
    window.set_visible(true);
    window.set_focus();
    // On Linux the calls above don't bring back a minimized window. Under X11,
    // GDK still counts an iconified window as mapped, so its un-minimize sends
    // no map request and leaves the rest to the window manager (COSMIC ignores
    // it), and tao drops `set_focus` while it believes the window is minimized.
    // GTK's own `present` asks the window manager to activate the window
    // (`_NET_ACTIVE_WINDOW`), which un-minimizes and focuses it in one go.
    #[cfg(target_os = "linux")]
    {
        use dioxus::desktop::tao::platform::unix::WindowExtUnix;
        use gtk::prelude::GtkWindowExt;
        window.window.gtk_window().present();
    }
}

/// The value of `--<name> <ref>` (or `--<name>=<ref>`) on the command line.
/// Used for `--card` and `--session`: an id, an id prefix, or an exact title,
/// resolved by the running instance.
#[cfg(all(feature = "mcp", unix))]
fn ref_arg(name: &str) -> Option<String> {
    let flag = format!("--{name}");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == flag {
            return args.next();
        }
        if let Some(value) = arg.strip_prefix(&flag).and_then(|r| r.strip_prefix('=')) {
            return Some(value.to_string());
        }
    }
    None
}

/// If an instance already serves this data dir's socket, ask it to come to the
/// front (with `--card`'s card or `--session`'s session open) and exit: 0 once
/// it has taken the request, 1 when it refused it (an unknown card, say), with
/// its reason on stderr. When nothing answers, return and let the app start as
/// usual — `--card`/`--session` then have no running board to point into and
/// are ignored.
#[cfg(all(feature = "mcp", unix))]
fn hand_off_to_running_instance() {
    use usine_core::mcp::{hand_off, socket_path, HandOff, Open};
    let card = ref_arg("card");
    let session = ref_arg("session");
    let open = match (&card, &session) {
        (Some(card), _) => Some(Open::Card(card)),
        (None, Some(session)) => Some(Open::Session(session)),
        (None, None) => None,
    };
    match hand_off(&socket_path(state::demo_mode()), open) {
        HandOff::NoInstance => {}
        HandOff::Shown => std::process::exit(0),
        HandOff::Refused(message) => {
            eprintln!("usine: the running instance refused: {message}");
            std::process::exit(1);
        }
    }
}

/// Reap previews/validation, then really close the window — which exits the
/// app, as it's the last one.
pub(crate) fn quit_app(
    exec: &usine_core::ExecutorHandle,
    window: &dioxus::desktop::DesktopContext,
) {
    use dioxus::desktop::WindowCloseBehaviour;
    // Queued ahead of the reaping below, which gives the executor time to
    // write it — but nothing waits for it.
    ui::drafts::save_now(exec);
    keepawake::release_now();
    exec.shutdown();
    window.set_close_behavior(WindowCloseBehaviour::WindowCloses);
    window.close();
}

/// Make the installed `usine` command act like a detached GUI launcher: when run
/// from a shell it re-execs itself into a fresh session with stdio sent to
/// `/dev/null`, then the original process exits so the prompt returns at once and
/// closing the terminal won't take the app down with it.
///
/// - Only the release binary detaches; debug builds (`cargo run`, `dx serve`)
///   stay in the foreground so hot-reload and live logs keep working.
/// - The re-exec'd child sets `USINE_DETACHED=1` so it skips straight to the app.
/// - `USINE_NO_DETACH=1` forces the foreground (e.g. to watch logs live).
/// - Windows needs nothing here: the `windows_subsystem = "windows"` attribute
///   already makes a GUI-subsystem binary hand control back to the shell at once.
#[cfg(unix)]
fn detach_from_terminal() {
    if cfg!(debug_assertions)
        || std::env::var_os("USINE_DETACHED").is_some()
        || std::env::var_os("USINE_NO_DETACH").is_some()
    {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if spawn_detached(&exe, &[("USINE_DETACHED", "1")]).is_ok() {
        std::process::exit(0);
    }
    // Spawn failed — fall through and just run in the foreground.
}

/// Start `exe` with this process's arguments and environment plus `env`, stdio
/// sent to `/dev/null`, in a new session (Unix) so it has no controlling
/// terminal and survives this process and its shell exiting. Shared by the
/// terminal detach above and the post-update relaunch (`update.rs`).
pub(crate) fn spawn_detached(
    exe: &std::path::Path,
    env: &[(&str, &str)],
) -> std::io::Result<std::process::Child> {
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(exe);
    cmd.args(std::env::args_os().skip(1))
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Start a new session in the child (after fork, before exec).
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
}

#[cfg(not(unix))]
fn detach_from_terminal() {}

/// What dioxus-desktop's `disable_dma_buf_on_wayland` does, minus its
/// `GDK_BACKEND=x11`. Dioxus sets that after GTK has started, so it never moved
/// our own window to X11 — it only leaked into children: previews of Usine
/// itself (and any GUI an agent launched) opened under XWayland, where the
/// compositor applies no HiDPI scaling, so their UI came out tiny.
#[cfg(target_os = "linux")]
fn disable_webkit_dmabuf_on_wayland() {
    if std::path::Path::new("/dev/dri").exists()
        && std::env::var("XDG_SESSION_TYPE").unwrap_or_default() == "wayland"
    {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }
}

/// Whether GTK will open its windows on Wayland: GDK_BACKEND unset or
/// naming wayland first, and a Wayland display to open.
#[cfg(target_os = "linux")]
fn gtk_on_wayland() -> bool {
    let backend = std::env::var("GDK_BACKEND").unwrap_or_default();
    let wayland_first =
        backend.is_empty() || backend == "*" || backend.split(',').next() == Some("wayland");
    wayland_first && std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Decode the embedded filled logo into a taskbar/window icon (Windows/Linux;
/// macOS ignores the window icon — the dock icon is set separately at startup).
fn load_window_icon() -> Option<dioxus::desktop::tao::window::Icon> {
    let img = image::load_from_memory(ICON_PNG)
        .ok()?
        .resize_exact(256, 256, image::imageops::FilterType::Lanczos3)
        .into_rgba8();
    let (w, h) = (img.width(), img.height());
    dioxus::desktop::tao::window::Icon::from_rgba(img.into_raw(), w, h).ok()
}

/// Set the macOS dock icon at runtime to the filled logo (the window icon is
/// ignored there, and we aren't shipping a `.app` bundle).
#[cfg(target_os = "macos")]
fn set_macos_dock_icon() {
    use objc2::{AllocAnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let data = NSData::with_bytes(ICON_PNG);
    let image = NSImage::initWithData(NSImage::alloc(), &data);
    if let Some(image) = image {
        let app = NSApplication::sharedApplication(mtm);
        unsafe { app.setApplicationIconImage(Some(&image)) };
    }
}

/// Rename the running process in the macOS Dock / Cmd+Tab switcher. We don't
/// ship a `.app` bundle, so the Dock name comes from the LaunchServices
/// registration and the only way to change it at runtime is the private
/// LaunchServices SPI (the same one Chromium and the JDK use). Every symbol is
/// resolved via `dlsym` and null-checked, so on a macOS that drops the SPI this
/// silently does nothing and only the window title carries the label.
///
/// Returns whether the rename call succeeded. The process has to be registered
/// with LaunchServices first, and that checkin can lag window creation by a
/// while on a cold debug start — so the caller retries until this reports
/// success.
#[cfg(target_os = "macos")]
fn set_macos_display_name(name: &str) -> bool {
    use std::ffi::{c_int, c_void, CStr};

    type LSGetCurrentApplicationASN = unsafe extern "C" fn() -> *const c_void;
    type LSSetApplicationInformationItem = unsafe extern "C" fn(
        c_int,
        *const c_void,
        *const c_void,
        *const c_void,
        *mut *const c_void,
    ) -> c_int;

    unsafe {
        let handle = libc::dlopen(
            c"/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/LaunchServices".as_ptr(),
            libc::RTLD_LAZY,
        );
        if handle.is_null() {
            return false;
        }
        let sym = |name: &CStr| libc::dlsym(handle, name.as_ptr());
        let get_asn = sym(c"_LSGetCurrentApplicationASN");
        let set_item = sym(c"_LSSetApplicationInformationItem");
        // A `CFStringRef const` global — dlsym gives its address, so deref once.
        let display_name_key = sym(c"_kLSDisplayNameKey") as *const *const c_void;
        if get_asn.is_null() || set_item.is_null() || display_name_key.is_null() {
            return false;
        }
        let get_asn: LSGetCurrentApplicationASN = std::mem::transmute(get_asn);
        let set_item: LSSetApplicationInformationItem = std::mem::transmute(set_item);

        // The ASN and the dereferenced key come from the SPI too — treat them
        // as just as untrustworthy as the symbols themselves. A null ASN also
        // means "not checked in with LaunchServices yet", i.e. retry later.
        let asn = get_asn();
        let key = *display_name_key;
        if asn.is_null() || key.is_null() {
            return false;
        }

        // NSString is toll-free bridged to CFString, so its pointer passes
        // straight through as the CFStringRef value.
        let ns_name = objc2_foundation::NSString::from_str(name);
        let name_ptr: *const c_void = (&raw const *ns_name).cast();
        const K_LS_DEFAULT_SESSION_ID: c_int = -2;
        set_item(
            K_LS_DEFAULT_SESSION_ID,
            asn,
            key,
            name_ptr,
            std::ptr::null_mut(),
        ) == 0
    }
}

/// Reflect the number of cards waiting on the user as the macOS dock badge —
/// the little red circle. Reactive: re-runs whenever the card list changes and
/// clears the badge when nothing needs attention. Projects whose
/// notifications are muted are left out. Uses tao's
/// [`WindowExtMacOS::set_badge_label`] (cross-platform tao has no single badge
/// API — it's `set_badge_label` on macOS, `set_badge_count` on Unix — so this
/// is macOS-only for now). AppKit requires the main thread, which is where
/// Dioxus runs effects.
#[cfg(target_os = "macos")]
fn use_dock_badge(state: AppState) {
    use dioxus::desktop::tao::platform::macos::WindowExtMacOS;
    let window = dioxus::desktop::window();
    use_effect(move || {
        // PRs waiting on the user's review count toward the badge too; muted
        // projects count toward neither.
        let count = state.card_attention_count()
            + state.review_attention_count()
            + state.session_attention_count();
        window
            .window
            .set_badge_label((count > 0).then(|| count.to_string()));
    });
}

#[component]
fn App() -> Element {
    use dioxus::desktop::{tao::event::Event, use_wry_event_handler, WindowEvent};

    let state = use_context_provider(AppState::init);

    #[cfg(target_os = "macos")]
    use_hook(set_macos_dock_icon);

    // Label the Dock / Cmd+Tab entry of a sim window. LaunchServices checkin
    // can lag well behind the first render, and a rename attempted before it
    // is silently lost — so keep retrying until one sticks.
    #[cfg(target_os = "macos")]
    use_future(|| async {
        if !state::demo_mode() {
            return;
        }
        for _ in 0..60 {
            if set_macos_display_name(app_display_name()) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });

    // Show a dock badge whenever cards are waiting on the user.
    #[cfg(target_os = "macos")]
    use_dock_badge(state);

    // Reap running previews as the app closes. Previews run in their own process
    // groups (so a preview's whole tree can be reaped), which also detaches them
    // from the app's group — without this they outlive the app, holding ports and
    // docker infra with no handle left to stop them.
    //
    // Closing is gated: the window starts as `WindowStays`, so a close request
    // (red button, Cmd+W, Alt+F4) never closes it by itself. `request_quit`
    // closes at once when nothing is active, and otherwise asks first — previews
    // are only reaped once the user actually quits. macOS Cmd+Q skips
    // CloseRequested, so our own menu routes it here too (see `app_menu`).
    // LoopDestroyed stays as the safety net for exits we can't intercept (Dock
    // Quit, logout); it only uses an owned handle, never reading a signal while
    // the runtime is tearing down.
    let exec = state.executor_handle();
    let window = dioxus::desktop::window();
    use_wry_event_handler(move |event, _| match event {
        Event::LoopDestroyed => {
            keepawake::release_now();
            exec.shutdown();
        }
        Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } => request_quit(state, &window),
        // Tracked so a session ending in plain sight neither notifies nor
        // stays unread.
        Event::WindowEvent {
            event: WindowEvent::Focused(focused),
            ..
        } => state.set_window_focused(*focused),
        _ => {}
    });
    #[cfg(target_os = "macos")]
    {
        let window = dioxus::desktop::window();
        dioxus::desktop::use_muda_event_handler(move |event| {
            if event.id() == QUIT_MENU_ID {
                request_quit(state, &window);
            }
        });
    }

    // Persist unsent drafts as typing pauses.
    ui::drafts::use_autosave(state);

    // Keep the relative "… ago" stamps current.
    ui::time::use_clock();

    // Hold off sleep (lid close included, on Linux) while agents run on AC.
    keepawake::use_keep_awake(state);

    // Debug-only keystroke-drop harness (inert unless `USINE_STRESS=1`).
    stress::use_stress(state);

    // Drain executor events into signals — the single reduce point.
    use_future(move || async move {
        if let Some(mut rx) = state.take_event_rx() {
            while let Some(evt) = rx.next().await {
                state.apply_event(evt);
            }
        }
    });

    rsx! {
        style { dangerous_inner_html: CSS }
        // After the base sheet: emits the `:root` width overrides and owns the
        // panel drag listener.
        PanelResizeHost {}
        div { class: "app-shell",
            DbHealthBanner {}
            div { class: "app",
                Sidebar {}
                BoardArea {}
                DetailArea {}
            }
            UsageBar {}
        }
        ToastHost {}
        SearchHost {}
        ShortcutHost {}
        CardMenuHost {}
        ConfirmHost {}
        MediaPreviewHost {}
        AdoptDialogHost {}
        NewCardHost {}
        NewSessionHost {}
        DiffDialogHost {}
        SettingsModal {}
        ProjectSettingsModal {}
    }
}

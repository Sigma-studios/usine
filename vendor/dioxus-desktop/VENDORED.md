# Vendored `dioxus-desktop`

Upstream: `dioxus-desktop` **0.7.9** from crates.io, copied verbatim (the
published package, so `Cargo.toml` is the normalized manifest) and wired in via
`[patch.crates-io]` in the workspace `Cargo.toml`. The version number is kept so
`Cargo.lock` keeps resolving. Files the build never reads were left out: the
package's own `Cargo.lock`, `Cargo.toml.orig`, `headless_tests/` (and their
`[[test]]` entries in `Cargo.toml`), `.vscode/`, `tsconfig.json` and the
architecture diagram.

## Why

Usine warns before closing while agent runs are in progress. Upstream
`WindowCloseBehaviour` can only hide or close a window on a close request; there
is no way to keep the window open and let the app decide. Hiding is not an
option: on macOS a hidden fullscreen window leaves its Space.

Upstream also serves the page without declaring its encoding, so the webview
falls back to Windows-1252 and garbles any non-ASCII text in a script added
through `with_custom_head` (`…` became `â€¦` in the audio player). The page is
declared as UTF-8 here, in both templates and in the response header.

## Diff against upstream

```diff
--- src/config.rs
+++ src/config.rs
@@ pub enum WindowCloseBehaviour {
     /// Window will close
     WindowCloses,
+
+    /// Close requests are ignored: the window stays open and the app decides
+    /// what to do (e.g. confirm, then switch to `WindowCloses` and close).
+    /// Usine addition — see `VENDORED.md`.
+    WindowStays,
 }
--- src/app.rs
+++ src/app.rs
@@ pub fn handle_close_requested(&mut self, id: WindowId) {
+            // The app handles the request itself (Usine addition — see VENDORED.md)
+            WindowCloseBehaviour::WindowStays => {}
+
             // If the window is set to close, we can remove it from the list of webviews
--- src/assets/prod.index.html
+++ src/assets/prod.index.html
--- src/assets/dev.index.html
+++ src/assets/dev.index.html
@@ both templates
     <head>
+        <meta charset="utf-8">
         <title>Dioxus app</title>
--- src/protocol.rs
+++ src/protocol.rs
@@ fn index_request(
-        .header("Content-Type", "text/html")
+        .header("Content-Type", "text/html; charset=utf-8")
```

## Dropping it

Once upstream ships an equivalent variant, delete `vendor/`, the
`[patch.crates-io]` entry and the `exclude` in the workspace `Cargo.toml`, and
rename the variant in `crates/app/src/main.rs` / `ui/confirm.rs` if needed.

That also drops the charset. Unless upstream declares one by then, keep it
another way, such as a `with_custom_index` page that starts its `<head>` with
`<meta charset="utf-8">`. The test `the_page_declares_utf8_first` in
`crates/app/src/ui/media.rs` reads the vendored templates and has to follow.

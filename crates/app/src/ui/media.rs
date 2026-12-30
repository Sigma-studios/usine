//! Media embeds: agents write `![caption](target)` and the reader sees a small
//! thumbnail; clicking it opens a lightbox (the same one attachment chips use).
//! Audio gets a player in place instead ([`AUDIO_PLAYER`]), which loads nothing
//! until Play is pressed.
//!
//! Local files reach the webview through the `usine-media://` protocol, which
//! only serves paths this module registered while rendering — the page can't
//! ask for an arbitrary file. Remote `http(s)` media is loaded by the webview
//! directly, without a referrer: the document sets `<meta name="referrer"
//! content="no-referrer">` ([`REFERRER_META`], installed in `main.rs`), which
//! also covers `<video>` and `<audio>` — they have no `referrerpolicy` attribute
//! of their own.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use dioxus::desktop::wry::http::{header, Request, Response, StatusCode};
use dioxus::desktop::wry::{RequestAsyncResponder, WebViewId};
use dioxus::prelude::*;

use crate::ui::sessions::{expand_tilde, home_dir, open_file, open_url, reveal};

/// The custom protocol name (registered in `main.rs`).
pub(crate) const SCHEME: &str = "usine-media";

/// What a media file is, with the mime type to serve it as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaKind {
    Image(&'static str),
    Video(&'static str),
    Audio(&'static str),
}

impl MediaKind {
    pub(crate) fn mime(self) -> &'static str {
        match self {
            MediaKind::Image(m) | MediaKind::Video(m) | MediaKind::Audio(m) => m,
        }
    }
}

/// The media kind for a file name or URL, by extension. A URL's query and
/// fragment are ignored.
pub(crate) fn media_kind(name: &str) -> Option<MediaKind> {
    let name = name.split(['?', '#']).next().unwrap_or(name);
    let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let (_, ext) = file.rsplit_once('.')?;
    Some(match ext.to_ascii_lowercase().as_str() {
        "png" => MediaKind::Image("image/png"),
        "jpg" | "jpeg" => MediaKind::Image("image/jpeg"),
        "gif" => MediaKind::Image("image/gif"),
        "webp" => MediaKind::Image("image/webp"),
        "bmp" => MediaKind::Image("image/bmp"),
        "svg" => MediaKind::Image("image/svg+xml"),
        "mp4" | "m4v" => MediaKind::Video("video/mp4"),
        "webm" => MediaKind::Video("video/webm"),
        "mov" => MediaKind::Video("video/quicktime"),
        "ogv" => MediaKind::Video("video/ogg"),
        "mp3" => MediaKind::Audio("audio/mpeg"),
        "wav" => MediaKind::Audio("audio/wav"),
        "ogg" | "oga" | "opus" => MediaKind::Audio("audio/ogg"),
        "m4a" => MediaKind::Audio("audio/mp4"),
        "aac" => MediaKind::Audio("audio/aac"),
        "flac" => MediaKind::Audio("audio/flac"),
        "weba" => MediaKind::Audio("audio/webm"),
        _ => return None,
    })
}

/// [`media_kind`] for a path.
pub(crate) fn path_media_kind(path: &Path) -> Option<MediaKind> {
    media_kind(&path.to_string_lossy())
}

/// Where an embed points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MediaSource {
    Local(PathBuf),
    Remote(String),
}

/// Resolve an embed target. Relative paths have no reliable base (the prompt
/// asks for absolute ones) and other schemes have nothing to load: `None`.
pub(crate) fn resolve_target(target: &str) -> Option<MediaSource> {
    let t = target.trim();
    if t.starts_with("http://") || t.starts_with("https://") {
        return Some(MediaSource::Remote(t.to_string()));
    }
    if let Some(rest) = t.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode(rest)?;
        // `file:///C:/x` on Windows.
        let decoded = match decoded.strip_prefix('/') {
            Some(win) if cfg!(windows) && win.as_bytes().get(1) == Some(&b':') => win.to_string(),
            _ => decoded,
        };
        let path = PathBuf::from(decoded);
        return path.is_absolute().then_some(MediaSource::Local(path));
    }
    if t == "~" || t.starts_with("~/") {
        let path = expand_tilde(t, home_dir().as_deref());
        return path.is_absolute().then_some(MediaSource::Local(path));
    }
    let path = PathBuf::from(t);
    path.is_absolute().then_some(MediaSource::Local(path))
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// One thing the lightbox can show.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MediaItem {
    pub source: MediaSource,
    pub kind: MediaKind,
    /// The caption; may be empty.
    pub alt: String,
}

impl MediaItem {
    /// A local file, when its extension is one we can show.
    pub(crate) fn local(path: PathBuf, alt: String) -> Option<Self> {
        let kind = path_media_kind(&path)?;
        Some(MediaItem {
            source: MediaSource::Local(path),
            kind,
            alt,
        })
    }

    /// The embed for `![alt](target)`. A remote URL without a known extension
    /// (`…/image?id=3`) is taken for an image — the author asked for an embed,
    /// and a wrong guess falls back to a link when it fails to load.
    pub(crate) fn from_embed(alt: &str, target: &str) -> Option<Self> {
        match resolve_target(target)? {
            MediaSource::Local(path) => Self::local(path, alt.to_string()),
            MediaSource::Remote(url) => Some(MediaItem {
                kind: media_kind(&url).unwrap_or(MediaKind::Image("")),
                source: MediaSource::Remote(url),
                alt: alt.to_string(),
            }),
        }
    }

    /// The `src` the webview loads, or `None` for a local file that's gone.
    fn src(&self) -> Option<String> {
        match &self.source {
            MediaSource::Remote(url) => Some(url.clone()),
            MediaSource::Local(path) => {
                let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_millis());
                Some(media_url(path, mtime))
            }
        }
    }

    fn is_video(&self) -> bool {
        matches!(self.kind, MediaKind::Video(_))
    }

    fn is_audio(&self) -> bool {
        matches!(self.kind, MediaKind::Audio(_))
    }

    /// Caption for the header: the alt, else the file name / URL.
    fn title(&self) -> String {
        if !self.alt.trim().is_empty() {
            return self.alt.clone();
        }
        match &self.source {
            MediaSource::Local(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string()),
            MediaSource::Remote(u) => u.clone(),
        }
    }

    fn location(&self) -> String {
        match &self.source {
            MediaSource::Local(p) => p.display().to_string(),
            MediaSource::Remote(u) => u.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Local file registry + URLs
// ---------------------------------------------------------------------------

/// Served file name (`<hash>.<ext>`) → the path it stands for. Only paths the
/// renderer chose to show ever get in.
static REGISTRY: LazyLock<Mutex<HashMap<String, PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn token_for(path: &Path) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    format!("{:016x}.{ext}", h.finish())
}

/// Register `path` and return its `usine-media` URL. `version` (the mtime) is
/// a cache-buster, so a screenshot re-taken at the same path refreshes.
pub(crate) fn media_url(path: &Path, version: u128) -> String {
    let token = token_for(path);
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(token.clone(), path.to_path_buf());
    format!("{}{token}?v={version}", base_url())
}

/// Mirrors how wry exposes a custom scheme on each platform (see `BASE_URI`
/// in `vendor/dioxus-desktop/src/protocol.rs`).
fn base_url() -> String {
    if cfg!(target_os = "windows") {
        format!("http://{SCHEME}.localhost/")
    } else {
        format!("{SCHEME}://localhost/")
    }
}

fn lookup(token: &str) -> Option<PathBuf> {
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(token)
        .cloned()
}

// ---------------------------------------------------------------------------
// The protocol handler
// ---------------------------------------------------------------------------

/// Installed as the webview document's custom head: remote embeds (images
/// *and* players) are fetched without a `Referer`.
pub const REFERRER_META: &str = r#"<meta name="referrer" content="no-referrer">"#;

/// WebKitGTK hands media to GStreamer only for a fixed set of protocols, so a
/// `<video>` or `<audio>` refuses `usine-media://` outright, while `fetch` and
/// `<img>` accept it. When a local one fails to load, fetch it and play it from
/// a data URL instead (not a blob one: WebKitGTK 2.54 fails to demux those about
/// half the time). Capturing on the document runs before the element's own
/// `onerror`, which only hears about it if this fails too. By then the reason is
/// in `window.usineMediaErrors`, by `src` — see [`media_error`].
///
/// It also frees the players that leave the page. `window.usineReleaseMedia`
/// does that without freezing the window on one whose audio stream is stuck.
pub const MEDIA_FALLBACK: &str = r##"<script>
(() => {
  const reasons = (window.usineMediaErrors = {});
  const originals = new WeakMap();
  const refused = {
    404: "the file is gone or can't be read",
    413: "it is over 100 MB, too big to play here",
  };
  const mediaError = (media, local) => {
    const { code, message } = media.error || {};
    const reason =
      code === 2 ? "loading it was interrupted"
      : code === 3 ? "it is damaged, or its codec can't be decoded here"
      : local ? "it is damaged, or its format isn't supported here"
      : "it couldn't be downloaded, or its format isn't supported here";
    return message ? `${reason} (${message})` : reason;
  };
  // A thumbnail with a sound track opens an audio stream, muted or not. When
  // the output fails to wake up for it, that stream and the lightbox's wait
  // forever. So hide the sound tracks of an MP4: relabel their boxes `free`,
  // which players skip. Other formats keep theirs.
  const dropSound = (view, at, end) => {
    const type = (i) => String.fromCharCode(...[4, 5, 6, 7].map((k) => view.getUint8(i + k)));
    let sound = false;
    while (at + 8 <= end) {
      let size = view.getUint32(at);
      let head = 8;
      if (size === 1 && at + 16 <= end) {
        size = Number(view.getBigUint64(at + 8));
        head = 16;
      } else if (size === 0) size = end - at;
      if (size < head || at + size > end) break;
      const name = type(at);
      if (name === "moov" || name === "mdia") sound = dropSound(view, at + head, at + size) || sound;
      else if (name === "trak" && dropSound(view, at + head, at + size)) view.setUint32(at + 4, 0x66726565);
      else if (name === "hdlr" && size >= head + 12) sound = type(at + head + 4) === "soun" || sound;
      at += size;
    }
    return sound;
  };
  // WebKit destroys a player on the main thread, which waits for an audio stream
  // that is still opening. When the output fails to wake up that takes 30 s, with
  // the window frozen. So a player let go while opening is parked: kept in the
  // page, hidden, until it has loaded or failed. No timeout, as tearing it down
  // early is the freeze.
  const parked = (media) => media instanceof HTMLMediaElement && "parked" in media.dataset;
  // No `pause()` first: on a video drawing a frame, it and the drawing thread can
  // wait for each other. `load()` stops playback without that.
  const tearDown = (media) => {
    media.removeAttribute("src");
    media.load();
    media.remove();
  };
  // The app must not hear of a parked player: Dioxus may have given its id to
  // another element, which would get the event.
  const settle = (e) => {
    if (!parked(e.target)) return;
    e.stopImmediatePropagation();
    tearDown(e.target);
  };
  // The players that have loaded, so whose stream is open. Not `networkState`:
  // WebKitGTK can report it empty partway through opening.
  const ready = new WeakSet();
  document.addEventListener("loadstart", (e) => ready.delete(e.target), true);
  document.addEventListener("loadeddata", (e) => {
    ready.add(e.target);
    settle(e);
  }, true);
  document.addEventListener("error", settle, true);
  const opening = (media) => {
    const src = media.getAttribute("src") || "";
    return (
      src !== "" &&
      // Refused, so it has no stream yet; tearing it down drops the fetch below.
      !src.startsWith("usine-media:") &&
      !media.error &&
      !ready.has(media) &&
      // WebKit suspends a muted video that is out of sight, on the main thread
      // too. So those aren't parked, and parked players aren't muted.
      !(media instanceof HTMLVideoElement && media.muted)
    );
  };
  window.usineReleaseMedia = (media) => {
    if (!opening(media)) return tearDown(media);
    if (parked(media)) return;
    media.dataset.parked = "";
    // Not `autoplay = false`, which waits for the stream as well.
    media.volume = 0;
    media.hidden = true;
    document.body.append(media);
  };
  document.addEventListener("error", async (e) => {
    const media = e.target;
    if (!(media instanceof HTMLMediaElement) || !e.isTrusted) return;
    const src = media.getAttribute("src") || "";
    if (!src.startsWith("usine-media:")) {
      const local = src.startsWith("data:") && originals.get(media);
      reasons[local || src] = mediaError(media, !!local);
      return;
    }
    e.stopImmediatePropagation();
    const url = src.split("#")[0];
    let reason = "the file couldn't be loaded";
    try {
      const res = await fetch(`${url}&whole`);
      if (!res.ok) {
        reason = refused[res.status] || reason;
        throw new Error(reason);
      }
      let blob = await res.blob();
      if (media instanceof HTMLVideoElement && !media.controls) {
        const bytes = await blob.arrayBuffer();
        dropSound(new DataView(bytes), 0, bytes.byteLength);
        blob = new Blob([bytes], { type: blob.type });
      }
      const data = await new Promise((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(reader.result);
        reader.onerror = () => reject(reader.error);
        reader.readAsDataURL(blob);
      });
      if (!media.isConnected || media.getAttribute("src") !== src) return;
      originals.set(media, url);
      media.src = data;
    } catch {
      reasons[url] = reason;
      media.dispatchEvent(new Event("error"));
    }
  }, true);
  // WebKit keeps a removed player (about 60 MB for a video) until its source is
  // taken away. Wait a moment first: a moved one is removed and put back. Not for
  // one still opening, though: WebKit pauses a removed player soon after, which
  // would wait for its stream, unless it is back in the page by then.
  const gone = (media) => !media.isConnected && media.hasAttribute("src");
  const release = (media) => {
    if (gone(media)) window.usineReleaseMedia(media);
  };
  new MutationObserver((changes) => {
    for (const { removedNodes } of changes)
      for (const node of removedNodes) {
        if (!(node instanceof Element)) continue;
        const players = node.matches("video, audio") ? [node] : node.querySelectorAll("video, audio");
        for (const media of players) {
          if (gone(media) && opening(media)) release(media);
          else setTimeout(release, 0, media);
        }
      }
  }).observe(document, { childList: true, subtree: true });
})();
</script>"##;

/// Defines `<usine-audio src>`, the inline audio player. Install it after
/// [`MEDIA_FALLBACK`], whose `error` listener has to hear of a refused local
/// file first.
pub const AUDIO_PLAYER: &str = concat!("<script>\n", include_str!("audio_player.js"), "</script>");

/// Largest file [`MEDIA_FALLBACK`] may load whole (it asks with `&whole`); the
/// page holds all of it in memory. Its message for a 413 names the size.
const WHOLE_CAP: u64 = 100 * 1024 * 1024;

/// Why the video or audio at `src` wouldn't play, as [`MEDIA_FALLBACK`]
/// recorded it.
async fn media_error(src: &str) -> Option<String> {
    let key = serde_json::to_string(src).ok()?;
    let js = format!("dioxus.send((window.usineMediaErrors || {{}})[{key}] || null);");
    dioxus::document::eval(&js)
        .recv::<Option<String>>()
        .await
        .ok()
        .flatten()
}

/// Largest body for any range — players ask for `bytes=0-` (or a huge closed
/// range) and read on; handing them the whole file at once would stall the UI.
const RANGE_CAP: u64 = 4 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum ByteRange {
    /// No (usable) Range header: the whole file.
    Full,
    /// Inclusive bounds.
    Partial(u64, u64),
    Unsatisfiable,
}

/// Parse a single-range `Range` header against a file of `len` bytes. Anything
/// malformed or multi-range is ignored (the whole file), as RFC 9110 allows.
fn parse_range(header: Option<&str>, len: u64) -> ByteRange {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
        return ByteRange::Full;
    };
    if spec.contains(',') {
        return ByteRange::Full;
    }
    let Some((a, b)) = spec.split_once('-') else {
        return ByteRange::Full;
    };
    let (a, b) = (a.trim(), b.trim());
    let capped = |start: u64| (start + RANGE_CAP - 1).min(len - 1);
    match (a.parse::<u64>().ok(), b.parse::<u64>().ok()) {
        _ if len == 0 => ByteRange::Unsatisfiable,
        (Some(start), None) if b.is_empty() => {
            if start >= len {
                ByteRange::Unsatisfiable
            } else {
                ByteRange::Partial(start, capped(start))
            }
        }
        (Some(start), Some(end)) => {
            if start >= len || end < start {
                ByteRange::Unsatisfiable
            } else {
                ByteRange::Partial(start, end.min(capped(start)))
            }
        }
        (None, Some(n)) if a.is_empty() => {
            if n == 0 {
                ByteRange::Unsatisfiable
            } else {
                let start = len - n.min(len);
                ByteRange::Partial(start, capped(start))
            }
        }
        _ => ByteRange::Full,
    }
}

fn status_only(status: StatusCode) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        // Without it a `fetch` can't see the status.
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Vec::new())
        .expect("static response")
}

/// The response for `token` under `range` — pure except for the file read.
fn respond_to(token: &str, range: Option<&str>, whole: bool) -> Response<Vec<u8>> {
    let Some(path) = lookup(token) else {
        return status_only(StatusCode::NOT_FOUND);
    };
    if whole && std::fs::metadata(&path).is_ok_and(|m| m.len() > WHOLE_CAP) {
        return status_only(StatusCode::PAYLOAD_TOO_LARGE);
    }
    serve_file(&path, range)
}

fn serve_file(path: &Path, range: Option<&str>) -> Response<Vec<u8>> {
    let mime = path_media_kind(path).map_or("application/octet-stream", MediaKind::mime);
    let Ok(mut file) = std::fs::File::open(path) else {
        return status_only(StatusCode::NOT_FOUND);
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return status_only(StatusCode::NOT_FOUND);
    };
    let builder = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    let res = match parse_range(range, len) {
        ByteRange::Full => {
            let mut body = Vec::with_capacity(len as usize);
            if file.read_to_end(&mut body).is_err() {
                return status_only(StatusCode::NOT_FOUND);
            }
            builder
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, body.len())
                .body(body)
        }
        ByteRange::Partial(start, end) => {
            let mut body = vec![0; (end - start + 1) as usize];
            if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut body).is_err() {
                return status_only(StatusCode::NOT_FOUND);
            }
            builder
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
                .header(header::CONTENT_LENGTH, body.len())
                .body(body)
        }
        ByteRange::Unsatisfiable => builder
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{len}"))
            .body(Vec::new()),
    };
    res.unwrap_or_else(|_| status_only(StatusCode::INTERNAL_SERVER_ERROR))
}

/// The `usine-media` protocol handler. File I/O happens off the UI thread.
pub(crate) fn serve(_id: WebViewId, req: Request<Vec<u8>>, responder: RequestAsyncResponder) {
    let token = req.uri().path().trim_start_matches('/').to_string();
    let range = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let whole = req
        .uri()
        .query()
        .is_some_and(|q| q.split('&').any(|p| p == "whole"));
    std::thread::spawn(move || responder.respond(respond_to(&token, range.as_deref(), whole)));
}

// ---------------------------------------------------------------------------
// Components
// ---------------------------------------------------------------------------

/// The open lightbox, if any. One at a time, rendered by [`MediaPreviewHost`].
static MEDIA_PREVIEW: GlobalSignal<Option<MediaItem>> = Signal::global(|| None);

pub(crate) fn open_media_preview(item: MediaItem) {
    *MEDIA_PREVIEW.write() = Some(item);
}

fn close_media_preview() {
    *MEDIA_PREVIEW.write() = None;
}

/// The inline thumbnail for `![alt](target)`; for audio, a player.
#[component]
pub(crate) fn MediaThumb(alt: String, target: String) -> Element {
    // The `src` that failed to load; compared rather than a bool so a changed
    // target gets a fresh try.
    let mut failed = use_signal(|| None::<String>);
    let item = MediaItem::from_embed(&alt, &target);
    let src = item.as_ref().and_then(MediaItem::src);

    let missing = || {
        let label = if alt.trim().is_empty() {
            target.clone()
        } else {
            alt.clone()
        };
        rsx! {
            span { class: "md-media-missing", title: "Can't show: {target}", "{label}" }
        }
    };
    let (Some(item), Some(src)) = (item, src) else {
        return missing();
    };
    // Not a plain `<audio>`: every loaded one holds an audio stream, and one that
    // hangs takes the lightbox's down with it (see `dropSound`). `usine-audio`
    // creates its own on Play, and only one exists at a time.
    if item.is_audio() {
        let title = item.location();
        let label = item.title();
        return rsx! {
            span { class: "md-media-audio",
                span { class: "md-media-audio-title", title: "{title}", "{label}" }
                usine-audio { "src": "{src}" }
                button {
                    class: "md-media-audio-open",
                    title: "Open player",
                    aria_label: "Open player",
                    onclick: move |_| open_media_preview(item.clone()),
                    "⤢"
                }
            }
        };
    }
    if failed.read().as_deref() == Some(src.as_str()) {
        return match &item.source {
            MediaSource::Remote(url) => {
                let label = if alt.trim().is_empty() {
                    url_host(url).unwrap_or(url).to_string()
                } else {
                    alt.clone()
                };
                let url = url.clone();
                rsx! {
                    button {
                        class: "md-link",
                        title: "{url}",
                        onclick: move |_| open_url(&url),
                        "{label}"
                    }
                }
            }
            // The lightbox says why, and can open it elsewhere.
            MediaSource::Local(_) if item.is_video() => {
                let label = item.title();
                let to_open = item.clone();
                rsx! {
                    button {
                        class: "md-link",
                        title: "Can't play this video here — click to see why",
                        onclick: move |_| open_media_preview(to_open.clone()),
                        "{label}"
                    }
                }
            }
            MediaSource::Local(_) => missing(),
        };
    }

    let remote = matches!(item.source, MediaSource::Remote(_));
    let referrer = remote.then_some("no-referrer");
    let title = item.location();
    let on_error = {
        let src = src.clone();
        move |_| failed.set(Some(src.clone()))
    };
    let to_open = item.clone();
    let open = move |_| open_media_preview(to_open.clone());

    if item.is_video() {
        rsx! {
            span {
                class: "md-media-video",
                title: "{title}",
                role: "button",
                onclick: open,
                video {
                    class: "md-media",
                    src: "{src}#t=0.1",
                    preload: "metadata",
                    muted: true,
                    playsinline: true,
                    onerror: on_error,
                }
                span { class: "md-media-play", "▶" }
            }
        }
    } else {
        rsx! {
            img {
                class: "md-media",
                src: "{src}",
                alt: "{alt}",
                title: "{title}",
                loading: "lazy",
                decoding: "async",
                referrerpolicy: referrer,
                onclick: open,
                onerror: on_error,
            }
        }
    }
}

/// `https://host/…` → `host`.
fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let host = rest.split(['/', '?', '#']).next()?;
    (!host.is_empty()).then_some(host)
}

/// The lightbox, mounted once at the app root (like `ConfirmHost`).
#[component]
pub fn MediaPreviewHost() -> Element {
    let item = MEDIA_PREVIEW.read().clone();
    rsx! {
        if let Some(item) = item {
            MediaLightbox { item }
        }
    }
}

#[component]
fn MediaLightbox(item: MediaItem) -> Element {
    let mut failed = use_signal(|| false);
    // Why a video or audio failed, with the `src` it is about.
    let mut reason = use_signal(|| None::<(String, String)>);
    // A new item in the same lightbox gets a fresh try.
    use_effect(use_reactive!(|item| {
        let _ = &item;
        failed.set(false);
    }));
    let title = item.title();
    let location = item.location();
    let src = item.src();
    let remote = matches!(item.source, MediaSource::Remote(_));
    let referrer = remote.then_some("no-referrer");
    let mut play_failed = move |src: String| {
        failed.set(true);
        spawn(async move {
            if let Some(why) = media_error(&src).await {
                reason.set(Some((src, why)));
            }
        });
    };

    let open_label = if remote {
        "Open in browser"
    } else {
        "Open in viewer"
    };
    let to_open = item.source.clone();
    let open = move |_| match &to_open {
        MediaSource::Local(p) => open_file(p),
        MediaSource::Remote(u) => open_url(u),
    };
    let local_path = match &item.source {
        MediaSource::Local(p) => Some(p.clone()),
        MediaSource::Remote(_) => None,
    };

    rsx! {
        div { class: "modal-overlay media-overlay", onclick: move |_| close_media_preview(),
            div {
                class: "modal image-preview",
                "role": "dialog",
                "aria-modal": "true",
                tabindex: "-1",
                onclick: move |e| e.stop_propagation(),
                onkeydown: move |e: KeyboardEvent| {
                    if e.key() == Key::Escape {
                        e.prevent_default();
                        close_media_preview();
                    }
                },
                onmounted: move |e: MountedEvent| {
                    spawn(async move {
                        let _ = e.data().set_focus(true).await;
                    });
                },
                div { class: "media-preview-header",
                    h3 { class: "modal-title", title: "{location}", "{title}" }
                    div { class: "media-preview-actions",
                        button {
                            class: if failed() { "btn primary" } else { "btn" },
                            onclick: open,
                            "{open_label}"
                        }
                        if let Some(path) = local_path {
                            button {
                                class: "btn",
                                onclick: move |_| reveal(&path),
                                "Show in folder"
                            }
                        }
                        button {
                            class: "btn media-preview-close",
                            title: "Close (Esc)",
                            aria_label: "Close",
                            onclick: move |_| close_media_preview(),
                            "×"
                        }
                    }
                }
                div { class: "modal-body",
                    match (src, item.kind, failed()) {
                        (None, ..) => rsx! { div { class: "hint", "Could not read {location}." } },
                        (Some(_), MediaKind::Image(_), true) => rsx! {
                            div { class: "hint", "Could not load {location}." }
                        },
                        (Some(src), MediaKind::Video(_) | MediaKind::Audio(_), true) => {
                            let what = if item.is_audio() { "audio" } else { "video" };
                            let why = reason
                                .read()
                                .as_ref()
                                .filter(|(of, _)| *of == src)
                                .map(|(_, why)| format!(": {why}"))
                                .unwrap_or_default();
                            let instead = if remote { "in the browser" } else { "in the viewer" };
                            rsx! {
                                div { class: "hint", "Can't play this {what} here{why}. Open it {instead} instead." }
                            }
                        }
                        (Some(src), MediaKind::Video(_), false) => {
                            let playing = src.clone();
                            rsx! {
                                video {
                                    key: "{src}",
                                    src: "{src}",
                                    controls: true,
                                    autoplay: true,
                                    playsinline: true,
                                    onerror: move |_| play_failed(playing.clone()),
                                }
                            }
                        }
                        (Some(src), MediaKind::Audio(_), false) => {
                            let playing = src.clone();
                            rsx! {
                                audio {
                                    key: "{src}",
                                    src: "{src}",
                                    controls: true,
                                    autoplay: true,
                                    onerror: move |_| play_failed(playing.clone()),
                                }
                            }
                        }
                        (Some(src), MediaKind::Image(_), false) => rsx! {
                            img {
                                key: "{src}",
                                src: "{src}",
                                alt: "{title}",
                                referrerpolicy: referrer,
                                onerror: move |_| failed.set(true),
                            }
                        },
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_come_from_the_extension_and_ignore_queries() {
        assert_eq!(media_kind("a.PNG"), Some(MediaKind::Image("image/png")));
        assert_eq!(
            media_kind("/x/clip.webm"),
            Some(MediaKind::Video("video/webm"))
        );
        assert_eq!(
            media_kind("https://x.dev/a.mp4?token=1#t=3"),
            Some(MediaKind::Video("video/mp4"))
        );
        for (ext, mime) in [
            ("mp3", "audio/mpeg"),
            ("wav", "audio/wav"),
            ("ogg", "audio/ogg"),
            ("oga", "audio/ogg"),
            ("opus", "audio/ogg"),
            ("m4a", "audio/mp4"),
            ("aac", "audio/aac"),
            ("flac", "audio/flac"),
            ("weba", "audio/webm"),
        ] {
            let audio = Some(MediaKind::Audio(mime));
            assert_eq!(media_kind(&format!("/x/a.{ext}")), audio);
            assert_eq!(media_kind(&format!("A.{}", ext.to_uppercase())), audio);
            assert_eq!(media_kind(&format!("https://x.dev/a.{ext}?t=1#x")), audio);
        }
        assert_eq!(media_kind("https://x.dev/image?id=3"), None);
        assert_eq!(media_kind("notes.txt"), None);
        assert_eq!(media_kind("/dir.png/file"), None);
    }

    #[test]
    fn targets_resolve_to_local_or_remote() {
        assert_eq!(
            resolve_target("/tmp/a.png"),
            Some(MediaSource::Local("/tmp/a.png".into()))
        );
        assert_eq!(
            resolve_target("file:///tmp/a%20b.png"),
            Some(MediaSource::Local("/tmp/a b.png".into()))
        );
        assert_eq!(
            resolve_target("https://x.dev/a.png"),
            Some(MediaSource::Remote("https://x.dev/a.png".into()))
        );
        assert_eq!(resolve_target("shots/a.png"), None, "relative has no base");
        assert_eq!(resolve_target("ftp://x/a.png"), None);
        if let Some(home) = home_dir() {
            assert_eq!(
                resolve_target("~/a.png"),
                Some(MediaSource::Local(home.join("a.png")))
            );
        }
    }

    #[test]
    fn an_extensionless_remote_embed_is_taken_for_an_image() {
        let item = MediaItem::from_embed("x", "https://x.dev/image?id=3").unwrap();
        assert!(matches!(item.kind, MediaKind::Image(_)));
        assert!(MediaItem::from_embed("x", "/tmp/notes.txt").is_none());
    }

    #[test]
    fn audio_embeds_are_audio_wherever_they_live() {
        for target in ["/tmp/tone.mp3", "https://x.dev/tone.mp3?dl=1"] {
            let item = MediaItem::from_embed("Tone", target).unwrap();
            assert_eq!(item.kind, MediaKind::Audio("audio/mpeg"), "{target}");
            assert!(item.is_audio() && !item.is_video());
        }
    }

    #[test]
    fn ranges_parse_and_clamp() {
        let len = 1000;
        assert_eq!(parse_range(None, len), ByteRange::Full);
        assert_eq!(
            parse_range(Some("bytes=0-"), len),
            ByteRange::Partial(0, 999)
        );
        assert_eq!(
            parse_range(Some("bytes=10-19"), len),
            ByteRange::Partial(10, 19)
        );
        assert_eq!(
            parse_range(Some("bytes=10-5000"), len),
            ByteRange::Partial(10, 999)
        );
        assert_eq!(
            parse_range(Some("bytes=-500"), len),
            ByteRange::Partial(500, 999)
        );
        assert_eq!(
            parse_range(Some("bytes=-5000"), len),
            ByteRange::Partial(0, 999)
        );
        assert_eq!(
            parse_range(Some("bytes=1000-"), len),
            ByteRange::Unsatisfiable
        );
        assert_eq!(
            parse_range(Some("bytes=20-10"), len),
            ByteRange::Unsatisfiable
        );
        assert_eq!(parse_range(Some("bytes=0-"), 0), ByteRange::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=0-1,4-5"), len), ByteRange::Full);
        assert_eq!(parse_range(Some("items=0-1"), len), ByteRange::Full);
        // Open-ended and oversized closed ranges are both capped.
        let big = RANGE_CAP * 3;
        assert_eq!(
            parse_range(Some("bytes=0-"), big),
            ByteRange::Partial(0, RANGE_CAP - 1)
        );
        assert_eq!(
            parse_range(Some("bytes=0-4294967295"), big),
            ByteRange::Partial(0, RANGE_CAP - 1)
        );
        assert_eq!(
            parse_range(Some(&format!("bytes={RANGE_CAP}-{}", big - 1)), big),
            ByteRange::Partial(RANGE_CAP, 2 * RANGE_CAP - 1)
        );
    }

    fn header<'a>(res: &'a Response<Vec<u8>>, name: header::HeaderName) -> &'a str {
        res.headers().get(name).unwrap().to_str().unwrap()
    }

    /// Register `path`; its token.
    fn registered(path: &Path) -> String {
        let url = media_url(path, 1);
        let name = url.rsplit('/').next().unwrap();
        name.split('?').next().unwrap().to_string()
    }

    #[test]
    fn the_audio_player_is_one_script() {
        assert!(AUDIO_PLAYER.contains(r#"customElements.define("usine-audio""#));
        assert!(AUDIO_PLAYER.starts_with("<script>"));
        assert!(AUDIO_PLAYER.ends_with("</script>"));
        assert_eq!(AUDIO_PLAYER.matches("</script").count(), 1);
    }

    /// Tearing down an `<audio>` that is still opening can freeze the window, so
    /// only the shared helper, which waits for it, may do that.
    #[test]
    fn the_audio_player_leaves_teardown_to_the_shared_helper() {
        assert!(MEDIA_FALLBACK.contains("window.usineReleaseMedia = "));
        assert!(AUDIO_PLAYER.contains("window.usineReleaseMedia(audio)"));
        assert!(!AUDIO_PLAYER.contains("audio.load()"));
        assert!(!AUDIO_PLAYER.contains(r#"removeAttribute("src")"#));
    }

    /// The scripts in the custom head are inlined in this page: without a
    /// declared charset the webview decodes them as Windows-1252 ("Loadingâ€¦").
    #[test]
    fn the_page_declares_utf8_first() {
        for index in [
            include_str!("../../../../vendor/dioxus-desktop/src/assets/prod.index.html"),
            include_str!("../../../../vendor/dioxus-desktop/src/assets/dev.index.html"),
        ] {
            let (_, head) = index.split_once("<head>").unwrap();
            assert!(head.trim_start().starts_with(r#"<meta charset="utf-8">"#));
        }
    }

    #[test]
    fn audio_is_served_with_its_type() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.mp3");
        std::fs::write(&path, b"0123456789").unwrap();
        let token = registered(&path);

        let full = respond_to(&token, None, true);
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(header(&full, header::CONTENT_TYPE), "audio/mpeg");

        let part = respond_to(&token, Some("bytes=2-4"), false);
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.body(), b"234");
        assert_eq!(header(&part, header::CONTENT_TYPE), "audio/mpeg");
    }

    #[test]
    fn serving_answers_full_partial_and_unsatisfiable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mp4");
        std::fs::write(&path, b"0123456789").unwrap();
        let token = registered(&path);

        let full = respond_to(&token, None, false);
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(full.body(), b"0123456789");
        assert_eq!(header(&full, header::CONTENT_TYPE), "video/mp4");
        assert_eq!(header(&full, header::ACCEPT_RANGES), "bytes");

        let part = respond_to(&token, Some("bytes=2-4"), false);
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.body(), b"234");
        assert_eq!(header(&part, header::CONTENT_RANGE), "bytes 2-4/10");

        let tail = respond_to(&token, Some("bytes=-3"), false);
        assert_eq!(tail.body(), b"789");

        let bad = respond_to(&token, Some("bytes=50-"), false);
        assert_eq!(bad.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(header(&bad, header::CONTENT_RANGE), "bytes */10");

        // Loading it whole is only refused past the cap (a sparse file here).
        assert_eq!(respond_to(&token, None, true).status(), StatusCode::OK);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_len(WHOLE_CAP + 1).unwrap();
        let big = respond_to(&token, None, true);
        assert_eq!(big.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(header(&big, header::ACCESS_CONTROL_ALLOW_ORIGIN), "*");

        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            respond_to(&token, None, false).status(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn unregistered_tokens_are_not_served() {
        assert_eq!(
            respond_to("0000000000000000.png", None, false).status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            respond_to("../etc/passwd", None, false).status(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn urls_carry_the_extension_and_version() {
        let url = media_url(Path::new("/tmp/shot.PNG"), 42);
        assert!(url.contains(".png?v=42"), "{url}");
        assert!(url.contains(SCHEME), "{url}");
    }
}

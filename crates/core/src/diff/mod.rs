//! Structured, syntax-highlighted git diff of a card's committed contribution.
//!
//! Computes `merge_base(base, branch)..branch` — the card's own commits over the
//! point they forked from the base branch — as a per-file / per-hunk / per-line
//! structure, tagging each line's runs with theme foreground colors so a Dioxus
//! panel can render it without re-highlighting on every frame.
//!
//! It mirrors the preview feature's shape: an executor handler ([`crate::agent`]'s
//! `compute_diff`) does the work off the async runtime and emits the result as an
//! [`crate::ExecutorEvent`]. The types here derive only `Debug, Clone, PartialEq,
//! Eq` — matching `PreviewStatus`, they flow over the in-process event channel and
//! are never serialized.

use std::sync::Arc;

mod anchor;
mod compute;
mod highlight;
mod lang;

pub use anchor::{anchor_drafts, fold_all, fold_unanchorable, DraftAnchors};
pub use compute::{compute_branch_diff, compute_card_diff, snapshot_blob};

/// A file's change kind (git2's `Delta`, collapsed to what the UI shows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
}

/// Which side of the diff a physical line belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

/// One highlighted run within a line. `color` indexes [`diff_palette`] (the
/// theme's foregrounds), or is `None` for unhighlighted text (unsupported or
/// unknown language, a binary file, or a file over the highlight size cap).
/// Adjacent runs never share a color — they are merged when highlighted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub text: String,
    pub color: Option<u8>,
}

/// The theme's foreground colors as CSS `#rrggbb`, indexed by
/// [`Token::color`]. Fixed for the life of the process.
pub fn diff_palette() -> &'static [String] {
    highlight::palette()
}

/// One physical line of a hunk. For a context line both `old_no` and `new_no`
/// are set; an added line has only `new_no`, a removed line only `old_no`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub tokens: Vec<Token>,
}

/// A contiguous change region. `header` is the raw `@@ -a,b +c,d @@ …` text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: u32,
    pub new_start: u32,
    pub lines: Vec<DiffLine>,
}

/// A single changed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    /// Path on the base side (`None` for a pure addition).
    pub old_path: Option<String>,
    /// Path on the head side (`None` for a deletion).
    pub new_path: Option<String>,
    pub status: FileStatus,
    /// A binary blob: no hunks are emitted.
    pub binary: bool,
    /// `false` when the language is unsupported or the file exceeded the size
    /// cap: lines are still present but their tokens are plain (`color: None`).
    pub highlighted: bool,
    pub added: u32,
    pub removed: u32,
    pub hunks: Vec<DiffHunk>,
    /// The new side's full text, for a markdown file the UI can render as a
    /// preview. `None` for any other file, a deletion, a binary blob, or a file
    /// over the preview size cap.
    pub preview: Option<String>,
    /// Hex id of the blob this file "is" in the diff — the new side, or the old
    /// side for a deletion. Lets the UI materialize it with [`snapshot_blob`]
    /// when no worktree copy exists.
    pub blob: Option<String>,
}

/// The whole diff: the card's committed contribution over its fork point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffData {
    pub files: Vec<DiffFile>,
}

/// UI-facing lifecycle of a card's diff — mirrors `PreviewStatus`. Held in a UI
/// signal, replaced wholesale on each `DiffUpdated` event.
///
/// A ready diff is shared, not owned: a 10k-row diff is megabytes of tokens,
/// and the UI clones the state on every render that reads it. `Arc`'s
/// `PartialEq` compares pointers first, so an unchanged diff also compares in
/// O(1) as a component prop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffState {
    /// The diff is being computed off-thread.
    Computing,
    /// Ready to render.
    Ready(Arc<DiffData>),
    /// No committed work over the base branch (or the card has no branch yet).
    Empty,
    /// Computation failed; carries the reason for the panel.
    Failed(String),
}

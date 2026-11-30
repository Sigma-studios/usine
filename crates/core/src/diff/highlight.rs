//! Syntax highlighting for diff lines.
//!
//! A single [`Highlighter`] (syntax set + theme) is built once behind a
//! `LazyLock` and reused for every diff. Only the theme's *foreground* colors are
//! emitted; the diff panel supplies its own line/gutter chrome (add/remove washes)
//! via CSS.
//!
//! Colors are emitted as indices into [`palette`], the theme's foregrounds, not
//! as per-run `#rrggbb` strings: a 10k-row diff carries ~70k runs, and the panel
//! renders each colored run as a span with a shared class instead of formatting
//! and parsing an inline style for every one. Adjacent runs that land on the
//! same color are merged, since they render identically.
//!
//! v1 highlights each physical line independently (a fresh `HighlightLines` per
//! line). This is correct within a line but loses multi-line context — a block
//! comment or template literal spanning lines only highlights its first line —
//! because a hunk interleaves old-side and new-side lines that don't form one
//! coherent text. The emitted [`Token`] type does not change under the eventual
//! upgrade (highlight the whole old/new blobs once, index by line number).

use std::sync::LazyLock;

use syntect::easy::HighlightLines;
use syntect::highlighting::{Color, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;

use super::lang::Lang;
use super::Token;

/// Lines longer than this aren't tokenized (minified/generated files): fancy-regex
/// can be pathologically slow on very long lines. They render as one plain token.
const MAX_LINE_LEN: usize = 2_000;

/// Which bundled theme's foregrounds to emit. Only foreground colors are used, so
/// the theme's own background is irrelevant. Swappable in one place.
const THEME_NAME: &str = "base16-ocean.dark";

pub struct Highlighter {
    syntaxes: SyntaxSet,
}

static HIGHLIGHTER: LazyLock<Highlighter> = LazyLock::new(Highlighter::load);

/// Kept apart from the syntax set so the UI can read the palette without
/// paying for loading every grammar.
static THEME: LazyLock<Theme> = LazyLock::new(|| {
    ThemeSet::load_defaults()
        .themes
        .remove(THEME_NAME)
        .expect("base16-ocean.dark ships with syntect's default themes")
});

/// Every foreground the theme can produce, deduplicated, in theme order.
/// syntect's highlighter takes a run's foreground either from the matching
/// theme item or from the theme's default (black when unset), so this list is
/// exhaustive.
static PALETTE: LazyLock<Vec<Color>> = LazyLock::new(|| {
    let theme = &*THEME;
    let mut out: Vec<Color> = Vec::new();
    let all = std::iter::once(theme.settings.foreground.unwrap_or(Color::BLACK))
        .chain(theme.scopes.iter().filter_map(|i| i.style.foreground));
    for c in all {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    assert!(out.len() <= 256, "a theme palette must fit a u8 index");
    out
});

static PALETTE_HEX: LazyLock<Vec<String>> =
    LazyLock::new(|| PALETTE.iter().copied().map(hex).collect());

/// The theme's foregrounds as CSS `#rrggbb`, indexed by [`super::Token::color`].
pub fn palette() -> &'static [String] {
    &PALETTE_HEX
}

fn palette_index(c: Color) -> Option<u8> {
    PALETTE.iter().position(|p| *p == c).map(|i| i as u8)
}

impl Highlighter {
    /// The process-wide highlighter, built on first use.
    pub fn global() -> &'static Highlighter {
        &HIGHLIGHTER
    }

    fn load() -> Self {
        // `two-face` bundles syntect's defaults plus TypeScript/TSX (and more) as
        // a prebuilt dump for the fancy-regex backend — no asset files to ship,
        // no `onig`. The `_newlines` variant expects lines to keep their '\n'.
        let syntaxes = two_face::syntax::extra_newlines();
        Highlighter { syntaxes }
    }

    /// Tokenize one physical diff line. `content` should keep its trailing '\n'
    /// (git2 line content does) for correct tokenization; the newline is stripped
    /// from the returned tokens. A `None` language, an unresolved syntax, or an
    /// over-long line yields a single plain token (`color: None`).
    pub fn line_tokens(&self, lang: Option<Lang>, content: &str) -> Vec<Token> {
        let syntax = lang
            .filter(|_| content.len() <= MAX_LINE_LEN)
            .and_then(|l| self.syntaxes.find_syntax_by_extension(l.syntect_ext()));
        let Some(syntax) = syntax else {
            return vec![plain(content)];
        };
        let mut h = HighlightLines::new(syntax, &THEME);
        match h.highlight_line(content, &self.syntaxes) {
            Ok(ranges) => {
                let mut tokens: Vec<Token> = Vec::with_capacity(ranges.len());
                for (style, text) in ranges {
                    let color = palette_index(style.foreground);
                    match tokens.last_mut() {
                        // Same color as the run before: one span, not two.
                        Some(last) if last.color == color => last.text.push_str(text),
                        _ => tokens.push(Token {
                            text: text.to_string(),
                            color,
                        }),
                    }
                }
                finish(tokens)
            }
            Err(_) => vec![plain(content)],
        }
    }
}

/// A single unhighlighted token, trailing newline removed.
fn plain(content: &str) -> Token {
    Token {
        text: content.trim_end_matches(['\n', '\r']).to_string(),
        color: None,
    }
}

/// Strip the trailing newline that lived in the last token, dropping it if it
/// becomes empty (so a code line doesn't end with a stray blank run).
fn finish(mut tokens: Vec<Token>) -> Vec<Token> {
    if let Some(last) = tokens.last_mut() {
        while last.text.ends_with('\n') || last.text.ends_with('\r') {
            last.text.pop();
        }
        if last.text.is_empty() {
            tokens.pop();
        }
    }
    tokens
}

/// Format a theme color as a CSS `#rrggbb` string (alpha dropped — the panel
/// controls opacity via its own line backgrounds).
fn hex(c: Color) -> String {
    format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_pads_each_channel() {
        assert_eq!(
            hex(Color {
                r: 0,
                g: 15,
                b: 255,
                a: 255
            }),
            "#000fff"
        );
    }

    #[test]
    fn unsupported_language_yields_one_plain_token() {
        let toks = Highlighter::global().line_tokens(None, "let x = 1;\n");
        assert_eq!(
            toks,
            vec![Token {
                text: "let x = 1;".into(),
                color: None
            }]
        );
    }

    #[test]
    fn over_long_line_is_not_highlighted() {
        let long = format!("{}\n", "a".repeat(MAX_LINE_LEN + 1));
        let toks = Highlighter::global().line_tokens(Some(Lang::Rust), &long);
        assert_eq!(toks.len(), 1);
        assert!(toks[0].color.is_none());
    }

    #[test]
    fn rust_line_is_highlighted_into_colored_runs() {
        let toks = Highlighter::global().line_tokens(Some(Lang::Rust), "fn main() {}\n");
        // Multiple runs, at least one carrying a color, and no trailing newline.
        assert!(toks.len() > 1, "expected tokenized runs, got {toks:?}");
        assert!(toks.iter().any(|t| t.color.is_some()));
        assert!(!toks.iter().any(|t| t.text.contains('\n')));
    }

    #[test]
    fn runs_index_the_palette_and_neighbours_differ() {
        let line = "    let value = compute(\"alpha\", 42); // note\n";
        let toks = Highlighter::global().line_tokens(Some(Lang::Rust), line);
        let pal = palette();
        assert!(toks
            .iter()
            .filter_map(|t| t.color)
            .all(|c| (c as usize) < pal.len()));
        // Merged: no two adjacent runs share a color.
        assert!(
            toks.windows(2).all(|w| w[0].color != w[1].color),
            "{toks:?}"
        );
        // Merging loses no text.
        let joined: String = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(joined, line.trim_end());
    }

    #[test]
    fn palette_is_deduplicated_css_hex() {
        let pal = palette();
        assert!(!pal.is_empty());
        assert!(pal.iter().all(|c| c.len() == 7 && c.starts_with('#')));
        let unique: std::collections::HashSet<_> = pal.iter().collect();
        assert_eq!(unique.len(), pal.len());
    }
}

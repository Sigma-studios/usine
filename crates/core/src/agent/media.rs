//! Media embeds: how an agent shows the reader a screenshot or a recording,
//! or plays them a sound.
//!
//! Neither CLI can put an image in its output, so Usine renders a markdown
//! embed — `![caption](target)` — as a clickable thumbnail (an inline player
//! for audio) wherever it shows agent prose. That is a Usine convention the agent
//! can't know, so every run that has a media folder is told about it
//! ([`media_instruction`]): Claude as an appended system prompt, Codex after
//! the task prompt. The folder is per card / session / review
//! (`paths::media_dir`), lives outside every repo so nothing in it is ever
//! committed, and is exported as [`MEDIA_DIR_ENV`].
//! Provider-agnostic and self-contained, like [`crate::agent::commit`].

use std::path::Path;

/// The environment variable naming the run's media folder.
pub const MEDIA_DIR_ENV: &str = "USINE_MEDIA_DIR";

/// What the agent is told about embedding media. `can_write` is false for the
/// read-only modes, which may still embed existing files or `https://` media
/// but aren't invited to create any.
pub fn media_instruction(dir: &Path, can_write: bool) -> String {
    let mut s = String::from(
        "Showing images, videos and audio: the app that displays your answers (Usine) renders \
         a markdown embed `![short caption](target)` as a clickable thumbnail the reader can \
         open full size; audio shows as an inline player. `target` is an absolute local path \
         or an `https://` URL; supported types are png, jpg, gif, webp, bmp, svg (images), \
         mp4, m4v, webm, mov, ogv (videos) and mp3, wav, ogg, oga, opus, m4a, aac, flac, weba \
         (audio). Bare paths and plain `[links](…)` are NOT shown as media — use `![]()` when \
         you want the reader to see or hear something. Embed only when it helps the reader: \
         proof that a change works, a before/after, a recorded flow, a sound the work \
         produced or changed, or an image from documentation or an issue under discussion. \
         Embeds work in your prose answer and in the prose fields of `usine-*` blocks (such \
         as a hand-off `summary`); never put them in code, commit messages, PR bodies, PR \
         review comments (a `usine-review` comment `body`) or anything else posted to GitHub \
         / Azure DevOps, nor in files. Whatever is posted leaves this machine, where a local \
         path is a broken image that also leaks the path.",
    );
    if can_write {
        s.push_str(&format!(
            " Save media you create (screenshots, recordings, audio) under `{}` (also in \
             `${MEDIA_DIR_ENV}`) and embed it by its absolute path: that folder is outside the \
             repository, so it is never committed, and it is kept with this work.",
            dir.display()
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_instruction_names_the_folder_and_the_syntax() {
        let text = media_instruction(Path::new("/data/media/abc"), true);
        assert!(text.contains("/data/media/abc"));
        assert!(text.contains("$USINE_MEDIA_DIR"));
        assert!(text.contains("![short caption](target)"));
        assert!(text.contains("absolute local path"));
        assert!(text.contains("https://"));
        assert!(text.contains("Bare paths"), "bare paths aren't rendered");
        assert!(text.contains("never committed"));
        assert!(
            text.contains("PR review comments"),
            "review comments are posted as written"
        );
    }

    #[test]
    fn both_variants_name_the_audio_types() {
        for can_write in [true, false] {
            let text = media_instruction(Path::new("/data/media/abc"), can_write);
            assert!(text.contains("mp3, wav, ogg, oga, opus, m4a, aac, flac, weba (audio)"));
            assert!(text.contains("audio shows as an inline player"));
            assert!(!text.contains("button"));
        }
    }

    #[test]
    fn the_read_only_variant_does_not_invite_writing() {
        let text = media_instruction(Path::new("/data/media/abc"), false);
        assert!(text.contains("![short caption](target)"));
        assert!(!text.contains("/data/media/abc"));
        assert!(!text.contains("Save media"));
    }
}

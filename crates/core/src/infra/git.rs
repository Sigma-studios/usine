//! Git worktree management.
//!
//! Following the "shell for mutation, git2 for inspection" rule: mutations
//! (worktree add/remove, branch ops) shell out to the real `git` binary, which
//! handles every edge case correctly; read-only inspection mostly uses `git2`
//! to avoid a process spawn on the UI path. The exception is [`is_dirty`], which
//! shells out so its result matches `git status` exactly (see its docs).

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;
use tokio::time::timeout;

use crate::error::{CoreError, Result};

/// Cap on any single `git` invocation so a hung command (auth prompt, network
/// stall on push) can't block a run actor — or, before the dispatch loop was
/// made concurrent, the whole executor — indefinitely.
const GIT_TIMEOUT: Duration = Duration::from_secs(120);

// --- argv builders (unit-tested) -------------------------------------------

/// Cut a new `branch` at `base` (any commit-ish, typically `origin/<name>`) in a
/// worktree at `path`. `--no-track` keeps the branch from adopting a
/// remote-tracking `base` as its upstream — the card's branch pushes to its own
/// `origin/usine/...`, never to the base it forked from.
pub fn worktree_add_args(branch: &str, path: &str, base: &str) -> Vec<String> {
    vec![
        "worktree".into(),
        "add".into(),
        "--no-track".into(),
        "-b".into(),
        branch.into(),
        path.into(),
        base.into(),
    ]
}

pub fn worktree_remove_args(path: &str) -> Vec<String> {
    vec![
        "worktree".into(),
        "remove".into(),
        "--force".into(),
        path.into(),
    ]
}

/// Attach a worktree to an *already-existing* local branch (no `-b`, which would
/// try to create a new branch). Used to check out a fetched PR head for review.
pub fn worktree_add_existing_args(branch: &str, path: &str) -> Vec<String> {
    vec!["worktree".into(), "add".into(), path.into(), branch.into()]
}

/// Fetch a PR's head commit into a local branch via the `pull/<n>/head` ref
/// (resolves through the base repo, so it works for PRs from forks too). The `+`
/// force-updates the local branch if it already exists (e.g. re-reviewing).
pub fn fetch_pr_args(pr_number: u64, local_branch: &str) -> Vec<String> {
    vec![
        "fetch".into(),
        "origin".into(),
        format!("+pull/{pr_number}/head:{local_branch}"),
    ]
}

/// Force-fetch `src` from `origin` into `local_branch` (the `+` overwrites a
/// branch left by an earlier fetch — re-reviewing after the author pushed).
pub fn fetch_ref_args(src: &str, local_branch: &str) -> Vec<String> {
    vec![
        "fetch".into(),
        "origin".into(),
        format!("+{src}:{local_branch}"),
    ]
}

/// Point `local_branch` at the second parent — the PR's source head — of a
/// merge commit just fetched into `FETCH_HEAD` (see
/// [`GitOps::fetch_merge_source`]).
pub fn branch_to_merge_source_args(local_branch: &str) -> Vec<String> {
    vec![
        "branch".into(),
        "-f".into(),
        local_branch.into(),
        "FETCH_HEAD^2".into(),
    ]
}

/// Attach a DETACHED worktree at `commitish` (claims no branch), so it works even
/// when `commitish` is a branch already checked out in another working tree. Used
/// to run the read-only self-review off the branch's committed HEAD without
/// touching the user's working copy.
pub fn worktree_add_detached_args(path: &str, commitish: &str) -> Vec<String> {
    vec![
        "worktree".into(),
        "add".into(),
        "--detach".into(),
        path.into(),
        commitish.into(),
    ]
}

pub fn reset_mixed_args(gitref: &str) -> Vec<String> {
    vec!["reset".into(), "--mixed".into(), gitref.into()]
}

pub fn rename_branch_args(old: &str, new: &str) -> Vec<String> {
    vec!["branch".into(), "-m".into(), old.into(), new.into()]
}

/// Every local branch, shorthand. `for-each-ref` reports the names git actually
/// has — which, on a case-insensitive filesystem, is not always the name a ref
/// was created with (see [`canonicalize_branch_case`]), so this is the honest
/// source for both the case check and the post-rename verification.
pub fn list_branches_args() -> Vec<String> {
    vec![
        "for-each-ref".into(),
        "--format=%(refname:short)".into(),
        "refs/heads/".into(),
    ]
}

// --- branch-name hygiene (unit-tested) --------------------------------------

/// Coerce a user-typed branch name into one `git check-ref-format` accepts.
///
/// Anything git forbids — whitespace, control characters, `~^:?*[\` and `@{` —
/// collapses to `-`, then the separators are tidied: no doubled `-` or `.`, no
/// `..`, no empty path components, no leading/trailing `-` `.` `/`, and no
/// component ending in `.lock`. Returns an empty string if nothing usable is
/// left, which callers must treat as "not a branch name".
///
/// Case is deliberately preserved: `JIRA-123/thing` is a legitimate branch name
/// under plenty of team conventions, and lowercasing it would be a surprise.
/// Case *collisions* are a separate problem — see [`canonicalize_branch_case`].
pub fn sanitize_branch_name(input: &str) -> String {
    let mapped: String = input
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '-' | '_' | '.' => c,
            c if c.is_alphanumeric() => c,
            _ => '-',
        })
        .collect();

    mapped
        .split('/')
        .map(|part| {
            let part = collapse_runs(part, '-');
            let part = collapse_runs(&part, '.');
            let mut part = part.trim_matches(|c| c == '-' || c == '.').to_string();
            while let Some(stripped) = part.strip_suffix(".lock") {
                part = stripped.trim_end_matches('.').to_string();
            }
            part
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// Squash runs of `c` down to a single occurrence.
fn collapse_runs(s: &str, c: char) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch == c && out.ends_with(c) {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Rewrite `requested`'s directory segments to the capitalisation those
/// directories already have on disk.
///
/// Git stores a loose ref as a file (`refs/heads/fix/thing`), so on a
/// case-insensitive filesystem — APFS, HFS+, NTFS — asking for `Fix/thing` when
/// a `fix/` directory already exists writes the ref into `fix/` and the branch
/// silently becomes `fix/thing`. `git branch -m` still exits 0, but the
/// requested name now resolves to nothing: `git push` fails with "cannot be
/// resolved to branch", HEAD is left dangling, and renaming to the lowercase
/// name fails with "already exists" because it does.
///
/// Adopting the on-disk case up front asks git for the name it was going to
/// produce anyway, so the rename, HEAD, and the name we push all agree. Only
/// directory segments fold — the leaf is a plain file, and a leaf collision is
/// caught honestly by `git branch -m` as "already exists".
///
/// This keys off the branch list rather than probing the filesystem, so on a
/// *case-sensitive* filesystem it also rewrites a `Fix/x` that git would have
/// accepted alongside `fix/other`. That's deliberate: the result is still a
/// valid, sensible name, sibling ref directories differing only in case are a
/// footgun in their own right, and the caller reports the name it settled on.
pub fn canonicalize_branch_case(requested: &str, existing: &[String]) -> String {
    let segments: Vec<&str> = requested.split('/').collect();
    // A name with no `/` creates no directories, so nothing can capture it.
    if segments.len() < 2 {
        return requested.to_string();
    }
    let mut out: Vec<String> = Vec::with_capacity(segments.len());
    for (i, segment) in segments.iter().enumerate() {
        // The leaf is a file, not a directory.
        if i + 1 == segments.len() {
            out.push((*segment).to_string());
            break;
        }
        let on_disk = existing.iter().find_map(|branch| {
            let parts: Vec<&str> = branch.split('/').collect();
            // Segment `i` has to be a directory for this branch too, and sit
            // under the same parent path we've canonicalised so far.
            if parts.len() <= i + 1 || !parts[..i].iter().zip(&out).all(|(p, o)| *p == o.as_str()) {
                return None;
            }
            let part = parts[i];
            (part.eq_ignore_ascii_case(segment) && part != *segment).then(|| part.to_string())
        });
        out.push(on_disk.unwrap_or_else(|| (*segment).to_string()));
    }
    out.join("/")
}

/// Delete a local branch. `-D` (not `-d`) because a squash-merged branch never
/// looks merged to git — its commits were replaced by a single new one on base.
/// Fails while the branch is checked out anywhere, including in a worktree.
pub fn delete_branch_args(branch: &str) -> Vec<String> {
    vec!["branch".into(), "-D".into(), branch.into()]
}

/// Fetch a whole remote (no refspec), so every remote-tracking branch — the base
/// branch we're about to merge included — is up to date. A bare `git fetch
/// origin <base>` only reliably writes `FETCH_HEAD`.
pub fn fetch_args(remote: &str) -> Vec<String> {
    vec!["fetch".into(), remote.into()]
}

/// Push an explicit refspec to `remote` (which may be a URL, for a fork whose
/// head we're allowed to edit). No `-u`: the local review branch must not adopt
/// someone else's PR branch as its upstream.
pub fn push_refspec_args(remote: &str, refspec: &str) -> Vec<String> {
    vec!["push".into(), remote.into(), refspec.into()]
}

/// How many commits `branch` carries that its remote-tracking ref doesn't —
/// i.e. what a push would send. Purely local: whatever the last fetch or push
/// left in `origin/<branch>`, no network round-trip.
pub fn unpushed_count_args(branch: &str) -> Vec<String> {
    vec![
        "rev-list".into(),
        "--count".into(),
        format!("origin/{branch}..HEAD"),
    ]
}

/// The checked-out commit, abbreviated — the sha a fix's diff is based on, and
/// the one named back to the author once it's pushed.
pub fn head_sha_args() -> Vec<String> {
    vec!["rev-parse".into(), "--short".into(), "HEAD".into()]
}

pub fn remote_url_args(remote: &str) -> Vec<String> {
    vec!["remote".into(), "get-url".into(), remote.into()]
}

/// The URL to push a fork's PR branch to, derived from `head_repo`
/// (`owner/repo`) and the transport the user already uses for `origin`. Keeping
/// the transport matters: an HTTPS-authenticated user has no SSH key loaded,
/// and an SSH user often has no HTTPS credential helper.
pub fn fork_push_url(origin_url: &str, head_repo: &str) -> String {
    if origin_url.starts_with("git@") || origin_url.starts_with("ssh://") {
        format!("git@github.com:{head_repo}.git")
    } else {
        format!("https://github.com/{head_repo}.git")
    }
}

/// Every local branch plus every `origin/*` remote-tracking branch, shorthand.
/// Feeds the adopt-branch picker; `origin/HEAD` (a symref, not a branch) rides
/// along and is filtered by the caller.
pub fn list_all_branches_args() -> Vec<String> {
    vec![
        "for-each-ref".into(),
        "--format=%(refname:short)".into(),
        "refs/heads/".into(),
        "refs/remotes/origin/".into(),
    ]
}

/// The working tree's uncommitted changes to TRACKED files as an applicable
/// patch (`--binary` so images and the like survive). Untracked files are not
/// in the diff — see [`untracked_files_args`].
pub fn uncommitted_patch_args() -> Vec<String> {
    vec!["diff".into(), "HEAD".into(), "--binary".into()]
}

/// Apply a patch file produced by [`uncommitted_patch_args`] onto the working
/// tree. `--whitespace=nowarn`: adopted changes are applied verbatim, not
/// reviewed for hygiene.
pub fn apply_patch_args(patch_file: &str) -> Vec<String> {
    vec![
        "apply".into(),
        "--whitespace=nowarn".into(),
        patch_file.into(),
    ]
}

/// The working tree's untracked (and not ignored) files, NUL-separated. `-z`
/// so paths come out raw — without it, `core.quotePath` C-quotes any non-ASCII
/// filename and the quoted string no longer names a real file.
pub fn untracked_files_args() -> Vec<String> {
    vec![
        "ls-files".into(),
        "--others".into(),
        "--exclude-standard".into(),
        "-z".into(),
    ]
}

/// Merge `gitref` into the checked-out branch. `--no-edit` keeps git from
/// opening an editor for the merge commit message; `--no-verify` skips the
/// repo's `pre-merge-commit` / `commit-msg` hooks, like [`GitOps::commit_all`]'s
/// commits — this merge commit is machine-made, and a hook (commitlint, a
/// tool missing from the app's PATH) must not fail a merge that succeeded.
pub fn merge_args(gitref: &str) -> Vec<String> {
    vec![
        "merge".into(),
        "--no-edit".into(),
        "--no-verify".into(),
        gitref.into(),
    ]
}

/// Squash `gitref` into the checked-out tree and index without committing —
/// the caller commits the result as one commit with its own message.
pub fn squash_args(gitref: &str) -> Vec<String> {
    vec!["merge".into(), "--squash".into(), gitref.into()]
}

/// The paths left unresolved by a stopped merge (`U` = unmerged),
/// NUL-separated. `-z` because these paths are both read as files and listed
/// in the agent's brief; C-quoted, they'd name nothing.
pub fn unmerged_files_z_args() -> Vec<String> {
    vec![
        "diff".into(),
        "--name-only".into(),
        "--diff-filter=U".into(),
        "-z".into(),
    ]
}

/// Every path the working tree (index included) changed since `gitref` — the
/// candidate set for a conflict-marker scan, alongside
/// [`unmerged_files_z_args`]. Needed because an agent that edits a conflicted
/// file without `git add`ing it leaves the path unmerged in the index even
/// though it is resolved, and conversely a resolved-then-staged file drops out
/// of the unmerged list entirely — and a run that commits the merge itself
/// leaves neither, which is what `ORIG_HEAD` (set by `git merge` to the
/// pre-merge tip) covers. `-z` so paths come out raw: without it
/// `core.quotePath` C-quotes any non-ASCII filename and the quoted string no
/// longer names a real file to read.
pub fn changed_since_args(gitref: &str) -> Vec<String> {
    vec![
        "diff".into(),
        "--name-only".into(),
        "-z".into(),
        gitref.into(),
    ]
}

/// True when `text` still carries both halves of a conflict marker pair.
/// Content-based on purpose: the index alone can't tell a resolved file from an
/// unresolved one once the agent has been editing (see [`changed_since_args`]).
fn holds_conflict_markers(text: &str) -> bool {
    let mut open = false;
    let mut close = false;
    for line in text.lines() {
        open |= line.starts_with("<<<<<<< ");
        close |= line.starts_with(">>>>>>> ");
    }
    open && close
}

/// How merging a ref into the current branch ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// The merge committed, or the branch was already up to date.
    Clean,
    /// The merge stopped on conflicts, leaving the worktree mid-merge with these
    /// paths unresolved. Resolving them and committing completes the merge.
    Conflicted(Vec<String>),
}

/// What landed on an upstream ref that the checked-out branch doesn't have
/// yet — the context an update-from-base agent works from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpstreamChanges {
    /// Subjects of the upstream commits not in HEAD, newest first.
    pub subjects: Vec<String>,
    /// Paths those commits changed (fork point → upstream tip), sorted.
    pub files: Vec<String>,
    /// The subset of `files` the branch's own commits (fork point → HEAD)
    /// also touch.
    pub overlap: Vec<String>,
}

// --- mutation trait (real + simulated) -------------------------------------

#[async_trait]
pub trait GitOps: Send + Sync {
    /// Cut a new `branch` from commit-ish `base` in a fresh worktree at `path`.
    async fn create_worktree(
        &self,
        repo: &Path,
        branch: &str,
        path: &Path,
        base: &str,
    ) -> Result<()>;
    async fn remove_worktree(&self, repo: &Path, path: &Path) -> Result<()>;
    /// Attach a worktree at `path` to an existing local `branch` (no new branch).
    async fn worktree_add_existing(&self, repo: &Path, branch: &str, path: &Path) -> Result<()>;
    /// Attach a DETACHED worktree at `commitish` (claims no branch, so it works
    /// even when `commitish` is a branch checked out elsewhere).
    async fn worktree_add_detached(&self, repo: &Path, path: &Path, commitish: &str) -> Result<()>;
    /// Fetch a PR's head into a local branch (works for forks via the pull ref).
    async fn fetch_pr(&self, repo: &Path, pr_number: u64, local_branch: &str) -> Result<()>;
    /// Force-fetch the remote ref `src` (e.g. `refs/heads/feat/x`) from `origin`
    /// into `local_branch` — how a PR head is fetched on a forge with no
    /// `pull/<n>/head` ref (see [`crate::ForgeKind::pr_fetch_ref`]). Defaulted
    /// so test doubles that never meet such a forge needn't implement it.
    async fn fetch_ref(&self, _repo: &Path, src: &str, _local_branch: &str) -> Result<()> {
        Err(crate::error::CoreError::other(format!(
            "this git backend can't fetch {src}"
        )))
    }
    /// Fetch `merge_ref` — a forge's PR *merge* commit (source head merged into
    /// the target) — from `origin` and point `local_branch` at the source head,
    /// its second parent. How a fork PR's head is reached when the forge
    /// publishes only the merge ref: the merge commit's own lines would drift
    /// from the source's wherever the target also changed a file, and review
    /// comments are anchored on the source's lines. Defaulted like
    /// [`Self::fetch_ref`].
    async fn fetch_merge_source(
        &self,
        _repo: &Path,
        merge_ref: &str,
        _local_branch: &str,
    ) -> Result<()> {
        Err(crate::error::CoreError::other(format!(
            "this git backend can't fetch {merge_ref}"
        )))
    }
    /// Move HEAD to `gitref` while keeping the working tree, so committed work
    /// becomes uncommitted changes — `git reset HEAD^`, generalized to any ref.
    async fn reset_mixed(&self, dir: &Path, gitref: &str) -> Result<()>;
    /// Rename a local branch (`git branch -m <old> <new>`).
    async fn rename_branch(&self, dir: &Path, old: &str, new: &str) -> Result<()>;
    /// Every local branch name, as git actually holds it. Backends that don't
    /// model refs (the simulator, test doubles) report none; callers must read
    /// an empty list as "no information", never as "the repo has no branches".
    async fn local_branches(&self, _dir: &Path) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    /// Every local branch plus every `origin/*` remote-tracking branch. Same
    /// "empty means no information" contract as [`Self::local_branches`].
    async fn list_all_branches(&self, _dir: &Path) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    /// The working tree's uncommitted changes to tracked files, as a `--binary`
    /// patch (empty when clean). Raw bytes, not a `String` — a text diff of a
    /// non-UTF-8 file must survive the round-trip byte-for-byte or `git apply`
    /// rejects it. Backends that don't model a working tree report an empty
    /// patch.
    async fn uncommitted_patch(&self, _dir: &Path) -> Result<Vec<u8>> {
        Ok(Vec::new())
    }
    /// Apply a patch from [`Self::uncommitted_patch`] onto `dir`'s working tree.
    async fn apply_patch(&self, _dir: &Path, _patch: &[u8]) -> Result<()> {
        Ok(())
    }
    /// The working tree's untracked (not ignored) files, repo-relative.
    async fn untracked_files(&self, _dir: &Path) -> Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }
    /// Force-delete a local branch. The branch must not be checked out anywhere
    /// — remove its worktree first.
    async fn delete_branch(&self, repo: &Path, branch: &str) -> Result<()>;
    /// Fetch every branch of `remote`, refreshing its remote-tracking refs.
    async fn fetch(&self, dir: &Path, remote: &str) -> Result<()>;
    /// Merge `gitref` into the checked-out branch. A conflicted merge is an
    /// outcome, not an error — the worktree is left mid-merge for the caller to
    /// resolve. Any other failure (dirty tree, unknown ref) is an error.
    async fn merge_ref(&self, dir: &Path, gitref: &str) -> Result<MergeOutcome>;
    /// Squash-merge `gitref` into `dir`'s working tree and index, leaving the
    /// commit to the caller ([`commit_all`](Self::commit_all)). Conflicts are
    /// an outcome, exactly as for [`merge_ref`](Self::merge_ref).
    async fn squash_ref(&self, _dir: &Path, _gitref: &str) -> Result<MergeOutcome> {
        Ok(MergeOutcome::Clean)
    }
    /// Stage everything and commit. Returns `true` if a commit landed, `false`
    /// if there was nothing to commit (a clean tree) — the caller uses this to
    /// tell "the run produced work" from "the run changed nothing".
    async fn commit_all(&self, dir: &Path, message: &str) -> Result<bool>;
    /// Whether `dir`'s HEAD carries any commit beyond its merge base with
    /// `base`. Backends that don't model history report `false`; callers must
    /// read that as "no information", never as proof the branch is empty.
    async fn branch_has_commits(&self, _dir: &Path, _base: &str) -> Result<bool> {
        Ok(false)
    }
    /// Whether `gitref` (a branch, read from `repo`) carries any commit beyond
    /// its merge base with `base` — [`branch_has_commits`](Self::branch_has_commits)
    /// for a branch whose worktree is gone. Backends that don't model refs
    /// answer as `branch_has_commits` would for `repo`.
    async fn ref_has_commits(&self, repo: &Path, _gitref: &str, base: &str) -> Result<bool> {
        self.branch_has_commits(repo, base).await
    }
    /// The paths in `dir` that still carry conflict markers. Empty means either
    /// "resolved" or "this backend doesn't model working trees"; callers use a
    /// non-empty answer as proof that the run left conflicts behind.
    async fn unresolved_conflicts(&self, _dir: &Path) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    /// Discard every uncommitted change in `dir` — tracked edits (`git reset
    /// --hard`) and untracked files (`git clean -fd`) — returning the tree to
    /// HEAD. Backends that don't model working-tree state treat it as a no-op.
    async fn discard_changes(&self, _dir: &Path) -> Result<()> {
        Ok(())
    }
    /// Push `branch` to `origin`, setting upstream.
    async fn push(&self, dir: &Path, branch: &str) -> Result<()>;
    /// Push an explicit refspec to `remote` (a remote name or a URL), without
    /// touching the local branch's upstream. Backends that don't model remotes
    /// treat it as a no-op.
    async fn push_refspec(&self, _dir: &Path, _remote: &str, _refspec: &str) -> Result<()> {
        Ok(())
    }
    /// The abbreviated sha of `dir`'s HEAD. Backends that don't model history
    /// report an empty string, which callers must read as "no information".
    async fn head_sha(&self, _dir: &Path) -> Result<String> {
        Ok(String::new())
    }
    /// The full shas of the parents of `dir`'s HEAD, first parent first.
    /// Backends that don't model history report none — "no information".
    async fn head_parents(&self, _dir: &Path) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    /// A remote's configured URL (empty when unknown — see [`Self::head_sha`]).
    async fn remote_url(&self, _dir: &Path, _remote: &str) -> Result<String> {
        Ok(String::new())
    }
    /// Whether `branch` holds commits the remote doesn't have, so a push would
    /// actually send something (and re-trigger CI). Backends that don't model
    /// remotes report `false`, and so does a repo whose remote-tracking ref is
    /// missing: callers use this to decide whether to *invalidate* a known-good
    /// state, and guessing "yes" there costs more than guessing "no".
    async fn branch_ahead_of_remote(&self, _dir: &Path, _branch: &str) -> Result<bool> {
        Ok(false)
    }
    /// What `upstream` holds that `dir`'s HEAD doesn't (see
    /// [`UpstreamChanges`]). Backends that don't model history report nothing
    /// — which callers read as "already up to date".
    async fn upstream_changes(&self, _dir: &Path, _upstream: &str) -> Result<UpstreamChanges> {
        Ok(UpstreamChanges::default())
    }
    /// Hard-reset `dir` to `to` (and clean untracked files) — only if that
    /// drops nothing anyone else can see: `to` must be HEAD or an ancestor of
    /// it, and no commit in `to..HEAD` may be reachable from the
    /// remote-tracking `origin/<branch>` (absent counts as nothing published;
    /// a tracking ref that moved on with someone else's push still blocks
    /// nothing of ours). Returns whether it rewound. Never touches the remote.
    /// Backends that don't model history never rewind, so callers fall back to
    /// [`Self::discard_changes`].
    async fn rewind_unpublished(&self, _dir: &Path, _branch: &str, _to: &str) -> Result<bool> {
        Ok(false)
    }
}

/// Shells out to the real `git` binary.
pub struct RealGit;

#[async_trait]
impl GitOps for RealGit {
    async fn create_worktree(
        &self,
        repo: &Path,
        branch: &str,
        path: &Path,
        base: &str,
    ) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        run_git(
            repo,
            &worktree_add_args(branch, &path.to_string_lossy(), base),
        )
        .await
        .map(|_| ())
    }

    async fn remove_worktree(&self, repo: &Path, path: &Path) -> Result<()> {
        run_git(repo, &worktree_remove_args(&path.to_string_lossy()))
            .await
            .map(|_| ())
    }

    async fn worktree_add_existing(&self, repo: &Path, branch: &str, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        run_git(
            repo,
            &worktree_add_existing_args(branch, &path.to_string_lossy()),
        )
        .await
        .map(|_| ())
    }

    async fn fetch_pr(&self, repo: &Path, pr_number: u64, local_branch: &str) -> Result<()> {
        run_git_c_locale(repo, &fetch_pr_args(pr_number, local_branch))
            .await
            .map(|_| ())
    }

    async fn fetch_ref(&self, repo: &Path, src: &str, local_branch: &str) -> Result<()> {
        run_git_c_locale(repo, &fetch_ref_args(src, local_branch))
            .await
            .map(|_| ())
    }

    async fn fetch_merge_source(
        &self,
        repo: &Path,
        merge_ref: &str,
        local_branch: &str,
    ) -> Result<()> {
        run_git(repo, &["fetch".into(), "origin".into(), merge_ref.into()]).await?;
        run_git(repo, &branch_to_merge_source_args(local_branch))
            .await
            .map(|_| ())
    }

    async fn worktree_add_detached(&self, repo: &Path, path: &Path, commitish: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        run_git(
            repo,
            &worktree_add_detached_args(&path.to_string_lossy(), commitish),
        )
        .await
        .map(|_| ())
    }

    async fn reset_mixed(&self, dir: &Path, gitref: &str) -> Result<()> {
        run_git(dir, &reset_mixed_args(gitref)).await.map(|_| ())
    }

    async fn rename_branch(&self, dir: &Path, old: &str, new: &str) -> Result<()> {
        run_git(dir, &rename_branch_args(old, new))
            .await
            .map(|_| ())
    }

    async fn local_branches(&self, dir: &Path) -> Result<Vec<String>> {
        Ok(run_git(dir, &list_branches_args())
            .await?
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    async fn list_all_branches(&self, dir: &Path) -> Result<Vec<String>> {
        Ok(run_git(dir, &list_all_branches_args())
            .await?
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    async fn uncommitted_patch(&self, dir: &Path) -> Result<Vec<u8>> {
        run_git_bytes(dir, &uncommitted_patch_args()).await
    }

    async fn apply_patch(&self, dir: &Path, patch: &[u8]) -> Result<()> {
        // `run_git` has no stdin plumbing, so the patch goes through a temp
        // file — outside the worktree, so `git add -A` can never sweep the
        // patch file itself onto the branch.
        let file = std::env::temp_dir().join(format!("usine-{}.patch", uuid::Uuid::new_v4()));
        std::fs::write(&file, patch)?;
        let out = run_git(dir, &apply_patch_args(&file.to_string_lossy())).await;
        let _ = std::fs::remove_file(&file);
        out.map(|_| ())
    }

    async fn untracked_files(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        let out = run_git_bytes(dir, &untracked_files_args()).await?;
        Ok(out
            .split(|b| *b == 0)
            .filter(|entry| !entry.is_empty())
            .map(path_from_bytes)
            .collect())
    }

    async fn delete_branch(&self, repo: &Path, branch: &str) -> Result<()> {
        run_git_c_locale(repo, &delete_branch_args(branch))
            .await
            .map(|_| ())
            .map_err(|e| {
                // Git's refusal wording varies by version ("used by worktree
                // at" vs "checked out at"); name the worktree conflict
                // ourselves so callers can rely on one stable message.
                let msg = e.to_string();
                if msg.contains("checked out at") || msg.contains("worktree") {
                    CoreError::other(format!(
                        "branch '{branch}' is still checked out in a worktree — remove the worktree first ({msg})"
                    ))
                } else {
                    e
                }
            })
    }

    async fn fetch(&self, dir: &Path, remote: &str) -> Result<()> {
        run_git(dir, &fetch_args(remote)).await.map(|_| ())
    }

    async fn merge_ref(&self, dir: &Path, gitref: &str) -> Result<MergeOutcome> {
        run_merge(dir, &merge_args(gitref)).await
    }

    async fn squash_ref(&self, dir: &Path, gitref: &str) -> Result<MergeOutcome> {
        run_merge(dir, &squash_args(gitref)).await
    }

    async fn commit_all(&self, dir: &Path, message: &str) -> Result<bool> {
        run_git(dir, &["add".into(), "-A".into()]).await?;
        // `git commit` exits non-zero when there's nothing to commit; report that
        // as `Ok(false)` (no commit landed) rather than an error, so the caller
        // can distinguish it from a run that actually produced changes.
        let out = timeout(
            GIT_TIMEOUT,
            Command::new("git")
                .current_dir(dir)
                .args(["commit", "--no-verify", "-m", message])
                .output(),
        )
        .await
        .map_err(|_| CoreError::other("git commit timed out"))??;
        if out.status.success() {
            return Ok(true);
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stdout.contains("nothing to commit") || stderr.contains("nothing to commit") {
            return Ok(false);
        }
        Err(CoreError::other(format!(
            "git commit failed: {}",
            stderr.trim()
        )))
    }

    async fn branch_has_commits(&self, dir: &Path, base: &str) -> Result<bool> {
        Ok(!log_subjects(dir, base, "HEAD")?.is_empty())
    }

    async fn ref_has_commits(&self, repo: &Path, gitref: &str, base: &str) -> Result<bool> {
        Ok(!log_subjects(repo, base, gitref)?.is_empty())
    }

    async fn unresolved_conflicts(&self, dir: &Path) -> Result<Vec<String>> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        // `ORIG_HEAD` may not exist (no merge was started here); that listing
        // simply comes back empty, and the other two still cover the tree.
        for args in [
            unmerged_files_z_args(),
            changed_since_args("HEAD"),
            changed_since_args("ORIG_HEAD"),
        ] {
            for entry in run_git_bytes(dir, &args)
                .await
                .unwrap_or_default()
                .split(|b| *b == 0)
                .filter(|e| !e.is_empty())
            {
                let path = path_from_bytes(entry);
                if !candidates.contains(&path) {
                    candidates.push(path);
                }
            }
        }
        // Read the files themselves: only surviving markers prove a path is
        // still unresolved (a binary/unreadable file simply can't carry them).
        Ok(candidates
            .into_iter()
            .filter(|p| {
                std::fs::read_to_string(dir.join(p))
                    .map(|t| holds_conflict_markers(&t))
                    .unwrap_or(false)
            })
            .map(|p| p.to_string_lossy().into_owned())
            .collect())
    }

    async fn discard_changes(&self, dir: &Path) -> Result<()> {
        run_git(dir, &["reset".into(), "--hard".into()]).await?;
        run_git(dir, &["clean".into(), "-fd".into()])
            .await
            .map(|_| ())
    }

    async fn push(&self, dir: &Path, branch: &str) -> Result<()> {
        run_git(
            dir,
            &["push".into(), "-u".into(), "origin".into(), branch.into()],
        )
        .await
        .map(|_| ())
    }

    async fn push_refspec(&self, dir: &Path, remote: &str, refspec: &str) -> Result<()> {
        run_git(dir, &push_refspec_args(remote, refspec))
            .await
            .map(|_| ())
    }

    async fn head_sha(&self, dir: &Path) -> Result<String> {
        Ok(run_git(dir, &head_sha_args()).await?.trim().to_string())
    }

    async fn head_parents(&self, dir: &Path) -> Result<Vec<String>> {
        let r = git2::Repository::open(dir)?;
        let head = r.head()?.peel_to_commit()?;
        Ok(head.parent_ids().map(|id| id.to_string()).collect())
    }

    async fn branch_ahead_of_remote(&self, dir: &Path, branch: &str) -> Result<bool> {
        // No remote-tracking ref (never pushed, or pruned) fails the rev-list;
        // the documented `false` is what the caller wants there.
        let out = run_git(dir, &unpushed_count_args(branch)).await?;
        Ok(out.trim().parse::<u64>().unwrap_or(0) > 0)
    }

    async fn remote_url(&self, dir: &Path, remote: &str) -> Result<String> {
        Ok(run_git(dir, &remote_url_args(remote))
            .await?
            .trim()
            .to_string())
    }

    async fn upstream_changes(&self, dir: &Path, upstream: &str) -> Result<UpstreamChanges> {
        upstream_changes(dir, upstream)
    }

    async fn rewind_unpublished(&self, dir: &Path, branch: &str, to: &str) -> Result<bool> {
        if !can_rewind_unpublished(dir, branch, to)? {
            return Ok(false);
        }
        // `reset --hard` also ends a merge in progress (drops MERGE_HEAD).
        run_git(dir, &["reset".into(), "--hard".into(), to.into()]).await?;
        run_git(dir, &["clean".into(), "-fd".into()]).await?;
        Ok(true)
    }
}

/// No-op git for Phase A so the board flows without a real repo.
pub struct SimGit;

#[async_trait]
impl GitOps for SimGit {
    async fn create_worktree(&self, _: &Path, _: &str, _: &Path, _: &str) -> Result<()> {
        Ok(())
    }
    async fn remove_worktree(&self, _: &Path, _: &Path) -> Result<()> {
        Ok(())
    }
    async fn worktree_add_existing(&self, _: &Path, _: &str, _: &Path) -> Result<()> {
        Ok(())
    }
    async fn worktree_add_detached(&self, _: &Path, _: &Path, _: &str) -> Result<()> {
        Ok(())
    }
    async fn fetch_pr(&self, _: &Path, _: u64, _: &str) -> Result<()> {
        Ok(())
    }
    async fn fetch_ref(&self, _: &Path, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn reset_mixed(&self, _: &Path, _: &str) -> Result<()> {
        Ok(())
    }
    async fn rename_branch(&self, _: &Path, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn delete_branch(&self, _: &Path, _: &str) -> Result<()> {
        Ok(())
    }
    async fn fetch(&self, _: &Path, _: &str) -> Result<()> {
        Ok(())
    }
    async fn merge_ref(&self, _: &Path, _: &str) -> Result<MergeOutcome> {
        Ok(MergeOutcome::Clean)
    }
    async fn commit_all(&self, _: &Path, _: &str) -> Result<bool> {
        // Pretend the run committed so the sim flow advances.
        Ok(true)
    }
    async fn push(&self, _: &Path, _: &str) -> Result<()> {
        Ok(())
    }
}

/// Run a `git merge` variant (`args`) in `dir`, telling a conflict apart from
/// a genuine failure — shared by [`GitOps::merge_ref`] and
/// [`GitOps::squash_ref`].
async fn run_merge(dir: &Path, args: &[String]) -> Result<MergeOutcome> {
    let had_merge = merge_in_progress(dir).await;
    let Err(e) = run_git(dir, args).await else {
        return Ok(MergeOutcome::Clean);
    };
    // `git merge` exits non-zero both for a conflict and for a genuine
    // failure (dirty tree, unknown ref, a merge already in progress). Only
    // unmerged paths distinguish the two — without them, the worktree isn't
    // mid-merge and there's nothing for an agent to resolve, so report the
    // original error rather than sending it into an empty conflict.
    // `-z`: the paths go straight into the agent's brief, and a C-quoted
    // `"cr\303\251\303\251.txt"` names no file it could open.
    let files: Vec<String> = run_git_bytes(dir, &unmerged_files_z_args())
        .await
        .unwrap_or_default()
        .split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .map(|e| path_from_bytes(e).to_string_lossy().into_owned())
        .collect();
    if files.is_empty() {
        // A third case: the merge itself went through but its commit step
        // failed (a hook `--no-verify` doesn't skip, like
        // `prepare-commit-msg`; gpg signing). Git then leaves `MERGE_HEAD`
        // and the incoming changes staged, which every later step reads as
        // uncommitted work. Roll back a merge *this call* started; one that
        // was already in progress (an agent's unfinished conflict
        // resolution) is the caller's to deal with.
        if !had_merge && merge_in_progress(dir).await {
            let _ = run_git(dir, &["merge".into(), "--abort".into()]).await;
        }
        return Err(e);
    }
    Ok(MergeOutcome::Conflicted(files))
}

async fn run_git(cwd: &Path, args: &[String]) -> Result<String> {
    Ok(String::from_utf8_lossy(&run_git_bytes(cwd, args).await?).to_string())
}

/// Like [`run_git`], but with git's messages forced to untranslated English
/// (`LC_ALL=C`), for commands whose failure text callers match on ("couldn't
/// find remote ref", "checked out at") — a localized git would otherwise
/// slip past those checks. Kept off the general path so hooks run by e.g.
/// `commit` still see the user's locale.
async fn run_git_c_locale(cwd: &Path, args: &[String]) -> Result<String> {
    Ok(String::from_utf8_lossy(&run_git_inner(cwd, args, true).await?).to_string())
}

/// Like [`run_git`], but hands back stdout untouched — for output that must
/// stay byte-exact (patches, `-z` path listings), where a lossy UTF-8 pass
/// would corrupt non-UTF-8 content.
async fn run_git_bytes(cwd: &Path, args: &[String]) -> Result<Vec<u8>> {
    run_git_inner(cwd, args, false).await
}

async fn run_git_inner(cwd: &Path, args: &[String], c_locale: bool) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd).args(args).kill_on_drop(true);
    if c_locale {
        cmd.env("LC_ALL", "C").env_remove("LANGUAGE");
    }
    let out = timeout(
        GIT_TIMEOUT,
        // `kill_on_drop`: on a timeout the future is dropped, and the git
        // process must die with it — a merge left running would race the
        // `merge --abort` cleanup in `run_merge`.
        cmd.output(),
    )
    .await
    .map_err(|_| {
        CoreError::other(format!(
            "git {} timed out after {}s",
            args.join(" "),
            GIT_TIMEOUT.as_secs()
        ))
    })??;
    if !out.status.success() {
        return Err(CoreError::other(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

/// A repo-relative path from git's raw (`-z`) output bytes. On Unix, paths are
/// bytes and convert losslessly; elsewhere fall back to lossy UTF-8.
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).to_string())
    }
}

// --- read-only inspection (git2) -------------------------------------------

/// Current branch shorthand of a repo/worktree, for UI display.
pub fn current_branch(repo: &Path) -> Result<String> {
    let r = git2::Repository::open(repo)?;
    let head = r.head()?;
    Ok(head.shorthand().unwrap_or("HEAD").to_string())
}

/// The URL of the repo's `origin` remote, if it has one — read from the git
/// config directly, so it's cheap enough to ask on every forge resolution.
pub fn origin_url(repo: &Path) -> Option<String> {
    let r = git2::Repository::open(repo).ok()?;
    let remote = r.find_remote("origin").ok()?;
    remote.url().ok().map(str::to_string)
}

/// The branch new worktrees should fork from (and PRs should target).
///
/// Prefers `dev` — the user's integration branch — then `main`/`master`, then
/// whatever HEAD currently points at. Falls back to `dev` when the repo can't
/// be inspected so the stated default still wins. A name is only returned if a
/// matching local *or* remote-tracking branch actually exists, so we never try
/// to branch off a `dev` that isn't there.
pub fn detect_base_branch(repo: &Path) -> String {
    if let Ok(r) = git2::Repository::open(repo) {
        for name in ["dev", "main", "master"] {
            let exists = r.find_branch(name, git2::BranchType::Local).is_ok()
                || r.revparse_single(&format!("origin/{name}")).is_ok();
            if exists {
                return name.to_string();
            }
        }
    }
    // No conventional integration branch found: fall back to the current branch,
    // else the stated default.
    current_branch(repo).unwrap_or_else(|_| "dev".to_string())
}

/// Resolve a ref name to an Oid, tolerating a bare branch name that only exists
/// as a remote-tracking branch (`origin/<name>`).
fn resolve_oid(r: &git2::Repository, name: &str) -> Result<git2::Oid> {
    let obj = r
        .revparse_single(name)
        .or_else(|_| r.revparse_single(&format!("origin/{name}")))?;
    Ok(obj.id())
}

/// The ref a *contributor's* PR should be diffed against: `origin/<base>` when
/// that remote-tracking branch exists, else `base` unchanged.
///
/// Deliberately the opposite preference from [`resolve_oid`]. A local branch
/// named `dev` is an artifact of the user's own checkout and can sit arbitrarily
/// far behind the remote; taking the merge base against it puts the fork point
/// back before everything merged into `dev` since the last pull, so the PR's
/// diff swells with other people's already-merged commits. The forge computes
/// the PR diff against the *remote* base, and so must we.
///
/// Only meaningful right after the remote has been fetched — see the callers.
pub fn remote_tracking_base(repo: &Path, base: &str) -> String {
    let remote = format!("origin/{base}");
    match git2::Repository::open(repo) {
        Ok(r) if r.revparse_single(&remote).is_ok() => remote,
        _ => base.to_string(),
    }
}

/// The best common ancestor of `base` and `head`, as a hex Oid string. Used to
/// diff a branch against where it forked from `base`.
pub fn merge_base(repo: &Path, base: &str, head: &str) -> Result<String> {
    let r = git2::Repository::open(repo)?;
    let base_oid = resolve_oid(&r, base)?;
    let head_oid = resolve_oid(&r, head)?;
    Ok(r.merge_base(base_oid, head_oid)?.to_string())
}

/// The subjects of the commits on `head` since its merge base with `base`,
/// newest first. Empty when `head` sits on (or behind) `base` — the signal the
/// adopt flow uses to refuse an empty adoption. Both names tolerate bare branch
/// names that only exist as `origin/<name>` (see [`resolve_oid`]).
pub fn log_subjects(repo: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let r = git2::Repository::open(repo)?;
    let base_oid = resolve_oid(&r, base)?;
    let head_oid = resolve_oid(&r, head)?;
    let fork = r.merge_base(base_oid, head_oid)?;
    walk_subjects(&r, head_oid, fork)
}

/// The subjects of the commits reachable from `push` but not from `hide`,
/// newest first.
fn walk_subjects(r: &git2::Repository, push: git2::Oid, hide: git2::Oid) -> Result<Vec<String>> {
    let mut walk = r.revwalk()?;
    walk.push(push)?;
    walk.hide(hide)?;
    let mut subjects = Vec::new();
    for oid in walk {
        let commit = r.find_commit(oid?)?;
        subjects.push(
            commit
                .summary()
                .ok()
                .flatten()
                .unwrap_or("(no message)")
                .to_string(),
        );
    }
    Ok(subjects)
}

/// What `upstream` holds that `repo`'s HEAD doesn't — see [`UpstreamChanges`].
/// The subjects hide HEAD itself rather than the fork point, so an earlier
/// merge of the same base doesn't re-list what already came in; the files are
/// diffed from the fork point, which after such a merge is that merge's base
/// tip.
pub fn upstream_changes(repo: &Path, upstream: &str) -> Result<UpstreamChanges> {
    let r = git2::Repository::open(repo)?;
    let up = resolve_oid(&r, upstream)?;
    let head = r.head()?.peel_to_commit()?.id();
    let subjects = walk_subjects(&r, up, head)?;
    if subjects.is_empty() {
        return Ok(UpstreamChanges::default());
    }
    let fork = r.merge_base(up, head)?;
    let tree = |oid: git2::Oid| r.find_commit(oid).and_then(|c| c.tree());
    let fork_tree = tree(fork)?;
    let paths = |to: git2::Oid| -> Result<std::collections::BTreeSet<String>> {
        let diff = r.diff_tree_to_tree(Some(&fork_tree), Some(&tree(to)?), None)?;
        let mut out = std::collections::BTreeSet::new();
        for delta in diff.deltas() {
            for f in [delta.old_file(), delta.new_file()] {
                if let Some(p) = f.path() {
                    out.insert(p.to_string_lossy().into_owned());
                }
            }
        }
        Ok(out)
    };
    let files = paths(up)?;
    let ours = paths(head)?;
    Ok(UpstreamChanges {
        subjects,
        overlap: files.intersection(&ours).cloned().collect(),
        files: files.into_iter().collect(),
    })
}

/// Whether hard-resetting `repo`'s HEAD to `to` would drop only unpublished
/// history — see [`GitOps::rewind_unpublished`].
fn can_rewind_unpublished(repo: &Path, branch: &str, to: &str) -> Result<bool> {
    let r = git2::Repository::open(repo)?;
    let head = r.head()?.peel_to_commit()?.id();
    let to = r.revparse_single(to)?.peel_to_commit()?.id();
    let within = |tip: git2::Oid, anc: git2::Oid| -> Result<bool> {
        Ok(tip == anc || r.graph_descendant_of(tip, anc)?)
    };
    if !within(head, to)? {
        return Ok(false);
    }
    let published = match r.revparse_single(&format!("refs/remotes/origin/{branch}")) {
        Ok(obj) => Some(obj.peel_to_commit()?.id()),
        Err(_) => None,
    };
    // Nothing in `to..HEAD` is published iff everything HEAD shares with the
    // tracking ref is already within `to` — whether or not the ref has since
    // moved on with commits of its own (a push to the PR branch).
    let Some(tip) = published else {
        return Ok(true);
    };
    match r.merge_base(head, tip) {
        Ok(shared) => within(to, shared),
        Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// The working tree that has local `branch` checked out — the main checkout or
/// any linked worktree — or `None` when nothing does (or the branch is
/// remote-only). Pairs with [`is_dirty`] for the adopt flow's dirty probe, and
/// tells retire-original that deleting would fail.
pub fn checkout_of_branch(repo: &Path, branch: &str) -> Option<PathBuf> {
    let r = git2::Repository::open(repo).ok()?;
    let refname = format!("refs/heads/{branch}");
    let head_is_branch = |repo: &git2::Repository| {
        repo.head()
            .ok()
            .and_then(|h| h.name().ok().map(|n| n == refname))
            .unwrap_or(false)
    };
    if head_is_branch(&r) {
        return r.workdir().map(Path::to_path_buf);
    }
    for name in r.worktrees().ok()?.iter().flatten().flatten() {
        let Ok(wt) = r.find_worktree(name) else {
            continue;
        };
        if let Ok(wr) = git2::Repository::open(wt.path()) {
            if head_is_branch(&wr) {
                return Some(wt.path().to_path_buf());
            }
        }
    }
    None
}

/// How a local branch's tip relates to another ref's (typically its
/// `origin/` twin), from the local branch's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    Same,
    /// `local` is an ancestor of `remote`: a fast-forward catches it up.
    Behind,
    /// `remote` is an ancestor of `local`: it holds unpushed commits.
    Ahead,
    /// Each side has commits the other lacks.
    Diverged,
}

/// How `local`'s tip relates to `remote`'s, or `None` when either doesn't
/// resolve. Both are rev-parsed as given — no `origin/` fallback — so a
/// missing local branch reads as `None`, never as its remote twin.
pub fn branch_relation(repo: &Path, local: &str, remote: &str) -> Option<Relation> {
    let r = git2::Repository::open(repo).ok()?;
    let local = r.revparse_single(local).ok()?.peel_to_commit().ok()?.id();
    let remote = r.revparse_single(remote).ok()?.peel_to_commit().ok()?.id();
    Some(if local == remote {
        Relation::Same
    } else if r.graph_descendant_of(remote, local).ok()? {
        Relation::Behind
    } else if r.graph_descendant_of(local, remote).ok()? {
        Relation::Ahead
    } else {
        Relation::Diverged
    })
}

/// Point local `branch` at `target` (`git branch -f`), creating it if needed.
/// Only for fast-forwarding a branch that is checked out nowhere — git2 would
/// happily move a checked-out branch's ref out from under its working tree.
pub fn force_branch(repo: &Path, branch: &str, target: &str) -> Result<()> {
    let r = git2::Repository::open(repo)?;
    let commit = r.revparse_single(target)?.peel_to_commit()?;
    r.branch(branch, &commit, true)?;
    Ok(())
}

/// The commit `refname` points at, as a hex sha — resolved exactly as given
/// (no `origin/` fallback, unlike [`commitish_exists`]), or `None` when it
/// doesn't resolve.
pub fn ref_sha(repo: &Path, refname: &str) -> Option<String> {
    let r = git2::Repository::open(repo).ok()?;
    let commit = r.revparse_single(refname).ok()?.peel_to_commit().ok()?;
    Some(commit.id().to_string())
}

/// Move local `branch` from commit `expected_old` to commit `new` — an atomic
/// compare-and-swap that fails when the branch no longer points at
/// `expected_old`, so a branch that moved meanwhile is never overwritten. Like
/// [`force_branch`], only for a branch that is checked out nowhere.
pub fn advance_branch(repo: &Path, branch: &str, expected_old: &str, new: &str) -> Result<()> {
    let r = git2::Repository::open(repo)?;
    // Resolved rather than parsed: callers may hold abbreviated shas.
    let old = r.revparse_single(expected_old)?.peel_to_commit()?.id();
    let new = r.revparse_single(new)?.peel_to_commit()?.id();
    r.reference_matching(
        &format!("refs/heads/{branch}"),
        new,
        true,
        old,
        "usine: merge without PR",
    )?;
    Ok(())
}

/// Fast-forward the branch checked out in `dir` to `gitref` (`git merge
/// --ff-only`). Git refuses when the branch has moved past `gitref`'s history
/// or when the update would overwrite the checkout's uncommitted changes.
pub async fn merge_ff_only(dir: &Path, gitref: &str) -> Result<()> {
    run_git(dir, &["merge".into(), "--ff-only".into(), gitref.into()])
        .await
        .map(|_| ())
}

/// Whether `name` resolves to a commit in the repo (tolerating bare branch
/// names that only exist as `origin/<name>`).
pub fn commitish_exists(repo: &Path, name: &str) -> bool {
    git2::Repository::open(repo)
        .ok()
        .is_some_and(|r| resolve_oid(&r, name).is_ok())
}

/// Whether the working tree has uncommitted changes — matching exactly what
/// `git status` reports (tracked modifications *and* untracked files).
///
/// This shells out instead of using `git2` on purpose: libgit2's status can
/// diverge from the CLI (`.gitattributes`/CRLF clean-smudge filters, a racy
/// index stat-cache, ignored/nested-worktree handling), which made it report a
/// clean tree as dirty. `git status --porcelain` is the source of truth the
/// user sees, and this is not a hot UI path, so the process spawn is fine.
pub async fn is_dirty(repo: &Path) -> Result<bool> {
    let out = run_git(repo, &["status".into(), "--porcelain".into()]).await?;
    Ok(!out.trim().is_empty())
}

/// Whether a `git merge` is in progress in `dir` (`MERGE_HEAD` exists).
/// Asks git rather than probing `.git/MERGE_HEAD`, which in a linked worktree
/// lives under the main repo's `worktrees/<name>/`.
pub async fn merge_in_progress(dir: &Path) -> bool {
    let args: Vec<String> = ["rev-parse", "-q", "--verify", "MERGE_HEAD"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    run_git(dir, &args).await.is_ok()
}

/// Make git ignore `patterns` in every checkout of the repo `worktree` belongs
/// to, by appending them to the shared `info/exclude` — never the project's
/// `.gitignore`, because these are usine runtime artifacts (the preview info /
/// port-offset files written into card worktrees), not project files. Without
/// this a `git add -A` — finalize's auto-commit, or one the agent runs itself —
/// would sweep them onto the card's branch. Best-effort: on failure the caller
/// proceeds without the guard.
pub async fn ensure_excluded(worktree: &Path, patterns: &[&str]) {
    let args: Vec<String> = [
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "info/exclude",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let Ok(out) = run_git(worktree, &args).await else {
        return;
    };
    let path = PathBuf::from(out.trim());
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let additions = exclude_additions(&existing, patterns);
    if additions.is_empty() {
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut content = existing;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    for p in additions {
        content.push_str(&p);
        content.push('\n');
    }
    let _ = std::fs::write(&path, content);
}

/// The subset of `patterns` not already present (as whole lines) in an exclude
/// file's `existing` content.
fn exclude_additions(existing: &str, patterns: &[&str]) -> Vec<String> {
    patterns
        .iter()
        .filter(|p| !existing.lines().any(|l| l.trim() == **p))
        .map(|p| p.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_relation_reads_all_four_shapes() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t.dev"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&["branch", "same"]);
        git(&["branch", "behind"]);
        git(&["commit", "-q", "--allow-empty", "-m", "tip"]);
        git(&["branch", "ahead"]);
        git(&["branch", "-f", "remote", "HEAD~1"]);
        git(&["checkout", "-q", "-b", "diverged", "HEAD~1"]);
        git(&["commit", "-q", "--allow-empty", "-m", "side"]);
        git(&["checkout", "-q", "-"]);
        // `remote` sits at base; `HEAD`'s branch holds `tip` on top of it.
        assert_eq!(
            branch_relation(repo, "same", "remote"),
            Some(Relation::Same)
        );
        assert_eq!(
            branch_relation(repo, "behind", "ahead"),
            Some(Relation::Behind)
        );
        assert_eq!(
            branch_relation(repo, "ahead", "remote"),
            Some(Relation::Ahead)
        );
        assert_eq!(
            branch_relation(repo, "diverged", "ahead"),
            Some(Relation::Diverged)
        );
        assert_eq!(branch_relation(repo, "missing", "remote"), None);

        force_branch(repo, "behind", "ahead").unwrap();
        assert_eq!(
            branch_relation(repo, "behind", "ahead"),
            Some(Relation::Same)
        );
    }

    /// A scratch repo with `main` and a `feature` branch forked from it, plus a
    /// `git` runner returning stdout.
    fn fork_fixture() -> (tempfile::TempDir, impl Fn(&[&str]) -> String) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().to_path_buf();
        let git = move |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@t.dev"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "commit.gpgsign", "false"]);
        let write = |dir: &Path, f: &str, body: &str| std::fs::write(dir.join(f), body).unwrap();
        write(tmp.path(), "shared.rs", "a\n");
        write(tmp.path(), "other.rs", "o\n");
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "base"]);
        git(&["checkout", "-q", "-b", "feature"]);
        write(tmp.path(), "shared.rs", "a\nmine\n");
        git(&["commit", "-q", "-am", "card work"]);
        git(&["checkout", "-q", "main"]);
        write(tmp.path(), "other.rs", "o\nup\n");
        git(&["commit", "-q", "-am", "other"]);
        write(tmp.path(), "shared.rs", "up\na\n");
        git(&["commit", "-q", "-am", "rename helper"]);
        git(&["checkout", "-q", "feature"]);
        (tmp, git)
    }

    #[test]
    fn upstream_changes_lists_subjects_files_and_overlap() {
        let (tmp, git) = fork_fixture();
        let up = upstream_changes(tmp.path(), "main").unwrap();
        assert_eq!(up.subjects, vec!["rename helper", "other"]);
        assert_eq!(up.files, vec!["other.rs", "shared.rs"]);
        assert_eq!(up.overlap, vec!["shared.rs"]);

        // Right after merging, nothing is left upstream.
        git(&["merge", "-q", "--no-edit", "main"]);
        assert_eq!(
            upstream_changes(tmp.path(), "main").unwrap(),
            UpstreamChanges::default()
        );

        // A later upstream commit lists only itself, not what the earlier
        // merge already brought in.
        git(&["checkout", "-q", "main"]);
        std::fs::write(tmp.path().join("new.rs"), "n\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "add new"]);
        git(&["checkout", "-q", "feature"]);
        let up = upstream_changes(tmp.path(), "main").unwrap();
        assert_eq!(up.subjects, vec!["add new"]);
        assert_eq!(up.files, vec!["new.rs"]);
        assert!(up.overlap.is_empty());
    }

    #[tokio::test]
    async fn rewind_unpublished_rewinds_only_unshared_history() {
        let (tmp, git) = fork_fixture();
        let dir = tmp.path();
        let pre = git(&["rev-parse", "HEAD"]);
        git(&["merge", "-q", "--no-edit", "main"]);
        let merged = git(&["rev-parse", "HEAD"]);

        // Published past `to`: the tracking ref holds the merge — refuse.
        git(&["update-ref", "refs/remotes/origin/feature", &merged]);
        assert!(!RealGit
            .rewind_unpublished(dir, "feature", &pre)
            .await
            .unwrap());
        assert_eq!(git(&["rev-parse", "HEAD"]), merged);

        // `to` isn't an ancestor of HEAD — refuse.
        let side = git(&["rev-parse", "main"]);
        git(&["update-ref", "-d", "refs/remotes/origin/feature"]);
        git(&["checkout", "-q", "-b", "elsewhere", &pre]);
        assert!(!RealGit
            .rewind_unpublished(dir, "elsewhere", &side)
            .await
            .unwrap());
        git(&["checkout", "-q", "feature"]);

        // Published only up to `to` (or not at all): rewind.
        git(&["update-ref", "refs/remotes/origin/feature", &pre]);
        std::fs::write(dir.join("stray.txt"), "x").unwrap();
        assert!(RealGit
            .rewind_unpublished(dir, "feature", &pre)
            .await
            .unwrap());
        assert_eq!(git(&["rev-parse", "HEAD"]), pre);
        assert!(!dir.join("stray.txt").exists());

        // Someone else pushed to the branch since (the tracking ref moved on
        // past `pre`, on a line of its own): the merge still isn't published.
        git(&["merge", "-q", "--no-edit", "main"]);
        let merged = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "-b", "theirs", &pre]);
        std::fs::write(dir.join("theirs.txt"), "t").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "their push"]);
        let theirs = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "feature"]);
        git(&["update-ref", "refs/remotes/origin/feature", &theirs]);
        assert_eq!(git(&["rev-parse", "HEAD"]), merged);
        assert!(RealGit
            .rewind_unpublished(dir, "feature", &pre)
            .await
            .unwrap());
        assert_eq!(git(&["rev-parse", "HEAD"]), pre);
    }

    #[test]
    fn push_refspec_sets_no_upstream() {
        let args = push_refspec_args("origin", "usine-review/12:feat/x");
        assert_eq!(args, vec!["push", "origin", "usine-review/12:feat/x"]);
        assert!(!args.iter().any(|a| a == "-u"));
    }

    #[test]
    fn fork_push_url_keeps_the_origin_transport() {
        assert_eq!(
            fork_push_url("git@github.com:me/repo.git", "octocat/repo"),
            "git@github.com:octocat/repo.git"
        );
        assert_eq!(
            fork_push_url("ssh://git@github.com/me/repo.git", "octocat/repo"),
            "git@github.com:octocat/repo.git"
        );
        assert_eq!(
            fork_push_url("https://github.com/me/repo.git", "octocat/repo"),
            "https://github.com/octocat/repo.git"
        );
        // No origin URL to read → HTTPS, which needs no key loaded.
        assert_eq!(
            fork_push_url("", "octocat/repo"),
            "https://github.com/octocat/repo.git"
        );
    }

    #[test]
    fn exclude_additions_skips_present_lines() {
        let existing = "# usine\n.wt-offset\n";
        assert_eq!(
            exclude_additions(existing, &[".wt-offset", ".usine-preview.json"]),
            vec![".usine-preview.json".to_string()]
        );
        // Idempotent: everything present → nothing to add.
        assert!(exclude_additions(".usine-preview.json\n.wt-offset\n", &[".wt-offset"]).is_empty());
        assert_eq!(exclude_additions("", &[".wt-offset"]), vec![".wt-offset"]);
    }

    #[test]
    fn worktree_add_is_well_formed() {
        let args = worktree_add_args("usine/feat", "/repo/.usine/wt/abc", "origin/main");
        assert_eq!(args[0], "worktree");
        assert_eq!(args[1], "add");
        assert!(args.contains(&"--no-track".to_string()));
        assert!(args.contains(&"-b".to_string()));
        assert!(args.contains(&"usine/feat".to_string()));
        assert_eq!(args.last().unwrap(), "origin/main");
    }

    #[test]
    fn reset_mixed_is_well_formed() {
        assert_eq!(
            reset_mixed_args("abc123"),
            vec!["reset", "--mixed", "abc123"]
        );
    }

    #[test]
    fn sanitize_strips_what_git_rejects() {
        assert_eq!(sanitize_branch_name("  feat/add oauth  "), "feat/add-oauth");
        assert_eq!(
            sanitize_branch_name("feat/a~b^c:d?e*f[g\\h"),
            "feat/a-b-c-d-e-f-g-h"
        );
        assert_eq!(sanitize_branch_name("feat//a..b"), "feat/a.b");
        assert_eq!(sanitize_branch_name("/feat/-thing-/"), "feat/thing");
        assert_eq!(sanitize_branch_name("feat/thing.lock"), "feat/thing");
        // `@{` is illegal in a ref; the digits it wrapped are harmless to keep.
        assert_eq!(sanitize_branch_name("feat/x@{1}"), "feat/x-1");
    }

    /// `JIRA-123/…` is a real convention — sanitising must not lowercase it.
    #[test]
    fn sanitize_preserves_case() {
        assert_eq!(
            sanitize_branch_name("JIRA-123/Fix-Thing"),
            "JIRA-123/Fix-Thing"
        );
    }

    /// Nothing usable left is reported as empty, not as a bogus name.
    #[test]
    fn sanitize_can_come_back_empty() {
        assert_eq!(sanitize_branch_name("///"), "");
        assert_eq!(sanitize_branch_name("@"), "");
        assert_eq!(sanitize_branch_name("   "), "");
    }

    /// The bug: an existing `fix/` directory captures a requested `Fix/` on a
    /// case-insensitive filesystem, so ask for the name git would really create.
    #[test]
    fn canonicalize_adopts_an_existing_directorys_case() {
        let existing = vec!["fix/some-other".to_string(), "main".to_string()];
        assert_eq!(
            canonicalize_branch_case("Fix/displayed-last-name-ordering", &existing),
            "fix/displayed-last-name-ordering"
        );
    }

    /// The leaf is a file, not a directory — `git branch -m` reports a collision
    /// there honestly, so it must be left alone.
    #[test]
    fn canonicalize_leaves_the_leaf_alone() {
        let existing = vec!["feat/bar".to_string()];
        assert_eq!(canonicalize_branch_case("feat/Bar", &existing), "feat/Bar");
    }

    #[test]
    fn canonicalize_is_a_no_op_without_a_collision() {
        let existing = vec!["fix/other".to_string()];
        assert_eq!(
            canonicalize_branch_case("Feat/thing", &existing),
            "Feat/thing"
        );
        assert_eq!(
            canonicalize_branch_case("fix/thing", &existing),
            "fix/thing"
        );
        assert_eq!(
            canonicalize_branch_case("standalone", &existing),
            "standalone"
        );
        assert_eq!(canonicalize_branch_case("Fix/thing", &[]), "Fix/thing");
    }

    /// Only a directory sharing the same parent path can capture a segment.
    #[test]
    fn canonicalize_matches_nested_directories_by_parent() {
        let existing = vec!["team/fix/other".to_string(), "Fix/elsewhere".to_string()];
        assert_eq!(
            canonicalize_branch_case("team/Fix/thing", &existing),
            "team/fix/thing"
        );
        // `Fix/elsewhere` lives at the root, so it can't capture `a/Fix/…`.
        assert_eq!(
            canonicalize_branch_case("a/Fix/thing", &existing),
            "a/Fix/thing"
        );
    }

    #[test]
    fn list_branches_reports_real_names() {
        assert_eq!(
            list_branches_args(),
            vec!["for-each-ref", "--format=%(refname:short)", "refs/heads/"]
        );
    }

    #[test]
    fn rename_branch_is_well_formed() {
        assert_eq!(
            rename_branch_args("usine/old", "feat/new"),
            vec!["branch", "-m", "usine/old", "feat/new"]
        );
    }

    /// `-d` refuses a squash-merged branch (its commits never land on base as-is).
    #[test]
    fn delete_branch_forces() {
        assert_eq!(
            delete_branch_args("feat/licensee-deletion"),
            vec!["branch", "-D", "feat/licensee-deletion"]
        );
    }

    /// `--no-edit`: a merge that opens `$EDITOR` in a headless worktree hangs
    /// until the git timeout kills it.
    #[test]
    fn merge_never_opens_an_editor_or_runs_hooks() {
        assert_eq!(
            merge_args("origin/dev"),
            vec!["merge", "--no-edit", "--no-verify", "origin/dev"]
        );
    }

    #[test]
    fn squash_stages_without_committing() {
        assert_eq!(
            squash_args("usine/feat"),
            vec!["merge", "--squash", "usine/feat"]
        );
    }

    #[test]
    fn advance_branch_is_a_compare_and_swap() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let one = git(&["rev-parse", "HEAD"]);
        git(&["commit", "-q", "--allow-empty", "-m", "two"]);
        let two = git(&["rev-parse", "HEAD"]);
        git(&["branch", "side", &one]);

        advance_branch(repo, "side", &one, &two).unwrap();
        assert_eq!(git(&["rev-parse", "side"]), two);
        // `side` no longer sits at `one`: a stale swap must not move it.
        assert!(advance_branch(repo, "side", &one, &one).is_err());
        assert_eq!(git(&["rev-parse", "side"]), two);
    }

    /// Fetching the remote wholesale (not `fetch origin dev`) is what refreshes
    /// `origin/dev` itself, which is the ref the merge then names.
    #[test]
    fn fetch_takes_no_refspec() {
        assert_eq!(fetch_args("origin"), vec!["fetch", "origin"]);
    }

    /// `-z` is load-bearing on both listings: without it git C-quotes any path
    /// with a non-ASCII or special character, and the quoted string names no
    /// real file — the marker scan would read nothing and call it resolved.
    #[test]
    fn conflict_scan_listings_are_nul_separated() {
        assert_eq!(
            changed_since_args("ORIG_HEAD"),
            vec!["diff", "--name-only", "-z", "ORIG_HEAD"]
        );
        let unmerged = unmerged_files_z_args();
        assert_eq!(unmerged[0], "diff");
        assert!(unmerged.iter().any(|a| a == "-z"));
        assert!(unmerged.iter().any(|a| a == "--diff-filter=U"));
        assert!(unmerged.iter().any(|a| a == "--name-only"));
    }

    /// Both halves must be present: a lone `<<<<<<<` in prose (or a test
    /// fixture describing conflicts) isn't an unresolved merge.
    #[test]
    fn conflict_markers_need_both_halves() {
        assert!(holds_conflict_markers(
            "a\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> origin/dev\n"
        ));
        assert!(!holds_conflict_markers("<<<<<<< HEAD\nours only\n"));
        assert!(!holds_conflict_markers("a\nb\n"));
        // Markers are line-leading; a mention inside a sentence is not one.
        assert!(!holds_conflict_markers("we saw <<<<<<< and >>>>>>> here\n"));
    }

    #[test]
    fn worktree_add_existing_omits_new_branch_flag() {
        let args = worktree_add_existing_args("usine-review/42", "/wt/review-42");
        assert_eq!(args[0], "worktree");
        assert_eq!(args[1], "add");
        assert!(!args.contains(&"-b".to_string()));
        assert_eq!(args[2], "/wt/review-42");
        assert_eq!(args[3], "usine-review/42");
    }

    #[test]
    fn fetch_pr_uses_pull_head_refspec() {
        let args = fetch_pr_args(42, "usine-review/42");
        assert_eq!(args[0], "fetch");
        assert_eq!(args[1], "origin");
        assert_eq!(args[2], "+pull/42/head:usine-review/42");
    }

    /// The picker's listing must cover remote-tracking branches too — a branch
    /// pushed from another machine has no local ref to adopt from.
    #[test]
    fn list_all_branches_covers_local_and_origin() {
        assert_eq!(
            list_all_branches_args(),
            vec![
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads/",
                "refs/remotes/origin/"
            ]
        );
    }

    /// `--binary` so an adopted image/asset change survives the patch round-trip.
    #[test]
    fn uncommitted_patch_is_binary_safe() {
        assert_eq!(uncommitted_patch_args(), vec!["diff", "HEAD", "--binary"]);
    }

    #[test]
    fn apply_patch_is_well_formed() {
        assert_eq!(
            apply_patch_args("/tmp/x.patch"),
            vec!["apply", "--whitespace=nowarn", "/tmp/x.patch"]
        );
    }

    /// `--exclude-standard` keeps ignored files (build output, node_modules)
    /// out of an adopted dirty snapshot; `-z` keeps non-ASCII paths from being
    /// C-quoted by `core.quotePath`.
    #[test]
    fn untracked_files_respects_ignores() {
        assert_eq!(
            untracked_files_args(),
            vec!["ls-files", "--others", "--exclude-standard", "-z"]
        );
    }

    #[test]
    fn worktree_add_detached_is_well_formed() {
        let args = worktree_add_detached_args("/wt/selfreview", "usine/feat");
        assert_eq!(&args[0..3], &["worktree", "add", "--detach"]);
        assert_eq!(args[3], "/wt/selfreview");
        assert_eq!(args[4], "usine/feat");
    }
}

//! Native git operations, implemented on top of libgit2 (via the `git2`
//! crate).

use crate::config::Config;
use anyhow::{bail, Context, Result};
use git2::{
    BranchType, Cred, CredentialType, FetchOptions, PushOptions, RemoteCallbacks, Repository,
    ResetType, StatusOptions,
};
use std::path::Path;

/// Resolve the author/committer signature for commits and tags.
///
/// Privacy mode — enabled by the `GHX_PRIVATE_EMAIL` environment variable or the
/// persisted `private_email` config flag — replaces the git-config identity with
/// the **authenticated user's own** GitHub name and no-reply address
/// (`<login>@users.noreply.github.com`), so a real email address is never written
/// into commit history. Off by default.
pub fn ghx_signature(repo: &Repository) -> Result<git2::Signature<'static>> {
    let env_on = std::env::var("GHX_PRIVATE_EMAIL")
        .map(|val| !val.is_empty() && val != "0" && val.to_lowercase() != "false")
        .unwrap_or(false);
    let cfg = Config::load().ok();
    let cfg_on = cfg.as_ref().map(|item| item.private_email).unwrap_or(false);
    if env_on || cfg_on {
        if let Some(login) = cfg
            .and_then(|item| item.username)
            .filter(|name| !name.is_empty())
        {
            let email = format!("{login}@users.noreply.github.com");
            return git2::Signature::now(&login, &email)
                .context("building private-email signature");
        }
        bail!(
            "private_email is enabled, but no ghx username is stored — run `ghx auth login` first"
        );
    }
    repo.signature()
        .context("could not determine author identity — set user.name/user.email (via `ghx config`)")
}

/// The owner/repo of a GitHub remote, plus the open repository handle.
pub struct GhRepo {
    pub owner: String,
    pub name: String,
}

impl GhRepo {
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// Detect the current repo from the `origin` remote of the repository
    /// containing the current directory.
    pub fn detect() -> Result<GhRepo> {
        let repo = open_current()?;
        let remote = repo
            .find_remote("origin")
            .context("no 'origin' remote configured — are you in a git repository?")?;
        let url = remote
            .url()
            .context("'origin' remote has no URL")?
            .to_string();
        Self::parse(&url)
            .with_context(|| format!("could not parse GitHub owner/repo from remote url: {url}"))
    }

    pub fn parse(url: &str) -> Option<GhRepo> {
        let trimmed = url.trim().trim_end_matches('/').trim_end_matches(".git");

        let rest = if let Some(remainder) = trimmed.strip_prefix("git@github.com:") {
            remainder
        } else if let Some(remainder) = trimmed
            .strip_prefix("https://github.com/")
            .or_else(|| trimmed.strip_prefix("http://github.com/"))
            .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))
        {
            remainder
        } else {
            return None;
        };

        let mut parts = rest.splitn(2, '/');
        let owner = parts.next().filter(|segment| !segment.is_empty())?;
        let name = parts
            .next()
            .filter(|segment| !segment.is_empty() && !segment.contains('/'))?;
        Some(GhRepo {
            owner: owner.to_string(),
            name: name.to_string(),
        })
    }
}

/// Explicit "owner/repo" argument accepted by most subcommands.
pub fn parse_slug(slug: &str) -> Result<(String, String)> {
    let mut parts = slug.splitn(2, '/');
    let owner = parts.next().filter(|s| !s.is_empty());
    let name = parts.next().filter(|s| !s.is_empty());
    match (owner, name) {
        (Some(o), Some(n)) => Ok((o.to_string(), n.to_string())),
        _ => bail!("expected \"owner/repo\", got \"{slug}\""),
    }
}

pub fn open_current() -> Result<Repository> {
    Repository::discover(".").context("not a git repository (or any parent up to the root)")
}

/// Initialize a new git repository at `path`, with its default branch named
/// `main` to match GitHub's default. When `remote_url` is given, an `origin`
/// remote pointing at it is added. Creates the directory (and parents) if it
/// doesn't exist. Reusing an already-initialized directory is fine — libgit2
/// re-opens it rather than clobbering it.
pub fn init_repo(path: &Path, remote_url: Option<&str>) -> Result<Repository> {
    let mut opts = git2::RepositoryInitOptions::new();
    opts.initial_head("main");
    opts.mkpath(true);
    let repo = Repository::init_opts(path, &opts)
        .with_context(|| format!("initializing git repository at {}", path.display()))?;
    if let Some(url) = remote_url {
        // Tolerate a pre-existing origin (e.g. re-running create --here) by
        // overwriting its URL rather than failing on the duplicate.
        if repo.find_remote("origin").is_ok() {
            repo.remote_set_url("origin", url)
                .context("updating origin remote URL")?;
        } else {
            repo.remote("origin", url).context("adding origin remote")?;
        }
    }
    Ok(repo)
}

/// Stage everything in the working tree and make a commit against `repo`.
/// Used for the initial commit of a freshly-created repository, so it also
/// handles the no-parent (unborn HEAD) case.
pub fn commit_all_in(repo: &Repository, message: &str) -> Result<String> {
    let sig = ghx_signature(repo)?;
    let mut index = repo.index()?;
    index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)?;
    index.write()?;
    let tree = repo.find_tree(index.write_tree()?)?;
    let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    let oid = repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)?;
    Ok(oid.to_string()[..7].to_string())
}

/// Push a branch of an explicitly-opened repository to a remote. The
/// path-taking sibling of `push_opts`, for flows (like `repo create`) that
/// operate on a repo handle rather than the current directory.
pub fn push_branch(repo: &Repository, remote_name: &str, branch: &str) -> Result<()> {
    let mut remote = repo
        .find_remote(remote_name)
        .with_context(|| format!("no remote named '{remote_name}'"))?;
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    do_push(&mut remote, &[refspec.as_str()])
        .with_context(|| format!("pushing {branch} to {remote_name}"))
}

fn repo_workdir_path(repo: &Repository, relative: &str) -> std::path::PathBuf {
    repo.workdir()
        .map(|d| d.join(relative))
        .unwrap_or_else(|| std::path::PathBuf::from(relative))
}

fn line_comment_token(path: &Path) -> Option<&'static str> {
    match path.extension().and_then(|e| e.to_str())? {
        "rs" | "c" | "h" | "cpp" | "hpp" | "cc" | "cs" | "java" | "js" | "jsx" | "ts" | "tsx"
        | "go" | "zig" | "swift" | "kt" | "kts" | "dart" | "scala" | "php" => Some("//"),
        "py" | "rb" | "sh" | "bash" | "zsh" | "yml" | "yaml" | "toml" | "pl" | "r" | "ps1" => {
            Some("#")
        }
        "lua" | "sql" | "hs" => Some("--"),
        _ => None,
    }
}

/// A conflicting merge leaves raw `<<<<<<<`/`=======`/`>>>>>>>` markers in
/// the working tree file, same as plain git — but those lines alone are
/// enough to break compilation for source files, on top of the conflict
/// itself. Prefixing them with the file's line-comment token keeps the
/// marker lines themselves from being a syntax error; the disputed code
/// between them still needs a human to resolve either way.
fn comment_out_conflict_markers(path: &Path) -> Result<()> {
    let Some(token) = line_comment_token(path) else {
        return Ok(());
    };
    let content = std::fs::read_to_string(path)?;
    let mut changed = false;
    let rewritten: String = content
        .lines()
        .map(|line| {
            if line.starts_with("<<<<<<<")
                || line.starts_with("=======")
                || line.starts_with(">>>>>>>")
                || line.starts_with("|||||||")
            {
                changed = true;
                format!("{token} {line}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if changed {
        std::fs::write(path, rewritten + "\n")?;
    }
    Ok(())
}

/// Credential callback shared by fetch/push/clone: tries the stored GHX
/// GitHub token over HTTPS, then falls back to the SSH agent and default
/// key locations for SSH remotes.
fn credentials_callback<'a>() -> impl FnMut(
    &str,
    Option<&str>,
    CredentialType,
) -> std::result::Result<Cred, git2::Error>
       + 'a {
    let token = Config::resolve_token().ok().flatten();
    move |_url, username_from_url, allowed| {
        if allowed.contains(CredentialType::SSH_KEY) {
            let user = username_from_url.unwrap_or("git");
            if let Ok(cred) = Cred::ssh_key_from_agent(user) {
                return Ok(cred);
            }
        }
        if allowed.contains(CredentialType::USER_PASS_PLAINTEXT) {
            match &token {
                // Fine-grained PATs (and GitHub Apps tokens) reject the
                // classic "token-as-username" convention with a 403 —
                // the token must be the password, with any non-empty
                // username.
                Some(t) => return Cred::userpass_plaintext("x-access-token", t),
                // Surface our own message instead of falling through to
                // Cred::default(), which libgit2 rejects with a generic
                // "Username and password must be provided" — accurate,
                // but it gives no hint that `ghx auth login` is the fix.
                None => {
                    return Err(git2::Error::from_str(
                        "not logged in — run `ghx auth login`",
                    ))
                }
            }
        }
        Cred::default()
    }
}

fn remote_callbacks() -> RemoteCallbacks<'static> {
    let mut cb = RemoteCallbacks::new();
    cb.credentials(credentials_callback());
    cb
}

/// Turn a raw libgit2 transport error into a clearer message when it's an
/// authentication failure. An expired or invalid login surfaces as an HTTP
/// "authentication replays"/redirect error (libgit2 retrying the bad
/// credential), which is otherwise baffling.
fn prettify_push_error(e: git2::Error) -> anyhow::Error {
    let msg = e.message().to_lowercase();
    let looks_auth = e.code() == git2::ErrorCode::Auth
        || (e.class() == git2::ErrorClass::Http
            && (msg.contains("authentication")
                || msg.contains("redirect")
                || msg.contains("401")
                || msg.contains("credentials")));
    if looks_auth {
        anyhow::anyhow!(
            "authentication failed — your login may have expired. Run `ghx auth login`."
        )
    } else {
        anyhow::Error::new(e)
    }
}

/// Push refspecs to a remote and report a *rejected* ref as an error instead of
/// silently succeeding.
///
/// libgit2's `remote.push` returns `Ok` even when the server rejects a ref
/// (a non-fast-forward, or a GitHub Actions workflow file pushed without the
/// `workflow` token scope). The `push_update_reference` callback is the only
/// place that status is reported, so we capture it here.
fn do_push(remote: &mut git2::Remote, refspecs: &[&str]) -> Result<()> {
    let rejections: std::rc::Rc<std::cell::RefCell<Vec<String>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));

    let mut cb = RemoteCallbacks::new();
    cb.credentials(credentials_callback());
    {
        let rejections = rejections.clone();
        cb.push_update_reference(move |refname, status| {
            if let Some(reason) = status {
                rejections.borrow_mut().push(format!("{refname}: {reason}"));
            }
            Ok(())
        });
    }
    let mut po = PushOptions::new();
    po.remote_callbacks(cb);
    remote
        .push(refspecs, Some(&mut po))
        .map_err(prettify_push_error)?;

    let rejections = rejections.borrow();
    if !rejections.is_empty() {
        let mut msg = format!("remote rejected the push:\n  {}", rejections.join("\n  "));
        if rejections.iter().any(|r| r.to_lowercase().contains("workflow")) {
            msg.push_str(
                "\nPushing a GitHub Actions workflow needs a token with the `workflow` scope — \
                 re-run `ghx auth login` with a token that has it.",
            );
        }
        bail!("{msg}");
    }
    Ok(())
}

pub fn clone_into(url: &str, dir: Option<&Path>) -> Result<(Repository, std::path::PathBuf)> {
    let mut fetch_options = FetchOptions::new();
    fetch_options.remote_callbacks(remote_callbacks());
    let mut builder = git2::build::RepoBuilder::new();
    builder.fetch_options(fetch_options);

    let target = match dir {
        Some(path) => path.to_path_buf(),
        None => {
            let name = url
                .trim_end_matches(".git")
                .rsplit(['/', ':'])
                .next()
                .context("could not infer directory name from URL")?;
            Path::new(name).to_path_buf()
        }
    };

    let repository = builder
        .clone(url, &target)
        .map_err(prettify_push_error)
        .with_context(|| format!("cloning {url} into {}", target.display()))?;
    Ok((repository, target))
}

pub fn clone(url: &str, dir: Option<&Path>) -> Result<()> {
    clone_into(url, dir)?;
    Ok(())
}

pub fn current_branch() -> Result<String> {
    let repo = open_current()?;
    let head = repo.head().context("HEAD is unborn (no commits yet?)")?;
    if head.is_branch() {
        Ok(head
            .shorthand()
            .context("branch name is not valid UTF-8")?
            .to_string())
    } else {
        bail!("HEAD is detached, not on a branch")
    }
}

pub fn status() -> Result<Vec<(String, String)>> {
    let repo = open_current()?;
    let mut opts = StatusOptions::new();
    opts.include_untracked(true);
    opts.recurse_untracked_dirs(true);
    let statuses = repo.statuses(Some(&mut opts))?;

    let mut out = Vec::new();
    for entry in statuses.iter() {
        let path = entry.path().unwrap_or("?").to_string();
        let s = entry.status();
        let code = if s.is_wt_new() || s.is_index_new() {
            "new"
        } else if s.is_wt_modified() || s.is_index_modified() {
            "modified"
        } else if s.is_wt_deleted() || s.is_index_deleted() {
            "deleted"
        } else if s.is_wt_renamed() || s.is_index_renamed() {
            "renamed"
        } else if s.is_conflicted() {
            "conflict"
        } else {
            "changed"
        };
        out.push((code.to_string(), path));
    }
    Ok(out)
}

pub struct LogEntry {
    pub id: String,
    pub summary: String,
    pub author: String,
    pub email: String,
    pub time: String,
}

pub fn log(limit: usize) -> Result<Vec<LogEntry>> {
    log_range(None, limit)
}

pub fn log_range(rev: Option<&str>, limit: usize) -> Result<Vec<LogEntry>> {
    let repo = open_current()?;
    let mut walk = repo.revwalk()?;
    match rev {
        None => {
            walk.push_head()?;
        }
        Some(spec) => {
            if let Some((from_spec, to_spec)) = spec.split_once("..") {
                let to_target = if to_spec.is_empty() { "HEAD" } else { to_spec };
                let to_commit = repo
                    .revparse_single(to_target)
                    .with_context(|| format!("no such revision: {to_target}"))?
                    .peel_to_commit()?;
                walk.push(to_commit.id())?;
                if !from_spec.is_empty() {
                    let from_commit = repo
                        .revparse_single(from_spec)
                        .with_context(|| format!("no such revision: {from_spec}"))?
                        .peel_to_commit()?;
                    walk.hide(from_commit.id())?;
                }
            } else {
                let target_commit = repo
                    .revparse_single(spec)
                    .with_context(|| format!("no such revision: {spec}"))?
                    .peel_to_commit()?;
                walk.push(target_commit.id())?;
            }
        }
    }

    let mut out = Vec::new();
    for oid in walk.take(limit) {
        let oid = oid?;
        let commit = repo.find_commit(oid)?;
        let time = commit.time();
        let dt = chrono::DateTime::from_timestamp(time.seconds(), 0)
            .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default();
        let author = commit.author();
        out.push(LogEntry {
            id: oid.to_string()[..7].to_string(),
            summary: commit.summary().unwrap_or("").to_string(),
            author: author.name().unwrap_or("?").to_string(),
            email: author.email().unwrap_or("").to_string(),
            time: dt,
        });
    }
    Ok(out)
}

fn diff_to_stat_string(diff: &git2::Diff) -> Result<String> {
    let stats = diff.stats()?;
    let buf = stats.to_buf(git2::DiffStatsFormat::FULL, 80)?;
    Ok(buf.as_str().unwrap_or("").to_string())
}

fn diff_to_patch_string(diff: &git2::Diff) -> Result<String> {
    let mut buf = Vec::new();
    diff.print(git2::DiffFormat::Patch, |_delta, _hunk, line| {
        let origin = line.origin();
        if origin == '+' || origin == '-' || origin == ' ' {
            buf.push(origin as u8);
        }
        buf.extend_from_slice(line.content());
        true
    })?;
    Ok(String::from_utf8_lossy(&buf).to_string())
}

pub fn diff(staged: bool) -> Result<String> {
    diff_filtered(staged, false, &[])
}

pub fn diff_filtered(staged: bool, stat: bool, paths: &[String]) -> Result<String> {
    let repo = open_current()?;
    let mut options = git2::DiffOptions::new();
    for path in paths {
        options.pathspec(path);
    }
    let diff = if staged {
        let head_tree = repo.head().ok().and_then(|head| head.peel_to_tree().ok());
        repo.diff_tree_to_index(head_tree.as_ref(), None, Some(&mut options))?
    } else {
        repo.diff_index_to_workdir(None, Some(&mut options))?
    };
    if stat {
        diff_to_stat_string(&diff)
    } else {
        diff_to_patch_string(&diff)
    }
}

pub struct CommitDetail {
    pub id: String,
    pub author_name: String,
    pub author_email: String,
    pub time: String,
    pub message: String,
    pub diff: String,
}

pub fn show_commit(rev: &str, stat: bool) -> Result<CommitDetail> {
    let repo = open_current()?;
    let obj = repo
        .revparse_single(rev)
        .with_context(|| format!("no such revision: {rev}"))?;
    let commit = obj.peel_to_commit()?;
    let tree = commit.tree()?;
    let parent_tree = commit.parent(0).ok().and_then(|parent| parent.tree().ok());
    let diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)?;
    let diff_text = if stat {
        diff_to_stat_string(&diff)?
    } else {
        diff_to_patch_string(&diff)?
    };
    let time = commit.time();
    let formatted_time = chrono::DateTime::from_timestamp(time.seconds(), 0)
        .map(|stamp| stamp.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default();
    let author = commit.author();
    Ok(CommitDetail {
        id: commit.id().to_string(),
        author_name: author.name().unwrap_or("?").to_string(),
        author_email: author.email().unwrap_or("").to_string(),
        time: formatted_time,
        message: commit.message().unwrap_or("").to_string(),
        diff: diff_text,
    })
}

/// Diff limited to a single path, staged or unstaged.
pub fn diff_path(path: &str, staged: bool) -> Result<String> {
    let repo = open_current()?;
    let mut opts = git2::DiffOptions::new();
    opts.pathspec(path);
    let diff = if staged {
        let head_tree = repo.head().ok().and_then(|h| h.peel_to_tree().ok());
        repo.diff_tree_to_index(head_tree.as_ref(), None, Some(&mut opts))?
    } else {
        repo.diff_index_to_workdir(None, Some(&mut opts))?
    };
    diff_to_patch_string(&diff)
}

/// Diff of a single commit against its first parent (empty tree if it has
/// no parent, i.e. the repository's first commit).
pub fn diff_commit(id: &str) -> Result<String> {
    let repo = open_current()?;
    let obj = repo
        .revparse_single(id)
        .with_context(|| format!("no such commit: {id}"))?;
    let commit = obj.peel_to_commit()?;
    let tree = commit.tree()?;
    let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
    let diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)?;
    diff_to_patch_string(&diff)
}

/// Per-file status split into staged (index vs HEAD) and unstaged (workdir
/// vs index) so a status panel can offer independent stage/unstage actions.
pub struct FileStatus {
    pub path: String,
    pub staged: bool,
    pub code: String,
}

pub fn status_detailed() -> Result<Vec<FileStatus>> {
    let repo = open_current()?;
    let mut opts = StatusOptions::new();
    opts.include_untracked(true);
    opts.recurse_untracked_dirs(true);
    let statuses = repo.statuses(Some(&mut opts))?;

    let mut out = Vec::new();
    for entry in statuses.iter() {
        let path = entry.path().unwrap_or("?").to_string();
        let s = entry.status();

        if s.is_index_new() || s.is_index_modified() || s.is_index_deleted() || s.is_index_renamed()
        {
            let code = if s.is_index_new() {
                "new"
            } else if s.is_index_deleted() {
                "deleted"
            } else if s.is_index_renamed() {
                "renamed"
            } else {
                "modified"
            };
            out.push(FileStatus {
                path: path.clone(),
                staged: true,
                code: code.to_string(),
            });
        }

        if s.is_wt_new() || s.is_wt_modified() || s.is_wt_deleted() || s.is_wt_renamed() {
            let code = if s.is_wt_new() {
                "new"
            } else if s.is_wt_deleted() {
                "deleted"
            } else if s.is_wt_renamed() {
                "renamed"
            } else {
                "modified"
            };
            out.push(FileStatus {
                path,
                staged: false,
                code: code.to_string(),
            });
        }
    }
    Ok(out)
}

/// Unstage paths (or everything, when `paths` is empty), leaving working
/// tree contents untouched.
pub fn unstage(paths: &[String]) -> Result<()> {
    let repo = open_current()?;
    let head = repo
        .head()
        .ok()
        .and_then(|h| h.peel(git2::ObjectType::Commit).ok());
    if paths.is_empty() {
        let all: Vec<String> = status_detailed()?
            .into_iter()
            .filter(|f| f.staged)
            .map(|f| f.path)
            .collect();
        if !all.is_empty() {
            repo.reset_default(head.as_ref(), all.iter())?;
        }
    } else {
        repo.reset_default(head.as_ref(), paths.iter())?;
    }
    Ok(())
}

/// Files whose whole-file replacement is handled elsewhere (LFS pointer
/// swap) rather than via a plain working-tree read. Checked before falling
/// back to a normal `index.add_path`/`add_all`.
fn stage_lfs_aware(repo: &Repository, rel_path: &Path) -> Result<bool> {
    crate::lfs::stage_path(repo, rel_path)
}

pub fn add_all() -> Result<()> {
    let repo = open_current()?;

    // LFS-tracked paths get pointer-swapped individually; everything else
    // goes through the normal bulk add.
    let has_lfs_patterns = !crate::lfs::tracked_patterns()?.is_empty();
    if has_lfs_patterns {
        for (code, path) in status()? {
            let rel = Path::new(&path);
            if code == "deleted" {
                let mut index = repo.index()?;
                index.remove_path(rel).ok();
                index.write()?;
                continue;
            }
            if stage_lfs_aware(&repo, rel)? {
                continue;
            }
            let mut index = repo.index()?;
            index.add_path(rel).with_context(|| format!("adding {path}"))?;
            index.write()?;
        }
        return Ok(());
    }

    let mut index = repo.index()?;
    index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)?;
    index.write()?;
    Ok(())
}

pub fn add(paths: &[String]) -> Result<()> {
    let repo = open_current()?;
    add_in(&repo, paths)
}

pub fn add_dry_run(paths: &[String]) -> Result<Vec<String>> {
    let repo = open_current()?;
    add_candidates(&repo, paths)
}

fn add_candidates(repo: &Repository, paths: &[String]) -> Result<Vec<String>> {
    let workdir = repo.workdir().context("repository has no working directory")?;
    let mut options = StatusOptions::new();
    options.include_untracked(true).recurse_untracked_dirs(true);
    let statuses = repo.statuses(Some(&mut options))?;
    let changes: Vec<String> = statuses
        .iter()
        .filter(|entry| {
            let status = entry.status();
            status.is_wt_new()
                || status.is_wt_modified()
                || status.is_wt_deleted()
                || status.is_wt_renamed()
                || status.is_wt_typechange()
        })
        .filter_map(|entry| entry.path().map(str::to_string))
        .collect();

    if paths.is_empty() {
        return Ok(changes);
    }

    let mut matched = Vec::new();
    for requested in paths {
        let requested_path = Path::new(requested);
        if requested_path.is_absolute() {
            bail!("repo path `{requested}` should be relative");
        }
        let requested_is_root = requested_path == Path::new(".");
        let requested_is_directory = workdir.join(requested_path).is_dir();
        let current_matches: Vec<String> = changes
            .iter()
            .filter(|candidate| {
                let candidate_path = Path::new(candidate);
                requested_is_root
                    || candidate_path == requested_path
                    || (requested_is_directory && candidate_path.starts_with(requested_path))
            })
            .cloned()
            .collect();

        if current_matches.is_empty() {
            bail!("path `{requested}` has no changes to stage");
        }
        for candidate in current_matches {
            if !matched.contains(&candidate) {
                matched.push(candidate);
            }
        }
    }
    Ok(matched)
}

pub fn restore(paths: &[String], staged: bool) -> Result<()> {
    if paths.is_empty() {
        bail!("at least one path is required for restore");
    }
    if staged {
        return unstage(paths);
    }
    let repo = open_current()?;
    let mut builder = git2::build::CheckoutBuilder::new();
    builder.force();
    for path in paths {
        let requested_path = Path::new(path);
        if requested_path.is_absolute() {
            bail!("repo path `{path}` should be relative");
        }
        builder.path(path);
    }
    repo.checkout_index(None, Some(&mut builder))
        .context("restoring working tree files from the index")?;
    Ok(())
}

/// Remove paths from the git index while keeping the files on disk (equivalent
/// to `git rm --cached`).
pub fn untrack(paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        bail!("at least one path is required for untrack");
    }
    let repo = open_current()?;
    untrack_in(&repo, paths)
}

fn untrack_in(repo: &Repository, paths: &[String]) -> Result<()> {
    let mut index = repo.index()?;
    let mut removed_any = false;
    for requested in paths {
        let requested_path = Path::new(requested);
        if requested_path.is_absolute() {
            bail!("repo path `{requested}` should be relative");
        }
        let matching: Vec<String> = index
            .iter()
            .filter_map(|entry| std::str::from_utf8(&entry.path).ok().map(str::to_string))
            .filter(|indexed| {
                let indexed_path = Path::new(indexed);
                indexed_path == requested_path || indexed_path.starts_with(requested_path)
            })
            .collect();
        if matching.is_empty() {
            bail!("path `{requested}` is not tracked in the index");
        }
        for target in matching {
            index
                .remove_path(Path::new(&target))
                .with_context(|| format!("untracking {target}"))?;
            removed_any = true;
        }
    }
    if removed_any {
        index.write()?;
    }
    Ok(())
}

fn add_in(repo: &Repository, paths: &[String]) -> Result<()> {
    let workdir = repo.workdir().context("repository has no working directory")?;
    let mut options = StatusOptions::new();
    options.include_untracked(true).recurse_untracked_dirs(true);
    let statuses = repo.statuses(Some(&mut options))?;
    let changes: Vec<String> = statuses
        .iter()
        .filter_map(|entry| entry.path().map(str::to_string))
        .collect();

    for requested in paths {
        let requested_path = Path::new(requested);
        if requested_path.is_absolute() {
            bail!("repo path `{requested}` should be relative");
        }
        let requested_is_root = requested_path == Path::new(".");
        let requested_is_directory = workdir.join(requested_path).is_dir();
        let matching: Vec<String> = changes
            .iter()
            .filter(|candidate| {
                let candidate_path = Path::new(candidate);
                requested_is_root
                    || candidate_path == requested_path
                    || (requested_is_directory && candidate_path.starts_with(requested_path))
            })
            .cloned()
            .collect();

        if matching.is_empty() {
            bail!("path `{requested}` has no changes to stage");
        }

        for candidate in matching {
            let candidate_path = Path::new(&candidate);
            if stage_lfs_aware(&repo, candidate_path)? {
                continue;
            }
            let mut index = repo.index()?;
            if workdir.join(candidate_path).exists() {
                index
                    .add_path(candidate_path)
                    .with_context(|| format!("adding {candidate}"))?;
            } else {
                index
                    .remove_path(candidate_path)
                    .with_context(|| format!("staging deletion of {candidate}"))?;
            }
            index.write()?;
        }
    }
    Ok(())
}

pub fn commit(message: &str) -> Result<String> {
    commit_opts(Some(message), false, false)
}

pub fn commit_opts(message: Option<&str>, amend: bool, allow_empty: bool) -> Result<String> {
    let repo = open_current()?;
    if amend {
        amend_in(&repo, message)
    } else {
        let text = message.context("a commit message is required (-m) or use --generate")?;
        commit_in_opts(&repo, text, allow_empty)
    }
}

fn commit_in(repo: &Repository, message: &str) -> Result<String> {
    commit_in_opts(repo, message, false)
}

fn commit_in_opts(repo: &Repository, message: &str, allow_empty: bool) -> Result<String> {
    let sig = ghx_signature(repo)?;
    let mut index = repo.index()?;
    let tree_id = index.write_tree()?;
    let tree = repo.find_tree(tree_id)?;

    let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
    // A merge in progress (conflicts resolved, ready to finalize) has its
    // other parent recorded in MERGE_HEAD — include it so the resulting
    // commit is a real two-parent merge commit, not a plain linear one.
    let merge_parent = repo
        .find_reference("MERGE_HEAD")
        .ok()
        .and_then(|r| r.peel_to_commit().ok());
    let mut parents: Vec<&git2::Commit> = parent.iter().collect();
    parents.extend(merge_parent.iter());

    if !allow_empty {
        if merge_parent.is_none()
            && parent
                .as_ref()
                .is_some_and(|parent_commit| parent_commit.tree_id() == tree_id)
        {
            bail!("nothing staged to commit");
        }
        if parent.is_none() && index.is_empty() {
            bail!("nothing staged to commit");
        }
    }

    let oid = repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)?;
    if merge_parent.is_some() {
        repo.cleanup_state()?;
    }
    Ok(oid.to_string()[..7].to_string())
}

fn amend_in(repo: &Repository, message: Option<&str>) -> Result<String> {
    let head_commit = repo
        .head()
        .context("cannot amend — HEAD has no commits yet")?
        .peel_to_commit()?;
    let sig = ghx_signature(repo)?;
    let mut index = repo.index()?;
    let tree_id = index.write_tree()?;
    let tree = repo.find_tree(tree_id)?;
    let chosen_message = message.unwrap_or_else(|| head_commit.message().unwrap_or(""));
    let oid = head_commit.amend(
        Some("HEAD"),
        Some(&sig),
        Some(&sig),
        None,
        Some(chosen_message),
        Some(&tree),
    )?;
    Ok(oid.to_string()[..7].to_string())
}

/// If HEAD points to an unborn branch (freshly initialized repo with no
/// commits yet), return that branch name.
pub fn unborn_branch() -> Result<Option<String>> {
    let repo = open_current()?;
    if repo.head().is_ok() {
        return Ok(None);
    }
    let head_ref = match repo.find_reference("HEAD") {
        Ok(reference) => reference,
        Err(_) => return Ok(None),
    };
    let name = head_ref
        .symbolic_target()
        .and_then(|target| target.strip_prefix("refs/heads/"))
        .map(str::to_string);
    Ok(name)
}

pub fn branch_list() -> Result<Vec<(String, bool)>> {
    let repo = open_current()?;
    let current = current_branch().ok();
    let mut out = Vec::new();
    for b in repo.branches(Some(BranchType::Local))? {
        let (branch, _) = b?;
        if let Some(name) = branch.name()? {
            let is_current = current.as_deref() == Some(name);
            out.push((name.to_string(), is_current));
        }
    }
    Ok(out)
}

pub fn branch_create(name: &str) -> Result<()> {
    let repo = open_current()?;
    let head = repo.head()?.peel_to_commit()?;
    repo.branch(name, &head, false)?;
    Ok(())
}

pub fn branch_delete(name: &str) -> Result<()> {
    let repo = open_current()?;
    let mut branch = repo.find_branch(name, BranchType::Local)?;
    branch.delete()?;
    Ok(())
}

pub fn checkout(refname: &str) -> Result<()> {
    let repo = open_current()?;

    // Try as a local branch first.
    if let Ok(branch) = repo.find_branch(refname, BranchType::Local) {
        let obj = branch.get().peel(git2::ObjectType::Commit)?;
        repo.checkout_tree(&obj, None)?;
        repo.set_head(&format!("refs/heads/{refname}"))?;
        return Ok(());
    }

    // Fall back to any revision (tag, commit, remote ref) — detached HEAD.
    let obj = repo
        .revparse_single(refname)
        .with_context(|| format!("no such branch or revision: {refname}"))?;
    repo.checkout_tree(&obj, None)?;
    repo.set_head_detached(obj.id())?;
    Ok(())
}

/// Fetch a specific remote ref down to a local branch — used for `pr
/// checkout` (including forked-repo PRs via `pull/<n>/head`).
pub fn fetch_ref_as_branch(remote_name: &str, remote_ref: &str, local_branch: &str) -> Result<()> {
    let repo = open_current()?;
    let mut remote = repo
        .find_remote(remote_name)
        .with_context(|| format!("no remote named '{remote_name}'"))?;

    let refspec = format!("+{remote_ref}:refs/remotes/{remote_name}/{local_branch}");
    let mut fo = FetchOptions::new();
    fo.remote_callbacks(remote_callbacks());
    remote
        .fetch(&[refspec.as_str()], Some(&mut fo), None)
        .with_context(|| format!("fetching {remote_ref} from {remote_name}"))?;

    let remote_branch_ref = format!("refs/remotes/{remote_name}/{local_branch}");
    let target = repo
        .find_reference(&remote_branch_ref)
        .context("fetched ref not found after fetch")?
        .peel_to_commit()?;

    if repo.find_branch(local_branch, BranchType::Local).is_err() {
        repo.branch(local_branch, &target, false)?;
    }
    checkout(local_branch)
}

pub fn fetch(remote_name: &str) -> Result<()> {
    let repo = open_current()?;
    let mut remote = repo
        .find_remote(remote_name)
        .with_context(|| format!("no remote named '{remote_name}'"))?;
    let mut fo = FetchOptions::new();
    fo.remote_callbacks(remote_callbacks());
    remote
        .fetch(&[] as &[&str], Some(&mut fo), None)
        .map_err(prettify_push_error)
        .with_context(|| format!("fetching from {remote_name}"))?;
    Ok(())
}

/// Fetch with pruning, so remote-tracking refs for branches deleted on the
/// remote actually disappear locally.
pub fn fetch_pruned(remote_name: &str) -> Result<()> {
    let repo = open_current()?;
    let mut remote = repo
        .find_remote(remote_name)
        .with_context(|| format!("no remote named '{remote_name}'"))?;
    let mut fo = FetchOptions::new();
    fo.remote_callbacks(remote_callbacks());
    fo.prune(git2::FetchPrune::On);
    remote
        .fetch(&[] as &[&str], Some(&mut fo), None)
        .map_err(prettify_push_error)
        .with_context(|| format!("fetching from {remote_name}"))?;
    Ok(())
}

pub fn pull(remote_name: &str) -> Result<()> {
    pull_opts(remote_name, false, false)?;
    Ok(())
}

/// Fetch then integrate the remote branch into the current branch via
/// fast-forward, or `--rebase` / `--merge` when histories have diverged.
pub fn pull_opts(remote_name: &str, rebase_mode: bool, merge_mode: bool) -> Result<String> {
    fetch(remote_name)?;
    let repo = open_current()?;
    let branch = current_branch()?;
    let remote_ref = format!("refs/remotes/{remote_name}/{branch}");
    let remote_commit = repo
        .find_reference(&remote_ref)
        .with_context(|| format!("no remote-tracking ref {remote_ref} (try `ghx fetch` first, or check the branch exists on the remote)"))?
        .peel_to_commit()?;

    let head_ref = repo.head()?;
    let head_commit = head_ref.peel_to_commit()?;

    if head_commit.id() == remote_commit.id() {
        return Ok("already up to date".to_string());
    }

    let (analysis, _) = repo.merge_analysis(&[&repo.reference_to_annotated_commit(
        &repo.find_reference(&remote_ref)?,
    )?])?;

    if analysis.is_fast_forward() {
        let mut reference = repo.find_reference(&format!("refs/heads/{branch}"))?;
        reference.set_target(remote_commit.id(), "ghx pull: fast-forward")?;
        repo.set_head(&format!("refs/heads/{branch}"))?;
        repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))?;
        Ok(format!(
            "fast-forwarded {branch} to {}",
            &remote_commit.id().to_string()[..7]
        ))
    } else if analysis.is_up_to_date() {
        Ok("already up to date".to_string())
    } else if rebase_mode {
        drop(head_ref);
        drop(head_commit);
        drop(remote_commit);
        drop(repo);
        rebase(&format!("{remote_name}/{branch}"))
    } else if merge_mode {
        drop(head_ref);
        drop(head_commit);
        drop(remote_commit);
        drop(repo);
        merge(&format!("{remote_name}/{branch}"))
    } else {
        bail!(
            "cannot fast-forward — local and remote history have diverged. \
             Run `ghx pull --rebase` or `ghx pull --merge`."
        )
    }
}

/// Look up the OID a remote currently has for `refs/heads/<branch>`, if any.
/// Used by `--force-with-lease` to detect whether the remote moved since we
/// last saw it (via our own remote-tracking ref).
fn remote_branch_oid(repo: &Repository, remote_name: &str, branch: &str) -> Result<Option<git2::Oid>> {
    let mut remote = repo
        .find_remote(remote_name)
        .with_context(|| format!("no remote named '{remote_name}'"))?;
    remote
        .connect_auth(git2::Direction::Fetch, Some(remote_callbacks()), None)
        .with_context(|| format!("connecting to {remote_name}"))?;
    let want = format!("refs/heads/{branch}");
    let oid = remote
        .list()?
        .iter()
        .find(|h| h.name() == want)
        .map(|h| h.oid());
    remote.disconnect().ok();
    Ok(oid)
}

pub fn push_opts(
    remote_name: &str,
    branch: Option<&str>,
    force: bool,
    force_with_lease: bool,
) -> Result<()> {
    push_full(remote_name, branch, force, force_with_lease, false, false)
}

fn qualify_local_ref(repo: &Repository, name: &str) -> String {
    if name.starts_with("refs/") {
        return name.to_string();
    }
    let branch_ref = format!("refs/heads/{name}");
    if repo.find_reference(&branch_ref).is_ok() {
        return branch_ref;
    }
    let tag_ref = format!("refs/tags/{name}");
    if repo.find_reference(&tag_ref).is_ok() {
        return tag_ref;
    }
    branch_ref
}

fn qualify_remote_ref(name: &str, is_tag: bool) -> String {
    if name.starts_with("refs/") {
        return name.to_string();
    }
    if is_tag {
        format!("refs/tags/{name}")
    } else {
        format!("refs/heads/{name}")
    }
}

pub fn push_full(
    remote_name: &str,
    target: Option<&str>,
    force: bool,
    force_with_lease: bool,
    set_upstream: bool,
    delete: bool,
) -> Result<()> {
    let repo = open_current()?;

    if delete {
        let target_name = target.context("a branch or tag name is required with --delete")?;
        let remote_ref = if target_name.starts_with("refs/") {
            target_name.to_string()
        } else if repo
            .find_reference(&format!("refs/heads/{target_name}"))
            .is_err()
            && repo
                .find_reference(&format!("refs/tags/{target_name}"))
                .is_ok()
        {
            format!("refs/tags/{target_name}")
        } else {
            format!("refs/heads/{target_name}")
        };
        let refspec = format!(":{remote_ref}");
        let mut remote = repo
            .find_remote(remote_name)
            .with_context(|| format!("no remote named '{remote_name}'"))?;
        return do_push(&mut remote, &[refspec.as_str()])
            .with_context(|| format!("deleting {target_name} on {remote_name}"));
    }

    let (local_ref, remote_ref, tracking_branch) = match target {
        Some(spec) if spec.contains(':') => {
            let (src, dst) = spec.split_once(':').unwrap();
            if src.is_empty() {
                let dst_ref = qualify_remote_ref(dst, false);
                let refspec = format!(":{dst_ref}");
                let mut remote = repo
                    .find_remote(remote_name)
                    .with_context(|| format!("no remote named '{remote_name}'"))?;
                return do_push(&mut remote, &[refspec.as_str()])
                    .with_context(|| format!("deleting {dst} on {remote_name}"));
            }
            let src_ref = qualify_local_ref(&repo, src);
            let is_tag = src_ref.starts_with("refs/tags/");
            let dst_ref = qualify_remote_ref(dst, is_tag);
            let tracking = src_ref
                .strip_prefix("refs/heads/")
                .zip(dst_ref.strip_prefix("refs/heads/"))
                .map(|(local_name, remote_name_branch)| {
                    (local_name.to_string(), remote_name_branch.to_string())
                });
            (src_ref, dst_ref, tracking)
        }
        Some(name) => {
            let src_ref = qualify_local_ref(&repo, name);
            let is_tag = src_ref.starts_with("refs/tags/");
            let dst_ref = qualify_remote_ref(name, is_tag);
            let tracking = src_ref
                .strip_prefix("refs/heads/")
                .map(|local_name| (local_name.to_string(), local_name.to_string()));
            (src_ref, dst_ref, tracking)
        }
        None => {
            let branch = current_branch()?;
            let full = format!("refs/heads/{branch}");
            (full.clone(), full, Some((branch.clone(), branch)))
        }
    };

    if force_with_lease {
        if let Some(remote_branch) = remote_ref.strip_prefix("refs/heads/") {
            let remote_oid = remote_branch_oid(&repo, remote_name, remote_branch)?;
            let tracking_ref = format!("refs/remotes/{remote_name}/{remote_branch}");
            let known_oid = repo
                .find_reference(&tracking_ref)
                .ok()
                .and_then(|reference| reference.target());
            match (remote_oid, known_oid) {
                (Some(remote_oid), Some(known_oid)) if remote_oid != known_oid => {
                    bail!(
                        "refusing to force-push: {remote_name}/{remote_branch} on the remote ({}) has \
                         moved since the last fetch ({}) — run `ghx fetch {remote_name}` and \
                         re-check before overwriting",
                        &remote_oid.to_string()[..7],
                        &known_oid.to_string()[..7]
                    );
                }
                (Some(_), None) => {
                    bail!(
                        "refusing to force-push: {remote_name}/{remote_branch} exists on the remote \
                         with no local tracking record — run `ghx fetch {remote_name}` first"
                    );
                }
                _ => {}
            }
        }
    }

    let mut remote = repo
        .find_remote(remote_name)
        .with_context(|| format!("no remote named '{remote_name}'"))?;
    let refspec = if force || force_with_lease {
        format!("+{local_ref}:{remote_ref}")
    } else {
        format!("{local_ref}:{remote_ref}")
    };
    do_push(&mut remote, &[refspec.as_str()])
        .with_context(|| format!("pushing {local_ref} to {remote_name}"))?;

    if set_upstream {
        if let Some((local_branch, remote_branch)) = tracking_branch {
            if let Ok(local_commit) = repo
                .find_reference(&format!("refs/heads/{local_branch}"))
                .and_then(|reference| reference.peel_to_commit())
            {
                let _ = repo.reference(
                    &format!("refs/remotes/{remote_name}/{remote_branch}"),
                    local_commit.id(),
                    true,
                    "ghx push --set-upstream",
                );
            }
            let mut config = repo.config()?;
            config.set_str(&format!("branch.{local_branch}.remote"), remote_name)?;
            config.set_str(
                &format!("branch.{local_branch}.merge"),
                &format!("refs/heads/{remote_branch}"),
            )?;
        }
    }

    Ok(())
}

pub fn push_tag(remote_name: &str, tag: &str) -> Result<()> {
    let repo = open_current()?;
    let mut remote = repo
        .find_remote(remote_name)
        .with_context(|| format!("no remote named '{remote_name}'"))?;
    let refspec = format!("refs/tags/{tag}:refs/tags/{tag}");
    do_push(&mut remote, &[refspec.as_str()])
        .with_context(|| format!("pushing tag {tag} to {remote_name}"))
}

// ---------------------------------------------------------------------
// stash — one of the most notoriously fiddly parts of git's own CLI
// ---------------------------------------------------------------------

pub fn stash_save(message: Option<&str>) -> Result<()> {
    let mut repo = open_current()?;
    let sig = ghx_signature(&repo)?;
    repo.stash_save2(&sig, message, None)
        .context("nothing to stash (working tree clean?)")?;
    Ok(())
}

pub struct StashEntry {
    pub index: usize,
    pub message: String,
}

pub fn stash_list() -> Result<Vec<StashEntry>> {
    let mut repo = open_current()?;
    let mut out = Vec::new();
    repo.stash_foreach(|index, message, _oid| {
        out.push(StashEntry {
            index,
            message: message.to_string(),
        });
        true
    })?;
    Ok(out)
}

pub fn stash_pop(index: usize) -> Result<()> {
    let mut repo = open_current()?;
    repo.stash_pop(index, None)
        .with_context(|| format!("popping stash@{{{index}}}"))
}

pub fn stash_drop(index: usize) -> Result<()> {
    let mut repo = open_current()?;
    repo.stash_drop(index)
        .with_context(|| format!("dropping stash@{{{index}}}"))
}

// ---------------------------------------------------------------------
// tags
// ---------------------------------------------------------------------

pub fn tag_list() -> Result<Vec<String>> {
    let repo = open_current()?;
    let names = repo.tag_names(None)?;
    Ok(names.iter().flatten().map(str::to_string).collect())
}

pub fn tag_create(name: &str, message: Option<&str>) -> Result<()> {
    let repo = open_current()?;
    let head = repo.head()?.peel_to_commit()?;
    match message {
        Some(msg) => {
            let sig = ghx_signature(&repo)?;
            repo.tag(name, head.as_object(), &sig, msg, false)?;
        }
        None => {
            repo.tag_lightweight(name, head.as_object(), false)?;
        }
    }
    Ok(())
}

pub fn tag_delete(name: &str) -> Result<()> {
    let repo = open_current()?;
    repo.tag_delete(name)
        .with_context(|| format!("deleting tag {name}"))
}

// ---------------------------------------------------------------------
// remotes
// ---------------------------------------------------------------------

pub fn remote_list() -> Result<Vec<(String, String)>> {
    let repo = open_current()?;
    let names = repo.remotes()?;
    let mut out = Vec::new();
    for name in names.iter().flatten() {
        if let Ok(remote) = repo.find_remote(name) {
            out.push((name.to_string(), remote.url().unwrap_or("").to_string()));
        }
    }
    Ok(out)
}

pub fn remote_add(name: &str, url: &str) -> Result<()> {
    let repo = open_current()?;
    repo.remote(name, url)
        .with_context(|| format!("adding remote {name}"))?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum ForkRemoteOutcome {
    RenamedOriginToUpstream,
    AddedRemote,
    UpdatedRemote,
}

/// Add a remote if missing, or update its URL if it already exists.
pub fn ensure_remote(repository: &Repository, name: &str, url: &str) -> Result<()> {
    if repository.find_remote(name).is_ok() {
        repository
            .remote_set_url(name, url)
            .with_context(|| format!("updating remote {name}"))?;
    } else {
        repository
            .remote(name, url)
            .with_context(|| format!("adding remote {name}"))?;
    }
    Ok(())
}

/// Point a remote in `repository` at `fork_url`. When `remote_name` is
/// `"origin"` and `"origin"` already points elsewhere while `"upstream"` is
/// free, `"origin"` is renamed to `"upstream"` first so the parent repository
/// stays reachable.
pub fn configure_fork_remote(
    repository: &Repository,
    remote_name: &str,
    fork_url: &str,
) -> Result<ForkRemoteOutcome> {
    if remote_name == "origin" {
        if let Ok(existing_origin) = repository.find_remote("origin") {
            let same_url = existing_origin.url() == Some(fork_url);
            drop(existing_origin);
            if same_url {
                return Ok(ForkRemoteOutcome::UpdatedRemote);
            }
            if repository.find_remote("upstream").is_err() {
                repository
                    .remote_rename("origin", "upstream")
                    .context("renaming origin remote to upstream")?;
                repository
                    .remote("origin", fork_url)
                    .context("adding origin remote for fork")?;
                return Ok(ForkRemoteOutcome::RenamedOriginToUpstream);
            }
            repository
                .remote_set_url("origin", fork_url)
                .context("updating origin remote URL")?;
            return Ok(ForkRemoteOutcome::UpdatedRemote);
        }
    }

    if repository.find_remote(remote_name).is_ok() {
        repository
            .remote_set_url(remote_name, fork_url)
            .with_context(|| format!("updating remote {remote_name}"))?;
        Ok(ForkRemoteOutcome::UpdatedRemote)
    } else {
        repository
            .remote(remote_name, fork_url)
            .with_context(|| format!("adding remote {remote_name}"))?;
        Ok(ForkRemoteOutcome::AddedRemote)
    }
}

pub fn remote_remove(name: &str) -> Result<()> {
    let repo = open_current()?;
    repo.remote_delete(name)
        .with_context(|| format!("removing remote {name}"))
}

// ---------------------------------------------------------------------
// reset
// ---------------------------------------------------------------------

pub fn reset(mode: &str, target: &str) -> Result<()> {
    let repo = open_current()?;
    let obj = repo
        .revparse_single(target)
        .with_context(|| format!("no such revision: {target}"))?;
    let reset_type = match mode {
        "soft" => ResetType::Soft,
        "mixed" => ResetType::Mixed,
        "hard" => ResetType::Hard,
        other => bail!("unknown reset mode '{other}' (expected soft, mixed, or hard)"),
    };
    repo.reset(&obj, reset_type, None)
        .with_context(|| format!("resetting ({mode}) to {target}"))
}

pub fn merge(branch: &str) -> Result<String> {
    let repo = open_current()?;
    let their_branch = repo
        .find_branch(branch, BranchType::Remote)
        .or_else(|_| repo.find_branch(branch, BranchType::Local))
        .or_else(|_| repo.find_branch(&format!("origin/{branch}"), BranchType::Remote))
        .with_context(|| format!("no such branch: {branch}"))?;
    let their_commit = their_branch.get().peel_to_commit()?;
    let their_annotated = repo.find_annotated_commit(their_commit.id())?;

    let (analysis, _) = repo.merge_analysis(&[&their_annotated])?;

    if analysis.is_up_to_date() {
        return Ok("already up to date".to_string());
    }

    if analysis.is_fast_forward() {
        let refname = format!("refs/heads/{}", current_branch()?);
        let mut r = repo.find_reference(&refname)?;
        r.set_target(their_commit.id(), "ghx merge: fast-forward")?;
        repo.set_head(&refname)?;
        repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))?;
        return Ok(format!(
            "fast-forwarded to {}",
            &their_commit.id().to_string()[..7]
        ));
    }

    repo.merge(&[&their_annotated], None, None)?;
    let mut index = repo.index()?;
    if index.has_conflicts() {
        for entry in index.conflicts()? {
            let entry = entry?;
            let path = entry
                .our
                .or(entry.their)
                .or(entry.ancestor)
                .map(|e| String::from_utf8_lossy(&e.path).into_owned());
            if let Some(path) = path {
                let _ = comment_out_conflict_markers(&repo_workdir_path(&repo, &path));
            }
        }
        bail!("merge has conflicts — resolve them, then `ghx add` the fixed files and `ghx commit`");
    }

    let tree_id = index.write_tree()?;
    let tree = repo.find_tree(tree_id)?;
    let sig = ghx_signature(&repo)?;
    let head_commit = repo.head()?.peel_to_commit()?;
    let oid = repo.commit(
        Some("HEAD"),
        &sig,
        &sig,
        &format!("Merge branch '{branch}'"),
        &tree,
        &[&head_commit, &their_commit],
    )?;
    repo.cleanup_state()?;
    Ok(format!("merged as {}", &oid.to_string()[..7]))
}

// ---------------------------------------------------------------------
// rebase
// ---------------------------------------------------------------------

/// Linear rebase of the current branch onto `onto`. Not interactive — every
/// commit is replayed in order; a conflict aborts the whole operation
/// (rather than leaving a half-finished rebase to resume), which keeps the
/// failure mode simple and predictable.
pub fn rebase(onto: &str) -> Result<String> {
    let repo = open_current()?;
    let branch_name = current_branch()?;
    let sig = ghx_signature(&repo)?;

    let onto_obj = repo
        .revparse_single(onto)
        .with_context(|| format!("no such branch or revision: {onto}"))?;
    let onto_commit = onto_obj.peel_to_commit()?;
    let onto_annotated = repo.find_annotated_commit(onto_commit.id())?;

    let branch_ref = repo.find_reference(&format!("refs/heads/{branch_name}"))?;
    let branch_annotated = repo.reference_to_annotated_commit(&branch_ref)?;

    let mut rebase = repo.rebase(Some(&branch_annotated), None, Some(&onto_annotated), None)?;

    let mut count = 0;
    while let Some(op) = rebase.next() {
        let op = op?;
        let commit = repo.find_commit(op.id())?;
        match rebase.commit(None, &sig, None) {
            Ok(_) => count += 1,
            Err(e) if e.code() == git2::ErrorCode::Applied => {}
            Err(e) => {
                rebase.abort().ok();
                bail!(
                    "rebase stopped at commit {} ({}): {e} — conflict resolution isn't \
                     supported, rebase aborted",
                    &commit.id().to_string()[..7],
                    commit.summary().unwrap_or("")
                );
            }
        }
    }
    rebase.finish(Some(&sig))?;
    Ok(format!("rebased {count} commit(s) of {branch_name} onto {onto}"))
}

// ---------------------------------------------------------------------
// cherry-pick
// ---------------------------------------------------------------------

pub fn cherry_pick(commit_ref: &str) -> Result<String> {
    let repo = open_current()?;
    let obj = repo
        .revparse_single(commit_ref)
        .with_context(|| format!("no such commit: {commit_ref}"))?;
    let source = obj.peel_to_commit()?;

    repo.cherrypick(&source, None)?;

    let mut index = repo.index()?;
    if index.has_conflicts() {
        bail!("cherry-pick has conflicts — resolve them, then `ghx add` the fixed files and `ghx commit`");
    }

    let tree_id = index.write_tree()?;
    let tree = repo.find_tree(tree_id)?;
    let sig = ghx_signature(&repo)?;
    let head_commit = repo.head()?.peel_to_commit()?;
    let message = source.message().unwrap_or("").to_string();
    let oid = repo.commit(
        Some("HEAD"),
        &source.author(),
        &sig,
        &message,
        &tree,
        &[&head_commit],
    )?;
    repo.cleanup_state()?;
    Ok(oid.to_string()[..7].to_string())
}

// ---------------------------------------------------------------------
// blame
// ---------------------------------------------------------------------

pub struct BlameLine {
    pub commit: String,
    pub author: String,
    pub line_no: usize,
    pub content: String,
}

pub fn blame(path: &str) -> Result<Vec<BlameLine>> {
    let repo = open_current()?;
    let blame = repo.blame_file(Path::new(path), None)?;

    let contents = {
        let head = repo.head()?.peel_to_tree()?;
        let entry = head
            .get_path(Path::new(path))
            .with_context(|| format!("{path} not found in HEAD"))?;
        let blob = repo.find_blob(entry.id())?;
        String::from_utf8_lossy(blob.content()).to_string()
    };

    let mut out = Vec::new();
    for (i, line) in contents.lines().enumerate() {
        let line_no = i + 1;
        if let Some(hunk) = blame.get_line(line_no) {
            let sig = hunk.final_signature();
            out.push(BlameLine {
                commit: hunk.final_commit_id().to_string()[..7].to_string(),
                author: sig.name().unwrap_or("?").to_string(),
                line_no,
                content: line.to_string(),
            });
        } else {
            out.push(BlameLine {
                commit: "-------".to_string(),
                author: "?".to_string(),
                line_no,
                content: line.to_string(),
            });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------
// worktrees
// ---------------------------------------------------------------------

pub struct WorktreeEntry {
    pub name: String,
    pub path: String,
}

pub fn worktree_list() -> Result<Vec<WorktreeEntry>> {
    let repo = open_current()?;
    let mut out = Vec::new();
    for name in repo.worktrees()?.iter().flatten() {
        if let Ok(wt) = repo.find_worktree(name) {
            out.push(WorktreeEntry {
                name: name.to_string(),
                path: wt.path().display().to_string(),
            });
        }
    }
    Ok(out)
}

pub fn worktree_add(name: &str, path: &str, branch: Option<&str>) -> Result<()> {
    let repo = open_current()?;
    let mut opts = git2::WorktreeAddOptions::new();

    let branch_ref;
    if let Some(branch) = branch {
        let commit = repo.head()?.peel_to_commit()?;
        let b = repo.branch(branch, &commit, false)?;
        branch_ref = b.into_reference();
        opts.reference(Some(&branch_ref));
    }

    repo.worktree(name, Path::new(path), Some(&opts))
        .with_context(|| format!("adding worktree '{name}' at {path}"))?;
    Ok(())
}

pub fn worktree_remove(name: &str) -> Result<()> {
    let repo = open_current()?;
    let wt = repo
        .find_worktree(name)
        .with_context(|| format!("no worktree named '{name}'"))?;
    wt.prune(Some(
        git2::WorktreePruneOptions::new()
            .working_tree(true)
            .valid(true),
    ))
    .with_context(|| format!("removing worktree '{name}'"))
}

// ---------------------------------------------------------------------
// git config
// ---------------------------------------------------------------------

pub fn global_git_config_path() -> Result<std::path::PathBuf> {
    if let Ok(path) = git2::Config::find_global() {
        return Ok(path);
    }
    Ok(dirs::home_dir()
        .context("could not determine home directory")?
        .join(".gitconfig"))
}

pub fn config_get(key: &str, global: bool) -> Result<Option<String>> {
    let mut config = if global {
        let path = global_git_config_path()?;
        git2::Config::open(&path)
            .with_context(|| format!("opening global git config {}", path.display()))?
    } else {
        open_current()?.config()?
    };
    let snapshot = config.snapshot()?;
    match snapshot.get_string(key) {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading git config key `{key}`")),
    }
}

pub fn config_set(key: &str, value: &str, global: bool) -> Result<()> {
    let mut config = if global {
        let path = global_git_config_path()?;
        git2::Config::open(&path)
            .with_context(|| format!("opening global git config {}", path.display()))?
    } else {
        open_current()?
            .config()?
            .open_level(git2::ConfigLevel::Local)?
    };
    config
        .set_str(key, value)
        .with_context(|| format!("setting git config key `{key}`"))
}

pub fn config_unset(key: &str, global: bool) -> Result<()> {
    let mut config = if global {
        let path = global_git_config_path()?;
        git2::Config::open(&path)
            .with_context(|| format!("opening global git config {}", path.display()))?
    } else {
        open_current()?
            .config()?
            .open_level(git2::ConfigLevel::Local)?
    };
    config
        .remove(key)
        .with_context(|| format!("unsetting git config key `{key}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_repo_creates_discoverable_repo_with_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("proj");
        let url = "https://github.com/octocat/proj.git";

        let repo = init_repo(&path, Some(url)).unwrap();

        // A real .git directory now exists and is discoverable from within.
        assert!(path.join(".git").exists());
        assert!(Repository::discover(&path).is_ok());

        // origin points at the URL we passed.
        let origin = repo.find_remote("origin").unwrap();
        assert_eq!(origin.url(), Some(url));

        // Default branch is main (HEAD is unborn but points at refs/heads/main).
        let head_ref = repo.find_reference("HEAD").unwrap();
        assert_eq!(head_ref.symbolic_target(), Some("refs/heads/main"));
    }

    #[test]
    fn init_repo_without_remote_has_no_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path(), None).unwrap();
        assert!(repo.find_remote("origin").is_err());
    }

    #[test]
    fn init_repo_is_idempotent_and_updates_origin_url() {
        let tmp = tempfile::tempdir().unwrap();
        init_repo(tmp.path(), Some("https://github.com/octocat/a.git")).unwrap();
        // Re-running with a different URL overwrites origin rather than failing.
        let repo = init_repo(tmp.path(), Some("https://github.com/octocat/b.git")).unwrap();
        assert_eq!(
            repo.find_remote("origin").unwrap().url(),
            Some("https://github.com/octocat/b.git")
        );
    }

    #[test]
    fn commit_all_in_creates_initial_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path(), None).unwrap();
        // git2 needs an identity to sign the commit.
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "Test").unwrap();
        cfg.set_str("user.email", "test@example.com").unwrap();

        std::fs::write(tmp.path().join("README.md"), "# proj\n").unwrap();
        let short = commit_all_in(&repo, "Initial commit").unwrap();

        assert_eq!(short.len(), 7);
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(head.summary(), Some("Initial commit"));
        assert_eq!(head.parent_count(), 0);
    }

    #[test]
    fn commit_refuses_an_unchanged_index() {
        let directory = tempfile::tempdir().unwrap();
        let repo = init_repo(directory.path(), None).unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test User").unwrap();
        config.set_str("user.email", "test@example.invalid").unwrap();
        std::fs::write(directory.path().join("README.md"), "initial\n").unwrap();
        commit_all_in(&repo, "Initial commit").unwrap();

        let error = commit_in(&repo, "Empty commit").unwrap_err();
        assert!(error.to_string().contains("nothing staged to commit"));

        std::fs::write(directory.path().join("README.md"), "not staged\n").unwrap();
        let error = commit_in(&repo, "Still empty").unwrap_err();
        assert!(error.to_string().contains("nothing staged to commit"));
    }

    #[test]
    fn add_accepts_a_directory_and_repository_root() {
        let directory = tempfile::tempdir().unwrap();
        let repo = init_repo(directory.path(), None).unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test User").unwrap();
        config.set_str("user.email", "test@example.invalid").unwrap();
        std::fs::write(directory.path().join("README.md"), "initial\n").unwrap();
        commit_all_in(&repo, "Initial commit").unwrap();

        std::fs::create_dir_all(directory.path().join("src/nested")).unwrap();
        std::fs::write(directory.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(directory.path().join("src/nested/lib.rs"), "pub fn value() {}\n").unwrap();
        add_in(&repo, &["src".to_string()]).unwrap();

        let mut options = StatusOptions::new();
        options.include_untracked(true).recurse_untracked_dirs(true);
        let statuses = repo.statuses(Some(&mut options)).unwrap();
        assert!(statuses.iter().any(|entry| {
            entry.path() == Some("src/main.rs") && entry.status().is_index_new()
        }));
        assert!(statuses.iter().any(|entry| {
            entry.path() == Some("src/nested/lib.rs") && entry.status().is_index_new()
        }));

        commit_in(&repo, "Add sources").unwrap();
        std::fs::write(directory.path().join("root.txt"), "root\n").unwrap();
        add_in(&repo, &[".".to_string()]).unwrap();
        let statuses = repo.statuses(Some(&mut options)).unwrap();
        assert!(statuses.iter().any(|entry| {
            entry.path() == Some("root.txt") && entry.status().is_index_new()
        }));
    }

    #[test]
    fn gh_repo_parse_handles_https_ssh_and_trailing_slash() {
        let https = GhRepo::parse("https://github.com/octocat/hello-world.git").unwrap();
        assert_eq!(https.owner, "octocat");
        assert_eq!(https.name, "hello-world");

        let slash = GhRepo::parse("https://github.com/octocat/hello-world/").unwrap();
        assert_eq!(slash.owner, "octocat");
        assert_eq!(slash.name, "hello-world");

        let ssh = GhRepo::parse("git@github.com:octocat/hello-world.git").unwrap();
        assert_eq!(ssh.owner, "octocat");
        assert_eq!(ssh.name, "hello-world");

        assert!(GhRepo::parse("https://github.com/octocat/hello-world/issues").is_none());
        assert!(GhRepo::parse("octocat/hello-world").is_none());
    }

    #[test]
    fn configure_fork_remote_renames_origin_to_upstream() {
        let directory = tempfile::tempdir().unwrap();
        let parent_url = "https://github.com/upstream-org/demo.git";
        let fork_url = "https://github.com/fork-user/demo.git";
        let repo = init_repo(directory.path(), Some(parent_url)).unwrap();

        let outcome = configure_fork_remote(&repo, "origin", fork_url).unwrap();
        assert_eq!(outcome, ForkRemoteOutcome::RenamedOriginToUpstream);
        assert_eq!(repo.find_remote("upstream").unwrap().url(), Some(parent_url));
        assert_eq!(repo.find_remote("origin").unwrap().url(), Some(fork_url));

        // Re-running keeps upstream untouched.
        let second = configure_fork_remote(&repo, "origin", fork_url).unwrap();
        assert_eq!(second, ForkRemoteOutcome::UpdatedRemote);
        assert_eq!(repo.find_remote("upstream").unwrap().url(), Some(parent_url));
        assert_eq!(repo.find_remote("origin").unwrap().url(), Some(fork_url));
    }

    #[test]
    fn configure_fork_remote_preserves_existing_upstream() {
        let directory = tempfile::tempdir().unwrap();
        let repo = init_repo(directory.path(), Some("https://github.com/old/demo.git")).unwrap();
        ensure_remote(&repo, "upstream", "https://github.com/original/demo.git").unwrap();

        let fork_url = "https://github.com/fork-user/demo.git";
        let outcome = configure_fork_remote(&repo, "origin", fork_url).unwrap();
        assert_eq!(outcome, ForkRemoteOutcome::UpdatedRemote);
        assert_eq!(
            repo.find_remote("upstream").unwrap().url(),
            Some("https://github.com/original/demo.git")
        );
        assert_eq!(repo.find_remote("origin").unwrap().url(), Some(fork_url));
    }

    #[test]
    fn configure_fork_remote_adds_and_updates_named_remote() {
        let directory = tempfile::tempdir().unwrap();
        let repo = init_repo(directory.path(), Some("https://github.com/original/demo.git")).unwrap();

        let first_url = "https://github.com/fork-user/demo.git";
        let added = configure_fork_remote(&repo, "fork", first_url).unwrap();
        assert_eq!(added, ForkRemoteOutcome::AddedRemote);
        assert_eq!(repo.find_remote("fork").unwrap().url(), Some(first_url));
        assert_eq!(
            repo.find_remote("origin").unwrap().url(),
            Some("https://github.com/original/demo.git")
        );

        let second_url = "https://github.com/fork-org/demo.git";
        let updated = configure_fork_remote(&repo, "fork", second_url).unwrap();
        assert_eq!(updated, ForkRemoteOutcome::UpdatedRemote);
        assert_eq!(repo.find_remote("fork").unwrap().url(), Some(second_url));
    }

    #[test]
    fn clone_into_and_ensure_remote_configures_upstream() {
        let workspace = tempfile::tempdir().unwrap();
        let source_path = workspace.path().join("source");
        let source_repo = init_repo(&source_path, None).unwrap();
        let mut config = source_repo.config().unwrap();
        config.set_str("user.name", "Test User").unwrap();
        config.set_str("user.email", "test@example.invalid").unwrap();
        std::fs::write(source_path.join("README.md"), "# demo\n").unwrap();
        commit_all_in(&source_repo, "Initial commit").unwrap();

        let clone_path = workspace.path().join("cloned");
        let source_url = source_path.to_str().unwrap();
        let (cloned_repo, resolved_path) = clone_into(source_url, Some(&clone_path)).unwrap();
        assert_eq!(resolved_path, clone_path);
        ensure_remote(
            &cloned_repo,
            "upstream",
            "https://github.com/original/demo.git",
        )
        .unwrap();

        assert_eq!(
            cloned_repo.find_remote("upstream").unwrap().url(),
            Some("https://github.com/original/demo.git")
        );
    }
}

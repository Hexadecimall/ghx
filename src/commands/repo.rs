use crate::api::Client;
use crate::git::{self, ForkRemoteOutcome, GhRepo};
use anyhow::{Context, Result};
use colored::Colorize;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

#[derive(clap::Subcommand)]
pub enum RepoCommand {
    /// Show details about a repository
    View {
        /// owner/repo (defaults to the current directory's repo)
        repo: Option<String>,
    },
    /// Clone a repository
    Clone {
        /// owner/repo to clone
        repo: String,
        /// Directory to clone into (defaults to the repo name)
        dir: Option<String>,
    },
    /// Fork a repository on GitHub
    Fork {
        /// owner/repo (or GitHub URL) to fork; defaults to the current directory's repo
        repo: Option<String>,
        /// Fork into an organization instead of your personal account
        #[arg(long)]
        org: Option<String>,
        /// Custom name for the forked repository
        #[arg(long = "fork-name")]
        fork_name: Option<String>,
        /// Copy only the default branch
        #[arg(long)]
        default_branch_only: bool,
        /// Clone the fork locally and add an upstream remote
        #[arg(long)]
        clone: bool,
        /// Directory to clone into (only used with --clone)
        #[arg(long, requires = "clone")]
        dir: Option<String>,
        /// Point a remote in the current git repository at the fork
        #[arg(long, conflicts_with = "clone")]
        remote: bool,
        /// Remote name for --remote (defaults to "origin", renaming existing "origin" to "upstream")
        #[arg(long, requires = "remote")]
        remote_name: Option<String>,
    },
    /// List repositories for the authenticated user
    List {
        #[arg(long, default_value_t = 30)]
        limit: u32,
    },
    /// Create a new repository on GitHub and initialize it locally
    Create {
        /// Repository name, or owner/name to create under an org
        name: String,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        private: bool,
        /// Initialize the current directory as the repo instead of creating a
        /// new subdirectory (publishes files already here)
        #[arg(long)]
        here: bool,
        /// Create and commit locally but don't push to GitHub yet
        #[arg(long)]
        no_push: bool,
    },
    /// Initialize a new local git repository (no GitHub repo created)
    Init {
        /// Directory to initialize (defaults to the current directory)
        dir: Option<String>,
    },
    /// Delete a repository (requires typing the full owner/repo to confirm)
    Delete {
        /// owner/repo — must be given in full, no default-to-current-dir, as a safety measure
        repo: String,
    },
    /// Change a repository's visibility
    Visibility {
        repo: String,
        #[arg(value_parser = ["public", "private"])]
        visibility: String,
    },
    /// Rename a repository
    Rename {
        /// owner/repo to rename
        repo: String,
        /// New repository name (without owner prefix)
        new_name: String,
    },
    /// Change a repository's default branch
    DefaultBranch {
        /// owner/repo to update
        repo: String,
        /// Branch name to set as default
        branch: String,
    },
    /// List a repository's collaborators
    Collaborators { repo: String },
    /// Add a collaborator to a repository
    AddCollaborator {
        repo: String,
        username: String,
        #[arg(long, value_parser = ["pull", "push", "admin", "maintain", "triage"], default_value = "push")]
        permission: String,
    },
    /// Remove a collaborator from a repository
    RemoveCollaborator { repo: String, username: String },
    /// Show branch protection settings for a branch
    BranchProtection { repo: String, branch: String },
    /// Protect a branch
    Protect {
        repo: String,
        branch: String,
        #[arg(long)]
        require_reviews: Option<u64>,
        /// Comma-separated list of required status checks
        #[arg(long)]
        require_status_checks: Option<String>,
        #[arg(long)]
        enforce_admins: bool,
    },
}

/// Print a file's contents from a repo, given "owner/repo/path/to/file"
/// instead of a full raw.githubusercontent.com URL.
pub fn raw(client: &Client, spec: &str, git_ref: Option<String>) -> Result<()> {
    let mut parts = spec.splitn(3, '/');
    let owner = parts.next().filter(|s| !s.is_empty());
    let name = parts.next().filter(|s| !s.is_empty());
    let path = parts.next().filter(|s| !s.is_empty());
    let (Some(owner), Some(name), Some(path)) = (owner, name, path) else {
        anyhow::bail!("expected \"owner/repo/path/to/file\", got \"{spec}\"");
    };

    let git_ref = match git_ref {
        Some(r) => r,
        None => {
            let data: Value = client.get(&format!("/repos/{owner}/{name}"))?;
            data["default_branch"]
                .as_str()
                .unwrap_or("main")
                .to_string()
        }
    };

    let url = format!("https://raw.githubusercontent.com/{owner}/{name}/{git_ref}/{path}");
    let text = client.get_raw(&url, "*/*")?;
    print!("{text}");
    Ok(())
}

fn resolve(repo: Option<String>) -> Result<(String, String)> {
    match repo {
        Some(slug) => git::parse_slug(&slug),
        None => {
            let r = GhRepo::detect()?;
            Ok((r.owner, r.name))
        }
    }
}

pub fn run(client: &Client, cmd: RepoCommand) -> Result<()> {
    match cmd {
        RepoCommand::View { repo } => view(client, repo),
        RepoCommand::Clone { repo, dir } => clone(&repo, dir),
        RepoCommand::Fork {
            repo,
            org,
            fork_name,
            default_branch_only,
            clone,
            dir,
            remote,
            remote_name,
        } => fork(
            client,
            repo,
            org,
            fork_name,
            default_branch_only,
            clone,
            dir,
            remote,
            remote_name,
        ),
        RepoCommand::List { limit } => list(client, limit),
        RepoCommand::Create {
            name,
            description,
            private,
            here,
            no_push,
        } => create(client, &name, description, private, here, no_push),
        RepoCommand::Init { dir } => init(dir.as_deref()),
        RepoCommand::Delete { repo } => delete(client, &repo),
        RepoCommand::Visibility {
            repo,
            visibility: vis,
        } => visibility(client, &repo, &vis),
        RepoCommand::Rename { repo, new_name } => rename(client, &repo, &new_name),
        RepoCommand::DefaultBranch { repo, branch } => default_branch(client, &repo, &branch),
        RepoCommand::Collaborators { repo } => collaborators(client, &repo),
        RepoCommand::AddCollaborator {
            repo,
            username,
            permission,
        } => add_collaborator(client, &repo, &username, &permission),
        RepoCommand::RemoveCollaborator { repo, username } => {
            remove_collaborator(client, &repo, &username)
        }
        RepoCommand::BranchProtection { repo, branch } => branch_protection(client, &repo, &branch),
        RepoCommand::Protect {
            repo,
            branch,
            require_reviews,
            require_status_checks,
            enforce_admins,
        } => protect(
            client,
            &repo,
            &branch,
            require_reviews,
            require_status_checks,
            enforce_admins,
        ),
    }
}

fn view(client: &Client, repo: Option<String>) -> Result<()> {
    let (owner, name) = resolve(repo)?;
    let data: Value = client.get(&format!("/repos/{owner}/{name}"))?;

    let full_name = data["full_name"].as_str().unwrap_or("?");
    let description = data["description"].as_str().unwrap_or("");
    let stars = data["stargazers_count"].as_u64().unwrap_or(0);
    let forks = data["forks_count"].as_u64().unwrap_or(0);
    let open_issues = data["open_issues_count"].as_u64().unwrap_or(0);
    let default_branch = data["default_branch"].as_str().unwrap_or("?");
    let url = data["html_url"].as_str().unwrap_or("");
    let private = data["private"].as_bool().unwrap_or(false);

    let requested_slug = format!("{owner}/{name}");
    println!("{}", full_name.bold());
    if full_name != "?" && !full_name.eq_ignore_ascii_case(&requested_slug) {
        println!("{}", format!("redirected from {requested_slug}").dimmed());
    }
    if !description.is_empty() {
        println!("{description}");
    }
    println!();
    println!(
        "{}  {} stars   {} forks   {} open issues   default branch: {}",
        if private { "private".yellow() } else { "public".green() },
        stars,
        forks,
        open_issues,
        default_branch.cyan(),
    );
    println!("{}", url.underline());
    Ok(())
}

fn clone(repo: &str, dir: Option<String>) -> Result<()> {
    let (owner, name) = git::parse_slug(repo)?;
    let url = format!("https://github.com/{owner}/{name}.git");
    git::clone(&url, dir.as_ref().map(std::path::Path::new))
}

fn resolve_repo_spec(repo: Option<String>) -> Result<(String, String)> {
    match repo {
        Some(spec) => {
            if let Some(parsed) = GhRepo::parse(&spec) {
                return Ok((parsed.owner, parsed.name));
            }
            let (owner, name) = git::parse_slug(&spec)?;
            let cleaned_name = name.trim_end_matches('/').trim_end_matches(".git").to_string();
            if cleaned_name.is_empty() || cleaned_name.contains('/') {
                anyhow::bail!("expected \"owner/repo\", got \"{spec}\"");
            }
            Ok((owner, cleaned_name))
        }
        None => {
            let detected = GhRepo::detect()?;
            Ok((detected.owner, detected.name))
        }
    }
}

fn build_fork_payload(
    org: Option<&str>,
    fork_name: Option<&str>,
    default_branch_only: bool,
) -> Value {
    let mut payload = Map::new();
    if let Some(organization) = org {
        payload.insert("organization".to_string(), json!(organization));
    }
    if let Some(custom_name) = fork_name {
        payload.insert("name".to_string(), json!(custom_name));
    }
    if default_branch_only {
        payload.insert("default_branch_only".to_string(), json!(true));
    }
    Value::Object(payload)
}

fn clone_fork_with_retry(clone_url: &str, target_dir: &Path) -> Result<(git2::Repository, PathBuf)> {
    let target_existed = target_dir.exists();
    let backoff_seconds = [1u64, 2, 2, 3, 3];

    for (attempt, delay) in backoff_seconds.iter().copied().enumerate() {
        match git::clone_into(clone_url, Some(target_dir)) {
            Ok(result) => return Ok(result),
            Err(err) => {
                if target_existed {
                    return Err(err);
                }
                if target_dir.exists() {
                    let _ = std::fs::remove_dir_all(target_dir);
                }
                if attempt == 0 {
                    eprintln!("Waiting for GitHub to finish preparing the fork...");
                }
                thread::sleep(Duration::from_secs(delay));
            }
        }
    }

    git::clone_into(clone_url, Some(target_dir))
}

#[allow(clippy::too_many_arguments)]
fn fork(
    client: &Client,
    repo: Option<String>,
    org: Option<String>,
    fork_name: Option<String>,
    default_branch_only: bool,
    clone_fork: bool,
    dir: Option<String>,
    configure_remote: bool,
    remote_name: Option<String>,
) -> Result<()> {
    client.require_token()?;
    let (owner, name) = resolve_repo_spec(repo)?;
    let payload = build_fork_payload(org.as_deref(), fork_name.as_deref(), default_branch_only);
    let data: Value = client.post(&format!("/repos/{owner}/{name}/forks"), &payload)?;

    let fork_repo_name = data["name"]
        .as_str()
        .or(fork_name.as_deref())
        .unwrap_or(&name);
    let full_name = data["full_name"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| {
            if let Some(organization) = org.as_deref() {
                format!("{organization}/{fork_repo_name}")
            } else {
                fork_repo_name.to_string()
            }
        });
    let html_url = data["html_url"].as_str().unwrap_or("");
    let clone_url = data["clone_url"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://github.com/{full_name}.git"));
    let upstream_url = data["parent"]["clone_url"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://github.com/{owner}/{name}.git"));

    println!(
        "{} Forked {owner}/{name} -> {}",
        "✓".green().bold(),
        full_name.bold()
    );
    if !html_url.is_empty() {
        println!("{}", html_url.underline());
    }

    if clone_fork {
        let target_dir = PathBuf::from(dir.as_deref().unwrap_or(fork_repo_name));
        let (cloned_repo, resolved_dir) = clone_fork_with_retry(&clone_url, &target_dir)?;
        git::ensure_remote(&cloned_repo, "upstream", &upstream_url)?;
        println!(
            "{} Cloned {} into {}",
            "✓".green().bold(),
            full_name.bold(),
            resolved_dir.display()
        );
        println!(
            "{} Added upstream remote ({upstream_url})",
            "✓".green().bold()
        );
        println!("\n  cd {}", resolved_dir.display());
    } else if configure_remote {
        let chosen_remote = remote_name.as_deref().unwrap_or("origin");
        let local_repo = git::open_current()?;
        match git::configure_fork_remote(&local_repo, chosen_remote, &clone_url)? {
            ForkRemoteOutcome::RenamedOriginToUpstream => {
                println!(
                    "{} Renamed origin -> upstream, set origin to {clone_url}",
                    "✓".green().bold()
                );
            }
            ForkRemoteOutcome::AddedRemote => {
                println!(
                    "{} Added remote {} ({clone_url})",
                    "✓".green().bold(),
                    chosen_remote.cyan()
                );
            }
            ForkRemoteOutcome::UpdatedRemote => {
                println!(
                    "{} Updated remote {} ({clone_url})",
                    "✓".green().bold(),
                    chosen_remote.cyan()
                );
            }
        }
    }

    Ok(())
}

fn create(
    client: &Client,
    name: &str,
    description: Option<String>,
    private: bool,
    here: bool,
    no_push: bool,
) -> Result<()> {
    let body = json!({
        "name": name,
        "description": description.unwrap_or_default(),
        "private": private,
    });

    let data: Value = if let Some((org, repo_name)) = name.split_once('/') {
        client.post(
            &format!("/orgs/{org}/repos"),
            &json!({
                "name": repo_name,
                "description": body["description"],
                "private": private,
            }),
        )?
    } else {
        client.post("/user/repos", &body)?
    };

    let full_name = data["full_name"].as_str().unwrap_or(name);
    let html_url = data["html_url"].as_str().unwrap_or("");
    // The exact remote URL and the server-side repo name, straight from the
    // create response, so the local remote matches regardless of casing or
    // org routing.
    let clone_url = data["clone_url"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://github.com/{full_name}.git"));
    let repo_name = data["name"].as_str().unwrap_or(name);

    println!("{} Created {}", "✓".green().bold(), full_name.bold());
    println!("{}", html_url.underline());

    // Initialize locally so the new repo is immediately usable — this is the
    // step plain `gh repo create` leaves to the user, and skipping it is why
    // a freshly-created repo used to be "not a git repository".
    let path: PathBuf = if here {
        PathBuf::from(".")
    } else {
        PathBuf::from(repo_name)
    };

    let repo = git::init_repo(&path, Some(&clone_url))?;
    let existing_branch = repo.head().ok().and_then(|head| {
        head.is_branch()
            .then(|| head.shorthand().map(str::to_string))
            .flatten()
    });
    let branch = if let Some(branch) = existing_branch {
        println!("{} Added origin to existing local repo", "✓".green().bold());
        branch
    } else {
        // A README gives a new repository's first commit real content.
        let readme = path.join("README.md");
        if !readme.exists() {
            std::fs::write(&readme, format!("# {repo_name}\n"))
                .with_context(|| format!("writing {}", readme.display()))?;
        }
        let short = git::commit_all_in(&repo, "Initial commit")?;
        println!("{} Initialized local repo ({short})", "✓".green().bold());
        "main".to_string()
    };

    if no_push {
        println!("Skipped push (--no-push). Push later with `ghx push`.");
    } else {
        git::push_branch(&repo, "origin", &branch)?;
        println!("{} Pushed {} to origin", "✓".green().bold(), branch);
    }

    if !here {
        println!("\n  cd {repo_name}");
    }
    Ok(())
}

fn init(dir: Option<&str>) -> Result<()> {
    let path = PathBuf::from(dir.unwrap_or("."));
    git::init_repo(&path, None)?;
    let display = path.join(".git");
    println!(
        "{} Initialized empty git repository in {}",
        "✓".green().bold(),
        display.display()
    );
    Ok(())
}

fn delete(client: &Client, repo: &str) -> Result<()> {
    let (owner, name) = git::parse_slug(repo)?;
    client.delete(&format!("/repos/{owner}/{name}"))?;
    println!("{} Deleted {}", "✓".green().bold(), repo);
    Ok(())
}

fn visibility(client: &Client, repo: &str, visibility: &str) -> Result<()> {
    let (owner, name) = git::parse_slug(repo)?;
    let private = visibility == "private";
    let body = json!({ "private": private });
    let _: Value = client.patch(&format!("/repos/{owner}/{name}"), &body)?;
    println!(
        "{} Set {repo} to {visibility}",
        "✓".green().bold()
    );
    Ok(())
}

fn rename(client: &Client, repo: &str, new_name: &str) -> Result<()> {
    client.require_token()?;
    let (owner, name) = git::parse_slug(repo)?;
    let body = json!({ "name": new_name });
    let updated: Value = client.patch(&format!("/repos/{owner}/{name}"), &body)?;
    let full_name = updated["full_name"].as_str().unwrap_or(new_name);
    let html_url = updated["html_url"].as_str().unwrap_or("");
    println!(
        "{} Renamed {owner}/{name} -> {}",
        "✓".green().bold(),
        full_name.bold()
    );
    if !html_url.is_empty() {
        println!("{}", html_url.underline());
    }
    Ok(())
}

fn default_branch(client: &Client, repo: &str, branch: &str) -> Result<()> {
    client.require_token()?;
    let (owner, name) = git::parse_slug(repo)?;
    let body = json!({ "default_branch": branch });
    let _: Value = client.patch(&format!("/repos/{owner}/{name}"), &body)?;
    println!(
        "{} Set default branch of {owner}/{name} to {}",
        "✓".green().bold(),
        branch.cyan()
    );
    Ok(())
}

fn collaborators(client: &Client, repo: &str) -> Result<()> {
    let (owner, name) = git::parse_slug(repo)?;
    let collaborators: Vec<Value> = client.get(&format!("/repos/{owner}/{name}/collaborators"))?;
    for c in &collaborators {
        let login = c["login"].as_str().unwrap_or("?");
        let permissions = &c["permissions"];
        println!("{:<25} {}", login.bold(), permissions);
    }
    Ok(())
}

fn add_collaborator(client: &Client, repo: &str, username: &str, permission: &str) -> Result<()> {
    let (owner, name) = git::parse_slug(repo)?;
    let body = json!({ "permission": permission });
    client.put(
        &format!("/repos/{owner}/{name}/collaborators/{username}"),
        &body,
    )?;
    println!(
        "{} Added {username} to {repo} with {permission} permission",
        "✓".green().bold()
    );
    Ok(())
}

fn remove_collaborator(client: &Client, repo: &str, username: &str) -> Result<()> {
    let (owner, name) = git::parse_slug(repo)?;
    client.delete(&format!(
        "/repos/{owner}/{name}/collaborators/{username}"
    ))?;
    println!("{} Removed {username} from {repo}", "✓".green().bold());
    Ok(())
}

fn branch_protection(client: &Client, repo: &str, branch: &str) -> Result<()> {
    let (owner, name) = git::parse_slug(repo)?;
    let (status, data) = client.get_status(&format!(
        "/repos/{owner}/{name}/branches/{branch}/protection"
    ))?;
    if status == 404 {
        println!("{} is not protected", branch.bold());
        return Ok(());
    }
    if status >= 400 {
        anyhow::bail!("GitHub API error ({status}): {data}");
    }
    println!("{data:#}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn protect(
    client: &Client,
    repo: &str,
    branch: &str,
    require_reviews: Option<u64>,
    require_status_checks: Option<String>,
    enforce_admins: bool,
) -> Result<()> {
    let (owner, name) = git::parse_slug(repo)?;

    let required_status_checks = match require_status_checks {
        Some(checks) => {
            let contexts: Vec<String> = checks.split(',').map(|s| s.trim().to_string()).collect();
            json!({ "strict": true, "contexts": contexts })
        }
        None => Value::Null,
    };

    let required_pull_request_reviews = match require_reviews {
        Some(n) => json!({ "required_approving_review_count": n }),
        None => Value::Null,
    };

    let body = json!({
        "required_status_checks": required_status_checks,
        "enforce_admins": enforce_admins,
        "required_pull_request_reviews": required_pull_request_reviews,
        "restrictions": Value::Null,
    });

    let _: Value = client.put_json(
        &format!("/repos/{owner}/{name}/branches/{branch}/protection"),
        &body,
    )?;
    println!(
        "{} Protected branch {} on {repo}",
        "✓".green().bold(),
        branch.bold()
    );
    Ok(())
}

fn list(client: &Client, limit: u32) -> Result<()> {
    let repos: Vec<Value> = client.get(&format!(
        "/user/repos?per_page={}&sort=updated",
        limit.min(100)
    ))?;
    for r in repos.iter().take(limit as usize) {
        let name = r["full_name"].as_str().unwrap_or("?");
        let private = r["private"].as_bool().unwrap_or(false);
        let tag = if private { "private".yellow() } else { "public".green() };
        println!("{name:<45} {tag}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{build_fork_payload, resolve_repo_spec};
    use serde_json::json;

    #[test]
    fn fork_payload_omits_unset_fields() {
        assert_eq!(build_fork_payload(None, None, false), json!({}));
    }

    #[test]
    fn fork_payload_includes_org_name_and_default_branch_only() {
        assert_eq!(
            build_fork_payload(Some("my-org"), Some("renamed-repo"), true),
            json!({
                "organization": "my-org",
                "name": "renamed-repo",
                "default_branch_only": true,
            })
        );
    }

    #[test]
    fn resolve_repo_spec_accepts_slug_and_github_urls() {
        assert_eq!(
            resolve_repo_spec(Some("octocat/hello-world".to_string())).unwrap(),
            ("octocat".to_string(), "hello-world".to_string())
        );
        assert_eq!(
            resolve_repo_spec(Some("octocat/hello-world.git".to_string())).unwrap(),
            ("octocat".to_string(), "hello-world".to_string())
        );
        assert_eq!(
            resolve_repo_spec(Some("https://github.com/octocat/hello-world".to_string())).unwrap(),
            ("octocat".to_string(), "hello-world".to_string())
        );
        assert_eq!(
            resolve_repo_spec(Some("git@github.com:octocat/hello-world.git".to_string())).unwrap(),
            ("octocat".to_string(), "hello-world".to_string())
        );
        assert!(resolve_repo_spec(Some("not-a-repo".to_string())).is_err());
    }
}

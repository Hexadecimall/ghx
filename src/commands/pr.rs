use crate::api::{percent_encode_query_value, Client};
use crate::git::{self, GhRepo};
use anyhow::{bail, Context, Result};
use colored::Colorize;
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(clap::Subcommand)]
pub enum PrCommand {
    /// List pull requests
    List {
        #[arg(short = 'R', long)]
        repo: Option<String>,
        #[arg(long, default_value = "open")]
        state: String,
        #[arg(long, default_value_t = 30)]
        limit: u32,
    },
    /// View a pull request
    View {
        number: u64,
        #[arg(short = 'R', long)]
        repo: Option<String>,
        /// Show the diff instead of the summary
        #[arg(long)]
        diff: bool,
        /// Show all comments on the pull request
        #[arg(short = 'c', long)]
        comments: bool,
    },
    /// Create a pull request from the current branch
    Create {
        #[arg(short = 'R', long)]
        repo: Option<String>,
        #[arg(short = 't', long)]
        title: Option<String>,
        #[arg(short = 'b', long)]
        body: Option<String>,
        /// Read pull request body from a file
        #[arg(long, conflicts_with = "body")]
        body_file: Option<PathBuf>,
        /// Fill title and body from the latest commit message
        #[arg(long)]
        fill: bool,
        /// Target branch to merge into (defaults to the repo's default branch)
        #[arg(long)]
        base: Option<String>,
        /// Source branch (defaults to the current git branch)
        #[arg(long)]
        head: Option<String>,
        /// Create as a draft PR
        #[arg(long)]
        draft: bool,
    },
    /// Add a comment to a pull request
    Comment {
        number: u64,
        #[arg(short = 'R', long)]
        repo: Option<String>,
        #[arg(short = 'b', long)]
        body: String,
    },
    /// Show CI status checks for a pull request
    Checks {
        number: u64,
        #[arg(short = 'R', long)]
        repo: Option<String>,
    },
    /// Check out a pull request's branch locally
    Checkout {
        number: u64,
        #[arg(short = 'R', long)]
        repo: Option<String>,
    },
    /// Merge a pull request
    Merge {
        number: u64,
        #[arg(short = 'R', long)]
        repo: Option<String>,
        #[arg(long, value_parser = ["merge", "squash", "rebase"], default_value = "merge")]
        method: String,
    },
    /// Close a pull request without merging
    Close {
        number: u64,
        #[arg(short = 'R', long)]
        repo: Option<String>,
    },
    /// Reopen a closed pull request
    Reopen {
        number: u64,
        #[arg(short = 'R', long)]
        repo: Option<String>,
    },
    /// Mark a draft pull request as ready for review
    Ready {
        number: u64,
        #[arg(short = 'R', long)]
        repo: Option<String>,
    },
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

pub fn run(client: &Client, cmd: PrCommand) -> Result<()> {
    match cmd {
        PrCommand::List { repo, state, limit } => list(client, repo, &state, limit),
        PrCommand::View {
            number,
            repo,
            diff,
            comments,
        } => view(client, repo, number, diff, comments),
        PrCommand::Create {
            repo,
            title,
            body,
            body_file,
            fill,
            base,
            head,
            draft,
        } => create(client, repo, title, body, body_file, fill, base, head, draft),
        PrCommand::Comment { number, repo, body } => comment(client, repo, number, body),
        PrCommand::Checks { number, repo } => checks(client, repo, number),
        PrCommand::Checkout { number, repo } => checkout(client, repo, number),
        PrCommand::Merge {
            number,
            repo,
            method,
        } => merge(client, repo, number, &method),
        PrCommand::Close { number, repo } => close(client, repo, number),
        PrCommand::Reopen { number, repo } => reopen(client, repo, number),
        PrCommand::Ready { number, repo } => ready(client, repo, number),
    }
}

fn list(client: &Client, repo: Option<String>, state: &str, limit: u32) -> Result<()> {
    let (owner, name) = resolve(repo)?;
    let prs: Vec<Value> = client.get(&format!(
        "/repos/{owner}/{name}/pulls?state={state}&per_page={}",
        limit.min(100)
    ))?;
    for pr in prs.iter().take(limit as usize) {
        let number = pr["number"].as_u64().unwrap_or(0);
        let title = pr["title"].as_str().unwrap_or("?");
        let author = pr["user"]["login"].as_str().unwrap_or("?");
        let branch = pr["head"]["ref"].as_str().unwrap_or("?");
        println!(
            "{} {}  {}  {}",
            format!("#{number}").green().bold(),
            title,
            branch.cyan(),
            format!("by {author}").dimmed()
        );
    }
    Ok(())
}

fn view(
    client: &Client,
    repo: Option<String>,
    number: u64,
    diff: bool,
    show_comments: bool,
) -> Result<()> {
    let (owner, name) = resolve(repo)?;
    if diff {
        let path = format!("/repos/{owner}/{name}/pulls/{number}");
        let text = client.get_raw(&path, "application/vnd.github.diff")?;
        println!("{text}");
        return Ok(());
    }

    let pr: Value = client.get(&format!("/repos/{owner}/{name}/pulls/{number}"))?;
    let title = pr["title"].as_str().unwrap_or("?");
    let state = pr["state"].as_str().unwrap_or("?");
    let author = pr["user"]["login"].as_str().unwrap_or("?");
    let base = pr["base"]["ref"].as_str().unwrap_or("?");
    let head = pr["head"]["ref"].as_str().unwrap_or("?");
    let body = pr["body"].as_str().unwrap_or("");
    let url = pr["html_url"].as_str().unwrap_or("");
    let comment_count = pr["comments"].as_u64().unwrap_or(0);

    println!(
        "{} {}",
        format!("#{number}").green().bold(),
        title.bold()
    );
    println!(
        "{}  {} -> {}  by {}",
        state.to_uppercase().yellow(),
        head.cyan(),
        base.cyan(),
        author
    );
    println!();
    if !body.is_empty() {
        println!("{body}");
        println!();
    }

    if show_comments {
        let comments: Vec<Value> = client.get_all_pages(&format!(
            "/repos/{owner}/{name}/issues/{number}/comments?per_page=100"
        ))?;
        if comments.is_empty() {
            println!("{}", "no comments".dimmed());
        } else {
            println!("{}", format!("Comments ({}):", comments.len()).bold());
            println!();
            for entry in &comments {
                let comment_author = entry["user"]["login"].as_str().unwrap_or("?");
                let created_at = entry["created_at"].as_str().unwrap_or("");
                let comment_body = entry["body"].as_str().unwrap_or("");
                println!("{}  {}", comment_author.cyan().bold(), created_at.dimmed());
                if !comment_body.is_empty() {
                    println!("{comment_body}");
                }
                println!();
            }
        }
    } else if comment_count > 0 {
        let noun = if comment_count == 1 { "comment" } else { "comments" };
        println!(
            "{}",
            format!("{comment_count} {noun} — pass --comments (-c) to view the thread").dimmed()
        );
    }

    println!("{}", url.underline());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn create(
    client: &Client,
    repo: Option<String>,
    title: Option<String>,
    body: Option<String>,
    body_file: Option<PathBuf>,
    fill: bool,
    base: Option<String>,
    head: Option<String>,
    draft: bool,
) -> Result<()> {
    client.require_token()?;
    let (owner, name) = resolve(repo)?;

    let (filled_title, filled_body) = if fill {
        let detail = git::show_commit("HEAD", true)
            .context("--fill requires at least one commit on HEAD")?;
        let mut lines = detail.message.lines();
        let subject = lines.next().unwrap_or("").trim().to_string();
        let rest = lines.collect::<Vec<_>>().join("\n").trim().to_string();
        (Some(subject), Some(rest))
    } else {
        (None, None)
    };

    let resolved_title = title
        .or(filled_title)
        .filter(|text| !text.trim().is_empty())
        .context("a pull request title is required (-t) or pass --fill")?;

    let resolved_body = match (body, body_file) {
        (Some(inline), _) => inline,
        (None, Some(path)) => std::fs::read_to_string(&path)
            .with_context(|| format!("reading body file {}", path.display()))?,
        (None, None) => filled_body.unwrap_or_default(),
    };

    let base = match base {
        Some(branch_name) => branch_name,
        None => {
            let repo_data: Value = client.get(&format!("/repos/{owner}/{name}"))?;
            repo_data["default_branch"]
                .as_str()
                .unwrap_or("main")
                .to_string()
        }
    };
    let head = match head {
        Some(branch_name) => branch_name,
        None => git::current_branch().context("could not determine current branch")?,
    };

    if head == base {
        bail!(
            "head branch `{head}` is the same as base branch `{base}` — switch to a feature branch first"
        );
    }

    if !head.contains(':') {
        let encoded_head = percent_encode_query_value(&head);
        if let Ok((status, _)) =
            client.get_status(&format!("/repos/{owner}/{name}/branches/{encoded_head}"))
        {
            if status == 404 {
                bail!(
                    "branch `{head}` has not been pushed to {owner}/{name} yet — run `ghx push -u origin {head}` first"
                );
            }
        }
    }

    let payload = json!({
        "title": resolved_title,
        "body": resolved_body,
        "base": base,
        "head": head,
        "draft": draft,
    });
    let pr: Value = match client.post(&format!("/repos/{owner}/{name}/pulls"), &payload) {
        Ok(created) => created,
        Err(err) => {
            let text = format!("{err:#}");
            if text.contains("No commits between") {
                bail!(
                    "{text}\nHint: push your local commits first with `ghx push -u origin {head}`"
                );
            }
            return Err(err);
        }
    };
    let number = pr["number"].as_u64().unwrap_or(0);
    let url = pr["html_url"].as_str().unwrap_or("");
    println!(
        "{} Created pull request {}",
        "✓".green().bold(),
        format!("#{number}").bold()
    );
    println!("{}", url.underline());
    Ok(())
}

fn comment(client: &Client, repo: Option<String>, number: u64, body: String) -> Result<()> {
    client.require_token()?;
    let (owner, name) = resolve(repo)?;
    let payload = json!({ "body": body });
    let _: Value = client.post(
        &format!("/repos/{owner}/{name}/issues/{number}/comments"),
        &payload,
    )?;
    println!(
        "{} Commented on pull request #{number}",
        "✓".green().bold()
    );
    Ok(())
}

fn checks(client: &Client, repo: Option<String>, number: u64) -> Result<()> {
    let (owner, name) = resolve(repo)?;
    let pr: Value = client.get(&format!("/repos/{owner}/{name}/pulls/{number}"))?;
    let sha = pr["head"]["sha"]
        .as_str()
        .context("pull request response missing head commit SHA")?;

    let check_runs_resp: Value = client.get(&format!(
        "/repos/{owner}/{name}/commits/{sha}/check-runs?per_page=100"
    ))?;
    let check_runs = check_runs_resp["check_runs"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    let combined_status: Value =
        client.get(&format!("/repos/{owner}/{name}/commits/{sha}/status"))?;
    let statuses = combined_status["statuses"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    if check_runs.is_empty() && statuses.is_empty() {
        println!("{}", "no checks reported for this pull request".dimmed());
        return Ok(());
    }

    for run in &check_runs {
        let check_name = run["name"].as_str().unwrap_or("?");
        let status = run["status"].as_str().unwrap_or("?");
        let conclusion = run["conclusion"].as_str().unwrap_or("");
        let label = if !conclusion.is_empty() {
            conclusion
        } else {
            status
        };
        let badge = match label {
            "success" => "✓".green().bold(),
            "failure" | "timed_out" | "cancelled" | "action_required" => "✗".red().bold(),
            "skipped" | "neutral" => "-".dimmed(),
            _ => "●".yellow().bold(),
        };
        println!("{badge} {:<40} {}", check_name.bold(), label.dimmed());
    }

    for status in &statuses {
        let context = status["context"].as_str().unwrap_or("?");
        let state = status["state"].as_str().unwrap_or("?");
        let badge = match state {
            "success" => "✓".green().bold(),
            "failure" | "error" => "✗".red().bold(),
            _ => "●".yellow().bold(),
        };
        println!("{badge} {:<40} {}", context.bold(), state.dimmed());
    }

    Ok(())
}

fn checkout(client: &Client, repo: Option<String>, number: u64) -> Result<()> {
    let (owner, name) = resolve(repo)?;
    let pr: Value = client.get(&format!("/repos/{owner}/{name}/pulls/{number}"))?;
    let head_ref = pr["head"]["ref"].as_str().unwrap_or("").to_string();
    let head_repo_full = pr["head"]["repo"]["full_name"].as_str().unwrap_or("");

    let local_branch = format!("pr-{number}");
    let remote_ref = if head_repo_full == format!("{owner}/{name}") {
        // Same-repo branch: fetch it directly.
        format!("refs/heads/{head_ref}")
    } else {
        // Fork PR: fetch via the special pull/<n>/head ref.
        format!("refs/pull/{number}/head")
    };
    git::fetch_ref_as_branch("origin", &remote_ref, &local_branch)
}

fn merge(client: &Client, repo: Option<String>, number: u64, method: &str) -> Result<()> {
    let (owner, name) = resolve(repo)?;
    let payload = json!({ "merge_method": method });
    let _: Value = client.put_json(&format!("/repos/{owner}/{name}/pulls/{number}/merge"), &payload)?;
    println!(
        "{} Merged pull request #{number} ({method})",
        "✓".green().bold()
    );
    Ok(())
}

fn close(client: &Client, repo: Option<String>, number: u64) -> Result<()> {
    let (owner, name) = resolve(repo)?;
    let payload = json!({ "state": "closed" });
    let _: Value = client.patch(&format!("/repos/{owner}/{name}/pulls/{number}"), &payload)?;
    println!("{} Closed pull request #{number}", "✓".green().bold());
    Ok(())
}

fn reopen(client: &Client, repo: Option<String>, number: u64) -> Result<()> {
    let (owner, name) = resolve(repo)?;
    let payload = json!({ "state": "open" });
    let _: Value = client.patch(&format!("/repos/{owner}/{name}/pulls/{number}"), &payload)?;
    println!("{} Reopened pull request #{number}", "✓".green().bold());
    Ok(())
}

fn ready(client: &Client, repo: Option<String>, number: u64) -> Result<()> {
    client.require_token()?;
    let (owner, name) = resolve(repo)?;
    let pr: Value = client.get(&format!("/repos/{owner}/{name}/pulls/{number}"))?;
    let node_id = pr["node_id"]
        .as_str()
        .context("pull request response missing node_id")?;
    let query = json!({
        "query": "mutation($id: ID!) { markPullRequestReadyForReview(input: { pullRequestId: $id }) { pullRequest { isDraft } } }",
        "variables": { "id": node_id },
    });
    let response: Value = client.post("/graphql", &query)?;
    if let Some(errors) = response.get("errors").and_then(Value::as_array) {
        if !errors.is_empty() {
            let messages: Vec<&str> = errors
                .iter()
                .filter_map(|item| item["message"].as_str())
                .collect();
            bail!("GitHub GraphQL error: {}", messages.join("; "));
        }
    }
    println!(
        "{} Marked pull request #{number} ready for review",
        "✓".green().bold()
    );
    Ok(())
}

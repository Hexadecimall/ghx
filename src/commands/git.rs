use crate::git;
use crate::highlight::Highlighter;
use anyhow::Result;
use colored::Colorize;

#[derive(clap::Subcommand)]
pub enum StashCommand {
    /// Save uncommitted changes and revert the working tree
    Save { message: Option<String> },
    /// List saved stashes
    List,
    /// Apply and remove a stash (defaults to the most recent)
    Pop {
        #[arg(default_value_t = 0)]
        index: usize,
    },
    /// Remove a stash without applying it (defaults to the most recent)
    Drop {
        #[arg(default_value_t = 0)]
        index: usize,
    },
}

#[derive(clap::Subcommand)]
pub enum RemoteCommand {
    /// List configured remotes
    List,
    /// Add a remote
    Add { name: String, url: String },
    /// Remove a remote
    Remove { name: String },
}

pub fn stash(cmd: StashCommand) -> Result<()> {
    match cmd {
        StashCommand::Save { message } => {
            git::stash_save(message.as_deref())?;
            println!("{} Stashed changes", "✓".green().bold());
            Ok(())
        }
        StashCommand::List => {
            let entries = git::stash_list()?;
            if entries.is_empty() {
                println!("{}", "no stashes".dimmed());
                return Ok(());
            }
            for e in entries {
                println!("{} {}", format!("stash@{{{}}}", e.index).yellow(), e.message);
            }
            Ok(())
        }
        StashCommand::Pop { index } => {
            git::stash_pop(index)?;
            println!("{} Popped stash@{{{index}}}", "✓".green().bold());
            Ok(())
        }
        StashCommand::Drop { index } => {
            git::stash_drop(index)?;
            println!("{} Dropped stash@{{{index}}}", "✓".green().bold());
            Ok(())
        }
    }
}

pub fn tag(
    create: Option<String>,
    message: Option<String>,
    delete: Option<String>,
    push: Option<String>,
) -> Result<()> {
    if let Some(name) = create {
        git::tag_create(&name, message.as_deref())?;
        println!("{} Created tag {}", "✓".green().bold(), name.cyan());
        if let Some(remote) = push {
            git::push_tag(&remote, &name)?;
            println!("{} Pushed tag {} to {}", "✓".green().bold(), name.cyan(), remote);
        }
        return Ok(());
    }
    if let Some(name) = delete {
        git::tag_delete(&name)?;
        println!("{} Deleted tag {}", "✓".green().bold(), name.cyan());
        return Ok(());
    }
    for name in git::tag_list()? {
        println!("{name}");
    }
    Ok(())
}

pub fn remote(cmd: RemoteCommand) -> Result<()> {
    match cmd {
        RemoteCommand::List => {
            for (name, url) in git::remote_list()? {
                println!("{:<15} {}", name.cyan(), url);
            }
            Ok(())
        }
        RemoteCommand::Add { name, url } => {
            git::remote_add(&name, &url)?;
            println!("{} Added remote {}", "✓".green().bold(), name.cyan());
            Ok(())
        }
        RemoteCommand::Remove { name } => {
            git::remote_remove(&name)?;
            println!("{} Removed remote {}", "✓".green().bold(), name.cyan());
            Ok(())
        }
    }
}

pub fn status() -> Result<()> {
    let entries = git::status_detailed()?;
    if entries.is_empty() {
        println!("{}", "working tree clean".green());
        return Ok(());
    }
    for entry in entries {
        let area = if entry.staged {
            "staged".green().bold()
        } else {
            "unstaged".yellow().bold()
        };
        let change = match entry.code.as_str() {
            "new" => entry.code.green(),
            "modified" => entry.code.yellow(),
            "deleted" => entry.code.red(),
            "conflict" => entry.code.red().bold(),
            _ => entry.code.normal(),
        };
        println!("{area:<10} {change:<10} {}", entry.path);
    }
    Ok(())
}

pub fn log(rev: Option<&str>, limit: usize, show_email: bool) -> Result<()> {
    for entry in git::log_range(rev, limit)? {
        if show_email && !entry.email.is_empty() {
            println!(
                "{} {}  {} <{}>  {}",
                entry.id.yellow(),
                entry.summary,
                entry.author.cyan(),
                entry.email.dimmed(),
                entry.time.dimmed()
            );
        } else {
            println!(
                "{} {}  {}  {}",
                entry.id.yellow(),
                entry.summary,
                entry.author.cyan(),
                entry.time.dimmed()
            );
        }
    }
    Ok(())
}

pub fn diff(staged: bool, stat: bool, paths: Vec<String>) -> Result<()> {
    let text = git::diff_filtered(staged, stat, &paths)?;
    if stat {
        if text.trim().is_empty() {
            println!("{}", "no changes".dimmed());
        } else {
            print!("{text}");
        }
    } else {
        Highlighter::new().print_diff(&text);
    }
    Ok(())
}

pub fn show(rev: &str, stat: bool) -> Result<()> {
    let detail = git::show_commit(rev, stat)?;
    println!("{} {}", "commit".yellow(), detail.id.yellow().bold());
    if detail.author_email.is_empty() {
        println!("Author: {}", detail.author_name.cyan());
    } else {
        println!(
            "Author: {} <{}>",
            detail.author_name.cyan(),
            detail.author_email.dimmed()
        );
    }
    println!("Date:   {}", detail.time.dimmed());
    println!();
    for line in detail.message.lines() {
        println!("    {line}");
    }
    println!();
    if stat {
        print!("{}", detail.diff);
    } else {
        Highlighter::new().print_diff(&detail.diff);
    }
    Ok(())
}

pub fn branch(create: Option<String>, delete: Option<String>) -> Result<()> {
    if let Some(name) = create {
        git::branch_create(&name)?;
        println!("{} Created branch {}", "✓".green().bold(), name.cyan());
        return Ok(());
    }
    if let Some(name) = delete {
        git::branch_delete(&name)?;
        println!("{} Deleted branch {}", "✓".green().bold(), name.cyan());
        return Ok(());
    }
    let branches = git::branch_list()?;
    if branches.is_empty() {
        if let Some(unborn) = git::unborn_branch()? {
            println!("* {} {}", unborn.green().bold(), "(no commits yet)".dimmed());
        }
        return Ok(());
    }
    for (name, is_current) in branches {
        if is_current {
            println!("* {}", name.green().bold());
        } else {
            println!("  {name}");
        }
    }
    Ok(())
}

pub fn checkout(refname: &str) -> Result<()> {
    git::checkout(refname)?;
    println!("{} Switched to {}", "✓".green().bold(), refname.cyan());
    Ok(())
}

pub fn add(paths: Vec<String>, dry_run: bool) -> Result<()> {
    if dry_run {
        let candidates = git::add_dry_run(&paths)?;
        if candidates.is_empty() {
            println!("{}", "nothing to stage".dimmed());
        } else {
            for candidate in candidates {
                println!("would stage  {candidate}");
            }
        }
        return Ok(());
    }
    if paths.is_empty() {
        git::add_all()?;
    } else {
        git::add(&paths)?;
    }
    println!("{} Staged changes", "✓".green().bold());
    Ok(())
}

pub fn restore(paths: Vec<String>, staged: bool) -> Result<()> {
    git::restore(&paths, staged)?;
    if staged {
        println!("{} Unstaged {} path(s)", "✓".green().bold(), paths.len());
    } else {
        println!("{} Restored {} path(s)", "✓".green().bold(), paths.len());
    }
    Ok(())
}

pub fn untrack(paths: Vec<String>) -> Result<()> {
    git::untrack(&paths)?;
    println!(
        "{} Removed {} path(s) from the index (kept on disk)",
        "✓".green().bold(),
        paths.len()
    );
    Ok(())
}

pub fn commit(
    message: Option<String>,
    generate: bool,
    amend: bool,
    allow_empty: bool,
) -> Result<()> {
    let resolved_message = if generate {
        let diff = crate::git::diff(true)?;
        Some(crate::ai::generate_commit_message(&diff)?)
    } else {
        message
    };
    if !amend && resolved_message.is_none() {
        anyhow::bail!("a commit message is required (-m) or use --generate");
    }
    let id = git::commit_opts(resolved_message.as_deref(), amend, allow_empty)?;
    let verb = if amend { "Amended" } else { "Committed" };
    if let Some(summary) = resolved_message
        .as_deref()
        .and_then(|text| text.lines().next())
    {
        println!("{} {verb} {} - {}", "✓".green().bold(), id.yellow(), summary);
    } else {
        println!("{} {verb} {}", "✓".green().bold(), id.yellow());
    }
    Ok(())
}

pub fn fetch(remote: &str) -> Result<()> {
    git::fetch(remote)?;
    println!("{} Fetched {}", "✓".green().bold(), remote);
    Ok(())
}

pub fn pull(remote: &str, rebase_mode: bool, merge_mode: bool) -> Result<()> {
    let summary = git::pull_opts(remote, rebase_mode, merge_mode)?;
    println!("{} Pulled {} ({summary})", "✓".green().bold(), remote);
    Ok(())
}

pub fn push(
    remote: &str,
    branch: Option<&str>,
    force: bool,
    force_with_lease: bool,
    set_upstream: bool,
    delete: bool,
) -> Result<()> {
    git::push_full(remote, branch, force, force_with_lease, set_upstream, delete)?;
    if delete {
        println!(
            "{} Deleted {} on {}",
            "✓".green().bold(),
            branch.unwrap_or("ref").cyan(),
            remote
        );
    } else if force || force_with_lease {
        println!("{} Force-pushed to {}", "✓".green().bold(), remote);
    } else {
        println!("{} Pushed to {}", "✓".green().bold(), remote);
    }
    Ok(())
}

pub fn config(key: &str, value: Option<&str>, global: bool, unset: bool) -> Result<()> {
    if unset {
        git::config_unset(key, global)?;
        println!("{} Unset {}", "✓".green().bold(), key.cyan());
        return Ok(());
    }
    if let Some(new_value) = value {
        git::config_set(key, new_value, global)?;
        println!("{} Set {} = {}", "✓".green().bold(), key.cyan(), new_value);
        return Ok(());
    }
    match git::config_get(key, global)? {
        Some(existing) => println!("{existing}"),
        None => anyhow::bail!("git config key `{key}` is not set"),
    }
    Ok(())
}

pub fn clone(url: &str, dir: Option<&str>) -> Result<()> {
    git::clone(url, dir.map(std::path::Path::new))
}

pub fn reset(mode: &str, target: &str) -> Result<()> {
    git::reset(mode, target)?;
    println!("{} Reset ({}) to {}", "✓".green().bold(), mode, target.cyan());
    Ok(())
}

pub fn merge(branch: &str) -> Result<()> {
    let result = git::merge(branch)?;
    println!("{} {}", "✓".green().bold(), result);
    Ok(())
}

pub fn rebase(onto: &str) -> Result<()> {
    let result = git::rebase(onto)?;
    println!("{} {}", "✓".green().bold(), result);
    Ok(())
}

pub fn cherry_pick(commit_ref: &str) -> Result<()> {
    let id = git::cherry_pick(commit_ref)?;
    println!("{} Cherry-picked as {}", "✓".green().bold(), id.yellow());
    Ok(())
}

pub fn blame(path: &str) -> Result<()> {
    let hl = Highlighter::new();
    for line in git::blame(path)? {
        print!(
            "{} {:<16} {:>4}  ",
            line.commit.yellow(),
            line.author.cyan(),
            line.line_no
        );
        hl.print_line(path, &line.content);
    }
    Ok(())
}

#[derive(clap::Subcommand)]
pub enum WorktreeCommand {
    /// List worktrees
    List,
    /// Add a new worktree
    Add {
        /// Name of the worktree
        name: String,
        /// Path to create the worktree at
        path: String,
        /// Create a new branch for the worktree (defaults to `name`)
        #[arg(long)]
        branch: Option<String>,
    },
    /// Remove a worktree
    Remove { name: String },
}

pub fn worktree(cmd: WorktreeCommand) -> Result<()> {
    match cmd {
        WorktreeCommand::List => {
            for wt in git::worktree_list()? {
                println!("{:<20} {}", wt.name.cyan(), wt.path);
            }
            Ok(())
        }
        WorktreeCommand::Add { name, path, branch } => {
            let branch = branch.unwrap_or_else(|| name.clone());
            git::worktree_add(&name, &path, Some(&branch))?;
            println!(
                "{} Added worktree {} at {} (branch {})",
                "✓".green().bold(),
                name.cyan(),
                path,
                branch.cyan()
            );
            Ok(())
        }
        WorktreeCommand::Remove { name } => {
            git::worktree_remove(&name)?;
            println!("{} Removed worktree {}", "✓".green().bold(), name.cyan());
            Ok(())
        }
    }
}

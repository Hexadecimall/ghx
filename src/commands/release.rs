use crate::api::{percent_encode_query_value, Client};
use crate::git::{self, GhRepo};
use anyhow::{bail, Context, Result};
use colored::Colorize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(clap::Subcommand)]
pub enum ReleaseCommand {
    /// List releases for a repository
    List {
        #[arg(short = 'R', long)]
        repo: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: u32,
    },
    /// View a release (defaults to the latest release)
    View {
        /// Release tag (defaults to the latest release)
        tag: Option<String>,
        #[arg(short = 'R', long)]
        repo: Option<String>,
    },
    /// Create a GitHub release and optionally upload asset files
    Create {
        /// Tag name for the release
        tag: String,
        /// Asset files to upload to the new release
        files: Vec<PathBuf>,
        #[arg(short = 'R', long)]
        repo: Option<String>,
        /// Release title (defaults to the tag name)
        #[arg(short = 't', long)]
        title: Option<String>,
        /// Release notes body
        #[arg(short = 'n', long)]
        notes: Option<String>,
        /// Read release notes from a file
        #[arg(long, conflicts_with = "notes")]
        notes_file: Option<PathBuf>,
        /// Target commitish or branch for the tag
        #[arg(long)]
        target: Option<String>,
        /// Save the release as a draft
        #[arg(long)]
        draft: bool,
        /// Mark the release as a prerelease
        #[arg(long)]
        prerelease: bool,
        /// Automatically generate release notes on GitHub
        #[arg(long)]
        generate_notes: bool,
    },
    /// Upload binary assets to an existing release
    Upload {
        /// Tag name of the target release
        tag: String,
        /// Files to upload
        #[arg(required = true)]
        files: Vec<PathBuf>,
        #[arg(short = 'R', long)]
        repo: Option<String>,
        /// Overwrite existing assets with the same filename
        #[arg(long)]
        clobber: bool,
    },
    /// Download assets from a release (defaults to the latest release)
    Download {
        /// Release tag (defaults to the latest release)
        tag: Option<String>,
        #[arg(short = 'R', long)]
        repo: Option<String>,
        /// Destination directory (defaults to the current directory)
        #[arg(short = 'D', long)]
        dir: Option<PathBuf>,
        /// Only download assets matching this wildcard pattern (e.g. '*.dmg')
        #[arg(short = 'p', long)]
        pattern: Option<String>,
    },
    /// Delete a release
    Delete {
        /// Tag name of the release to delete
        tag: String,
        #[arg(short = 'R', long)]
        repo: Option<String>,
        /// Also delete the remote git tag
        #[arg(long)]
        cleanup_tag: bool,
    },
}

fn resolve(repo: Option<String>) -> Result<(String, String)> {
    match repo {
        Some(slug) => git::parse_slug(&slug),
        None => {
            let detected = GhRepo::detect()?;
            Ok((detected.owner, detected.name))
        }
    }
}

pub fn run(client: &Client, cmd: ReleaseCommand) -> Result<()> {
    match cmd {
        ReleaseCommand::List { repo, limit } => list(client, repo, limit),
        ReleaseCommand::View { tag, repo } => view(client, repo, tag),
        ReleaseCommand::Create {
            tag,
            files,
            repo,
            title,
            notes,
            notes_file,
            target,
            draft,
            prerelease,
            generate_notes,
        } => create(
            client,
            repo,
            &tag,
            &files,
            title,
            notes,
            notes_file,
            target,
            draft,
            prerelease,
            generate_notes,
        ),
        ReleaseCommand::Upload {
            tag,
            files,
            repo,
            clobber,
        } => upload(client, repo, &tag, &files, clobber),
        ReleaseCommand::Download {
            tag,
            repo,
            dir,
            pattern,
        } => download(client, repo, tag, dir, pattern),
        ReleaseCommand::Delete {
            tag,
            repo,
            cleanup_tag,
        } => delete(client, repo, &tag, cleanup_tag),
    }
}

fn format_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn upload_base_url(upload_url: &str) -> &str {
    upload_url
        .split_once('{')
        .map(|(prefix, _)| prefix)
        .unwrap_or(upload_url)
}

fn content_type_for(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("zip") => "application/zip",
        Some("gz") | Some("tgz") => "application/gzip",
        Some("tar") => "application/x-tar",
        Some("json") => "application/json",
        Some("txt") | Some("sha256") | Some("asc") | Some("sig") => "text/plain",
        _ => "application/octet-stream",
    }
}

fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let pattern_bytes = pattern.as_bytes();
    let text_bytes = text.as_bytes();
    let mut pattern_index = 0usize;
    let mut text_index = 0usize;
    let mut star_index: Option<usize> = None;
    let mut match_index = 0usize;

    while text_index < text_bytes.len() {
        if pattern_index < pattern_bytes.len()
            && (pattern_bytes[pattern_index] == b'?'
                || pattern_bytes[pattern_index] == text_bytes[text_index])
        {
            pattern_index += 1;
            text_index += 1;
        } else if pattern_index < pattern_bytes.len() && pattern_bytes[pattern_index] == b'*' {
            star_index = Some(pattern_index);
            match_index = text_index;
            pattern_index += 1;
        } else if let Some(saved_star) = star_index {
            pattern_index = saved_star + 1;
            match_index += 1;
            text_index = match_index;
        } else {
            return false;
        }
    }

    while pattern_index < pattern_bytes.len() && pattern_bytes[pattern_index] == b'*' {
        pattern_index += 1;
    }

    pattern_index == pattern_bytes.len()
}

fn fetch_release(client: &Client, owner: &str, name: &str, tag: Option<&str>) -> Result<Value> {
    let path = match tag {
        Some(tag_name) => format!(
            "/repos/{owner}/{name}/releases/tags/{}",
            percent_encode_query_value(tag_name)
        ),
        None => format!("/repos/{owner}/{name}/releases/latest"),
    };
    client.get(&path)
}

fn upload_assets_to_release(
    client: &Client,
    owner: &str,
    name: &str,
    release: &Value,
    files: &[PathBuf],
    clobber: bool,
) -> Result<()> {
    let raw_upload_url = release["upload_url"]
        .as_str()
        .context("GitHub release response missing upload_url")?;
    let base_upload_url = upload_base_url(raw_upload_url);
    let existing_assets = release["assets"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    for file_path in files {
        if !file_path.is_file() {
            bail!("asset path is not a file: {}", file_path.display());
        }
        let file_name = file_path
            .file_name()
            .and_then(|segment| segment.to_str())
            .with_context(|| format!("invalid filename: {}", file_path.display()))?;

        if let Some(existing) = existing_assets
            .iter()
            .find(|asset| asset["name"].as_str() == Some(file_name))
        {
            if !clobber {
                bail!(
                    "asset `{file_name}` already exists on this release (pass --clobber to replace it)"
                );
            }
            if let Some(asset_id) = existing["id"].as_u64() {
                client.delete(&format!("/repos/{owner}/{name}/releases/assets/{asset_id}"))?;
            }
        }

        let target_url = format!(
            "{base_upload_url}?name={}",
            percent_encode_query_value(file_name)
        );
        let uploaded: Value =
            client.post_file(&target_url, content_type_for(file_path), file_path)?;
        let uploaded_size = uploaded["size"].as_u64().unwrap_or(0);
        println!(
            "{} Uploaded {} ({})",
            "✓".green().bold(),
            file_name.bold(),
            format_size(uploaded_size)
        );
    }

    Ok(())
}

fn list(client: &Client, repo: Option<String>, limit: u32) -> Result<()> {
    let (owner, name) = resolve(repo)?;
    let releases: Vec<Value> = client.get(&format!(
        "/repos/{owner}/{name}/releases?per_page={}",
        limit.min(100)
    ))?;
    if releases.is_empty() {
        println!("{}", "no releases".dimmed());
        return Ok(());
    }
    for release in releases.iter().take(limit as usize) {
        let tag = release["tag_name"].as_str().unwrap_or("?");
        let title = release["name"]
            .as_str()
            .filter(|text| !text.is_empty())
            .unwrap_or(tag);
        let is_draft = release["draft"].as_bool().unwrap_or(false);
        let is_prerelease = release["prerelease"].as_bool().unwrap_or(false);
        let badge = if is_draft {
            "draft".yellow()
        } else if is_prerelease {
            "pre-release".cyan()
        } else {
            "release".green()
        };
        let published = release["published_at"]
            .as_str()
            .or_else(|| release["created_at"].as_str())
            .unwrap_or("");
        let asset_count = release["assets"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0);
        println!(
            "{:<18} {:<12} {}  {}  {}",
            tag.bold(),
            badge,
            title,
            format!("{asset_count} asset(s)").dimmed(),
            published.dimmed()
        );
    }
    Ok(())
}

fn view(client: &Client, repo: Option<String>, tag: Option<String>) -> Result<()> {
    let (owner, name) = resolve(repo)?;
    let release = fetch_release(client, &owner, &name, tag.as_deref())?;
    let tag_name = release["tag_name"].as_str().unwrap_or("?");
    let title = release["name"]
        .as_str()
        .filter(|text| !text.is_empty())
        .unwrap_or(tag_name);
    let is_draft = release["draft"].as_bool().unwrap_or(false);
    let is_prerelease = release["prerelease"].as_bool().unwrap_or(false);
    let author = release["author"]["login"].as_str().unwrap_or("?");
    let published = release["published_at"]
        .as_str()
        .or_else(|| release["created_at"].as_str())
        .unwrap_or("?");
    let body = release["body"].as_str().unwrap_or("");
    let html_url = release["html_url"].as_str().unwrap_or("");

    let state = if is_draft {
        "DRAFT".yellow()
    } else if is_prerelease {
        "PRERELEASE".cyan()
    } else {
        "RELEASE".green()
    };

    println!("{}  {}", tag_name.green().bold(), title.bold());
    println!("{state}  by {author}  {published}");
    println!();
    if !body.is_empty() {
        println!("{body}");
        println!();
    }

    let assets = release["assets"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !assets.is_empty() {
        println!("{}", "Assets:".bold());
        for asset in &assets {
            let asset_name = asset["name"].as_str().unwrap_or("?");
            let size = asset["size"].as_u64().unwrap_or(0);
            let downloads = asset["download_count"].as_u64().unwrap_or(0);
            println!(
                "  {:<40} {:>10}  {}",
                asset_name.cyan(),
                format_size(size),
                format!("{downloads} downloads").dimmed()
            );
        }
        println!();
    }

    if !html_url.is_empty() {
        println!("{}", html_url.underline());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn create(
    client: &Client,
    repo: Option<String>,
    tag: &str,
    files: &[PathBuf],
    title: Option<String>,
    notes: Option<String>,
    notes_file: Option<PathBuf>,
    target: Option<String>,
    draft: bool,
    prerelease: bool,
    generate_notes: bool,
) -> Result<()> {
    client.require_token()?;
    let (owner, name) = resolve(repo)?;

    for file_path in files {
        if !file_path.is_file() {
            bail!("asset path is not a file: {}", file_path.display());
        }
    }

    let body_text = match (notes, notes_file) {
        (Some(inline), _) => inline,
        (None, Some(path)) => std::fs::read_to_string(&path)
            .with_context(|| format!("reading notes file {}", path.display()))?,
        (None, None) => String::new(),
    };

    let mut payload = serde_json::Map::new();
    payload.insert("tag_name".to_string(), json!(tag));
    payload.insert("name".to_string(), json!(title.as_deref().unwrap_or(tag)));
    if !body_text.is_empty() {
        payload.insert("body".to_string(), json!(body_text));
    }
    if let Some(target_commitish) = target {
        payload.insert("target_commitish".to_string(), json!(target_commitish));
    }
    payload.insert("draft".to_string(), json!(draft));
    payload.insert("prerelease".to_string(), json!(prerelease));
    payload.insert("generate_release_notes".to_string(), json!(generate_notes));

    let release: Value = client.post(
        &format!("/repos/{owner}/{name}/releases"),
        &Value::Object(payload),
    )?;
    let html_url = release["html_url"].as_str().unwrap_or("");
    println!("{} Created release {}", "✓".green().bold(), tag.bold());
    if !html_url.is_empty() {
        println!("{}", html_url.underline());
    }

    if !files.is_empty() {
        upload_assets_to_release(client, &owner, &name, &release, files, false)?;
    }

    Ok(())
}

fn upload(
    client: &Client,
    repo: Option<String>,
    tag: &str,
    files: &[PathBuf],
    clobber: bool,
) -> Result<()> {
    client.require_token()?;
    let (owner, name) = resolve(repo)?;
    let release = fetch_release(client, &owner, &name, Some(tag))?;
    upload_assets_to_release(client, &owner, &name, &release, files, clobber)
}

fn download(
    client: &Client,
    repo: Option<String>,
    tag: Option<String>,
    dir: Option<PathBuf>,
    pattern: Option<String>,
) -> Result<()> {
    let (owner, name) = resolve(repo)?;
    let release = fetch_release(client, &owner, &name, tag.as_deref())?;
    let assets = release["assets"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    let destination = dir.unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&destination)
        .with_context(|| format!("creating directory {}", destination.display()))?;

    let mut downloaded = 0usize;
    for asset in &assets {
        let asset_name = asset["name"].as_str().unwrap_or("");
        if asset_name.is_empty() {
            continue;
        }
        if let Some(ref glob) = pattern {
            if !wildcard_matches(glob, asset_name) {
                continue;
            }
        }
        let asset_url = asset["url"]
            .as_str()
            .context("release asset missing API url")?;
        let bytes = client.get_bytes(asset_url, "application/octet-stream")?;
        let out_path = destination.join(asset_name);
        std::fs::write(&out_path, &bytes)
            .with_context(|| format!("writing {}", out_path.display()))?;
        println!(
            "{} Downloaded {} ({})",
            "✓".green().bold(),
            out_path.display(),
            format_size(bytes.len() as u64)
        );
        downloaded += 1;
    }

    if downloaded == 0 {
        bail!("no matching release assets found");
    }
    Ok(())
}

fn delete(client: &Client, repo: Option<String>, tag: &str, cleanup_tag: bool) -> Result<()> {
    client.require_token()?;
    let (owner, name) = resolve(repo)?;
    let release = fetch_release(client, &owner, &name, Some(tag))?;
    let release_id = release["id"]
        .as_u64()
        .context("GitHub release response missing id")?;
    client.delete(&format!("/repos/{owner}/{name}/releases/{release_id}"))?;
    println!("{} Deleted release {}", "✓".green().bold(), tag.bold());

    if cleanup_tag {
        client.delete(&format!(
            "/repos/{owner}/{name}/git/refs/tags/{}",
            percent_encode_query_value(tag)
        ))?;
        println!("{} Deleted remote tag {}", "✓".green().bold(), tag.cyan());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{upload_base_url, wildcard_matches};

    #[test]
    fn upload_base_url_strips_uri_template() {
        assert_eq!(
            upload_base_url(
                "https://uploads.github.com/repos/owner/repo/releases/1/assets{?name,label}"
            ),
            "https://uploads.github.com/repos/owner/repo/releases/1/assets"
        );
        assert_eq!(
            upload_base_url("https://uploads.github.com/repos/owner/repo/releases/1/assets"),
            "https://uploads.github.com/repos/owner/repo/releases/1/assets"
        );
    }

    #[test]
    fn wildcard_matcher_handles_globs() {
        assert!(wildcard_matches("*.dmg", "app-1.0.dmg"));
        assert!(!wildcard_matches("*.dmg", "app-1.0.zip"));
        assert!(wildcard_matches("ghx-*-arm64", "ghx-macos-arm64"));
        assert!(wildcard_matches("file-?.txt", "file-1.txt"));
        assert!(!wildcard_matches("file-?.txt", "file-12.txt"));
    }
}

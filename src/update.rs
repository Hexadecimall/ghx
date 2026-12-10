use crate::api::Client;
use crate::config::Config;
use anyhow::{bail, Context, Result};
use colored::Colorize;
use serde_json::Value;
#[cfg(target_os = "macos")]
use std::io::{IsTerminal, Write};
#[cfg(not(target_os = "macos"))]
use std::io::Write;

const REPO_OWNER: &str = "Eclipser9-20";
const REPO_NAME: &str = "ghx";

/// The release asset name for the platform this binary was built for.
fn asset_name() -> Result<&'static str> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "ghx-windows-x86_64.exe",
        ("linux", "x86_64") => "ghx-linux-x86_64",
        ("macos", "aarch64") => "ghx-macos-aarch64",
        ("macos", "x86_64") => "ghx-macos-x86_64",
        (os, arch) => bail!("no release asset published for {os}/{arch}"),
    })
}

/// Channels form a stability ladder: dev (untested, can break at any
/// time) -> beta (testing phase, harder to break) -> stable (fully
/// tested, built for speed, no known instability). Rank is derived from
/// a release's own tag_name rather than tracked separately, so it works
/// the same way whether you got there via a channel name or an explicit
/// version rollback.
fn channel_rank(tag: &str) -> u8 {
    if tag == "dev" {
        0
    } else if tag.contains("-beta.") {
        1
    } else {
        2
    }
}

fn find_release(client: &Client, channel: &str) -> Result<Value> {
    match channel {
        "stable" => client.get(&format!("/repos/{REPO_OWNER}/{REPO_NAME}/releases/latest")),
        "dev" => client.get(&format!(
            "/repos/{REPO_OWNER}/{REPO_NAME}/releases/tags/dev"
        )),
        "beta" => {
            let releases: Vec<Value> =
                client.get(&format!("/repos/{REPO_OWNER}/{REPO_NAME}/releases"))?;
            releases
                .into_iter()
                .find(|r| {
                    !r["draft"].as_bool().unwrap_or(false)
                        && r["tag_name"]
                            .as_str()
                            .is_some_and(|t| t.contains("-beta."))
                })
                .context("no beta release found")
        }
        // Not a known channel name — treat it as an explicit release tag
        // to roll back (or forward) to, e.g. `ghx --update v0.3.0`.
        explicit => client
            .get(&format!(
                "/repos/{REPO_OWNER}/{REPO_NAME}/releases/tags/{explicit}"
            ))
            .or_else(|_| {
                client.get(&format!(
                    "/repos/{REPO_OWNER}/{REPO_NAME}/releases/tags/v{explicit}"
                ))
            })
            .with_context(|| format!("no release found for '{explicit}' (expected stable, beta, dev, or an exact release tag)")),
    }
}

/// Best-effort, idempotent: verifies the shared maintenance group so a
/// system-wide install remains updatable. On macOS, creating a missing group
/// requires explicit consent before the administrator permission dialog is
/// shown; that prompt can also be disabled permanently.
fn ensure_maintenance_group() {
    const GROUP_NAME: &str = "_GHXmaintenance";

    #[cfg(target_os = "macos")]
    {
        let exists = std::process::Command::new("dscacheutil")
            .args(["-q", "group", "-a", "name", GROUP_NAME])
            .output()
            .map(|output| output.status.success() && !output.stdout.is_empty())
            .unwrap_or(false);
        if exists {
            return;
        }
        let mut config = Config::load().unwrap_or_default();
        if config.skip_maintenance_group_prompt || !std::io::stdin().is_terminal() {
            return;
        }

        print!(
            "GHX's maintenance account is missing. Create it? [y]es / [n]o / [d]on't ask again: "
        );
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() {
            return;
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => {
                let script = format!(
                    "do shell script \"/usr/sbin/dseditgroup -o create {GROUP_NAME}\" with administrator privileges"
                );
                let _ = std::process::Command::new("osascript")
                    .args(["-e", &script])
                    .status();
            }
            "d" | "don't ask again" | "dont ask again" | "never" => {
                config.skip_maintenance_group_prompt = true;
                if let Err(error) = config.save() {
                    eprintln!(
                        "warning: could not save the maintenance-account preference: {error}"
                    );
                }
            }
            _ => {}
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let exists = std::process::Command::new("getent")
            .args(["group", GROUP_NAME])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !exists {
            let _ = std::process::Command::new("groupadd")
                .arg(GROUP_NAME)
                .status();
        }
    }

    #[cfg(windows)]
    {
        let exists = std::process::Command::new("net")
            .args(["localgroup", GROUP_NAME])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !exists {
            let _ = std::process::Command::new("net")
                .args(["localgroup", GROUP_NAME, "/add"])
                .status();
        }
    }
}

pub fn run(client: &Client, channel: &str, yes: bool) -> Result<()> {
    ensure_maintenance_group();
    let channel = channel.to_ascii_lowercase();
    let release = find_release(client, &channel)?;
    let tag = release["tag_name"].as_str().unwrap_or("?").to_string();
    let release_id = release["id"]
        .as_u64()
        .context("release has no numeric id")?;

    let installed = Config::load().unwrap_or_default();
    if installed.installed_tag.as_deref() == Some(tag.as_str())
        && installed.installed_release_id == Some(release_id)
    {
        println!("Already up to date ({tag}).");
        return Ok(());
    }

    // Note (in yellow) when pulling from an unstable channel. `--yes` silences it.
    if !yes {
        match channel_rank(&tag) {
            0 => eprintln!(
                "{}",
                "You are updating to a dev release which is unstable and may change.".yellow()
            ),
            1 => eprintln!(
                "{}",
                "You are updating to a beta release which is still being tested.".yellow()
            ),
            _ => {}
        }
    }

    let asset_name = asset_name()?;
    let assets = release["assets"].as_array().cloned().unwrap_or_default();
    let asset = assets
        .iter()
        .find(|a| a["name"].as_str() == Some(asset_name))
        .with_context(|| format!("release {tag} has no asset named {asset_name}"))?;

    let download_url = asset["url"]
        .as_str()
        .context("release asset has no API url")?;

    println!("Downloading {tag} ({asset_name})...");
    let bytes = client.get_bytes(download_url, "application/octet-stream")?;

    let current_exe = std::env::current_exe().context("locating the running executable")?;
    let dir = current_exe
        .parent()
        .context("executable has no parent directory")?;
    let staged = dir.join(format!(
        "{}.new",
        current_exe.file_name().unwrap().to_string_lossy()
    ));
    let backup = dir.join(format!(
        "{}.old",
        current_exe.file_name().unwrap().to_string_lossy()
    ));

    {
        let mut f = std::fs::File::create(&staged).context("writing downloaded binary")?;
        f.write_all(&bytes)?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    }

    // Replace in place: rename the running binary aside (allowed even while
    // it's executing), then move the new one into its place. Login state lives
    // outside the installation and is deliberately left untouched.

    let _ = std::fs::remove_file(&backup);
    std::fs::rename(&current_exe, &backup).context("moving the current binary aside")?;
    std::fs::rename(&staged, &current_exe).context("installing the new binary")?;
    let _ = std::fs::remove_file(&backup);

    if let Err(e) = Config::set_installed_release(&tag, release_id) {
        eprintln!("warning: could not record the installed version: {e}");
    }

    println!("Updated to {tag}. The new version will be used next time you run ghx.");
    Ok(())
}

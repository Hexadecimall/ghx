use crate::api::Client;
use crate::config::{AuthCredential, Config};
use anyhow::{bail, Context, Result};
use colored::Colorize;
use serde::Deserialize;
use serde_json::Value;
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

#[derive(clap::Subcommand)]
pub enum AuthCommand {
    /// Log in to GitHub
    Login {
        /// Read a personal access token from stdin instead of the device flow
        #[arg(long)]
        with_token: bool,
    },
    /// Show the currently authenticated user
    Status,
    /// Log out and forget the stored token
    Logout,
    /// Print the resolved auth token (for scripting — piping into other tools' Authorization headers, etc.)
    Token,
    /// Configure git to use ghx as its credential helper for GitHub HTTPS remotes
    SetupGit,
    /// Git credential helper protocol endpoint (invoked by git)
    #[command(hide = true)]
    GitCredential {
        operation: String,
    },
}

pub fn run(cmd: AuthCommand) -> Result<()> {
    match cmd {
        AuthCommand::Login { with_token } => {
            if with_token {
                login_with_token()
            } else {
                login_device_flow()
            }
        }
        AuthCommand::Status => status(),
        AuthCommand::Logout => logout(),
        AuthCommand::Token => token(),
        AuthCommand::SetupGit => setup_git(),
        AuthCommand::GitCredential { operation } => git_credential(&operation),
    }
}

fn setup_git() -> Result<()> {
    let executable = std::env::current_exe()
        .ok()
        .and_then(|path| path.to_str().map(str::to_string))
        .unwrap_or_else(|| "ghx".to_string())
        .replace('\\', "/");
    let escaped = if executable.contains(' ') {
        format!("\"{executable}\"")
    } else {
        executable
    };
    let helper = format!("!{escaped} auth git-credential");
    let config_path = crate::git::global_git_config_path()?;
    let mut config = git2::Config::open(&config_path)
        .with_context(|| format!("opening global git config {}", config_path.display()))?;
    for host in ["https://github.com", "https://gist.github.com"] {
        let key = format!("credential.{host}.helper");
        config
            .set_str(&key, &helper)
            .with_context(|| format!("setting {key}"))?;
    }
    println!(
        "{} Configured git credential helper in {}",
        "✓".green().bold(),
        config_path.display()
    );
    Ok(())
}

fn git_credential(operation: &str) -> Result<()> {
    if operation != "get" {
        return Ok(());
    }
    let mut protocol = String::new();
    let mut host = String::new();
    let stdin = io::stdin();
    for line in stdin.lines() {
        let line = match line {
            Ok(text) => text,
            Err(_) => break,
        };
        if line.is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once('=') {
            match key {
                "protocol" => protocol = value.to_string(),
                "host" => host = value.to_string(),
                _ => {}
            }
        }
    }
    let host_lower = host.to_lowercase();
    if protocol != "https" || (host_lower != "github.com" && host_lower != "gist.github.com") {
        return Ok(());
    }
    if let Ok(Some(resolved)) = Config::resolve_token() {
        println!("protocol=https");
        println!("host={host_lower}");
        println!("username=x-access-token");
        println!("password={resolved}");
    }
    Ok(())
}

fn token() -> Result<()> {
    let t = Config::resolve_token()?.context("not authenticated — run `ghx auth login` first")?;
    println!("{t}");
    Ok(())
}

fn login_with_token() -> Result<()> {
    // A token in the environment is taken as given, so this works with no
    // terminal: a script can log in, and ghx itself uses it to hand the saved
    // login to a newly installed binary after an update.
    if let Ok(token) = std::env::var("GHX_TOKEN") {
        let token = token.trim().to_string();
        if !token.is_empty() {
            return save_and_verify(AuthCredential::personal_access_token(token));
        }
    }
    eprint!("Paste your GitHub personal access token: ");
    io::stderr().flush().ok();
    let mut token = String::new();
    io::stdin()
        .read_line(&mut token)
        .context("reading token from stdin")?;
    let token = token.trim().to_string();
    if token.is_empty() {
        bail!("no token provided");
    }
    save_and_verify(AuthCredential::personal_access_token(token))
}

#[derive(Deserialize)]
struct DeviceCodeResp {
    device_code: String,
    user_code: String,
    verification_uri: String,
    interval: u64,
    #[allow(dead_code)]
    expires_in: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TokenPollResp {
    Ok {
        access_token: String,
        refresh_token: Option<String>,
        expires_in: Option<u64>,
        refresh_token_expires_in: Option<u64>,
    },
    Pending {
        error: String,
    },
}

/// ghx's own GitHub OAuth App client id, used for the device-flow login so
/// `ghx auth login` works out of the box with no setup. Device-flow client
/// ids are not secrets — they identify the app, not a user or credential —
/// so shipping this baked into the binary is the standard approach (the
/// same one `gh`, the official GitHub CLI, uses). `GHX_CLIENT_ID` still
/// overrides it for anyone who wants to authorize under their own app
/// instead (e.g. a fork, or an org that wants its own audit trail).
///
const DEFAULT_CLIENT_ID: &str = "Ov23liR3in1b9Tvpbw7U";

fn copy_device_code(code: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut child = Command::new("pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .context("starting pbcopy")?;

    #[cfg(target_os = "windows")]
    let mut child = Command::new("cmd")
        .args(["/C", "clip"])
        .stdin(Stdio::piped())
        .spawn()
        .context("starting clip")?;

    #[cfg(all(unix, not(target_os = "macos")))]
    let mut child = [
        ("wl-copy", Vec::<&str>::new()),
        ("xclip", vec!["-selection", "clipboard"]),
        ("xsel", vec!["--clipboard", "--input"]),
    ]
    .into_iter()
    .find_map(|(program, arguments)| {
        Command::new(program)
            .args(arguments)
            .stdin(Stdio::piped())
            .spawn()
            .ok()
    })
    .context("no supported clipboard command found")?;

    child
        .stdin
        .take()
        .context("clipboard command has no standard input")?
        .write_all(code.as_bytes())?;
    let status = child.wait().context("waiting for clipboard command")?;
    if !status.success() {
        bail!("clipboard command exited with {status}");
    }
    Ok(())
}

fn login_device_flow() -> Result<()> {
    let client_id = std::env::var("GHX_CLIENT_ID").unwrap_or_else(|_| DEFAULT_CLIENT_ID.to_string());

    let http = reqwest::blocking::Client::builder()
        .user_agent(concat!("ghx/", env!("CARGO_PKG_VERSION")))
        .build()?;

    let device: DeviceCodeResp = http
        .post("https://github.com/login/device/code")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", client_id.as_str()),
            // `workflow` is needed to push `.github/workflows/*` files.
            ("scope", "repo read:org workflow offline_access"),
        ])
        .send()
        .context("requesting device code")?
        .json()
        .context("parsing device code response")?;

    match copy_device_code(&device.user_code) {
        Ok(()) => println!(
            "One-time code copied to the clipboard: {}",
            device.user_code.bold().green()
        ),
        Err(error) => {
            eprintln!("warning: could not copy the one-time code: {error:#}");
            println!("Copy this one-time code: {}", device.user_code.bold().green());
        }
    }
    println!("Then visit: {}", device.verification_uri.underline());
    let _ = open::that(&device.verification_uri);

    loop {
        thread::sleep(Duration::from_secs(device.interval));

        let resp: Value = http
            .post("https://github.com/login/oauth/access_token")
            .header("Accept", "application/json")
            .form(&[
                ("client_id", client_id.as_str()),
                ("device_code", device.device_code.as_str()),
                (
                    "grant_type",
                    "urn:ietf:params:oauth:grant-type:device_code",
                ),
            ])
            .send()
            .context("polling for access token")?
            .json()
            .context("parsing token poll response")?;

        let parsed: TokenPollResp =
            serde_json::from_value(resp.clone()).context("unexpected token response shape")?;

        match parsed {
            TokenPollResp::Ok {
                access_token,
                refresh_token,
                expires_in,
                refresh_token_expires_in,
            } => {
                if expires_in.is_some() && refresh_token.is_none() {
                    bail!("GitHub returned an expiring access token without a refresh token");
                }
                let credential = AuthCredential::oauth(
                    access_token,
                    refresh_token,
                    expires_in,
                    refresh_token_expires_in,
                    client_id.clone(),
                );
                return save_and_verify(credential);
            }
            TokenPollResp::Pending { error } => match error.as_str() {
                "authorization_pending" => continue,
                "slow_down" => {
                    thread::sleep(Duration::from_secs(5));
                    continue;
                }
                "expired_token" => bail!("device code expired — run `ghx auth login` again"),
                "access_denied" => bail!("authorization was denied"),
                other => bail!("device flow error: {other}"),
            },
        }
    }
}

fn save_and_verify(credential: AuthCredential) -> Result<()> {
    let client = Client::new(Some(credential.access_token().to_string()))?;
    let user: Value = client
        .get("/user")
        .context("token did not work — verify it's valid and has the required scopes")?;
    let login = user
        .get("login")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    Config::store_login(&login, &credential)?;

    println!("{} Logged in as {}", "✓".green().bold(), login.bold());
    Ok(())
}

fn status() -> Result<()> {
    let token = Config::resolve_token()?;
    let Some(token) = token else {
        println!("{} Not logged in. Run `ghx auth login`.", "✗".red().bold());
        return Ok(());
    };

    let client = Client::new(Some(token))?;
    match client.get::<Value>("/user") {
        Ok(user) => {
            let login = user.get("login").and_then(|v| v.as_str()).unwrap_or("?");
            println!("{} Logged in as {}", "✓".green().bold(), login.bold());
        }
        Err(error) => {
            let detail = format!("{error:#}");
            let normalized = detail.to_ascii_lowercase();
            if normalized.contains("401")
                || normalized.contains("bad credentials")
                || normalized.contains("unauthorized")
            {
                println!("{} Stored token is invalid: {detail}", "✗".red().bold());
            } else {
                println!("{} Could not verify login: {detail}", "!".yellow().bold());
            }
        }
    }
    Ok(())
}

fn logout() -> Result<()> {
    Config::clear_login()?;
    println!("{} Logged out", "✓".green().bold());
    Ok(())
}

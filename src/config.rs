use anyhow::{Context, Result};
use keyring::Entry;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

/// Non-secret settings. New versions keep the auth token out of this file;
/// `token_fallback` remains only to read configurations written by older
/// versions.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_fallback: Option<String>,
    /// When true, commits/tags use the authenticated user's GitHub no-reply
    /// address instead of the git-config email, so a real email is never
    /// written into history. Also enabled by the `GHX_PRIVATE_EMAIL` env var.
    #[serde(default)]
    pub private_email: bool,
    /// The tag_name of the release `--update` last installed (e.g. "dev",
    /// "v0.3.1-beta.2", "v0.3.1") — tracked so re-running `--update` on an
    /// unchanged channel is a no-op, and so switching to a less-tested
    /// channel than what's currently installed can be flagged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_tag: Option<String>,
    /// Suppresses the optional maintenance-account setup prompt after the
    /// user explicitly chooses "don't ask again".
    #[serde(default)]
    pub skip_maintenance_group_prompt: bool,
}

const KEYRING_SERVICE: &str = "ghx";

fn state_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    let dir = dirs::config_dir()
        .context("could not determine config directory")?
        .join("ghx");
    #[cfg(not(windows))]
    let dir = dirs::home_dir()
        .context("could not determine home directory")?
        .join(".ghx");

    Ok(dir)
}

fn config_path() -> Result<PathBuf> {
    Ok(state_dir()?.join("config.json"))
}

fn credential_path() -> Result<PathBuf> {
    Ok(state_dir()?.join("credentials"))
}

fn keyring_entry(username: &str) -> Result<Entry> {
    Entry::new(KEYRING_SERVICE, username).context("opening OS credential store")
}

fn write_private_credential(path: &std::path::Path, token: &str) -> Result<()> {
    let parent = path.parent().context("credential path has no parent")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("creating config dir {}", parent.display()))?;
    let temporary = parent.join(format!(".credentials.{}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&temporary)
        .with_context(|| format!("creating credential file {}", temporary.display()))?;
    #[cfg(unix)]
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    drop(file);
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(&temporary, path)
        .with_context(|| format!("installing credential file {}", path.display()))?;
    Ok(())
}

fn read_private_credential(path: &std::path::Path) -> Result<Option<String>> {
    let token = match fs::read_to_string(path) {
        Ok(token) => token.trim().to_string(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading credential file {}", path.display()))
        }
    };
    Ok((!token.is_empty()).then_some(token))
}

fn remove_private_credential(path: &std::path::Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("removing credential file {}", path.display()))
        }
    }
}

fn environment_token() -> Option<String> {
    ["GHX_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"]
        .into_iter()
        .find_map(|variable| {
            std::env::var(variable)
                .ok()
                .filter(|token| !token.is_empty())
        })
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let data = fs::read_to_string(&path)
            .with_context(|| format!("reading config at {}", path.display()))?;
        let cfg: Config = serde_json::from_str(&data).context("parsing config")?;
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating config dir {}", parent.display()))?;
        }
        let data = serde_json::to_string_pretty(self)?;
        fs::write(&path, data).with_context(|| format!("writing config at {}", path.display()))?;
        Ok(())
    }

    /// Save a successful login in a private owner-only file, then mirror it to
    /// the OS credential store when available. Reads use the file first so an
    /// inaccessible keychain cannot interrupt normal commands.
    ///
    /// Set `GHX_NO_KEYCHAIN` to skip the OS credential store entirely. The
    /// token still goes only into the private credential file.
    pub fn store_login(username: &str, token: &str) -> Result<()> {
        let base = Config::load().unwrap_or_default();
        write_private_credential(&credential_path()?, token)?;
        Config {
            username: Some(username.to_string()),
            token_fallback: None,
            ..base
        }
        .save()?;
        if std::env::var_os("GHX_NO_KEYCHAIN").is_none() {
            if let Err(error) = keyring_entry(username)?.set_password(token) {
                eprintln!(
                    "warning: could not use the OS credential store ({error}); \
                     login remains saved in the private ghx credential file"
                );
            }
        }
        Ok(())
    }

    /// Records which release `--update` just installed, so the next run
    /// can tell whether it's already current and whether a channel switch
    /// would be a downgrade in stability.
    pub fn set_installed_tag(tag: &str) -> Result<()> {
        let base = Config::load().unwrap_or_default();
        Config {
            installed_tag: Some(tag.to_string()),
            ..base
        }
        .save()
    }

    /// Forget the current login: removes the cached credential and clears
    /// the stored username.
    pub fn clear_login() -> Result<()> {
        let mut config = Self::load()?;
        if std::env::var_os("GHX_NO_KEYCHAIN").is_none() {
            if let Some(username) = config.username.as_deref() {
                match keyring_entry(username) {
                    Ok(entry) => match entry.delete_credential() {
                        Ok(()) | Err(keyring::Error::NoEntry) => {}
                        Err(error) => eprintln!(
                            "warning: could not remove the OS credential store entry: {error}"
                        ),
                    },
                    Err(error) => {
                        eprintln!("warning: could not open the OS credential store: {error}")
                    }
                }
            }
        }
        remove_private_credential(&credential_path()?)?;
        config.username = None;
        config.token_fallback = None;
        config.save()
    }

    /// Env vars and the private credential file only — no OS credential store
    /// access. Confirmed via GHX_UPDATE_TRACE that the Keychain
    /// lookup inside `resolve_token` is what prints a native "Username
    /// and password must be provided" diagnostic straight to stderr on
    /// macOS, independent of the Result it returns — so callers that can
    /// do without a cached login (a token here is a nice-to-have for a
    /// higher API rate limit, not a requirement) should use this instead.
    pub fn resolve_token_no_keychain() -> Result<Option<String>> {
        if let Some(token) = environment_token() {
            return Ok(Some(token));
        }
        if let Some(token) = read_private_credential(&credential_path()?)? {
            return Ok(Some(token));
        }
        Ok(Self::load()?.token_fallback)
    }

    /// Resolve the token to use without opening the OS credential store during
    /// ordinary command startup. Login mirrors the token there, but automatic
    /// reads use the stable owner-only credential file so a stale Keychain ACL
    /// cannot prompt, hang, or make local commands appear logged out.
    pub fn resolve_token() -> Result<Option<String>> {
        Self::resolve_token_no_keychain()
    }
}

#[cfg(test)]
mod tests {
    use super::{read_private_credential, write_private_credential};

    #[test]
    fn private_credential_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("credentials");
        write_private_credential(&path, "first-token").unwrap();
        assert_eq!(
            read_private_credential(&path).unwrap().as_deref(),
            Some("first-token")
        );
        write_private_credential(&path, "replacement-token").unwrap();
        assert_eq!(
            read_private_credential(&path).unwrap().as_deref(),
            Some("replacement-token")
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_credential_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("credentials");
        write_private_credential(&path, "token").unwrap();
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

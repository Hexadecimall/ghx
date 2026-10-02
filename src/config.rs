use anyhow::{Context, Result};
use keyring::Entry;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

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
    /// GitHub's immutable release id. Moving channels such as `dev` reuse a
    /// tag, but deleting and recreating the release gives the new build a new
    /// id, so the updater can distinguish it from the installed artifact.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_release_id: Option<u64>,
    /// Suppresses the optional maintenance-account setup prompt after the
    /// user explicitly chooses "don't ask again".
    #[serde(default)]
    pub skip_maintenance_group_prompt: bool,
}

const KEYRING_SERVICE: &str = "ghx";
const DEFAULT_CLIENT_ID: &str = "Ov23liR3in1b9Tvpbw7U";
const REFRESH_EARLY_SECONDS: u64 = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthCredential {
    access_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token_expires_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
}

#[derive(Deserialize)]
struct RefreshResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    refresh_token_expires_in: Option<u64>,
    error: Option<String>,
    error_description: Option<String>,
}

impl AuthCredential {
    pub fn personal_access_token(access_token: String) -> Self {
        Self {
            access_token,
            refresh_token: None,
            expires_at: None,
            refresh_token_expires_at: None,
            client_id: None,
        }
    }

    pub fn oauth(
        access_token: String,
        refresh_token: Option<String>,
        expires_in: Option<u64>,
        refresh_token_expires_in: Option<u64>,
        client_id: String,
    ) -> Self {
        let now = unix_time();
        Self {
            access_token,
            refresh_token,
            expires_at: expires_in.map(|seconds| now.saturating_add(seconds)),
            refresh_token_expires_at: refresh_token_expires_in
                .map(|seconds| now.saturating_add(seconds)),
            client_id: Some(client_id),
        }
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    fn should_refresh(&self) -> bool {
        self.refresh_token.is_some()
            && self.expires_at.is_some_and(|expires_at| {
                expires_at <= unix_time().saturating_add(REFRESH_EARLY_SECONDS)
            })
    }
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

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

fn write_private_credential(path: &std::path::Path, credential: &AuthCredential) -> Result<()> {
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
    file.write_all(serde_json::to_string(credential)?.as_bytes())?;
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

fn read_private_credential(path: &std::path::Path) -> Result<Option<AuthCredential>> {
    let stored = match fs::read_to_string(path) {
        Ok(stored) => stored.trim().to_string(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading credential file {}", path.display()))
        }
    };
    if stored.is_empty() {
        return Ok(None);
    }
    if stored.starts_with('{') {
        return serde_json::from_str(&stored)
            .context("parsing private credential")
            .map(Some);
    }
    Ok(Some(AuthCredential::personal_access_token(stored)))
}

fn refresh_credential(credential: &AuthCredential) -> Result<AuthCredential> {
    let refresh_token = credential
        .refresh_token
        .as_deref()
        .context("stored OAuth credential has no refresh token")?;
    if credential
        .refresh_token_expires_at
        .is_some_and(|expires_at| expires_at <= unix_time())
    {
        anyhow::bail!("GitHub refresh token expired — run `ghx auth login` again");
    }
    let client_id = credential.client_id.as_deref().unwrap_or(DEFAULT_CLIENT_ID);
    let http = reqwest::blocking::Client::builder()
        .user_agent(concat!("ghx/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let response: RefreshResponse = http
        .post("https://github.com/login/oauth/access_token")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", client_id),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
        .send()
        .context("refreshing GitHub access token")?
        .json()
        .context("parsing GitHub refresh response")?;
    if let Some(error) = response.error {
        let detail = response.error_description.unwrap_or_default();
        anyhow::bail!("GitHub token refresh failed: {error} {detail}");
    }
    let access_token = response
        .access_token
        .context("GitHub refresh response had no access token")?;
    let refresh_token = response
        .refresh_token
        .context("GitHub refresh response had no replacement refresh token")?;
    Ok(AuthCredential::oauth(
        access_token,
        Some(refresh_token),
        response.expires_in,
        response.refresh_token_expires_in,
        client_id.to_string(),
    ))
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
    pub fn store_login(username: &str, credential: &AuthCredential) -> Result<()> {
        let base = Config::load().unwrap_or_default();
        write_private_credential(&credential_path()?, credential)?;
        Config {
            username: Some(username.to_string()),
            token_fallback: None,
            ..base
        }
        .save()?;
        if std::env::var_os("GHX_NO_KEYCHAIN").is_none() {
            if let Err(error) = keyring_entry(username)?.set_password(credential.access_token()) {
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
    pub fn set_installed_release(tag: &str, release_id: u64) -> Result<()> {
        let base = Config::load().unwrap_or_default();
        Config {
            installed_tag: Some(tag.to_string()),
            installed_release_id: Some(release_id),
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
        if let Some(credential) = read_private_credential(&credential_path()?)? {
            return Ok(Some(credential.access_token));
        }
        Ok(Self::load()?.token_fallback)
    }

    /// Resolve the token to use without opening the OS credential store during
    /// ordinary command startup. Login mirrors the token there, but automatic
    /// reads use the stable owner-only credential file so a stale Keychain ACL
    /// cannot prompt, hang, or make local commands appear logged out.
    pub fn resolve_token() -> Result<Option<String>> {
        if let Some(token) = environment_token() {
            return Ok(Some(token));
        }
        let path = credential_path()?;
        if let Some(mut credential) = read_private_credential(&path)? {
            if credential.should_refresh() {
                let previous_access_token = credential.access_token.clone();
                match refresh_credential(&credential) {
                    Ok(refreshed) => {
                        credential = refreshed;
                        write_private_credential(&path, &credential)?;
                    }
                    Err(refresh_error) => {
                        if let Some(latest) = read_private_credential(&path)? {
                            if latest.access_token != previous_access_token {
                                return Ok(Some(latest.access_token));
                            }
                        }
                        return Err(refresh_error);
                    }
                }
            }
            return Ok(Some(credential.access_token));
        }
        Ok(Self::load()?.token_fallback)
    }
}

#[cfg(test)]
mod tests {
    use super::{read_private_credential, write_private_credential, AuthCredential};

    #[test]
    fn private_credential_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("credentials");
        let first = AuthCredential::personal_access_token("first-token".to_string());
        write_private_credential(&path, &first).unwrap();
        assert_eq!(
            read_private_credential(&path)
                .unwrap()
                .as_ref()
                .map(AuthCredential::access_token),
            Some("first-token")
        );
        let replacement = AuthCredential::personal_access_token("replacement-token".to_string());
        write_private_credential(&path, &replacement).unwrap();
        assert_eq!(
            read_private_credential(&path)
                .unwrap()
                .as_ref()
                .map(AuthCredential::access_token),
            Some("replacement-token")
        );
    }

    #[test]
    fn legacy_raw_token_is_still_readable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("credentials");
        std::fs::write(&path, "legacy-token\n").unwrap();
        assert_eq!(
            read_private_credential(&path)
                .unwrap()
                .as_ref()
                .map(AuthCredential::access_token),
            Some("legacy-token")
        );
    }

    #[test]
    fn oauth_token_pair_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("credentials");
        let credential = AuthCredential::oauth(
            "access-token".to_string(),
            Some("refresh-token".to_string()),
            Some(28_800),
            Some(15_897_600),
            "client-id".to_string(),
        );
        write_private_credential(&path, &credential).unwrap();
        let stored = read_private_credential(&path).unwrap().unwrap();
        assert_eq!(stored.access_token(), "access-token");
        assert_eq!(stored.refresh_token.as_deref(), Some("refresh-token"));
        assert_eq!(stored.client_id.as_deref(), Some("client-id"));
        assert!(stored.expires_at.is_some());
        assert!(stored.refresh_token_expires_at.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn private_credential_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("credentials");
        let credential = AuthCredential::personal_access_token("token".to_string());
        write_private_credential(&path, &credential).unwrap();
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

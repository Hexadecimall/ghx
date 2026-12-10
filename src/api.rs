use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;

const API_BASE: &str = "https://api.github.com";
const USER_AGENT: &str = concat!("ghx/", env!("CARGO_PKG_VERSION"));

/// The address a path names.
///
/// Joined rather than concatenated. Every call inside ghx writes the leading
/// slash, so gluing the two together worked and went unnoticed; `ghx api`
/// hands on whatever was typed, and `repos/owner/name` became
/// `api.github.comrepos/owner/name` - a hostname that does not resolve, which
/// is reported as a DNS failure rather than as a bad path, and reads like the
/// network is down.
///
/// A full URL is passed through, since a paginated response says where the
/// next page is in full.
fn url_for(path: &str) -> String {
    if path.starts_with("http") {
        return path.to_string();
    }
    format!("{API_BASE}/{}", path.trim_start_matches('/'))
}

fn github_error_message(text: &str) -> String {
    let Ok(body) = serde_json::from_str::<Value>(text) else {
        return text.to_string();
    };
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(text);
    let details = body
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|detail| {
            if let Some(detail) = detail.as_str() {
                return Some(detail.to_string());
            }
            let field = detail.get("field").and_then(Value::as_str);
            let explanation = detail
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| detail.get("code").and_then(Value::as_str));
            match (field, explanation) {
                (Some(field), Some(explanation)) => Some(format!("{field}: {explanation}")),
                (None, Some(explanation)) => Some(explanation.to_string()),
                _ => None,
            }
        })
        .collect::<Vec<_>>();
    if details.is_empty() {
        message.to_string()
    } else {
        format!("{message} ({})", details.join("; "))
    }
}

pub fn percent_encode_query_value(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn next_link(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let link_header = headers.get("link")?.to_str().ok()?;
    for entry in link_header.split(',') {
        let mut parts = entry.split(';');
        let raw_url = parts.next()?.trim();
        let is_next = parts.any(|param| param.trim() == "rel=\"next\"");
        if is_next {
            let trimmed = raw_url.strip_prefix('<')?.strip_suffix('>')?;
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::blocking::Client,
    token: Option<String>,
}

impl Client {
    pub fn new(token: Option<String>) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .user_agent(USER_AGENT)
            .build()
            .context("building HTTP client")?;
        Ok(Self { http, token })
    }

    pub fn require_token(&self) -> Result<&str> {
        self.token
            .as_deref()
            .context("not authenticated — run `ghx auth login` first")
    }

    fn request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> reqwest::blocking::RequestBuilder {
        self.request_accept(method, path, "application/vnd.github+json")
    }

    /// Like `request`, but with a caller-chosen Accept header instead of
    /// the default `application/vnd.github+json` (reqwest's `.header()`
    /// appends rather than replaces, so setting Accept twice would send
    /// two values — this builds it fresh instead).
    fn request_accept(
        &self,
        method: reqwest::Method,
        path: &str,
        accept: &str,
    ) -> reqwest::blocking::RequestBuilder {
        let url = url_for(path);
        let mut req = self
            .http
            .request(method, url)
            .header("Accept", accept)
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        req
    }

    /// GET with a custom Accept header, returning the raw response body as
    /// bytes. Used for binary downloads (release assets).
    pub fn get_bytes(&self, path: &str, accept: &str) -> Result<Vec<u8>> {
        let resp = self
            .request_accept(reqwest::Method::GET, path, accept)
            .send()
            .with_context(|| format!("GET {path}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("GitHub API error ({status}) fetching {path}");
        }
        Ok(resp.bytes().context("reading response body")?.to_vec())
    }

    /// GET with a custom Accept header, returning the raw response body as
    /// text. Used for endpoints that don't return JSON (diffs, Action
    /// job logs).
    pub fn get_raw(&self, path: &str, accept: &str) -> Result<String> {
        let resp = self
            .request_accept(reqwest::Method::GET, path, accept)
            .send()
            .with_context(|| format!("GET {path}"))?;
        let status = resp.status();
        let text = resp.text().context("reading response body")?;
        if !status.is_success() {
            bail!("GitHub API error ({status}): {text}");
        }
        Ok(text)
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let resp = self
            .request(reqwest::Method::GET, path)
            .send()
            .with_context(|| format!("GET {path}"))?;
        Self::handle(resp)
    }

    /// GET returning the raw status code alongside the parsed JSON body (or
    /// `Value::Null` when the body is empty). Used where a non-2xx status
    /// (e.g. 404) is a meaningful result rather than an error, such as
    /// checking branch protection on an unprotected branch.
    pub fn get_status(&self, path: &str) -> Result<(u16, Value)> {
        let resp = self
            .request(reqwest::Method::GET, path)
            .send()
            .with_context(|| format!("GET {path}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().context("reading response body")?;
        let value = if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text)
                .with_context(|| format!("parsing GitHub API response: {text}"))?
        };
        Ok((status, value))
    }

    /// GET returning the parsed JSON body along with response headers, so
    /// callers can inspect things like `X-Poll-Interval`.
    pub fn get_with_headers<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<(T, reqwest::header::HeaderMap)> {
        let resp = self
            .request(reqwest::Method::GET, path)
            .send()
            .with_context(|| format!("GET {path}"))?;
        let headers = resp.headers().clone();
        let value = Self::handle(resp)?;
        Ok((value, headers))
    }

    /// Follow GitHub `Link: <...>; rel="next"` pagination headers until every
    /// page of a JSON array endpoint has been fetched.
    pub fn get_all_pages<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>> {
        let mut collected = Vec::new();
        let mut current = path.to_string();
        loop {
            let (mut page, headers): (Vec<T>, _) = self.get_with_headers(&current)?;
            collected.append(&mut page);
            match next_link(&headers) {
                Some(next_url) => current = next_url,
                None => break,
            }
        }
        Ok(collected)
    }

    /// Stream a local file as a binary POST body (for uploads.github.com
    /// release assets).
    pub fn post_file<T: DeserializeOwned>(
        &self,
        url: &str,
        content_type: &str,
        file_path: &std::path::Path,
    ) -> Result<T> {
        let file = std::fs::File::open(file_path)
            .with_context(|| format!("opening {}", file_path.display()))?;
        let length = file
            .metadata()
            .with_context(|| format!("reading metadata for {}", file_path.display()))?
            .len();
        let resp = self
            .request(reqwest::Method::POST, url)
            .header("Content-Type", content_type)
            .header("Content-Length", length)
            .body(file)
            .send()
            .with_context(|| format!("uploading {} to {url}", file_path.display()))?;
        Self::handle(resp)
    }

    pub fn post<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T> {
        let resp = self
            .request(reqwest::Method::POST, path)
            .json(body)
            .send()
            .with_context(|| format!("POST {path}"))?;
        Self::handle(resp)
    }

    pub fn patch<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T> {
        let resp = self
            .request(reqwest::Method::PATCH, path)
            .json(body)
            .send()
            .with_context(|| format!("PATCH {path}"))?;
        Self::handle(resp)
    }

    /// POST with no request body, discarding the response body — for
    /// action-trigger endpoints (rerun, cancel, etc.) that return 201/204.
    pub fn post_empty(&self, path: &str) -> Result<()> {
        let resp = self
            .request(reqwest::Method::POST, path)
            .send()
            .with_context(|| format!("POST {path}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            bail!("POST {path} failed: {status}: {text}");
        }
        Ok(())
    }

    /// POST with a JSON request body, discarding the response body — for
    /// trigger endpoints (workflow dispatch, etc.) that return 204.
    pub fn post_json_empty(&self, path: &str, body: &Value) -> Result<()> {
        let resp = self
            .request(reqwest::Method::POST, path)
            .json(body)
            .send()
            .with_context(|| format!("POST {path}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            bail!("POST {path} failed: {status}: {text}");
        }
        Ok(())
    }

    pub fn put_json<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T> {
        let resp = self
            .request(reqwest::Method::PUT, path)
            .json(body)
            .send()
            .with_context(|| format!("PUT {path}"))?;
        Self::handle(resp)
    }

    pub fn put(&self, path: &str, body: &Value) -> Result<()> {
        let resp = self
            .request(reqwest::Method::PUT, path)
            .json(body)
            .send()
            .with_context(|| format!("PUT {path}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            bail!("PUT {path} failed: {status}: {text}");
        }
        Ok(())
    }

    /// DELETE with a JSON request body, returning the parsed response body.
    /// Used by the Contents API's file-delete endpoint, which requires the
    /// blob sha and commit message in the request body.
    pub fn delete_json<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T> {
        let resp = self
            .request(reqwest::Method::DELETE, path)
            .json(body)
            .send()
            .with_context(|| format!("DELETE {path}"))?;
        Self::handle(resp)
    }

    pub fn delete(&self, path: &str) -> Result<()> {
        let resp = self
            .request(reqwest::Method::DELETE, path)
            .send()
            .with_context(|| format!("DELETE {path}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            bail!("DELETE {path} failed: {status}: {text}");
        }
        Ok(())
    }

    /// Arbitrary request against the API, for `ghx api`. Returns the
    /// status code and raw response body regardless of success/failure —
    /// callers decide what to do with an error status themselves.
    pub fn raw_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, String)> {
        let mut req = self.request(method.clone(), path);
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().with_context(|| format!("{method} {path}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().context("reading response body")?;
        Ok((status, text))
    }

    fn handle<T: DeserializeOwned>(resp: reqwest::blocking::Response) -> Result<T> {
        let status = resp.status();
        let text = resp.text().context("reading response body")?;
        if !status.is_success() {
            let message = github_error_message(&text);
            bail!("GitHub API error ({status}): {message}");
        }
        serde_json::from_str(&text)
            .with_context(|| format!("parsing GitHub API response: {text}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{github_error_message, next_link, percent_encode_query_value, url_for};
    use reqwest::header::{HeaderMap, HeaderValue};

    #[test]
    fn a_path_reaches_the_api_with_or_without_its_slash() {
        // What every call inside ghx writes.
        assert_eq!(
            url_for("/repos/owner/name"),
            "https://api.github.com/repos/owner/name"
        );
        // What a person types after `ghx api`, which used to make a hostname.
        assert_eq!(
            url_for("repos/owner/name"),
            "https://api.github.com/repos/owner/name"
        );
        // A query is part of the path and is left alone.
        assert_eq!(
            url_for("repos/owner/name/commits?per_page=5"),
            "https://api.github.com/repos/owner/name/commits?per_page=5"
        );
        // More than one slash is still one path.
        assert_eq!(url_for("//repos/owner"), "https://api.github.com/repos/owner");
    }

    #[test]
    fn a_full_address_is_passed_through() {
        // Pagination answers with the next page in full, and that must not be
        // hung off the API root a second time.
        for full in [
            "https://api.github.com/repositories/1/issues?page=2",
            "https://uploads.github.com/repos/owner/name/releases/1/assets",
            "http://localhost:8080/repos/owner/name",
        ] {
            assert_eq!(url_for(full), full);
        }
    }

    #[test]
    fn api_errors_include_field_details() {
        let response = r#"{"message":"Repository creation failed.","errors":[{"resource":"Repository","field":"name","code":"custom","message":"name already exists on this account"}]}"#;
        assert_eq!(
            github_error_message(response),
            "Repository creation failed. (name: name already exists on this account)"
        );
    }

    #[test]
    fn next_link_extracts_rel_next_url() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "link",
            HeaderValue::from_static(
                r#"<https://api.github.com/repos/a/b/issues/1/comments?per_page=100&page=2>; rel="next", <https://api.github.com/repos/a/b/issues/1/comments?per_page=100&page=4>; rel="last""#,
            ),
        );
        assert_eq!(
            next_link(&headers).as_deref(),
            Some("https://api.github.com/repos/a/b/issues/1/comments?per_page=100&page=2")
        );

        let mut last_headers = HeaderMap::new();
        last_headers.insert(
            "link",
            HeaderValue::from_static(
                r#"<https://api.github.com/repos/a/b/issues/1/comments?per_page=100&page=1>; rel="prev""#,
            ),
        );
        assert!(next_link(&last_headers).is_none());
    }

    #[test]
    fn percent_encode_preserves_unreserved_and_encodes_spaces() {
        assert_eq!(
            percent_encode_query_value("app-1.0_macos+arm64 (1).dmg"),
            "app-1.0_macos%2Barm64%20%281%29.dmg"
        );
    }
}

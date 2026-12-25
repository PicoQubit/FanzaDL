use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use reqwest::cookie::Jar;
use reqwest::header::CONTENT_TYPE;
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};
use roxmltree::Document;

use crate::auth::IssuedSessionId;
use crate::dmm::auth::{DmmAuthClient, SessionIdCall};

pub(crate) const DEFAULT_MAX_REDIRECTS: usize = 10;

const RIGHTS_USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Quest 2 Build/UP1A.231005.007.A1; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/140.0.7339.207 Safari/537.36 AndroidToaster/com.dmm.app.oculusgearplayer/9.0.0 (app/5a7deef4-1c17-41ac-ac1b-a4b61d30035f; ) WebStream DRM ({6af4330b-3c51-44c7-b29d-6a0b9fed3753})";

pub(crate) fn build_cookie_client(jar: Arc<Jar>, max_redirects: usize) -> Result<Client> {
    Client::builder()
        .user_agent(RIGHTS_USER_AGENT)
        .cookie_provider(jar)
        .redirect(Policy::limited(max_redirects))
        .build()
        .context("Failed to build HTTP client with cookie jar")
}

pub(crate) fn add_cookie(jar: &Jar, url: &str, cookie: &str) -> Result<()> {
    let parsed = Url::parse(url).with_context(|| format!("Invalid cookie URL: {url}"))?;
    jar.add_cookie_str(cookie, &parsed);
    Ok(())
}

fn seed_dmm_session_cookies(jar: &Jar, url: &str, session_id: &IssuedSessionId) -> Result<()> {
    let parsed = Url::parse(url).with_context(|| format!("Invalid URL: {url}"))?;
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();

    for (base, domain) in [
        ("https://dmm.co.jp/", "dmm.co.jp"),
        ("https://dmm.com/", "dmm.com"),
    ] {
        add_cookie(
            jar,
            base,
            &format!(
                "login_session_id={}; Domain={domain}; Path=/",
                session_id.unique_id
            ),
        )?;
        add_cookie(
            jar,
            base,
            &format!(
                "login_secure_id={}; Domain={domain}; Path=/",
                session_id.secure_id
            ),
        )?;
    }

    let is_dmm_host = host == "dmm.co.jp"
        || host.ends_with(".dmm.co.jp")
        || host == "dmm.com"
        || host.ends_with(".dmm.com");
    if !is_dmm_host {
        add_cookie(
            jar,
            url,
            &format!("login_session_id={}; Path=/", session_id.unique_id),
        )?;
        add_cookie(
            jar,
            url,
            &format!("login_secure_id={}; Path=/", session_id.secure_id),
        )?;
    }

    Ok(())
}

pub async fn fetch_rights_key_value(auth_path: &Path, url: &str) -> Result<String> {
    let auth_client =
        DmmAuthClient::new().context("Failed to create DMM auth client for rights fetch")?;
    fetch_rights_key_value_with_client(&auth_client, auth_path, url).await
}

pub async fn fetch_rights_key_value_with_client(
    auth_client: &DmmAuthClient,
    auth_path: &Path,
    url: &str,
) -> Result<String> {
    let parsed_url = Url::parse(url)
        .with_context(|| format!("Invalid rights URL {url:?}: expected an absolute URL"))?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        bail!(
            "Invalid rights URL {url:?}: scheme {:?} is not supported, expected http or https",
            parsed_url.scheme()
        );
    }

    auth_client
        .with_session_id(auth_path, |_session, sid| async move {
            let jar = Arc::new(Jar::default());
            seed_dmm_session_cookies(&jar, url, &sid).with_context(|| {
                format!("Failed to seed DMM session cookies for rights fetch from {url}")
            })?;
            let client = build_cookie_client(jar, DEFAULT_MAX_REDIRECTS).with_context(|| {
                format!("Failed to build HTTP client for rights fetch from {url}")
            })?;

            let response = client.get(url).send().await.with_context(|| {
                format!(
                    "HTTP GET request to rights URL {url} failed \
                         (network error, or redirect limit of {DEFAULT_MAX_REDIRECTS} exceeded)"
                )
            })?;

            let status = response.status();
            let final_url = response.url().clone();
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);

            if status == StatusCode::UNAUTHORIZED || is_login_redirect(&final_url) {
                return Ok(SessionIdCall::SessionExpired(format!(
                    "HTTP {status} at {final_url} (content-type: {})",
                    content_type.as_deref().unwrap_or("<none>")
                )));
            }

            if !status.is_success() {
                let error_body = response.text().await.unwrap_or_default();
                bail!(
                    "Rights endpoint {url} returned HTTP {status} at {final_url}{}: {}",
                    content_type_suffix(content_type.as_deref()),
                    body_snippet(&error_body)
                );
            }

            let body = response
                .text()
                .await
                .with_context(|| format!("Failed to read response body from {url}"))?;

            let key_value = extract_key_value_from_rights_xml(&body).with_context(|| {
                format!(
                    "Invalid rights XML received from {url} \
                     (final URL {final_url}, HTTP {status}{})",
                    content_type_suffix(content_type.as_deref())
                )
            })?;
            Ok(SessionIdCall::Ok(key_value))
        })
        .await
        .with_context(|| format!("Failed to fetch rights KeyValue from {url}"))
}

fn extract_key_value_from_rights_xml(xml: &str) -> Result<String> {
    if xml.trim().is_empty() {
        bail!("Expected rights XML in kbx.xml format, but the response body was empty");
    }

    let doc = Document::parse(xml).with_context(|| {
        format!(
            "Failed to parse rights XML (expected a well-formed kbx.xml-format document \
             starting with <rights>): {}",
            body_snippet(xml)
        )
    })?;

    let root = doc.root_element();
    let root_name = root.tag_name().name();
    if root_name != "rights" {
        bail!(
            "Expected rights XML with <rights> root element, found <{root_name}>: {}",
            body_snippet(xml)
        );
    }

    let agreement = single_child_element(root, "agreement")?;
    let asset = single_child_element(agreement, "asset")?;
    let key_info = single_child_element(asset, "KeyInfo")?;
    let key_value = single_child_element(key_info, "KeyValue")?;

    if let Some(child) = key_value.children().find(|c| c.is_element()) {
        bail!(
            "Rights XML <KeyValue> contains unexpected child element <{}>; \
             expected plain text only",
            child.tag_name().name()
        );
    }

    let text: String = key_value
        .children()
        .filter(|c| c.is_text())
        .filter_map(|c| c.text())
        .collect();
    let key_value = text.trim();

    if key_value.is_empty() {
        bail!("Rights XML <KeyValue> was empty; expected a base64 key value (kbx.xml format)");
    }
    if key_value.chars().any(|c| c.is_whitespace()) {
        bail!(
            "Rights XML <KeyValue> contains whitespace; \
             expected a single base64 key value with no spaces or line breaks"
        );
    }

    Ok(key_value.to_owned())
}

fn single_child_element<'a, 'input>(
    parent: roxmltree::Node<'a, 'input>,
    name: &str,
) -> Result<roxmltree::Node<'a, 'input>> {
    let parent_name = parent.tag_name().name();
    let found: Vec<_> = parent
        .children()
        .filter(|c| c.is_element() && c.tag_name().name() == name)
        .collect();

    match found[..] {
        [only] => Ok(only),
        [] => bail!(
            "Rights XML is missing <{name}> inside <{parent_name}>; \
             expected kbx.xml structure \
             <rights><agreement><asset><KeyInfo><KeyValue>…</KeyValue></KeyInfo></asset></agreement></rights>"
        ),
        _ => bail!(
            "Rights XML is ambiguous: expected exactly one <{name}> inside \
             <{parent_name}>, found {}",
            found.len()
        ),
    }
}

fn content_type_suffix(content_type: Option<&str>) -> String {
    match content_type {
        Some(ct) => format!(" (content-type: {ct})"),
        None => String::new(),
    }
}

pub(crate) fn body_snippet(body: &str) -> String {
    const MAX_CHARS: usize = 300;
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "<empty body>".to_string();
    }
    let mut snippet: String = trimmed.chars().take(MAX_CHARS).collect();
    if trimmed.char_indices().nth(MAX_CHARS).is_some() {
        snippet.push('…');
    }
    snippet
}

fn is_login_redirect(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let path = url.path().to_ascii_lowercase();
    (host.starts_with("accounts.dmm.") && path.contains("/login")) || path.contains("/my/-/login")
}

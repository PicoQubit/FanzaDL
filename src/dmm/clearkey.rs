use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::alphabet;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, COOKIE, HeaderValue};
use reqwest::redirect::Policy;
use rsa::pkcs8::EncodePublicKey;
use rsa::rand_core::OsRng;
use rsa::{Oaep, RsaPrivateKey, RsaPublicKey};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::auth::IssuedSessionId;
use crate::dmm::auth::{DmmAuthClient, SessionIdCall};

pub(crate) const DEFAULT_CLEARKEY_LICENSE_URL: &str = "https://mlic.dmm.co.jp/drm/clearkey/license";

pub const CLEARKEY_PLAYBACK_SYSTEM_ID: &str = "e2719d58-a985-b3c9-781a-b030af78d30e";

pub const VPN_HINT: &str = "DMM's video servers reject VPN connections this way";

const CLEARKEY_SYSTEM_ID: [u8; 16] = [
    0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2, 0xfb, 0x4b,
];
const CLEARKEY_SCHEME_ID_URI: &str = "urn:uuid:1077efec-c0b2-4d02-ace3-3c1e52e2fb4b";
const MPD_NS: &str = "urn:mpeg:dash:schema:mpd:2011";
const CENC_NS: &str = "urn:mpeg:cenc:2013";

const KEY_LEN: usize = 16;
const RSA_KEY_BITS: usize = 2048;

const BASE64_URL: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

type Kid = [u8; KEY_LEN];

pub type ContentKeys = BTreeMap<String, String>;

#[derive(Serialize)]
struct LicenseRequest<'a> {
    kids: &'a [String],
    #[serde(rename = "type")]
    session_type: &'static str,
    spki: &'a str,
}

#[derive(Deserialize)]
struct LicenseResponse {
    keys: Vec<LicenseKey>,
}

#[derive(Deserialize)]
struct LicenseKey {
    kid: String,
    k: String,
}

#[derive(Clone)]
pub struct DmmClearKeyClient {
    mpd_http: reqwest::Client,
    license_http: reqwest::Client,
    license_url: String,
    auth: DmmAuthClient,
}

impl DmmClearKeyClient {
    pub fn new() -> Result<Self> {
        Self::with_config(
            DEFAULT_CLEARKEY_LICENSE_URL.to_string(),
            DmmAuthClient::new()?,
        )
    }

    pub(crate) fn with_config(license_url: String, auth: DmmAuthClient) -> Result<Self> {
        let mpd_http = reqwest::Client::builder()
            .build()
            .context("Failed to build HTTP client for DMM manifests")?;

        let license_http = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()
            .context("Failed to build HTTP client for DMM ClearKey licences")?;
        Ok(Self {
            mpd_http,
            license_http,
            license_url,
            auth,
        })
    }

    pub async fn fetch_content_keys(&self, auth_path: &Path, mpd_url: &str) -> Result<ContentKeys> {
        let mpd = self.fetch_mpd(mpd_url).await?;
        let boxes = clearkey_kid_lists(&mpd)?;

        let (private_key, spki) = generate_ephemeral_key().await?;

        let mut keys = ContentKeys::new();
        for kids in &boxes {
            let license = self.request_license(auth_path, kids, &spki).await?;
            for (kid, key) in unwrap_license(license, kids, &private_key)? {
                match keys.entry(kid) {
                    Entry::Vacant(entry) => {
                        entry.insert(key);
                    }
                    Entry::Occupied(entry) if *entry.get() != key => {
                        bail!(
                            "DMM ClearKey licences returned conflicting keys for KID {}",
                            entry.key()
                        );
                    }
                    Entry::Occupied(_) => {}
                }
            }
        }
        Ok(keys)
    }

    /// Fetches the keys for `kids` with a single licence request, using the
    /// first ClearKey pssh in the manifest only for its licence metadata.
    pub async fn fetch_keys_for_kids(
        &self,
        auth_path: &Path,
        mpd_url: &str,
        kids: &BTreeSet<String>,
    ) -> Result<ContentKeys> {
        let mpd = self.fetch_mpd(mpd_url).await?;
        let lists = clearkey_kid_lists(&mpd)?;
        let pssh_kids = lists
            .first()
            .context("DMM manifest does not offer ClearKey")?;
        let requested = replace_content_kids(pssh_kids, kids)?;

        let (private_key, spki) = generate_ephemeral_key().await?;
        let license = self.request_license(auth_path, &requested, &spki).await?;
        unwrap_license(license, &requested, &private_key)
    }

    async fn fetch_mpd(&self, mpd_url: &str) -> Result<String> {
        let resp = self
            .mpd_http
            .get(mpd_url)
            .header(ACCEPT, "application/dash+xml, */*")
            .send()
            .await
            .context("HTTP GET for DMM manifest failed")?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            bail!("DMM manifest returned HTTP {status} ({VPN_HINT})");
        }
        ensure!(status.is_success(), "DMM manifest returned HTTP {status}");
        resp.text()
            .await
            .context("Failed to read DMM manifest response body")
    }

    async fn request_license(
        &self,
        auth_path: &Path,
        kids: &[Kid],
        spki: &str,
    ) -> Result<LicenseResponse> {
        let encoded: Vec<String> = kids.iter().map(|kid| URL_SAFE_NO_PAD.encode(kid)).collect();
        let request = LicenseRequest {
            kids: &encoded,
            session_type: "temporary",
            spki,
        };
        let request = &request;
        self.auth
            .with_session_id(auth_path, |_session, sid| async move {
                self.post_license_once(request, &sid).await
            })
            .await
    }

    async fn post_license_once(
        &self,
        request: &LicenseRequest<'_>,
        sid: &IssuedSessionId,
    ) -> Result<SessionIdCall<LicenseResponse>> {
        let cookie = session_cookie_header(sid)?;

        let resp = self
            .license_http
            .post(&self.license_url)
            .header(ACCEPT, "application/json")
            .header(COOKIE, cookie)
            .json(request)
            .send()
            .await
            .with_context(|| {
                format!(
                    "HTTP POST to DMM ClearKey licence server at {} failed",
                    self.license_url
                )
            })?;

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED
            || status == StatusCode::FORBIDDEN
            || status.is_redirection()
        {
            return Ok(SessionIdCall::SessionExpired(format!("HTTP {status}")));
        }

        let body = resp
            .text()
            .await
            .context("Failed to read DMM ClearKey licence response body")?;
        if !status.is_success() {
            let snippet: String = body.trim().chars().take(300).collect();
            bail!("DMM ClearKey licence server returned HTTP {status}: {snippet}");
        }

        serde_json::from_str(&body)
            .map(SessionIdCall::Ok)
            .context("DMM ClearKey licence response is not a valid ClearKey JSON licence")
    }
}

fn clearkey_kid_lists(mpd: &str) -> Result<Vec<Vec<Kid>>> {
    let doc = roxmltree::Document::parse(mpd.trim_start_matches('\u{feff}'))
        .context("DMM manifest is not valid XML")?;
    ensure!(
        doc.root_element().has_tag_name((MPD_NS, "MPD")),
        "DMM manifest is not a DASH MPD (root element <{}>)",
        doc.root_element().tag_name().name()
    );

    let mut lists: Vec<Vec<Kid>> = Vec::new();
    for protection in doc.descendants().filter(|node| {
        node.has_tag_name((MPD_NS, "ContentProtection"))
            && node
                .attribute("schemeIdUri")
                .is_some_and(|uri| uri.eq_ignore_ascii_case(CLEARKEY_SCHEME_ID_URI))
    }) {
        for pssh in protection
            .children()
            .filter(|node| node.has_tag_name((CENC_NS, "pssh")))
        {
            let text: String = pssh
                .text()
                .unwrap_or_default()
                .split_ascii_whitespace()
                .collect();
            let data = STANDARD
                .decode(text)
                .context("ClearKey pssh in DMM manifest is not valid base64")?;
            let kids = parse_clearkey_pssh(&data)?;
            if !lists.contains(&kids) {
                lists.push(kids);
            }
        }
    }

    ensure!(
        !lists.is_empty(),
        "DMM manifest does not offer ClearKey (no ClearKey pssh found)"
    );
    Ok(lists)
}

fn parse_clearkey_pssh(data: &[u8]) -> Result<Vec<Kid>> {
    const HEADER_LEN: usize = 32;
    let u32_at = |at: usize| {
        data.get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
            .context("ClearKey pssh box is truncated")
    };

    ensure!(
        data.len() >= HEADER_LEN && u32_at(0)? == data.len(),
        "ClearKey pssh box is truncated or has a wrong size"
    );
    ensure!(&data[4..8] == b"pssh", "ClearKey pssh has a wrong box type");
    ensure!(
        data[8] == 1,
        "Unsupported ClearKey pssh version {} (expected 1)",
        data[8]
    );
    ensure!(
        data[12..28] == CLEARKEY_SYSTEM_ID,
        "ClearKey pssh has a different DRM system ID"
    );

    let count = u32_at(28)?;
    let (entries, _) = data[HEADER_LEN..].as_chunks::<KEY_LEN>();
    ensure!(
        count > 0 && count <= entries.len(),
        "ClearKey pssh has an invalid KID count ({count})"
    );
    Ok(entries[..count].to_vec())
}

fn content_kids(kids: &[Kid]) -> impl Iterator<Item = &Kid> {
    kids.iter().take_while(|kid| **kid != [0; KEY_LEN])
}

/// DMM's pssh lists the content KIDs, then an all-zero entry, then licence
/// metadata packed into further entries. Only the content KIDs are replaced.
fn replace_content_kids(pssh_kids: &[Kid], kids: &BTreeSet<String>) -> Result<Vec<Kid>> {
    let mut requested = Vec::with_capacity(kids.len() + pssh_kids.len());
    for kid in kids {
        let mut bytes = [0; KEY_LEN];
        hex::decode_to_slice(kid, &mut bytes).with_context(|| format!("Invalid KID {kid}"))?;
        requested.push(bytes);
    }
    let metadata_start = content_kids(pssh_kids).count();
    requested.extend_from_slice(&pssh_kids[metadata_start..]);
    Ok(requested)
}

async fn generate_ephemeral_key() -> Result<(RsaPrivateKey, String)> {
    let private_key = tokio::task::spawn_blocking(|| RsaPrivateKey::new(&mut OsRng, RSA_KEY_BITS))
        .await
        .context("RSA key generation task failed")?
        .context("Failed to generate ephemeral RSA key")?;
    let spki = encode_spki(&private_key.to_public_key())?;
    Ok((private_key, spki))
}

fn session_cookie_header(sid: &IssuedSessionId) -> Result<HeaderValue> {
    let mut cookie = HeaderValue::from_str(&format!(
        "login_session_id={}; login_secure_id={}",
        sid.unique_id, sid.secure_id
    ))
    .context("Invalid characters in DMM session cookies")?;
    cookie.set_sensitive(true);
    Ok(cookie)
}

fn encode_spki(public_key: &RsaPublicKey) -> Result<String> {
    let der = public_key
        .to_public_key_der()
        .context("Failed to encode ephemeral RSA public key")?;
    Ok(URL_SAFE_NO_PAD.encode(der.as_bytes()))
}

fn unwrap_license(
    license: LicenseResponse,
    requested: &[Kid],
    private_key: &RsaPrivateKey,
) -> Result<ContentKeys> {
    let mut keys = ContentKeys::new();
    for entry in license.keys {
        let kid = BASE64_URL
            .decode(&entry.kid)
            .context("DMM ClearKey licence has a KID that is not valid base64url")?;

        if !content_kids(requested).any(|wanted| wanted[..] == kid[..]) {
            continue;
        }
        let kid = hex::encode(kid);

        let mut key = BASE64_URL
            .decode(&entry.k)
            .with_context(|| format!("Key for KID {kid} is not valid base64url"))?;
        if key.len() != KEY_LEN {
            key = private_key
                .decrypt(Oaep::new::<Sha256>(), &key)
                .with_context(|| format!("Failed to unwrap key for KID {kid}"))?;
        }
        ensure!(
            key.len() == KEY_LEN,
            "Key for KID {kid} is {} bytes (expected {KEY_LEN})",
            key.len()
        );
        keys.insert(kid, hex::encode(key));
    }

    let missing: Vec<String> = content_kids(requested)
        .map(hex::encode)
        .filter(|kid| !keys.contains_key(kid))
        .collect();
    ensure!(
        missing.is_empty(),
        "DMM ClearKey licence is missing key(s) for KID {}",
        missing.join(", ")
    );
    Ok(keys)
}

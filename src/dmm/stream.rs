use std::fmt;
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use crate::auth::AuthSession;
use crate::dmm::auth::{DmmAuthClient, RefreshLevel};
use crate::dmm::library::{
    ContentKind, DEFAULT_DIGAPI_BASE_URL, DigApiCallError, DigApiStatus, PurchaseDetailContent,
    QualityChoice, Resolution, digapi_code_error, digapi_http_client, digapi_non_success,
    parse_quality_choice, resolve_quality, with_auth_retry,
};
use crate::dmm::signing::{AuthCodeFields, X_USER_AGENT, generate_api_auth_code};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum StreamQuality {
    #[serde(rename = "8k")]
    EightK,
    #[serde(rename = "high")]
    High,
    #[serde(rename = "normal")]
    Normal,
    #[serde(rename = "lite")]
    Lite,
}

impl StreamQuality {
    pub const ALL_DESC: [Self; 4] = [Self::EightK, Self::High, Self::Normal, Self::Lite];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::EightK => "8k",
            Self::High => "high",
            Self::Normal => "normal",
            Self::Lite => "lite",
        }
    }

    pub fn parse_api(value: &str) -> Option<Self> {
        let value = value.trim().to_ascii_lowercase();
        Self::ALL_DESC
            .into_iter()
            .find(|q| q.as_str() == value || (matches!(q, Self::EightK) && value == "eightk"))
    }
}

impl fmt::Display for StreamQuality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QualityPreference {
    #[default]
    Highest,
    Lowest,
    Specific(StreamQuality),
}

impl QualityPreference {
    fn choice(self) -> QualityChoice<StreamQuality> {
        match self {
            Self::Highest => QualityChoice::Highest,
            Self::Lowest => QualityChoice::Lowest,
            Self::Specific(q) => QualityChoice::Specific(q),
        }
    }
}

impl FromStr for QualityPreference {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let valid = "highest, lowest, 8k, high, normal, lite";
        match parse_quality_choice(s, StreamQuality::parse_api, || {
            format!("Invalid stream quality '{s}'. Valid values: {valid}")
        })? {
            QualityChoice::Highest => Ok(Self::Highest),
            QualityChoice::Lowest => Ok(Self::Lowest),
            QualityChoice::Specific(q) => Ok(Self::Specific(q)),
        }
    }
}

impl fmt::Display for QualityPreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Highest => write!(f, "highest"),
            Self::Lowest => write!(f, "lowest"),
            Self::Specific(q) => write!(f, "{q}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvailableStreamQuality {
    pub quality: StreamQuality,
    pub resolution: Option<Resolution>,
}

impl fmt::Display for AvailableStreamQuality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.resolution {
            Some(r) => write!(f, "{} ({}x{})", self.quality, r.width, r.height),
            None => write!(f, "{}", self.quality),
        }
    }
}

pub fn available_stream_qualities(detail: &PurchaseDetailContent) -> Vec<AvailableStreamQuality> {
    let cap = detail
        .purchased_quality_group
        .as_deref()
        .and_then(StreamQuality::parse_api);

    let mut result = Vec::new();
    if let Some(res) = &detail.resolution {
        let candidates = [
            (StreamQuality::EightK, res.eight_k),
            (StreamQuality::High, res.high),
            (StreamQuality::Normal, res.normal),
            (StreamQuality::Lite, res.lite),
        ];
        for (q, r) in candidates {
            if r.is_some() && cap.is_none_or(|max_q| q >= max_q) {
                result.push(AvailableStreamQuality {
                    quality: q,
                    resolution: r,
                });
            }
        }
    }

    if result.is_empty() {
        if let Some(max_q) = cap {
            for q in StreamQuality::ALL_DESC {
                if q >= max_q {
                    result.push(AvailableStreamQuality {
                        quality: q,
                        resolution: None,
                    });
                }
            }
        } else {
            result.push(AvailableStreamQuality {
                quality: StreamQuality::High,
                resolution: None,
            });
            result.push(AvailableStreamQuality {
                quality: StreamQuality::Normal,
                resolution: None,
            });
        }
    }

    result
}

pub fn resolve_stream_quality(
    content_id: &str,
    preference: QualityPreference,
    available: &[AvailableStreamQuality],
) -> Result<StreamQuality> {
    resolve_quality(
        content_id,
        available,
        |item| item.quality,
        preference.choice(),
        "stream",
        "Stream quality",
        StreamQuality::as_str,
    )
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct StreamContentInfo {
    pub content_id: String,
    pub redirect: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_viewing_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct StreamCookieInfo {
    pub domain: String,
    pub expire: i64,
    pub name: String,
    pub path: String,
    pub value: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct StreamLinkResponse {
    pub content_info: StreamContentInfo,
    pub cookie_info: StreamCookieInfo,
}

impl StreamLinkResponse {
    pub fn authenticated_url(&self) -> Result<String> {
        let mut url = reqwest::Url::parse(&self.content_info.redirect).with_context(|| {
            format!(
                "Invalid stream redirect URL: {}",
                self.content_info.redirect
            )
        })?;
        {
            let mut pairs = url.query_pairs_mut();
            if !self.cookie_info.name.is_empty() && !self.cookie_info.value.is_empty() {
                pairs.append_pair(&self.cookie_info.name, &self.cookie_info.value);
            }
            pairs.append_pair("smartphone_access", "1");
        }
        Ok(url.into())
    }
}

#[derive(Debug, Clone)]
pub struct StreamLinkResult {
    pub stream: StreamLinkResponse,
    pub refreshed: Option<RefreshLevel>,
}

#[derive(Debug, Deserialize)]
struct RawStreamEnvelope {
    status: DigApiStatus,
    content_info: Option<StreamContentInfo>,
    cookie_info: Option<StreamCookieInfo>,
}

#[derive(Serialize)]
struct VrStreamQuery<'a> {
    content_id: &'a str,
    part: u32,
    quality_group: &'a str,
}

#[derive(Serialize)]
struct TwoDStreamQuery<'a> {
    content_id: &'a str,
    part: u32,
}

#[derive(Debug, Clone)]
pub struct DmmStreamClient {
    http: reqwest::Client,
    base_url: String,
    auth_client: DmmAuthClient,
}

impl DmmStreamClient {
    pub fn new() -> Result<Self> {
        Self::with_config(DEFAULT_DIGAPI_BASE_URL.to_string(), DmmAuthClient::new()?)
    }

    pub(crate) fn with_config(base_url: String, auth_client: DmmAuthClient) -> Result<Self> {
        let http = digapi_http_client("DMM stream", true)?;

        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            auth_client,
        })
    }

    pub async fn get_stream_link(
        &self,
        auth_path: &Path,
        kind: ContentKind,
        content_id: &str,
        part: u32,
        quality_group: Option<StreamQuality>,
    ) -> Result<StreamLinkResult> {
        if kind == ContentKind::Vr && quality_group.is_none() {
            bail!("quality_group is required for VR streams");
        }

        let (stream, refreshed) =
            with_auth_retry(&self.auth_client, auth_path, |session| async move {
                self.fetch_stream_once(&session, kind, content_id, part, quality_group)
                    .await
            })
            .await
            .map_err(|err| match err {
                DigApiCallError::Other(err) | DigApiCallError::AuthOrSession(err) => err,
                DigApiCallError::ApiStatus { detail, .. } => anyhow::anyhow!(detail),
                DigApiCallError::AuthRejected(reason) => anyhow::anyhow!(reason),
            })?;

        Ok(StreamLinkResult { stream, refreshed })
    }

    async fn fetch_stream_once(
        &self,
        session: &AuthSession,
        kind: ContentKind,
        content_id: &str,
        part: u32,
        quality_group: Option<StreamQuality>,
    ) -> std::result::Result<StreamLinkResponse, DigApiCallError> {
        let endpoint = match kind {
            ContentKind::Vr => "/playableprovider/stream/vr/dooga",
            ContentKind::TwoD => "/playableprovider/stream/2d/dooga",
        };
        let url = format!("{}{}", self.base_url, endpoint);

        let bearer = session.bearer_header();
        let exploit_id = session.exploit_id_header();
        let part_str = part.to_string();
        let qg_str = quality_group.map(StreamQuality::as_str);

        let auth_code = generate_api_auth_code(
            endpoint,
            &AuthCodeFields {
                x_authorization: &bearer,
                x_exploit_id: &exploit_id,
                x_user_agent: X_USER_AGENT,
                mylibrary_id: content_id,
                part: &part_str,
                quality_group: qg_str,
                quality: None,
            },
        )
        .map_err(DigApiCallError::Other)?;

        let mut req = self
            .http
            .get(&url)
            .header("x-authorization", &bearer)
            .header("x-exploit-id", &exploit_id)
            .header("x-api-auth-code", &auth_code);

        req = match kind {
            ContentKind::Vr => req.query(&VrStreamQuery {
                content_id,
                part,
                quality_group: qg_str.expect("validated above"),
            }),
            ContentKind::TwoD => req.query(&TwoDStreamQuery { content_id, part }),
        };

        let response = req
            .send()
            .await
            .with_context(|| format!("HTTP request to {endpoint} failed"))
            .map_err(DigApiCallError::Other)?;

        let status = response.status();
        let raw_text = response
            .text()
            .await
            .with_context(|| format!("Failed to read response body from {endpoint}"))
            .map_err(DigApiCallError::Other)?;

        if status == StatusCode::UNAUTHORIZED {
            return Err(DigApiCallError::AuthRejected(format!(
                "HTTP {status}: {}",
                raw_text.trim()
            )));
        }

        if !status.is_success() {
            return Err(match digapi_non_success(status, &raw_text) {
                DigApiCallError::AuthRejected(reason) => DigApiCallError::AuthRejected(reason),
                _ => DigApiCallError::Other(anyhow::anyhow!(
                    "DMM stream endpoint {endpoint} returned HTTP {status}: {}",
                    raw_text.trim()
                )),
            });
        }

        let envelope: RawStreamEnvelope = serde_json::from_str(&raw_text)
            .with_context(|| format!("Failed to parse stream response from {endpoint}: {raw_text}"))
            .map_err(DigApiCallError::Other)?;

        if envelope.status.code != 0 {
            return Err(match digapi_code_error(&envelope.status) {
                DigApiCallError::AuthRejected(reason) => DigApiCallError::AuthRejected(reason),
                DigApiCallError::ApiStatus { detail, .. } => DigApiCallError::Other(
                    anyhow::anyhow!("DMM stream error on {endpoint}: {detail}"),
                ),
                DigApiCallError::Other(err) | DigApiCallError::AuthOrSession(err) => {
                    DigApiCallError::Other(err)
                }
            });
        }

        let content_info = envelope
            .content_info
            .with_context(|| format!("DMM stream response from {endpoint} missing content_info"))
            .map_err(DigApiCallError::Other)?;
        let cookie_info = envelope
            .cookie_info
            .with_context(|| format!("DMM stream response from {endpoint} missing cookie_info"))
            .map_err(DigApiCallError::Other)?;

        Ok(StreamLinkResponse {
            content_info,
            cookie_info,
        })
    }
}

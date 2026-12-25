use std::fmt;
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use crate::auth::AuthSession;
use crate::dmm::auth::{DmmAuthClient, RefreshLevel};
use crate::dmm::library::{
    DEFAULT_DIGAPI_BASE_URL, DigApiCallError, DigApiStatus, PurchaseDetailContent, QualityChoice,
    digapi_code_error, digapi_http_client, digapi_non_success, parse_quality_choice,
    resolve_quality, with_auth_retry,
};
use crate::dmm::signing::{AuthCodeFields, X_USER_AGENT, generate_api_auth_code};
use crate::dmm::stream::StreamCookieInfo;

const VR_DOWNLOAD_ENDPOINT: &str = "/playableprovider/download/vr/dooga";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DownloadQuality {
    #[serde(rename = "8k")]
    EightK,
    #[serde(rename = "uhq")]
    Uhq,
    #[serde(rename = "hq")]
    Hq,
    #[serde(rename = "high")]
    High,
    #[serde(rename = "middle")]
    Middle,
    #[serde(rename = "low")]
    Low,
    #[serde(rename = "lite")]
    Lite,
}

impl DownloadQuality {
    pub const ALL_DESC: [Self; 7] = [
        Self::EightK,
        Self::Uhq,
        Self::Hq,
        Self::High,
        Self::Middle,
        Self::Low,
        Self::Lite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::EightK => "8k",
            Self::Uhq => "uhq",
            Self::Hq => "hq",
            Self::High => "high",
            Self::Middle => "middle",
            Self::Low => "low",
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

impl fmt::Display for DownloadQuality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DownloadQualityPreference {
    #[default]
    Highest,
    Lowest,
    Specific(DownloadQuality),
}

impl DownloadQualityPreference {
    fn choice(self) -> QualityChoice<DownloadQuality> {
        match self {
            Self::Highest => QualityChoice::Highest,
            Self::Lowest => QualityChoice::Lowest,
            Self::Specific(q) => QualityChoice::Specific(q),
        }
    }
}

impl FromStr for DownloadQualityPreference {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let valid = "highest, lowest, 8k, uhq, hq, high, middle, low, lite";
        match parse_quality_choice(s, DownloadQuality::parse_api, || {
            format!("Invalid download quality '{s}'. Valid values: {valid}")
        })? {
            QualityChoice::Highest => Ok(Self::Highest),
            QualityChoice::Lowest => Ok(Self::Lowest),
            QualityChoice::Specific(q) => Ok(Self::Specific(q)),
        }
    }
}

impl fmt::Display for DownloadQualityPreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Highest => write!(f, "highest"),
            Self::Lowest => write!(f, "lowest"),
            Self::Specific(q) => write!(f, "{q}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvailableDownloadQuality {
    pub quality: DownloadQuality,
    pub total_mb: Option<u64>,
}

impl fmt::Display for AvailableDownloadQuality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.total_mb {
            Some(mb) if mb >= 1024 => {
                write!(f, "{} ({:.2} GB total)", self.quality, mb as f64 / 1024.0)
            }
            Some(mb) => write!(f, "{} ({mb} MB total)", self.quality),
            None => write!(f, "{}", self.quality),
        }
    }
}

pub fn available_download_qualities(
    detail: &PurchaseDetailContent,
) -> Vec<AvailableDownloadQuality> {
    let mut parsed: Vec<DownloadQuality> = detail
        .quality
        .iter()
        .filter_map(|q| DownloadQuality::parse_api(q))
        .collect();

    if parsed.is_empty()
        && let Some(part_info) = &detail.part_info
    {
        parsed = DownloadQuality::ALL_DESC
            .into_iter()
            .filter(|&q| {
                part_info
                    .download_size
                    .iter()
                    .map(|p| p.mb_for_quality(q.as_str()))
                    .sum::<u64>()
                    > 0
            })
            .collect();
    }

    parsed.sort();
    parsed.dedup();

    if parsed.is_empty() {
        return vec![
            AvailableDownloadQuality {
                quality: DownloadQuality::High,
                total_mb: None,
            },
            AvailableDownloadQuality {
                quality: DownloadQuality::Middle,
                total_mb: None,
            },
            AvailableDownloadQuality {
                quality: DownloadQuality::Low,
                total_mb: None,
            },
        ];
    }

    parsed
        .into_iter()
        .map(|quality| {
            let total_mb = detail.part_info.as_ref().and_then(|pi| {
                let sum: u64 = pi
                    .download_size
                    .iter()
                    .map(|p| p.mb_for_quality(quality.as_str()))
                    .sum();
                (sum > 0).then_some(sum)
            });
            AvailableDownloadQuality { quality, total_mb }
        })
        .collect()
}

pub fn resolve_download_quality(
    content_id: &str,
    preference: DownloadQualityPreference,
    available: &[AvailableDownloadQuality],
) -> Result<DownloadQuality> {
    resolve_quality(
        content_id,
        available,
        |item| item.quality,
        preference.choice(),
        "download",
        "Download quality",
        DownloadQuality::as_str,
    )
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct DownloadContentInfo {
    pub content_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_id: Option<String>,
    pub redirect: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_viewing_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct DownloadLinkResponse {
    pub content_info: DownloadContentInfo,
    pub cookie_info: StreamCookieInfo,
}

impl DownloadLinkResponse {
    pub fn authenticated_url(&self) -> Result<String> {
        let mut url = reqwest::Url::parse(&self.content_info.redirect).with_context(|| {
            format!(
                "Invalid download redirect URL: {}",
                self.content_info.redirect
            )
        })?;
        if !self.cookie_info.value.is_empty() {
            url.query_pairs_mut()
                .append_pair("uid", &self.cookie_info.value);
        }
        Ok(url.into())
    }
}

#[derive(Debug, Clone)]
pub struct DownloadLinkResult {
    pub download: DownloadLinkResponse,
    pub refreshed: Option<RefreshLevel>,
}

#[derive(Debug, Deserialize)]
struct RawDownloadEnvelope {
    status: DigApiStatus,
    content_info: Option<DownloadContentInfo>,
    cookie_info: Option<StreamCookieInfo>,
}

#[derive(Serialize)]
struct VrDownloadQuery<'a> {
    content_id: &'a str,
    part: u32,
    quality: &'a str,
}

#[derive(Debug, Clone)]
pub struct DmmDownloadClient {
    http: reqwest::Client,
    base_url: String,
    auth_client: DmmAuthClient,
}

impl DmmDownloadClient {
    pub fn new() -> Result<Self> {
        Self::with_config(DEFAULT_DIGAPI_BASE_URL.to_string(), DmmAuthClient::new()?)
    }

    pub(crate) fn with_config(base_url: String, auth_client: DmmAuthClient) -> Result<Self> {
        let http = digapi_http_client("DMM download", true)?;

        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            auth_client,
        })
    }

    pub async fn get_vr_download_link(
        &self,
        auth_path: &Path,
        content_id: &str,
        part: u32,
        quality: DownloadQuality,
    ) -> Result<DownloadLinkResult> {
        let (download, refreshed) =
            with_auth_retry(&self.auth_client, auth_path, |session| async move {
                self.fetch_download_once(&session, content_id, part, quality)
                    .await
            })
            .await
            .map_err(|err| match err {
                DigApiCallError::Other(err) | DigApiCallError::AuthOrSession(err) => err,
                DigApiCallError::ApiStatus { detail, .. } => anyhow::anyhow!(detail),
                DigApiCallError::AuthRejected(reason) => anyhow::anyhow!(reason),
            })?;

        Ok(DownloadLinkResult {
            download,
            refreshed,
        })
    }

    async fn fetch_download_once(
        &self,
        session: &AuthSession,
        content_id: &str,
        part: u32,
        quality: DownloadQuality,
    ) -> std::result::Result<DownloadLinkResponse, DigApiCallError> {
        let url = format!("{}{}", self.base_url, VR_DOWNLOAD_ENDPOINT);

        let bearer = session.bearer_header();
        let exploit_id = session.exploit_id_header();
        let part_str = part.to_string();
        let quality_str = quality.as_str();

        let auth_code = generate_api_auth_code(
            VR_DOWNLOAD_ENDPOINT,
            &AuthCodeFields {
                x_authorization: &bearer,
                x_exploit_id: &exploit_id,
                x_user_agent: X_USER_AGENT,
                mylibrary_id: content_id,
                part: &part_str,
                quality_group: None,
                quality: Some(quality_str),
            },
        )
        .map_err(DigApiCallError::Other)?;

        let response = self
            .http
            .get(&url)
            .header("x-authorization", &bearer)
            .header("x-exploit-id", &exploit_id)
            .header("x-api-auth-code", &auth_code)
            .query(&VrDownloadQuery {
                content_id,
                part,
                quality: quality_str,
            })
            .send()
            .await
            .with_context(|| format!("HTTP request to {VR_DOWNLOAD_ENDPOINT} failed"))
            .map_err(DigApiCallError::Other)?;

        let status = response.status();
        let raw_text = response
            .text()
            .await
            .with_context(|| format!("Failed to read response body from {VR_DOWNLOAD_ENDPOINT}"))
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
                    "DMM download endpoint {VR_DOWNLOAD_ENDPOINT} returned HTTP {status}: {}",
                    raw_text.trim()
                )),
            });
        }

        let envelope: RawDownloadEnvelope = serde_json::from_str(&raw_text)
            .with_context(|| {
                format!("Failed to parse download response from {VR_DOWNLOAD_ENDPOINT}: {raw_text}")
            })
            .map_err(DigApiCallError::Other)?;

        if envelope.status.code != 0 {
            return Err(match digapi_code_error(&envelope.status) {
                DigApiCallError::AuthRejected(reason) => DigApiCallError::AuthRejected(reason),
                DigApiCallError::ApiStatus { detail, .. } => DigApiCallError::Other(
                    anyhow::anyhow!("DMM download error on {VR_DOWNLOAD_ENDPOINT}: {detail}"),
                ),
                DigApiCallError::Other(err) | DigApiCallError::AuthOrSession(err) => {
                    DigApiCallError::Other(err)
                }
            });
        }

        let content_info = envelope
            .content_info
            .with_context(|| {
                format!("DMM download response from {VR_DOWNLOAD_ENDPOINT} missing content_info")
            })
            .map_err(DigApiCallError::Other)?;
        let cookie_info = envelope
            .cookie_info
            .with_context(|| {
                format!("DMM download response from {VR_DOWNLOAD_ENDPOINT} missing cookie_info")
            })
            .map_err(DigApiCallError::Other)?;

        Ok(DownloadLinkResponse {
            content_info,
            cookie_info,
        })
    }
}

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, CACHE_CONTROL, EXPIRES, HeaderMap, HeaderValue, PRAGMA};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::auth::{self, AuthSession};
use crate::dmm::auth::{DmmAuthClient, RefreshLevel, UNITY_USER_AGENT, UNITY_VERSION};

pub(crate) const DEFAULT_DIGAPI_BASE_URL: &str = "https://vr.digapi.dmm.com";
pub(crate) const APP_NAME: &str = "oculus_quest2_vr";
pub(crate) const APP_VER: &str = "v9.0.0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentKind {
    #[serde(rename = "vr")]
    Vr,
    #[serde(rename = "2d")]
    TwoD,
}

impl ContentKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Vr => "VR",
            Self::TwoD => "2D",
        }
    }

    pub fn from_api_str(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "vr" => Some(Self::Vr),
            "2d" => Some(Self::TwoD),
            _ => None,
        }
    }

    fn list_endpoint(self) -> &'static str {
        match self {
            Self::Vr => "/purchase/list/vr/dooga",
            Self::TwoD => "/purchase/list/2d/dooga",
        }
    }

    fn detail_endpoint(self) -> &'static str {
        match self {
            Self::Vr => "/purchase/detail/vr/dooga",
            Self::TwoD => "/purchase/detail/2d/dooga",
        }
    }
}

impl fmt::Display for ContentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ContentFilter {
    #[default]
    #[value(help = "Fetch both VR and 2D content seamlessly")]
    All,
    #[value(help = "VR videos only")]
    Vr,
    #[value(name = "2d", help = "2D videos only")]
    TwoD,
}

impl ContentFilter {
    pub fn kinds(self) -> &'static [ContentKind] {
        match self {
            Self::All => &[ContentKind::Vr, ContentKind::TwoD],
            Self::Vr => &[ContentKind::Vr],
            Self::TwoD => &[ContentKind::TwoD],
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "VR + 2D",
            Self::Vr => "VR",
            Self::TwoD => "2D",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PurchaseListQuery {
    pub limit: u32,
    pub order: String,
    pub page: u32,
}

impl Default for PurchaseListQuery {
    fn default() -> Self {
        Self {
            limit: 10,
            order: "new".to_string(),
            page: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct DetailQuery<'a> {
    content_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_scheme: Option<&'static str>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DigApiStatus {
    pub code: i64,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawDigApiEnvelope {
    status: DigApiStatus,
    content: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PurchaseListContent {
    #[serde(default)]
    pub list: Vec<PurchaseItem>,
    pub total_contents_size: u64,
    pub total_page: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PurchaseItem {
    pub content_id: String,
    pub shop: String,
    pub title: String,
    #[serde(default)]
    pub delivery_begin: Option<String>,
    #[serde(default)]
    pub expire: Option<String>,
    #[serde(default)]
    pub package_image_url: Option<String>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub purchased_quality_group: Option<String>,
    pub content_type: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PurchaseDetailContent {
    pub title: String,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expire: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_time: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purchased_quality_group: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quality: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_part: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_info: Option<PartInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<ResolutionMap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_image_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_image_enlarged_url: Option<String>,
}

impl PurchaseDetailContent {
    pub fn total_parts(&self) -> Option<u32> {
        self.part_info
            .as_ref()
            .map(|p| p.total_part)
            .or(self.total_part)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PartInfo {
    pub total_part: u32,
    #[serde(default)]
    pub download_size: Vec<PartDownloadSize>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PartDownloadSize {
    #[serde(rename = "eightK", default)]
    pub eight_k: u64,
    #[serde(default)]
    pub uhq: u64,
    #[serde(default)]
    pub hq: u64,
    #[serde(default)]
    pub high: u64,
    #[serde(default)]
    pub middle: u64,
    #[serde(default)]
    pub low: u64,
    #[serde(default)]
    pub lite: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ResolutionMap {
    #[serde(rename = "eightK", default)]
    pub eight_k: Option<Resolution>,
    #[serde(default)]
    pub high: Option<Resolution>,
    #[serde(default)]
    pub normal: Option<Resolution>,
    #[serde(default)]
    pub lite: Option<Resolution>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl PartDownloadSize {
    pub fn mb_for_quality(&self, quality: &str) -> u64 {
        match quality {
            "8k" | "eightK" => self.eight_k,
            "uhq" => self.uhq,
            "hq" => self.hq,
            "high" => self.high,
            "middle" => self.middle,
            "low" => self.low,
            "lite" => self.lite,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DigApiResult<T> {
    pub content: T,
    pub refreshed: Option<RefreshLevel>,
}

#[derive(Debug, Clone)]
pub struct ResolvedPurchaseDetail {
    pub kind: ContentKind,
    pub detail: PurchaseDetailContent,
    pub refreshed: Option<RefreshLevel>,
}

pub(crate) enum DigApiCallError {
    AuthRejected(String),
    AuthOrSession(anyhow::Error),
    ApiStatus {
        status_code: Option<StatusCode>,
        detail: String,
    },
    Other(anyhow::Error),
}

enum AuthenticatedRequestError {
    AuthOrSession(anyhow::Error),
    ApiError(anyhow::Error),
    Other(anyhow::Error),
}

impl AuthenticatedRequestError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::AuthOrSession(e) | Self::ApiError(e) | Self::Other(e) => e,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DmmLibraryClient {
    http: reqwest::Client,
    base_url: String,
    auth_client: DmmAuthClient,
}

impl DmmLibraryClient {
    pub fn new() -> Result<Self> {
        Self::with_config(DEFAULT_DIGAPI_BASE_URL.to_string(), DmmAuthClient::new()?)
    }

    pub(crate) fn with_config(base_url: String, auth_client: DmmAuthClient) -> Result<Self> {
        let http = digapi_http_client("DMM DigApi", false)?;

        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            auth_client,
        })
    }

    pub(crate) async fn list_purchases_by_kind(
        &self,
        auth_path: &Path,
        kind: ContentKind,
        query: &PurchaseListQuery,
    ) -> Result<DigApiResult<PurchaseListContent>> {
        self.get_authenticated_json(auth_path, kind.list_endpoint(), query)
            .await
            .map_err(AuthenticatedRequestError::into_anyhow)
    }

    pub async fn list_purchases(
        &self,
        auth_path: &Path,
        filter: ContentFilter,
        query: &PurchaseListQuery,
    ) -> Result<DigApiResult<PurchaseListContent>> {
        let kinds = filter.kinds();
        if kinds.len() == 1 {
            return self
                .list_purchases_by_kind(auth_path, kinds[0], query)
                .await;
        }

        let mut seen = HashSet::new();
        let mut combined_items = Vec::new();
        let mut total_contents_size = 0u64;
        let mut max_total_page = 0u64;
        let mut refreshed = None;

        for &kind in kinds {
            let res = self.list_purchases_by_kind(auth_path, kind, query).await?;
            refreshed = merge_refresh_level(refreshed, res.refreshed);
            total_contents_size += res.content.total_contents_size;
            max_total_page = max_total_page.max(res.content.total_page);
            for item in res.content.list {
                push_unique(&mut seen, &mut combined_items, item);
            }
        }

        Ok(DigApiResult {
            content: PurchaseListContent {
                list: combined_items,
                total_contents_size,
                total_page: max_total_page,
            },
            refreshed,
        })
    }

    async fn fetch_library_page(
        &self,
        auth_path: &Path,
        kind: ContentKind,
        limit: u32,
        order: &str,
        page: u32,
    ) -> Result<DigApiResult<PurchaseListContent>> {
        self.list_purchases_by_kind(
            auth_path,
            kind,
            &PurchaseListQuery {
                limit,
                order: order.to_string(),
                page,
            },
        )
        .await
    }

    pub async fn list_all_purchases<F>(
        &self,
        auth_path: &Path,
        filter: ContentFilter,
        order: &str,
        page_size: u32,
        mut on_progress: F,
    ) -> Result<DigApiResult<PurchaseListContent>>
    where
        F: FnMut(ContentKind, u64, Option<u64>),
    {
        let limit = page_size.max(1);
        let mut seen = HashSet::new();
        let mut all_items = Vec::new();
        let mut total_contents_size = 0u64;
        let mut total_pages_fetched = 0u64;
        let mut refreshed = None;

        for &kind in filter.kinds() {
            on_progress(kind, 1, None);
            let first = self
                .fetch_library_page(auth_path, kind, limit, order, 1)
                .await?;

            let kind_total_pages = first.content.total_page;
            total_contents_size += first.content.total_contents_size;
            total_pages_fetched += kind_total_pages.max(1);
            refreshed = merge_refresh_level(refreshed, first.refreshed);

            for item in first.content.list {
                push_unique(&mut seen, &mut all_items, item);
            }

            for page in 2..=kind_total_pages {
                on_progress(kind, page, Some(kind_total_pages));
                let page_u32 = u32::try_from(page).context("Page number exceeded u32::MAX")?;
                let next = self
                    .fetch_library_page(auth_path, kind, limit, order, page_u32)
                    .await?;

                refreshed = merge_refresh_level(refreshed, next.refreshed);

                if next.content.list.is_empty() {
                    break;
                }

                for item in next.content.list {
                    push_unique(&mut seen, &mut all_items, item);
                }
            }
        }

        Ok(DigApiResult {
            content: PurchaseListContent {
                list: all_items,
                total_contents_size,
                total_page: total_pages_fetched,
            },
            refreshed,
        })
    }

    pub(crate) async fn get_purchase_detail_by_kind(
        &self,
        auth_path: &Path,
        content_id: &str,
        kind: ContentKind,
    ) -> Result<ResolvedPurchaseDetail> {
        self.fetch_detail_inner(auth_path, content_id, kind)
            .await
            .map_err(AuthenticatedRequestError::into_anyhow)
    }

    pub async fn get_purchase_detail(
        &self,
        auth_path: &Path,
        content_id: &str,
        filter: ContentFilter,
    ) -> Result<ResolvedPurchaseDetail> {
        match filter {
            ContentFilter::Vr => {
                self.get_purchase_detail_by_kind(auth_path, content_id, ContentKind::Vr)
                    .await
            }
            ContentFilter::TwoD => {
                self.get_purchase_detail_by_kind(auth_path, content_id, ContentKind::TwoD)
                    .await
            }
            ContentFilter::All => {
                match self
                    .fetch_detail_inner(auth_path, content_id, ContentKind::Vr)
                    .await
                {
                    Ok(res) => Ok(res),
                    Err(AuthenticatedRequestError::AuthOrSession(err))
                    | Err(AuthenticatedRequestError::Other(err)) => Err(err),
                    Err(AuthenticatedRequestError::ApiError(vr_err)) => {
                        match self
                            .fetch_detail_inner(auth_path, content_id, ContentKind::TwoD)
                            .await
                        {
                            Ok(res) => Ok(res),
                            Err(AuthenticatedRequestError::AuthOrSession(auth_err)) => {
                                Err(auth_err)
                            }
                            Err(two_d_err) => bail!(
                                "Could not fetch details for '{content_id}' as VR ({vr_err:#}) or 2D ({:#})",
                                two_d_err.into_anyhow()
                            ),
                        }
                    }
                }
            }
        }
    }

    async fn fetch_detail_inner(
        &self,
        auth_path: &Path,
        content_id: &str,
        kind: ContentKind,
    ) -> std::result::Result<ResolvedPurchaseDetail, AuthenticatedRequestError> {
        let query = DetailQuery {
            content_id,
            is_scheme: match kind {
                ContentKind::Vr => Some("False"),
                ContentKind::TwoD => None,
            },
        };
        let res: DigApiResult<PurchaseDetailContent> = self
            .get_authenticated_json(auth_path, kind.detail_endpoint(), &query)
            .await?;

        Ok(ResolvedPurchaseDetail {
            kind,
            detail: res.content,
            refreshed: res.refreshed,
        })
    }

    async fn get_authenticated_json<Q, T>(
        &self,
        auth_path: &Path,
        endpoint: &str,
        query: &Q,
    ) -> std::result::Result<DigApiResult<T>, AuthenticatedRequestError>
    where
        Q: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        let (content, refreshed) =
            with_auth_retry(&self.auth_client, auth_path, |session| async move {
                self.fetch_json_once(&session, endpoint, query).await
            })
            .await
            .map_err(|err| match err {
                DigApiCallError::ApiStatus {
                    status_code,
                    detail,
                } => {
                    let err = match status_code {
                        Some(code) => {
                            anyhow::anyhow!(
                                "DMM endpoint {endpoint} returned HTTP {code}: {detail}"
                            )
                        }
                        None => anyhow::anyhow!("DMM API error on {endpoint}: {detail}"),
                    };
                    AuthenticatedRequestError::ApiError(err)
                }
                DigApiCallError::Other(err) => AuthenticatedRequestError::Other(err),
                DigApiCallError::AuthOrSession(err) => {
                    AuthenticatedRequestError::AuthOrSession(err)
                }
                DigApiCallError::AuthRejected(reason) => {
                    AuthenticatedRequestError::AuthOrSession(anyhow::anyhow!(reason))
                }
            })?;

        Ok(DigApiResult { content, refreshed })
    }

    async fn fetch_json_once<Q, T>(
        &self,
        session: &AuthSession,
        endpoint: &str,
        query: &Q,
    ) -> std::result::Result<T, DigApiCallError>
    where
        Q: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        let url = format!("{}{}", self.base_url, endpoint);

        let response = self
            .http
            .get(&url)
            .header("x-authorization", session.bearer_header())
            .header("x-exploit-id", session.exploit_id_header())
            .query(query)
            .send()
            .await
            .with_context(|| format!("HTTP request to DMM endpoint {endpoint} failed"))
            .map_err(DigApiCallError::Other)?;

        let status = response.status();
        let raw_text = response
            .text()
            .await
            .with_context(|| format!("Failed to read response body from DMM endpoint {endpoint}"))
            .map_err(DigApiCallError::Other)?;

        if status == StatusCode::UNAUTHORIZED {
            return Err(DigApiCallError::AuthRejected(format_http_error(
                status, &raw_text,
            )));
        }

        if !status.is_success() {
            return Err(digapi_non_success(status, &raw_text));
        }

        let envelope: RawDigApiEnvelope = serde_json::from_str(&raw_text)
            .with_context(|| format!("Failed to parse DMM response from {endpoint}: {raw_text}"))
            .map_err(DigApiCallError::Other)?;

        if envelope.status.code != 0 {
            return Err(digapi_code_error(&envelope.status));
        }

        let content_value = envelope
            .content
            .with_context(|| {
                format!("DMM response from {endpoint} had status.code=0 but missing content")
            })
            .map_err(DigApiCallError::Other)?;

        serde_json::from_value(content_value)
            .with_context(|| format!("Failed to decode DMM content from {endpoint}"))
            .map_err(DigApiCallError::Other)
    }
}

pub(crate) enum QualityChoice<Q> {
    Highest,
    Lowest,
    Specific(Q),
}

pub(crate) fn parse_quality_choice<Q>(
    s: &str,
    specific: impl Fn(&str) -> Option<Q>,
    invalid: impl FnOnce() -> String,
) -> std::result::Result<QualityChoice<Q>, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "highest" | "max" | "best" => Ok(QualityChoice::Highest),
        "lowest" | "min" | "worst" => Ok(QualityChoice::Lowest),
        other => specific(other)
            .map(QualityChoice::Specific)
            .ok_or_else(invalid),
    }
}

pub(crate) fn resolve_quality<T, Q>(
    content_id: &str,
    items: &[T],
    quality_of: impl Fn(&T) -> Q,
    choice: QualityChoice<Q>,
    kind: &str,
    name: &str,
    as_str: impl Fn(Q) -> &'static str,
) -> Result<Q>
where
    Q: Copy + PartialEq + fmt::Display,
{
    if items.is_empty() {
        bail!("No {kind} qualities are available for '{content_id}'");
    }

    match choice {
        QualityChoice::Highest => Ok(quality_of(&items[0])),
        QualityChoice::Lowest => Ok(quality_of(&items[items.len() - 1])),
        QualityChoice::Specific(requested) => {
            if items.iter().any(|item| quality_of(item) == requested) {
                Ok(requested)
            } else {
                let choices = items
                    .iter()
                    .map(|item| as_str(quality_of(item)))
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "{name} '{requested}' is not available for '{content_id}' (available: {choices})"
                )
            }
        }
    }
}

pub(crate) fn merge_refresh_level(
    existing: Option<RefreshLevel>,
    latest: Option<RefreshLevel>,
) -> Option<RefreshLevel> {
    existing.max(latest)
}

pub(crate) fn digapi_http_client(
    context: &str,
    include_user_agent: bool,
) -> Result<reqwest::Client> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
    headers.insert("x-app-name", HeaderValue::from_static(APP_NAME));
    headers.insert("x-app-ver", HeaderValue::from_static(APP_VER));
    if include_user_agent {
        headers.insert(
            "x-user-agent",
            HeaderValue::from_static(crate::dmm::signing::X_USER_AGENT),
        );
    }
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, must-revalidate"),
    );
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(EXPIRES, HeaderValue::from_static("0"));
    headers.insert("X-Unity-Version", HeaderValue::from_static(UNITY_VERSION));

    reqwest::Client::builder()
        .user_agent(UNITY_USER_AGENT)
        .default_headers(headers)
        .build()
        .with_context(|| format!("Failed to initialize {context} HTTP client"))
}

fn push_unique(seen: &mut HashSet<String>, items: &mut Vec<PurchaseItem>, item: PurchaseItem) {
    if seen.insert(item.content_id.clone()) {
        items.push(item);
    }
}

pub(crate) async fn with_auth_retry<T, F, Fut>(
    auth_client: &DmmAuthClient,
    auth_path: &Path,
    mut op: F,
) -> std::result::Result<(T, Option<RefreshLevel>), DigApiCallError>
where
    F: FnMut(AuthSession) -> Fut,
    Fut: Future<Output = std::result::Result<T, DigApiCallError>>,
{
    let (mut session, mut refreshed_level) = auth_client
        .load_or_refresh_session(auth_path)
        .await
        .map_err(DigApiCallError::AuthOrSession)?;

    let mut full_refresh_done = matches!(refreshed_level, Some(RefreshLevel::Level1AndLevel2));
    let mut level2_refresh_done = refreshed_level.is_some();

    loop {
        match op(session.clone()).await {
            Ok(value) => return Ok((value, refreshed_level)),
            Err(DigApiCallError::AuthRejected(api_reason)) => {
                if full_refresh_done {
                    return Err(DigApiCallError::AuthOrSession(anyhow::anyhow!(
                        "Refreshed DMM tokens successfully, but DMM still rejected the credentials ({api_reason}). Please log in again via 'Auth -> Login' or 'fanzadl auth login'."
                    )));
                }

                let outcome = auth_client
                    .refresh_session(&session, !level2_refresh_done)
                    .await
                    .map_err(|refresh_err| {
                        DigApiCallError::AuthOrSession(anyhow::anyhow!(
                            "DMM rejected the saved credentials ({api_reason}) and automatic token refresh failed: {refresh_err:#}"
                        ))
                    })?;

                auth::save_session(auth_path, &outcome.session)
                    .map_err(DigApiCallError::AuthOrSession)?;
                session = outcome.session;
                refreshed_level = Some(outcome.level);
                level2_refresh_done = true;
                if outcome.level == RefreshLevel::Level1AndLevel2 {
                    full_refresh_done = true;
                }
            }
            Err(err) => return Err(err),
        }
    }
}

pub(crate) fn digapi_non_success(status: StatusCode, raw_text: &str) -> DigApiCallError {
    #[derive(Deserialize)]
    struct StatusEnvelope {
        status: DigApiStatus,
    }

    if let Ok(envelope) = serde_json::from_str::<StatusEnvelope>(raw_text) {
        if is_auth_status_error(&envelope.status) {
            return DigApiCallError::AuthRejected(format_digapi_status(
                Some(status),
                &envelope.status,
            ));
        }
        return DigApiCallError::ApiStatus {
            status_code: Some(status),
            detail: format_digapi_status(None, &envelope.status),
        };
    }
    DigApiCallError::ApiStatus {
        status_code: Some(status),
        detail: raw_text.trim().to_string(),
    }
}

pub(crate) fn digapi_code_error(status: &DigApiStatus) -> DigApiCallError {
    let formatted = format_digapi_status(None, status);
    if is_auth_status_error(status) {
        return DigApiCallError::AuthRejected(formatted);
    }
    let hint = digapi_status_description(status.code)
        .map(|d| format!(" ({d})"))
        .unwrap_or_default();
    DigApiCallError::ApiStatus {
        status_code: None,
        detail: format!("{formatted}{hint}"),
    }
}

pub(crate) fn digapi_status_description(code: i64) -> Option<&'static str> {
    match code {
        400 => Some("invalid request signature or malformed request"),
        401 => Some("unauthorized / expired access token"),
        500 => Some("invalid parameter"),
        600 => Some("not purchased or no access to this content"),
        700 => Some("requested quality or delivery pattern is not available for this content"),
        _ => None,
    }
}

pub(crate) fn is_auth_status_error(status: &DigApiStatus) -> bool {
    status.code == 401
        || status.message.as_deref().is_some_and(|msg| {
            let lower = msg.to_ascii_lowercase();
            ["unauthorized", "invalid token", "expired token", "auth"]
                .iter()
                .any(|pattern| lower.contains(pattern))
        })
}

fn format_http_error(status: StatusCode, raw_text: &str) -> String {
    if let Ok(envelope) = serde_json::from_str::<RawDigApiEnvelope>(raw_text) {
        return format_digapi_status(Some(status), &envelope.status);
    }
    let snippet = raw_text.trim();
    if snippet.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {snippet}")
    }
}

pub(crate) fn format_digapi_status(
    http_status: Option<StatusCode>,
    status: &DigApiStatus,
) -> String {
    let prefix = http_status
        .map(|hs| format!("HTTP {hs}, "))
        .unwrap_or_default();
    let message = status
        .message
        .as_deref()
        .filter(|msg| !msg.is_empty())
        .map(|msg| format!(": {msg}"))
        .unwrap_or_default();
    format!("{prefix}status.code={}{message}", status.code)
}

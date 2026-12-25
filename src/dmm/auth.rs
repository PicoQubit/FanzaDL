use std::fmt;
use std::future::Future;
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use jwt_compact::{Claims, UntrustedToken};
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::auth::{self, AuthSession, IssuedSessionId};

pub(crate) const DEFAULT_TOKEN_URL: &str = "https://gw.dmmapis.com/connect/v1/token";
pub(crate) const DEFAULT_ISSUE_SESSION_URL: &str =
    "https://gw.dmmapis.com/connect/v1/issueSessionId";
pub(crate) const DEFAULT_CLIENT_ID: &str = "xXGijBA7CVrsDZ5URBNKRVlHt2BqD5Ssyw3k0";
pub(crate) const DEFAULT_CLIENT_SECRET: &str = "2FodTMUNOdzoNixyAojmwnDqICgNka83";

pub(crate) const UNITY_USER_AGENT: &str =
    "UnityPlayer/2021.3.26f1 (UnityWebRequest/1.0, libcurl/7.84.0-DEV)";
pub(crate) const UNITY_VERSION: &str = "2021.3.26f1";

#[derive(Debug, Clone, Deserialize)]
struct ApiHeader {
    response_id: String,
    result_code: String,
}

#[derive(Debug, Deserialize)]
struct RawApiEnvelope {
    header: ApiHeader,
    body: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct PasswordTokenBody {
    access_token: String,
    #[serde(with = "chrono::serde::ts_seconds")]
    expires_in: DateTime<Utc>,
    id_token: String,
    refresh_token: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RefreshTokenBody {
    access_token: String,
    #[serde(with = "chrono::serde::ts_seconds")]
    expires_in: DateTime<Utc>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ExchangeTokenBody {
    access_token: String,
    #[serde(with = "chrono::serde::ts_seconds")]
    expires_in: DateTime<Utc>,
    scope: String,
    token_type: String,
}

#[derive(Debug, Clone, Deserialize)]
struct IssueSessionIdBody {
    unique_id: String,
    secure_id: String,
}

#[derive(Debug, Clone, Deserialize)]
struct DmmIdTokenClaims {
    user_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RefreshLevel {
    Level2ExchangeOnly,

    Level1AndLevel2,
}

#[derive(Debug, Clone)]
pub struct RefreshOutcome {
    pub session: AuthSession,
    pub level: RefreshLevel,
}

pub enum SessionIdCall<T> {
    Ok(T),

    SessionExpired(String),
}

enum IssueSessionError {
    TokenRejected(String),
    Other(anyhow::Error),
}

#[derive(Serialize)]
struct PasswordGrantForm<'a> {
    grant_type: &'static str,
    email: &'a str,
    password: &'a str,
}

#[derive(Serialize)]
struct RefreshGrantForm<'a> {
    grant_type: &'static str,
    refresh_token: &'a str,
}

#[derive(Serialize)]
struct ExchangeTokenForm<'a> {
    grant_type: &'static str,
    access_token: &'a str,
}

#[derive(Serialize)]
struct IssueSessionForm<'a> {
    user_id: &'a str,
}

struct GatewayLabels<'a> {
    returned: &'a str,
    failed: &'a str,
    api_error: &'a str,
    parse_context: String,
    missing_body: &'a str,
    decode_context: &'a str,
    classify_token_error: bool,
}

enum GatewayReply<T> {
    Body(T),
    TokenRejected(String),
    Failed(anyhow::Error),
}

fn decode_gateway<T>(
    status: StatusCode,
    raw_text: &str,
    labels: &GatewayLabels<'_>,
) -> GatewayReply<T>
where
    T: DeserializeOwned,
{
    if !status.is_success() {
        if let Ok(envelope) = serde_json::from_str::<RawApiEnvelope>(raw_text) {
            let detail = format!(
                "HTTP {status} (result_code={}, response_id={}): {}",
                envelope.header.result_code,
                envelope.header.response_id,
                format_optional_body(&envelope.body),
            );
            if labels.classify_token_error && is_gateway_token_error(&envelope.body) {
                return GatewayReply::TokenRejected(detail);
            }
            return GatewayReply::Failed(anyhow::anyhow!("{}{detail}", labels.failed));
        }
        return GatewayReply::Failed(anyhow::anyhow!(
            "{} HTTP {status}: {raw_text}",
            labels.returned
        ));
    }

    let envelope: RawApiEnvelope = match serde_json::from_str(raw_text) {
        Ok(envelope) => envelope,
        Err(err) => {
            return GatewayReply::Failed(
                anyhow::Error::new(err).context(labels.parse_context.clone()),
            );
        }
    };

    if envelope.header.result_code != "0" {
        let detail = format!(
            "result_code={}, response_id={}: {}",
            envelope.header.result_code,
            envelope.header.response_id,
            format_optional_body(&envelope.body),
        );
        if labels.classify_token_error && is_gateway_token_error(&envelope.body) {
            return GatewayReply::TokenRejected(detail);
        }
        return GatewayReply::Failed(anyhow::anyhow!("{}({detail})", labels.api_error));
    }

    let Some(body_value) = envelope.body else {
        return GatewayReply::Failed(anyhow::anyhow!(labels.missing_body.to_owned()));
    };
    match serde_json::from_value(body_value) {
        Ok(parsed) => GatewayReply::Body(parsed),
        Err(err) => {
            GatewayReply::Failed(anyhow::Error::new(err).context(labels.decode_context.to_owned()))
        }
    }
}

#[derive(Clone)]
pub struct DmmAuthClient {
    http: reqwest::Client,
    token_url: String,
    issue_session_url: String,
    client_id: String,
    client_secret: String,
}

impl fmt::Debug for DmmAuthClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmmAuthClient")
            .field("http", &self.http)
            .field("token_url", &self.token_url)
            .field("issue_session_url", &self.issue_session_url)
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .finish()
    }
}

impl DmmAuthClient {
    pub fn new() -> Result<Self> {
        Self::with_config(
            DEFAULT_TOKEN_URL.to_string(),
            DEFAULT_CLIENT_ID.to_string(),
            DEFAULT_CLIENT_SECRET.to_string(),
        )
    }

    pub(crate) fn with_config(
        token_url: String,
        client_id: String,
        client_secret: String,
    ) -> Result<Self> {
        let issue_session_url = token_url
            .strip_suffix("/connect/v1/token")
            .map(|prefix| format!("{prefix}/connect/v1/issueSessionId"))
            .unwrap_or_else(|| DEFAULT_ISSUE_SESSION_URL.to_string());
        Self::with_urls(token_url, issue_session_url, client_id, client_secret)
    }

    pub(crate) fn with_urls(
        token_url: String,
        issue_session_url: String,
        client_id: String,
        client_secret: String,
    ) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
        headers.insert("X-Unity-Version", HeaderValue::from_static(UNITY_VERSION));

        let http = reqwest::Client::builder()
            .user_agent(UNITY_USER_AGENT)
            .default_headers(headers)
            .build()
            .context("Failed to initialize HTTP client")?;

        Ok(Self {
            http,
            token_url,
            issue_session_url,
            client_id,
            client_secret,
        })
    }

    async fn password_login(&self, email: &str, password: &str) -> Result<PasswordTokenBody> {
        let form = PasswordGrantForm {
            grant_type: "password",
            email,
            password,
        };
        self.post_token_form(&form).await
    }

    async fn refresh_base_token(&self, refresh_token: &str) -> Result<RefreshTokenBody> {
        let form = RefreshGrantForm {
            grant_type: "refresh_token",
            refresh_token,
        };
        self.post_token_form(&form).await
    }

    async fn exchange_token(&self, access_token: &str) -> Result<ExchangeTokenBody> {
        let form = ExchangeTokenForm {
            grant_type: "exchange_token",
            access_token,
        };
        self.post_token_form(&form).await
    }

    async fn issue_session_id(&self, access_token: &str, user_id: &str) -> Result<IssuedSessionId> {
        self.issue_session_id_once(access_token, user_id)
            .await
            .map_err(|e| match e {
                IssueSessionError::TokenRejected(msg) => anyhow::anyhow!(msg),
                IssueSessionError::Other(err) => err,
            })
    }

    pub async fn login(&self, email: &str, password: &str) -> Result<AuthSession> {
        let step1 = self
            .password_login(email, password)
            .await
            .context("Step 1 (password login) failed")?;

        let claims = decode_id_token(&step1.id_token)
            .context("Failed to decode id_token from login response")?;

        let step2 = self
            .exchange_token(&step1.access_token)
            .await
            .context("Step 2 (token exchange) failed")?;

        let session_id = self
            .issue_session_id(&step2.access_token, &claims.custom.user_id)
            .await
            .context("Step 3 (issueSessionId) failed")?;

        Ok(AuthSession {
            email: email.to_string(),
            user_id: claims.custom.user_id,
            access_token: step2.access_token,
            token_type: step2.token_type,
            scope: step2.scope,
            expires_at: step2.expires_in,
            base_access_token: Some(step1.access_token),
            base_expires_at: Some(step1.expires_in),
            refresh_token: step1.refresh_token,
            id_token: step1.id_token,
            session_id: Some(session_id),
        })
    }

    async fn level2_exchange(
        &self,
        current: &AuthSession,
        allow_level2_only: bool,
    ) -> Option<Result<RefreshOutcome>> {
        if !allow_level2_only || !current.has_usable_base_token() {
            return None;
        }
        let base_token = current.base_access_token.as_deref()?;
        Some(match self.exchange_token(base_token).await {
            Ok(exchanged) => {
                let mut updated = current.clone();
                apply_exchange(&mut updated, exchanged);
                Ok(RefreshOutcome {
                    session: updated,
                    level: RefreshLevel::Level2ExchangeOnly,
                })
            }
            Err(err) => Err(err),
        })
    }

    pub async fn refresh_session(
        &self,
        current: &AuthSession,
        allow_level2_only: bool,
    ) -> Result<RefreshOutcome> {
        let mut level2_fallback_err: Option<anyhow::Error> = None;

        if let Some(result) = self.level2_exchange(current, allow_level2_only).await {
            match result {
                Ok(outcome) => return Ok(outcome),
                Err(err) => level2_fallback_err = Some(err),
            }
        }

        if current.refresh_token.trim().is_empty() {
            if let Some(l2_err) = level2_fallback_err {
                bail!(
                    "Unable to refresh credentials: Level 2 token exchange failed ({l2_err:#}) and no refresh_token is stored. Please log in again."
                );
            }
            bail!(
                "Unable to refresh credentials: no refresh_token is stored in auth.json. Please log in again."
            );
        }

        let refreshed_base = match self.refresh_base_token(&current.refresh_token).await {
            Ok(body) => body,
            Err(l1_err) => {
                if let Some(l2_err) = level2_fallback_err {
                    bail!(
                        "Unable to refresh credentials at either level: Level 2 exchange failed ({l2_err:#}); Level 1 refresh_token failed ({l1_err:#}). Please log in again."
                    );
                }
                bail!(
                    "Unable to refresh credentials: Level 1 refresh_token request failed ({l1_err:#}). Please log in again."
                );
            }
        };

        let exchanged = self
            .exchange_token(&refreshed_base.access_token)
            .await
            .context(
                "Level 1 refresh_token succeeded, but Level 2 exchange_token failed. Please log in again",
            )?;

        let mut updated = current.clone();
        apply_refreshed_base(&mut updated, refreshed_base)?;
        apply_exchange(&mut updated, exchanged);

        Ok(RefreshOutcome {
            session: updated,
            level: RefreshLevel::Level1AndLevel2,
        })
    }

    fn load_required(auth_path: &Path) -> Result<AuthSession> {
        auth::load_session(auth_path)?.with_context(|| {
            format!(
                "Not logged in (no credentials found at {}). Run 'Auth -> Login' or 'fanzadl auth login' first.",
                auth_path.display()
            )
        })
    }

    pub async fn load_or_refresh_session(
        &self,
        auth_path: &Path,
    ) -> Result<(AuthSession, Option<RefreshLevel>)> {
        let session = Self::load_required(auth_path)?;

        if !session.needs_refresh() {
            return Ok((session, None));
        }

        let outcome = self.refresh_session(&session, true).await?;
        auth::save_session(auth_path, &outcome.session)?;
        Ok((outcome.session, Some(outcome.level)))
    }

    pub async fn force_refresh_session(&self, auth_path: &Path) -> Result<RefreshOutcome> {
        let session = Self::load_required(auth_path)?;

        let mut outcome = self.refresh_session(&session, false).await?;
        let issued = self
            .issue_session_id(&outcome.session.access_token, &outcome.session.user_id)
            .await
            .context("Tokens refreshed, but re-issuing session ID failed")?;
        outcome.session.session_id = Some(issued);

        auth::save_session(auth_path, &outcome.session)?;
        Ok(outcome)
    }

    pub async fn ensure_session_id(
        &self,
        auth_path: &Path,
    ) -> Result<(AuthSession, IssuedSessionId, Option<RefreshLevel>)> {
        let (session, refreshed) = self.load_or_refresh_session(auth_path).await?;
        if refreshed.is_none()
            && let Some(existing) = session.session_id.clone()
        {
            return Ok((session, existing, None));
        }
        self.issue_and_persist_session_id(auth_path, session, refreshed)
            .await
    }

    pub async fn refresh_session_id(
        &self,
        auth_path: &Path,
    ) -> Result<(AuthSession, IssuedSessionId, Option<RefreshLevel>)> {
        let (session, refreshed) = self.load_or_refresh_session(auth_path).await?;
        self.issue_and_persist_session_id(auth_path, session, refreshed)
            .await
    }

    pub async fn with_session_id<T, F, Fut>(&self, auth_path: &Path, mut op: F) -> Result<T>
    where
        F: FnMut(AuthSession, IssuedSessionId) -> Fut,
        Fut: Future<Output = Result<SessionIdCall<T>>>,
    {
        let (mut session, mut sid, _) = self.ensure_session_id(auth_path).await?;
        let mut first_reason: Option<String> = None;
        loop {
            match op(session.clone(), sid.clone()).await? {
                SessionIdCall::Ok(val) => return Ok(val),
                SessionIdCall::SessionExpired(reason) => {
                    if first_reason.take().is_some() {
                        bail!(
                            "Re-issued DMM session ID, but the endpoint still rejected it ({reason}). Please log in again via 'Auth -> Login' or 'fanzadl auth login'."
                        );
                    }
                    let refreshed = self.refresh_session_id(auth_path).await.with_context(|| {
                        format!(
                            "Downstream endpoint rejected session ID ({reason}) and re-issuing session ID failed"
                        )
                    })?;
                    first_reason = Some(reason);
                    session = refreshed.0;
                    sid = refreshed.1;
                }
            }
        }
    }

    async fn issue_and_persist_session_id(
        &self,
        auth_path: &Path,
        mut session: AuthSession,
        mut refreshed_level: Option<RefreshLevel>,
    ) -> Result<(AuthSession, IssuedSessionId, Option<RefreshLevel>)> {
        let mut full_refresh_done = matches!(refreshed_level, Some(RefreshLevel::Level1AndLevel2));
        let mut level2_refresh_done = refreshed_level.is_some();

        loop {
            match self
                .issue_session_id_once(&session.access_token, &session.user_id)
                .await
            {
                Ok(issued) => {
                    session.session_id = Some(issued.clone());
                    auth::save_session(auth_path, &session)?;
                    return Ok((session, issued, refreshed_level));
                }
                Err(IssueSessionError::Other(err)) => return Err(err),
                Err(IssueSessionError::TokenRejected(reason)) => {
                    if full_refresh_done {
                        bail!(
                            "Refreshed DMM tokens successfully, but /connect/v1/issueSessionId still rejected the credentials ({reason}). Please log in again."
                        );
                    }

                    let allow_level2_only = !level2_refresh_done;
                    let outcome = match self.refresh_session(&session, allow_level2_only).await {
                        Ok(outcome) => outcome,
                        Err(refresh_err) => bail!(
                            "DMM issueSessionId rejected the saved token ({reason}) and automatic token refresh failed: {refresh_err:#}"
                        ),
                    };

                    auth::save_session(auth_path, &outcome.session)?;
                    session = outcome.session;
                    refreshed_level = Some(outcome.level);
                    level2_refresh_done = true;
                    if outcome.level == RefreshLevel::Level1AndLevel2 {
                        full_refresh_done = true;
                    }
                }
            }
        }
    }

    async fn issue_session_id_once(
        &self,
        access_token: &str,
        user_id: &str,
    ) -> std::result::Result<IssuedSessionId, IssueSessionError> {
        let form = IssueSessionForm { user_id };
        let response = self
            .http
            .post(&self.issue_session_url)
            .bearer_auth(access_token)
            .form(&form)
            .send()
            .await
            .context("HTTP request to DMM issueSessionId endpoint failed")
            .map_err(IssueSessionError::Other)?;

        let status = response.status();
        let raw_text = response
            .text()
            .await
            .context("Failed to read response body from DMM issueSessionId endpoint")
            .map_err(IssueSessionError::Other)?;

        if status == StatusCode::UNAUTHORIZED {
            return Err(IssueSessionError::TokenRejected(format!(
                "HTTP {status}: {}",
                raw_text.trim()
            )));
        }

        let labels = GatewayLabels {
            returned: "DMM issueSessionId returned",
            failed: "DMM issueSessionId failed: ",
            api_error: "DMM issueSessionId API error ",
            parse_context: format!("Failed to parse DMM issueSessionId envelope: {raw_text}"),
            missing_body: "DMM issueSessionId response had result_code=0 but no body",
            decode_context: "Failed to decode DMM issueSessionId response body",
            classify_token_error: true,
        };
        let parsed: IssueSessionIdBody = match decode_gateway(status, &raw_text, &labels) {
            GatewayReply::Body(body) => body,
            GatewayReply::TokenRejected(detail) => {
                return Err(IssueSessionError::TokenRejected(detail));
            }
            GatewayReply::Failed(err) => return Err(IssueSessionError::Other(err)),
        };

        Ok(IssuedSessionId {
            unique_id: parsed.unique_id,
            secure_id: parsed.secure_id,
            issued_at: Utc::now(),
        })
    }

    async fn post_token_form<F, T>(&self, form: &F) -> Result<T>
    where
        F: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        let response = self
            .http
            .post(&self.token_url)
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .form(form)
            .send()
            .await
            .context("HTTP request to DMM token endpoint failed")?;

        let status = response.status();
        let raw_text = response
            .text()
            .await
            .context("Failed to read response body from DMM token endpoint")?;

        let labels = GatewayLabels {
            returned: "DMM token endpoint returned",
            failed: "DMM token endpoint returned ",
            api_error: "DMM API error ",
            parse_context: format!("Failed to parse DMM token envelope: {raw_text}"),
            missing_body: "DMM token response had result_code=0 but no body",
            decode_context: "Failed to decode DMM token response body",
            classify_token_error: false,
        };
        match decode_gateway(status, &raw_text, &labels) {
            GatewayReply::Body(body) => Ok(body),
            GatewayReply::TokenRejected(detail) => Err(anyhow::anyhow!(detail)),
            GatewayReply::Failed(err) => Err(err),
        }
    }
}

fn apply_refreshed_base(session: &mut AuthSession, refreshed: RefreshTokenBody) -> Result<()> {
    session.base_access_token = Some(refreshed.access_token);
    session.base_expires_at = Some(refreshed.expires_in);
    if let Some(new_rt) = refreshed.refresh_token
        && !new_rt.trim().is_empty()
    {
        session.refresh_token = new_rt;
    }
    if let Some(new_id_token) = refreshed.id_token
        && !new_id_token.trim().is_empty()
    {
        let claims = decode_id_token(&new_id_token)
            .context("Failed to decode id_token returned by refresh_token")?;
        session.user_id = claims.custom.user_id;
        session.id_token = new_id_token;
    }
    Ok(())
}

fn apply_exchange(session: &mut AuthSession, exchanged: ExchangeTokenBody) {
    session.access_token = exchanged.access_token;
    session.expires_at = exchanged.expires_in;
    session.scope = exchanged.scope;
    session.token_type = exchanged.token_type;
}

fn decode_id_token(id_token: &str) -> Result<Claims<DmmIdTokenClaims>> {
    let untrusted = UntrustedToken::new(id_token).context("Malformed JWT in id_token")?;
    untrusted
        .deserialize_claims_unchecked::<DmmIdTokenClaims>()
        .context("Failed to deserialize id_token claims")
}

fn is_gateway_token_error(body: &Option<serde_json::Value>) -> bool {
    let Some(val) = body else {
        return false;
    };
    if val.get("code").and_then(|v| v.as_str()) == Some("E210009") {
        return true;
    }
    if val
        .get("validation_errors")
        .and_then(|v| v.as_array())
        .is_some_and(|errors| {
            errors
                .iter()
                .any(|e| e.get("key").and_then(|k| k.as_str()) == Some("access_token"))
        })
    {
        return true;
    }
    if let Some(reason) = val.get("reason").and_then(|v| v.as_str()) {
        let lower = reason.to_ascii_lowercase();
        if lower.contains("access_token")
            || lower.contains("token")
            || reason.contains("アクセストークン")
        {
            return true;
        }
    }
    false
}

fn format_optional_body(body: &Option<serde_json::Value>) -> String {
    match body {
        Some(value) => value.to_string(),
        None => "<empty body>".to_string(),
    }
}

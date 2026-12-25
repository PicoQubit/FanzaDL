use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IssuedSessionId {
    pub unique_id: String,
    pub secure_id: String,
    pub issued_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthSession {
    pub email: String,
    pub user_id: String,

    pub access_token: String,
    pub token_type: String,
    pub scope: String,
    pub expires_at: DateTime<Utc>,

    #[serde(default)]
    pub base_access_token: Option<String>,

    #[serde(default)]
    pub base_expires_at: Option<DateTime<Utc>>,

    pub refresh_token: String,

    pub id_token: String,

    #[serde(default)]
    pub session_id: Option<IssuedSessionId>,
}

impl AuthSession {
    const EXPIRY_SKEW: TimeDelta = TimeDelta::seconds(60);

    pub fn is_expired(&self) -> bool {
        Utc::now() >= self.expires_at
    }

    pub fn needs_refresh(&self) -> bool {
        Utc::now() + Self::EXPIRY_SKEW >= self.expires_at
    }

    pub fn has_usable_base_token(&self) -> bool {
        matches!(
            (&self.base_access_token, self.base_expires_at),
            (Some(token), Some(exp)) if !token.is_empty() && Utc::now() + Self::EXPIRY_SKEW < exp
        )
    }

    pub fn bearer_header(&self) -> String {
        format!("Bearer {}", self.access_token)
    }

    pub fn exploit_id_header(&self) -> String {
        format!("uid:{}", self.user_id)
    }
}

pub fn save_session(auth_path: &Path, session: &AuthSession) -> Result<PathBuf> {
    if let Some(parent) = auth_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "Failed to create application data directory: {}",
                parent.display()
            )
        })?;
    }

    let json = serde_json::to_string_pretty(session).context("Failed to serialize auth session")?;

    let mut file = create_private_file(auth_path)
        .with_context(|| format!("Failed to open {} for writing", auth_path.display()))?;
    writeln!(file, "{json}")
        .with_context(|| format!("Failed to write auth session to {}", auth_path.display()))?;

    Ok(auth_path.to_path_buf())
}

pub fn load_session(auth_path: &Path) -> Result<Option<AuthSession>> {
    let contents = match fs::read_to_string(auth_path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to read {}", auth_path.display()));
        }
    };
    let session: AuthSession = serde_json::from_str(&contents)
        .with_context(|| format!("Failed to parse {}", auth_path.display()))?;
    Ok(Some(session))
}

pub fn delete_session(auth_path: &Path) -> Result<bool> {
    match fs::remove_file(auth_path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("Failed to remove {}", auth_path.display())),
    }
}

fn create_private_file(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    opts.open(path)
}

use std::fmt;

use anyhow::Result;
use inquire::validator::Validation;
use inquire::{InquireError, Password, PasswordDisplayMode, Select, Text};

use crate::app::AppContext;
use crate::auth::{self, AuthSession};
use crate::cli::{make_spinner, print_auth_info};
use crate::dmm::auth::DmmAuthClient;
use crate::tui::NavAction;
use crate::tui::common::spawn_prompt;

#[derive(Debug, Clone, Copy)]
enum AuthChoice {
    Login,
    Info,
    Refresh,
    Logout,
    Back,
}

impl fmt::Display for AuthChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Login => write!(f, "Login       — Sign in with DMM email & password"),
            Self::Info => write!(f, "Info        — Show current session details"),
            Self::Refresh => write!(f, "Refresh     — Force a new session token"),
            Self::Logout => write!(f, "Logout      — Remove saved session"),
            Self::Back => write!(f, "← Back"),
        }
    }
}

pub(crate) async fn menu(ctx: &AppContext) -> Result<NavAction> {
    let auth_path = ctx.auth_file_path();
    let current = match auth::load_session(&auth_path) {
        Ok(session) => session,
        Err(err) => {
            eprintln!("Warning: could not read saved session ({err:#}).\n");
            None
        }
    };

    let title = match &current {
        Some(session) if session.is_expired() => {
            format!("Auth ({} — session expired)", session.email)
        }
        Some(session) => format!("Auth (logged in as {})", session.email),
        None => "Auth (not logged in)".to_string(),
    };

    let res = tokio::task::spawn_blocking(move || {
        let options = vec![
            AuthChoice::Login,
            AuthChoice::Info,
            AuthChoice::Refresh,
            AuthChoice::Logout,
            AuthChoice::Back,
        ];
        Select::new(&title, options)
            .with_help_message("↑↓ to move, Enter to select, Esc to go back, Ctrl+C to quit")
            .prompt()
    })
    .await?;

    let choice = match res {
        Ok(choice) => choice,
        Err(InquireError::OperationCanceled) => return Ok(NavAction::Pop),
        Err(InquireError::OperationInterrupted) => return Ok(NavAction::Exit),
        Err(err) => return Err(err.into()),
    };

    match choice {
        AuthChoice::Login => handle_login(ctx, current.as_ref()).await,
        AuthChoice::Info => handle_info(ctx),
        AuthChoice::Refresh => handle_refresh(ctx).await,
        AuthChoice::Logout => handle_logout(ctx),
        AuthChoice::Back => Ok(NavAction::Pop),
    }
}

fn handle_info(ctx: &AppContext) -> Result<NavAction> {
    if let Err(err) = print_auth_info(&ctx.auth_file_path(), ctx.json_output()) {
        eprintln!("Could not read auth info: {err:#}");
    }
    println!();
    Ok(NavAction::Stay)
}

async fn handle_login(ctx: &AppContext, existing: Option<&AuthSession>) -> Result<NavAction> {
    let initial_email = existing.map(|s| s.email.clone());

    let email = match prompt_email(initial_email).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            println!("Login canceled.\n");
            return Ok(NavAction::Stay);
        }
        Err(InquireError::OperationInterrupted) => return Ok(NavAction::Exit),
        Err(err) => return Err(err.into()),
    };

    let password = match prompt_password().await {
        Ok(Some(p)) => p,
        Ok(None) => {
            println!("Login canceled.\n");
            return Ok(NavAction::Stay);
        }
        Err(InquireError::OperationInterrupted) => return Ok(NavAction::Exit),
        Err(err) => return Err(err.into()),
    };

    let client = DmmAuthClient::new()?;
    let spinner = make_spinner("Authenticating with DMM and exchanging session token...");
    let login_result = client.login(&email, &password).await;
    spinner.finish_and_clear();

    match login_result {
        Ok(session) => {
            let saved_path = auth::save_session(&ctx.auth_file_path(), &session)?;
            println!(
                "Logged in as '{}' (user_id: {}).",
                session.email, session.user_id
            );
            println!("Token expires: {}", session.expires_at.to_rfc3339());
            println!("Saved session to {}\n", saved_path.display());
        }
        Err(err) => {
            eprintln!("Login failed: {err:#}\n");
        }
    }

    Ok(NavAction::Stay)
}

async fn handle_refresh(ctx: &AppContext) -> Result<NavAction> {
    let auth_path = ctx.auth_file_path();
    let client = DmmAuthClient::new()?;
    let spinner = make_spinner("Forcing DMM token refresh (Level 1 + Level 2)...");
    let refresh_result = client.force_refresh_session(&auth_path).await;
    spinner.finish_and_clear();

    match refresh_result {
        Ok(outcome) => {
            let session = &outcome.session;
            println!(
                "Refreshed session for '{}' (user_id: {}).",
                session.email, session.user_id
            );
            println!("Session token expires: {}", session.expires_at.to_rfc3339());
            if let Some(base_exp) = session.base_expires_at {
                println!("Base token expires:    {}", base_exp.to_rfc3339());
            }
            println!("Updated {}\n", auth_path.display());
        }
        Err(err) => {
            eprintln!("Refresh failed: {err:#}\n");
        }
    }

    Ok(NavAction::Stay)
}

fn handle_logout(ctx: &AppContext) -> Result<NavAction> {
    let auth_path = ctx.auth_file_path();
    if auth::delete_session(&auth_path)? {
        println!("Logged out (removed {}).\n", auth_path.display());
    } else {
        println!("Already logged out.\n");
    }
    Ok(NavAction::Stay)
}

pub(crate) async fn prompt_email(
    initial: Option<String>,
) -> std::result::Result<Option<String>, InquireError> {
    spawn_prompt(move || {
        let mut prompt = Text::new("Email:").with_validator(|input: &str| {
            if input.trim().is_empty() {
                Ok(Validation::Invalid("Email cannot be empty.".into()))
            } else {
                Ok(Validation::Valid)
            }
        });

        if let Some(val) = initial.as_deref() {
            prompt = prompt.with_initial_value(val);
        }

        match prompt.prompt() {
            Ok(value) => Ok(Some(value.trim().to_string())),
            Err(InquireError::OperationCanceled) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await
}

pub(crate) async fn prompt_password() -> std::result::Result<Option<String>, InquireError> {
    spawn_prompt(|| {
        let prompt = Password::new("Password:")
            .with_display_mode(PasswordDisplayMode::Masked)
            .with_display_toggle_enabled()
            .without_confirmation()
            .with_validator(|input: &str| {
                if input.is_empty() {
                    Ok(Validation::Invalid("Password cannot be empty.".into()))
                } else {
                    Ok(Validation::Valid)
                }
            });

        match prompt.prompt() {
            Ok(value) => Ok(Some(value)),
            Err(InquireError::OperationCanceled) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await
}

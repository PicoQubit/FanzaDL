pub(crate) mod auth;
pub(crate) mod common;
pub(crate) mod download;
pub(crate) mod library;
pub(crate) mod stream;
pub(crate) mod web;

use std::fmt;

use anyhow::Result;
use inquire::{InquireError, Select};

use crate::app::AppContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Screen {
    Main,
    Library,
    Web,
    WebStream,
    WebDownload,
    Vr,
    Stream,
    Download,
    Auth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavAction {
    Push(Screen),
    Pop,
    Stay,
    Exit,
}

#[derive(Debug, Clone, Copy)]
enum MainChoice {
    Library,
    Web,
    Vr,
    Auth,
    Exit,
}

impl fmt::Display for MainChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Library => write!(f, "Library     — Browse purchased videos"),
            Self::Web => write!(f, "Web         — Web API (DASH streams & .mp4 downloads)"),
            Self::Vr => write!(f, "VR          — VR App Emulation (.wsdcf)"),
            Self::Auth => write!(f, "Auth        — Login or logout"),
            Self::Exit => write!(f, "Exit"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum VrChoice {
    Stream,
    Download,
    Back,
}

impl fmt::Display for VrChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stream => write!(
                f,
                "Stream      — Fetch stream links (VR + 2D, get or batch)"
            ),
            Self::Download => write!(
                f,
                "Download    — Download VR videos (.wsdcf → .mp4), inspect/decrypt"
            ),
            Self::Back => write!(f, "← Back"),
        }
    }
}

const HEADER: &str = r#"  _____                    ____  _
 |  ___|_ _ _ __  ______ _|  _ \| |
 | |_ / _` | '_ \|_  / _` | | | | |
 |  _| (_| | | | |/ / (_| | |_| | |___
 |_|  \__,_|_| |_/___\__,_|____/|_____|"#;

pub(crate) async fn run(ctx: &AppContext) -> Result<()> {
    println!("{HEADER}");
    println!("AppData: {}\n", ctx.data_dir().display());

    let mut stack = vec![Screen::Main];

    while let Some(&screen) = stack.last() {
        let action = match screen {
            Screen::Main => main_menu().await?,
            Screen::Library => library::menu(ctx).await?,
            Screen::Web => web::menu().await?,
            Screen::WebStream => web::stream::menu(ctx).await?,
            Screen::WebDownload => web::download::menu(ctx).await?,
            Screen::Vr => vr_menu().await?,
            Screen::Stream => stream::menu(ctx).await?,
            Screen::Download => download::menu(ctx).await?,
            Screen::Auth => auth::menu(ctx).await?,
        };

        match action {
            NavAction::Push(next) => stack.push(next),
            NavAction::Pop => {
                stack.pop();
            }
            NavAction::Stay => {}
            NavAction::Exit => break,
        }
    }

    Ok(())
}

async fn main_menu() -> Result<NavAction> {
    let res = tokio::task::spawn_blocking(|| {
        let options = vec![
            MainChoice::Library,
            MainChoice::Web,
            MainChoice::Vr,
            MainChoice::Auth,
            MainChoice::Exit,
        ];
        Select::new("Main Menu", options)
            .with_help_message("↑↓ to move, Enter to select, Esc/Ctrl+C to quit")
            .prompt()
    })
    .await?;

    let choice = match res {
        Ok(choice) => choice,
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => {
            return Ok(NavAction::Exit);
        }
        Err(err) => return Err(err.into()),
    };

    Ok(match choice {
        MainChoice::Library => NavAction::Push(Screen::Library),
        MainChoice::Web => NavAction::Push(Screen::Web),
        MainChoice::Vr => NavAction::Push(Screen::Vr),
        MainChoice::Auth => NavAction::Push(Screen::Auth),
        MainChoice::Exit => NavAction::Exit,
    })
}

async fn vr_menu() -> Result<NavAction> {
    let res = tokio::task::spawn_blocking(|| {
        let options = vec![VrChoice::Stream, VrChoice::Download, VrChoice::Back];
        Select::new("VR App Emulation (.wsdcf)", options)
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

    Ok(match choice {
        VrChoice::Stream => NavAction::Push(Screen::Stream),
        VrChoice::Download => NavAction::Push(Screen::Download),
        VrChoice::Back => NavAction::Pop,
    })
}

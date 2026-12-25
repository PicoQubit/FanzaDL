pub(crate) mod download;
pub(crate) mod stream;

use std::fmt;

use anyhow::Result;
use inquire::{InquireError, Select};

use crate::tui::{NavAction, Screen};

#[derive(Debug, Clone, Copy)]
enum WebChoice {
    Stream,
    Download,
    Back,
}

impl fmt::Display for WebChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stream => write!(
                f,
                "Stream      — Fetch DASH stream links (VR + 2D, get or batch)"
            ),
            Self::Download => write!(
                f,
                "Download    — Download videos (.mp4) (VR + 2D, get or batch)"
            ),
            Self::Back => write!(f, "← Back"),
        }
    }
}

pub(crate) async fn menu() -> Result<NavAction> {
    let res = tokio::task::spawn_blocking(|| {
        let options = vec![WebChoice::Stream, WebChoice::Download, WebChoice::Back];
        Select::new("Web", options)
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
        WebChoice::Stream => NavAction::Push(Screen::WebStream),
        WebChoice::Download => NavAction::Push(Screen::WebDownload),
        WebChoice::Back => NavAction::Pop,
    })
}

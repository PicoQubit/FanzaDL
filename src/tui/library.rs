use std::fmt;

use anyhow::Result;
use inquire::{InquireError, Select};

use crate::app::AppContext;
use crate::cli::{print_purchase_detail, print_purchase_list_all};
use crate::dmm::library::{ContentFilter, DmmLibraryClient};
use crate::tui::NavAction;
use crate::tui::common::{
    Flow, fetch_detail_or_stay, load_items_or_stay, load_library, print_refresh, prompt_item_pick,
};

#[derive(Debug, Clone, Copy)]
enum LibraryChoice {
    List,
    Get,
    Back,
}

impl fmt::Display for LibraryChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::List => write!(f, "List        — List all purchased videos (VR + 2D)"),
            Self::Get => write!(f, "Get         — Inspect details for a single video"),
            Self::Back => write!(f, "← Back"),
        }
    }
}

pub(crate) async fn menu(ctx: &AppContext) -> Result<NavAction> {
    let res = tokio::task::spawn_blocking(|| {
        let options = vec![LibraryChoice::List, LibraryChoice::Get, LibraryChoice::Back];
        Select::new("Library", options)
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
        LibraryChoice::List => handle_list(ctx).await,
        LibraryChoice::Get => handle_get(ctx).await,
        LibraryChoice::Back => Ok(NavAction::Pop),
    }
}

async fn handle_list(ctx: &AppContext) -> Result<NavAction> {
    let client = DmmLibraryClient::new()?;
    let result = load_library(
        &client,
        &ctx.auth_file_path(),
        ContentFilter::All,
        "Fetching purchased library (VR + 2D)...",
        "Fetching",
    )
    .await;

    let result = match result {
        Ok(result) => result,
        Err(err) => {
            eprintln!("Could not load library: {err:#}\n");
            return Ok(NavAction::Stay);
        }
    };

    print_refresh(result.refreshed);
    if ctx.json_output() {
        println!("{}\n", serde_json::to_string_pretty(&result.content)?);
    } else {
        print_purchase_list_all(&result.content, ContentFilter::All);
        println!();
    }

    Ok(NavAction::Stay)
}

async fn handle_get(ctx: &AppContext) -> Result<NavAction> {
    let client = DmmLibraryClient::new()?;
    let auth_path = ctx.auth_file_path();

    let items = match load_items_or_stay(
        &client,
        &auth_path,
        ContentFilter::All,
        "Loading full library (VR + 2D)...",
        "Loading",
    )
    .await?
    {
        Flow::Run(items) => items,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let (content_id, filter) = match prompt_item_pick(
        "Select a video to inspect",
        items,
        ContentFilter::All,
        "e.g. juvr00217 or dass00431",
    )
    .await?
    {
        Flow::Run(picked) => picked,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let resolved = match fetch_detail_or_stay(
        &client,
        &auth_path,
        &content_id,
        filter,
        "Could not fetch details for",
    )
    .await?
    {
        Flow::Run(resolved) => resolved,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    print_refresh(resolved.refreshed);
    if ctx.json_output() {
        println!("{}\n", serde_json::to_string_pretty(&resolved.detail)?);
    } else {
        print_purchase_detail(&content_id, resolved.kind, &resolved.detail);
        println!();
    }

    Ok(NavAction::Stay)
}

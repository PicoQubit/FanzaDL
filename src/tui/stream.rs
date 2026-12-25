use std::collections::BTreeSet;
use std::fmt;

use anyhow::Result;
use inquire::{InquireError, Select};

use crate::app::AppContext;
use crate::cli::{
    StreamBatchOutput, StreamEmitter, StreamOutputMode, VrStreamItemRequest,
    fetch_stream_item_with_detail, make_spinner,
};
use crate::dmm::library::{
    ContentFilter, ContentKind, DmmLibraryClient, PurchaseItem, merge_refresh_level,
};
use crate::dmm::stream::{
    DmmStreamClient, QualityPreference, StreamQuality, available_stream_qualities,
};
use crate::tui::NavAction;
use crate::tui::common::{
    Choice, Flow, all_parts, fetch_detail_or_stay, flow, load_items_or_stay, print_json_or_blank,
    print_refresh, prompt_batch_selection, prompt_choice, prompt_item_pick, prompt_parts,
    prompt_quality, record_stream_error, stream_mode,
};

#[derive(Debug, Clone, Copy)]
enum StreamChoice {
    Get,
    Batch,
    Back,
}

impl fmt::Display for StreamChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Get => write!(f, "Get         — Fetch stream link(s) for a single video"),
            Self::Batch => write!(
                f,
                "Batch       — Fetch all parts for multiple or all videos"
            ),
            Self::Back => write!(f, "← Back"),
        }
    }
}

pub(crate) async fn menu(ctx: &AppContext) -> Result<NavAction> {
    let res = tokio::task::spawn_blocking(|| {
        let options = vec![StreamChoice::Get, StreamChoice::Batch, StreamChoice::Back];
        Select::new("Stream", options)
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
        StreamChoice::Get => handle_get(ctx).await,
        StreamChoice::Batch => handle_batch(ctx).await,
        StreamChoice::Back => Ok(NavAction::Pop),
    }
}

async fn handle_get(ctx: &AppContext) -> Result<NavAction> {
    let auth_path = ctx.auth_file_path();
    let lib_client = DmmLibraryClient::new()?;
    let stream_client = DmmStreamClient::new()?;

    let items = match load_items_or_stay(
        &lib_client,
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
        "Select a video to stream",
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
        &lib_client,
        &auth_path,
        &content_id,
        filter,
        "Could not load video details for",
    )
    .await?
    {
        Flow::Run(resolved) => resolved,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    print_refresh(resolved.refreshed);

    let total_parts = resolved.detail.total_parts().unwrap_or(1);
    let selected_parts = match flow(prompt_parts(total_parts).await)? {
        Flow::Run(parts) => parts,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let quality_pref = match resolved.kind {
        ContentKind::Vr => {
            let available = available_stream_qualities(&resolved.detail);
            match flow(
                prompt_quality("Stream quality (highest selected by default)", available).await,
            )? {
                Flow::Run(available) => QualityPreference::Specific(available.quality),
                Flow::Stay => return Ok(NavAction::Stay),
                Flow::Exit => return Ok(NavAction::Exit),
            }
        }
        ContentKind::TwoD => QualityPreference::Highest,
    };

    let mode = stream_mode(ctx);

    let spinner = make_spinner(format!(
        "Fetching stream link(s) for {content_id} ({} part(s))...",
        selected_parts.len()
    ));
    let mut emitter = StreamEmitter::new(mode);
    let fetch_res = fetch_stream_item_with_detail(VrStreamItemRequest {
        stream_client: &stream_client,
        auth_path: &auth_path,
        content_id: &content_id,
        kind: resolved.kind,
        detail: &resolved.detail,
        parts: &selected_parts,
        quality_pref,
        spinner: &spinner,
        emitter: &mut emitter,
        label: &format!("Fetching {content_id}"),
    })
    .await;
    spinner.finish_and_clear();

    match fetch_res {
        Ok((output, refreshed)) => {
            print_refresh(refreshed);
            print_json_or_blank(mode == StreamOutputMode::Json, &output)?;
        }
        Err(err) => {
            eprintln!("Could not fetch stream links for '{content_id}': {err:#}\n");
        }
    }

    Ok(NavAction::Stay)
}

fn batch_quality_choices(items: &[PurchaseItem]) -> Vec<Choice<QualityPreference>> {
    let mut caps = BTreeSet::new();
    for item in items {
        if ContentKind::from_api_str(&item.content_type) == Some(ContentKind::TwoD) {
            continue;
        }
        if let Some(q) = item
            .purchased_quality_group
            .as_deref()
            .and_then(StreamQuality::parse_api)
        {
            for candidate in StreamQuality::ALL_DESC {
                if candidate >= q {
                    caps.insert(candidate);
                }
            }
        }
    }

    let mut choices = vec![Choice::new(
        QualityPreference::Highest,
        "Highest available (per video, default)",
    )];

    let tiers: Vec<StreamQuality> = if caps.is_empty() {
        StreamQuality::ALL_DESC.to_vec()
    } else {
        caps.into_iter().collect()
    };

    for q in tiers {
        choices.push(Choice::new(
            QualityPreference::Specific(q),
            q.as_str().to_string(),
        ));
    }

    choices.push(Choice::new(
        QualityPreference::Lowest,
        "Lowest available (per video)",
    ));
    choices
}

async fn handle_batch(ctx: &AppContext) -> Result<NavAction> {
    let auth_path = ctx.auth_file_path();
    let lib_client = DmmLibraryClient::new()?;
    let stream_client = DmmStreamClient::new()?;

    let items = match load_items_or_stay(
        &lib_client,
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

    if items.is_empty() {
        println!("Your library is empty.\n");
        return Ok(NavAction::Stay);
    }

    let selected_items = match prompt_batch_selection(
        "Batch stream selection",
        "Select videos for batch stream (all parts)",
        items,
    )
    .await?
    {
        Flow::Run(items) => items,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let has_vr = selected_items
        .iter()
        .any(|i| ContentKind::from_api_str(&i.content_type) != Some(ContentKind::TwoD));

    let quality_pref = if has_vr {
        let choices = batch_quality_choices(&selected_items);
        match flow(prompt_choice("Stream quality for VR videos", choices).await)? {
            Flow::Run(pref) => pref,
            Flow::Stay => return Ok(NavAction::Stay),
            Flow::Exit => return Ok(NavAction::Exit),
        }
    } else {
        QualityPreference::Highest
    };

    let mode = stream_mode(ctx);

    let mut batch_out = StreamBatchOutput {
        items: Vec::new(),
        errors: Vec::new(),
    };
    let mut latest_refresh = None;
    let total_videos = selected_items.len();

    let spinner = make_spinner(format!("Processing batch (0/{total_videos})..."));
    let mut emitter = StreamEmitter::new(mode);

    for (idx, item) in selected_items.iter().enumerate() {
        let video_num = idx + 1;
        let filter = crate::tui::common::filter_for_item(item);

        spinner.set_message(format!(
            "[{video_num}/{total_videos}] Fetching details for {}...",
            item.content_id
        ));

        let resolved = match lib_client
            .get_purchase_detail(&auth_path, &item.content_id, filter)
            .await
        {
            Ok(res) => res,
            Err(err) => {
                record_stream_error(
                    &mut batch_out.errors,
                    &spinner,
                    mode,
                    &item.content_id,
                    &err,
                );
                continue;
            }
        };

        latest_refresh = merge_refresh_level(latest_refresh, resolved.refreshed);

        let total_parts = resolved.detail.total_parts().unwrap_or(1);
        let parts = all_parts(total_parts);

        match fetch_stream_item_with_detail(VrStreamItemRequest {
            stream_client: &stream_client,
            auth_path: &auth_path,
            content_id: &item.content_id,
            kind: resolved.kind,
            detail: &resolved.detail,
            parts: &parts,
            quality_pref,
            spinner: &spinner,
            emitter: &mut emitter,
            label: &format!("[{video_num}/{total_videos}] {}", item.content_id),
        })
        .await
        {
            Ok((out, refreshed)) => {
                latest_refresh = merge_refresh_level(latest_refresh, refreshed);
                batch_out.items.push(out);
            }
            Err(err) => {
                record_stream_error(
                    &mut batch_out.errors,
                    &spinner,
                    mode,
                    &item.content_id,
                    &err,
                );
            }
        }
    }

    spinner.finish_and_clear();

    print_refresh(latest_refresh);
    print_json_or_blank(mode == StreamOutputMode::Json, &batch_out)?;

    Ok(NavAction::Stay)
}

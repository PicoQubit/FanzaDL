use std::fmt;

use anyhow::Result;
use inquire::{InquireError, Select};

use crate::app::AppContext;
use crate::cli::StreamEmitter;
use crate::cli::{
    StreamOutputMode, WebStreamBatchOutput, WebStreamItemRequest, build_web_playback_capability,
    fetch_web_stream_item_with_detail, make_spinner,
};
use crate::dmm::clearkey::DmmClearKeyClient;
use crate::dmm::gql::{
    AudioCodec, BitsPerChannel, DmmGqlClient, StreamDeliveryQuality, VideoCodec,
    WebStreamQualityPreference, default_device_for_kind,
};
use crate::dmm::library::{ContentFilter, DmmLibraryClient, merge_refresh_level};
use crate::tui::NavAction;
use crate::tui::common::{
    Choice, Flow, all_parts, fetch_detail_or_stay, flow, load_items_or_stay, print_json_or_blank,
    print_refresh, prompt_batch_selection, prompt_choice, prompt_item_pick, prompt_parts,
    record_stream_error, stream_mode,
};

#[derive(Debug, Clone, Copy)]
enum WebStreamChoice {
    Get,
    Batch,
    Back,
}

impl fmt::Display for WebStreamChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Get => write!(
                f,
                "Get         — Fetch DASH stream link(s) for a single video"
            ),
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
        let options = vec![
            WebStreamChoice::Get,
            WebStreamChoice::Batch,
            WebStreamChoice::Back,
        ];
        Select::new("Web — Stream", options)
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
        WebStreamChoice::Get => handle_get(ctx).await,
        WebStreamChoice::Batch => handle_batch(ctx).await,
        WebStreamChoice::Back => Ok(NavAction::Pop),
    }
}

fn single_quality_choices(
    available: Vec<StreamDeliveryQuality>,
) -> Vec<Choice<WebStreamQualityPreference>> {
    let mut choices: Vec<Choice<WebStreamQualityPreference>> = available
        .into_iter()
        .map(|q| {
            Choice::new(
                WebStreamQualityPreference::Specific(q.quality.clone()),
                q.display_label(),
            )
        })
        .collect();
    choices.push(Choice::new(
        WebStreamQualityPreference::Auto,
        "AUTO — all qualities muxed (auto)",
    ));
    choices
}

async fn handle_get(ctx: &AppContext) -> Result<NavAction> {
    let auth_path = ctx.auth_file_path();
    let lib_client = DmmLibraryClient::new()?;
    let gql_client = DmmGqlClient::new()?;
    let clearkey_client = DmmClearKeyClient::new()?;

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
        "Select a video to stream (Web)",
        items,
        ContentFilter::All,
        "e.g. crnx00159 or juvr00217",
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

    let mut latest_refresh = resolved.refreshed;
    let device = default_device_for_kind(resolved.kind);

    let spinner = make_spinner(format!(
        "Querying PlaySummary for {content_id} ({device})..."
    ));
    let ps_res = gql_client
        .play_summary(&auth_path, &content_id, device)
        .await;
    spinner.finish_and_clear();
    let ps_res = match ps_res {
        Ok(res) => res,
        Err(err) => {
            eprintln!("Could not load PlaySummary for '{content_id}': {err:#}\n");
            return Ok(NavAction::Stay);
        }
    };
    latest_refresh = merge_refresh_level(latest_refresh, ps_res.refreshed);

    let available_qualities = match ps_res.summary.available_stream_qualities(device) {
        Ok(q) if !q.is_empty() => q,
        Ok(_) => {
            eprintln!("No Web stream qualities available for '{content_id}' ({device}).\n");
            return Ok(NavAction::Stay);
        }
        Err(err) => {
            eprintln!("{err:#}\n");
            return Ok(NavAction::Stay);
        }
    };

    let quality_pref = match flow(
        prompt_choice(
            "Stream quality (highest selected by default)",
            single_quality_choices(available_qualities),
        )
        .await,
    )? {
        Flow::Run(pref) => pref,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let total_parts = ps_res.summary.total_parts();
    let selected_parts = match flow(prompt_parts(total_parts).await)? {
        Flow::Run(parts) => parts,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let capability =
        build_web_playback_capability(AudioCodec::Aac, VideoCodec::Avc, BitsPerChannel::Bpc8);
    let mode = stream_mode(ctx);

    let spinner = make_spinner(format!(
        "Fetching Web stream link(s) for {content_id} ({} part(s))...",
        selected_parts.len()
    ));
    let mut emitter = StreamEmitter::with_keys(mode);
    let fetch_res = fetch_web_stream_item_with_detail(WebStreamItemRequest {
        gql_client: &gql_client,
        clearkey_client: &clearkey_client,
        auth_path: &auth_path,
        content_id: &content_id,
        kind: resolved.kind,
        detail: &resolved.detail,
        summary: &ps_res.summary,
        parts: &selected_parts,
        device,
        capability: &capability,
        quality_pref: &quality_pref,
        spinner: &spinner,
        emitter: &mut emitter,
        label: &format!("Fetching {content_id}"),
    })
    .await;
    spinner.finish_and_clear();

    match fetch_res {
        Ok((output, refreshed)) => {
            print_refresh(merge_refresh_level(latest_refresh, refreshed));
            print_json_or_blank(mode == StreamOutputMode::Json, &output)?;
        }
        Err(err) => {
            eprintln!("Could not fetch Web stream links for '{content_id}': {err:#}\n");
        }
    }

    Ok(NavAction::Stay)
}

fn batch_quality_choices() -> Vec<Choice<WebStreamQualityPreference>> {
    use WebStreamQualityPreference as Pref;
    vec![
        Choice::new(Pref::Highest, "Highest available (per video, default)"),
        Choice::new(Pref::Auto, "AUTO — all qualities muxed (auto)"),
        Choice::new(Pref::Specific("4ks".into()), "4ks (2D 2160p60)"),
        Choice::new(Pref::Specific("4k".into()), "4k (2D 2160p)"),
        Choice::new(Pref::Specific("6000s".into()), "6000s (2D 1080p60)"),
        Choice::new(Pref::Specific("6000".into()), "6000 (2D 1080p / VR Medium)"),
        Choice::new(Pref::Specific("4000s".into()), "4000s (2D 720p60)"),
        Choice::new(Pref::Specific("4000".into()), "4000 (2D 720p / VR Low)"),
        Choice::new(Pref::Specific("3000".into()), "3000 (2D 576p)"),
        Choice::new(Pref::Specific("uhq".into()), "uhq (VR UHQ)"),
        Choice::new(Pref::Specific("hq".into()), "hq (VR HQ)"),
        Choice::new(Pref::Specific("12000".into()), "12000 (VR High)"),
        Choice::new(Pref::Lowest, "Lowest available (per video)"),
    ]
}

async fn handle_batch(ctx: &AppContext) -> Result<NavAction> {
    let auth_path = ctx.auth_file_path();
    let lib_client = DmmLibraryClient::new()?;
    let gql_client = DmmGqlClient::new()?;
    let clearkey_client = DmmClearKeyClient::new()?;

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
        "Batch Web stream selection",
        "Select videos for batch Web stream (all parts)",
        items,
    )
    .await?
    {
        Flow::Run(items) => items,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let quality_pref =
        match flow(prompt_choice("Web stream quality", batch_quality_choices()).await)? {
            Flow::Run(pref) => pref,
            Flow::Stay => return Ok(NavAction::Stay),
            Flow::Exit => return Ok(NavAction::Exit),
        };

    let output_mode = stream_mode(ctx);

    let capability =
        build_web_playback_capability(AudioCodec::Aac, VideoCodec::Avc, BitsPerChannel::Bpc8);
    let mut batch_out = WebStreamBatchOutput {
        items: Vec::new(),
        errors: Vec::new(),
    };
    let mut latest_refresh = None;
    let total_videos = selected_items.len();

    let spinner = make_spinner(format!("Processing batch (0/{total_videos})..."));
    let mut emitter = StreamEmitter::with_keys(output_mode);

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
                    output_mode,
                    &item.content_id,
                    &err,
                );
                continue;
            }
        };
        latest_refresh = merge_refresh_level(latest_refresh, resolved.refreshed);

        let device = default_device_for_kind(resolved.kind);
        spinner.set_message(format!(
            "[{video_num}/{total_videos}] Querying PlaySummary for {}...",
            item.content_id
        ));
        let ps_res = match gql_client
            .play_summary(&auth_path, &item.content_id, device)
            .await
        {
            Ok(res) => res,
            Err(err) => {
                record_stream_error(
                    &mut batch_out.errors,
                    &spinner,
                    output_mode,
                    &item.content_id,
                    &err,
                );
                continue;
            }
        };
        latest_refresh = merge_refresh_level(latest_refresh, ps_res.refreshed);

        let total_parts = ps_res.summary.total_parts();
        let parts = all_parts(total_parts);

        match fetch_web_stream_item_with_detail(WebStreamItemRequest {
            gql_client: &gql_client,
            clearkey_client: &clearkey_client,
            auth_path: &auth_path,
            content_id: &item.content_id,
            kind: resolved.kind,
            detail: &resolved.detail,
            summary: &ps_res.summary,
            parts: &parts,
            device,
            capability: &capability,
            quality_pref: &quality_pref,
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
                    output_mode,
                    &item.content_id,
                    &err,
                );
            }
        }
    }

    spinner.finish_and_clear();

    print_refresh(latest_refresh);
    print_json_or_blank(output_mode == StreamOutputMode::Json, &batch_out)?;

    Ok(NavAction::Stay)
}

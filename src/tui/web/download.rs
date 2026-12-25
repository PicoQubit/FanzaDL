use std::fmt;

use anyhow::Result;
use inquire::{InquireError, Select};

use crate::app::AppContext;
use crate::cli::{
    WebDownloadBatchOutput, WebDownloadItemRequest, download_web_item_with_detail, make_spinner,
};
use crate::dmm::clearkey::DmmClearKeyClient;
use crate::dmm::gql::{
    DmmGqlClient, PlaySummaryDownloadQuality, WebDownloadQualityPreference, default_device_for_kind,
};
use crate::dmm::library::{ContentFilter, DmmLibraryClient, merge_refresh_level};
use crate::tui::NavAction;
use crate::tui::common::{
    Choice, Flow, all_parts, fetch_detail_or_stay, flow, load_items_or_stay, print_json_or_blank,
    print_refresh, prompt_batch_selection, prompt_choice, prompt_cwd_output_dir, prompt_item_pick,
    prompt_parts, record_download_error,
};

#[derive(Debug, Clone, Copy)]
enum WebDownloadChoice {
    Get,
    Batch,
    Back,
}

impl fmt::Display for WebDownloadChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Get => write!(f, "Get         — Download a video (.mp4) via Web GraphQL"),
            Self::Batch => write!(
                f,
                "Batch       — Download multiple or all videos (.mp4) via Web GraphQL"
            ),
            Self::Back => write!(f, "← Back"),
        }
    }
}

pub(crate) async fn menu(ctx: &AppContext) -> Result<NavAction> {
    let res = tokio::task::spawn_blocking(|| {
        let options = vec![
            WebDownloadChoice::Get,
            WebDownloadChoice::Batch,
            WebDownloadChoice::Back,
        ];
        Select::new("Web — Download", options)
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
        WebDownloadChoice::Get => handle_get(ctx).await,
        WebDownloadChoice::Batch => handle_batch(ctx).await,
        WebDownloadChoice::Back => Ok(NavAction::Pop),
    }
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
        "Select a video to download (.mp4)",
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

    let available = match ps_res.summary.available_download_qualities(device) {
        Ok(q) if !q.is_empty() => q,
        Ok(_) => {
            eprintln!("No Web download qualities available for '{content_id}' ({device}).\n");
            return Ok(NavAction::Stay);
        }
        Err(err) => {
            eprintln!("{err:#}\n");
            return Ok(NavAction::Stay);
        }
    };

    let single_choices: Vec<Choice<PlaySummaryDownloadQuality>> = available
        .into_iter()
        .map(|q| Choice::new(q.clone(), q.display_label()))
        .collect();
    let selected_dq = match flow(
        prompt_choice(
            "Download quality (highest selected by default)",
            single_choices,
        )
        .await,
    )? {
        Flow::Run(dq) => dq,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let total_parts = ps_res
        .summary
        .total_parts_for_download_quality(&selected_dq);
    let selected_parts = match flow(prompt_parts(total_parts).await)? {
        Flow::Run(parts) => parts,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let output_dir = match prompt_cwd_output_dir().await? {
        Flow::Run(dir) => dir,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let quality_pref = WebDownloadQualityPreference::Specific(selected_dq.quality.clone());
    let outcome = download_web_item_with_detail(WebDownloadItemRequest {
        gql_client: &gql_client,
        clearkey_client: &clearkey_client,
        auth_path: &auth_path,
        content_id: &content_id,
        kind: resolved.kind,
        detail: &resolved.detail,
        summary: &ps_res.summary,
        parts: &selected_parts,
        device,
        quality_pref: &quality_pref,
        output_dir: &output_dir,
        keep_dcv: false,
        skip_existing: true,
        json: ctx.json_output(),
        batch_prefix: None,
    })
    .await;

    match outcome {
        Ok((output, refreshed)) => {
            print_refresh(merge_refresh_level(latest_refresh, refreshed));
            print_json_or_blank(ctx.json_output(), &output)?;
        }
        Err(err) => {
            eprintln!("Could not download '{content_id}': {err:#}\n");
        }
    }

    Ok(NavAction::Stay)
}

fn batch_quality_choices() -> Vec<Choice<WebDownloadQualityPreference>> {
    use WebDownloadQualityPreference as Pref;
    vec![
        Choice::new(Pref::Highest, "Highest available (per video, default)"),
        Choice::new(Pref::Specific("4ks".into()), "4ks (2D 2160p60)"),
        Choice::new(Pref::Specific("4k".into()), "4k (2D 2160p)"),
        Choice::new(Pref::Specific("6000s".into()), "6000s (2D 1080p60)"),
        Choice::new(Pref::Specific("6000".into()), "6000 (2D 1080p / VR Middle)"),
        Choice::new(Pref::Specific("4000s".into()), "4000s (2D 720p60)"),
        Choice::new(Pref::Specific("4000".into()), "4000 (2D 720p / VR Low)"),
        Choice::new(Pref::Specific("3000".into()), "3000 (2D 576p)"),
        Choice::new(Pref::Specific("8k".into()), "8k (VR 8K)"),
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
        "Batch Web download selection",
        "Select videos to download (.mp4, all parts)",
        items,
    )
    .await?
    {
        Flow::Run(items) => items,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let quality_pref =
        match flow(prompt_choice("Web download quality", batch_quality_choices()).await)? {
            Flow::Run(pref) => pref,
            Flow::Stay => return Ok(NavAction::Stay),
            Flow::Exit => return Ok(NavAction::Exit),
        };

    let output_dir = match prompt_cwd_output_dir().await? {
        Flow::Run(dir) => dir,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let json = ctx.json_output();
    let mut batch_out = WebDownloadBatchOutput {
        items: Vec::new(),
        errors: Vec::new(),
    };
    let mut latest_refresh = None;
    let total_videos = selected_items.len();

    for (idx, item) in selected_items.iter().enumerate() {
        let video_num = idx + 1;
        let prefix = format!("[{video_num}/{total_videos}] ");
        let filter = crate::tui::common::filter_for_item(item);
        let spinner = make_spinner(format!(
            "{prefix}Fetching details for {}...",
            item.content_id
        ));
        let resolved = lib_client
            .get_purchase_detail(&auth_path, &item.content_id, filter)
            .await;
        spinner.finish_and_clear();

        let resolved = match resolved {
            Ok(res) => res,
            Err(err) => {
                record_download_error(&mut batch_out.errors, json, &item.content_id, &err);
                continue;
            }
        };
        latest_refresh = merge_refresh_level(latest_refresh, resolved.refreshed);

        let device = default_device_for_kind(resolved.kind);
        let spinner = make_spinner(format!(
            "{prefix}Querying PlaySummary for {}...",
            item.content_id
        ));
        let ps_res = gql_client
            .play_summary(&auth_path, &item.content_id, device)
            .await;
        spinner.finish_and_clear();

        let ps_res = match ps_res {
            Ok(res) => res,
            Err(err) => {
                record_download_error(&mut batch_out.errors, json, &item.content_id, &err);
                continue;
            }
        };
        latest_refresh = merge_refresh_level(latest_refresh, ps_res.refreshed);

        let validated_dq = match ps_res
            .summary
            .validate_and_resolve_download_quality(device, &quality_pref)
        {
            Ok(dq) => dq,
            Err(err) => {
                record_download_error(&mut batch_out.errors, json, &item.content_id, &err);
                continue;
            }
        };

        let total_parts = ps_res
            .summary
            .total_parts_for_download_quality(&validated_dq);
        let parts = all_parts(total_parts);
        let validated_pref = WebDownloadQualityPreference::Specific(validated_dq.quality);

        match download_web_item_with_detail(WebDownloadItemRequest {
            gql_client: &gql_client,
            clearkey_client: &clearkey_client,
            auth_path: &auth_path,
            content_id: &item.content_id,
            kind: resolved.kind,
            detail: &resolved.detail,
            summary: &ps_res.summary,
            parts: &parts,
            device,
            quality_pref: &validated_pref,
            output_dir: &output_dir,
            keep_dcv: false,
            skip_existing: true,
            json,
            batch_prefix: Some(&prefix),
        })
        .await
        {
            Ok((out, refreshed)) => {
                latest_refresh = merge_refresh_level(latest_refresh, refreshed);
                batch_out.items.push(out);
            }
            Err(err) => {
                record_download_error(&mut batch_out.errors, json, &item.content_id, &err);
            }
        }
    }

    print_refresh(latest_refresh);

    if json {
        println!("{}\n", serde_json::to_string_pretty(&batch_out)?);
    } else {
        if !batch_out.errors.is_empty() {
            eprintln!(
                "Batch completed: {} succeeded, {} failed.",
                batch_out.items.len(),
                batch_out.errors.len()
            );
        }
        println!();
    }

    Ok(NavAction::Stay)
}

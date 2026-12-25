use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use inquire::validator::Validation;
use inquire::{InquireError, Select, Text};

use crate::app::AppContext;
use crate::cli::{
    DownloadBatchOutput, VrDownloadItemRequest, decrypt_wsdcf_with_progress,
    download_and_decrypt_item_with_detail, fetch_wsdcf_rights_key, make_spinner,
    print_wsdcf_decrypt_result, print_wsdcf_info,
};
use crate::dmm::auth::DmmAuthClient;
use crate::dmm::download::{
    DmmDownloadClient, DownloadQuality, DownloadQualityPreference, available_download_qualities,
};
use crate::dmm::library::{ContentFilter, DmmLibraryClient, merge_refresh_level};
use crate::tui::NavAction;
use crate::tui::common::{
    Choice, Flow, fetch_detail_or_stay, flow, load_items_or_stay, print_json_or_blank,
    print_refresh, prompt_batch_selection, prompt_choice, prompt_cwd_output_dir, prompt_item_pick,
    prompt_parts, prompt_quality, record_download_error, spawn_prompt, validate_output_dir,
};
use crate::wsdcf;

#[derive(Debug, Clone, Copy)]
enum DownloadChoice {
    Get,
    Batch,
    Info,
    Decrypt,
    Back,
}

impl fmt::Display for DownloadChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Get => write!(f, "Get         — Download a VR video (.wsdcf → .mp4)"),
            Self::Batch => write!(
                f,
                "Batch       — Download multiple or all VR videos (.wsdcf → .mp4)"
            ),
            Self::Info => write!(f, "Info        — Inspect a .wsdcf file header"),
            Self::Decrypt => write!(f, "Decrypt     — Decrypt a local .wsdcf file"),
            Self::Back => write!(f, "← Back"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyInput {
    Provided([u8; 16]),
    AutoFetch,
    Canceled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OutputDirSelection {
    Default,
    Custom(PathBuf),
    Canceled,
}

pub(crate) async fn menu(ctx: &AppContext) -> Result<NavAction> {
    let res = tokio::task::spawn_blocking(|| {
        let options = vec![
            DownloadChoice::Get,
            DownloadChoice::Batch,
            DownloadChoice::Info,
            DownloadChoice::Decrypt,
            DownloadChoice::Back,
        ];
        Select::new("Download", options)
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
        DownloadChoice::Get => handle_get(ctx).await,
        DownloadChoice::Batch => handle_batch(ctx).await,
        DownloadChoice::Info => handle_info(ctx).await,
        DownloadChoice::Decrypt => handle_decrypt(ctx).await,
        DownloadChoice::Back => Ok(NavAction::Pop),
    }
}

async fn pick_file_or_stay() -> Result<Flow<PathBuf>> {
    flow(pick_wsdcf_file_interactive().await)
}

async fn handle_info(ctx: &AppContext) -> Result<NavAction> {
    let path = match pick_file_or_stay().await? {
        Flow::Run(path) => path,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    match wsdcf::inspect_file(&path) {
        Ok(info) => {
            print_wsdcf_info(&info, ctx.json_output())?;
            println!();
        }
        Err(err) => {
            eprintln!("Could not read WSDCF info: {err:#}\n");
        }
    }

    Ok(NavAction::Stay)
}

async fn handle_decrypt(ctx: &AppContext) -> Result<NavAction> {
    let path = match pick_file_or_stay().await? {
        Flow::Run(path) => path,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let info = match wsdcf::inspect_file(&path) {
        Ok(info) => info,
        Err(err) => {
            eprintln!("Could not read WSDCF file: {err:#}\n");
            return Ok(NavAction::Stay);
        }
    };

    let key = match prompt_decryption_key_interactive(&path, info.rights_issuer().is_some()).await {
        Ok(KeyInput::Provided(k)) => k,
        Ok(KeyInput::AutoFetch) => {
            match fetch_wsdcf_rights_key(&ctx.auth_file_path(), &info).await {
                Ok(k) => k,
                Err(err) => {
                    eprintln!("Could not fetch decryption key: {err:#}\n");
                    return Ok(NavAction::Stay);
                }
            }
        }
        Ok(KeyInput::Canceled) => return Ok(NavAction::Stay),
        Err(InquireError::OperationInterrupted) => return Ok(NavAction::Exit),
        Err(err) => return Err(err.into()),
    };

    let default_dir = wsdcf::default_output_dir(&path);
    let output_dir = match prompt_output_dir_interactive(&default_dir).await {
        Ok(OutputDirSelection::Default) => None,
        Ok(OutputDirSelection::Custom(dir)) => Some(dir),
        Ok(OutputDirSelection::Canceled) => return Ok(NavAction::Stay),
        Err(InquireError::OperationInterrupted) => return Ok(NavAction::Exit),
        Err(err) => return Err(err.into()),
    };

    let total_bytes = info.file_size.saturating_sub(info.data_offset);
    match decrypt_wsdcf_with_progress(&path, &key, output_dir.as_deref(), total_bytes).await {
        Ok(result) => {
            print_wsdcf_decrypt_result(&result, ctx.json_output())?;
            println!();
        }
        Err(err) => {
            eprintln!("Could not decrypt WSDCF file: {err:#}\n");
        }
    }

    Ok(NavAction::Stay)
}

pub(crate) async fn pick_wsdcf_file() -> Result<Option<PathBuf>> {
    match pick_wsdcf_file_interactive().await {
        Ok(path) => Ok(path),
        Err(InquireError::OperationInterrupted) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(crate) async fn prompt_decryption_key(
    file: &Path,
    has_rights_issuer: bool,
) -> Result<KeyInput> {
    match prompt_decryption_key_interactive(file, has_rights_issuer).await {
        Ok(input) => Ok(input),
        Err(InquireError::OperationInterrupted) => Ok(KeyInput::Canceled),
        Err(err) => Err(err.into()),
    }
}

pub(crate) async fn prompt_output_dir(default_dir: &Path) -> Result<OutputDirSelection> {
    match prompt_output_dir_interactive(default_dir).await {
        Ok(sel) => Ok(sel),
        Err(InquireError::OperationInterrupted) => Ok(OutputDirSelection::Canceled),
        Err(err) => Err(err.into()),
    }
}

async fn prompt_decryption_key_interactive(
    file: &Path,
    has_rights_issuer: bool,
) -> std::result::Result<KeyInput, InquireError> {
    let label = match file.file_name().and_then(|n| n.to_str()) {
        Some(name) => format!("Decryption key for {name} (optional):"),
        None => "Decryption key (optional):".to_string(),
    };
    let (placeholder, help) = if has_rights_issuer {
        (
            "Empty = fetch via Rights-Issuer, or base64 / 32-char hex",
            "Press Enter to fetch key automatically via Rights-Issuer, or enter base64/hex key (Esc to cancel)",
        )
    } else {
        (
            "Base64 (e.g. gLqiE+7r1M32XnIjul4+qQ==) or 32-char hex",
            "Enter 16-byte AES-128 key as base64 or hex (Esc to cancel)",
        )
    };

    spawn_prompt(move || {
        let prompt = Text::new(&label)
            .with_placeholder(placeholder)
            .with_help_message(help)
            .with_validator(|input: &str| {
                if input.trim().is_empty() {
                    return Ok(Validation::Valid);
                }
                match wsdcf::parse_aes128_key(input) {
                    Ok(_) => Ok(Validation::Valid),
                    Err(err) => Ok(Validation::Invalid(err.to_string().into())),
                }
            });

        match prompt.prompt() {
            Ok(raw) if raw.trim().is_empty() => Ok(KeyInput::AutoFetch),
            Ok(raw) => {
                let parsed = wsdcf::parse_aes128_key(&raw).expect("validated by inquire validator");
                Ok(KeyInput::Provided(parsed))
            }
            Err(InquireError::OperationCanceled) => Ok(KeyInput::Canceled),
            Err(err) => Err(err),
        }
    })
    .await
}

async fn prompt_output_dir_interactive(
    default_dir: &Path,
) -> std::result::Result<OutputDirSelection, InquireError> {
    let default_display = default_dir.display().to_string();
    spawn_prompt(move || {
        let placeholder = format!("Empty = next to file ({default_display})");
        let prompt = Text::new("Output directory (optional):")
            .with_placeholder(&placeholder)
            .with_help_message(
                "Press Enter to save next to the input file, or enter a directory path (Esc to cancel)",
            )
            .with_validator(validate_output_dir);

        match prompt.prompt() {
            Ok(raw) => {
                let dir = wsdcf::normalize_user_path(&raw);
                if dir.as_os_str().is_empty() {
                    Ok(OutputDirSelection::Default)
                } else {
                    Ok(OutputDirSelection::Custom(dir))
                }
            }
            Err(InquireError::OperationCanceled) => Ok(OutputDirSelection::Canceled),
            Err(err) => Err(err),
        }
    })
    .await
}

async fn pick_wsdcf_file_interactive() -> std::result::Result<Option<PathBuf>, InquireError> {
    if let Some(path) = wsdcf::pick_wsdcf_file_gui().await {
        return Ok(Some(path));
    }

    spawn_prompt(|| {
        let prompt = Text::new("Path to .wsdcf file:")
            .with_placeholder("/path/to/video.wsdcf")
            .with_help_message("Enter or drop a .wsdcf file path (Esc to cancel)")
            .with_validator(|input: &str| {
                let path = wsdcf::normalize_user_path(input);
                if path.as_os_str().is_empty() {
                    Ok(Validation::Invalid("File path cannot be empty.".into()))
                } else if !path.exists() {
                    Ok(Validation::Invalid(
                        format!("File not found: {}", path.display()).into(),
                    ))
                } else if !path.is_file() {
                    Ok(Validation::Invalid(
                        format!("Not a regular file: {}", path.display()).into(),
                    ))
                } else {
                    Ok(Validation::Valid)
                }
            });

        match prompt.prompt() {
            Ok(raw) => Ok(Some(wsdcf::normalize_user_path(&raw))),
            Err(InquireError::OperationCanceled) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await
}

async fn handle_get(ctx: &AppContext) -> Result<NavAction> {
    let auth_path = ctx.auth_file_path();
    let auth_client = DmmAuthClient::new()?;
    let lib_client = DmmLibraryClient::new()?;
    let dl_client = DmmDownloadClient::new()?;

    let items = match load_items_or_stay(
        &lib_client,
        &auth_path,
        ContentFilter::Vr,
        "Loading VR library...",
        "Loading",
    )
    .await?
    {
        Flow::Run(items) => items,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let (content_id, _) = match prompt_item_pick(
        "Select a VR video to download",
        items,
        ContentFilter::Vr,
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
        ContentFilter::Vr,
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

    let available_qualities = available_download_qualities(&resolved.detail);
    let selected_quality = match flow(
        prompt_quality(
            "Download quality (highest selected by default)",
            available_qualities,
        )
        .await,
    )? {
        Flow::Run(available) => available.quality,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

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

    let outcome = download_and_decrypt_item_with_detail(VrDownloadItemRequest {
        dl_client: &dl_client,
        auth_client: &auth_client,
        auth_path: &auth_path,
        content_id: &content_id,
        detail: &resolved.detail,
        parts: &selected_parts,
        quality_pref: DownloadQualityPreference::Specific(selected_quality),
        output_dir: &output_dir,
        skip_existing: true,
        json: ctx.json_output(),
        batch_prefix: None,
    })
    .await;

    match outcome {
        Ok((output, refreshed)) => {
            print_refresh(refreshed);
            print_json_or_blank(ctx.json_output(), &output)?;
        }
        Err(err) => {
            eprintln!("Could not download '{content_id}': {err:#}\n");
        }
    }

    Ok(NavAction::Stay)
}

fn batch_download_quality_choices() -> Vec<Choice<DownloadQualityPreference>> {
    let mut choices = vec![Choice::new(
        DownloadQualityPreference::Highest,
        "Highest available (per video, default)",
    )];
    for q in DownloadQuality::ALL_DESC {
        choices.push(Choice::new(
            DownloadQualityPreference::Specific(q),
            q.as_str(),
        ));
    }
    choices.push(Choice::new(
        DownloadQualityPreference::Lowest,
        "Lowest available (per video)",
    ));
    choices
}

async fn handle_batch(ctx: &AppContext) -> Result<NavAction> {
    let auth_path = ctx.auth_file_path();
    let auth_client = DmmAuthClient::new()?;
    let lib_client = DmmLibraryClient::new()?;
    let dl_client = DmmDownloadClient::new()?;

    let items = match load_items_or_stay(
        &lib_client,
        &auth_path,
        ContentFilter::Vr,
        "Loading VR library...",
        "Loading",
    )
    .await?
    {
        Flow::Run(items) => items,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    if items.is_empty() {
        println!("No purchased VR videos found in your library.\n");
        return Ok(NavAction::Stay);
    }

    let selected_items = match prompt_batch_selection(
        "Batch download selection",
        "Select VR videos to download (all parts)",
        items,
    )
    .await?
    {
        Flow::Run(items) => items,
        Flow::Stay => return Ok(NavAction::Stay),
        Flow::Exit => return Ok(NavAction::Exit),
    };

    let quality_pref = match flow(
        prompt_choice(
            "Download quality for VR videos",
            batch_download_quality_choices(),
        )
        .await,
    )? {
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
    let mut batch_out = DownloadBatchOutput {
        items: Vec::new(),
        errors: Vec::new(),
    };
    let mut latest_refresh = None;
    let total_videos = selected_items.len();

    for (idx, item) in selected_items.iter().enumerate() {
        let video_num = idx + 1;
        let prefix = format!("[{video_num}/{total_videos}] ");
        let spinner = make_spinner(format!(
            "{prefix}Fetching details for {}...",
            item.content_id
        ));
        let resolved = lib_client
            .get_purchase_detail(&auth_path, &item.content_id, ContentFilter::Vr)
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

        let total_parts = resolved.detail.total_parts().unwrap_or(1);
        let all_parts = crate::tui::common::all_parts(total_parts);

        let outcome = download_and_decrypt_item_with_detail(VrDownloadItemRequest {
            dl_client: &dl_client,
            auth_client: &auth_client,
            auth_path: &auth_path,
            content_id: &item.content_id,
            detail: &resolved.detail,
            parts: &all_parts,
            quality_pref,
            output_dir: &output_dir,
            skip_existing: true,
            json,
            batch_prefix: Some(&prefix),
        })
        .await;

        match outcome {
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

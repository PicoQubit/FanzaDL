use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use inquire::validator::Validation;
use inquire::{InquireError, MultiSelect, Select, Text};
use serde::Serialize;

use crate::app::AppContext;
use crate::cli::{StreamOutputMode, make_spinner, refresh_notice};
use crate::dmm::auth::RefreshLevel;
use crate::dmm::library::{
    ContentFilter, ContentKind, DigApiResult, DmmLibraryClient, PurchaseItem, PurchaseListContent,
    ResolvedPurchaseDetail,
};
use crate::parts::parse_part_selection;
use crate::wsdcf;

pub(crate) const TUI_PAGE_SIZE: u32 = 100;

pub(crate) type PromptResult<T> = std::result::Result<Option<T>, InquireError>;

pub(crate) enum Flow<T> {
    Run(T),
    Stay,
    Exit,
}

pub(crate) fn flow<T>(res: PromptResult<T>) -> Result<Flow<T>> {
    match res {
        Ok(Some(value)) => Ok(Flow::Run(value)),
        Ok(None) | Err(InquireError::OperationCanceled) => Ok(Flow::Stay),
        Err(InquireError::OperationInterrupted) => Ok(Flow::Exit),
        Err(err) => Err(err.into()),
    }
}

fn fmt_purchase_item(f: &mut fmt::Formatter<'_>, item: &PurchaseItem) -> fmt::Result {
    let quality = item.purchased_quality_group.as_deref().unwrap_or("unknown");
    let kind = item.content_type.to_ascii_uppercase();
    write!(
        f,
        "[{}] [{}] ({}) {}",
        kind, item.content_id, quality, item.title
    )
}

#[derive(Debug, Clone)]
pub(crate) enum ItemPick {
    Item(PurchaseItem),
    ManualId,
    Back,
}

impl fmt::Display for ItemPick {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Item(item) => fmt_purchase_item(f, item),
            Self::ManualId => write!(f, "Enter content ID manually..."),
            Self::Back => write!(f, "← Back"),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MultiPickItem(pub(crate) PurchaseItem);

impl fmt::Display for MultiPickItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_purchase_item(f, &self.0)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum BatchMode {
    All(usize),
    Select,
    Back,
}

impl fmt::Display for BatchMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All(count) => write!(f, "All content ({count} videos)"),
            Self::Select => write!(f, "Select specific videos (multiselect)"),
            Self::Back => write!(f, "← Back"),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Choice<T> {
    pub value: T,
    pub label: String,
}

impl<T> Choice<T> {
    pub(crate) fn new(value: T, label: impl Into<String>) -> Self {
        Self {
            value,
            label: label.into(),
        }
    }
}

impl<T> fmt::Display for Choice<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

pub(crate) async fn spawn_prompt<T: Send + 'static>(
    prompt: impl FnOnce() -> std::result::Result<T, InquireError> + Send + 'static,
) -> std::result::Result<T, InquireError> {
    tokio::task::spawn_blocking(prompt)
        .await
        .expect("prompt task panicked")
}

pub(crate) async fn prompt_choice<T: Clone + Send + 'static>(
    title: &str,
    choices: Vec<Choice<T>>,
) -> PromptResult<T> {
    let title = title.to_string();
    spawn_prompt(move || {
        let prompt = Select::new(&title, choices)
            .with_starting_cursor(0)
            .with_help_message("↑↓ to move, Enter to select, Esc to cancel");
        match prompt.prompt() {
            Ok(choice) => Ok(Some(choice.value)),
            Err(InquireError::OperationCanceled) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await
}

pub(crate) async fn prompt_quality<T: fmt::Display + Clone + Send + 'static>(
    title: &str,
    options: Vec<T>,
) -> PromptResult<T> {
    let title = title.to_string();
    spawn_prompt(move || {
        let prompt = Select::new(&title, options)
            .with_starting_cursor(0)
            .with_help_message("↑↓ to move, Enter to select, Esc to cancel");
        match prompt.prompt() {
            Ok(choice) => Ok(Some(choice)),
            Err(InquireError::OperationCanceled) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await
}

pub(crate) fn print_refresh(level: Option<RefreshLevel>) {
    if let Some(level) = level {
        eprintln!("{}", refresh_notice(level));
    }
}

pub(crate) fn print_json_or_blank<T: Serialize>(json: bool, value: &T) -> Result<()> {
    if json {
        println!("{}\n", serde_json::to_string_pretty(value)?);
    } else {
        println!();
    }
    Ok(())
}

pub(crate) fn filter_for_item(item: &PurchaseItem) -> ContentFilter {
    match ContentKind::from_api_str(&item.content_type) {
        Some(ContentKind::Vr) => ContentFilter::Vr,
        Some(ContentKind::TwoD) => ContentFilter::TwoD,
        None => ContentFilter::All,
    }
}

pub(crate) fn all_parts(total_parts: u32) -> Vec<u32> {
    (1..=total_parts).collect()
}

pub(crate) fn stream_mode(ctx: &AppContext) -> StreamOutputMode {
    if ctx.json_output() {
        StreamOutputMode::Json
    } else {
        StreamOutputMode::Urls
    }
}

pub(crate) async fn prompt_content_id(placeholder: &str) -> PromptResult<String> {
    let placeholder = placeholder.to_string();
    spawn_prompt(move || {
        let prompt = Text::new("Content ID:")
            .with_placeholder(&placeholder)
            .with_validator(|input: &str| {
                if input.trim().is_empty() {
                    Ok(Validation::Invalid("Content ID cannot be empty.".into()))
                } else {
                    Ok(Validation::Valid)
                }
            });

        match prompt.prompt() {
            Ok(value) => Ok(Some(value.trim().to_string())),
            Err(InquireError::OperationCanceled) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await
}

pub(crate) async fn prompt_parts(total_parts: u32) -> PromptResult<Vec<u32>> {
    spawn_prompt(move || {
        let label = format!("Which parts? (1..={total_parts})");
        let prompt = Text::new(&label)
            .with_placeholder("empty or * = all, e.g. 1, 1-3, 1,3-5")
            .with_help_message(
                "Press Enter for all parts, or specify numbers/ranges separated by commas",
            )
            .with_validator(
                move |input: &str| match parse_part_selection(input, total_parts) {
                    Ok(_) => Ok(Validation::Valid),
                    Err(err) => Ok(Validation::Invalid(err.to_string().into())),
                },
            );

        match prompt.prompt() {
            Ok(spec) => {
                let parsed = parse_part_selection(&spec, total_parts)
                    .expect("validated by inquire validator");
                Ok(Some(parsed))
            }
            Err(InquireError::OperationCanceled) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await
}

pub(crate) async fn load_library(
    client: &DmmLibraryClient,
    auth_path: &Path,
    filter: ContentFilter,
    initial: &str,
    verb: &str,
) -> Result<DigApiResult<PurchaseListContent>> {
    let spinner = make_spinner(initial.to_string());
    let verb = verb.to_string();
    let res =
        client
            .list_all_purchases(auth_path, filter, "new", TUI_PAGE_SIZE, |kind, p, total| {
                match total {
                    Some(t) => {
                        spinner.set_message(format!("{verb} {kind} library (page {p}/{t})..."))
                    }
                    None => spinner.set_message(format!("{verb} {kind} library...")),
                }
            })
            .await;
    spinner.finish_and_clear();
    res
}

pub(crate) async fn load_library_items(
    client: &DmmLibraryClient,
    auth_path: &Path,
    filter: ContentFilter,
    initial: &str,
    verb: &str,
) -> Result<Vec<PurchaseItem>> {
    let res = load_library(client, auth_path, filter, initial, verb).await?;
    print_refresh(res.refreshed);
    Ok(res.content.list)
}

pub(crate) async fn load_items_or_stay(
    client: &DmmLibraryClient,
    auth_path: &Path,
    filter: ContentFilter,
    initial: &str,
    verb: &str,
) -> Result<Flow<Vec<PurchaseItem>>> {
    match load_library_items(client, auth_path, filter, initial, verb).await {
        Ok(items) => Ok(Flow::Run(items)),
        Err(err) => {
            eprintln!("Could not load library: {err:#}\n");
            Ok(Flow::Stay)
        }
    }
}

pub(crate) async fn prompt_item_pick(
    title: &str,
    items: Vec<PurchaseItem>,
    manual_filter: ContentFilter,
    placeholder: &str,
) -> Result<Flow<(String, ContentFilter)>> {
    let title = title.to_string();
    let pick = tokio::task::spawn_blocking(move || {
        let mut options: Vec<ItemPick> = items.into_iter().map(ItemPick::Item).collect();
        options.push(ItemPick::ManualId);
        options.push(ItemPick::Back);

        Select::new(&title, options)
            .with_help_message("Type to filter, ↑↓ to move, Enter to select, Esc to go back")
            .prompt()
    })
    .await?;

    match pick {
        Ok(ItemPick::Item(item)) => {
            let picked = (item.content_id.clone(), filter_for_item(&item));
            Ok(Flow::Run(picked))
        }
        Ok(ItemPick::ManualId) => match flow(prompt_content_id(placeholder).await)? {
            Flow::Run(id) => Ok(Flow::Run((id, manual_filter))),
            Flow::Stay => Ok(Flow::Stay),
            Flow::Exit => Ok(Flow::Exit),
        },
        Ok(ItemPick::Back) | Err(InquireError::OperationCanceled) => Ok(Flow::Stay),
        Err(InquireError::OperationInterrupted) => Ok(Flow::Exit),
        Err(err) => Err(err.into()),
    }
}

pub(crate) async fn prompt_batch_selection(
    mode_title: &str,
    multi_title: &str,
    items: Vec<PurchaseItem>,
) -> Result<Flow<Vec<PurchaseItem>>> {
    let total_count = items.len();
    let mode_title = mode_title.to_string();
    let mode = tokio::task::spawn_blocking(move || {
        let options = vec![
            BatchMode::All(total_count),
            BatchMode::Select,
            BatchMode::Back,
        ];
        Select::new(&mode_title, options)
            .with_help_message("↑↓ to move, Enter to select, Esc to go back")
            .prompt()
    })
    .await?;

    match mode {
        Ok(BatchMode::All(_)) => Ok(Flow::Run(items)),
        Ok(BatchMode::Select) => {
            let multi_title = multi_title.to_string();
            let pick_res = tokio::task::spawn_blocking(move || {
                let choices: Vec<MultiPickItem> = items.into_iter().map(MultiPickItem).collect();
                MultiSelect::new(&multi_title, choices)
                    .with_help_message(
                        "Type to filter, Space to toggle, →/← to select all/none, Enter to confirm, Esc to cancel",
                    )
                    .with_validator(
                        |selected: &[inquire::list_option::ListOption<&MultiPickItem>]| {
                            if selected.is_empty() {
                                Ok(Validation::Invalid("Select at least one video.".into()))
                            } else {
                                Ok(Validation::Valid)
                            }
                        },
                    )
                    .prompt()
            })
            .await?;

            match pick_res {
                Ok(picked) => Ok(Flow::Run(picked.into_iter().map(|m| m.0).collect())),
                Err(InquireError::OperationCanceled) => Ok(Flow::Stay),
                Err(InquireError::OperationInterrupted) => Ok(Flow::Exit),
                Err(err) => Err(err.into()),
            }
        }
        Ok(BatchMode::Back) | Err(InquireError::OperationCanceled) => Ok(Flow::Stay),
        Err(InquireError::OperationInterrupted) => Ok(Flow::Exit),
        Err(err) => Err(err.into()),
    }
}

pub(crate) async fn fetch_detail_or_stay(
    client: &DmmLibraryClient,
    auth_path: &Path,
    content_id: &str,
    filter: ContentFilter,
    err_prefix: &str,
) -> Result<Flow<ResolvedPurchaseDetail>> {
    let spinner = make_spinner(format!("Fetching metadata for {content_id}..."));
    let result = client
        .get_purchase_detail(auth_path, content_id, filter)
        .await;
    spinner.finish_and_clear();
    match result {
        Ok(resolved) => Ok(Flow::Run(resolved)),
        Err(err) => {
            eprintln!("{err_prefix} '{content_id}': {err:#}\n");
            Ok(Flow::Stay)
        }
    }
}

pub(crate) fn validate_output_dir(
    input: &str,
) -> std::result::Result<Validation, Box<dyn std::error::Error + Send + Sync>> {
    if input.trim().is_empty() {
        return Ok(Validation::Valid);
    }
    let dir = wsdcf::normalize_user_path(input);
    if dir.as_os_str().is_empty() {
        Ok(Validation::Valid)
    } else if dir.exists() && !dir.is_dir() {
        Ok(Validation::Invalid(
            format!("Not a directory: {}", dir.display()).into(),
        ))
    } else {
        Ok(Validation::Valid)
    }
}

pub(crate) async fn prompt_cwd_output_dir() -> Result<Flow<PathBuf>> {
    let cwd_display = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_string());
    let res = spawn_prompt(move || {
        let placeholder = format!("Empty = current directory ({cwd_display})");
        let prompt = Text::new("Output directory:")
            .with_placeholder(&placeholder)
            .with_help_message(
                "Press Enter to save in the current directory, or enter a directory path (Esc to cancel)",
            )
            .with_validator(validate_output_dir);

        match prompt.prompt() {
            Ok(raw) => {
                let dir = wsdcf::normalize_user_path(&raw);
                if dir.as_os_str().is_empty() {
                    Ok(Some(PathBuf::from(".")))
                } else {
                    Ok(Some(dir))
                }
            }
            Err(InquireError::OperationCanceled) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await;

    match flow(res)? {
        Flow::Run(dir) => Ok(Flow::Run(dir)),
        Flow::Stay => Ok(Flow::Stay),
        Flow::Exit => Ok(Flow::Exit),
    }
}

pub(crate) fn record_download_error(
    errors: &mut Vec<crate::cli::DownloadBatchError>,
    json: bool,
    content_id: &str,
    err: &anyhow::Error,
) {
    let msg = format!("{err:#}");
    if !json {
        eprintln!("Error [{content_id}]: {msg}");
    }
    errors.push(crate::cli::DownloadBatchError {
        content_id: content_id.to_string(),
        error: msg,
    });
}

pub(crate) fn record_stream_error(
    errors: &mut Vec<crate::cli::StreamBatchError>,
    spinner: &indicatif::ProgressBar,
    mode: StreamOutputMode,
    content_id: &str,
    err: &anyhow::Error,
) {
    let msg = format!("{err:#}");
    if mode != StreamOutputMode::Json {
        spinner.suspend(|| eprintln!("Error [{content_id}]: {msg}"));
    }
    errors.push(crate::cli::StreamBatchError {
        content_id: content_id.to_string(),
        error: msg,
    });
}

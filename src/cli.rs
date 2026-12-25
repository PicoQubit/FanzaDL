use std::collections::BTreeSet;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use indicatif::{ProgressBar, ProgressStyle};
use inquire::InquireError;
use serde::Serialize;

use crate::app::AppContext;
use crate::auth;
use crate::dcv;
use crate::dmm::auth::{DmmAuthClient, RefreshLevel, RefreshOutcome};
use crate::dmm::clearkey::{CLEARKEY_PLAYBACK_SYSTEM_ID, ContentKeys, DmmClearKeyClient};
use crate::dmm::download::{
    DmmDownloadClient, DownloadContentInfo, DownloadLinkResponse, DownloadQuality,
    DownloadQualityPreference, available_download_qualities, resolve_download_quality,
};
use crate::dmm::gql::{
    AudioCodec, BitsPerChannel, DcvDownloadResult, DcvRequest, DcvStreamResult, DmmGqlClient,
    PlayDevice, PlaySummary, PlaybackCapability, PlaybackCapabilityItem, StreamingInfo, VideoCodec,
    WebDownloadQualityPreference, WebStreamQualityPreference, default_device_for_kind,
    resolve_dcv_path_from_url, select_streaming_info, sort_streaming_infos_desc,
};
use crate::dmm::library::{
    ContentFilter, ContentKind, DmmLibraryClient, PurchaseDetailContent, PurchaseItem,
    PurchaseListContent, PurchaseListQuery, merge_refresh_level,
};
use crate::dmm::stream::{
    DmmStreamClient, QualityPreference, StreamContentInfo, StreamCookieInfo, StreamQuality,
    available_stream_qualities, resolve_stream_quality,
};
use crate::parts::parse_part_selection;
use crate::rights;
use crate::tui;
use crate::tui::download::{KeyInput, OutputDirSelection};
use crate::wsdcf::{self, WsdcfDecryptResult, WsdcfInfo};

#[derive(Parser, Debug)]
#[command(
    name = "fanzadl",
    version,
    about = "FanzaDL — Hybrid CLI & interactive TUI"
)]
pub(crate) struct Cli {
    #[arg(
        help = "Custom application data directory (overrides default OS appdata directory)",
        long,
        env = "FANZADL_DATA_DIR",
        global = true,
        value_name = "DIR"
    )]
    pub data_dir: Option<PathBuf>,

    #[arg(
        help = "Output machine-readable JSON (works across all commands and menus)",
        long,
        global = true
    )]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum Command {
    #[command(about = "Browse your purchased DMM library")]
    Library {
        #[command(subcommand)]
        action: LibraryCommand,
    },
    #[command(about = "Web API (GraphQL) — DASH streams & .mp4 downloads (VR + 2D)")]
    Web {
        #[command(subcommand)]
        action: WebCommand,
    },
    #[command(about = "VR App Emulation (.wsdcf) — stream (VR + 2D) & download VR .wsdcf videos")]
    Vr {
        #[command(subcommand)]
        action: VrCommand,
    },
    #[command(about = "Manage DMM authentication")]
    Auth {
        #[command(subcommand)]
        action: AuthCommand,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum WebCommand {
    #[command(
        about = "Fetch DASH stream URLs and their content keys via Web GraphQL (VR + 2D, single or batch)"
    )]
    Stream {
        #[command(subcommand)]
        action: WebStreamCommand,
    },
    #[command(
        about = "Download .dcv videos via Web GraphQL as decrypted .mp4 (VR + 2D, single or batch)"
    )]
    Download {
        #[command(subcommand)]
        action: WebDownloadCommand,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum WebStreamCommand {
    #[command(about = "Fetch DASH stream link(s) for a single video (choose parts & quality)")]
    Get {
        #[arg(help = "Content ID (e.g. crnx00159 or juvr00217)")]
        content_id: String,

        #[arg(
            help = "Parts to fetch (empty or * = all, e.g. 1, 1-3, 1,3-5)",
            short = 'p',
            long,
            default_value = "*"
        )]
        parts: String,

        #[arg(help = "Stream quality (highest, lowest, auto, 4ks, 4k, 6000s, 6000, 4000s, 4000, 3000, 2000, 1000, 300, uhq, shq, hq, 12000)", short = 'q', long, default_value_t = WebStreamQualityPreference::Highest)]
        quality: WebStreamQualityPreference,

        #[arg(help = "Content category (defaults to 'all', which auto-detects VR then 2D)", short = 't', long = "type", value_enum, default_value_t = ContentFilter::All)]
        content_type: ContentFilter,

        #[arg(
            help = "Override GraphQL PlayDevice (defaults to PLAY_DEVICE_PC for 2D, PLAY_DEVICE_PC_VR for VR)",
            short = 'd',
            long
        )]
        device: Option<PlayDevice>,

        #[arg(help = "Audio codec for playbackCapability (aac or ac_3)", long, default_value_t = AudioCodec::Aac)]
        audio_codec: AudioCodec,

        #[arg(help = "Video codec for playbackCapability (avc or vp9)", long, default_value_t = VideoCodec::Avc)]
        video_codec: VideoCodec,

        #[arg(help = "Bits per channel for playbackCapability (8 or 10)", long, default_value_t = BitsPerChannel::Bpc8)]
        bpc: BitsPerChannel,

        #[arg(
            help = "Output CSV rows (content,part,url,keys) instead of plain URLs",
            long,
            conflicts_with = "json"
        )]
        csv: bool,
    },
    #[command(
        about = "Fetch all parts for multiple videos (comma-separated IDs) or --all library content"
    )]
    Batch {
        #[arg(
            help = "Content IDs (comma-separated or multiple args; pass '*' / 'all' or use --all)",
            value_name = "IDS",
            required_unless_present = "all"
        )]
        items: Vec<String>,

        #[arg(help = "Select all purchased videos in your library", long)]
        all: bool,

        #[arg(help = "Stream quality (highest, lowest, auto, 4ks, 4k, 6000s, 6000, 4000s, 4000, 3000, 2000, 1000, 300, uhq, shq, hq, 12000)", short = 'q', long, default_value_t = WebStreamQualityPreference::Highest)]
        quality: WebStreamQualityPreference,

        #[arg(help = "Content category filter", short = 't', long = "type", value_enum, default_value_t = ContentFilter::All)]
        content_type: ContentFilter,

        #[arg(
            help = "Override GraphQL PlayDevice (defaults to PLAY_DEVICE_PC for 2D, PLAY_DEVICE_PC_VR for VR)",
            short = 'd',
            long
        )]
        device: Option<PlayDevice>,

        #[arg(help = "Audio codec for playbackCapability (aac or ac_3)", long, default_value_t = AudioCodec::Aac)]
        audio_codec: AudioCodec,

        #[arg(help = "Video codec for playbackCapability (avc or vp9)", long, default_value_t = VideoCodec::Avc)]
        video_codec: VideoCodec,

        #[arg(help = "Bits per channel for playbackCapability (8 or 10)", long, default_value_t = BitsPerChannel::Bpc8)]
        bpc: BitsPerChannel,

        #[arg(
            help = "Output CSV rows (content,part,url,keys) instead of plain URLs",
            long,
            conflicts_with = "json"
        )]
        csv: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum WebDownloadCommand {
    #[command(about = "Download a video as decrypted .mp4 via Web GraphQL")]
    Get {
        #[arg(help = "Content ID (e.g. crnx00159 or juvr00217)")]
        content_id: String,

        #[arg(
            help = "Parts to download (empty or * = all, e.g. 1, 1-3, 1,3-5)",
            short = 'p',
            long,
            default_value = "*"
        )]
        parts: String,

        #[arg(help = "Download quality (highest, lowest, 4ks, 4k, 6000s, 6000, 4000s, 4000, 3000, 2000, 1000, 300, 8k, uhq, hq, 12000)", short = 'q', long, default_value_t = WebDownloadQualityPreference::Highest)]
        quality: WebDownloadQualityPreference,

        #[arg(help = "Content category (defaults to 'all', which auto-detects VR then 2D)", short = 't', long = "type", value_enum, default_value_t = ContentFilter::All)]
        content_type: ContentFilter,

        #[arg(
            help = "Override GraphQL PlayDevice (defaults to PLAY_DEVICE_PC for 2D, PLAY_DEVICE_PC_VR for VR)",
            short = 'd',
            long
        )]
        device: Option<PlayDevice>,

        #[arg(
            help = "Output directory (defaults to current directory)",
            short = 'o',
            long = "output-dir",
            value_name = "DIR"
        )]
        output_dir: Option<PathBuf>,

        #[arg(
            help = "Save the encrypted .dcv first, then decrypt it to a separate .mp4",
            long
        )]
        keep_dcv: bool,

        #[arg(help = "Skip downloading parts whose output file already exists", long)]
        skip_existing: bool,
    },
    #[command(about = "Download all parts for multiple videos or --all library content")]
    Batch {
        #[arg(
            help = "Content IDs (comma-separated or multiple args; pass '*' / 'all' or use --all)",
            value_name = "IDS",
            required_unless_present = "all"
        )]
        items: Vec<String>,

        #[arg(help = "Select all purchased videos in your library", long)]
        all: bool,

        #[arg(help = "Download quality (highest, lowest, 4ks, 4k, 6000s, 6000, 4000s, 4000, 3000, 2000, 1000, 300, 8k, uhq, hq, 12000)", short = 'q', long, default_value_t = WebDownloadQualityPreference::Highest)]
        quality: WebDownloadQualityPreference,

        #[arg(help = "Content category filter", short = 't', long = "type", value_enum, default_value_t = ContentFilter::All)]
        content_type: ContentFilter,

        #[arg(
            help = "Override GraphQL PlayDevice (defaults to PLAY_DEVICE_PC for 2D, PLAY_DEVICE_PC_VR for VR)",
            short = 'd',
            long
        )]
        device: Option<PlayDevice>,

        #[arg(
            help = "Output directory (defaults to current directory)",
            short = 'o',
            long = "output-dir",
            value_name = "DIR"
        )]
        output_dir: Option<PathBuf>,

        #[arg(
            help = "Save the encrypted .dcv first, then decrypt it to a separate .mp4",
            long
        )]
        keep_dcv: bool,

        #[arg(help = "Skip downloading parts whose output file already exists", long)]
        skip_existing: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum VrCommand {
    #[command(about = "Fetch stream URLs for purchased DMM videos (VR + 2D, single or batch)")]
    Stream {
        #[command(subcommand)]
        action: StreamCommand,
    },
    #[command(about = "Download VR videos (.wsdcf → .mp4), inspect/decrypt .wsdcf")]
    Download {
        #[command(subcommand)]
        action: DownloadCommand,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum AuthCommand {
    #[command(about = "Log in with DMM email & password and exchange for a 14-day session token")]
    Login {
        #[arg(
            help = "DMM account email",
            short = 'e',
            long,
            alias = "username",
            env = "FANZADL_EMAIL"
        )]
        email: Option<String>,

        #[arg(
            help = "DMM account password (omit in interactive terminals to be prompted securely)",
            short = 'p',
            long,
            env = "FANZADL_PASSWORD"
        )]
        password: Option<String>,
    },
    #[command(
        alias = "info",
        about = "Show current authentication status and session info"
    )]
    Status,
    #[command(about = "Force-refresh both Level-1 and Level-2 tokens and update auth.json")]
    Refresh,
    #[command(about = "Remove saved session (delete auth.json)")]
    Logout,
}

#[derive(Subcommand, Debug)]
pub(crate) enum LibraryCommand {
    #[command(
        about = "List purchased videos (VR + 2D by default, single page or --all pages seamlessly)"
    )]
    List {
        #[arg(help = "Content category to fetch", short = 't', long = "type", value_enum, default_value_t = ContentFilter::All)]
        content_type: ContentFilter,

        #[arg(
            help = "Number of items per API page (defaults to 10, or 100 with --all)",
            long
        )]
        limit: Option<u32>,

        #[arg(help = "Sort order (e.g. new, old)", long, default_value = "new")]
        order: String,

        #[arg(
            help = "Page number (1-indexed; ignored when --all is set)",
            long,
            default_value_t = 1
        )]
        page: u32,

        #[arg(help = "Seamlessly fetch all pages from 1..=total_page", long)]
        all: bool,
    },
    #[command(
        about = "Fetch detailed info (runtime, resolutions, parts, download sizes) for a single video"
    )]
    Get {
        #[arg(help = "Content ID (e.g. juvr00217 or dass00431)")]
        content_id: String,

        #[arg(help = "Content category (defaults to 'all', which auto-detects VR then 2D)", short = 't', long = "type", value_enum, default_value_t = ContentFilter::All)]
        content_type: ContentFilter,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum StreamCommand {
    #[command(about = "Fetch stream link(s) for a single video (choose parts & quality)")]
    Get {
        #[arg(help = "Content ID (e.g. juvr00217 or dass00431)")]
        content_id: String,

        #[arg(
            help = "Parts to fetch (empty or * = all, e.g. 1, 1-3, 1,3-5)",
            short = 'p',
            long,
            default_value = "*"
        )]
        parts: String,

        #[arg(help = "Stream quality for VR videos (highest, lowest, 8k, high, normal, lite)", short = 'q', long, default_value_t = QualityPreference::Highest)]
        quality: QualityPreference,

        #[arg(help = "Content category (defaults to 'all', which auto-detects VR then 2D)", short = 't', long = "type", value_enum, default_value_t = ContentFilter::All)]
        content_type: ContentFilter,

        #[arg(
            help = "Output CSV rows (content,part,url) instead of plain URLs",
            long,
            conflicts_with = "json"
        )]
        csv: bool,
    },
    #[command(
        about = "Fetch all parts for multiple videos (comma-separated IDs) or --all library content"
    )]
    Batch {
        #[arg(
            help = "Content IDs (comma-separated or multiple args; pass '*' / 'all' or use --all)",
            value_name = "IDS",
            required_unless_present = "all"
        )]
        items: Vec<String>,

        #[arg(help = "Select all purchased videos in your library", long)]
        all: bool,

        #[arg(help = "Stream quality for VR videos (highest, lowest, 8k, high, normal, lite)", short = 'q', long, default_value_t = QualityPreference::Highest)]
        quality: QualityPreference,

        #[arg(help = "Content category filter", short = 't', long = "type", value_enum, default_value_t = ContentFilter::All)]
        content_type: ContentFilter,

        #[arg(
            help = "Output CSV rows (content,part,url) instead of plain URLs",
            long,
            conflicts_with = "json"
        )]
        csv: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum DownloadCommand {
    #[command(about = "Download a VR video (streams & decrypts .wsdcf → .mp4)")]
    Get {
        #[arg(help = "VR content ID (e.g. juvr00217)")]
        content_id: String,

        #[arg(
            help = "Parts to download (empty or * = all, e.g. 1, 1-3, 1,3-5)",
            short = 'p',
            long,
            default_value = "*"
        )]
        parts: String,

        #[arg(help = "Download quality for VR videos (highest, lowest, 8k, uhq, hq, high, middle, low, lite)", short = 'q', long, default_value_t = DownloadQualityPreference::Highest)]
        quality: DownloadQualityPreference,

        #[arg(
            help = "Output directory (defaults to current directory)",
            short = 'o',
            long = "output-dir",
            value_name = "DIR"
        )]
        output_dir: Option<PathBuf>,

        #[arg(help = "Skip downloading parts whose output file already exists", long)]
        skip_existing: bool,
    },
    #[command(about = "Download all parts for multiple VR videos or --all VR library content")]
    Batch {
        #[arg(
            help = "VR content IDs (comma-separated or multiple args; pass '*' / 'all' or use --all)",
            value_name = "IDS",
            required_unless_present = "all"
        )]
        items: Vec<String>,

        #[arg(help = "Select all purchased VR videos in your library", long)]
        all: bool,

        #[arg(help = "Download quality for VR videos (highest, lowest, 8k, uhq, hq, high, middle, low, lite)", short = 'q', long, default_value_t = DownloadQualityPreference::Highest)]
        quality: DownloadQualityPreference,

        #[arg(
            help = "Output directory (defaults to current directory)",
            short = 'o',
            long = "output-dir",
            value_name = "DIR"
        )]
        output_dir: Option<PathBuf>,

        #[arg(help = "Skip downloading parts whose output file already exists", long)]
        skip_existing: bool,
    },
    #[command(
        about = "Inspect a .wsdcf file header (opens file picker if omitted in interactive mode)"
    )]
    Info {
        #[arg(
            help = "Path to a .wsdcf file (omit in interactive mode to pick via file dialog / prompt)"
        )]
        file: Option<PathBuf>,
    },
    #[command(
        about = "Decrypt a .wsdcf file using an AES-128 key (or auto-fetch via Rights-Issuer)"
    )]
    Decrypt {
        #[arg(
            help = "Path to a .wsdcf file (omit in interactive mode to pick via file dialog / prompt)"
        )]
        file: Option<PathBuf>,

        #[arg(
            help = "AES-128 decryption key as base64 (from <KeyValue>) or 32-char hex (omit to automatically fetch via the file's Rights-Issuer URL)",
            short = 'k',
            long
        )]
        key: Option<String>,

        #[arg(
            help = "Output directory (defaults to the same directory as the input file)",
            short = 'o',
            long = "output-dir",
            value_name = "DIR"
        )]
        output_dir: Option<PathBuf>,
    },
}

#[derive(Serialize)]
struct AuthInfoOutput {
    logged_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    expired: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_expires_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    has_refresh_token: Option<bool>,
    file: String,
}

impl AuthInfoOutput {
    fn from_session(s: auth::AuthSession, file: String) -> Self {
        Self {
            logged_in: true,
            expired: Some(s.is_expired()),
            email: Some(s.email),
            user_id: Some(s.user_id),
            scope: Some(s.scope),
            token_type: Some(s.token_type),
            expires_at: Some(s.expires_at),
            base_expires_at: s.base_expires_at,
            has_refresh_token: Some(!s.refresh_token.is_empty()),
            file,
        }
    }

    fn logged_out(file: String) -> Self {
        Self {
            logged_in: false,
            expired: None,
            email: None,
            user_id: None,
            scope: None,
            token_type: None,
            expires_at: None,
            base_expires_at: None,
            has_refresh_token: None,
            file,
        }
    }
}

#[derive(Serialize)]
struct AuthActionOutput {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_level: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    removed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_expires_at: Option<DateTime<Utc>>,
    file: String,
}

impl AuthActionOutput {
    fn logged_in(session: auth::AuthSession, file: String) -> Self {
        Self {
            status: "logged_in",
            refresh_level: None,
            removed: None,
            email: Some(session.email),
            user_id: Some(session.user_id),
            expires_at: Some(session.expires_at),
            base_expires_at: session.base_expires_at,
            file,
        }
    }

    fn logged_out(removed: bool, file: String) -> Self {
        Self {
            status: "logged_out",
            refresh_level: None,
            removed: Some(removed),
            email: None,
            user_id: None,
            expires_at: None,
            base_expires_at: None,
            file,
        }
    }

    fn refreshed(outcome: &RefreshOutcome, file: String) -> Self {
        let session = &outcome.session;
        Self {
            status: "refreshed",
            refresh_level: Some(refresh_level_str(outcome.level)),
            removed: None,
            email: Some(session.email.clone()),
            user_id: Some(session.user_id.clone()),
            expires_at: Some(session.expires_at),
            base_expires_at: session.base_expires_at,
            file,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct StreamPartOutput {
    pub part: u32,
    pub url: String,
    pub content_info: StreamContentInfo,
    pub cookie_info: StreamCookieInfo,
}

#[derive(Debug, Serialize)]
pub(crate) struct StreamItemOutput {
    pub content_id: String,
    pub content_type: ContentKind,
    pub title: String,
    pub total_parts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality_group: Option<StreamQuality>,
    pub parts: Vec<StreamPartOutput>,
}

#[derive(Debug, Serialize)]
pub(crate) struct StreamBatchError {
    pub content_id: String,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct StreamBatchOutput {
    pub items: Vec<StreamItemOutput>,
    pub errors: Vec<StreamBatchError>,
}

#[derive(Debug, Serialize)]
pub(crate) struct DownloadPartOutput {
    pub part: u32,
    pub url: String,
    pub output_path: String,
    pub content_type: String,
    pub uri: String,
    pub encrypted_bytes: u64,
    pub decrypted_bytes: u64,
    #[serde(skip_serializing_if = "is_false")]
    pub skipped: bool,
    pub content_info: DownloadContentInfo,
    pub cookie_info: StreamCookieInfo,
}

#[derive(Debug, Serialize)]
pub(crate) struct DownloadItemOutput {
    pub content_id: String,
    pub content_type: ContentKind,
    pub title: String,
    pub total_parts: u32,
    pub quality: DownloadQuality,
    pub parts: Vec<DownloadPartOutput>,
}

#[derive(Debug, Serialize)]
pub(crate) struct DownloadBatchError {
    pub content_id: String,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct DownloadBatchOutput {
    pub items: Vec<DownloadItemOutput>,
    pub errors: Vec<DownloadBatchError>,
}

#[derive(Debug, Serialize)]
pub(crate) struct WebStreamPartOutput {
    pub part: u32,
    pub url: String,
    pub quality: String,
    pub quality_name: String,
    pub content_type_detail: String,
    pub keys: ContentKeys,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keys_error: Option<String>,
    pub available_streams: Vec<StreamingInfo>,
}

#[derive(Debug, Serialize)]
pub(crate) struct WebStreamItemOutput {
    pub content_id: String,
    pub content_type: ContentKind,
    pub title: String,
    pub device: PlayDevice,
    pub total_parts: u32,
    pub parts: Vec<WebStreamPartOutput>,
}

#[derive(Debug, Serialize)]
pub(crate) struct WebStreamBatchOutput {
    pub items: Vec<WebStreamItemOutput>,
    pub errors: Vec<StreamBatchError>,
}

#[derive(Debug, Serialize)]
pub(crate) struct WebDownloadPartOutput {
    pub part: u32,
    pub quality: String,
    pub url: String,
    pub output_path: String,
    pub bytes_written: u64,
    #[serde(skip_serializing_if = "is_false")]
    pub skipped: bool,
    #[serde(flatten)]
    pub decryption: DcvDecryption,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct DcvDecryption {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_url: Option<String>,
    pub keys: ContentKeys,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decrypted_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decrypt_error: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct WebDownloadItemOutput {
    pub content_id: String,
    pub content_type: ContentKind,
    pub title: String,
    pub device: PlayDevice,
    pub quality: String,
    pub total_parts: u32,
    pub parts: Vec<WebDownloadPartOutput>,
}

#[derive(Debug, Serialize)]
pub(crate) struct WebDownloadBatchOutput {
    pub items: Vec<WebDownloadItemOutput>,
    pub errors: Vec<DownloadBatchError>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn announce_refresh(level: Option<RefreshLevel>) {
    if let Some(level) = level {
        eprintln!("{}", refresh_notice(level));
    }
}

fn checked_id(content_id: &str) -> Result<&str> {
    let content_id = content_id.trim();
    ensure!(!content_id.is_empty(), "Content ID cannot be empty");
    Ok(content_id)
}

fn ensure_output_dir(dir: &Path) -> Result<()> {
    if !dir.as_os_str().is_empty() && dir.exists() && !dir.is_dir() {
        bail!("Output path is not a directory: {}", dir.display());
    }
    Ok(())
}

fn resolve_output_dir(dir: Option<PathBuf>) -> Result<PathBuf> {
    let dir = dir.unwrap_or_else(|| PathBuf::from("."));
    ensure_output_dir(&dir)?;
    Ok(dir)
}

fn filter_for_item(item: &PurchaseItem, fallback: ContentFilter) -> ContentFilter {
    match ContentKind::from_api_str(&item.content_type) {
        Some(ContentKind::Vr) => ContentFilter::Vr,
        Some(ContentKind::TwoD) => ContentFilter::TwoD,
        None => fallback,
    }
}

fn library_progress(spinner: &ProgressBar) -> impl Fn(ContentKind, u64, Option<u64>) + '_ {
    move |kind, page, total| match total {
        Some(t) => spinner.set_message(format!("Loading {kind} library (page {page}/{t})...")),
        None => spinner.set_message(format!("Loading {kind} library...")),
    }
}

async fn batch_targets(
    lib_client: &DmmLibraryClient,
    auth_path: &Path,
    all: bool,
    items: &[String],
    filter: ContentFilter,
) -> Result<(Vec<(String, ContentFilter)>, Option<RefreshLevel>)> {
    if all || is_all_selector(items) {
        let spinner = make_spinner(format!(
            "Loading all purchased {} videos...",
            filter.label()
        ));
        let list_res = lib_client
            .list_all_purchases(auth_path, filter, "new", 100, library_progress(&spinner))
            .await;
        spinner.finish_and_clear();
        let list_res = list_res?;
        let refreshed = list_res.refreshed;
        let targets = list_res
            .content
            .list
            .into_iter()
            .map(|item| {
                let item_filter = filter_for_item(&item, filter);
                (item.content_id, item_filter)
            })
            .collect();
        Ok((targets, refreshed))
    } else {
        let ids = parse_content_id_list(items)?;
        Ok((ids.into_iter().map(|id| (id, filter)).collect(), None))
    }
}

fn push_stream_batch_error(
    errors: &mut Vec<StreamBatchError>,
    spinner: &ProgressBar,
    mode: StreamOutputMode,
    content_id: String,
    err: &anyhow::Error,
) {
    let msg = format!("{err:#}");
    if mode != StreamOutputMode::Json {
        spinner.suspend(|| eprintln!("Error [{content_id}]: {msg}"));
    }
    errors.push(StreamBatchError {
        content_id,
        error: msg,
    });
}

fn push_download_batch_error(
    errors: &mut Vec<DownloadBatchError>,
    json: bool,
    content_id: &str,
    err: &anyhow::Error,
) {
    let msg = format!("{err:#}");
    if !json {
        eprintln!("Error [{content_id}]: {msg}");
    }
    errors.push(DownloadBatchError {
        content_id: content_id.to_string(),
        error: msg,
    });
}

pub(crate) async fn run(ctx: &AppContext, command: Command) -> Result<()> {
    match command {
        Command::Library { action } => run_library(ctx, action).await,
        Command::Web { action } => run_web(ctx, action).await,
        Command::Vr { action } => run_vr(ctx, action).await,
        Command::Auth { action } => run_auth(ctx, action).await,
    }
}

async fn run_web(ctx: &AppContext, action: WebCommand) -> Result<()> {
    match action {
        WebCommand::Stream { action } => run_web_stream(ctx, action).await,
        WebCommand::Download { action } => run_web_download(ctx, action).await,
    }
}

pub(crate) fn build_web_playback_capability(
    audio_codec: AudioCodec,
    video_codec: VideoCodec,
    bpc: BitsPerChannel,
) -> PlaybackCapability {
    let item = PlaybackCapabilityItem {
        audio_codec,
        bpc,
        video_codec,
        ..Default::default()
    };
    PlaybackCapability {
        items: vec![
            PlaybackCapabilityItem {
                system_id: CLEARKEY_PLAYBACK_SYSTEM_ID.to_string(),
                ..item.clone()
            },
            item,
        ],
        ..Default::default()
    }
}

async fn run_web_stream(ctx: &AppContext, action: WebStreamCommand) -> Result<()> {
    let auth_path = ctx.auth_file_path();
    let json = ctx.json_output();
    let lib_client = DmmLibraryClient::new()?;
    let gql_client = DmmGqlClient::new()?;
    let clearkey_client = DmmClearKeyClient::new()?;

    match action {
        WebStreamCommand::Get {
            content_id,
            parts,
            quality,
            content_type,
            device,
            audio_codec,
            video_codec,
            bpc,
            csv,
        } => {
            let mode = StreamOutputMode::from_flags(json, csv)?;

            let content_id = checked_id(&content_id)?;

            let spinner = make_spinner(format!("Fetching metadata for {content_id}..."));
            let resolved = lib_client
                .get_purchase_detail(&auth_path, content_id, content_type)
                .await;
            spinner.finish_and_clear();
            let resolved = resolved?;
            let target_device = device.unwrap_or_else(|| default_device_for_kind(resolved.kind));

            let spinner = make_spinner(format!(
                "Fetching PlaySummary for {content_id} ({target_device})..."
            ));
            let ps_res = gql_client
                .play_summary(&auth_path, content_id, target_device)
                .await;
            spinner.finish_and_clear();
            let ps_res = ps_res?;

            let validated_quality = ps_res
                .summary
                .validate_and_resolve_stream_quality(target_device, &quality)?;
            let validated_pref = if validated_quality.eq_ignore_ascii_case("auto") {
                WebStreamQualityPreference::Auto
            } else {
                WebStreamQualityPreference::Specific(validated_quality)
            };

            let total_parts = ps_res.summary.total_parts();
            let selected_parts = parse_part_selection(&parts, total_parts)?;
            let capability = build_web_playback_capability(audio_codec, video_codec, bpc);

            let spinner = make_spinner(format!(
                "Fetching Web stream link(s) for {content_id} ({} part(s))...",
                selected_parts.len()
            ));
            let mut emitter = StreamEmitter::with_keys(mode);
            let res = fetch_web_stream_item_with_detail(WebStreamItemRequest {
                gql_client: &gql_client,
                clearkey_client: &clearkey_client,
                auth_path: &auth_path,
                content_id,
                kind: resolved.kind,
                detail: &resolved.detail,
                summary: &ps_res.summary,
                parts: &selected_parts,
                device: target_device,
                capability: &capability,
                quality_pref: &validated_pref,
                spinner: &spinner,
                emitter: &mut emitter,
                label: &format!("Fetching {content_id}"),
            })
            .await;
            spinner.finish_and_clear();

            let (output, stream_refreshed) = res?;
            let merged_refresh = merge_refresh_level(
                merge_refresh_level(resolved.refreshed, ps_res.refreshed),
                stream_refreshed,
            );
            announce_refresh(merged_refresh);

            if mode == StreamOutputMode::Json {
                print_json(&output)?;
            }
            Ok(())
        }
        WebStreamCommand::Batch {
            items,
            all,
            quality,
            content_type,
            device,
            audio_codec,
            video_codec,
            bpc,
            csv,
        } => {
            let mode = StreamOutputMode::from_flags(json, csv)?;
            let capability = build_web_playback_capability(audio_codec, video_codec, bpc);

            let mut latest_refresh = None;
            let (targets, targets_refresh) =
                batch_targets(&lib_client, &auth_path, all, &items, content_type).await?;
            latest_refresh = merge_refresh_level(latest_refresh, targets_refresh);

            let mut emitter = StreamEmitter::with_keys(mode);
            if targets.is_empty() {
                match mode {
                    StreamOutputMode::Json => {
                        let empty = WebStreamBatchOutput {
                            items: Vec::new(),
                            errors: Vec::new(),
                        };
                        print_json(&empty)?;
                    }
                    StreamOutputMode::Csv => {
                        let dummy = ProgressBar::hidden();
                        emitter.ensure_csv_header(&dummy)?;
                    }
                    StreamOutputMode::Urls => {}
                }
                return Ok(());
            }

            let mut batch_out = WebStreamBatchOutput {
                items: Vec::new(),
                errors: Vec::new(),
            };
            let total_videos = targets.len();
            let spinner = make_spinner(format!("Processing batch (0/{total_videos})..."));

            for (idx, (content_id, filter)) in targets.into_iter().enumerate() {
                let video_num = idx + 1;
                spinner.set_message(format!(
                    "[{video_num}/{total_videos}] Fetching details for {content_id}..."
                ));

                let resolved = match lib_client
                    .get_purchase_detail(&auth_path, &content_id, filter)
                    .await
                {
                    Ok(res) => res,
                    Err(err) => {
                        push_stream_batch_error(
                            &mut batch_out.errors,
                            &spinner,
                            mode,
                            content_id,
                            &err,
                        );
                        continue;
                    }
                };
                latest_refresh = merge_refresh_level(latest_refresh, resolved.refreshed);

                let target_device =
                    device.unwrap_or_else(|| default_device_for_kind(resolved.kind));

                spinner.set_message(format!(
                    "[{video_num}/{total_videos}] Querying PlaySummary for {content_id}..."
                ));
                let ps_res = match gql_client
                    .play_summary(&auth_path, &content_id, target_device)
                    .await
                {
                    Ok(res) => res,
                    Err(err) => {
                        push_stream_batch_error(
                            &mut batch_out.errors,
                            &spinner,
                            mode,
                            content_id,
                            &err,
                        );
                        continue;
                    }
                };
                latest_refresh = merge_refresh_level(latest_refresh, ps_res.refreshed);

                let total_parts = ps_res.summary.total_parts();
                let all_parts: Vec<u32> = (1..=total_parts).collect();

                match fetch_web_stream_item_with_detail(WebStreamItemRequest {
                    gql_client: &gql_client,
                    clearkey_client: &clearkey_client,
                    auth_path: &auth_path,
                    content_id: &content_id,
                    kind: resolved.kind,
                    detail: &resolved.detail,
                    summary: &ps_res.summary,
                    parts: &all_parts,
                    device: target_device,
                    capability: &capability,
                    quality_pref: &quality,
                    spinner: &spinner,
                    emitter: &mut emitter,
                    label: &format!("[{video_num}/{total_videos}] {content_id}"),
                })
                .await
                {
                    Ok((out, refreshed)) => {
                        latest_refresh = merge_refresh_level(latest_refresh, refreshed);
                        batch_out.items.push(out);
                    }
                    Err(err) => {
                        push_stream_batch_error(
                            &mut batch_out.errors,
                            &spinner,
                            mode,
                            content_id,
                            &err,
                        );
                    }
                }
            }

            spinner.finish_and_clear();

            announce_refresh(latest_refresh);

            if mode == StreamOutputMode::Json {
                print_json(&batch_out)?;
            }

            if !batch_out.errors.is_empty() {
                bail!(
                    "Batch completed with {} error(s) out of {} video(s)",
                    batch_out.errors.len(),
                    batch_out.items.len() + batch_out.errors.len()
                );
            }
            Ok(())
        }
    }
}

async fn run_web_download(ctx: &AppContext, action: WebDownloadCommand) -> Result<()> {
    let auth_path = ctx.auth_file_path();
    let json = ctx.json_output();
    let lib_client = DmmLibraryClient::new()?;
    let gql_client = DmmGqlClient::new()?;
    let clearkey_client = DmmClearKeyClient::new()?;

    match action {
        WebDownloadCommand::Get {
            content_id,
            parts,
            quality,
            content_type,
            device,
            output_dir,
            keep_dcv,
            skip_existing,
        } => {
            let content_id = checked_id(&content_id)?;

            let out_dir = resolve_output_dir(output_dir)?;

            let spinner = make_spinner(format!("Fetching metadata for {content_id}..."));
            let resolved = lib_client
                .get_purchase_detail(&auth_path, content_id, content_type)
                .await;
            spinner.finish_and_clear();
            let resolved = resolved?;
            let target_device = device.unwrap_or_else(|| default_device_for_kind(resolved.kind));

            let spinner = make_spinner(format!(
                "Fetching PlaySummary for {content_id} ({target_device})..."
            ));
            let ps_res = gql_client
                .play_summary(&auth_path, content_id, target_device)
                .await;
            spinner.finish_and_clear();
            let ps_res = ps_res?;

            let validated_dq = ps_res
                .summary
                .validate_and_resolve_download_quality(target_device, &quality)?;
            let total_parts = ps_res
                .summary
                .total_parts_for_download_quality(&validated_dq);
            let selected_parts = parse_part_selection(&parts, total_parts)?;
            let validated_pref = WebDownloadQualityPreference::Specific(validated_dq.quality);

            let (output, dl_refreshed) = download_web_item_with_detail(WebDownloadItemRequest {
                gql_client: &gql_client,
                clearkey_client: &clearkey_client,
                auth_path: &auth_path,
                content_id,
                kind: resolved.kind,
                detail: &resolved.detail,
                summary: &ps_res.summary,
                parts: &selected_parts,
                device: target_device,
                quality_pref: &validated_pref,
                output_dir: &out_dir,
                keep_dcv,
                skip_existing,
                json,
                batch_prefix: None,
            })
            .await?;

            let merged_refresh = merge_refresh_level(
                merge_refresh_level(resolved.refreshed, ps_res.refreshed),
                dl_refreshed,
            );
            announce_refresh(merged_refresh);

            if json {
                print_json(&output)?;
            }
            Ok(())
        }
        WebDownloadCommand::Batch {
            items,
            all,
            quality,
            content_type,
            device,
            output_dir,
            keep_dcv,
            skip_existing,
        } => {
            let out_dir = resolve_output_dir(output_dir)?;

            let mut latest_refresh = None;
            let (targets, targets_refresh) =
                batch_targets(&lib_client, &auth_path, all, &items, content_type).await?;
            latest_refresh = merge_refresh_level(latest_refresh, targets_refresh);

            if targets.is_empty() {
                if json {
                    let empty = WebDownloadBatchOutput {
                        items: Vec::new(),
                        errors: Vec::new(),
                    };
                    print_json(&empty)?;
                } else {
                    println!("No videos selected.");
                }
                return Ok(());
            }

            let mut batch_out = WebDownloadBatchOutput {
                items: Vec::new(),
                errors: Vec::new(),
            };
            let total_videos = targets.len();

            for (idx, (content_id, filter)) in targets.into_iter().enumerate() {
                let video_num = idx + 1;
                let prefix = format!("[{video_num}/{total_videos}] ");
                let spinner = make_spinner(format!("{prefix}Fetching details for {content_id}..."));
                let resolved = lib_client
                    .get_purchase_detail(&auth_path, &content_id, filter)
                    .await;
                spinner.finish_and_clear();

                let resolved = match resolved {
                    Ok(res) => res,
                    Err(err) => {
                        push_download_batch_error(&mut batch_out.errors, json, &content_id, &err);
                        continue;
                    }
                };
                latest_refresh = merge_refresh_level(latest_refresh, resolved.refreshed);

                let target_device =
                    device.unwrap_or_else(|| default_device_for_kind(resolved.kind));

                let spinner =
                    make_spinner(format!("{prefix}Querying PlaySummary for {content_id}..."));
                let ps_res = gql_client
                    .play_summary(&auth_path, &content_id, target_device)
                    .await;
                spinner.finish_and_clear();

                let ps_res = match ps_res {
                    Ok(res) => res,
                    Err(err) => {
                        push_download_batch_error(&mut batch_out.errors, json, &content_id, &err);
                        continue;
                    }
                };
                latest_refresh = merge_refresh_level(latest_refresh, ps_res.refreshed);

                let validated_dq = match ps_res
                    .summary
                    .validate_and_resolve_download_quality(target_device, &quality)
                {
                    Ok(dq) => dq,
                    Err(err) => {
                        push_download_batch_error(&mut batch_out.errors, json, &content_id, &err);
                        continue;
                    }
                };

                let total_parts = ps_res
                    .summary
                    .total_parts_for_download_quality(&validated_dq);
                let all_parts: Vec<u32> = (1..=total_parts).collect();
                let validated_pref = WebDownloadQualityPreference::Specific(validated_dq.quality);

                match download_web_item_with_detail(WebDownloadItemRequest {
                    gql_client: &gql_client,
                    clearkey_client: &clearkey_client,
                    auth_path: &auth_path,
                    content_id: &content_id,
                    kind: resolved.kind,
                    detail: &resolved.detail,
                    summary: &ps_res.summary,
                    parts: &all_parts,
                    device: target_device,
                    quality_pref: &validated_pref,
                    output_dir: &out_dir,
                    keep_dcv,
                    skip_existing,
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
                        push_download_batch_error(&mut batch_out.errors, json, &content_id, &err);
                    }
                }
            }

            announce_refresh(latest_refresh);

            if json {
                print_json(&batch_out)?;
            }

            if !batch_out.errors.is_empty() {
                bail!(
                    "Batch completed with {} error(s) out of {} video(s)",
                    batch_out.errors.len(),
                    batch_out.items.len() + batch_out.errors.len()
                );
            }
            Ok(())
        }
    }
}

pub(crate) struct WebStreamItemRequest<'a> {
    pub gql_client: &'a DmmGqlClient,
    pub clearkey_client: &'a DmmClearKeyClient,
    pub auth_path: &'a Path,
    pub content_id: &'a str,
    pub kind: ContentKind,
    pub detail: &'a PurchaseDetailContent,
    pub summary: &'a PlaySummary,
    pub parts: &'a [u32],
    pub device: PlayDevice,
    pub capability: &'a PlaybackCapability,
    pub quality_pref: &'a WebStreamQualityPreference,
    pub spinner: &'a ProgressBar,
    pub emitter: &'a mut StreamEmitter,
    pub label: &'a str,
}

pub(crate) async fn fetch_web_stream_item_with_detail(
    request: WebStreamItemRequest<'_>,
) -> Result<(WebStreamItemOutput, Option<RefreshLevel>)> {
    let WebStreamItemRequest {
        gql_client,
        clearkey_client,
        auth_path,
        content_id,
        kind,
        detail,
        summary,
        parts,
        device,
        capability,
        quality_pref,
        spinner,
        emitter,
        label,
    } = request;

    let mut refreshed = None;

    let validated_quality = summary.validate_and_resolve_stream_quality(device, quality_pref)?;
    let validated_pref = if validated_quality.eq_ignore_ascii_case("auto") {
        WebStreamQualityPreference::Auto
    } else {
        WebStreamQualityPreference::Specific(validated_quality)
    };

    let total_parts = summary.total_parts();
    let mut part_outputs = Vec::with_capacity(parts.len());

    for (idx, &part) in parts.iter().enumerate() {
        spinner.set_message(format!(
            "{label} part {part} ({}/{})...",
            idx + 1,
            parts.len()
        ));
        let res = gql_client
            .generate_video_streaming_url(auth_path, content_id, device, part, capability)
            .await?;
        refreshed = merge_refresh_level(refreshed, res.refreshed);
        let list = res.streaming_info_list;

        let chosen = select_streaming_info(content_id, &list, &validated_pref)?;

        let (keys, keys_error) = match clearkey_client
            .fetch_content_keys(auth_path, &chosen.streaming_url)
            .await
        {
            Ok(keys) => (keys, None),
            Err(err) => {
                let msg = format!("{err:#}");
                if !emitter.is_json() {
                    spinner.suspend(|| {
                        eprintln!("Warning [{content_id} part {part}]: no keys: {msg}");
                    });
                }
                (ContentKeys::new(), Some(msg))
            }
        };
        emitter.emit_part(
            spinner,
            content_id,
            part,
            &chosen.streaming_url,
            Some(&keys),
        )?;
        part_outputs.push(WebStreamPartOutput {
            part,
            url: chosen.streaming_url,
            quality: chosen.quality,
            quality_name: chosen.quality_name,
            content_type_detail: chosen.content_type_detail,
            keys,
            keys_error,
            available_streams: list,
        });
    }

    Ok((
        WebStreamItemOutput {
            content_id: content_id.to_string(),
            content_type: kind,
            title: detail.title.clone(),
            device,
            total_parts,
            parts: part_outputs,
        },
        refreshed,
    ))
}

fn existing_web_download(
    output_dir: &Path,
    download_url: &str,
    content_id: &str,
    part: u32,
    total_parts: u32,
    keep_dcv: bool,
) -> Option<(PathBuf, u64, PathBuf)> {
    let dcv_path =
        resolve_dcv_path_from_url(output_dir, download_url, content_id, part, total_parts);
    let mp4_path = dcv::decrypted_path(&dcv_path);
    if keep_dcv {
        existing_non_empty_file(&dcv_path)
            .zip(existing_non_empty_file(&mp4_path))
            .map(|(dcv_bytes, _)| (dcv_path, dcv_bytes, mp4_path))
    } else {
        existing_non_empty_file(&mp4_path).map(|mp4_bytes| (mp4_path.clone(), mp4_bytes, mp4_path))
    }
}

fn existing_vr_download(
    output_dir: &Path,
    download: &DownloadLinkResponse,
    content_id: &str,
    part: u32,
    total_parts: u32,
) -> Result<Option<(PathBuf, u64)>> {
    let expected_path = wsdcf::resolve_download_output_path(
        output_dir,
        &download.content_info.redirect,
        content_id,
        part,
        total_parts,
        "video/mp4",
    )?;
    Ok(existing_non_empty_file(&expected_path).map(|bytes| (expected_path, bytes)))
}

fn existing_non_empty_file(path: &Path) -> Option<u64> {
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() > 0).then_some(meta.len())
}

pub(crate) struct WebDownloadItemRequest<'a> {
    pub gql_client: &'a DmmGqlClient,
    pub clearkey_client: &'a DmmClearKeyClient,
    pub auth_path: &'a Path,
    pub content_id: &'a str,
    pub kind: ContentKind,
    pub detail: &'a PurchaseDetailContent,
    pub summary: &'a PlaySummary,
    pub parts: &'a [u32],
    pub device: PlayDevice,
    pub quality_pref: &'a WebDownloadQualityPreference,
    pub output_dir: &'a Path,
    pub keep_dcv: bool,
    pub skip_existing: bool,
    pub json: bool,
    pub batch_prefix: Option<&'a str>,
}

pub(crate) async fn download_web_item_with_detail(
    request: WebDownloadItemRequest<'_>,
) -> Result<(WebDownloadItemOutput, Option<RefreshLevel>)> {
    let WebDownloadItemRequest {
        gql_client,
        clearkey_client,
        auth_path,
        content_id,
        kind,
        detail,
        summary,
        parts,
        device,
        quality_pref,
        output_dir,
        keep_dcv,
        skip_existing,
        json,
        batch_prefix,
    } = request;

    ensure_output_dir(output_dir)?;

    let prefix = batch_prefix.unwrap_or("");
    let mut refreshed = None;

    let resolved_dq = summary.validate_and_resolve_download_quality(device, quality_pref)?;
    let total_parts = summary.total_parts_for_download_quality(&resolved_dq);
    let chosen_quality = resolved_dq.quality;
    let mut part_outputs = Vec::with_capacity(parts.len());
    let mut key_devices = vec![device, default_device_for_kind(kind)];
    key_devices.dedup();
    let key_devices = key_devices.as_slice();

    for (idx, &part) in parts.iter().enumerate() {
        let spinner = make_spinner(format!(
            "{prefix}Fetching Web download URL for {content_id} part {part} ({}/{})...",
            idx + 1,
            parts.len()
        ));

        let url_res = gql_client
            .generate_video_download_url(auth_path, content_id, device, part, &chosen_quality)
            .await;

        let link_res = match url_res {
            Ok(res) => res,
            Err(err) => {
                spinner.finish_and_clear();
                return Err(err);
            }
        };
        refreshed = merge_refresh_level(refreshed, link_res.refreshed);
        let download_url = link_res.download_url;

        if skip_existing {
            let existing = existing_web_download(
                output_dir,
                &download_url,
                content_id,
                part,
                total_parts,
                keep_dcv,
            );
            if let Some((existing_path, existing_bytes, decrypted_path)) = existing {
                spinner.finish_and_clear();
                let out_str = existing_path.display().to_string();
                if !json {
                    println!(
                        "{prefix}{content_id} part {part}/{total_parts} ({chosen_quality}) -> {out_str} (skipped, already exists)"
                    );
                }
                part_outputs.push(WebDownloadPartOutput {
                    part,
                    quality: chosen_quality.clone(),
                    url: download_url,
                    output_path: out_str,
                    bytes_written: existing_bytes,
                    skipped: true,
                    decryption: DcvDecryption {
                        decrypted_path: Some(decrypted_path.display().to_string()),
                        ..DcvDecryption::default()
                    },
                });
                continue;
            }
        }

        spinner.set_message(format!(
            "{prefix}Connecting download for {content_id} part {part} ({chosen_quality})..."
        ));

        let pb_slot = ProgressSlot::new();
        let on_start = |out_path: &Path, total_bytes: u64| {
            spinner.finish_and_clear();
            if !json {
                println!(
                    "{prefix}{content_id} part {part}/{total_parts} ({chosen_quality}) -> {}",
                    out_path.display()
                );
            }
            pb_slot.start(total_bytes);
        };
        let on_progress = |done: u64, total: u64| {
            pb_slot.progress(done, total);
        };

        let mut decryption = DcvDecryption::default();
        let downloaded = if keep_dcv {
            gql_client
                .download_dcv_file(
                    &DcvRequest {
                        download_url: &download_url,
                        content_id,
                        part,
                        total_parts,
                        output_dir,
                    },
                    on_start,
                    on_progress,
                )
                .await
                .map(DcvStreamResult::NotStreamable)
        } else {
            let (decryption, refreshed) = (&mut decryption, &mut refreshed);
            let (spinner, quality) = (&spinner, &chosen_quality);
            gql_client
                .download_dcv_decrypted(
                    &DcvRequest {
                        download_url: &download_url,
                        content_id,
                        part,
                        total_parts,
                        output_dir,
                    },
                    skip_existing,
                    on_start,
                    on_progress,
                    |kids| async move {
                        spinner.set_message(format!(
                            "{prefix}Fetching keys for {content_id} part {part}..."
                        ));
                        let found = find_stream_keys(
                            &StreamKeySearch {
                                gql_client,
                                clearkey_client,
                                auth_path,
                                content_id,
                                devices: key_devices,
                                part,
                                quality,
                            },
                            &kids,
                            refreshed,
                        )
                        .await;

                        if !json && let Err(err) = &found {
                            spinner.suspend(|| {
                                eprintln!(
                                    "Warning [{content_id} part {part}]: saving the encrypted .dcv, no keys: {err:#}"
                                );
                            });
                        }
                        let (stream_url, keys) = found?;
                        decryption.stream_url = Some(stream_url);
                        decryption.keys = keys.clone();
                        Ok(keys)
                    },
                )
                .await
        };

        spinner.finish_and_clear();
        pb_slot.finish();

        let print_saved = |file: &DcvDownloadResult| {
            if !json {
                println!(
                    "  Saved {} ({})",
                    file.output_path,
                    wsdcf::format_bytes(file.bytes_written)
                );
            }
        };
        let mut skipped = false;
        let downloaded = match downloaded? {
            DcvStreamResult::Decrypted(file) => {
                print_saved(&file);
                decryption.decrypted_path = Some(file.output_path.clone());
                file
            }
            DcvStreamResult::Skipped(file) => {
                skipped = true;
                decryption.decrypted_path = Some(file.output_path.clone());
                if !json {
                    println!(
                        "{prefix}{content_id} part {part}/{total_parts} ({chosen_quality}) -> {} (skipped, already exists)",
                        file.output_path
                    );
                }
                file
            }
            DcvStreamResult::NoKeys(file, err) => {
                print_saved(&file);
                decryption.decrypt_error = Some(format!("{err:#}"));
                file
            }
            DcvStreamResult::NotStreamable(file) => {
                print_saved(&file);
                let spinner = make_spinner(format!(
                    "{prefix}Decrypting {content_id} part {part} ({}/{})...",
                    idx + 1,
                    parts.len()
                ));
                let (result, key_refreshed) = decrypt_web_download(&WebDownloadDecryptRequest {
                    search: StreamKeySearch {
                        gql_client,
                        clearkey_client,
                        auth_path,
                        content_id,
                        devices: key_devices,
                        part,
                        quality: &chosen_quality,
                    },
                    dcv_path: Path::new(&file.output_path),
                })
                .await;
                spinner.finish_and_clear();
                refreshed = merge_refresh_level(refreshed, key_refreshed);
                decryption = result;
                if !json && let Some(path) = &decryption.decrypted_path {
                    println!("  Decrypted {path}");
                }
                file
            }
        };
        if !json && let Some(err) = &decryption.decrypt_error {
            eprintln!(
                "Warning [{content_id} part {part}]: kept the encrypted .dcv, could not decrypt it: {err}"
            );
        }

        part_outputs.push(WebDownloadPartOutput {
            part,
            quality: chosen_quality.clone(),
            url: download_url,
            output_path: downloaded.output_path,
            bytes_written: downloaded.bytes_written,
            skipped,
            decryption,
        });
    }

    Ok((
        WebDownloadItemOutput {
            content_id: content_id.to_string(),
            content_type: kind,
            title: detail.title.clone(),
            device,
            quality: chosen_quality,
            total_parts,
            parts: part_outputs,
        },
        refreshed,
    ))
}

async fn run_vr(ctx: &AppContext, action: VrCommand) -> Result<()> {
    match action {
        VrCommand::Stream { action } => run_stream(ctx, action).await,
        VrCommand::Download { action } => run_download(ctx, action).await,
    }
}

async fn pick_wsdcf_path(file: Option<PathBuf>, json: bool) -> Result<Option<PathBuf>> {
    match file {
        Some(p) => Ok(Some(p)),
        None if std::io::stdin().is_terminal() => match tui::download::pick_wsdcf_file().await? {
            Some(p) => Ok(Some(p)),
            None => {
                if !json {
                    println!("Canceled.");
                }
                Ok(None)
            }
        },
        None => bail!("Missing <FILE> path (required in non-interactive mode)"),
    }
}

async fn wsdcf_info_cmd(ctx: &AppContext, file: Option<PathBuf>) -> Result<()> {
    let Some(path) = pick_wsdcf_path(file, ctx.json_output()).await? else {
        return Ok(());
    };
    let info = wsdcf::inspect_file(&path)?;
    print_wsdcf_info(&info, ctx.json_output())
}

async fn wsdcf_decrypt_cmd(
    ctx: &AppContext,
    file: Option<PathBuf>,
    key: Option<String>,
    output_dir: Option<PathBuf>,
) -> Result<()> {
    let interactive = std::io::stdin().is_terminal();
    let interactive_wizard = interactive && file.is_none() && key.is_none() && output_dir.is_none();

    let Some(path) = pick_wsdcf_path(file, ctx.json_output()).await? else {
        return Ok(());
    };

    let info = wsdcf::inspect_file(&path)?;

    let provided_key = key.as_deref().map(str::trim).filter(|k| !k.is_empty());
    let key_bytes = match provided_key {
        Some(raw) => wsdcf::parse_aes128_key(raw)?,
        None if interactive_wizard => {
            match tui::download::prompt_decryption_key(&path, info.rights_issuer().is_some())
                .await?
            {
                KeyInput::Provided(k) => k,
                KeyInput::AutoFetch => fetch_wsdcf_rights_key(&ctx.auth_file_path(), &info).await?,
                KeyInput::Canceled => {
                    if !ctx.json_output() {
                        println!("Canceled.");
                    }
                    return Ok(());
                }
            }
        }
        None => fetch_wsdcf_rights_key(&ctx.auth_file_path(), &info).await?,
    };

    let resolved_output_dir = if interactive_wizard {
        let default_dir = wsdcf::default_output_dir(&path);
        match tui::download::prompt_output_dir(&default_dir).await? {
            OutputDirSelection::Default => None,
            OutputDirSelection::Custom(dir) => Some(dir),
            OutputDirSelection::Canceled => {
                if !ctx.json_output() {
                    println!("Canceled.");
                }
                return Ok(());
            }
        }
    } else {
        output_dir
    };

    let total_bytes = info.file_size.saturating_sub(info.data_offset);
    let result = decrypt_wsdcf_with_progress(
        &path,
        &key_bytes,
        resolved_output_dir.as_deref(),
        total_bytes,
    )
    .await?;
    print_wsdcf_decrypt_result(&result, ctx.json_output())
}

async fn run_download(ctx: &AppContext, action: DownloadCommand) -> Result<()> {
    match action {
        DownloadCommand::Info { file } => wsdcf_info_cmd(ctx, file).await,
        DownloadCommand::Decrypt {
            file,
            key,
            output_dir,
        } => wsdcf_decrypt_cmd(ctx, file, key, output_dir).await,
        DownloadCommand::Get {
            content_id,
            parts,
            quality,
            output_dir,
            skip_existing,
        } => {
            let content_id = checked_id(&content_id)?;

            let out_dir = resolve_output_dir(output_dir)?;

            let auth_path = ctx.auth_file_path();
            let auth_client = DmmAuthClient::new()?;
            let lib_client = DmmLibraryClient::new()?;
            let dl_client = DmmDownloadClient::new()?;

            let spinner = make_spinner(format!("Fetching metadata for {content_id}..."));
            let resolved = lib_client
                .get_purchase_detail(&auth_path, content_id, ContentFilter::Vr)
                .await;
            spinner.finish_and_clear();
            let resolved = resolved?;

            let total_parts = resolved.detail.total_parts().unwrap_or(1);
            let selected_parts = parse_part_selection(&parts, total_parts)?;

            let (output, dl_refreshed) =
                download_and_decrypt_item_with_detail(VrDownloadItemRequest {
                    dl_client: &dl_client,
                    auth_client: &auth_client,
                    auth_path: &auth_path,
                    content_id,
                    detail: &resolved.detail,
                    parts: &selected_parts,
                    quality_pref: quality,
                    output_dir: &out_dir,
                    skip_existing,
                    json: ctx.json_output(),
                    batch_prefix: None,
                })
                .await?;

            announce_refresh(merge_refresh_level(resolved.refreshed, dl_refreshed));

            if ctx.json_output() {
                print_json(&output)?;
            }
            Ok(())
        }
        DownloadCommand::Batch {
            items,
            all,
            quality,
            output_dir,
            skip_existing,
        } => {
            let out_dir = resolve_output_dir(output_dir)?;

            let json = ctx.json_output();
            let auth_path = ctx.auth_file_path();
            let auth_client = DmmAuthClient::new()?;
            let lib_client = DmmLibraryClient::new()?;
            let dl_client = DmmDownloadClient::new()?;

            let mut latest_refresh = None;
            let (targets, targets_refresh) =
                batch_targets(&lib_client, &auth_path, all, &items, ContentFilter::Vr).await?;
            latest_refresh = merge_refresh_level(latest_refresh, targets_refresh);
            let targets: Vec<String> = targets.into_iter().map(|(id, _)| id).collect();

            if targets.is_empty() {
                if json {
                    let empty = DownloadBatchOutput {
                        items: Vec::new(),
                        errors: Vec::new(),
                    };
                    print_json(&empty)?;
                } else {
                    println!("No VR videos selected.");
                }
                return Ok(());
            }

            let mut batch_out = DownloadBatchOutput {
                items: Vec::new(),
                errors: Vec::new(),
            };
            let total_videos = targets.len();

            for (idx, content_id) in targets.into_iter().enumerate() {
                let video_num = idx + 1;
                let prefix = format!("[{video_num}/{total_videos}] ");
                let spinner = make_spinner(format!("{prefix}Fetching details for {content_id}..."));
                let resolved = lib_client
                    .get_purchase_detail(&auth_path, &content_id, ContentFilter::Vr)
                    .await;
                spinner.finish_and_clear();

                let resolved = match resolved {
                    Ok(res) => res,
                    Err(err) => {
                        push_download_batch_error(&mut batch_out.errors, json, &content_id, &err);
                        continue;
                    }
                };
                latest_refresh = merge_refresh_level(latest_refresh, resolved.refreshed);

                let total_parts = resolved.detail.total_parts().unwrap_or(1);
                let all_parts: Vec<u32> = (1..=total_parts).collect();

                let outcome = download_and_decrypt_item_with_detail(VrDownloadItemRequest {
                    dl_client: &dl_client,
                    auth_client: &auth_client,
                    auth_path: &auth_path,
                    content_id: &content_id,
                    detail: &resolved.detail,
                    parts: &all_parts,
                    quality_pref: quality,
                    output_dir: &out_dir,
                    skip_existing,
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
                        push_download_batch_error(&mut batch_out.errors, json, &content_id, &err);
                    }
                }
            }

            announce_refresh(latest_refresh);

            if json {
                print_json(&batch_out)?;
            }

            if !batch_out.errors.is_empty() {
                bail!(
                    "Batch completed with {} error(s) out of {} video(s)",
                    batch_out.errors.len(),
                    batch_out.items.len() + batch_out.errors.len()
                );
            }
            Ok(())
        }
    }
}

pub(crate) struct VrDownloadItemRequest<'a> {
    pub dl_client: &'a DmmDownloadClient,
    pub auth_client: &'a DmmAuthClient,
    pub auth_path: &'a Path,
    pub content_id: &'a str,
    pub detail: &'a PurchaseDetailContent,
    pub parts: &'a [u32],
    pub quality_pref: DownloadQualityPreference,
    pub output_dir: &'a Path,
    pub skip_existing: bool,
    pub json: bool,
    pub batch_prefix: Option<&'a str>,
}

pub(crate) async fn download_and_decrypt_item_with_detail(
    request: VrDownloadItemRequest<'_>,
) -> Result<(DownloadItemOutput, Option<RefreshLevel>)> {
    let VrDownloadItemRequest {
        dl_client,
        auth_client,
        auth_path,
        content_id,
        detail,
        parts,
        quality_pref,
        output_dir,
        skip_existing,
        json,
        batch_prefix,
    } = request;
    ensure_output_dir(output_dir)?;

    let total_parts = detail.total_parts().unwrap_or(1);
    let available = available_download_qualities(detail);
    let resolved_quality = resolve_download_quality(content_id, quality_pref, &available)?;
    let prefix = batch_prefix.unwrap_or("");

    let mut refreshed = None;
    let mut part_outputs = Vec::with_capacity(parts.len());

    for (idx, &part) in parts.iter().enumerate() {
        let spinner = make_spinner(format!(
            "{prefix}Fetching download URL for {content_id} part {part} ({}/{})...",
            idx + 1,
            parts.len()
        ));
        let link_res = dl_client
            .get_vr_download_link(auth_path, content_id, part, resolved_quality)
            .await;
        let link_res = match link_res {
            Ok(res) => res,
            Err(err) => {
                spinner.finish_and_clear();
                return Err(err);
            }
        };
        refreshed = merge_refresh_level(refreshed, link_res.refreshed);
        let auth_url = link_res.download.authenticated_url()?;

        if skip_existing
            && let Some((expected_path, existing_bytes)) = existing_vr_download(
                output_dir,
                &link_res.download,
                content_id,
                part,
                total_parts,
            )?
        {
            spinner.finish_and_clear();
            let output_path = expected_path.display().to_string();
            if !json {
                println!(
                    "{prefix}{content_id} part {part}/{total_parts} ({resolved_quality}) -> {output_path} (skipped, already exists)"
                );
            }
            part_outputs.push(DownloadPartOutput {
                part,
                url: auth_url,
                output_path,
                content_type: String::new(),
                uri: String::new(),
                encrypted_bytes: 0,
                decrypted_bytes: existing_bytes,
                skipped: true,
                content_info: link_res.download.content_info,
                cookie_info: link_res.download.cookie_info,
            });
            continue;
        }

        spinner.set_message(format!(
            "{prefix}Connecting stream for {content_id} part {part}..."
        ));

        let pb_slot = ProgressSlot::new();
        let decrypted = wsdcf::download_and_decrypt_stream(
            &wsdcf::DownloadDecryptRequest {
                auth_client,
                auth_path,
                download: &link_res.download,
                content_id,
                part,
                total_parts,
                output_dir,
            },
            |stage| {
                spinner.set_message(format!("{prefix}{content_id} part {part}: {stage}"));
            },
            |out_path, total_bytes| {
                spinner.finish_and_clear();
                if !json {
                    println!(
                        "{prefix}{content_id} part {part}/{total_parts} ({resolved_quality}) -> {}",
                        out_path.display()
                    );
                }
                pb_slot.start(total_bytes);
            },
            |done, total| {
                pb_slot.progress(done, total);
            },
        )
        .await;

        spinner.finish_and_clear();
        pb_slot.finish();

        let decrypted = decrypted?;
        if !json {
            println!(
                "  Saved {} ({})",
                decrypted.output_path,
                wsdcf::format_bytes(decrypted.decrypted_bytes)
            );
        }

        part_outputs.push(DownloadPartOutput {
            part,
            url: auth_url,
            output_path: decrypted.output_path,
            content_type: decrypted.content_type,
            uri: decrypted.uri,
            encrypted_bytes: decrypted.encrypted_bytes,
            decrypted_bytes: decrypted.decrypted_bytes,
            skipped: false,
            content_info: link_res.download.content_info,
            cookie_info: link_res.download.cookie_info,
        });
    }

    Ok((
        DownloadItemOutput {
            content_id: content_id.to_string(),
            content_type: ContentKind::Vr,
            title: detail.title.clone(),
            total_parts,
            quality: resolved_quality,
            parts: part_outputs,
        },
        refreshed,
    ))
}

async fn resolve_email(
    email: Option<String>,
    interactive: bool,
    json: bool,
) -> Result<Option<String>> {
    match email {
        Some(e) if !e.trim().is_empty() => Ok(Some(e.trim().to_string())),
        Some(_) => bail!("Email cannot be empty"),
        None if interactive => match tui::auth::prompt_email(None).await {
            Ok(Some(e)) => Ok(Some(e)),
            Ok(None) | Err(InquireError::OperationInterrupted) => {
                if !json {
                    println!("Login canceled.");
                }
                Ok(None)
            }
            Err(err) => Err(err.into()),
        },
        None => bail!("Missing --email (required in non-interactive mode)"),
    }
}

async fn resolve_password(
    password: Option<String>,
    interactive: bool,
    json: bool,
) -> Result<Option<String>> {
    match password {
        Some(p) if !p.is_empty() => Ok(Some(p)),
        Some(_) => bail!("Password cannot be empty"),
        None if interactive => match tui::auth::prompt_password().await {
            Ok(Some(p)) => Ok(Some(p)),
            Ok(None) | Err(InquireError::OperationInterrupted) => {
                if !json {
                    println!("Login canceled.");
                }
                Ok(None)
            }
            Err(err) => Err(err.into()),
        },
        None => bail!("Missing --password (required in non-interactive mode)"),
    }
}

async fn auth_login_cmd(
    auth_path: &Path,
    json: bool,
    email: Option<String>,
    password: Option<String>,
) -> Result<()> {
    let interactive = std::io::stdin().is_terminal();
    let Some(email) = resolve_email(email, interactive, json).await? else {
        return Ok(());
    };
    let Some(password) = resolve_password(password, interactive, json).await? else {
        return Ok(());
    };

    let client = DmmAuthClient::new()?;
    let spinner = make_spinner("Authenticating with DMM and exchanging session token...");
    let result = client.login(&email, &password).await;
    spinner.finish_and_clear();

    let session = result?;
    let saved_path = auth::save_session(auth_path, &session)?;

    if json {
        let out = AuthActionOutput::logged_in(session, saved_path.display().to_string());
        print_json(&out)?;
    } else {
        println!(
            "Logged in as '{}' (user_id: {}).",
            session.email, session.user_id
        );
        println!("Session token expires: {}", session.expires_at.to_rfc3339());
        println!("Saved session to {}", saved_path.display());
    }
    Ok(())
}

fn auth_logout_cmd(auth_path: &Path, json: bool) -> Result<()> {
    let removed = auth::delete_session(auth_path)?;
    if json {
        let out = AuthActionOutput::logged_out(removed, auth_path.display().to_string());
        print_json(&out)?;
    } else if removed {
        println!("Logged out (removed {}).", auth_path.display());
    } else {
        println!(
            "Already logged out (no session found at {}).",
            auth_path.display()
        );
    }
    Ok(())
}

async fn auth_refresh_cmd(auth_path: &Path, json: bool) -> Result<()> {
    let client = DmmAuthClient::new()?;
    let spinner = make_spinner("Forcing DMM token refresh (Level 1 + Level 2)...");
    let result = client.force_refresh_session(auth_path).await;
    spinner.finish_and_clear();

    let outcome = result?;
    let session = &outcome.session;
    if json {
        let out = AuthActionOutput::refreshed(&outcome, auth_path.display().to_string());
        print_json(&out)?;
    } else {
        println!(
            "Refreshed session for '{}' (user_id: {}).",
            session.email, session.user_id
        );
        println!("Session token expires: {}", session.expires_at.to_rfc3339());
        if let Some(base_exp) = session.base_expires_at {
            println!("Base token expires:    {}", base_exp.to_rfc3339());
        }
        println!("Updated {}", auth_path.display());
    }
    Ok(())
}

async fn run_auth(ctx: &AppContext, action: AuthCommand) -> Result<()> {
    let auth_path = ctx.auth_file_path();
    let json = ctx.json_output();

    match action {
        AuthCommand::Login { email, password } => {
            auth_login_cmd(&auth_path, json, email, password).await
        }
        AuthCommand::Logout => auth_logout_cmd(&auth_path, json),
        AuthCommand::Refresh => auth_refresh_cmd(&auth_path, json).await,
        AuthCommand::Status => print_auth_info(&auth_path, json),
    }
}

pub(crate) fn print_wsdcf_info(info: &WsdcfInfo, json: bool) -> Result<()> {
    if json {
        print_json(&info)?;
        return Ok(());
    }

    println!("WSDCF Info: {}", info.path);
    println!("  File size:    {}", wsdcf::format_bytes(info.file_size));
    println!("  DCF version:  {}", info.version);
    println!("  Content type: {}", info.r#type);
    println!("  Content URI:  {}", info.uri);
    println!("  Header len:   {} bytes", info.header_len);
    println!("  Content len:  {}", wsdcf::format_bytes(info.content_len));
    println!(
        "  Data offset:  {} bytes (0x{:x})",
        info.data_offset, info.data_offset
    );
    println!("  IV (16B hex): {}", info.iv);

    if !info.headers.is_empty() {
        println!("  Headers:");
        let max_key_len = info.headers.iter().map(|h| h.name.len()).max().unwrap_or(0);
        for entry in &info.headers {
            if entry.name.is_empty() {
                println!("    {}", entry.value);
            } else {
                println!(
                    "    {:width$}  {}",
                    format!("{}:", entry.name),
                    entry.value,
                    width = max_key_len + 1
                );
            }
        }
    }
    Ok(())
}

pub(crate) async fn fetch_wsdcf_rights_key(auth_path: &Path, info: &WsdcfInfo) -> Result<[u8; 16]> {
    let rights_url = info.rights_issuer().ok_or_else(|| {
        anyhow::anyhow!(
            "WSDCF file is missing a 'Rights-Issuer' header; provide the decryption key manually"
        )
    })?;

    let spinner = make_spinner("Fetching decryption key from Rights-Issuer...");
    let fetched = rights::fetch_rights_key_value(auth_path, rights_url).await;
    spinner.finish_and_clear();

    let raw_key = fetched?;
    wsdcf::parse_aes128_key(&raw_key).with_context(|| {
        format!("Rights endpoint {rights_url} returned an invalid AES-128 <KeyValue>")
    })
}

pub(crate) async fn decrypt_wsdcf_with_progress(
    input_path: &Path,
    key: &[u8; 16],
    output_dir: Option<&Path>,
    total_bytes: u64,
) -> Result<WsdcfDecryptResult> {
    let pb = decryption_progress(total_bytes);

    let input_owned = input_path.to_path_buf();
    let key_owned = *key;
    let output_dir_owned = output_dir.map(Path::to_path_buf);
    let pb_clone = pb.clone();

    let res = tokio::task::spawn_blocking(move || {
        wsdcf::decrypt_file(
            &input_owned,
            &key_owned,
            output_dir_owned.as_deref(),
            |done, total| {
                pb_clone.set_length(total);
                pb_clone.set_position(done);
            },
        )
    })
    .await?;

    pb.finish_and_clear();
    res
}

pub(crate) fn print_wsdcf_decrypt_result(result: &WsdcfDecryptResult, json: bool) -> Result<()> {
    if json {
        print_json(&result)?;
        return Ok(());
    }

    println!("Decrypted WSDCF:");
    println!("  Input:        {}", result.input_path);
    println!("  Output:       {}", result.output_path);
    println!("  Content type: {}", result.content_type);
    println!(
        "  Size:         {}",
        wsdcf::format_bytes(result.decrypted_bytes)
    );
    Ok(())
}

pub(crate) fn print_auth_info(auth_path: &Path, json: bool) -> Result<()> {
    let session = auth::load_session(auth_path)?;
    if json {
        let file = auth_path.display().to_string();
        let out = match session {
            Some(s) => AuthInfoOutput::from_session(s, file),
            None => AuthInfoOutput::logged_out(file),
        };
        print_json(&out)?;
        return Ok(());
    }

    match session {
        Some(session) => print_auth_session(&session, auth_path),
        None => {
            println!("Status: not logged in");
            println!("File:   {} (not present)", auth_path.display());
        }
    }
    Ok(())
}

fn print_auth_session(session: &auth::AuthSession, auth_path: &Path) {
    let validity = if session.is_expired() {
        "expired — will auto-refresh on next request"
    } else {
        "valid"
    };
    println!("Status:          logged in ({validity})");
    println!("Email:           {}", session.email);
    println!("User ID:         {}", session.user_id);
    println!("Scope:           {}", session.scope);
    println!("Token type:      {}", session.token_type);
    println!("Session expires: {}", session.expires_at.to_rfc3339());
    if let Some(base_exp) = session.base_expires_at {
        println!("Base expires:    {}", base_exp.to_rfc3339());
    }
    println!(
        "Refresh token:   {}",
        if session.refresh_token.is_empty() {
            "missing"
        } else {
            "present"
        }
    );
    println!("File:            {}", auth_path.display());
}

async fn run_library(ctx: &AppContext, action: LibraryCommand) -> Result<()> {
    let json = ctx.json_output();

    match action {
        LibraryCommand::List {
            content_type,
            limit,
            order,
            page,
            all,
        } => {
            let client = DmmLibraryClient::new()?;
            let result = if all {
                let page_size = limit.unwrap_or(100);
                let spinner = make_spinner(format!(
                    "Fetching all purchased {} library pages...",
                    content_type.label()
                ));
                let res = client
                    .list_all_purchases(
                        &ctx.auth_file_path(),
                        content_type,
                        &order,
                        page_size,
                        |kind, p, total| match total {
                            Some(t) => spinner
                                .set_message(format!("Fetching {kind} library (page {p}/{t})...")),
                            None => spinner.set_message(format!("Fetching {kind} library...")),
                        },
                    )
                    .await;
                spinner.finish_and_clear();
                res?
            } else {
                let query = PurchaseListQuery {
                    limit: limit.unwrap_or(10),
                    order,
                    page,
                };
                let spinner = make_spinner(format!(
                    "Fetching {} library (page {})...",
                    content_type.label(),
                    query.page
                ));
                let res = client
                    .list_purchases(&ctx.auth_file_path(), content_type, &query)
                    .await;
                spinner.finish_and_clear();
                res?
            };

            announce_refresh(result.refreshed);

            if json {
                print_json(&result.content)?;
            } else if all {
                print_purchase_list_all(&result.content, content_type);
            } else {
                print_purchase_list(&result.content, content_type, page);
            }
            Ok(())
        }
        LibraryCommand::Get {
            content_id,
            content_type,
        } => {
            let content_id = checked_id(&content_id)?;

            let client = DmmLibraryClient::new()?;
            let spinner = make_spinner(format!("Fetching details for {content_id}..."));
            let result = client
                .get_purchase_detail(&ctx.auth_file_path(), content_id, content_type)
                .await;
            spinner.finish_and_clear();

            let result = result?;
            announce_refresh(result.refreshed);

            if json {
                print_json(&result.detail)?;
            } else {
                print_purchase_detail(content_id, result.kind, &result.detail);
            }
            Ok(())
        }
    }
}

struct StreamKeySearch<'a> {
    gql_client: &'a DmmGqlClient,
    clearkey_client: &'a DmmClearKeyClient,
    auth_path: &'a Path,
    content_id: &'a str,
    devices: &'a [PlayDevice],
    part: u32,
    quality: &'a str,
}

struct WebDownloadDecryptRequest<'a> {
    search: StreamKeySearch<'a>,
    dcv_path: &'a Path,
}

async fn decrypt_web_download(
    request: &WebDownloadDecryptRequest<'_>,
) -> (DcvDecryption, Option<RefreshLevel>) {
    let dcv_path = request.dcv_path;
    let mut out = DcvDecryption::default();
    let mut refreshed = None;
    let result: Result<PathBuf> = async {
        let kids = dcv::read_kids(dcv_path)?;
        if kids.is_empty() {
            bail!("the file is not encrypted");
        }

        let (stream_url, keys) = find_stream_keys(&request.search, &kids, &mut refreshed).await?;
        out.stream_url = Some(stream_url);
        out.keys = keys.clone();

        let input = dcv_path.to_path_buf();
        tokio::task::spawn_blocking(move || dcv::decrypt_file(&input, &keys))
            .await
            .context("Decryption task failed")?
    }
    .await;

    match result {
        Ok(path) => out.decrypted_path = Some(path.display().to_string()),
        Err(err) => out.decrypt_error = Some(format!("{err:#}")),
    }
    (out, refreshed)
}

async fn find_stream_keys(
    search: &StreamKeySearch<'_>,
    kids: &BTreeSet<String>,
    refreshed: &mut Option<RefreshLevel>,
) -> Result<(String, ContentKeys)> {
    let StreamKeySearch {
        gql_client,
        clearkey_client,
        auth_path,
        content_id,
        devices,
        part,
        quality,
    } = *search;
    let mut last_error = None;
    let mut other_qualities = Vec::new();
    let mut tried = BTreeSet::new();
    let mut requests: Vec<Option<(PlayDevice, VideoCodec)>> = Vec::new();
    for &device in devices {
        for codec in [VideoCodec::Avc, VideoCodec::Vp9] {
            requests.push(Some((device, codec)));
        }
    }
    requests.push(None);
    for request in requests {
        let streams = match request {
            Some((device, codec)) => {
                let capability =
                    build_web_playback_capability(AudioCodec::Aac, codec, BitsPerChannel::Bpc8);
                match gql_client
                    .generate_video_streaming_url(auth_path, content_id, device, part, &capability)
                    .await
                {
                    Ok(res) => {
                        *refreshed = merge_refresh_level(*refreshed, res.refreshed);
                        collect_same_quality(
                            &res.streaming_info_list,
                            quality,
                            &mut other_qualities,
                        )
                    }
                    Err(err) => {
                        last_error = Some(err);
                        continue;
                    }
                }
            }
            None => std::mem::take(&mut other_qualities),
        };
        for stream in streams {
            if !tried.insert(stream.streaming_url.clone()) {
                continue;
            }
            match clearkey_client
                .fetch_content_keys(auth_path, &stream.streaming_url)
                .await
            {
                Ok(keys) if kids.iter().all(|kid| keys.contains_key(kid)) => {
                    return Ok((stream.streaming_url, keys));
                }
                Ok(_) => {}
                Err(err) => last_error = Some(err),
            }
        }
    }
    let mut wanted = String::new();
    for kid in kids {
        if !wanted.is_empty() {
            wanted.push_str(", ");
        }
        wanted.push_str(kid);
    }
    let message = format!("no ClearKey stream has the key(s) for KID {wanted}");
    Err(match last_error {
        Some(err) => err.context(message),
        None => anyhow::anyhow!(message),
    })
}

fn collect_same_quality(
    list: &[StreamingInfo],
    quality: &str,
    other_qualities: &mut Vec<StreamingInfo>,
) -> Vec<StreamingInfo> {
    let (same, mut other): (Vec<_>, Vec<_>) = sort_streaming_infos_desc(list)
        .into_iter()
        .partition(|s| s.quality.eq_ignore_ascii_case(quality));
    if other.iter().any(|s| s.quality.eq_ignore_ascii_case("auto")) {
        other.retain(|s| s.quality.eq_ignore_ascii_case("auto"));
    }
    other_qualities.extend(other);
    same
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamOutputMode {
    Urls,
    Csv,
    Json,
}

impl StreamOutputMode {
    fn from_flags(json: bool, csv: bool) -> Result<Self> {
        match (json, csv) {
            (true, true) => bail!("--json and --csv can't be used together"),
            (true, false) => Ok(Self::Json),
            (false, true) => Ok(Self::Csv),
            (false, false) => Ok(Self::Urls),
        }
    }
}

#[derive(Serialize)]
struct StreamCsvRow<'a> {
    content: &'a str,
    part: u32,
    url: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    keys: Option<String>,
}

pub(crate) struct StreamEmitter {
    mode: StreamOutputMode,
    with_keys: bool,
    csv_header_written: bool,
}

impl StreamEmitter {
    pub(crate) fn new(mode: StreamOutputMode) -> Self {
        Self {
            mode,
            with_keys: false,
            csv_header_written: false,
        }
    }

    pub(crate) fn with_keys(mode: StreamOutputMode) -> Self {
        Self {
            with_keys: true,
            ..Self::new(mode)
        }
    }

    fn is_json(&self) -> bool {
        self.mode == StreamOutputMode::Json
    }

    fn ensure_csv_header(&mut self, spinner: &ProgressBar) -> Result<()> {
        if self.mode == StreamOutputMode::Csv && !self.csv_header_written {
            spinner.suspend(|| {
                let mut wtr = csv::WriterBuilder::new()
                    .has_headers(false)
                    .from_writer(std::io::stdout());
                wtr.write_record(csv_header(self.with_keys))?;
                wtr.flush()?;
                Ok::<_, anyhow::Error>(())
            })?;
            self.csv_header_written = true;
        }
        Ok(())
    }

    pub(crate) fn emit_part(
        &mut self,
        spinner: &ProgressBar,
        content_id: &str,
        part: u32,
        url: &str,
        keys: Option<&ContentKeys>,
    ) -> Result<()> {
        match self.mode {
            StreamOutputMode::Urls => {
                spinner.suspend(|| {
                    println!("{}", stream_url_line(url, keys));
                    let _ = std::io::stdout().flush();
                });
            }
            StreamOutputMode::Csv => {
                self.ensure_csv_header(spinner)?;
                spinner.suspend(|| {
                    let mut wtr = csv::WriterBuilder::new()
                        .has_headers(false)
                        .from_writer(std::io::stdout());
                    wtr.serialize(StreamCsvRow {
                        content: content_id,
                        part,
                        url,
                        keys: self.with_keys.then(|| {
                            keys.map(|keys| key_pairs_joined(keys, " "))
                                .unwrap_or_default()
                        }),
                    })?;
                    wtr.flush()?;
                    Ok::<_, anyhow::Error>(())
                })?;
            }
            StreamOutputMode::Json => {}
        }
        Ok(())
    }
}

fn csv_header(with_keys: bool) -> &'static [&'static str] {
    if with_keys {
        &["content", "part", "url", "keys"]
    } else {
        &["content", "part", "url"]
    }
}

fn key_pairs_joined(keys: &ContentKeys, separator: &str) -> String {
    let mut joined = String::new();
    for (kid, key) in keys {
        if !joined.is_empty() {
            joined.push_str(separator);
        }
        joined.push_str(kid);
        joined.push(':');
        joined.push_str(key);
    }
    joined
}

fn stream_url_line(url: &str, keys: Option<&ContentKeys>) -> String {
    let mut line = url.to_string();
    if let Some(keys) = keys {
        for (kid, key) in keys {
            line.push('\t');
            line.push_str(kid);
            line.push(':');
            line.push_str(key);
        }
    }
    line
}

async fn run_stream(ctx: &AppContext, action: StreamCommand) -> Result<()> {
    let json = ctx.json_output();
    let auth_path = ctx.auth_file_path();
    let lib_client = DmmLibraryClient::new()?;
    let stream_client = DmmStreamClient::new()?;

    match action {
        StreamCommand::Get {
            content_id,
            parts,
            quality,
            content_type,
            csv,
        } => {
            let mode = StreamOutputMode::from_flags(json, csv)?;

            let content_id = checked_id(&content_id)?;

            let spinner = make_spinner(format!("Fetching metadata for {content_id}..."));
            let resolved = lib_client
                .get_purchase_detail(&auth_path, content_id, content_type)
                .await;
            spinner.finish_and_clear();
            let resolved = resolved?;

            let total_parts = resolved.detail.total_parts().unwrap_or(1);
            let selected_parts = parse_part_selection(&parts, total_parts)?;

            let spinner = make_spinner(format!(
                "Fetching stream link(s) for {content_id} ({} part(s))...",
                selected_parts.len()
            ));
            let mut emitter = StreamEmitter::new(mode);
            let res = fetch_stream_item_with_detail(VrStreamItemRequest {
                stream_client: &stream_client,
                auth_path: &auth_path,
                content_id,
                kind: resolved.kind,
                detail: &resolved.detail,
                parts: &selected_parts,
                quality_pref: quality,
                spinner: &spinner,
                emitter: &mut emitter,
                label: &format!("Fetching {content_id}"),
            })
            .await;
            spinner.finish_and_clear();

            let (output, stream_refreshed) = res?;
            announce_refresh(merge_refresh_level(resolved.refreshed, stream_refreshed));

            if mode == StreamOutputMode::Json {
                print_json(&output)?;
            }
            Ok(())
        }
        StreamCommand::Batch {
            items,
            all,
            quality,
            content_type,
            csv,
        } => {
            let mode = StreamOutputMode::from_flags(json, csv)?;

            let mut latest_refresh = None;
            let (targets, targets_refresh) =
                batch_targets(&lib_client, &auth_path, all, &items, content_type).await?;
            latest_refresh = merge_refresh_level(latest_refresh, targets_refresh);

            let mut emitter = StreamEmitter::new(mode);
            if targets.is_empty() {
                match mode {
                    StreamOutputMode::Json => {
                        let empty = StreamBatchOutput {
                            items: Vec::new(),
                            errors: Vec::new(),
                        };
                        print_json(&empty)?;
                    }
                    StreamOutputMode::Csv => {
                        let dummy = ProgressBar::hidden();
                        emitter.ensure_csv_header(&dummy)?;
                    }
                    StreamOutputMode::Urls => {}
                }
                return Ok(());
            }

            let mut batch_out = StreamBatchOutput {
                items: Vec::new(),
                errors: Vec::new(),
            };
            let total_videos = targets.len();
            let spinner = make_spinner(format!("Processing batch (0/{total_videos})..."));

            for (idx, (content_id, filter)) in targets.into_iter().enumerate() {
                let video_num = idx + 1;
                spinner.set_message(format!(
                    "[{video_num}/{total_videos}] Fetching details for {content_id}..."
                ));

                let resolved = match lib_client
                    .get_purchase_detail(&auth_path, &content_id, filter)
                    .await
                {
                    Ok(res) => res,
                    Err(err) => {
                        push_stream_batch_error(
                            &mut batch_out.errors,
                            &spinner,
                            mode,
                            content_id,
                            &err,
                        );
                        continue;
                    }
                };
                latest_refresh = merge_refresh_level(latest_refresh, resolved.refreshed);

                let total_parts = resolved.detail.total_parts().unwrap_or(1);
                let all_parts: Vec<u32> = (1..=total_parts).collect();

                match fetch_stream_item_with_detail(VrStreamItemRequest {
                    stream_client: &stream_client,
                    auth_path: &auth_path,
                    content_id: &content_id,
                    kind: resolved.kind,
                    detail: &resolved.detail,
                    parts: &all_parts,
                    quality_pref: quality,
                    spinner: &spinner,
                    emitter: &mut emitter,
                    label: &format!("[{video_num}/{total_videos}] {content_id}"),
                })
                .await
                {
                    Ok((out, refreshed)) => {
                        latest_refresh = merge_refresh_level(latest_refresh, refreshed);
                        batch_out.items.push(out);
                    }
                    Err(err) => {
                        push_stream_batch_error(
                            &mut batch_out.errors,
                            &spinner,
                            mode,
                            content_id,
                            &err,
                        );
                    }
                }
            }

            spinner.finish_and_clear();

            announce_refresh(latest_refresh);

            if mode == StreamOutputMode::Json {
                print_json(&batch_out)?;
            }

            if !batch_out.errors.is_empty() {
                bail!(
                    "Batch completed with {} error(s) out of {} video(s)",
                    batch_out.errors.len(),
                    batch_out.items.len() + batch_out.errors.len()
                );
            }
            Ok(())
        }
    }
}

pub(crate) struct VrStreamItemRequest<'a> {
    pub stream_client: &'a DmmStreamClient,
    pub auth_path: &'a Path,
    pub content_id: &'a str,
    pub kind: ContentKind,
    pub detail: &'a PurchaseDetailContent,
    pub parts: &'a [u32],
    pub quality_pref: QualityPreference,
    pub spinner: &'a ProgressBar,
    pub emitter: &'a mut StreamEmitter,
    pub label: &'a str,
}

pub(crate) async fn fetch_stream_item_with_detail(
    request: VrStreamItemRequest<'_>,
) -> Result<(StreamItemOutput, Option<RefreshLevel>)> {
    let VrStreamItemRequest {
        stream_client,
        auth_path,
        content_id,
        kind,
        detail,
        parts,
        quality_pref,
        spinner,
        emitter,
        label,
    } = request;
    let total_parts = detail.total_parts().unwrap_or(1);
    let resolved_quality = match kind {
        ContentKind::Vr => {
            let available = available_stream_qualities(detail);
            Some(resolve_stream_quality(
                content_id,
                quality_pref,
                &available,
            )?)
        }
        ContentKind::TwoD => None,
    };

    let mut refreshed = None;
    let mut part_outputs = Vec::with_capacity(parts.len());

    for (idx, &part) in parts.iter().enumerate() {
        spinner.set_message(format!(
            "{label} part {part} ({}/{})...",
            idx + 1,
            parts.len()
        ));
        let res = stream_client
            .get_stream_link(auth_path, kind, content_id, part, resolved_quality)
            .await?;
        refreshed = merge_refresh_level(refreshed, res.refreshed);
        let auth_url = res.stream.authenticated_url()?;
        emitter.emit_part(spinner, content_id, part, &auth_url, None)?;
        part_outputs.push(StreamPartOutput {
            part,
            url: auth_url,
            content_info: res.stream.content_info,
            cookie_info: res.stream.cookie_info,
        });
    }

    Ok((
        StreamItemOutput {
            content_id: content_id.to_string(),
            content_type: kind,
            title: detail.title.clone(),
            total_parts,
            quality_group: resolved_quality,
            parts: part_outputs,
        },
        refreshed,
    ))
}

fn is_all_selector(items: &[String]) -> bool {
    items.len() == 1 && {
        let s = items[0].trim();
        s == "*" || s.eq_ignore_ascii_case("all")
    }
}

fn parse_content_id_list(args: &[String]) -> Result<Vec<String>> {
    let mut seen = std::collections::HashSet::new();
    let mut ids = Vec::new();
    for trimmed in args
        .iter()
        .flat_map(|arg| arg.split(','))
        .map(|raw| raw.trim())
        .filter(|raw| !raw.is_empty())
    {
        if seen.insert(trimmed) {
            ids.push(trimmed.to_string());
        }
    }
    if ids.is_empty() {
        bail!("Provide at least one content ID (comma-separated) or pass --all");
    }
    Ok(ids)
}

fn refresh_level_str(level: RefreshLevel) -> &'static str {
    match level {
        RefreshLevel::Level2ExchangeOnly => "level2_exchange",
        RefreshLevel::Level1AndLevel2 => "level1_and_level2",
    }
}

pub(crate) fn refresh_notice(level: RefreshLevel) -> &'static str {
    match level {
        RefreshLevel::Level2ExchangeOnly => {
            "Note: Automatically refreshed 14-day session token (Level 2 exchange)."
        }
        RefreshLevel::Level1AndLevel2 => {
            "Note: Automatically refreshed base & 14-day session tokens (Level 1 + Level 2)."
        }
    }
}

pub(crate) fn print_purchase_list_all(content: &PurchaseListContent, filter: ContentFilter) {
    println!(
        "Library ({}) — All {} items",
        filter.label(),
        content.list.len(),
    );
    print_purchase_items(&content.list);
}

fn print_purchase_list(content: &PurchaseListContent, filter: ContentFilter, page: u32) {
    println!(
        "Library ({}) — Page {}/{} ({} total)",
        filter.label(),
        page,
        content.total_page,
        content.total_contents_size
    );
    print_purchase_items(&content.list);
}

fn print_purchase_items(items: &[crate::dmm::library::PurchaseItem]) {
    if items.is_empty() {
        println!("  (no items)");
        return;
    }

    for (idx, item) in items.iter().enumerate() {
        let quality = item.purchased_quality_group.as_deref().unwrap_or("unknown");
        let kind_badge = item.content_type.to_ascii_uppercase();
        let fav = if item.favorite { " ★" } else { "" };
        let expire = item.expire.as_deref().unwrap_or("-");
        println!(
            "  {:>2}. [{}] [{}] ({}){} {}",
            idx + 1,
            kind_badge,
            item.content_id,
            quality,
            fav,
            item.title
        );
        println!("      shop: {} | expire: {}", item.shop, expire);
    }
}

pub(crate) fn print_purchase_detail(
    content_id: &str,
    kind: ContentKind,
    detail: &PurchaseDetailContent,
) {
    let fav = if detail.favorite { " ★" } else { "" };
    println!("[{kind}] [{content_id}]{fav} {}", detail.title);
    if let Some(mins) = detail.running_time {
        println!("  Runtime:           {mins} min");
    }
    if let Some(group) = detail.purchased_quality_group.as_deref() {
        println!("  Purchased quality: {group}");
    }
    if !detail.quality.is_empty() {
        println!("  Qualities:         {}", detail.quality.join(", "));
    }
    if let Some(expire) = detail.expire.as_deref() {
        println!("  Expire:            {expire}");
    }
    if let Some(hidden) = detail.hidden {
        println!(
            "  Flags:             favorite={}, hidden={}",
            detail.favorite, hidden
        );
    } else {
        println!("  Favorite:          {}", detail.favorite);
    }

    if let Some(res) = &detail.resolution {
        let parts: Vec<String> = [
            ("8k", &res.eight_k),
            ("high", &res.high),
            ("normal", &res.normal),
            ("lite", &res.lite),
        ]
        .into_iter()
        .filter_map(|(name, r)| {
            r.as_ref()
                .map(|r| format!("{name}: {}x{}", r.width, r.height))
        })
        .collect();
        if !parts.is_empty() {
            println!("  Resolutions:       {}", parts.join(" | "));
        }
    }

    if let Some(total_parts) = detail.total_parts() {
        println!("  Parts:             {total_parts}");
    }
    if let Some(part_info) = &detail.part_info
        && !part_info.download_size.is_empty()
    {
        let qualities: Vec<&str> = if detail.quality.is_empty() {
            vec!["8k", "uhq", "hq", "high", "middle", "low", "lite"]
        } else {
            detail.quality.iter().map(String::as_str).collect()
        };

        println!("  Download sizes:");
        for q in qualities {
            let total_mb: u64 = part_info
                .download_size
                .iter()
                .map(|p| p.mb_for_quality(q))
                .sum();
            if total_mb == 0 {
                continue;
            }
            let breakdown = part_info
                .download_size
                .iter()
                .enumerate()
                .map(|(i, p)| format!("P{}: {}", i + 1, format_mb(p.mb_for_quality(q))))
                .collect::<Vec<_>>()
                .join(", ");
            println!("    {q:<6} {:>9} total ({breakdown})", format_mb(total_mb));
        }
    }

    if let Some(img) = detail.package_image_enlarged_url.as_deref() {
        println!("  Cover (large):     {img}");
    } else if let Some(img) = detail.package_image_url.as_deref() {
        println!("  Cover:             {img}");
    }
}

fn format_mb(mb: u64) -> String {
    if mb >= 1024 {
        format!("{:.2} GB", mb as f64 / 1024.0)
    } else {
        format!("{mb} MB")
    }
}

pub(crate) fn make_spinner(message: impl Into<String>) -> ProgressBar {
    let pb = ProgressBar::new_spinner();
    pb.set_style(
        ProgressStyle::default_spinner()
            .template("{spinner:.cyan} {msg}")
            .expect("valid spinner template"),
    );
    pb.set_message(message.into());
    pb.enable_steady_tick(Duration::from_millis(80));
    pb
}

struct ProgressSlot(std::sync::Mutex<Option<ProgressBar>>);

impl ProgressSlot {
    fn new() -> Self {
        Self(std::sync::Mutex::new(None))
    }

    fn start(&self, total_bytes: u64) {
        *self.0.lock().expect("progress bar lock poisoned") =
            Some(decryption_progress(total_bytes));
    }

    fn progress(&self, done: u64, total: u64) {
        if let Some(bar) = self.0.lock().expect("progress bar lock poisoned").as_ref() {
            bar.set_length(total.max(done));
            bar.set_position(done);
        }
    }

    fn finish(&self) {
        if let Some(bar) = self.0.lock().expect("progress bar lock poisoned").take() {
            bar.finish_and_clear();
        }
    }
}

fn decryption_progress(total_bytes: u64) -> indicatif::ProgressBar {
    let term_width = console::Term::stdout()
        .size_checked()
        .map(|(_, cols)| cols)
        .unwrap_or(80);

    let pb = indicatif::ProgressBar::new(total_bytes);
    pb.set_style(
        indicatif::ProgressStyle::default_bar()
            .template(progress_template(term_width))
            .unwrap_or_else(|_| indicatif::ProgressStyle::default_bar())
            .progress_chars("━╸─")
            .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ "),
    );
    pb.enable_steady_tick(std::time::Duration::from_millis(80));
    pb
}

fn progress_template(width: u16) -> &'static str {
    if width >= 90 {
        "{spinner:.cyan} [{elapsed_precise}] [{bar:24.cyan/blue}] {bytes}/{total_bytes} ({binary_bytes_per_sec:>10}, ETA: {eta:>4})"
    } else if width >= 70 {
        "{spinner:.cyan} [{bar:14.cyan/blue}] {bytes}/{total_bytes} ({binary_bytes_per_sec:>10}, ETA: {eta:>4})"
    } else if width >= 50 {
        "{spinner:.cyan} [{bar:10.cyan/blue}] {bytes}/{total_bytes} ({binary_bytes_per_sec})"
    } else {
        "{spinner:.cyan} {percent:>3}% {bytes}/{total_bytes}"
    }
}

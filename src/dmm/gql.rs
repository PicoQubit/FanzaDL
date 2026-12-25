#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File};
use std::future::Future;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail, ensure};
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, CONTENT_DISPOSITION, COOKIE, HeaderMap, HeaderValue};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::auth::IssuedSessionId;
use crate::dcv::{self, FragmentDecryptor, Header, StreamHeader};
use crate::dmm::auth::{DmmAuthClient, RefreshLevel, SessionIdCall};
use crate::dmm::clearkey::{ContentKeys, VPN_HINT};
use crate::dmm::library::{ContentKind, merge_refresh_level};
use crate::rights::body_snippet;

pub(crate) const DEFAULT_GQL_URL: &str = "https://api.video.dmm.co.jp/graphql";
pub(crate) const DEFAULT_WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub(crate) const DEFAULT_STREAM_FORMAT: &str = "DASH";
pub(crate) const DEFAULT_WIDEVINE_SYSTEM_ID: &str = "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed";

const DOWNLOAD_AUTH_METHOD: &str = "COOKIE";
const DOWNLOAD_FORMAT: &str = "DCV";

const PLAY_SUMMARY_OPERATION: &str = "PlaySummary";
const PLAY_SUMMARY_QUERY: &str = "\
query PlaySummary($id: ID!, $device: PlayDevice!) {
  user {
    ... on Member {
      ppvLibrary {
        contentViewingRights(contentId: $id) {
          id
          highestStreamingQualityProductItem {
            id
            __typename
          }
          playableInfo {
            info {
              deviceGroups {
                id
                isSupported
                __typename
              }
              parts {
                number
                duration
                resumePoint
                __typename
              }
              __typename
            }
            playableDevice(device: $device) {
              ... on ViewingRightsPlayable2DDevice {
                parts {
                  number
                  legacyDeepLink
                  __typename
                }
                highestStreamingQualityDeviceDeliveryUnit {
                  deviceDeliveryQualities {
                    quality
                    name
                    qualityGroup
                    __typename
                  }
                  __typename
                }
                highestDownloadQualityDeviceDeliveryUnit {
                  deviceDeliveryQualities {
                    quality
                    qualityGroup
                    __typename
                  }
                  __typename
                }
                downloadQualities {
                  quality
                  name
                  fileSize
                  parts {
                    number
                    legacyDeepLink
                    __typename
                  }
                  __typename
                }
                __typename
              }
              ... on ViewingRightsPlayableVRDevice {
                streamingQualityGroups {
                  qualityGroup
                  parts {
                    number
                    legacyDeepLink
                    __typename
                  }
                  __typename
                }
                highestStreamingQualityDeviceDeliveryUnit {
                  deviceDeliveryQualities {
                    quality
                    name
                    qualityGroup
                    __typename
                  }
                  __typename
                }
                highestDownloadQualityDeviceDeliveryUnit {
                  deviceDeliveryQualities {
                    quality
                    qualityGroup
                    __typename
                  }
                  __typename
                }
                downloadQualities {
                  quality
                  name
                  fileSize
                  parts {
                    number
                    legacyDeepLink
                    __typename
                  }
                  __typename
                }
                __typename
              }
              __typename
            }
            __typename
          }
          bonusImage {
            __typename
          }
          __typename
        }
        __typename
      }
      __typename
    }
    __typename
  }
}";

const GENERATE_VIDEO_DOWNLOAD_URL_OPERATION: &str = "GenerateVideoDownloadUrl";
const GENERATE_VIDEO_DOWNLOAD_URL_QUERY: &str = "\
mutation GenerateVideoDownloadUrl($input: GenerateVideoDownloadUrlInput!) {
  generateVideoDownloadUrl(input: $input) {
    __typename
    ... on GenerateVideoDownloadUrlSuccess {
      downloadUrl
      __typename
    }
    ... on InternalErrorPayload {
      message
      __typename
    }
  }
}";

const GENERATE_VIDEO_STREAMING_URL_OPERATION: &str = "GenerateVideoStreamingUrl";
const GENERATE_VIDEO_STREAMING_URL_QUERY: &str = "\
mutation GenerateVideoStreamingUrl($input: GenerateVideoStreamingUrlInput!) {
  generateVideoStreamingUrl(input: $input) {
    __typename
    ... on GenerateVideoStreamingUrlSuccess {
      streamingInfoList {
        streamingUrl
        qualityName
        quality
        contentTypeDetail
        __typename
      }
      __typename
    }
    ... on InternalErrorPayload {
      message
      __typename
    }
  }
}";

macro_rules! play_devices {
    ($($variant:ident => ($gql:expr, $short:expr)),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum PlayDevice {
            $(
                #[serde(rename = $gql)]
                $variant,
            )*
        }

        impl PlayDevice {
            pub const fn as_gql_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $gql,)*
                }
            }

            pub const fn as_short_name(self) -> &'static str {
                match self {
                    $(Self::$variant => $short,)*
                }
            }
        }
    };
}

play_devices! {
    AmazonFire => ("PLAY_DEVICE_AMAZON_FIRE", "amazonFire"),
    Android => ("PLAY_DEVICE_ANDROID", "android"),
    AndroidTv => ("PLAY_DEVICE_ANDROID_TV", "androidTV"),
    AndroidVr => ("PLAY_DEVICE_ANDROID_VR", "androidVR"),
    AppleTv => ("PLAY_DEVICE_APPLE_TV", "appleTV"),
    Chromecast => ("PLAY_DEVICE_CHROMECAST", "chromecast"),
    GearVr => ("PLAY_DEVICE_GEAR_VR", "gearVR"),
    Html5Tv => ("PLAY_DEVICE_HTML5TV", "html5TV"),
    Ios => ("PLAY_DEVICE_IOS", "ios"),
    IosVr => ("PLAY_DEVICE_IOS_VR", "iPhoneVR"),
    IpTv => ("PLAY_DEVICE_IPTV", "ipTV"),
    OculusGo => ("PLAY_DEVICE_OCULUS_GO", "oculusGo"),
    OculusQuest => ("PLAY_DEVICE_OCULUS_QUEST", "oculusQuest"),
    OculusQuest2 => ("PLAY_DEVICE_OCULUS_QUEST2", "oculusQuest2"),
    Pc => ("PLAY_DEVICE_PC", "pc"),
    PcVr => ("PLAY_DEVICE_PC_VR", "pcVR"),
    Pico4 => ("PLAY_DEVICE_PICO4", "pico4"),
    Ps4 => ("PLAY_DEVICE_PS4", "ps4"),
    Ps5 => ("PLAY_DEVICE_PS5", "ps5"),
    Psvr => ("PLAY_DEVICE_PSVR", "psVR"),
    Psvr2 => ("PLAY_DEVICE_PSVR2", "psVR2"),
    PsVita => ("PLAY_DEVICE_PS_VITA", "psVita"),
    Quest3 => ("PLAY_DEVICE_QUEST3", "quest3"),
    QuestPro => ("PLAY_DEVICE_QUEST_PRO", "questPro"),
    WindowsMr => ("PLAY_DEVICE_WINDOWS_MR", "windowsMR"),
    XperiaVr => ("PLAY_DEVICE_XPERIA_VR", "xperiaVR"),
}

impl PlayDevice {
    pub const ALL: [Self; 26] = [
        Self::AmazonFire,
        Self::Android,
        Self::AndroidTv,
        Self::AndroidVr,
        Self::AppleTv,
        Self::Chromecast,
        Self::GearVr,
        Self::Html5Tv,
        Self::Ios,
        Self::IosVr,
        Self::IpTv,
        Self::OculusGo,
        Self::OculusQuest,
        Self::OculusQuest2,
        Self::Pc,
        Self::PcVr,
        Self::Pico4,
        Self::Ps4,
        Self::Ps5,
        Self::Psvr,
        Self::Psvr2,
        Self::PsVita,
        Self::Quest3,
        Self::QuestPro,
        Self::WindowsMr,
        Self::XperiaVr,
    ];
}

impl fmt::Display for PlayDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_gql_str())
    }
}

impl FromStr for PlayDevice {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        for device in Self::ALL {
            if trimmed.eq_ignore_ascii_case(device.as_gql_str())
                || trimmed.eq_ignore_ascii_case(device.as_short_name())
            {
                return Ok(device);
            }
        }
        bail!("Unknown PlayDevice: {s:?}")
    }
}

pub const fn default_device_for_kind(kind: ContentKind) -> PlayDevice {
    match kind {
        ContentKind::TwoD => PlayDevice::Pc,
        ContentKind::Vr => PlayDevice::PcVr,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioChannelLayout {
    #[serde(rename = "CH_5_1")]
    Ch51,
    #[serde(rename = "CH_2_0")]
    Ch20,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioCodec {
    #[serde(rename = "AAC")]
    Aac,
    #[serde(rename = "AC_3")]
    Ac3,
}

impl AudioCodec {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Aac => "AAC",
            Self::Ac3 => "AC_3",
        }
    }
}

impl fmt::Display for AudioCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AudioCodec {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "AAC" => Ok(Self::Aac),
            "AC_3" | "AC3" | "AC-3" => Ok(Self::Ac3),
            other => bail!("Invalid audio codec {other:?} (expected: aac, ac_3)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    #[serde(rename = "AVC")]
    Avc,
    #[serde(rename = "VP9")]
    Vp9,
}

impl VideoCodec {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Avc => "AVC",
            Self::Vp9 => "VP9",
        }
    }
}

impl fmt::Display for VideoCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VideoCodec {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "AVC" | "H264" | "H.264" => Ok(Self::Avc),
            "VP9" => Ok(Self::Vp9),
            other => bail!("Invalid video codec {other:?} (expected: avc, vp9)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(into = "u8", try_from = "u8")]
#[repr(u8)]
pub enum BitsPerChannel {
    Bpc8 = 8,
    Bpc10 = 10,
}

impl BitsPerChannel {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl From<BitsPerChannel> for u8 {
    fn from(value: BitsPerChannel) -> u8 {
        value.as_u8()
    }
}

impl TryFrom<u8> for BitsPerChannel {
    type Error = anyhow::Error;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            8 => Ok(Self::Bpc8),
            10 => Ok(Self::Bpc10),
            other => bail!("Invalid bpc {other} (expected: 8 or 10)"),
        }
    }
}

impl fmt::Display for BitsPerChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_u8())
    }
}

impl FromStr for BitsPerChannel {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim() {
            "8" => Ok(Self::Bpc8),
            "10" => Ok(Self::Bpc10),
            other => bail!("Invalid bpc {other:?} (expected: 8 or 10)"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackCapabilityItem {
    pub audio_codec: AudioCodec,
    pub bpc: BitsPerChannel,
    pub format: String,
    pub system_id: String,
    pub video_codec: VideoCodec,
    pub yuv444p: bool,
}

impl Default for PlaybackCapabilityItem {
    fn default() -> Self {
        Self {
            audio_codec: AudioCodec::Aac,
            bpc: BitsPerChannel::Bpc8,
            format: DEFAULT_STREAM_FORMAT.to_string(),
            system_id: DEFAULT_WIDEVINE_SYSTEM_ID.to_string(),
            video_codec: VideoCodec::Avc,
            yuv444p: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackCapability {
    pub audio_channel_layouts: Vec<AudioChannelLayout>,
    pub items: Vec<PlaybackCapabilityItem>,
}

impl Default for PlaybackCapability {
    fn default() -> Self {
        Self {
            audio_channel_layouts: vec![AudioChannelLayout::Ch51, AudioChannelLayout::Ch20],
            items: vec![PlaybackCapabilityItem::default()],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamingInfo {
    pub streaming_url: String,
    pub quality_name: String,
    pub quality: String,
    pub content_type_detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum WebStreamQualityPreference {
    #[default]
    Highest,
    Lowest,
    Auto,
    Specific(String),
}

impl fmt::Display for WebStreamQualityPreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Highest => f.write_str("highest"),
            Self::Lowest => f.write_str("lowest"),
            Self::Auto => f.write_str("auto"),
            Self::Specific(q) => f.write_str(q),
        }
    }
}

impl FromStr for WebStreamQualityPreference {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            bail!("Stream quality cannot be empty");
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "highest" | "best" | "max" => Ok(Self::Highest),
            "lowest" | "worst" | "min" => Ok(Self::Lowest),
            "auto" => Ok(Self::Auto),
            other => Ok(Self::Specific(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum WebDownloadQualityPreference {
    #[default]
    Highest,
    Lowest,
    Specific(String),
}

impl fmt::Display for WebDownloadQualityPreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Highest => f.write_str("highest"),
            Self::Lowest => f.write_str("lowest"),
            Self::Specific(q) => f.write_str(q),
        }
    }
}

impl FromStr for WebDownloadQualityPreference {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            bail!("Download quality cannot be empty");
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "highest" | "best" | "max" => Ok(Self::Highest),
            "lowest" | "worst" | "min" => Ok(Self::Lowest),
            other => Ok(Self::Specific(other.to_string())),
        }
    }
}

fn base_quality_rank(s: &str) -> Option<u32> {
    match s {
        "8k" => Some(100_000),
        "uhq" => Some(80_000),
        "shq" => Some(70_000),
        "hq" => Some(60_000),
        "4k" => Some(50_000),
        other => other.parse::<u32>().ok(),
    }
}

fn quality_rank(quality: &str) -> Option<(u32, u8)> {
    let lower = quality.trim().to_ascii_lowercase();
    if lower == "auto" {
        return None;
    }
    if let Some(base) = base_quality_rank(&lower) {
        return Some((base, 0));
    }
    if let Some(stripped) = lower.strip_suffix('s')
        && let Some(base) = base_quality_rank(stripped)
    {
        return Some((base, 1));
    }
    Some((1, 0))
}

fn sort_by_quality_rank<T>(items: &mut [T], quality: impl Fn(&T) -> &str) {
    items.sort_by(|a, b| {
        let ra = quality_rank(quality(a)).unwrap_or((0, 0));
        let rb = quality_rank(quality(b)).unwrap_or((0, 0));
        rb.cmp(&ra)
    });
}

fn find_quality<'a, T>(
    items: &'a [T],
    quality: impl Fn(&T) -> &str,
    wanted: &str,
) -> Option<&'a T> {
    let normalized = normalize_vr_quality_alias(wanted);
    items.iter().find(|item| {
        let candidate = quality(item);
        candidate.eq_ignore_ascii_case(wanted) || candidate.eq_ignore_ascii_case(normalized)
    })
}

fn quality_label(name: &str, quality: &str) -> String {
    let name = name.trim();
    if name.is_empty() || name.eq_ignore_ascii_case(quality) {
        quality.to_string()
    } else {
        format!("{name} ({quality})")
    }
}

pub fn sort_streaming_infos_desc(list: &[StreamingInfo]) -> Vec<StreamingInfo> {
    let (fixed, auto): (Vec<&StreamingInfo>, Vec<&StreamingInfo>) = list
        .iter()
        .partition(|item| !item.quality.eq_ignore_ascii_case("auto"));
    let mut fixed: Vec<StreamingInfo> = fixed.into_iter().cloned().collect();
    sort_by_quality_rank(&mut fixed, |s| s.quality.as_str());
    fixed.extend(auto.into_iter().cloned());
    fixed
}

pub fn select_streaming_info(
    content_id: &str,
    list: &[StreamingInfo],
    pref: &WebStreamQualityPreference,
) -> Result<StreamingInfo> {
    if list.is_empty() {
        bail!("No Web streaming URLs returned for {content_id}");
    }

    let sorted = sort_streaming_infos_desc(list);
    let fixed: Vec<&StreamingInfo> = sorted
        .iter()
        .filter(|s| !s.quality.eq_ignore_ascii_case("auto"))
        .collect();

    match pref {
        WebStreamQualityPreference::Highest => {
            Ok(fixed.first().copied().unwrap_or(&sorted[0]).clone())
        }
        WebStreamQualityPreference::Lowest => {
            Ok(fixed.last().copied().unwrap_or(&sorted[0]).clone())
        }
        WebStreamQualityPreference::Auto => sorted
            .iter()
            .find(|s| s.quality.eq_ignore_ascii_case("auto"))
            .cloned()
            .or_else(|| fixed.first().copied().cloned())
            .ok_or_else(|| anyhow::anyhow!("No streaming entries available for {content_id}")),
        WebStreamQualityPreference::Specific(wanted) => {
            if let Some(found) = find_quality(&sorted, |s| s.quality.as_str(), wanted) {
                return Ok(found.clone());
            }
            let avail = sorted
                .iter()
                .map(|s| s.quality.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "Requested stream quality '{wanted}' is not available for {content_id} (available: {avail})"
            )
        }
    }
}

fn normalize_vr_quality_alias(raw: &str) -> &str {
    match raw.trim() {
        s if s.eq_ignore_ascii_case("high") => "12000",
        s if s.eq_ignore_ascii_case("middle") => "6000",
        s if s.eq_ignore_ascii_case("low") => "4000",
        other => other,
    }
}

#[derive(Debug)]
pub enum DcvStreamResult {
    Decrypted(DcvDownloadResult),

    Skipped(DcvDownloadResult),

    NoKeys(DcvDownloadResult, anyhow::Error),

    NotStreamable(DcvDownloadResult),
}

pub struct DcvRequest<'a> {
    pub download_url: &'a str,
    pub content_id: &'a str,
    pub part: u32,
    pub total_parts: u32,
    pub output_dir: &'a Path,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DcvDownloadResult {
    pub output_path: String,
    pub bytes_written: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayableDeviceGroup {
    pub id: String,
    pub is_supported: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaySummaryPart {
    pub number: u32,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub resume_point: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamDeliveryQuality {
    pub quality: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub quality_group: String,
}

impl StreamDeliveryQuality {
    pub fn display_label(&self) -> String {
        quality_label(&self.name, &self.quality)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadDeliveryQuality {
    pub quality: String,
    #[serde(default)]
    pub quality_group: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadQualityPart {
    pub number: u32,
    #[serde(default)]
    pub legacy_deep_link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaySummaryDownloadQuality {
    pub quality: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub file_size: Option<u64>,
    #[serde(default)]
    pub parts: Vec<DownloadQualityPart>,
}

impl PlaySummaryDownloadQuality {
    pub fn display_label(&self) -> String {
        let base = quality_label(&self.name, &self.quality);
        self.file_size
            .filter(|bytes| *bytes > 0)
            .map(|bytes| format!("{base} — {}", crate::wsdcf::format_bytes(bytes)))
            .unwrap_or(base)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlaySummaryDevice {
    pub typename: String,
    pub streaming_qualities: Vec<StreamDeliveryQuality>,
    pub download_delivery_qualities: Vec<DownloadDeliveryQuality>,
    pub download_qualities: Vec<PlaySummaryDownloadQuality>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlaySummary {
    pub id: String,
    pub device_groups: Vec<PlayableDeviceGroup>,
    pub parts: Vec<PlaySummaryPart>,
    pub playable_device: Option<PlaySummaryDevice>,
}

impl PlaySummary {
    pub fn total_parts(&self) -> u32 {
        self.parts
            .iter()
            .map(|p| p.number)
            .max()
            .unwrap_or(self.parts.len() as u32)
            .max(1)
    }

    pub fn require_device(&self, device: PlayDevice) -> Result<&PlaySummaryDevice> {
        self.playable_device.as_ref().with_context(|| {
            let groups: Vec<&str> = self
                .device_groups
                .iter()
                .filter(|g| g.is_supported)
                .map(|g| g.id.as_str())
                .collect();
            let suffix = if groups.is_empty() {
                String::new()
            } else {
                format!(" (supported device groups: {})", groups.join(", "))
            };
            format!("Device {device} is not supported for '{}'{suffix}", self.id)
        })
    }

    fn sorted_stream_qualities(&self, device: PlayDevice) -> Result<Vec<&StreamDeliveryQuality>> {
        let dev = self.require_device(device)?;
        let mut qualities: Vec<&StreamDeliveryQuality> = dev.streaming_qualities.iter().collect();
        sort_by_quality_rank(&mut qualities, |q| q.quality.as_str());
        Ok(qualities)
    }

    pub fn available_stream_qualities(
        &self,
        device: PlayDevice,
    ) -> Result<Vec<StreamDeliveryQuality>> {
        Ok(self
            .sorted_stream_qualities(device)?
            .into_iter()
            .cloned()
            .collect())
    }

    pub fn available_download_qualities(
        &self,
        device: PlayDevice,
    ) -> Result<Vec<PlaySummaryDownloadQuality>> {
        let dev = self.require_device(device)?;
        let mut qualities = if !dev.download_qualities.is_empty() {
            dev.download_qualities.clone()
        } else {
            dev.download_delivery_qualities
                .iter()
                .map(|dq| PlaySummaryDownloadQuality {
                    quality: dq.quality.clone(),
                    name: String::new(),
                    file_size: None,
                    parts: Vec::new(),
                })
                .collect()
        };
        sort_by_quality_rank(&mut qualities, |q| q.quality.as_str());
        Ok(qualities)
    }

    pub fn validate_and_resolve_stream_quality(
        &self,
        device: PlayDevice,
        pref: &WebStreamQualityPreference,
    ) -> Result<String> {
        let available = self.sorted_stream_qualities(device)?;
        if available.is_empty() {
            bail!(
                "No streaming qualities available for '{}' on {device}",
                self.id
            );
        }

        match pref {
            WebStreamQualityPreference::Auto => Ok("auto".to_string()),
            WebStreamQualityPreference::Highest => Ok(available[0].quality.clone()),
            WebStreamQualityPreference::Lowest => {
                Ok(available.last().expect("non-empty").quality.clone())
            }
            WebStreamQualityPreference::Specific(wanted) => {
                if wanted.eq_ignore_ascii_case("auto") {
                    return Ok("auto".to_string());
                }
                if let Some(found) = find_quality(&available, |q| q.quality.as_str(), wanted) {
                    return Ok(found.quality.clone());
                }
                let mut valid: Vec<&str> = available.iter().map(|q| q.quality.as_str()).collect();
                valid.push("auto");
                bail!(
                    "Stream quality '{wanted}' is not available for '{}' on {device} (available: {})",
                    self.id,
                    valid.join(", ")
                )
            }
        }
    }

    pub fn validate_and_resolve_download_quality(
        &self,
        device: PlayDevice,
        pref: &WebDownloadQualityPreference,
    ) -> Result<PlaySummaryDownloadQuality> {
        let available = self.available_download_qualities(device)?;
        if available.is_empty() {
            bail!(
                "No download qualities available for '{}' on {device}",
                self.id
            );
        }

        match pref {
            WebDownloadQualityPreference::Highest => Ok(available[0].clone()),
            WebDownloadQualityPreference::Lowest => {
                Ok(available.last().expect("non-empty").clone())
            }
            WebDownloadQualityPreference::Specific(wanted) => {
                if let Some(found) = find_quality(&available, |q| q.quality.as_str(), wanted) {
                    return Ok(found.clone());
                }
                let valid: Vec<&str> = available.iter().map(|q| q.quality.as_str()).collect();
                bail!(
                    "Download quality '{wanted}' is not available for '{}' on {device} (available: {})",
                    self.id,
                    valid.join(", ")
                )
            }
        }
    }

    pub fn total_parts_for_download_quality(&self, dq: &PlaySummaryDownloadQuality) -> u32 {
        dq.parts
            .iter()
            .map(|p| p.number)
            .max()
            .unwrap_or_else(|| self.total_parts())
            .max(1)
    }
}

#[derive(Serialize)]
struct PlaySummaryVariables<'a> {
    device: PlayDevice,
    id: &'a str,
}

#[derive(Debug, Deserialize)]
struct PlaySummaryData {
    user: Option<RawPlaySummaryUser>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPlaySummaryUser {
    #[serde(default)]
    ppv_library: Option<RawPpvLibrary>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPpvLibrary {
    #[serde(default)]
    content_viewing_rights: Option<RawContentViewingRights>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawContentViewingRights {
    id: String,
    #[serde(default)]
    playable_info: Option<RawPlayableInfo>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateVideoDownloadUrlPpv<'a> {
    auth_method: &'static str,
    content_id: &'a str,
    device: PlayDevice,
    format: &'static str,
    part: u32,
    quality: &'a str,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GenerateVideoDownloadUrlData {
    generate_video_download_url: RawDownloadUrlPayload,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDownloadUrlPayload {
    #[serde(rename = "__typename")]
    typename: String,
    #[serde(default)]
    download_url: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateVideoStreamingUrlPpv<'a> {
    content_id: &'a str,
    device: PlayDevice,
    part: u32,
    playback_capability: &'a PlaybackCapability,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GenerateVideoStreamingUrlData {
    generate_video_streaming_url: RawStreamingUrlPayload,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStreamingUrlPayload {
    #[serde(rename = "__typename")]
    typename: String,
    #[serde(default)]
    streaming_info_list: Option<Vec<StreamingInfo>>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPlayableInfo {
    #[serde(default)]
    info: Option<RawPlayableInfoMeta>,
    #[serde(default)]
    playable_device: Option<RawPlayableDevice>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPlayableInfoMeta {
    #[serde(default)]
    device_groups: Vec<PlayableDeviceGroup>,
    #[serde(default)]
    parts: Vec<PlaySummaryPart>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStreamDeliveryUnit {
    #[serde(default)]
    device_delivery_qualities: Vec<StreamDeliveryQuality>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDownloadDeliveryUnit {
    #[serde(default)]
    device_delivery_qualities: Vec<DownloadDeliveryQuality>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPlayableDevice {
    #[serde(rename = "__typename", default)]
    typename: String,
    #[serde(default)]
    highest_streaming_quality_device_delivery_unit: Option<RawStreamDeliveryUnit>,
    #[serde(default)]
    highest_download_quality_device_delivery_unit: Option<RawDownloadDeliveryUnit>,
    #[serde(default)]
    download_qualities: Vec<PlaySummaryDownloadQuality>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GqlRequest<'a, V: Serialize> {
    operation_name: &'a str,
    query: &'a str,
    variables: V,
}

#[derive(Serialize)]
struct InputVariables<I: Serialize> {
    input: I,
}

#[derive(Serialize)]
struct PpvInput<P: Serialize> {
    ppv: P,
}

#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct GqlEnvelope<T> {
    #[serde(default)]
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GqlError>,
}

#[derive(Debug, Deserialize)]
struct GqlError {
    #[serde(default)]
    message: String,
    #[serde(default)]
    extensions: Option<serde_json::Value>,
}

impl GqlError {
    fn is_auth_error(&self) -> bool {
        self.extensions
            .as_ref()
            .and_then(|ext| ext.get("code"))
            .and_then(|v| v.as_str())
            .is_some_and(|code| {
                code.eq_ignore_ascii_case("UNAUTHENTICATED")
                    || code.eq_ignore_ascii_case("UNAUTHORIZED")
            })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlaySummaryResponse {
    pub summary: PlaySummary,
    #[serde(skip)]
    pub refreshed: Option<RefreshLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VideoDownloadUrlResponse {
    pub download_url: String,
    #[serde(skip)]
    pub refreshed: Option<RefreshLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VideoStreamingUrlResponse {
    pub streaming_info_list: Vec<StreamingInfo>,
    #[serde(skip)]
    pub refreshed: Option<RefreshLevel>,
}

fn checked_content_id(content_id: &str) -> Result<&str> {
    let content_id = content_id.trim();
    ensure!(!content_id.is_empty(), "content_id cannot be empty");
    Ok(content_id)
}

fn checked_part(part: u32) -> Result<()> {
    ensure!(part >= 1, "part must be >= 1");
    Ok(())
}

fn internal_error(operation: &str, message: Option<&str>) -> anyhow::Error {
    anyhow::anyhow!(
        "{operation} failed (InternalErrorPayload): {}",
        message.unwrap_or("unknown error")
    )
}

#[derive(Clone)]
pub struct DmmGqlClient {
    http: reqwest::Client,
    endpoint_url: String,
    auth: DmmAuthClient,
}

impl DmmGqlClient {
    pub fn new() -> Result<Self> {
        let auth = DmmAuthClient::new()?;
        Self::with_config(DEFAULT_GQL_URL.to_string(), auth)
    }

    pub(crate) fn with_config(endpoint_url: String, auth: DmmAuthClient) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(DEFAULT_WEB_USER_AGENT)
            .build()
            .context("Failed to build HTTP client for DMM GraphQL")?;
        Ok(Self {
            http,
            endpoint_url,
            auth,
        })
    }

    pub async fn play_summary(
        &self,
        auth_path: &Path,
        content_id: &str,
        device: PlayDevice,
    ) -> Result<PlaySummaryResponse> {
        let content_id = checked_content_id(content_id)?;

        let req_body = GqlRequest {
            operation_name: PLAY_SUMMARY_OPERATION,
            query: PLAY_SUMMARY_QUERY,
            variables: PlaySummaryVariables {
                device,
                id: content_id,
            },
        };

        let (data, refreshed): (PlaySummaryData, Option<RefreshLevel>) = self
            .execute_with_session(auth_path, PLAY_SUMMARY_OPERATION, &req_body)
            .await?;

        let rights = data
            .user
            .and_then(|u| u.ppv_library)
            .and_then(|l| l.content_viewing_rights)
            .with_context(|| {
                format!(
                    "PlaySummary returned no viewing rights for '{content_id}' (not purchased or unavailable)"
                )
            })?;

        let RawPlayableInfo {
            info,
            playable_device: raw_device,
        } = rights.playable_info.unwrap_or(RawPlayableInfo {
            info: None,
            playable_device: None,
        });
        let (device_groups, parts) = match info {
            Some(RawPlayableInfoMeta {
                device_groups,
                parts,
            }) => (device_groups, parts),
            None => (Vec::new(), Vec::new()),
        };

        let playable_device = raw_device.map(|dev| PlaySummaryDevice {
            typename: dev.typename,
            streaming_qualities: dev
                .highest_streaming_quality_device_delivery_unit
                .map(|u| u.device_delivery_qualities)
                .unwrap_or_default(),
            download_delivery_qualities: dev
                .highest_download_quality_device_delivery_unit
                .map(|u| u.device_delivery_qualities)
                .unwrap_or_default(),
            download_qualities: dev.download_qualities,
        });

        Ok(PlaySummaryResponse {
            summary: PlaySummary {
                id: rights.id,
                device_groups,
                parts,
                playable_device,
            },
            refreshed,
        })
    }

    pub async fn generate_video_download_url(
        &self,
        auth_path: &Path,
        content_id: &str,
        device: PlayDevice,
        part: u32,
        quality: &str,
    ) -> Result<VideoDownloadUrlResponse> {
        let (maybe_url, refreshed) = self
            .try_generate_video_download_url(auth_path, content_id, device, part, quality)
            .await?;
        let download_url = maybe_url.with_context(|| {
            format!(
                "No download URL available for {content_id} part {part} (device={device}, quality={quality})"
            )
        })?;
        Ok(VideoDownloadUrlResponse {
            download_url,
            refreshed,
        })
    }

    async fn try_generate_video_download_url(
        &self,
        auth_path: &Path,
        content_id: &str,
        device: PlayDevice,
        part: u32,
        quality: &str,
    ) -> Result<(Option<String>, Option<RefreshLevel>)> {
        let content_id = checked_content_id(content_id)?;
        checked_part(part)?;
        let quality = quality.trim();
        if quality.is_empty() {
            bail!("quality cannot be empty");
        }

        let req_body = GqlRequest {
            operation_name: GENERATE_VIDEO_DOWNLOAD_URL_OPERATION,
            query: GENERATE_VIDEO_DOWNLOAD_URL_QUERY,
            variables: InputVariables {
                input: PpvInput {
                    ppv: GenerateVideoDownloadUrlPpv {
                        auth_method: DOWNLOAD_AUTH_METHOD,
                        content_id,
                        device,
                        format: DOWNLOAD_FORMAT,
                        part,
                        quality,
                    },
                },
            },
        };

        let (data, refreshed): (GenerateVideoDownloadUrlData, Option<RefreshLevel>) = self
            .execute_with_session(auth_path, GENERATE_VIDEO_DOWNLOAD_URL_OPERATION, &req_body)
            .await?;

        let payload = data.generate_video_download_url;
        match payload.typename.as_str() {
            "GenerateVideoDownloadUrlSuccess" => {
                let download_url = payload
                    .download_url
                    .map(|u| u.trim().to_string())
                    .filter(|u| !u.is_empty());
                Ok((download_url, refreshed))
            }
            "InternalErrorPayload" => Err(internal_error(
                "GenerateVideoDownloadUrl",
                payload.message.as_deref(),
            )),
            other => {
                let msg = payload
                    .message
                    .as_deref()
                    .map(|m| format!(": {m}"))
                    .unwrap_or_default();
                bail!("GenerateVideoDownloadUrl returned unexpected payload {other}{msg}");
            }
        }
    }

    pub async fn download_dcv_file<S, P>(
        &self,
        request: &DcvRequest<'_>,
        on_start: S,
        on_progress: P,
    ) -> Result<DcvDownloadResult>
    where
        S: FnMut(&Path, u64),
        P: FnMut(u64, u64),
    {
        self.open_dcv(
            request.download_url,
            request.content_id,
            request.part,
            request.total_parts,
            request.output_dir,
        )
        .await?
        .save(None, on_start, on_progress)
        .await
    }

    pub async fn download_dcv_decrypted<S, P, K, Fut>(
        &self,
        request: &DcvRequest<'_>,
        skip_existing: bool,
        on_start: S,
        on_progress: P,
        get_keys: K,
    ) -> Result<DcvStreamResult>
    where
        S: FnMut(&Path, u64),
        P: FnMut(u64, u64),
        K: FnOnce(BTreeSet<String>) -> Fut,
        Fut: Future<Output = Result<ContentKeys>>,
    {
        let mut download = self
            .open_dcv(
                request.download_url,
                request.content_id,
                request.part,
                request.total_parts,
                request.output_dir,
            )
            .await?;
        if skip_existing {
            let mp4_path = dcv::decrypted_path(&download.path);
            if let Ok(meta) = fs::metadata(&mp4_path)
                && meta.is_file()
                && meta.len() > 0
            {
                return Ok(DcvStreamResult::Skipped(DcvDownloadResult {
                    output_path: mp4_path.display().to_string(),
                    bytes_written: meta.len(),
                }));
            }
        }
        let Some(header) = download.read_header().await? else {
            let file = download.save(None, on_start, on_progress).await?;
            return Ok(DcvStreamResult::NotStreamable(file));
        };

        let decryptor = get_keys(header.kids.clone())
            .await
            .and_then(|keys| FragmentDecryptor::new(header, &keys));
        match decryptor {
            Ok(decryptor) => download
                .save(Some(decryptor), on_start, on_progress)
                .await
                .map(DcvStreamResult::Decrypted),
            Err(err) => {
                let file = download.save(None, on_start, on_progress).await?;
                Ok(DcvStreamResult::NoKeys(file, err))
            }
        }
    }

    async fn open_dcv(
        &self,
        download_url: &str,
        content_id: &str,
        part: u32,
        total_parts: u32,
        output_dir: &Path,
    ) -> Result<DcvDownload> {
        if !output_dir.as_os_str().is_empty() && output_dir.exists() && !output_dir.is_dir() {
            bail!("Output path is not a directory: {}", output_dir.display());
        }

        let download_url = &with_valid_certificate_host(download_url);
        let resp =
            self.http.get(download_url).send().await.with_context(|| {
                format!("Failed to connect to DCV download URL for {content_id}")
            })?;

        let resp = check_dcv_status(resp, content_id, part).await?;

        let content_disp_filename = resp
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_disposition_filename);
        let final_url = resp.url().as_str();
        let filename = content_disp_filename
            .or_else(|| filename_from_url(final_url))
            .or_else(|| filename_from_url(download_url))
            .unwrap_or_else(|| fallback_dcv_filename(content_id, part, total_parts));

        let target_dir = dcv_target_dir(output_dir);
        fs::create_dir_all(target_dir).with_context(|| {
            format!(
                "Failed to create output directory: {}",
                target_dir.display()
            )
        })?;

        Ok(DcvDownload {
            total_bytes: resp.content_length().unwrap_or(0),
            path: target_dir.join(&filename),
            label: format!("{content_id} part {part}"),
            resp,
            buffered: Vec::new(),
        })
    }

    pub async fn generate_video_streaming_url(
        &self,
        auth_path: &Path,
        content_id: &str,
        device: PlayDevice,
        part: u32,
        playback_capability: &PlaybackCapability,
    ) -> Result<VideoStreamingUrlResponse> {
        let content_id = checked_content_id(content_id)?;
        checked_part(part)?;

        let req_body = GqlRequest {
            operation_name: GENERATE_VIDEO_STREAMING_URL_OPERATION,
            query: GENERATE_VIDEO_STREAMING_URL_QUERY,
            variables: InputVariables {
                input: PpvInput {
                    ppv: GenerateVideoStreamingUrlPpv {
                        content_id,
                        device,
                        part,
                        playback_capability,
                    },
                },
            },
        };

        let (data, refreshed): (GenerateVideoStreamingUrlData, Option<RefreshLevel>) = self
            .execute_with_session(auth_path, GENERATE_VIDEO_STREAMING_URL_OPERATION, &req_body)
            .await?;

        let payload = data.generate_video_streaming_url;
        match payload.typename.as_str() {
            "GenerateVideoStreamingUrlSuccess" => {
                let streaming_info_list = payload
                    .streaming_info_list
                    .context("GenerateVideoStreamingUrlSuccess missing streamingInfoList")?;
                Ok(VideoStreamingUrlResponse {
                    streaming_info_list,
                    refreshed,
                })
            }
            "InternalErrorPayload" => Err(internal_error(
                "GenerateVideoStreamingUrl",
                payload.message.as_deref(),
            )),
            other => {
                let msg = payload
                    .message
                    .as_deref()
                    .map(|m| format!(": {m}"))
                    .unwrap_or_default();
                bail!("GenerateVideoStreamingUrl returned unexpected payload {other}{msg}");
            }
        }
    }

    async fn execute_with_session<Req, Data>(
        &self,
        auth_path: &Path,
        operation_name: &str,
        req_body: &Req,
    ) -> Result<(Data, Option<RefreshLevel>)>
    where
        Req: Serialize,
        Data: DeserializeOwned,
    {
        let (_session, sid, mut refreshed) = self.auth.ensure_session_id(auth_path).await?;
        match self.post_once(operation_name, req_body, &sid).await? {
            SessionIdCall::Ok(data) => Ok((data, refreshed)),
            SessionIdCall::SessionExpired(first_reason) => {
                let (_fresh_session, fresh_sid, next_refreshed) = self
                    .auth
                    .refresh_session_id(auth_path)
                    .await
                    .with_context(|| {
                        format!(
                            "DMM GraphQL {operation_name} rejected session cookies ({first_reason}) and re-issuing session ID failed"
                        )
                    })?;
                refreshed = merge_refresh_level(refreshed, next_refreshed);

                match self.post_once(operation_name, req_body, &fresh_sid).await? {
                    SessionIdCall::Ok(data) => Ok((data, refreshed)),
                    SessionIdCall::SessionExpired(second_reason) => bail!(
                        "Re-issued DMM session ID, but GraphQL {operation_name} still rejected it ({second_reason}). Please log in again via 'Auth -> Login' or 'fanzadl auth login'."
                    ),
                }
            }
        }
    }

    fn classify_gql_response<Data>(
        operation_name: &str,
        status: StatusCode,
        body_text: &str,
    ) -> Result<SessionIdCall<Data>>
    where
        Data: DeserializeOwned,
    {
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Ok(SessionIdCall::SessionExpired(format!(
                "HTTP {status}: {}",
                body_snippet(body_text)
            )));
        }

        if !status.is_success() {
            bail!(
                "DMM GraphQL ({operation_name}) returned HTTP {status}: {}",
                body_snippet(body_text)
            );
        }

        let envelope: GqlEnvelope<Data> = serde_json::from_str(body_text).with_context(|| {
            format!(
                "Failed to parse DMM GraphQL ({operation_name}) JSON response: {}",
                body_snippet(body_text)
            )
        })?;

        if !envelope.errors.is_empty() {
            let messages: Vec<&str> = envelope
                .errors
                .iter()
                .map(|e| e.message.as_str())
                .filter(|m| !m.is_empty())
                .collect();
            let summary = if messages.is_empty() {
                "unknown GraphQL error".to_string()
            } else {
                messages.join("; ")
            };
            if envelope.errors.iter().any(GqlError::is_auth_error) {
                return Ok(SessionIdCall::SessionExpired(summary));
            }
            bail!("DMM GraphQL ({operation_name}) returned error(s): {summary}");
        }

        let data = envelope.data.with_context(|| {
            format!(
                "DMM GraphQL ({operation_name}) response contained neither data nor errors: {}",
                body_snippet(body_text)
            )
        })?;
        Ok(SessionIdCall::Ok(data))
    }

    async fn post_once<Req, Data>(
        &self,
        operation_name: &str,
        req_body: &Req,
        sid: &IssuedSessionId,
    ) -> Result<SessionIdCall<Data>>
    where
        Req: Serialize,
        Data: DeserializeOwned,
    {
        let cookie_str = format!(
            "login_session_id={}; login_secure_id={}",
            sid.unique_id, sid.secure_id
        );
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(
            COOKIE,
            HeaderValue::from_str(&cookie_str)
                .context("Invalid characters in DMM session cookies")?,
        );

        let resp = self
            .http
            .post(&self.endpoint_url)
            .headers(headers)
            .json(req_body)
            .send()
            .await
            .with_context(|| {
                format!(
                    "HTTP POST to DMM GraphQL ({operation_name}) at {} failed",
                    self.endpoint_url
                )
            })?;

        let status = resp.status();
        let body_text = resp.text().await.with_context(|| {
            format!("Failed to read DMM GraphQL ({operation_name}) response body")
        })?;

        Self::classify_gql_response(operation_name, status, &body_text)
    }
}

fn fallback_dcv_filename(content_id: &str, part: u32, total_parts: u32) -> String {
    if total_parts > 1 {
        format!("{content_id}_part{part}.dcv")
    } else {
        format!("{content_id}.dcv")
    }
}

fn dcv_target_dir(output_dir: &Path) -> &Path {
    if output_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        output_dir
    }
}

async fn check_dcv_status(
    resp: reqwest::Response,
    content_id: &str,
    part: u32,
) -> Result<reqwest::Response> {
    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        bail!("DCV download for {content_id} part {part} returned HTTP {status} ({VPN_HINT})");
    }
    if !status.is_success() {
        let err_body = resp.text().await.unwrap_or_default();
        bail!(
            "DCV download for {content_id} part {part} returned HTTP {status}: {}",
            body_snippet(&err_body)
        );
    }
    Ok(resp)
}

fn part_sibling_path(final_path: &Path) -> PathBuf {
    let mut name = final_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("download.dcv"));
    name.push(".part");
    final_path.with_file_name(name)
}

fn sanitize_filename(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .unwrap_or("");
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    Some(base.to_string())
}

fn parse_content_disposition_filename(header_val: &str) -> Option<String> {
    for part in header_val.split(';') {
        let part = part.trim();
        if let Some(rest) = part
            .strip_prefix("filename=")
            .or_else(|| part.strip_prefix("FILENAME="))
        {
            return sanitize_filename(rest);
        }
    }
    None
}

fn with_valid_certificate_host(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut parsed) if parsed.host_str() == Some("str.dmm.co.jp") => {
            let _ = parsed.set_host(Some("str.dmm.com"));
            parsed.into()
        }
        _ => url.to_string(),
    }
}

fn filename_from_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let seg = parsed.path_segments()?.next_back()?;
    sanitize_filename(seg)
}

pub fn resolve_dcv_path_from_url(
    output_dir: &Path,
    download_url: &str,
    content_id: &str,
    part: u32,
    total_parts: u32,
) -> PathBuf {
    let target_dir = if output_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        output_dir
    };
    let filename = filename_from_url(download_url).unwrap_or_else(|| {
        if total_parts > 1 {
            format!("{content_id}_part{part}.dcv")
        } else {
            format!("{content_id}.dcv")
        }
    });
    target_dir.join(filename)
}

struct DcvPump<'a, P>
where
    P: FnMut(u64, u64),
{
    writer: BufWriter<File>,
    decryptor: &'a mut Option<FragmentDecryptor>,
    plain: Vec<u8>,
    written: u64,
    received: u64,
    on_progress: P,
    part_path: &'a Path,
    total_bytes: u64,
}

impl<P> DcvPump<'_, P>
where
    P: FnMut(u64, u64),
{
    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.plain.clear();
        let output = match self.decryptor.as_mut() {
            Some(decryptor) => {
                decryptor.push(data, &mut self.plain)?;
                &self.plain
            }
            None => data,
        };
        self.writer.write_all(output).with_context(|| {
            format!(
                "Failed writing to temporary file: {}",
                self.part_path.display()
            )
        })?;
        self.written += output.len() as u64;
        self.received += data.len() as u64;
        (self.on_progress)(self.received, self.total_bytes.max(self.received));
        Ok(())
    }
}

struct DcvDownload {
    resp: reqwest::Response,

    buffered: Vec<u8>,

    path: PathBuf,
    total_bytes: u64,
    label: String,
}

impl DcvDownload {
    async fn read_header(&mut self) -> Result<Option<StreamHeader>> {
        loop {
            match dcv::parse_header(&self.buffered) {
                Header::Streamable(header) => return Ok(Some(header)),
                Header::Unsupported => return Ok(None),
                Header::Incomplete => {
                    let chunk =
                        self.resp.chunk().await.with_context(|| {
                            format!("Error reading DCV stream for {}", self.label)
                        })?;
                    match chunk {
                        Some(chunk) => self.buffered.extend_from_slice(&chunk),
                        None => return Ok(None),
                    }
                }
            }
        }
    }

    async fn save<S, P>(
        mut self,
        mut decryptor: Option<FragmentDecryptor>,
        mut on_start: S,
        on_progress: P,
    ) -> Result<DcvDownloadResult>
    where
        S: FnMut(&Path, u64),
        P: FnMut(u64, u64),
    {
        let final_path = match decryptor {
            Some(_) => dcv::decrypted_path(&self.path),
            None => self.path.clone(),
        };
        let part_path = part_sibling_path(&final_path);
        on_start(&final_path, self.total_bytes);

        let result: Result<u64> = async {
            let file = File::create(&part_path).with_context(|| {
                format!("Failed to create temporary file: {}", part_path.display())
            })?;
            let mut pump = DcvPump {
                writer: BufWriter::with_capacity(256 * 1024, file),
                decryptor: &mut decryptor,
                plain: Vec::new(),
                written: 0,
                received: 0,
                on_progress,
                part_path: &part_path,
                total_bytes: self.total_bytes,
            };

            let buffered = std::mem::take(&mut self.buffered);
            if !buffered.is_empty() {
                pump.write(&buffered)?;
            }
            while let Some(chunk) = self
                .resp
                .chunk()
                .await
                .with_context(|| format!("Error reading DCV stream for {}", self.label))?
            {
                pump.write(&chunk)?;
            }
            if let Some(decryptor) = pump.decryptor.as_ref() {
                decryptor.finish()?;
            }
            pump.writer.flush().with_context(|| {
                format!("Failed flushing temporary file: {}", part_path.display())
            })?;
            let written = pump.written;
            drop(pump);
            fs::rename(&part_path, &final_path).with_context(|| {
                format!(
                    "Failed to finalize {} -> {}",
                    part_path.display(),
                    final_path.display()
                )
            })?;
            Ok(written)
        }
        .await;

        match result {
            Ok(bytes_written) => Ok(DcvDownloadResult {
                output_path: final_path.display().to_string(),
                bytes_written,
            }),
            Err(err) => {
                let _ = fs::remove_file(&part_path);
                Err(err)
            }
        }
    }
}

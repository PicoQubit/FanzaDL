use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aes::Aes128;
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use cbc::cipher::inout::InOutBuf;
use cbc::cipher::{BlockModeDecrypt, KeyIvInit};
use reqwest::cookie::Jar;
use serde::Serialize;

use crate::dmm::auth::DmmAuthClient;
use crate::dmm::download::DownloadLinkResponse;
use crate::rights;

const AES_BLOCK_SIZE: usize = 16;

const STREAM_CHUNK_SIZE: usize = 1024 * 1024;

const MAX_DCF_HEADER_BYTES: usize = 1024 * 1024;

type Aes128CbcDec = cbc::Decryptor<Aes128>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct DcfHeader {
    version: u8,
    r#type: String,
    uri: String,
    header_len: u64,
    content_len: u64,
    raw_headers: String,
    iv: [u8; AES_BLOCK_SIZE],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DcfHeaderEntry {
    pub name: String,
    pub value: String,
}

fn header_value<'a>(raw: &'a str, name: &str) -> Option<&'a str> {
    raw.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            Some(match trimmed.split_once(':') {
                Some((k, v)) => (k.trim(), v.trim()),
                None => ("", trimmed),
            })
        })
        .find(|(found, _)| found.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
}

impl DcfHeader {
    fn parsed_headers(&self) -> Vec<DcfHeaderEntry> {
        self.raw_headers
            .lines()
            .filter_map(|line| {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    return None;
                }
                match trimmed.split_once(':') {
                    Some((k, v)) => Some(DcfHeaderEntry {
                        name: k.trim().to_string(),
                        value: v.trim().to_string(),
                    }),
                    None => Some(DcfHeaderEntry {
                        name: String::new(),
                        value: trimmed.to_string(),
                    }),
                }
            })
            .collect()
    }

    fn iv_hex(&self) -> String {
        hex::encode(self.iv)
    }

    fn rights_issuer(&self) -> Option<&str> {
        header_value(&self.raw_headers, "Rights-Issuer")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WsdcfInfo {
    pub path: String,
    pub file_size: u64,
    pub data_offset: u64,
    pub version: u8,
    pub r#type: String,
    pub uri: String,
    pub header_len: u64,
    pub content_len: u64,
    pub headers: Vec<DcfHeaderEntry>,
    pub raw_headers: String,
    pub iv: String,
}

impl WsdcfInfo {
    pub fn rights_issuer(&self) -> Option<&str> {
        header_value(&self.raw_headers, "Rights-Issuer")
    }
}

fn parse_header_prefix(buf: &[u8]) -> Result<Option<(DcfHeader, usize)>> {
    if buf.is_empty() {
        return Ok(None);
    }
    if buf[0] != 1 {
        bail!(
            "Invalid WSDCF stream: unexpected DCF version {} (expected 1)",
            buf[0]
        );
    }
    if buf.len() < 3 {
        return Ok(None);
    }

    let type_len = buf[1] as usize;
    let uri_len = buf[2] as usize;
    let mut pos = 3 + type_len + uri_len;
    if buf.len() < pos {
        return Ok(None);
    }
    let r#type = String::from_utf8_lossy(&buf[3..3 + type_len]).into_owned();
    let uri = String::from_utf8_lossy(&buf[3 + type_len..pos]).into_owned();

    let Some((header_len, n1)) = try_read_uintvar(&buf[pos..])? else {
        return Ok(None);
    };
    if header_len > MAX_DCF_HEADER_BYTES as u64 {
        bail!(
            "Invalid WSDCF header: header_len ({header_len} bytes) exceeds maximum ({MAX_DCF_HEADER_BYTES} bytes)"
        );
    }
    pos += n1;

    let Some((content_len, n2)) = try_read_uintvar(&buf[pos..])? else {
        return Ok(None);
    };
    pos += n2;

    let total_header_len = (header_len as usize)
        .checked_add(pos)
        .and_then(|n| n.checked_add(AES_BLOCK_SIZE))
        .ok_or_else(|| anyhow::anyhow!("WSDCF header length overflow"))?;
    if buf.len() < total_header_len {
        return Ok(None);
    }

    let raw_end = pos + header_len as usize;
    let header = DcfHeader {
        version: buf[0],
        r#type,
        uri,
        header_len,
        content_len,
        raw_headers: String::from_utf8_lossy(&buf[pos..raw_end]).into_owned(),
        iv: buf[raw_end..total_header_len].try_into()?,
    };
    Ok(Some((header, total_header_len)))
}

fn try_read_header_incremental(buf: &[u8]) -> Result<Option<(DcfHeader, usize)>> {
    parse_header_prefix(buf)
}

fn read_header<R: Read>(reader: &mut R) -> Result<(DcfHeader, u64)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 8192];
    loop {
        if let Some((header, len)) = parse_header_prefix(&buf)? {
            return Ok((header, len as u64));
        }
        let len = reader
            .read(&mut chunk)
            .context("Failed to parse WSDCF/DCF header")?;
        if len == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "failed to fill whole buffer",
            ))
            .context("Failed to parse WSDCF/DCF header");
        }
        buf.extend_from_slice(&chunk[..len]);
    }
}

pub fn inspect_file(path: &Path) -> Result<WsdcfInfo> {
    let file = File::open(path)
        .with_context(|| format!("Failed to open WSDCF file: {}", path.display()))?;
    let file_size = file
        .metadata()
        .with_context(|| format!("Failed to read metadata for {}", path.display()))?
        .len();

    let mut reader = BufReader::new(file);
    let (header, data_offset) = read_header(&mut reader)
        .with_context(|| format!("Invalid WSDCF file: {}", path.display()))?;

    let headers = header.parsed_headers();
    let iv = header.iv_hex();

    Ok(WsdcfInfo {
        path: path.display().to_string(),
        file_size,
        data_offset,
        version: header.version,
        r#type: header.r#type,
        uri: header.uri,
        header_len: header.header_len,
        content_len: header.content_len,
        headers,
        raw_headers: header.raw_headers,
        iv,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct WsdcfDecryptResult {
    pub input_path: String,
    pub output_path: String,
    pub content_type: String,
    pub uri: String,
    pub encrypted_bytes: u64,
    pub decrypted_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaddingMode {
    Rfc2630,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PayloadLayout {
    ciphertext_len: u64,
    expected_plaintext_len: Option<u64>,
}

fn strip_surrounding_quotes(s: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(stripped) = s
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return stripped;
        }
    }
    s
}

fn ensure_output_dir(dir: &Path) -> Result<()> {
    if !dir.as_os_str().is_empty() && dir.exists() && !dir.is_dir() {
        bail!("Output path is not a directory: {}", dir.display());
    }
    Ok(())
}

pub fn parse_aes128_key(raw: &str) -> Result<[u8; 16]> {
    let s = strip_surrounding_quotes(raw.trim()).trim();

    if s.is_empty() {
        bail!("Decryption key cannot be empty");
    }

    let hex_candidate = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    if hex_candidate.len() == 32 && hex_candidate.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut key = [0u8; AES_BLOCK_SIZE];
        hex::decode_to_slice(hex_candidate, &mut key).context("Failed to decode hex key")?;
        return Ok(key);
    }

    for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
        if let Ok(bytes) = engine.decode(s) {
            if bytes.len() == AES_BLOCK_SIZE {
                return bytes
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("Decoded key must be 16 bytes"));
            }
            bail!(
                "Invalid AES-128 key length: decoded {} bytes, expected 16 bytes (128 bits)",
                bytes.len()
            );
        }
    }

    bail!(
        "Invalid AES-128 key: expected 16 bytes encoded as base64 (e.g. from <KeyValue>) or 32-character hex"
    );
}

fn extension_for_content_type(content_type: &str) -> &'static str {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    match mime.as_str() {
        "video/mp4" | "video/m4v" | "video/x-m4v" => "mp4",
        "video/webm" => "webm",
        "video/x-matroska" | "video/matroska" => "mkv",
        "video/quicktime" => "mov",
        "video/mpeg" => "mpg",
        "video/mp2t" => "ts",
        "video/x-msvideo" => "avi",
        "video/x-flv" => "flv",
        "video/3gpp" => "3gp",
        "audio/mp4" | "audio/x-m4a" => "m4a",
        "audio/mpeg" => "mp3",
        "audio/aac" => "aac",
        "audio/ogg" => "ogg",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        _ => "bin",
    }
}

pub fn default_output_dir(input_path: &Path) -> PathBuf {
    input_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_output_path(
    input_path: &Path,
    content_type: &str,
    output_dir: Option<&Path>,
) -> Result<PathBuf> {
    let target_dir = match output_dir {
        Some(dir) if !dir.as_os_str().is_empty() => {
            ensure_output_dir(dir)?;
            dir.to_path_buf()
        }
        _ => input_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default(),
    };

    let stem = input_path
        .file_stem()
        .filter(|s| !s.is_empty())
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from("decrypted"));
    let ext = extension_for_content_type(content_type);

    let mut file_name = stem.clone();
    file_name.push(".");
    file_name.push(ext);
    let candidate = target_dir.join(file_name);

    if paths_refer_to_same_file(input_path, &candidate) {
        let mut safe_name = stem;
        safe_name.push(".decrypted.");
        safe_name.push(ext);
        return Ok(target_dir.join(safe_name));
    }

    Ok(candidate)
}

fn try_read_uintvar(slice: &[u8]) -> Result<Option<(u64, usize)>> {
    let mut value: u64 = 0;
    for (idx, &byte) in slice.iter().take(10).enumerate() {
        if value > (u64::MAX >> 7) {
            bail!("Invalid WSDCF header: VarInt overflowed u64");
        }
        value = (value << 7) | u64::from(byte & 0x7F);
        if (byte & 0x80) == 0 {
            return Ok(Some((value, idx + 1)));
        }
    }
    if slice.len() >= 10 {
        bail!("Invalid WSDCF header: unterminated VarInt (exceeded 10 bytes)");
    }
    Ok(None)
}

pub fn resolve_download_output_path(
    output_dir: &Path,
    redirect_url: &str,
    content_id: &str,
    part: u32,
    total_parts: u32,
    content_type: &str,
) -> Result<PathBuf> {
    ensure_output_dir(output_dir)?;

    let url_stem = reqwest::Url::parse(redirect_url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut segs| segs.next_back())
                .map(str::to_owned)
        })
        .filter(|seg| !seg.is_empty() && seg != "." && seg != ".." && !seg.contains(['/', '\\']))
        .and_then(|seg| {
            Path::new(&seg)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });

    let part_suffix = part.to_string();
    let stem = match url_stem {
        Some(stem) if total_parts > 1 && !stem.ends_with(&part_suffix) => {
            format!("{stem}_part{part}")
        }
        Some(stem) => stem,
        None if total_parts > 1 => format!("{content_id}_part{part}"),
        None => content_id.to_string(),
    };

    let ext = extension_for_content_type(content_type);
    let file_name = format!("{stem}.{ext}");
    if output_dir.as_os_str().is_empty() {
        Ok(PathBuf::from(file_name))
    } else {
        Ok(output_dir.join(file_name))
    }
}

pub struct DownloadDecryptRequest<'a> {
    pub auth_client: &'a DmmAuthClient,
    pub auth_path: &'a Path,
    pub download: &'a DownloadLinkResponse,
    pub content_id: &'a str,
    pub part: u32,
    pub total_parts: u32,
    pub output_dir: &'a Path,
}

pub async fn download_and_decrypt_stream<OnStage, OnStart, OnProgress>(
    request: &DownloadDecryptRequest<'_>,
    mut on_stage: OnStage,
    on_stream_start: OnStart,
    mut on_progress: OnProgress,
) -> Result<WsdcfDecryptResult>
where
    OnStage: FnMut(&str),
    OnStart: FnOnce(&Path, u64),
    OnProgress: FnMut(u64, u64),
{
    let DownloadDecryptRequest {
        auth_client,
        auth_path,
        download,
        content_id,
        part,
        total_parts,
        output_dir,
    } = *request;
    ensure_output_dir(output_dir)?;

    let auth_url = download.authenticated_url()?;
    let http = build_download_http_client(&auth_url, download)?;

    let mut response = http
        .get(&auth_url)
        .send()
        .await
        .with_context(|| format!("Failed to start download stream from {auth_url}"))?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let snippet: String = body.trim().chars().take(240).collect();
        bail!("Download stream returned HTTP {status} for {auth_url}: {snippet}");
    }

    let http_content_length = response.content_length();

    let mut header_buf = Vec::with_capacity(1024);
    let (header, data_offset) = loop {
        match response
            .chunk()
            .await
            .with_context(|| format!("Failed reading WSDCF header from {auth_url}"))?
        {
            Some(chunk) => {
                header_buf.extend_from_slice(&chunk);
                if let Some(parsed) = try_read_header_incremental(&header_buf)? {
                    break parsed;
                }
            }
            None => bail!("Download stream ended before a complete WSDCF header was received"),
        }
    };

    let padding_mode = parse_encryption_method(&header)?;
    let expected_plaintext_len = if let Some(total_http_len) = http_content_length {
        let layout = resolve_payload_layout(
            total_http_len,
            data_offset as u64,
            header.content_len,
            padding_mode,
        )?;
        layout.expected_plaintext_len
    } else {
        None
    };

    let total_ciphertext_bytes = http_content_length
        .and_then(|len| len.checked_sub(data_offset as u64))
        .unwrap_or_else(|| match padding_mode {
            PaddingMode::Rfc2630 => padded_len(header.content_len).unwrap_or(u64::MAX),
            PaddingMode::None => header.content_len,
        });

    let rights_url = header.rights_issuer().ok_or_else(|| {
        anyhow::anyhow!(
            "Downloaded WSDCF stream for '{content_id}' part {part} is missing a 'Rights-Issuer' header"
        )
    })?;
    on_stage("Fetching decryption key from Rights-Issuer...");
    let raw_key = rights::fetch_rights_key_value_with_client(auth_client, auth_path, rights_url)
        .await
        .with_context(|| {
            format!("Failed to fetch decryption key for '{content_id}' part {part}")
        })?;
    let key = parse_aes128_key(&raw_key).with_context(|| {
        format!("Rights endpoint {rights_url} returned an invalid AES-128 <KeyValue>")
    })?;

    let output_path = resolve_download_output_path(
        output_dir,
        &download.content_info.redirect,
        content_id,
        part,
        total_parts,
        &header.r#type,
    )?;
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create output directory: {}", parent.display()))?;
    }

    let temp_file = TempFile::sibling_of(&output_path);

    let out_file = File::create(&temp_file.path).with_context(|| {
        format!(
            "Failed to create temporary output file: {}",
            temp_file.path.display()
        )
    })?;
    let writer = BufWriter::with_capacity(STREAM_CHUNK_SIZE, out_file);
    let mut stream_dec = StreamingCbcDecryptor::new(
        key,
        header.iv,
        writer,
        padding_mode,
        expected_plaintext_len,
        header.content_len,
    );

    on_stream_start(&output_path, total_ciphertext_bytes);

    let initial_ct = &header_buf[data_offset..];
    if !initial_ct.is_empty() {
        let done = stream_dec.push_ciphertext(initial_ct)?;
        on_progress(done, total_ciphertext_bytes.max(done));
    }
    drop(header_buf);

    while let Some(chunk) = response.chunk().await.with_context(|| {
        format!("Failed reading encrypted stream for '{content_id}' part {part}")
    })? {
        if chunk.is_empty() {
            continue;
        }
        let done = stream_dec.push_ciphertext(&chunk)?;
        on_progress(done, total_ciphertext_bytes.max(done));
    }

    let (encrypted_bytes, decrypted_bytes) = stream_dec.finish()?;

    temp_file.commit(&output_path)?;

    Ok(WsdcfDecryptResult {
        input_path: auth_url,
        output_path: output_path.display().to_string(),
        content_type: header.r#type,
        uri: header.uri,
        encrypted_bytes,
        decrypted_bytes,
    })
}

fn build_download_http_client(
    auth_url: &str,
    download: &DownloadLinkResponse,
) -> Result<reqwest::Client> {
    let jar = Arc::new(Jar::default());
    if !download.cookie_info.name.is_empty() && !download.cookie_info.value.is_empty() {
        let mut cookie = format!(
            "{}={}",
            download.cookie_info.name, download.cookie_info.value
        );
        if !download.cookie_info.path.is_empty() {
            cookie.push_str(&format!("; Path={}", download.cookie_info.path));
        }
        if !download.cookie_info.domain.is_empty()
            && let Ok(parsed) = reqwest::Url::parse(auth_url)
            && let Some(host) = parsed.host_str()
        {
            let domain = download.cookie_info.domain.trim_start_matches('.');
            let host_lower = host.to_ascii_lowercase();
            let domain_lower = domain.to_ascii_lowercase();
            if host_lower == domain_lower || host_lower.ends_with(&format!(".{domain_lower}")) {
                cookie.push_str(&format!("; Domain={domain}"));
            }
        }
        let _ = rights::add_cookie(&jar, auth_url, &cookie);
    }
    rights::build_cookie_client(jar, rights::DEFAULT_MAX_REDIRECTS)
}

fn decrypt_blocks_inplace(decryptor: &mut Aes128CbcDec, data: &mut [u8]) {
    let inout: InOutBuf<'_, '_, u8> = data.into();
    let (blocks, tail) = inout.into_chunks();
    debug_assert!(tail.is_empty());
    decryptor.decrypt_blocks_inout(blocks);
}

struct StreamingCbcDecryptor<W: Write> {
    decryptor: Aes128CbcDec,
    writer: W,
    padding_mode: PaddingMode,
    expected_plaintext_len: Option<u64>,
    header_content_len: u64,
    pending: Vec<u8>,
    encrypted_bytes: u64,
    written_bytes: u64,
}

impl<W: Write> StreamingCbcDecryptor<W> {
    fn new(
        key: [u8; 16],
        iv: [u8; 16],
        writer: W,
        padding_mode: PaddingMode,
        expected_plaintext_len: Option<u64>,
        header_content_len: u64,
    ) -> Self {
        Self {
            pending: Vec::with_capacity(64 * 1024),
            decryptor: Aes128CbcDec::new(&key.into(), &iv.into()),
            writer,
            padding_mode,
            expected_plaintext_len,
            header_content_len,
            encrypted_bytes: 0,
            written_bytes: 0,
        }
    }

    fn ready_len(&self) -> usize {
        match self.padding_mode {
            PaddingMode::Rfc2630 => {
                if self.pending.len() <= AES_BLOCK_SIZE {
                    0
                } else {
                    ((self.pending.len() - 1) / AES_BLOCK_SIZE) * AES_BLOCK_SIZE
                }
            }
            PaddingMode::None => (self.pending.len() / AES_BLOCK_SIZE) * AES_BLOCK_SIZE,
        }
    }

    fn decrypt_ready(&mut self, ready_len: usize) -> Result<()> {
        decrypt_blocks_inplace(&mut self.decryptor, &mut self.pending[..ready_len]);

        let write_len = match (self.padding_mode, self.expected_plaintext_len) {
            (PaddingMode::None, Some(expected)) => expected
                .saturating_sub(self.written_bytes)
                .min(ready_len as u64) as usize,
            _ => ready_len,
        };
        self.writer
            .write_all(&self.pending[..write_len])
            .context("Failed writing decrypted stream chunk to disk")?;
        self.written_bytes += write_len as u64;
        self.pending.drain(..ready_len);
        Ok(())
    }

    fn push_ciphertext(&mut self, data: &[u8]) -> Result<u64> {
        if data.is_empty() {
            return Ok(self.encrypted_bytes);
        }

        self.encrypted_bytes += data.len() as u64;
        self.pending.extend_from_slice(data);

        let ready_len = self.ready_len();
        if ready_len > 0 {
            self.decrypt_ready(ready_len)?;
        }

        Ok(self.encrypted_bytes)
    }

    fn finish(mut self) -> Result<(u64, u64)> {
        let layout = resolve_payload_layout(
            self.encrypted_bytes,
            0,
            self.header_content_len,
            self.padding_mode,
        )?;

        match self.padding_mode {
            PaddingMode::Rfc2630 => {
                if self.pending.len() != AES_BLOCK_SIZE {
                    bail!(
                        "Encrypted stream ended with {} trailing bytes (expected {AES_BLOCK_SIZE}-byte final block)",
                        self.pending.len()
                    );
                }
                decrypt_blocks_inplace(&mut self.decryptor, &mut self.pending[..]);

                let last_block: &[u8; AES_BLOCK_SIZE] = self.pending[..AES_BLOCK_SIZE]
                    .try_into()
                    .expect("pending length verified as 16");
                let pad_len = validate_rfc2630_padding(last_block)?;
                let final_plain = &self.pending[..AES_BLOCK_SIZE - pad_len];
                self.writer
                    .write_all(final_plain)
                    .context("Failed writing final decrypted block to disk")?;
                self.written_bytes += final_plain.len() as u64;
            }
            PaddingMode::None => {
                if !self.pending.is_empty() {
                    bail!(
                        "Encrypted stream ended with {} trailing bytes (not a multiple of {AES_BLOCK_SIZE})",
                        self.pending.len()
                    );
                }
            }
        }

        if let Some(expected) = layout.expected_plaintext_len
            && self.written_bytes != expected
        {
            bail!(
                "Decrypted size mismatch: wrote {} bytes, expected {} bytes (wrong key or corrupted stream)",
                self.written_bytes,
                expected
            );
        }

        self.writer
            .flush()
            .context("Failed to flush decrypted output file")?;
        Ok((self.encrypted_bytes, self.written_bytes))
    }
}

pub fn decrypt_file<F>(
    input_path: &Path,
    key: &[u8; 16],
    output_dir: Option<&Path>,
    mut on_progress: F,
) -> Result<WsdcfDecryptResult>
where
    F: FnMut(u64, u64),
{
    let mut input = File::open(input_path)
        .with_context(|| format!("Failed to open WSDCF file: {}", input_path.display()))?;
    let file_size = input
        .metadata()
        .with_context(|| format!("Failed to read metadata for {}", input_path.display()))?
        .len();

    let (header, data_offset) = read_header(&mut input)
        .with_context(|| format!("Invalid WSDCF file: {}", input_path.display()))?;

    let padding_mode = parse_encryption_method(&header)?;
    let layout = resolve_payload_layout(file_size, data_offset, header.content_len, padding_mode)?;

    if padding_mode == PaddingMode::Rfc2630 {
        verify_final_block_padding(&mut input, data_offset, &header.iv, key, layout)?;
    }

    let output_path = resolve_output_path(input_path, &header.r#type, output_dir)?;
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create output directory: {}", parent.display()))?;
    }

    let temp_file = TempFile::sibling_of(&output_path);

    input
        .seek(SeekFrom::Start(data_offset))
        .context("Failed to seek to encrypted payload offset")?;

    let decrypted_bytes = {
        let out_file = File::create(&temp_file.path).with_context(|| {
            format!(
                "Failed to create temporary output file: {}",
                temp_file.path.display()
            )
        })?;
        let writer = BufWriter::with_capacity(STREAM_CHUNK_SIZE, out_file);
        let mut decryptor = StreamingCbcDecryptor::new(
            *key,
            header.iv,
            writer,
            padding_mode,
            layout.expected_plaintext_len,
            header.content_len,
        );
        let mut buf = vec![0u8; STREAM_CHUNK_SIZE];

        let mut remaining = layout.ciphertext_len;
        while remaining > 0 {
            let chunk_len = remaining.min(STREAM_CHUNK_SIZE as u64) as usize;
            input
                .read_exact(&mut buf[..chunk_len])
                .context("Failed while reading encrypted WSDCF payload")?;
            remaining -= chunk_len as u64;
            let processed = layout.ciphertext_len - remaining;
            decryptor.push_ciphertext(&buf[..chunk_len])?;
            on_progress(processed, layout.ciphertext_len);
        }

        let (encrypted_bytes, written) = decryptor.finish()?;
        debug_assert_eq!(encrypted_bytes, layout.ciphertext_len);
        written
    };

    temp_file.commit(&output_path)?;

    Ok(WsdcfDecryptResult {
        input_path: input_path.display().to_string(),
        output_path: output_path.display().to_string(),
        content_type: header.r#type,
        uri: header.uri,
        encrypted_bytes: layout.ciphertext_len,
        decrypted_bytes,
    })
}

fn parse_encryption_method(header: &DcfHeader) -> Result<PaddingMode> {
    let Some(value) = header_value(&header.raw_headers, "Encryption-Method") else {
        return Ok(PaddingMode::Rfc2630);
    };

    let mut parts = value.split(';');
    let method = parts.next().unwrap_or("").trim();
    if !method.eq_ignore_ascii_case("AES128CBC") {
        bail!(
            "Unsupported WSDCF Encryption-Method '{}' (only AES128CBC is supported)",
            value
        );
    }

    let mut padding = PaddingMode::Rfc2630;
    for param in parts {
        let trimmed = param.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("padding")
        {
            let val = v.trim();
            if val.eq_ignore_ascii_case("RFC2630")
                || val.eq_ignore_ascii_case("PKCS7")
                || val.eq_ignore_ascii_case("PKCS5")
            {
                padding = PaddingMode::Rfc2630;
            } else if val.eq_ignore_ascii_case("NONE") {
                padding = PaddingMode::None;
            } else {
                bail!("Unsupported WSDCF padding scheme '{val}' in Encryption-Method");
            }
        }
    }

    Ok(padding)
}

fn padded_len(content_len: u64) -> Option<u64> {
    content_len.checked_add((AES_BLOCK_SIZE as u64) - (content_len % AES_BLOCK_SIZE as u64))
}

fn resolve_payload_layout(
    file_size: u64,
    data_offset: u64,
    content_len: u64,
    padding_mode: PaddingMode,
) -> Result<PayloadLayout> {
    let remaining = file_size
        .checked_sub(data_offset)
        .filter(|&n| n > 0)
        .ok_or_else(|| anyhow::anyhow!("WSDCF file contains no encrypted payload after header"))?;

    if !remaining.is_multiple_of(AES_BLOCK_SIZE as u64) {
        bail!(
            "Encrypted payload length ({remaining} bytes) is not a multiple of {AES_BLOCK_SIZE} bytes; file may be truncated or corrupted"
        );
    }

    match padding_mode {
        PaddingMode::Rfc2630 => {
            let wsdcf_padded = padded_len(content_len);

            if wsdcf_padded == Some(remaining) {
                return Ok(PayloadLayout {
                    ciphertext_len: remaining,
                    expected_plaintext_len: Some(content_len),
                });
            }

            if content_len == remaining
                || content_len == remaining.saturating_add(AES_BLOCK_SIZE as u64)
            {
                return Ok(PayloadLayout {
                    ciphertext_len: remaining,
                    expected_plaintext_len: None,
                });
            }

            if wsdcf_padded.is_some_and(|expected| remaining < expected) {
                bail!(
                    "WSDCF file appears truncated (found {remaining} encrypted bytes after header, expected {} bytes for content_len={content_len})",
                    wsdcf_padded.unwrap()
                );
            }

            bail!(
                "WSDCF payload size mismatch: found {remaining} encrypted bytes after header, header content_len is {content_len}"
            );
        }
        PaddingMode::None => {
            if content_len > remaining {
                bail!(
                    "WSDCF file appears truncated (found {remaining} encrypted bytes after header, header content_len is {content_len})"
                );
            }
            Ok(PayloadLayout {
                ciphertext_len: remaining,
                expected_plaintext_len: Some(content_len),
            })
        }
    }
}

fn verify_final_block_padding<R: Read + Seek>(
    reader: &mut R,
    data_offset: u64,
    header_iv: &[u8; AES_BLOCK_SIZE],
    key: &[u8; AES_BLOCK_SIZE],
    layout: PayloadLayout,
) -> Result<()> {
    let last_block_offset = data_offset + layout.ciphertext_len - AES_BLOCK_SIZE as u64;
    let mut prev_iv = [0u8; AES_BLOCK_SIZE];
    let mut last_block = [0u8; AES_BLOCK_SIZE];

    if layout.ciphertext_len == AES_BLOCK_SIZE as u64 {
        prev_iv.copy_from_slice(header_iv);
        reader
            .seek(SeekFrom::Start(last_block_offset))
            .context("Failed to seek to final ciphertext block")?;
        reader
            .read_exact(&mut last_block)
            .context("Failed to read final ciphertext block")?;
    } else {
        reader
            .seek(SeekFrom::Start(last_block_offset - AES_BLOCK_SIZE as u64))
            .context("Failed to seek to trailing ciphertext blocks")?;
        reader
            .read_exact(&mut prev_iv)
            .context("Failed to read penultimate ciphertext block")?;
        reader
            .read_exact(&mut last_block)
            .context("Failed to read final ciphertext block")?;
    }

    let mut decryptor = Aes128CbcDec::new(&(*key).into(), &prev_iv.into());
    decrypt_blocks_inplace(&mut decryptor, &mut last_block);
    let pad_len = validate_rfc2630_padding(&last_block)?;
    if let Some(expected) = layout.expected_plaintext_len {
        let actual = layout.ciphertext_len - pad_len as u64;
        if actual != expected {
            bail!(
                "Decryption failed: unpadded length ({actual} bytes) does not match DCF header content length ({expected} bytes) — wrong key or corrupted file"
            );
        }
    }

    Ok(())
}

fn validate_rfc2630_padding(last_block: &[u8; AES_BLOCK_SIZE]) -> Result<usize> {
    let pad = last_block[AES_BLOCK_SIZE - 1] as usize;
    if pad == 0 || pad > AES_BLOCK_SIZE {
        bail!("Decryption failed: invalid RFC 2630/PKCS#7 padding (wrong key or corrupted file)");
    }
    if !last_block[AES_BLOCK_SIZE - pad..]
        .iter()
        .all(|&b| b as usize == pad)
    {
        bail!("Decryption failed: invalid RFC 2630/PKCS#7 padding (wrong key or corrupted file)");
    }
    Ok(pad)
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    false
}

struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn sibling_of(final_path: &Path) -> Self {
        let mut name = OsString::from(
            final_path
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("decrypted")),
        );
        name.push(".part");
        let path = match final_path.parent() {
            Some(parent) => parent.join(name),
            None => PathBuf::from(name),
        };
        Self { path }
    }

    fn commit(self, final_path: &Path) -> Result<()> {
        #[cfg(windows)]
        if final_path.exists() {
            let _ = fs::remove_file(final_path);
        }
        fs::rename(&self.path, final_path).with_context(|| {
            format!(
                "Failed to finalize decrypted file at {}",
                final_path.display()
            )
        })?;
        Ok(())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;

    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB ({bytes} bytes)", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB ({bytes} bytes)", b / MIB)
    } else if b >= KIB {
        format!("{:.2} KiB ({bytes} bytes)", b / KIB)
    } else {
        format!("{bytes} bytes")
    }
}

pub async fn pick_wsdcf_file_gui() -> Option<PathBuf> {
    if !has_gui_environment() {
        return None;
    }

    let handle = rfd::AsyncFileDialog::new()
        .set_title("Select a .wsdcf file")
        .add_filter("DMM WSDCF files", &["wsdcf", "dcf"])
        .add_filter("All files", &["*"])
        .pick_file()
        .await;

    handle.map(|f| f.path().to_path_buf())
}

fn has_gui_environment() -> bool {
    #[cfg(target_os = "linux")]
    {
        let has_display =
            std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some();
        let has_dbus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some();
        has_display && has_dbus
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

pub fn normalize_user_path(raw: &str) -> PathBuf {
    let s = strip_surrounding_quotes(raw.trim());

    if s == "~"
        && let Some(base) = directories::BaseDirs::new()
    {
        return base.home_dir().to_path_buf();
    }

    if let Some(rest) = s.strip_prefix("~/")
        && let Some(base) = directories::BaseDirs::new()
    {
        return base.home_dir().join(rest);
    }

    PathBuf::from(s)
}

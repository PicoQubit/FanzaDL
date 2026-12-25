use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use aes::cipher::{BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Block};
use anyhow::{Context, Result, bail, ensure};

use crate::dmm::clearkey::ContentKeys;

const MAX_METADATA_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FRAGMENT_SAMPLES: usize = 1_000_000;

pub fn read_kids(path: &Path) -> Result<BTreeSet<String>> {
    let moov = read_moov(path).with_context(|| format!("Failed to read {}", path.display()))?;
    Ok(kids(&read_tracks(&moov)?))
}

pub fn decrypted_path(input: &Path) -> PathBuf {
    let output = input.with_extension("mp4");
    if output == input {
        input.with_extension("decrypted.mp4")
    } else {
        output
    }
}

pub fn decrypt_file(input: &Path, keys: &ContentKeys) -> Result<PathBuf> {
    let output = decrypted_path(input);
    let mut temp = output.clone().into_os_string();
    temp.push(".part");
    let temp = PathBuf::from(temp);

    let result = decrypt_to(input, &temp, keys)
        .with_context(|| format!("Failed to decrypt {}", input.display()))
        .and_then(|()| {
            fs::rename(&temp, &output)
                .with_context(|| format!("Failed to finalize {}", output.display()))
        });
    if let Err(err) = result {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    Ok(output)
}

fn decrypt_to(input: &Path, output: &Path, keys: &ContentKeys) -> Result<()> {
    let mut input = File::open(input)?;
    let mut buffer = vec![0; 1024 * 1024];
    let mut start = Vec::new();
    let header = loop {
        match parse_header(&start) {
            Header::Streamable(header) => break header,
            Header::Unsupported => bail!("Unsupported or damaged MP4 file"),
            Header::Incomplete => {
                let len = input.read(&mut buffer)?;
                ensure!(len > 0, "MP4 file is truncated");
                start.extend_from_slice(&buffer[..len]);
            }
        }
    };

    let mut decryptor = FragmentDecryptor::new(header, keys)?;
    let mut writer = BufWriter::new(File::create(output)?);
    let mut plaintext = Vec::new();
    decryptor.push(&start, &mut plaintext)?;
    writer.write_all(&plaintext)?;
    loop {
        let len = input.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        plaintext.clear();
        decryptor.push(&buffer[..len], &mut plaintext)?;
        writer.write_all(&plaintext)?;
    }
    decryptor.finish()?;
    writer.flush()?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Header {
    Incomplete,

    Streamable(StreamHeader),

    Unsupported,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StreamHeader {
    pub kids: BTreeSet<String>,
    tracks: Tracks,
}

pub fn parse_header(data: &[u8]) -> Header {
    let mut rest = data;
    let mut tracks = None;
    loop {
        let Some((size, kind)) = box_header(rest) else {
            return Header::Incomplete;
        };

        let known = matches!(
            &kind,
            b"ftyp" | b"styp" | b"moov" | b"moof" | b"sidx" | b"free" | b"skip" | b"uuid" | b"pdin"
        );
        if !known || size < 8 || size as u64 > MAX_METADATA_BYTES {
            return Header::Unsupported;
        }
        let Some((current, after)) = rest.split_at_checked(size) else {
            return Header::Incomplete;
        };
        match &kind {
            b"moov" => tracks = read_tracks(&current[8..]).ok(),
            b"moof" => {
                let Some(tracks) = tracks else {
                    return Header::Unsupported;
                };
                let kids = kids(&tracks);
                if kids.is_empty() || read_samples(current, &tracks).is_err() {
                    return Header::Unsupported;
                }
                return Header::Streamable(StreamHeader { kids, tracks });
            }
            _ => {}
        }
        rest = after;
    }
}

pub struct FragmentDecryptor {
    tracks: Tracks,
    ciphers: BTreeMap<[u8; 16], Aes128>,

    pending: Vec<u8>,
}

impl FragmentDecryptor {
    pub fn new(header: StreamHeader, keys: &ContentKeys) -> Result<Self> {
        let missing: Vec<&str> = header
            .kids
            .iter()
            .filter(|kid| !keys.contains_key(*kid))
            .map(String::as_str)
            .collect();
        ensure!(missing.is_empty(), "No key for KID {}", missing.join(", "));

        let mut ciphers = BTreeMap::new();
        for kid in &header.kids {
            let mut kid_bytes = [0; 16];
            hex::decode_to_slice(kid, &mut kid_bytes)
                .with_context(|| format!("Invalid KID {kid}"))?;
            let mut key = [0; 16];
            hex::decode_to_slice(&keys[kid], &mut key)
                .with_context(|| format!("Invalid key for KID {kid}"))?;
            ciphers.insert(kid_bytes, Aes128::new(&key.into()));
        }
        Ok(Self {
            tracks: header.tracks,
            ciphers,
            pending: Vec::new(),
        })
    }

    pub fn push(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        self.pending.extend_from_slice(data);
        let mut done = 0;
        while let Some(len) = self.complete_unit(done)? {
            let unit = &mut self.pending[done..done + len];
            match &unit[4..8] {
                b"moov" => hide_track_encryption(&mut unit[8..]),
                b"moof" => decrypt_fragment(unit, &self.tracks, &self.ciphers)
                    .context("Damaged or unsupported MP4 fragment")?,
                _ => {}
            }
            done += len;
        }
        out.extend_from_slice(&self.pending[..done]);
        self.pending.drain(..done);
        Ok(())
    }

    pub fn finish(&self) -> Result<()> {
        ensure!(
            self.pending.is_empty(),
            "MP4 file ends in the middle of a fragment"
        );
        Ok(())
    }

    fn complete_unit(&self, start: usize) -> Result<Option<usize>> {
        let mut end = start;
        loop {
            let Some((size, kind)) = box_header(&self.pending[end..]) else {
                return Ok(None);
            };
            ensure!(size >= 8, "Unsupported MP4 box size");
            end += size;
            if end > self.pending.len() {
                return Ok(None);
            }
            if &self.pending[start + 4..start + 8] != b"moof" || &kind == b"mdat" {
                return Ok(Some(end - start));
            }
        }
    }
}

type Tracks = BTreeMap<u32, Track>;

#[derive(Debug, PartialEq, Eq)]
struct Track {
    default_sample_size: Option<u32>,
    encryption: Option<TrackEncryption>,
}

#[derive(Debug, PartialEq, Eq)]
struct TrackEncryption {
    kid: [u8; 16],
    iv_size: usize,
}

fn kids(tracks: &Tracks) -> BTreeSet<String> {
    tracks
        .values()
        .filter_map(|track| track.encryption.as_ref())
        .map(|encryption| hex::encode(encryption.kid))
        .collect()
}

fn read_tracks(moov: &[u8]) -> Result<Tracks> {
    let mut default_sizes: BTreeMap<u32, u32> = BTreeMap::new();
    for trex in descend(moov, &[b"mvex", b"trex"])? {
        default_sizes.insert(u32_at(trex, 4)?, u32_at(trex, 16)?);
    }

    let mut tracks = Tracks::new();
    for trak in children(moov, b"trak")? {
        let [tkhd] = children(trak, b"tkhd")?[..] else {
            bail!("MP4 track has no single header");
        };

        let id = u32_at(tkhd, if tkhd.first() == Some(&1) { 20 } else { 12 })?;

        let mut encryption = None;
        for stsd in descend(trak, &[b"mdia", b"minf", b"stbl", b"stsd"])? {
            let body = stsd.get(8..).context("MP4 box is truncated")?;
            let entries = box_list(body)?;
            for entry in &entries {
                let Some(fields) = sample_entry_fields(&entry.kind) else {
                    continue;
                };
                ensure!(entries.len() == 1, "MP4 track changes its encryption");
                let info = entry
                    .payload(body)
                    .get(fields..)
                    .context("MP4 box is truncated")?;
                encryption = Some(read_encryption(info)?);
            }
        }

        let default_sample_size = default_sizes.get(&id).copied().filter(|&size| size > 0);
        let track = Track {
            default_sample_size,
            encryption,
        };
        ensure!(tracks.insert(id, track).is_none(), "Duplicate MP4 track");
    }
    Ok(tracks)
}

fn sample_entry_fields(kind: &[u8; 4]) -> Option<usize> {
    match kind {
        b"encv" => Some(78),
        b"enca" => Some(28),
        _ => None,
    }
}

fn read_encryption(entry: &[u8]) -> Result<TrackEncryption> {
    let mut schemes = Vec::new();
    let mut codecs = Vec::new();
    let mut kid_entries = Vec::new();
    for sinf in descend(entry, &[b"sinf"])? {
        for found in box_list(sinf)? {
            let part = found.payload(sinf);
            match &found.kind {
                b"schm" => schemes.push(part),
                b"frma" => codecs.push(part),
                b"schi" => {
                    for inner in box_list(part)? {
                        if &inner.kind == b"tenc" {
                            kid_entries.push(inner.payload(part));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let [schm] = schemes[..] else {
        bail!("Encrypted MP4 track has no scheme");
    };
    ensure!(
        schm.get(4..8) == Some(b"cenc"),
        "Unsupported MP4 encryption scheme (only cenc is supported)"
    );
    let [frma] = codecs[..] else {
        bail!("Encrypted MP4 track has no codec");
    };
    ensure!(frma.len() == 4, "Encrypted MP4 track has no codec");

    let [tenc] = kid_entries[..] else {
        bail!("Encrypted MP4 track has no key ID");
    };
    let kid: [u8; 16] = tenc
        .get(8..24)
        .context("Encrypted MP4 track has no key ID")?
        .try_into()?;
    ensure!(
        tenc[6] == 1 && matches!(tenc[7], 8 | 16),
        "Unsupported MP4 encryption parameters"
    );
    Ok(TrackEncryption {
        kid,
        iv_size: tenc[7].into(),
    })
}

struct Sample<'a> {
    kid: &'a [u8; 16],

    start: usize,
    size: usize,
    iv: [u8; 16],

    ranges: Vec<(usize, usize)>,
}

const TFHD_BASE_DATA_OFFSET: u32 = 0x1;
const TFHD_DEFAULT_BASE_IS_MOOF: u32 = 0x02_0000;
const TFHD_SAMPLE_DESCRIPTION_INDEX: u32 = 0x2;
const TFHD_DEFAULT_SAMPLE_DURATION: u32 = 0x8;
const TFHD_DEFAULT_SAMPLE_SIZE: u32 = 0x10;

const TRUN_DATA_OFFSET: u32 = 0x1;
const TRUN_FIRST_SAMPLE_FLAGS: u32 = 0x4;
const TRUN_SAMPLE_DURATION: u32 = 0x100;
const TRUN_SAMPLE_SIZE: u32 = 0x200;
const TRUN_SAMPLE_FLAGS: u32 = 0x400;
const TRUN_SAMPLE_COMPOSITION_OFFSETS: u32 = 0x800;

fn read_samples<'a>(moof: &[u8], tracks: &'a Tracks) -> Result<Vec<Sample<'a>>> {
    let trafs = children(moof.get(8..).unwrap_or_default(), b"traf")?;
    ensure!(!trafs.is_empty(), "MP4 fragment has no tracks");
    let mut samples = Vec::new();
    for traf in &trafs {
        let mut headers = Vec::new();
        let mut groups = Vec::new();
        let mut runs = Vec::new();
        let mut encryption_info = Vec::new();
        for found in box_list(traf)? {
            let part = found.payload(traf);
            match &found.kind {
                b"tfhd" => headers.push(part),
                b"sgpd" => groups.push(part),
                b"trun" => runs.push(part),
                b"senc" => encryption_info.push(part),
                _ => {}
            }
        }

        let [tfhd] = headers[..] else {
            bail!("MP4 fragment has no single track header");
        };
        let flags = u32_at(tfhd, 0)?;
        ensure!(
            flags & TFHD_BASE_DATA_OFFSET == 0,
            "MP4 fragment uses absolute file offsets"
        );
        ensure!(
            trafs.len() == 1 || flags & TFHD_DEFAULT_BASE_IS_MOOF != 0,
            "MP4 fragment has ambiguous offsets"
        );
        let track = tracks
            .get(&u32_at(tfhd, 4)?)
            .context("MP4 fragment belongs to an unknown track")?;
        let Some(encryption) = &track.encryption else {
            continue;
        };
        for group in &groups {
            ensure!(
                group.get(4..8) != Some(b"seig"),
                "MP4 key rotation is not supported"
            );
        }

        let skipped = [TFHD_SAMPLE_DESCRIPTION_INDEX, TFHD_DEFAULT_SAMPLE_DURATION]
            .into_iter()
            .filter(|&flag| flags & flag != 0)
            .count();
        let default_size = match flags & TFHD_DEFAULT_SAMPLE_SIZE {
            0 => track.default_sample_size,
            _ => Some(u32_at(tfhd, 8 + 4 * skipped)?),
        };
        let first = samples.len();
        let mut next = None;
        for trun in &runs {
            read_run(trun, default_size, &encryption.kid, &mut next, &mut samples)?;
            ensure!(
                samples.len() <= MAX_FRAGMENT_SAMPLES,
                "MP4 fragment has too many samples"
            );
        }
        if samples.len() > first {
            let [senc] = encryption_info[..] else {
                bail!("MP4 fragment has no encryption info");
            };
            read_ivs(senc, encryption.iv_size, &mut samples[first..])?;
        }
    }
    Ok(samples)
}

fn read_run<'a>(
    trun: &[u8],
    default_size: Option<u32>,
    kid: &'a [u8; 16],
    next: &mut Option<usize>,
    samples: &mut Vec<Sample<'a>>,
) -> Result<()> {
    let flags = u32_at(trun, 0)?;
    let count = u32_at(trun, 4)? as usize;
    ensure!(
        count <= MAX_FRAGMENT_SAMPLES,
        "MP4 fragment has too many samples"
    );
    let mut at = 8;
    let mut pos = if flags & TRUN_DATA_OFFSET != 0 {
        at += 4;
        usize::try_from(u32_at(trun, 8)?)?
    } else {
        next.context("MP4 fragment does not say where its data is")?
    };
    if flags & TRUN_FIRST_SAMPLE_FLAGS != 0 {
        at += 4;
    }

    let entry_len = usize::from(flags & TRUN_SAMPLE_DURATION != 0) * 4
        + usize::from(flags & TRUN_SAMPLE_SIZE != 0) * 4
        + usize::from(flags & TRUN_SAMPLE_FLAGS != 0) * 4
        + usize::from(flags & TRUN_SAMPLE_COMPOSITION_OFFSETS != 0) * 4;
    let size_offset = usize::from(flags & TRUN_SAMPLE_DURATION != 0) * 4;
    for _ in 0..count {
        let size = if flags & TRUN_SAMPLE_SIZE != 0 {
            u32_at(trun, at + size_offset)?
        } else {
            default_size.context("MP4 samples have no size")?
        } as usize;
        at += entry_len;
        samples.push(Sample {
            kid,
            start: pos,
            size,
            iv: [0; 16],
            ranges: Vec::new(),
        });
        pos = pos.checked_add(size).context("MP4 sample is too large")?;
    }
    ensure!(at <= trun.len(), "MP4 box is truncated");
    *next = Some(pos);
    Ok(())
}

fn read_ivs(senc: &[u8], iv_size: usize, samples: &mut [Sample]) -> Result<()> {
    let has_ranges = u32_at(senc, 0)? & 0x2 != 0;
    ensure!(
        u32_at(senc, 4)? as usize == samples.len(),
        "MP4 fragment has encryption info for a different number of samples"
    );
    let truncated = "MP4 encryption info is truncated";
    let mut rest = &senc[8..];
    for sample in samples {
        let (iv, after) = rest.split_at_checked(iv_size).context(truncated)?;
        sample.iv[..iv_size].copy_from_slice(iv);
        rest = after;
        if has_ranges {
            let (count, after) = rest.split_first_chunk::<2>().context(truncated)?;
            let len = usize::from(u16::from_be_bytes(*count)) * 6;
            let (ranges, after) = after.split_at_checked(len).context(truncated)?;
            sample.ranges = ranges
                .as_chunks::<6>()
                .0
                .iter()
                .map(|range| {
                    let clear = u16::from_be_bytes(range[0..2].try_into().unwrap());
                    let encrypted = u32::from_be_bytes(range[2..6].try_into().unwrap());
                    (clear.into(), encrypted as usize)
                })
                .collect();
            rest = after;
        }
    }
    Ok(())
}

fn decrypt_fragment(
    fragment: &mut [u8],
    tracks: &Tracks,
    ciphers: &BTreeMap<[u8; 16], Aes128>,
) -> Result<()> {
    let (moof_len, _) = box_header(fragment).context("MP4 box is truncated")?;
    let (moof, media) = fragment
        .split_at_mut_checked(moof_len)
        .context("MP4 box is truncated")?;
    for sample in read_samples(moof, tracks)? {
        let data = sample
            .start
            .checked_sub(moof_len)
            .and_then(|start| media.get_mut(start..)?.get_mut(..sample.size))
            .context("MP4 fragment is missing media data")?;
        let cipher = &ciphers[sample.kid];
        decrypt_sample(data, cipher, sample.iv, &sample.ranges)?;
    }

    for traf_box in box_list(&moof[8..])? {
        if &traf_box.kind == b"traf" {
            let traf_start = 8 + traf_box.offset;
            let traf = &mut moof[traf_start..traf_start + traf_box.size];
            let inner_boxes: Vec<usize> = box_list(&traf[8..])?
                .iter()
                .filter(|inner| matches!(&inner.kind, b"senc" | b"saiz" | b"saio"))
                .map(|inner| inner.offset)
                .collect();
            for inner in inner_boxes {
                set_box_type(&mut traf[8 + inner..], b"free");
            }
        }
    }
    Ok(())
}

fn decrypt_sample(
    data: &mut [u8],
    cipher: &Aes128,
    iv: [u8; 16],
    ranges: &[(usize, usize)],
) -> Result<()> {
    struct CtrStream<'a> {
        cipher: &'a Aes128,
        nonce: [u8; 8],
        counter: u64,
        blocks: [Block; 64],
        used: usize,
    }

    impl CtrStream<'_> {
        fn refill(&mut self) {
            for block in &mut self.blocks {
                block[..8].copy_from_slice(&self.nonce);
                block[8..].copy_from_slice(&self.counter.to_be_bytes());
                self.counter = self.counter.wrapping_add(1);
            }
            self.cipher.encrypt_blocks(&mut self.blocks);
            self.used = 0;
        }

        fn apply(&mut self, mut data: &mut [u8]) {
            while !data.is_empty() {
                if self.used == self.blocks.len() * 16 {
                    self.refill();
                }
                let keys = Block::slice_as_flattened(&self.blocks);
                let len = data.len().min(keys.len() - self.used);
                let (now, later) = data.split_at_mut(len);
                now.iter_mut()
                    .zip(&keys[self.used..])
                    .for_each(|(byte, key)| *byte ^= key);
                self.used += len;
                data = later;
            }
        }
    }

    let (nonce, counter) = iv.split_at(8);
    let mut stream = CtrStream {
        cipher,
        nonce: nonce.try_into()?,
        counter: u64::from_be_bytes(counter.try_into()?),
        blocks: [Block::default(); 64],
        used: 64 * 16,
    };

    if ranges.is_empty() {
        stream.apply(data);
        return Ok(());
    }
    let mut rest = data;
    for &(clear, encrypted) in ranges {
        let (current, after) = clear
            .checked_add(encrypted)
            .and_then(|len| rest.split_at_mut_checked(len))
            .context("MP4 encryption info exceeds its sample")?;
        stream.apply(&mut current[clear..]);
        rest = after;
    }
    Ok(())
}

fn hide_track_encryption(moov: &mut [u8]) {
    for found in box_list(moov).unwrap_or_default() {
        let current = &mut moov[found.offset..found.offset + found.size];
        match &found.kind {
            b"pssh" => set_box_type(current, b"free"),
            b"trak" | b"mdia" | b"minf" | b"stbl" => {
                hide_track_encryption(&mut current[8..]);
            }
            b"stsd" => hide_entry_encryption(current),
            _ => {}
        }
    }
}

fn hide_entry_encryption(stsd: &mut [u8]) {
    let Some(entry) = stsd.get_mut(16..) else {
        return;
    };
    let Some((size, kind)) = box_header(entry) else {
        return;
    };
    let Some(fields) = sample_entry_fields(&kind) else {
        return;
    };
    let Some(info) = entry.get_mut(8 + fields..size) else {
        return;
    };
    let codec = descend(info, &[b"sinf", b"frma"])
        .ok()
        .and_then(|frma| frma.first()?.first_chunk::<4>().copied());
    for found in box_list(info).unwrap_or_default() {
        if &found.kind == b"sinf" {
            let at = found.offset;
            set_box_type(&mut info[at..], b"free");
        }
    }
    if let Some(codec) = codec {
        set_box_type(entry, &codec);
    }
}

fn read_moov(path: &Path) -> Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut pos = 0;
    while pos + 8 <= file_len {
        let mut header = [0u8; 8];
        file.read_exact(&mut header)?;
        let (size32, kind) = header.split_at(4);
        let (header_len, size) = match u32::from_be_bytes(size32.try_into()?) {
            0 => (8, file_len - pos),
            1 => {
                let mut large = [0u8; 8];
                file.read_exact(&mut large)?;
                (16, u64::from_be_bytes(large))
            }
            size => (8, u64::from(size)),
        };
        ensure!(
            size >= header_len && size <= file_len - pos,
            "Not a valid MP4 file (bad box size at byte {pos})"
        );
        if kind == b"moov" {
            let len = size - header_len;
            ensure!(len <= MAX_METADATA_BYTES, "MP4 moov box is too large");
            let mut moov = vec![0; usize::try_from(len)?];
            file.read_exact(&mut moov)?;
            return Ok(moov);
        }
        file.seek(SeekFrom::Current(
            i64::try_from(size - header_len).unwrap_or(i64::MAX),
        ))?;
        pos += size;
    }
    bail!("Not a valid MP4 file (no moov box)")
}

fn box_header(data: &[u8]) -> Option<(usize, [u8; 4])> {
    let (header, _) = data.split_first_chunk::<8>()?;
    let [a, b, c, d, kind @ ..] = *header;
    Some((u32::from_be_bytes([a, b, c, d]) as usize, kind))
}

fn set_box_type(data: &mut [u8], kind: &[u8; 4]) {
    data[4..8].copy_from_slice(kind);
}

struct Mp4Box {
    offset: usize,
    size: usize,
    kind: [u8; 4],
}

impl Mp4Box {
    fn payload<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        &data[self.offset + 8..self.offset + self.size]
    }
}

fn box_list(data: &[u8]) -> Result<Vec<Mp4Box>> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let (size, kind) = box_header(&data[at..]).context("MP4 box is truncated")?;
        ensure!(
            size >= 8 && size <= data.len() - at,
            "MP4 box has an invalid size"
        );
        found.push(Mp4Box {
            offset: at,
            size,
            kind,
        });
        at += size;
    }
    Ok(found)
}

fn children<'a>(data: &'a [u8], kind: &[u8; 4]) -> Result<Vec<&'a [u8]>> {
    Ok(box_list(data)?
        .iter()
        .filter(|found| &found.kind == kind)
        .map(|found| found.payload(data))
        .collect())
}

fn descend<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> Result<Vec<&'a [u8]>> {
    let mut level = vec![data];
    for kind in path {
        let mut next = Vec::new();
        for data in level {
            next.extend(children(data, kind)?);
        }
        level = next;
    }
    Ok(level)
}

fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    let bytes = data.get(at..).and_then(|data| data.first_chunk::<4>());
    Ok(u32::from_be_bytes(*bytes.context("MP4 box is truncated")?))
}

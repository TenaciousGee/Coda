// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 The Coda contributors

//! Verify files that were already ripped.
//!
//! * **Integrity**: FLAC stores an MD5 of its audio; we decode and compare. Other
//!   lossless formats are checked for decode errors.
//! * **AccurateRip**: needs the original disc layout. Coda rips carry it in a `CDTOC`
//!   tag; otherwise it is rebuilt from the exact track lengths (complete albums only).
//!   Tracks that don't match are retried at other read offsets, so rips made with
//!   a different (or no) offset correction can still be confirmed.

use crate::accuraterip::{self, ArData, ArResult, TrackCrc};
use crate::cdrom::SAMPLES_PER_SECTOR;
use crate::encoder::{self, SourceInfo};
use crate::tags::{self, TrackMeta};
use anyhow::{bail, Result};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

const SPS: usize = SAMPLES_PER_SECTOR;
/// Offset search range, in samples (5 sectors, as AccurateRip uses).
const RANGE: i32 = 2940;

#[derive(Debug, Clone)]
pub struct VFile {
    pub path: PathBuf,
    pub meta: TrackMeta,
    pub src: SourceInfo,
}

impl VFile {
    fn cd_format(&self) -> bool {
        self.src.lossless && self.src.sample_rate == 44_100 && self.src.bits == Some(16) && self.src.channels == 2
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Integrity {
    NotChecked,
    /// FLAC MD5 matches the decoded audio
    Verified,
    /// decoded without errors, but the format stores no checksum to compare
    Decoded,
    Failed(String),
}

impl Integrity {
    pub fn label(&self) -> String {
        match self {
            Integrity::NotChecked => "–".into(),
            Integrity::Verified => "Intact (MD5)".into(),
            Integrity::Decoded => "Decodes cleanly".into(),
            Integrity::Failed(e) => format!("Damaged: {e}"),
        }
    }
    /// Short form for the table (details go on the line under the file name).
    pub fn short(&self) -> String {
        match self {
            Integrity::Failed(_) => "Damaged".into(),
            other => other.label(),
        }
    }
    pub fn state(&self) -> i32 {
        match self {
            Integrity::Verified => 2,
            Integrity::Decoded => 3,
            Integrity::Failed(_) => 5,
            Integrity::NotChecked => 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VTrack {
    /// 0-based audio track on the original disc
    pub disc_track: Option<usize>,
    pub crc: Option<TrackCrc>,
    pub ar: Option<ArResult>,
    /// matched only at a different read offset
    pub at_offset: bool,
    pub integrity: Integrity,
    pub note: String,
}

impl VTrack {
    fn new() -> Self {
        Self { disc_track: None, crc: None, ar: None, at_offset: false, integrity: Integrity::NotChecked, note: String::new() }
    }
    /// Compact AccurateRip result for the table; the full wording is in the report.
    pub fn ar_label(&self) -> String {
        match &self.ar {
            None if !self.note.is_empty() => self.note.clone(),
            None => "–".into(),
            Some(ArResult::Accurate { v2, confidence, .. }) => format!(
                "Accurate{} · {confidence} rip{} (v{})",
                if self.at_offset { " at offset" } else { "" },
                if *confidence == 1 { "" } else { "s" },
                if *v2 { 2 } else { 1 }
            ),
            Some(ArResult::Mismatch { .. }) => "Not accurate".into(),
            Some(ArResult::NotInDatabase) => "Not in database".into(),
        }
    }
    pub fn ar_state(&self) -> i32 {
        match &self.ar {
            Some(r) if r.is_accurate() => 2,
            Some(ArResult::Mismatch { .. }) => 4,
            Some(ArResult::NotInDatabase) => 0,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VStatus {
    NotChecked,
    Checking,
    Done { label: String, state: i32 },
    Error(String),
}

impl VStatus {
    pub fn label(&self) -> String {
        match self {
            VStatus::NotChecked => "Not checked".into(),
            VStatus::Checking => "Checking…".into(),
            VStatus::Done { label, .. } => label.clone(),
            VStatus::Error(e) => e.clone(),
        }
    }
    pub fn state(&self) -> i32 {
        match self {
            VStatus::NotChecked => 0,
            VStatus::Checking => 1,
            VStatus::Done { state, .. } => *state,
            VStatus::Error(_) => 5,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VAlbum {
    pub files: Vec<VFile>,
    pub folder: PathBuf,
    pub results: Vec<VTrack>,
    pub status: VStatus,
    /// where the disc layout came from, or why it couldn't be found
    pub layout: String,
    pub ar_id: String,
    pub offset: Option<i32>,
    pub summary: String,
}

impl VAlbum {
    pub fn title(&self) -> String {
        let a = self.files.iter().map(|f| f.meta.album.as_str()).find(|s| !s.is_empty()).unwrap_or_default().to_string();
        let mut t = if a.is_empty() { self.folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() } else { a };
        let d = self.files.first().map(|f| (f.meta.disc, f.meta.disc_total)).unwrap_or((0, 0));
        if d.1 > 1 {
            t.push_str(&format!(" (Disc {})", d.0));
        }
        t
    }
    pub fn artist(&self) -> String {
        let f = self.files.first().map(|f| &f.meta);
        f.map(|m| if m.album_artist.is_empty() { m.artist.clone() } else { m.album_artist.clone() }).unwrap_or_default()
    }
}

/// Read files and group them into discs (folder + disc number).
pub fn load(paths: &[PathBuf], recursive: bool, ffmpeg: &str) -> Vec<VAlbum> {
    let items = crate::converter::scan(paths, recursive);
    let mut groups: Vec<(String, VAlbum)> = Vec::new();
    for item in items {
        let mut meta = tags::read(&item.path);
        if meta.title.is_empty() && meta.artist.is_empty() {
            tags::read_ffmpeg(ffmpeg, &item.path, &mut meta);
        }
        let src = encoder::probe(ffmpeg, &item.path);
        let folder = item.path.parent().map(Path::to_path_buf).unwrap_or_default();
        let key = format!("{}|{}", folder.display(), meta.disc);
        let file = VFile { path: item.path, meta, src };
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, a)) => a.files.push(file),
            None => groups.push((
                key,
                VAlbum { files: vec![file], folder, results: vec![], status: VStatus::NotChecked, layout: String::new(), ar_id: String::new(), offset: None, summary: String::new() },
            )),
        }
    }
    groups
        .into_iter()
        .map(|(_, mut a)| {
            a.files.sort_by(|x, y| (x.meta.track, x.path.file_name()).cmp(&(y.meta.track, y.path.file_name())));
            a.results = vec![VTrack::new(); a.files.len()];
            a
        })
        .collect()
}

pub struct Options {
    pub integrity: bool,
    pub try_offsets: bool,
}

/// Decode to raw PCM in the source's own sample format. Returns the audio plus any
/// decoder error (a damaged file still yields audio, so other checks can carry on).
fn decode(ffmpeg: &str, path: &Path, codec: &str, cancel: &AtomicBool) -> Result<(Vec<u8>, Option<String>)> {
    let mut child = Command::new(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:a:0", "-c:a", codec, "-f", &codec[4..], "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut out = Vec::new();
    let mut stdout = child.stdout.take().unwrap();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            bail!("cancelled");
        }
        let n = stdout.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    let mut err = String::new();
    let _ = child.stderr.take().unwrap().read_to_string(&mut err);
    let st = child.wait()?;
    let err = err.lines().next().unwrap_or("").trim().to_string();
    let problem = if !err.is_empty() {
        Some(err)
    } else if !st.success() {
        Some("decoder error".to_string())
    } else {
        None
    };
    if out.is_empty() {
        bail!("{}", problem.unwrap_or_else(|| "no audio".into()));
    }
    Ok((out, problem))
}

/// PCM codec and bytes per sample matching what FLAC hashes for this bit depth.
fn pcm_for(bits: Option<u8>) -> (&'static str, usize) {
    match bits {
        Some(24) => ("pcm_s24le", 3),
        Some(32) => ("pcm_s32le", 4),
        Some(8) => ("pcm_u8", 1),
        _ => ("pcm_s16le", 2),
    }
}

/// Disc layout as absolute sector starts + lead-out.
#[derive(Debug)]
struct Layout {
    toc: cdtoc::Toc,
    /// per file: 0-based disc track
    map: Vec<Option<usize>>,
    from_tag: bool,
}

fn track_sectors(toc: &cdtoc::Toc, i: usize) -> u32 {
    let a = toc.audio_sectors();
    let end = a.get(i + 1).copied().unwrap_or_else(|| toc.audio_leadout());
    end - a[i]
}

/// Work out the disc layout, needing sample counts only when rebuilding.
fn layout(files: &[VFile], samples: &[u64]) -> std::result::Result<Layout, String> {
    // 1) a CDTOC tag written at rip time (Coda, EAC/foobar2000 and others use this format)
    if let Some(toc) = files.iter().find_map(|f| tags::read_custom(&f.path, "CDTOC")).and_then(|s| cdtoc::Toc::from_cdtoc(s.trim()).ok()) {
        let n = toc.audio_len();
        let numbered = files.iter().all(|f| f.meta.track > 0);
        let map = files
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let t = if numbered { f.meta.track as usize - 1 } else { i };
                (t < n).then_some(t)
            })
            .collect();
        return Ok(Layout { toc, map, from_tag: true });
    }
    // 2) rebuild from exact lengths: needs every track, cut on CD sector boundaries
    let total = files.iter().map(|f| f.meta.track_total).max().unwrap_or(0) as usize;
    if total > files.len() {
        return Err(format!("only {} of {} tracks are here; add the whole album (or rip with Coda, which records the disc layout)", files.len(), total));
    }
    if let Some((f, _)) = files.iter().zip(samples).find(|(_, s)| **s % SPS as u64 != 0) {
        return Err(format!(
            "{} isn't a whole number of CD sectors long, so it was probably edited or didn't come from a CD rip",
            f.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        ));
    }
    let mut starts = Vec::with_capacity(files.len());
    let mut pos: u32 = 150;
    for s in samples {
        starts.push(pos);
        pos += (*s / SPS as u64) as u32;
    }
    let toc = cdtoc::Toc::from_parts(starts, None, pos).map_err(|e| format!("couldn't build a disc layout: {e}"))?;
    Ok(Layout { toc, map: (0..files.len()).map(Some).collect(), from_tag: false })
}

/// Verify one disc. `lookup` fetches AccurateRip data (injected so tests needn't hit the network).
pub fn verify(
    a: &mut VAlbum,
    opts: &Options,
    ffmpeg: &str,
    lookup: &dyn Fn(&cdtoc::Toc) -> Result<Option<ArData>>,
    progress: &dyn Fn(f32, &str),
    cancel: &AtomicBool,
) {
    a.status = VStatus::Checking;
    a.results = vec![VTrack::new(); a.files.len()];
    a.offset = None;
    a.ar_id.clear();
    let n = a.files.len();
    let mut samples = vec![0u64; n];
    // frame-450 windows (raw, offset 0) kept for offset detection
    let mut windows: HashMap<usize, Vec<u8>> = HashMap::new();

    // ---- pass 1: decode, integrity, checksums at offset 0
    let all_cd = a.files.iter().all(VFile::cd_format);
    // Pass 1 keeps only small things (sample counts, checksums, offset windows); each
    // file's PCM is dropped after use. Whether a file is the disc's first or last track
    // (which changes the AccurateRip skips) is only known once the layout is worked out,
    // so all four variants are computed now.
    struct Sums {
        mid: TrackCrc,
        first: TrackCrc,
        last: TrackCrc,
        both: TrackCrc,
    }
    let mut sums: Vec<Option<Sums>> = (0..n).map(|_| None).collect();

    for i in 0..n {
        if cancel.load(Ordering::Relaxed) {
            a.status = VStatus::Error("Cancelled".into());
            return;
        }
        let f = a.files[i].clone();
        progress(i as f32 / n as f32 * if opts.try_offsets { 0.6 } else { 0.95 }, &format!("Checking {}", f.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
        if !f.src.lossless {
            a.results[i].note = "Lossy file: can't be verified".into();
            continue;
        }
        let (codec, width) = pcm_for(f.src.bits);
        let (pcm, decode_err) = match decode(ffmpeg, &f.path, codec, cancel) {
            Ok(p) => p,
            Err(e) => {
                a.results[i].integrity = Integrity::Failed(e.to_string());
                continue;
            }
        };
        if opts.integrity {
            a.results[i].integrity = match (tags::flac_md5(&f.path), &decode_err) {
                (Some(want), _) if u128::from_be_bytes(md5::compute(&pcm).0) == want && decode_err.is_none() => Integrity::Verified,
                (Some(_), _) => Integrity::Failed("audio doesn't match the checksum stored in the file".into()),
                (None, Some(e)) => Integrity::Failed(e.clone()),
                (None, None) => Integrity::Decoded,
            };
        } else if let Some(e) = &decode_err {
            a.results[i].integrity = Integrity::Failed(e.clone());
        }
        if f.cd_format() && width == 2 {
            samples[i] = (pcm.len() / 4) as u64;
            // a damaged file can decode short: trust the length its header records
            if matches!(a.results[i].integrity, Integrity::Failed(_)) {
                if let Some(n) = tags::flac_samples(&f.path, 44_100) {
                    samples[i] = n;
                }
            }
            sums[i] = Some(Sums {
                mid: accuraterip::track_crc(&pcm, false, false),
                first: accuraterip::track_crc(&pcm, true, false),
                last: accuraterip::track_crc(&pcm, false, true),
                both: accuraterip::track_crc(&pcm, true, true),
            });
            let w0 = 450 * SPS as i64 - RANGE as i64;
            let w1 = w0 + (2 * RANGE) as i64 + SPS as i64 + 1;
            if windows.len() < 3 && w0 >= 0 && (w1 as usize) * 4 <= pcm.len() {
                windows.insert(i, pcm[w0 as usize * 4..w1 as usize * 4].to_vec());
            }
        }
    }

    if !all_cd {
        a.layout = "Not CD-format audio (AccurateRip covers 44.1 kHz, 16-bit stereo CD rips only)".into();
        for r in a.results.iter_mut().filter(|r| r.note.is_empty()) {
            r.note = "Not CD audio".into();
        }
        finish(a, None);
        return;
    }

    // ---- disc layout + database lookup
    progress(if opts.try_offsets { 0.62 } else { 0.96 }, "Looking up AccurateRip…");
    let lay = match layout(&a.files, &samples) {
        Ok(l) => l,
        Err(e) => {
            let damaged = a.results.iter().any(|r| matches!(r.integrity, Integrity::Failed(_)));
            a.layout = if damaged {
                "Can't check AccurateRip: a damaged file means the disc layout can't be rebuilt from the track lengths".into()
            } else {
                format!("Can't check AccurateRip: {e}")
            };
            finish(a, None);
            return;
        }
    };
    a.layout = if lay.from_tag { "Disc layout from the rip's CDTOC tag".into() } else { "Disc layout rebuilt from the track lengths".into() };
    a.ar_id = lay.toc.accuraterip_id().to_string();
    let n_disc = lay.toc.audio_len();
    for (i, m) in lay.map.iter().enumerate() {
        a.results[i].disc_track = *m;
        if let Some(t) = m {
            let want = track_sectors(&lay.toc, *t) as u64 * SPS as u64;
            if samples[i] != want {
                a.results[i].note = "Length differs from the disc layout".into();
            }
        }
    }
    let ar = match lookup(&lay.toc) {
        Ok(Some(d)) => d,
        Ok(None) => {
            for r in &mut a.results {
                r.ar = Some(ArResult::NotInDatabase);
            }
            if !lay.from_tag {
                a.layout.push_str(". If the disc had a data track or hidden audio before track 1, the layout can't be rebuilt exactly");
            }
            finish(a, None);
            return;
        }
        Err(e) => {
            a.layout = format!("{}. {}", a.layout, crate::net::describe("AccurateRip", &e));
            finish(a, None);
            return;
        }
    };
    for i in 0..n {
        let (Some(t), Some(s)) = (a.results[i].disc_track, &sums[i]) else { continue };
        let crc = match (t == 0, t + 1 == n_disc) {
            (true, true) => s.both,
            (true, false) => s.first,
            (false, true) => s.last,
            _ => s.mid,
        };
        a.results[i].crc = Some(crc);
        a.results[i].ar = Some(ar.check(t, crc));
    }

    // ---- offsets: some tracks don't match at offset 0
    let all_ok = a.results.iter().filter(|r| r.disc_track.is_some()).all(|r| r.ar.as_ref().is_some_and(ArResult::is_accurate));
    if opts.try_offsets && !all_ok {
        progress(0.65, "Trying other read offsets…");
        let mut votes: HashMap<i32, (u32, u32)> = HashMap::new();
        for (i, w) in &windows {
            let Some(t) = a.results[*i].disc_track else { continue };
            let Some(entries) = ar.tracks.get(t) else { continue };
            for (off, conf) in accuraterip::detect_offsets(w, RANGE, entries) {
                let v = votes.entry(off).or_default();
                v.0 += conf;
                v.1 += 1;
            }
        }
        if let Some((off, _)) = votes.into_iter().filter(|(o, _)| *o != 0).max_by_key(|(_, (c, t))| (*t, *c)) {
            shifted_pass(a, &lay, &ar, off, ffmpeg, progress, cancel);
            a.offset = Some(off);
        }
    }
    finish(a, Some(&ar));
}

/// Re-read the files in disc order and check each track shifted by `off` samples,
/// borrowing samples across track boundaries from the neighbouring files.
fn shifted_pass(a: &mut VAlbum, lay: &Layout, ar: &ArData, off: i32, ffmpeg: &str, progress: &dyn Fn(f32, &str), cancel: &AtomicBool) {
    let n_disc = lay.toc.audio_len();
    // files in disc order
    let mut order: Vec<(usize, usize)> = lay.map.iter().enumerate().filter_map(|(i, t)| t.map(|t| (t, i))).collect();
    order.sort();
    let shift = off.unsigned_abs() as usize * 4;
    let mut prev: Option<(usize, Vec<u8>)> = None; // (disc track, pcm)
    let mut cur: Option<(usize, usize, Vec<u8>)> = None; // (disc track, file idx, pcm)
    let total = order.len();
    for step in 0..=total {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let next = order.get(step).and_then(|&(t, i)| {
            progress(0.65 + 0.33 * step as f32 / total.max(1) as f32, "Rechecking at the detected offset…");
            decode(ffmpeg, &a.files[i].path, "pcm_s16le", cancel).ok().map(|(p, _)| (t, i, p))
        });
        if let Some((t, i, pcm)) = cur.take() {
            let mut s = Vec::with_capacity(pcm.len());
            if off > 0 {
                s.extend_from_slice(&pcm[shift.min(pcm.len())..]);
                match &next {
                    Some((nt, _, np)) if *nt == t + 1 => s.extend_from_slice(&np[..shift.min(np.len())]),
                    _ => s.resize(pcm.len(), 0), // end of disc (or missing neighbour): silence
                }
            } else {
                match &prev {
                    Some((pt, pp)) if *pt + 1 == t => s.extend_from_slice(&pp[pp.len().saturating_sub(shift)..]),
                    _ => s.resize(shift.min(pcm.len()), 0),
                }
                s.extend_from_slice(&pcm[..pcm.len().saturating_sub(shift)]);
            }
            let crc = accuraterip::track_crc(&s, t == 0, t + 1 == n_disc);
            let res = ar.check(t, crc);
            let r = &mut a.results[i];
            if res.is_accurate() && !r.ar.as_ref().is_some_and(ArResult::is_accurate) {
                r.ar = Some(res);
                r.crc = Some(crc);
                r.at_offset = true;
            }
            prev = Some((t, pcm));
        }
        cur = next;
    }
}

fn finish(a: &mut VAlbum, ar: Option<&ArData>) {
    let checked: Vec<&VTrack> = a.results.iter().filter(|r| r.disc_track.is_some()).collect();
    let accurate = checked.iter().filter(|r| r.ar.as_ref().is_some_and(ArResult::is_accurate)).count();
    let damaged = a.results.iter().filter(|r| matches!(r.integrity, Integrity::Failed(_))).count();
    let intact = a.results.iter().filter(|r| matches!(r.integrity, Integrity::Verified | Integrity::Decoded)).count();
    let not_in_db = checked.iter().any(|r| matches!(r.ar, Some(ArResult::NotInDatabase)));
    let n = a.files.len();
    let (label, state) = if damaged > 0 {
        (format!("{damaged} damaged file{}", if damaged == 1 { "" } else { "s" }), 5)
    } else if ar.is_some() && !checked.is_empty() && accurate == checked.len() {
        match a.offset {
            Some(o) if checked.iter().any(|r| r.at_offset) => (format!("Accurate · {accurate}/{} (offset {o:+})", checked.len()), 2),
            _ => (format!("Accurate · {accurate}/{}", checked.len()), 2),
        }
    } else if ar.is_some() {
        (format!("{accurate} of {} accurate", checked.len()), 4)
    } else if not_in_db {
        (if intact == n { "Not in AccurateRip · files intact".into() } else { "Not in AccurateRip".into() }, if intact == n { 3 } else { 0 })
    } else if intact == n {
        ("Files intact · AccurateRip not checked".into(), 3)
    } else {
        ("Couldn't verify".into(), 4)
    };
    let mut summary = vec![a.layout.clone()];
    if let Some(o) = a.offset {
        if a.results.iter().any(|r| r.at_offset) {
            summary.push(format!(
                "Matched at a read offset of {o:+} samples: the audio is intact but was ripped without correct offset correction, so it is shifted by {:.2} ms",
                o.unsigned_abs() as f64 / 44.1
            ));
        }
    }
    a.summary = summary.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(". ");
    a.status = VStatus::Done { label, state };
}

/// Plain-text report for saving next to the files.
pub fn report(a: &VAlbum) -> String {
    let mut r = format!(
        "Coda {} verification report · {}\n\n{} – {}\nFolder: {}\nResult: {}\n{}\n",
        env!("CARGO_PKG_VERSION"),
        chrono::Local::now().format("%Y-%m-%d %H:%M"),
        a.artist(),
        a.title(),
        a.folder.display(),
        a.status.label(),
        a.summary
    );
    if !a.ar_id.is_empty() {
        r.push_str(&format!("AccurateRip disc ID: {}\n", a.ar_id));
    }
    r.push('\n');
    for (f, t) in a.files.iter().zip(&a.results) {
        r.push_str(&format!("{}\n", f.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
        if let Some(d) = t.disc_track {
            r.push_str(&format!("  Disc track {}\n", d + 1));
        }
        r.push_str(&format!("  Integrity: {}\n", t.integrity.label()));
        if let Some(c) = t.crc {
            r.push_str(&format!("  AR v1 {:08X}  AR v2 {:08X}\n", c.v1, c.v2));
        }
        match &t.ar {
            Some(ar) => r.push_str(&format!("  {}{}\n", ar.describe_log(), if t.at_offset { " (at the detected read offset)" } else { "" })),
            None if !t.note.is_empty() => r.push_str(&format!("  {}\n", t.note)),
            None => {}
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accuraterip::{frame_crc, track_crc, ArEntry};

    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .flat_map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                x.to_le_bytes()
            })
            .collect()
    }

    fn write_flac(path: &Path, pcm: &[u8], track: u32, total: u32) {
        let raw = path.with_extension("raw");
        std::fs::write(&raw, pcm).unwrap();
        let st = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "s16le", "-ar", "44100", "-ac", "2", "-i"])
            .arg(&raw)
            .args(["-c:a", "flac", "-metadata", &format!("track={track}/{total}"), "-metadata", "album=Verify Test"])
            .arg(path)
            .status()
            .unwrap();
        assert!(st.success());
        let _ = std::fs::remove_file(raw);
    }

    /// Database entries computed from the true audio, as other people's rips would.
    fn db_for(tracks: &[Vec<u8>]) -> ArData {
        let n = tracks.len();
        ArData {
            tracks: tracks
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let crc = track_crc(t, i == 0, i + 1 == n).v2;
                    let f = 450 * SPS * 4;
                    vec![ArEntry { confidence: 12, crc, crc450: frame_crc(&t[f..f + SPS * 4]) }]
                })
                .collect(),
        }
    }

    /// Full path through real FLAC files: exact rip, offset-shifted rip, damaged file.
    #[test]
    #[ignore] // needs ffmpeg
    fn verifies_real_files() {
        let dir = std::env::temp_dir().join(format!("coda-verify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // three 600-sector tracks of "music" (long enough for frame-450 offset detection)
        let secs = [600usize, 620, 610];
        let album: Vec<u8> = noise(secs.iter().sum::<usize>() * SPS, 7);
        let mut truth = Vec::new();
        let mut at = 0;
        for s in secs {
            truth.push(album[at * 4..(at + s * SPS) * 4].to_vec());
            at += s * SPS;
        }
        let db = db_for(&truth);
        let lookup = |_: &cdtoc::Toc| -> Result<Option<ArData>> { Ok(Some(db.clone())) };
        let cancel = AtomicBool::new(false);
        let opts = Options { integrity: true, try_offsets: true };

        // 1) an exact rip
        let exact = dir.join("exact");
        std::fs::create_dir_all(&exact).unwrap();
        for (i, t) in truth.iter().enumerate() {
            write_flac(&exact.join(format!("{:02}.flac", i + 1)), t, i as u32 + 1, 3);
        }
        let mut a = load(&[exact.clone()], true, "ffmpeg").remove(0);
        verify(&mut a, &opts, "ffmpeg", &lookup, &|_, _| {}, &cancel);
        println!("exact:  {} | {}", a.status.label(), a.summary);
        assert_eq!(a.status.state(), 2, "{:?}", a.status);
        assert!(a.results.iter().all(|r| r.integrity == Integrity::Verified));

        // 2) the same disc ripped 30 samples late (no offset correction)
        let shifted = dir.join("shifted");
        std::fs::create_dir_all(&shifted).unwrap();
        let d = 30usize;
        let mut padded = album.clone();
        padded.extend(std::iter::repeat_n(0u8, d * 4));
        let mut at = d;
        for (i, s) in secs.iter().enumerate() {
            write_flac(&shifted.join(format!("{:02}.flac", i + 1)), &padded[at * 4..(at + s * SPS) * 4], i as u32 + 1, 3);
            at += s * SPS;
        }
        let mut b = load(&[shifted.clone()], true, "ffmpeg").remove(0);
        verify(&mut b, &opts, "ffmpeg", &lookup, &|_, _| {}, &cancel);
        println!("shifted: {} | {}", b.status.label(), b.summary);
        assert_eq!(b.offset, Some(-(d as i32)));
        assert_eq!(b.status.state(), 2, "{:?}", b.status);

        // 2b) a partial album that carries the CDTOC tag (as Coda rips do): still verifiable
        let tagged = dir.join("tagged");
        std::fs::create_dir_all(&tagged).unwrap();
        let toc = cdtoc::Toc::from_parts(vec![150, 750, 1370], None, 1980).unwrap().to_string();
        for (i, t) in truth.iter().enumerate().filter(|(i, _)| *i != 1) {
            let p = tagged.join(format!("{:02}.flac", i + 1));
            write_flac(&p, t, i as u32 + 1, 3);
            let tmp = tagged.join("tmp.flac");
            Command::new("ffmpeg").args(["-v", "error", "-y", "-i"]).arg(&p).args(["-c", "copy", "-metadata", &format!("CDTOC={toc}")]).arg(&tmp).status().unwrap();
            std::fs::rename(&tmp, &p).unwrap();
        }
        let mut t = load(&[tagged.clone()], true, "ffmpeg").remove(0);
        verify(&mut t, &opts, "ffmpeg", &lookup, &|_, _| {}, &cancel);
        println!("partial with CDTOC: {} | {}", t.status.label(), t.summary);
        assert_eq!(t.status.state(), 2, "{:?}", t.status);
        assert_eq!(t.results.iter().map(|r| r.disc_track).collect::<Vec<_>>(), vec![Some(0), Some(2)]);

        // 3) a damaged file: flip bytes in the middle of the FLAC audio
        let f = exact.join("02.flac");
        let mut bytes = std::fs::read(&f).unwrap();
        let mid = bytes.len() / 2;
        for b in &mut bytes[mid..mid + 64] {
            *b ^= 0x5a;
        }
        std::fs::write(&f, bytes).unwrap();
        let mut c = load(&[exact], true, "ffmpeg").remove(0);
        verify(&mut c, &opts, "ffmpeg", &lookup, &|_, _| {}, &cancel);
        println!("damaged: {} | track 2: {}", c.status.label(), c.results[1].integrity.label());
        assert_eq!(c.status.state(), 5);
        assert!(matches!(c.results[1].integrity, Integrity::Failed(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Writes /tmp/vfmock: three discs of one album (exact, ripped late, damaged) plus
    /// an AccurateRip database file in the real .bin format, for testing the GUI/CLI
    /// against a local server (CODA_ACCURATERIP_BASE=http://127.0.0.1:8766).
    #[test]
    #[ignore]
    fn make_gui_fixture() {
        let root = PathBuf::from("/tmp/vfmock");
        let _ = std::fs::remove_dir_all(&root);
        let secs = [600usize, 620, 610];
        let album: Vec<u8> = noise(secs.iter().sum::<usize>() * SPS, 11);
        let mut truth = Vec::new();
        let mut at = 0;
        for s in secs {
            truth.push(album[at * 4..(at + s * SPS) * 4].to_vec());
            at += s * SPS;
        }
        let names = ["Exact Rip", "Late Rip", "Damaged Rip"];
        for (k, name) in names.iter().enumerate() {
            let d = root.join("albums").join(name);
            std::fs::create_dir_all(&d).unwrap();
            let shift = if k == 1 { 667usize } else { 0 };
            let mut padded = album.clone();
            padded.extend(std::iter::repeat_n(0u8, shift * 4));
            let mut at = shift;
            for (i, s) in secs.iter().enumerate() {
                let p = d.join(format!("{:02}.flac", i + 1));
                write_flac(&p, &padded[at * 4..(at + s * SPS) * 4], i as u32 + 1, 3);
                Command::new("ffmpeg").args(["-v", "error", "-y", "-i"]).arg(&p).args(["-c", "copy", "-metadata", &format!("album={name}"), "-metadata", "artist=The Testers", "-metadata", &format!("title=Song {}", i + 1)]).arg(d.join("t.flac")).status().unwrap();
                std::fs::rename(d.join("t.flac"), &p).unwrap();
                at += s * SPS;
            }
            if k == 2 {
                let f = d.join("02.flac");
                let mut b = std::fs::read(&f).unwrap();
                let m = b.len() / 2;
                for x in &mut b[m..m + 64] {
                    *x ^= 0x5a;
                }
                std::fs::write(&f, b).unwrap();
            }
        }
        // database file: header (13 bytes) + per track: confidence, CRC v2, frame-450 CRC
        let toc = cdtoc::Toc::from_parts(vec![150, 750, 1370], None, 1980).unwrap();
        let id = toc.accuraterip_id();
        let mut bin: Vec<u8> = <[u8; 13]>::from(id).to_vec();
        for (i, t) in truth.iter().enumerate() {
            bin.push(44);
            bin.extend(track_crc(t, i == 0, i + 1 == truth.len()).v2.to_le_bytes());
            let f = 450 * SPS * 4;
            bin.extend(frame_crc(&t[f..f + SPS * 4]).to_le_bytes());
        }
        let url = id.checksum_url();
        let rel = &url[url.find("/accuraterip/").unwrap() + 1..];
        let p = root.join("db").join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, bin).unwrap();
        println!("fixture ready: {}", p.display());
    }

    #[test]
    fn rebuilds_layout_from_lengths() {
        let mk = |t: u32| VFile {
            path: PathBuf::from(format!("/x/{t}.flac")),
            meta: TrackMeta { track: t, track_total: 2, ..Default::default() },
            src: SourceInfo { codec: "flac".into(), sample_rate: 44_100, bits: Some(16), lossless: true, channels: 2 },
        };
        let files = vec![mk(1), mk(2)];
        let l = layout(&files, &[(600 * SPS) as u64, (700 * SPS) as u64]).unwrap();
        assert_eq!(l.toc.audio_sectors(), &[150, 750]);
        assert_eq!(l.toc.audio_leadout(), 1450);
        // a track cut off mid-sector can't come from an untouched CD rip
        assert!(layout(&files, &[(600 * SPS + 3) as u64, (700 * SPS) as u64]).is_err());
        // missing tracks
        let mut partial = vec![mk(1)];
        partial[0].meta.track_total = 2;
        assert!(layout(&partial, &[(600 * SPS) as u64]).unwrap_err().contains("only 1 of 2"));
    }
}

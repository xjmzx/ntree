// Tauri commands for ntree.
//
// 1:1 port of the Python check_flac_quality.sh + flac_library_browser.py:
//   - scan_library: walks <root>/**/*.flac, runs ffprobe + ffmpeg high-pass
//     volumedetect per file in parallel, emits "scan-progress" events.
//   - load_report / save_report: JSON cache in Tauri app data dir.
//   - open_folder: opens the containing folder in the platform's file
//     manager (double-click action).

// External tools (ffmpeg/ffprobe/aubio) are resolved to an absolute path
// before spawning — see tools.rs for why PATH alone is not enough.
mod tools;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output as ProcessOutput, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::available_parallelism;
use std::time::Duration;

use wait_timeout::ChildExt;

use keyring::Entry;
use nostr::nips::nip19::{FromBech32, ToBech32};
use nostr::{EventBuilder, Keys, Kind, SecretKey, Tag};
use nostr_sdk::prelude::Output;
use nostr_sdk::Client;
use rayon::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use walkdir::WalkDir;

const HIGHPASS_HZ: u32 = 16_000;
const LOSSY_DB: f32 = -65.0;
const LOSSLESS_DB: f32 = -35.0;
const ANALYSIS_SECS: u32 = 30;

// ---- hi-res verification ---------------------------------------------------
// The spectral test above catches lossy-pretending-to-be-lossless. This catches
// the other lie: a file that CLAIMS a high sample rate but was upsampled from a
// 44.1/48 kHz source — bigger on disk with no more music in it. A real >48 kHz
// transfer carries content above CD's 22.05 kHz ceiling; an upsample is
// brick-walled there by the resampler's filter and reads as digital silence.
// Thresholds calibrated against this library: genuine hi-res measured −18 to
// −37 dB above the cutoff, so the bands sit well clear of that range.
const HIRES_CUTOFF_HZ: u32 = 22_050; // CD ceiling — nothing above it survives 44.1k
const HIRES_MIN_SR: u32 = 48_000; // only files claiming better than this are candidates
const HIRES_GENUINE_DB: f32 = -50.0;
const HIRES_UPSCALED_DB: f32 = -70.0;
// Audio file extensions the scanner picks up. FLAC stays the focus
// (spectral heuristic only runs on it); other formats are categorized
// by codec name alone — no ffmpeg decode for lossy-by-design files.
const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "m4a", "aac", "ogg", "opus", "wav", "aiff", "aif",
    "ape", "wv", "tak", "alac", "mp2", "wma",
];
// Video (audio-visual) extensions — the same set ndisc recognises, so the
// suite shares one definition of "carries video". The scanner lists these so
// the library is aware of the full media spectrum, but never analyses them
// (no ffprobe/spectral pass): classify short-circuits a video row.
const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "webm", "m4v", "avi", "wmv", "flv", "mpg", "mpeg", "ogv",
];
// Wall-clock caps per child process. ffmpeg with ANALYSIS_SECS=30 normally
// finishes in 1–5s on modern hardware; 60s leaves >10× headroom so legitimate
// scans never trip the cap. ffprobe is metadata-only and should be near
// instant. Tripping either signals a genuine hang (corrupt input, NFS stall).
const FFMPEG_TIMEOUT_SECS: u64 = 60;
const FFPROBE_TIMEOUT_SECS: u64 = 15;
const REPORT_FILENAME: &str = "last_scan.json";
// Kept on the original name across every rename (the app is now ntree) ON
// PURPOSE, as is the bundle identifier `uk.fizx.audioflacqualitycheck`: the
// keychain service is a stable identity — renaming it would orphan the user's
// already-stored Nostr nsec.
const KEYRING_SERVICE_RELEASE: &str = "audio-flac-quality-check-tauri";
const KEYRING_SERVICE_DEV: &str = "audio-flac-quality-check-tauri-dev";
const KEYRING_USER: &str = "default";

/// Debug builds (`tauri dev`) use a separate keychain service so dev
/// state never reads or writes the real installed-app nsec. Matches
/// ndisc's pattern.
fn keyring_service() -> &'static str {
    if cfg!(debug_assertions) {
        KEYRING_SERVICE_DEV
    } else {
        KEYRING_SERVICE_RELEASE
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Verdict {
    /// FLAC passes spectral OR codec is natively lossless (ALAC, PCM-*, APE, …).
    #[serde(rename = "LOSSLESS")]
    Lossless,
    /// FLAC fails the spectral check (peak above 16 kHz ≤ −65 dB).
    #[serde(rename = "PROBABLY-LOSSY")]
    ProbablyLossy,
    /// FLAC between thresholds — could be genuine quiet/ambient lossless.
    #[serde(rename = "UNCERTAIN")]
    Uncertain,
    /// Codec is lossy by design (MP3, AAC, Opus, …) — separate from
    /// PROBABLY-LOSSY since this is honest lossy, not lossy-pretending.
    #[serde(rename = "LOSSY")]
    Lossy,
    /// ffprobe failed, unrecognized codec, or missing sample rate on a FLAC.
    #[serde(rename = "UNKNOWN")]
    #[default]
    Unknown,
}

/// Hi-res verification result. Only set for files claiming > `HIRES_MIN_SR`;
/// `None` on everything else (the vast majority) so the column stays quiet.
/// Orthogonal to `Verdict` — a file can be honestly LOSSLESS and still be an
/// UPSCALED fake, which is exactly the case the plain spectral test misses.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
enum HiRes {
    /// Real content above 22.05 kHz — the extra rate is carrying something.
    #[serde(rename = "HI-RES")]
    Genuine,
    /// Brick-walled at the CD ceiling — upsampled from 44.1/48 kHz. The bytes
    /// are real, the resolution is not.
    #[serde(rename = "UPSCALED")]
    Upscaled,
    /// Between the bands — quiet or heavily filtered material; review manually.
    #[serde(rename = "UNCERTAIN")]
    Uncertain,
}

#[derive(Serialize, Deserialize, Clone, Default)]
// Existing fields are all single words, so this is backward-compatible with
// reports already on disk; it only affects the new bit_depth/bit_rate.
#[serde(rename_all = "camelCase")]
struct ScanRow {
    verdict: Verdict,
    path: String,
    peak: Option<f32>,
    sr: Option<u32>,
    info: String,
    // ---- structured technical detail -------------------------------------
    // The codec used to live only inside the free-text `info` string
    // ("lossy · codec=mp3"), which meant the UI could show a verdict but could
    // not tell you what the library is actually MADE of. These come from the
    // same ffprobe call the scan already runs, so they cost nothing.
    //
    // All Option + serde(default): a report written before this change still
    // loads, it just has no detail until the next scan.
    #[serde(default)]
    codec: Option<String>,
    /// Bits per raw sample. Meaningful for lossless; absent for lossy codecs,
    /// which have no such thing.
    #[serde(default)]
    bit_depth: Option<u32>,
    /// bits/sec, from the container. The honest measure of a lossy file.
    #[serde(default)]
    bit_rate: Option<u32>,
    #[serde(default)]
    channels: Option<u8>,
    /// Full source-track duration in seconds (container `format=duration`).
    /// Powers the clip-coverage bar (10s clip ÷ this). Absent on pre-duration
    /// reports and on files ffprobe couldn't read — the bar just doesn't render.
    #[serde(default)]
    duration_secs: Option<f64>,
    /// Hi-res verification — `None` unless the file claims > 48 kHz. See HiRes.
    #[serde(default)]
    hires: Option<HiRes>,
}

#[derive(Serialize, Deserialize, Clone)]
struct ScanReport {
    root: String,
    generated: String,
    rows: Vec<ScanRow>,
}

#[derive(Serialize, Clone)]
struct ScanProgress {
    done: usize,
    total: usize,
    path: String,
    verdict: Verdict,
}

/// Tauri-managed cancel flag for the running scan. `cancel_scan` flips
/// it to true; `scan_library` clears it at start; `scan_inner`'s par_iter
/// short-circuits per-file when set. In-flight ffmpeg calls finish (≤30s
/// with the ANALYSIS_SECS cap) — no mid-process kill.
struct ScanCancel(Arc<AtomicBool>);

impl ScanCancel {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }
}

/// Sibling of [`ScanCancel`] for the Sampler — separate so cancelling
/// a sample doesn't interrupt a concurrent scan, and vice versa.
struct SampleCancel(Arc<AtomicBool>);

impl SampleCancel {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }
}

/// Sibling cancel flag for the Compress step — independent of Sample (and Scan)
/// so the three can run and stop without interfering.
struct CompressCancel(Arc<AtomicBool>);

impl CompressCancel {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct SampleItem {
    src: String,
    dest: String,
    /// Where in the source this clip starts, when it differs from the batch's
    /// offset — a track too short for the usual position is clipped earlier.
    /// Absent for Compress items, which are already cut.
    #[serde(default)]
    start_offset_secs: Option<u32>,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
enum SampleOutcome {
    Created,
    Skipped,
    Failed,
    TimedOut,
    Cancelled,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct SampleProgress {
    done: usize,
    total: usize,
    path: String,
    outcome: SampleOutcome,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct SampleReport {
    total: usize,
    created: usize,
    skipped: usize,
    failed: usize,
    timed_out: usize,
    cancelled: usize,
    /// Up to `ERROR_SAMPLE` source paths for files that failed/timed out,
    /// surfaced so the user can inspect or retry. Not the full list.
    errors: Vec<String>,
}

const ERROR_SAMPLE: usize = 20;

// ---- ffprobe + ffmpeg --------------------------------------------------

/// Outcome of `run_with_timeout`. `TimedOut` is distinguished from `Failed`
/// so the caller can surface "this file took too long" separately from
/// "spawn failed / non-zero exit".
enum RunOutcome {
    Ok(ProcessOutput),
    TimedOut,
    Failed,
}

/// `Command::output()` with a wall-clock cap. On timeout, kill the child
/// and reap it so the process slot is released. stdout/stderr are piped so
/// callers that parse stderr (ffmpeg's volumedetect line) keep working.
fn run_with_timeout(mut cmd: Command, timeout: Duration) -> RunOutcome {
    let mut child = match cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(_) => return RunOutcome::Failed,
    };

    // Drain both pipes on their own threads WHILE the child runs.
    //
    // This used to wait first and read afterwards, which deadlocks: a pipe
    // holds ~64 KB, and once it is full the child BLOCKS on write and can
    // never exit. ffmpeg is chatty — a single mp3 with a stream of decode
    // warnings emitted 259 KB of stderr — so the child would wedge, the wait
    // would hit its timeout, and a perfectly good file was reported as
    // "timed out" after 60s of doing nothing. It was never slow; it was stuck
    // on a pipe we weren't reading. Standalone runs never showed it, because
    // every shell and test harness drains as it goes.
    let out_h = child.stdout.take().map(|mut h| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = h.read_to_end(&mut buf);
            buf
        })
    });
    let err_h = child.stderr.take().map(|mut h| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = h.read_to_end(&mut buf);
            buf
        })
    });

    let status = match child.wait_timeout(timeout) {
        Ok(Some(s)) => s,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            return RunOutcome::TimedOut;
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return RunOutcome::Failed;
        }
    };
    // The child has exited, so both readers see EOF and join promptly.
    let stdout = out_h.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = err_h.and_then(|h| h.join().ok()).unwrap_or_default();
    RunOutcome::Ok(ProcessOutput { status, stdout, stderr })
}

/// Generic ffmpeg trailers: true of every failure, so they name none of them.
///
/// ffmpeg ends a failed run with a short cascade of these — the error
/// propagates out through the filter graph and the muxer, and each layer says
/// so on its way past. The reason sits ABOVE them.
const FFMPEG_TRAILERS: &[&str] = &[
    "Conversion failed!",
    "Error while filtering",
    "Task finished with error",
    "Terminating thread with error",
    "Nothing was written into output file",
    "Could not open encoder before EOF",
    "Error sending frames to consumers",
];

/// Lines that name the stage that broke but not the reason. Worth showing when
/// nothing better is in the log, and worth stepping over when something is:
/// "Error while opening encoder - maybe incorrect parameters such as bit_rate,
/// rate, width or height" is a guess at four things, printed directly below
/// the codec's own statement of which one it actually was.
const FFMPEG_VAGUE: &[&str] = &[
    "Error while opening encoder",
    "Error initializing output stream",
    "Error opening output file",
];

/// The one line of ffmpeg's stderr worth showing the user.
///
/// This used to take the LAST non-empty line, on the belief that ffmpeg puts
/// the real reason there. It does not. A clip that failed because the encoder
/// refused its block size reported `Conversion failed!` twenty times over —
/// true of every failed run and therefore useless, while
/// `invalid block size: 8`, which says exactly what happened and is
/// diagnosable from the armchair, sat six lines above it.
///
/// So: walk from the bottom, skip the trailers and the stage-only lines, and
/// take the first line that actually complains about something. Fall back to a
/// stage-only line, then to the last non-empty line, when nothing matches — a
/// line of ffmpeg is still better than none.
fn ffmpeg_error_line(stderr: &[u8]) -> String {
    let err = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = err
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();

    let is_trailer = |l: &str| FFMPEG_TRAILERS.iter().any(|t| l.contains(t));
    let complains = |l: &str| {
        let low = l.to_ascii_lowercase();
        ["error", "invalid", "unable", "could not", "cannot", "no such", "failed"]
            .iter()
            .any(|w| low.contains(w))
    };

    let is_vague = |l: &str| FFMPEG_VAGUE.iter().any(|t| l.contains(t));

    lines
        .iter()
        .rev()
        .find(|l| complains(l) && !is_trailer(l) && !is_vague(l))
        .or_else(|| lines.iter().rev().find(|l| complains(l) && !is_trailer(l)))
        .or_else(|| lines.last())
        .map(|l| l.to_string())
        .unwrap_or_else(|| "no output".to_string())
}

enum FfprobeOutcome {
    Ok {
        codec: Option<String>,
        sr: Option<u32>,
        bit_depth: Option<u32>,
        bit_rate: Option<u32>,
        channels: Option<u8>,
        duration_secs: Option<f64>,
    },
    TimedOut,
    Failed,
}

/// A `Command` for an external tool, with its path resolved if it can be.
///
/// These probe/measure helpers return outcome enums rather than `Result`, so a
/// missing tool cannot be reported from the call site. Falling back to the bare
/// name keeps exactly today's behaviour there (the spawn fails, the caller
/// reports Failed) while letting a resolved absolute path win whenever there is
/// one. The batch entry points call `require_tools` first, so in practice a
/// missing tool is reported before any of this runs.
///
/// Both arms go through `tools::quiet_command`, not `Command::new`: on Windows
/// a bare spawn gives every ffprobe/ffmpeg run its own console window, which
/// takes focus once per file for the whole scan.
fn tool_cmd(name: &str) -> Command {
    match tools::resolve(name) {
        Some(path) => tools::quiet_command(path),
        None => tools::quiet_command(name),
    }
}

/// Fail a batch operation up front when a tool it needs is missing.
///
/// Without this the operation runs to completion over every file and reports
/// each one as failed, which is technically true and tells the user nothing.
/// One check, one message naming the fix.
fn require_tools(names: &[&str]) -> Result<(), String> {
    for name in names {
        if tools::resolve(name).is_none() {
            return Err(tools::not_found_message(name));
        }
    }
    Ok(())
}

fn ffprobe_fields(path: &Path) -> FfprobeOutcome {
    let mut cmd = tool_cmd("ffprobe");
    cmd.args([
        "-v", "error",
        "-select_streams", "a:0",
        // One call, five fields. The scan already pays for this subprocess; the
        // extra fields are free, and they are what turns "62% lossless" into a
        // description of what the library is actually made of.
        // The AUDIO STREAM's bitrate, with the container's as a fallback.
        // Container bitrate counts embedded cover art and tags: a 320 kbps CBR
        // MP3 with a JPEG in it reports 322 kbps and reads as "over 320" — a
        // rate MP3 cannot even produce. Same mistake as mapping the artwork
        // into a clip: ask for the audio, not the file.
        "-show_entries",
        "stream=codec_name,sample_rate,bits_per_raw_sample,channels,bit_rate:format=bit_rate,duration",
        // KEYED output. ffprobe emits fields in ITS order, not the requested
        // one (probe_video learned this the hard way), so positional parsing is
        // a trap waiting for the first file that omits a field.
        "-of", "default=noprint_wrappers=1",
    ])
    .arg(path);
    match run_with_timeout(cmd, Duration::from_secs(FFPROBE_TIMEOUT_SECS)) {
        RunOutcome::Ok(out) => {
            if !out.status.success() {
                return FfprobeOutcome::Failed;
            }
            let s = String::from_utf8_lossy(&out.stdout);
            let mut map: HashMap<&str, &str> = HashMap::new();
            for line in s.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    let v = v.trim();
                    // ffprobe writes "N/A" for fields a codec doesn't have —
                    // lossy formats have no bits_per_raw_sample.
                    if !v.is_empty() && v != "N/A" {
                        // FIRST occurrence wins. ffprobe prints the stream's
                        // fields before the format's, and `bit_rate` appears in
                        // both — so this prefers the stream and silently falls
                        // back to the container when the stream omits it (some
                        // VBR files), which is exactly the precedence we want.
                        map.entry(k.trim()).or_insert(v);
                    }
                }
            }
            FfprobeOutcome::Ok {
                codec: map.get("codec_name").map(|s| (*s).to_string()),
                sr: map.get("sample_rate").and_then(|s| s.parse().ok()),
                bit_depth: map.get("bits_per_raw_sample").and_then(|s| s.parse().ok()),
                bit_rate: map.get("bit_rate").and_then(|s| s.parse().ok()),
                channels: map.get("channels").and_then(|s| s.parse().ok()),
                duration_secs: map.get("duration").and_then(|s| s.parse().ok()),
            }
        }
        RunOutcome::TimedOut => FfprobeOutcome::TimedOut,
        RunOutcome::Failed => FfprobeOutcome::Failed,
    }
}

enum PeakOutcome {
    Ok(f32),
    TimedOut,
    Failed,
}

fn measure_high_band_peak(path: &Path, cutoff_hz: u32, vol_re: &Regex) -> PeakOutcome {
    // Cap analysis to the first ANALYSIS_SECS of audio. A lossy encoder
    // applies the same band-cut to the entire file, so the peak above the
    // cutoff is consistent across the track — no point decoding a 60-min
    // FLAC end to end.
    let mut cmd = tool_cmd("ffmpeg");
    cmd.args(["-nostdin", "-t", &ANALYSIS_SECS.to_string(), "-i"])
        .arg(path)
        .args([
            "-af",
            &format!("highpass=f={cutoff_hz},volumedetect"),
            "-f", "null", "-",
        ]);
    match run_with_timeout(cmd, Duration::from_secs(FFMPEG_TIMEOUT_SECS)) {
        RunOutcome::Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            match vol_re
                .captures(&stderr)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<f32>().ok())
            {
                Some(v) => PeakOutcome::Ok(v),
                None => PeakOutcome::Failed,
            }
        }
        RunOutcome::TimedOut => PeakOutcome::TimedOut,
        RunOutcome::Failed => PeakOutcome::Failed,
    }
}

/// Codec → categorisation. FLAC routes to the spectral check; other
/// audio codecs are tagged by their codec name. Returns `None` for
/// codecs we don't recognise (caller marks Unknown).
fn codec_category(codec: &str) -> Option<Verdict> {
    if codec == "flac" {
        return None; // signal: caller should run the spectral check
    }
    // Native lossless families recognised by ffprobe. PCM covers WAV /
    // AIFF / raw — every pcm_* sub-codec stays lossless.
    if matches!(codec, "alac" | "wavpack" | "ape" | "tak")
        || codec.starts_with("pcm_")
    {
        return Some(Verdict::Lossless);
    }
    // Codecs that are lossy by design.
    if matches!(
        codec,
        "mp3" | "aac" | "opus" | "vorbis" | "ac3" | "eac3" | "wma" | "wmav1" | "wmav2" | "mp2"
    ) {
        return Some(Verdict::Lossy);
    }
    None
}

fn classify(path: &Path, vol_re: &Regex) -> ScanRow {
    let path_str = path.to_string_lossy().into_owned();
    // Video files are recognised but never analysed — short-circuit before any
    // ffprobe/ffmpeg work. The row is marked with info "video" and verdict
    // Unknown (no quality state); the UI keys off the file extension to render
    // a Film marker and to exclude it from the audio-quality tallies.
    if has_video_ext(path) {
        return ScanRow {
            verdict: Verdict::Unknown,
            path: path_str,
            peak: None,
            sr: None,
            info: "video".into(),
            ..Default::default()
        };
    }
    let (codec, sr, bit_depth, bit_rate, channels, duration_secs) = match ffprobe_fields(path) {
        FfprobeOutcome::Ok { codec, sr, bit_depth, bit_rate, channels, duration_secs } => {
            (codec, sr, bit_depth, bit_rate, channels, duration_secs)
        }
        FfprobeOutcome::TimedOut => {
            return ScanRow {
                verdict: Verdict::Unknown,
                path: path_str,
                peak: None,
                sr: None,
                info: format!("ffprobe timed out ({FFPROBE_TIMEOUT_SECS}s)"),
                ..Default::default()
            };
        }
        FfprobeOutcome::Failed => {
            return ScanRow {
                verdict: Verdict::Unknown,
                path: path_str,
                peak: None,
                sr: None,
                info: "ffprobe failed".into(),
                ..Default::default()
            };
        }
    };
    let Some(codec) = codec else {
        return ScanRow {
            verdict: Verdict::Unknown,
            path: path_str,
            peak: None,
            sr: None,
            info: "ffprobe: no codec".into(),
            ..Default::default()
        };
    };

    // Hi-res verification. Costs one extra ffmpeg pass, so it runs ONLY for the
    // few files that claim better than 48 kHz — everything else stays exactly as
    // fast as before and reports `None`.
    let hires = match sr {
        Some(rate) if rate > HIRES_MIN_SR => {
            match measure_high_band_peak(path, HIRES_CUTOFF_HZ, vol_re) {
                PeakOutcome::Ok(p) if p >= HIRES_GENUINE_DB => Some(HiRes::Genuine),
                PeakOutcome::Ok(p) if p <= HIRES_UPSCALED_DB => Some(HiRes::Upscaled),
                PeakOutcome::Ok(_) => Some(HiRes::Uncertain),
                // A failed/timed-out pass is not evidence of anything.
                _ => None,
            }
        }
        _ => None,
    };

    // Non-FLAC codecs: categorise by codec name alone — no ffmpeg pass.
    if let Some(verdict) = codec_category(&codec) {
        let kind = match verdict {
            Verdict::Lossless => "native lossless",
            Verdict::Lossy => "lossy",
            _ => "categorised",
        };
        return ScanRow {
            verdict,
            path: path_str,
            peak: None,
            sr,
            info: format!("{kind} · codec={codec}"),
            codec: Some(codec.clone()),
            bit_depth,
            bit_rate,
            channels,
            duration_secs,
            hires,
        };
    }

    // FLAC path: the spectral heuristic gates this — same as before.
    if codec != "flac" {
        return ScanRow {
            verdict: Verdict::Unknown,
            path: path_str,
            peak: None,
            sr,
            info: format!("unrecognised codec={codec}"),
            codec: Some(codec.clone()),
            bit_depth,
            bit_rate,
            channels,
            duration_secs,
            hires,
        };
    }
    let Some(sr_val) = sr else {
        return ScanRow {
            verdict: Verdict::Unknown,
            path: path_str,
            peak: None,
            sr,
            info: "flac · no sample rate".into(),
            codec: Some(codec.clone()),
            bit_depth,
            bit_rate,
            channels,
            duration_secs,
            hires,
        };
    };

    // Low-rate safety: if the file's sample rate can't span 2× the cutoff,
    // drop the cutoff to a quarter of the rate (matches the Python).
    let cutoff = if sr_val < 2 * HIGHPASS_HZ {
        ((sr_val / 4).max(4000)) as u32
    } else {
        HIGHPASS_HZ
    };

    let peak = match measure_high_band_peak(path, cutoff, vol_re) {
        PeakOutcome::Ok(p) => p,
        PeakOutcome::TimedOut => {
            return ScanRow {
                verdict: Verdict::Unknown,
                path: path_str,
                peak: None,
                sr,
                info: format!("ffmpeg timed out ({FFMPEG_TIMEOUT_SECS}s)"),
                codec: Some(codec.clone()),
                bit_depth,
                bit_rate,
                channels,
                duration_secs,
                hires,
            };
        }
        PeakOutcome::Failed => {
            return ScanRow {
                verdict: Verdict::Unknown,
                path: path_str,
                peak: None,
                sr,
                info: "ffmpeg/volumedetect failed".into(),
                codec: Some(codec.clone()),
                bit_depth,
                bit_rate,
                channels,
                duration_secs,
                hires,
            };
        }
    };

    let info = format!("flac · peak>{cutoff}Hz={peak:+.1}dB sr={sr_val}");
    let verdict = if peak <= LOSSY_DB {
        Verdict::ProbablyLossy
    } else if peak >= LOSSLESS_DB {
        Verdict::Lossless
    } else {
        Verdict::Uncertain
    };
    ScanRow {
        verdict,
        path: path_str,
        peak: Some(peak),
        sr,
        info,
        codec: Some(codec),
        bit_depth,
        bit_rate,
        channels,
        duration_secs,
        hires,
    }
}

// ---- commands ---------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AudioCount {
    file_count: usize,
    total_bytes: u64,
}

/// True if the path's extension matches one of [`AUDIO_EXTS`]. Case-insensitive.
fn has_audio_ext(p: &Path) -> bool {
    p.extension()
        .and_then(|x| x.to_str())
        .map(|x| {
            let lower = x.to_ascii_lowercase();
            AUDIO_EXTS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

/// True if the path's extension matches one of [`VIDEO_EXTS`]. Case-insensitive.
fn has_video_ext(p: &Path) -> bool {
    p.extension()
        .and_then(|x| x.to_str())
        .map(|x| {
            let lower = x.to_ascii_lowercase();
            VIDEO_EXTS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

#[tauri::command]
async fn count_audio_files(root: String) -> Result<AudioCount, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root_pb = PathBuf::from(&root);
        if !root_pb.is_dir() {
            return Err(format!("not a directory: {root}"));
        }
        let mut file_count = 0usize;
        let mut total_bytes = 0u64;
        for entry in WalkDir::new(&root_pb).into_iter().filter_map(|e| e.ok()) {
            let p = entry.path();
            if !entry.file_type().is_file() || !(has_audio_ext(p) || has_video_ext(p)) {
                continue;
            }
            file_count += 1;
            if let Ok(meta) = entry.metadata() {
                total_bytes = total_bytes.saturating_add(meta.len());
            }
        }
        Ok(AudioCount { file_count, total_bytes })
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---- video classification (verify types for the Normalize-videos plan) ----
//
// Part A: probe each video's codecs/container/faststart and bucket it. Purely
// read-only — no file is touched. The buckets map to the eventual remux /
// transcode actions; this census lets the user see what they have first.

#[derive(Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "camelCase")]
enum VideoBucket {
    /// h264 + libav-playable audio in an mp4/m4v with faststart — plays as-is.
    Plays,
    /// h264 + playable audio, but wrong container or moov-at-end → `-c copy +faststart`.
    Remux,
    /// h264 but audio libav can't decode → `-c:v copy -c:a aac +faststart`.
    AudioFix,
    /// Legacy video codec (mpeg/avi/…) → full libx264/aac transcode.
    Transcode,
    /// ffprobe failed / no video stream.
    Unknown,
}

struct VideoProbe {
    vcodec: Option<String>,
    acodec: Option<String>,
}

/// One ffprobe call listing every stream's `codec_type,codec_name`; takes the
/// first real video stream (skipping attached-cover image codecs) and the first
/// audio stream.
fn probe_video(path: &Path) -> Option<VideoProbe> {
    let mut cmd = tool_cmd("ffprobe");
    cmd.args([
        "-v", "error",
        "-show_entries", "stream=codec_type,codec_name",
        "-of", "csv=p=0",
    ])
    .arg(path);
    match run_with_timeout(cmd, Duration::from_secs(FFPROBE_TIMEOUT_SECS)) {
        RunOutcome::Ok(out) if out.status.success() => {
            let s = String::from_utf8_lossy(&out.stdout);
            let img = ["mjpeg", "mjpegb", "png", "bmp", "gif"];
            let mut vcodecs: Vec<String> = Vec::new();
            let mut acodec: Option<String> = None;
            // ffprobe csv emits the two fields in its own internal order
            // (codec_name,codec_type), NOT the order requested — so identify the
            // codec_type token wherever it lands rather than assuming position.
            let is_type =
                |x: &str| matches!(x, "video" | "audio" | "data" | "subtitle" | "attachment");
            for line in s.lines() {
                let parts: Vec<&str> = line
                    .split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .collect();
                let kind = parts.iter().copied().find(|x| is_type(x));
                let name = parts.iter().copied().find(|x| !is_type(x));
                match (kind, name) {
                    (Some("video"), Some(n)) => vcodecs.push(n.to_string()),
                    (Some("audio"), Some(n)) if acodec.is_none() => {
                        acodec = Some(n.to_string())
                    }
                    _ => {}
                }
            }
            // Prefer a non-image video stream (cover art shows as mjpeg/png).
            let vcodec = vcodecs
                .iter()
                .find(|c| !img.contains(&c.as_str()))
                .or_else(|| vcodecs.first())
                .cloned();
            Some(VideoProbe { vcodec, acodec })
        }
        _ => None,
    }
}

/// True if an ISO-BMFF file (mp4/m4v/mov) has its `moov` atom before `mdat`
/// (i.e. faststart). Reads only top-level box headers — cheap. Non-ISO
/// containers return false (they need a transcode regardless).
fn mp4_faststart(path: &Path) -> bool {
    use std::io::{Seek, SeekFrom};
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut pos: u64 = 0;
    loop {
        if f.seek(SeekFrom::Start(pos)).is_err() {
            return false;
        }
        let mut hdr = [0u8; 8];
        if f.read_exact(&mut hdr).is_err() {
            return false;
        }
        let mut size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let mut header_len = 8u64;
        if size == 1 {
            // 64-bit largesize follows the type.
            let mut ext = [0u8; 8];
            if f.read_exact(&mut ext).is_err() {
                return false;
            }
            size = u64::from_be_bytes(ext);
            header_len = 16;
        }
        match &typ {
            b"moov" => return true,
            b"mdat" => return false,
            _ => {}
        }
        if size < header_len {
            return false; // malformed or size-0 (box-to-EOF) before any moov
        }
        pos = match pos.checked_add(size) {
            Some(p) => p,
            None => return false,
        };
    }
}

fn video_bucket(
    ext: &str,
    vcodec: &Option<String>,
    acodec: &Option<String>,
    faststart: bool,
) -> VideoBucket {
    let Some(v) = vcodec.as_deref() else {
        return VideoBucket::Unknown;
    };
    let mp4ish = matches!(ext, "mp4" | "m4v");
    // Target = plays-in-nplay-locally (WebKit2GTK + gstreamer1.0-libav over the
    // loopback <video>): the real gate is an mp4/m4v container + h264 video;
    // audio is permissive because libav decodes far more than web-baseline aac
    // (ac3 etc. play — confirmed against the user's library).
    let audio_ok = match acodec.as_deref() {
        None => true, // no audio stream — video-only, still fine
        Some(a) => matches!(
            a,
            "aac" | "mp3" | "ac3" | "eac3" | "opus" | "vorbis" | "flac" | "mp2"
        ),
    };
    if v == "h264" {
        if audio_ok {
            if mp4ish && faststart {
                VideoBucket::Plays
            } else {
                VideoBucket::Remux
            }
        } else {
            VideoBucket::AudioFix
        }
    } else {
        VideoBucket::Transcode
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct VideoRow {
    path: String,
    /// The library folder it was found under, as it was passed in.
    root: String,
    vcodec: Option<String>,
    acodec: Option<String>,
    container: String,
    faststart: bool,
    bucket: VideoBucket,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct VideoCensus {
    rows: Vec<VideoRow>,
    /// Library folders that aren't there (a drive not mounted?), so the page
    /// can say so instead of showing a shorter list.
    missing: Vec<String>,
}

/// Every video under `roots`, each paired with its library folder, in path
/// order. A file reachable from two of them (one inside the other) is listed
/// once, under the deeper one.
fn videos_under(roots: &[String]) -> Vec<(PathBuf, String)> {
    let mut by_depth: Vec<&String> = roots.iter().collect();
    by_depth.sort_by_key(|r| std::cmp::Reverse(Path::new(r).components().count()));
    let mut found: BTreeMap<PathBuf, String> = BTreeMap::new();
    for root in by_depth {
        for e in WalkDir::new(root).into_iter().filter_map(|e| e.ok()) {
            if e.file_type().is_file() && has_video_ext(e.path()) {
                found.entry(e.into_path()).or_insert_with(|| root.clone());
            }
        }
    }
    found.into_iter().collect()
}

/// Walk every library folder, probe each video file, and bucket it. Read-only
/// census for the Normalize-videos plan — nothing is modified.
#[tauri::command]
async fn classify_videos(roots: Vec<String>) -> Result<VideoCensus, String> {
    require_tools(&["ffprobe"])?;
    tauri::async_runtime::spawn_blocking(move || {
        let (there, missing): (Vec<String>, Vec<String>) =
            roots.into_iter().partition(|r| Path::new(r).is_dir());
        if there.is_empty() {
            return Err(format!("not a directory: {}", missing.join(", ")));
        }
        let files = videos_under(&there);

        let worker_count = available_parallelism()
            .ok()
            .map(|n| (n.get() / 2).max(2))
            .unwrap_or(2);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(worker_count)
            .build()
            .map_err(|e| e.to_string())?;

        let rows: Vec<VideoRow> = pool.install(|| {
            files
                .par_iter()
                .map(|(p, root)| {
                    let ext = p
                        .extension()
                        .and_then(|x| x.to_str())
                        .map(|x| x.to_ascii_lowercase())
                        .unwrap_or_default();
                    let probe = probe_video(p);
                    let (vcodec, acodec) = match &probe {
                        Some(pr) => (pr.vcodec.clone(), pr.acodec.clone()),
                        None => (None, None),
                    };
                    let faststart = matches!(ext.as_str(), "mp4" | "m4v" | "mov")
                        && mp4_faststart(p);
                    let bucket = if probe.is_none() {
                        VideoBucket::Unknown
                    } else {
                        video_bucket(&ext, &vcodec, &acodec, faststart)
                    };
                    VideoRow {
                        path: p.to_string_lossy().into_owned(),
                        root: root.clone(),
                        vcodec,
                        acodec,
                        container: ext,
                        faststart,
                        bucket,
                    }
                })
                .collect()
        });
        Ok(VideoCensus { rows, missing })
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---- normalize videos (Part B: remux / transcode to playable mp4) ---------
//
// Writes the user's files. Per bucket: convert the source to a temp mp4, then
// (only on success) move the ORIGINAL into a parallel backup tree and move the
// new mp4 into the original's folder. Originals are never deleted — recoverable
// from the backup tree. Reuses the ffmpeg CLI already required by the scanner.

const NORMALIZE_TIMEOUT_SECS: u64 = 1800; // 30 min cap per file (transcodes)

/// Sibling of the scan/sample cancel flags for the normalize op.
struct NormalizeCancel(Arc<AtomicBool>);
impl NormalizeCancel {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct NormalizeItem {
    path: String,
    /// The library folder it belongs to: its backup keeps the path below this.
    root: String,
    /// "remux" | "audioFix" | "transcode" (from the census).
    bucket: String,
}

#[derive(Serialize, Clone, Copy, PartialEq)]
enum NormalizeOutcome {
    Converted,
    Skipped,
    Failed,
    TimedOut,
    Cancelled,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct NormalizeProgress {
    done: usize,
    total: usize,
    path: String,
    bucket: String,
    outcome: NormalizeOutcome,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct NormalizeReport {
    total: usize,
    converted: usize,
    skipped: usize,
    failed: usize,
    timed_out: usize,
    cancelled: usize,
    errors: Vec<String>,
}

/// Move a file, falling back to copy+remove across filesystems.
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(from, to)?;
            fs::remove_file(from)?;
            Ok(())
        }
    }
}

fn ffmpeg_args_for(bucket: &str) -> Option<&'static [&'static str]> {
    // `0:V:0` selects the first non-attached-pic video stream (skips cover art);
    // `0:a:0?` the first audio if present. +faststart for HTTP-streamed playback.
    match bucket {
        "remux" => Some(&[
            "-map", "0:V:0", "-map", "0:a:0?", "-c", "copy", "-movflags", "+faststart",
        ]),
        "audioFix" => Some(&[
            "-map", "0:V:0", "-map", "0:a:0?", "-c:v", "copy", "-c:a", "aac", "-b:a", "192k",
            "-movflags", "+faststart",
        ]),
        "transcode" => Some(&[
            "-map", "0:V:0", "-map", "0:a:0?", "-c:v", "libx264", "-crf", "18", "-preset",
            "medium", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "192k", "-movflags",
            "+faststart",
        ]),
        _ => None,
    }
}

/// Where an original goes in the backup folder: its path below its library
/// folder. All libraries share one backup folder, and a rename replaces what is
/// already there, so a taken name gets a number rather than losing the earlier
/// original.
fn backup_path(backup_root: &Path, root: &Path, src: &Path) -> Option<PathBuf> {
    let first = backup_root.join(src.strip_prefix(root).ok()?);
    if !first.exists() {
        return Some(first);
    }
    let stem = first.file_stem()?.to_string_lossy().into_owned();
    let ext = first
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (2..1000)
        .map(|n| first.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
}

/// Convert one video. Returns the outcome plus, on failure, WHY.
///
/// The reason matters: a permission problem and a corrupt file both used to
/// surface as a bare "failed", which is the least useful thing a batch op can
/// say. (This bit for real — the default backup path sat under a root-owned
/// /data, so every file converted fine and then failed at the backup step, with
/// nothing on screen to say so.)
fn normalize_one(
    item: &NormalizeItem,
    backup_root: &Path,
) -> (NormalizeOutcome, Option<String>) {
    let fail = |msg: String| (NormalizeOutcome::Failed, Some(msg));
    let src = Path::new(&item.path);
    if !src.is_file() {
        return fail("file is gone from disk".into());
    }
    let Some(args) = ffmpeg_args_for(&item.bucket) else {
        return (NormalizeOutcome::Skipped, None); // plays / unknown — shouldn't be sent
    };
    let (Some(dir), Some(stem)) = (src.parent(), src.file_stem().and_then(|s| s.to_str()))
    else {
        return fail("cannot read the file's folder or name".into());
    };
    // Settled before the slow part, so a bad path fails at once.
    let Some(backup_dest) = backup_path(backup_root, Path::new(&item.root), src) else {
        return fail("no place for the original in the backup folder".into());
    };
    let out = dir.join(format!("{stem}.mp4"));
    // Don't clobber an unrelated existing stem.mp4 (when converting e.g. a .mpg
    // and a .mp4 of the same name already sits beside it).
    if out.exists() && out != src {
        return fail(format!("{stem}.mp4 already exists beside it — refusing to overwrite"));
    }

    let tmp = dir.join(format!(".ndisc-normalize-{stem}.mp4"));
    let _ = fs::remove_file(&tmp);
    let mut cmd = tool_cmd("ffmpeg");
    cmd.arg("-nostdin").arg("-i").arg(src);
    for a in args {
        cmd.arg(a);
    }
    cmd.arg("-y").arg(&tmp);

    match run_with_timeout(cmd, Duration::from_secs(NORMALIZE_TIMEOUT_SECS)) {
        RunOutcome::Ok(o) if o.status.success() => {
            // Back up the original, then move the new mp4 into its place.
            if let Some(p) = backup_dest.parent() {
                if let Err(e) = fs::create_dir_all(p) {
                    let _ = fs::remove_file(&tmp);
                    return fail(format!(
                        "cannot create the backup folder {} — {e}",
                        p.display()
                    ));
                }
            }
            if let Err(e) = move_file(src, &backup_dest) {
                let _ = fs::remove_file(&tmp);
                return fail(format!("cannot move the original into the backup — {e}"));
            }
            if let Err(e) = move_file(&tmp, &out) {
                // Restore the original so we never lose the file.
                let _ = move_file(&backup_dest, src);
                let _ = fs::remove_file(&tmp);
                return fail(format!("converted, but could not put the new mp4 in place — {e} (original restored)"));
            }
            (NormalizeOutcome::Converted, None)
        }
        RunOutcome::Ok(o) => {
            let _ = fs::remove_file(&tmp);
            fail(format!("ffmpeg: {}", ffmpeg_error_line(&o.stderr)))
        }
        RunOutcome::TimedOut => {
            let _ = fs::remove_file(&tmp);
            (NormalizeOutcome::TimedOut, None)
        }
        RunOutcome::Failed => {
            let _ = fs::remove_file(&tmp);
            fail("could not run ffmpeg — is it installed and on PATH?".into())
        }
    }
}

#[tauri::command]
async fn normalize_videos(
    items: Vec<NormalizeItem>,
    roots: Vec<String>,
    backup_root: String,
    app: AppHandle,
    cancel: tauri::State<'_, NormalizeCancel>,
) -> Result<NormalizeReport, String> {
    require_tools(&["ffmpeg"])?;
    let backup_pb = PathBuf::from(&backup_root);
    if backup_root.trim().is_empty() {
        return Err("choose a backup folder for the originals".into());
    }
    // Against every library folder, not only the ones being converted: a backup
    // inside any of them would be scanned back in as new videos.
    for root in roots.iter().chain(items.iter().map(|i| &i.root)) {
        let root_pb = Path::new(root);
        if backup_pb.starts_with(root_pb) || root_pb.starts_with(&backup_pb) {
            return Err(format!("the backup folder must be outside the library folder {root}"));
        }
    }
    let flag = cancel.0.clone();
    flag.store(false, Ordering::Relaxed);
    tauri::async_runtime::spawn_blocking(move || {
        normalize_inner(items, backup_pb, app, flag)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn cancel_normalize(cancel: tauri::State<NormalizeCancel>) {
    cancel.0.store(true, Ordering::Relaxed);
}

fn normalize_inner(
    items: Vec<NormalizeItem>,
    backup_root: PathBuf,
    app: AppHandle,
    cancel: Arc<AtomicBool>,
) -> Result<NormalizeReport, String> {
    let total = items.len();
    if total == 0 {
        return Err("no videos to normalize".into());
    }
    let mut report = NormalizeReport {
        total,
        converted: 0,
        skipped: 0,
        failed: 0,
        timed_out: 0,
        cancelled: 0,
        errors: Vec::new(),
    };
    // Sequential: transcodes are CPU-heavy and libx264 already multi-threads,
    // so one ffmpeg at a time avoids thrashing and keeps progress legible.
    for (i, item) in items.iter().enumerate() {
        let (outcome, reason) = if cancel.load(Ordering::Relaxed) {
            (NormalizeOutcome::Cancelled, None)
        } else {
            normalize_one(item, &backup_root)
        };
        let name = Path::new(&item.path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| item.path.clone());
        match outcome {
            NormalizeOutcome::Converted => report.converted += 1,
            NormalizeOutcome::Skipped => report.skipped += 1,
            NormalizeOutcome::Cancelled => report.cancelled += 1,
            NormalizeOutcome::Failed => {
                report.failed += 1;
                if report.errors.len() < ERROR_SAMPLE {
                    report.errors.push(match reason {
                        Some(r) => format!("{name} — {r}"),
                        None => name.clone(),
                    });
                }
            }
            NormalizeOutcome::TimedOut => {
                report.timed_out += 1;
                if report.errors.len() < ERROR_SAMPLE {
                    report.errors.push(format!("{name} — timed out"));
                }
            }
        }
        let _ = app.emit(
            "normalize-progress",
            NormalizeProgress {
                done: i + 1,
                total,
                path: item.path.clone(),
                bucket: item.bucket.clone(),
                outcome,
            },
        );
    }
    Ok(report)
}

/// Where one mirrored folder goes: `dest` + the source folder's relpath, taken
/// exactly as it is on disk.
///
/// The clip tree mirrors the source tree name for name — that is how a clip is
/// found from its track. So nothing here may tidy a name: a folder called
/// " Over The Edge" (leading space) or "...And the Circus Leaves Town" has a
/// clip folder called precisely that, and a helpfully trimmed or de-dotted copy
/// is a second, empty folder that matches no source and is reported as an
/// orphan on every scan.
///
/// The guard is on the path's shape, not its spelling: every component must be
/// an ordinary name. An absolute path, a `..`, or an empty relpath is refused,
/// so a folder can only ever be created inside `dest`.
fn mirror_target(dest: &Path, rel: &str) -> Option<PathBuf> {
    use std::path::Component;
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    let rel_path = Path::new(rel);
    if !rel_path.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    Some(dest.join(rel_path))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MirrorResult {
    created: usize,
    skipped: usize,
    errors: Vec<String>,
}

#[tauri::command]
async fn create_mirror_tree(
    dest: String,
    source_root: String,
    // Source folders that hold scanned files, as relpaths under the library
    // root. Each becomes the same relpath under `dest`.
    rels: Vec<String>,
    sudo: bool,
) -> Result<MirrorResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if sudo {
            mirror_tree_privileged(dest, source_root, rels)
        } else {
            mirror_tree_plain(dest, rels)
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

fn mirror_tree_plain(dest: String, rels: Vec<String>) -> Result<MirrorResult, String> {
    let dest_pb = PathBuf::from(&dest);
    if dest_pb.exists() && !dest_pb.is_dir() {
        return Err(format!("destination exists and is not a directory: {dest}"));
    }
    fs::create_dir_all(&dest_pb)
        .map_err(|e| format!("create {}: {e}", dest_pb.display()))?;

    let mut created = 0usize;
    let mut skipped = 0usize;
    let mut errors: Vec<String> = Vec::new();
    for rel in rels {
        let Some(target) = mirror_target(&dest_pb, &rel) else {
            errors.push(format!("skipped — not a folder inside the library: {rel:?}"));
            continue;
        };
        if target.exists() {
            skipped += 1;
            continue;
        }
        match fs::create_dir_all(&target) {
            Ok(()) => created += 1,
            Err(e) => errors.push(format!("{}: {e}", target.display())),
        }
    }
    Ok(MirrorResult { created, skipped, errors })
}

/// Escape a string for use inside an AppleScript double-quoted literal.
///
/// Backslashes FIRST, then double quotes — reverse the order and the
/// backslashes the second pass introduces get doubled by the first, silently
/// corrupting the path. This is load-bearing rather than defensive:
/// `shell_quote` emits backslashes of its own, rendering an embedded
/// apostrophe as `'\''`, and album directories do contain apostrophes.
#[cfg(target_os = "macos")]
fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Run a shell script as root, raising whatever authorisation prompt the
/// platform's GUI uses. Linux has pkexec (polkit); macOS has no such binary,
/// and its equivalent is AppleScript's `do shell script … with administrator
/// privileges`, which shows the native panel and runs the command via /bin/sh.
///
/// The script's paths are already shell-quoted by `shell_quote` before they get
/// here; the macOS arm adds AppleScript string escaping on top of that.
#[cfg(target_os = "macos")]
fn run_privileged(script: &str) -> Result<(), String> {
    let escaped = applescript_escape(script);
    let output = Command::new("osascript")
        .arg("-e")
        .arg(format!(
            "do shell script \"{escaped}\" with administrator privileges"
        ))
        .output()
        .map_err(|e| format!("osascript spawn failed: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        // -128 is the user dismissing the authorisation panel — not a fault.
        return Err(if msg.contains("-128") || msg.contains("User canceled") {
            "authorisation cancelled".to_string()
        } else if msg.is_empty() {
            "authorisation failed".to_string()
        } else {
            msg.to_string()
        });
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn run_privileged(script: &str) -> Result<(), String> {
    let output = Command::new("pkexec")
        .arg("sh")
        .arg("-c")
        .arg(script)
        .output()
        .map_err(|e| format!("pkexec spawn failed (is pkexec installed?): {e}"))?;

    if !output.status.success() {
        // Code 126/127 = user dismissed / not authorized.
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = output.status.code().unwrap_or(-1);
        let msg = if stderr.trim().is_empty() {
            "authorization failed".to_string()
        } else {
            stderr.trim().to_string()
        };
        return Err(format!("pkexec exit {code}: {msg}"));
    }
    Ok(())
}

/// Windows has no uid/gid/mode to copy and no pkexec to elevate with; the
/// NTFS equivalent is an ACL, which is a design decision not yet taken (see
/// CHANGELOG, "Windows builds"). The plain mirror works there unchanged.
#[cfg(not(unix))]
fn mirror_tree_privileged(
    _dest: String,
    _source_root: String,
    _rels: Vec<String>,
) -> Result<MirrorResult, String> {
    Err("Mirroring with elevated permissions is not supported on Windows yet — \
         use the plain mirror into a folder you own."
        .to_string())
}

#[cfg(unix)]
fn mirror_tree_privileged(
    dest: String,
    source_root: String,
    rels: Vec<String>,
) -> Result<MirrorResult, String> {
    use std::os::unix::fs::MetadataExt;

    let dest_pb = PathBuf::from(&dest);
    let src_pb = PathBuf::from(&source_root);

    let src_meta = fs::metadata(&src_pb)
        .map_err(|e| format!("stat source {}: {e}", src_pb.display()))?;
    let uid = src_meta.uid();
    let gid = src_meta.gid();
    let mode = src_meta.mode() & 0o7777;

    // Classify the folders into existing (skip) vs missing (need mkdir).
    let mut to_create: Vec<PathBuf> = Vec::new();
    let mut skipped = 0usize;
    let mut errors: Vec<String> = Vec::new();
    for rel in rels {
        let Some(target) = mirror_target(&dest_pb, &rel) else {
            errors.push(format!("skipped — not a folder inside the library: {rel:?}"));
            continue;
        };
        if target.exists() {
            skipped += 1;
        } else {
            to_create.push(target);
        }
    }

    // Always run chown/chmod on the destination root even if nothing new — so
    // a half-finished previous attempt gets corrected. mkdir is no-op when
    // to_create is empty.
    let dest_q = shell_quote(&dest_pb.to_string_lossy());
    let mut script = String::new();
    script.push_str(&format!("mkdir -p -- {dest_q}"));
    if !to_create.is_empty() {
        let mkdir_args = to_create
            .iter()
            .map(|p| shell_quote(&p.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ");
        script.push_str(&format!(" && mkdir -p -- {mkdir_args}"));
    }
    script.push_str(&format!(
        " && chown -R {uid}:{gid} -- {dest_q} && chmod -R {mode:o} -- {dest_q}"
    ));

    run_privileged(&script)?;

    Ok(MirrorResult {
        created: to_create.len(),
        skipped,
        errors,
    })
}

/// Single-quote-wrap a string for embedding in an `sh -c` script. Embedded
/// single quotes become `'\''` (close, escaped quote, reopen).
#[cfg_attr(not(unix), allow(dead_code))]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[tauri::command]
async fn scan_library(
    root: String,
    workers: Option<usize>,
    app: AppHandle,
    cancel: tauri::State<'_, ScanCancel>,
) -> Result<ScanReport, String> {
    require_tools(&["ffprobe", "ffmpeg"])?;
    let flag = cancel.0.clone();
    flag.store(false, Ordering::Relaxed);
    tauri::async_runtime::spawn_blocking(move || scan_inner(root, workers, app, flag))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn cancel_scan(cancel: tauri::State<ScanCancel>) {
    cancel.0.store(true, Ordering::Relaxed);
}

fn scan_inner(
    root: String,
    workers: Option<usize>,
    app: AppHandle,
    cancel: Arc<AtomicBool>,
) -> Result<ScanReport, String> {
    let root_pb = PathBuf::from(&root);
    if !root_pb.is_dir() {
        return Err(format!("not a directory: {root}"));
    }

    let files: Vec<PathBuf> = WalkDir::new(&root_pb)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_type().is_file()
                && (has_audio_ext(e.path()) || has_video_ext(e.path()))
        })
        .map(|e| e.path().to_path_buf())
        .collect();

    let total = files.len();
    if total == 0 {
        return Err(format!("no audio/video files under {root}"));
    }

    let worker_count = workers
        .or_else(|| available_parallelism().ok().map(|n| (n.get() / 2).max(2)))
        .unwrap_or(2);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_count)
        .build()
        .map_err(|e| e.to_string())?;

    let done = AtomicUsize::new(0);
    let vol_re = Regex::new(r"max_volume:\s*(-?\d+(?:\.\d+)?)\s*dB").unwrap();

    let rows: Vec<ScanRow> = pool.install(|| {
        files
            .par_iter()
            .filter_map(|p| {
                // Cancel honoured at file-grain — files already inside
                // `classify` keep going to completion (capped by
                // ANALYSIS_SECS) but no new work is started.
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let row = classify(p, &vol_re);
                let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = app.emit(
                    "scan-progress",
                    ScanProgress {
                        done: d,
                        total,
                        path: row.path.clone(),
                        verdict: row.verdict,
                    },
                );
                Some(row)
            })
            .collect()
    });

    Ok(ScanReport {
        root,
        generated: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        rows,
    })
}

// ---- sampler -----------------------------------------------------------

/// Total samples per a FLAC file's STREAMINFO block — the first metadata block,
/// directly after the `fLaC` marker. None when the bytes are not that.
///
/// ffmpeg writes the real count into the header once it has finished (the
/// output is a seekable file), so this is the encoder's own statement of how
/// much audio the clip holds — read from 26 bytes, with no decoder involved.
fn flac_header_total_samples(head: &[u8]) -> Option<u64> {
    // marker(4) + block header(4) + STREAMINFO(34); the count is its last 36
    // bits before the MD5: the low nibble of byte 13, then bytes 14..18.
    if head.len() < 26 || &head[..4] != b"fLaC" || head[4] & 0x7f != 0 {
        return None;
    }
    let info = &head[8..];
    let high = u64::from(info[13] & 0x0f) << 32;
    let low = u64::from(u32::from_be_bytes([info[14], info[15], info[16], info[17]]));
    Some(high | low)
}

/// A clip file with no audio in it. Size does not tell: an empty clip cut
/// before `-vn` existed can carry 200 KB of cover art and nothing else. Only a
/// readable header that says zero counts — anything unreadable is left to be
/// judged a real clip, so this can never cause a good file to be overwritten.
fn clip_is_empty(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 26];
    match fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)) {
        Ok(()) => flac_header_total_samples(&head) == Some(0),
        Err(_) => false,
    }
}

/// A web copy with no audio in it. An MP4 holding an AAC track of any length is
/// well over a kilobyte; one with no track at all is its bare boxes, about half
/// of one.
const EMPTY_WEB_COPY_MAX_BYTES: u64 = 1024;

fn web_copy_is_empty(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.len() < EMPTY_WEB_COPY_MAX_BYTES)
        .unwrap_or(false)
}

/// Extracts a fixed-length clip from one source file into dest. ffmpeg
/// `-ss <offset> -t <dur>` placed BEFORE `-i` for input-side seek (fast
/// even on huge files; doesn't decode-and-discard). `-c:a flac` re-encodes
/// to a self-contained FLAC. Idempotent: existing dest files are skipped.
/// Partial output from a failed run is removed.
/// Returns the outcome and, when it went wrong, WHY. A bare count of failures
/// is unactionable — it sends you guessing at ffmpeg from the outside instead
/// of reading the error the tool already produced.
fn sample_one(
    item: &SampleItem,
    duration_secs: u32,
    start_offset_secs: u32,
) -> (SampleOutcome, Option<String>) {
    let src = Path::new(&item.src);
    let dest = Path::new(&item.dest);

    // An existing clip is left alone — unless it holds no audio, which is not a
    // clip but the residue of one (see `clip_is_empty`) and is cut again.
    if dest.exists() && !clip_is_empty(dest) {
        return (SampleOutcome::Skipped, None);
    }
    if let Some(parent) = dest.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return (
                SampleOutcome::Failed,
                Some(format!("could not create {}: {e}", parent.display())),
            );
        }
    }

    let offset = item.start_offset_secs.unwrap_or(start_offset_secs);
    let (outcome, why) = cut_clip(src, dest, duration_secs, offset);
    if outcome != SampleOutcome::Created || !clip_is_empty(dest) {
        return (outcome, why);
    }

    // ffmpeg succeeded and wrote nothing: the offset lies past the end of the
    // track. Seeking beyond the end is not an error to ffmpeg — it encodes zero
    // frames, exits 0, and leaves a well-formed FLAC with no audio in it, which
    // then counts as "sampled" forever. The caller normally sends an offset
    // that fits; this is the net under it, for a duration the scan got wrong
    // or never had. Take the clip from the start instead.
    if offset > 0 {
        let (outcome, why) = cut_clip(src, dest, duration_secs, 0);
        if outcome != SampleOutcome::Created || !clip_is_empty(dest) {
            return (outcome, why);
        }
    }
    let _ = fs::remove_file(dest);
    (
        SampleOutcome::Failed,
        Some("no audio to sample — the track decoded to nothing".to_string()),
    )
}

/// One ffmpeg cut: `duration_secs` of `src` from `start_offset_secs`, as FLAC.
fn cut_clip(
    src: &Path,
    dest: &Path,
    duration_secs: u32,
    start_offset_secs: u32,
) -> (SampleOutcome, Option<String>) {
    let mut cmd = tool_cmd("ffmpeg");
    cmd.args([
        "-nostdin",
        // -noaccurate_seek: land on the source's own frame boundary rather
        // than trimming the first decoded frame to hit the offset exactly.
        //
        // Accurate seek (ffmpeg's default) hands the encoder a first frame
        // holding only the remainder of the block the offset fell inside, and
        // ffmpeg takes that frame's length as the FLAC encoder's block size.
        // The FLAC spec's minimum block size is 16 samples (RFC 9639), so when
        // the remainder is smaller the encoder refuses to open at all:
        // `invalid block size: 8`, and the whole clip is lost.
        //
        // It is pure arithmetic on the offset, which is why it looks random.
        // At 30s into a 44.1kHz source with the usual 4096-sample blocks:
        // 30 * 44100 = 1_323_000, and 1_323_000 - 322 * 4096 = 4_088, leaving
        // exactly 8 samples. That one combination is most of a library — 991
        // of 1,299 files in the library this was found on.
        //
        // The cost is that the clip starts up to one block early: 93ms at
        // 44.1kHz/4096. For a ten-second discovery clip that is nothing, and
        // the alternative (`-af asetnsamples`) pads the end with silence and
        // costs a filter pass.
        "-noaccurate_seek",
        "-ss", &start_offset_secs.to_string(),
        "-t", &duration_secs.to_string(),
        "-i",
    ])
    .arg(src)
    // -vn: audio only. Without it ffmpeg maps EVERY stream, including a
    // track's embedded cover art, and tries to re-encode the picture into the
    // clip. Plenty of tags lie about their own image format — an APIC frame
    // declaring PNG while holding JPEG bytes ("Invalid PNG signature
    // 0xFFD8FFE0…") — and when the picture fails to decode, ffmpeg aborts the
    // whole conversion and writes nothing. The perfectly good audio was being
    // thrown away because of a broken thumbnail. A clip is audio; it has no
    // business touching the artwork.
    //
    // This also covers video sources, whose audio is what we want anyway.
    .args(["-vn", "-c:a", "flac", "-y"])
    .arg(dest);

    match run_with_timeout(cmd, Duration::from_secs(FFMPEG_TIMEOUT_SECS)) {
        RunOutcome::Ok(out) => {
            if out.status.success() {
                (SampleOutcome::Created, None)
            } else {
                let _ = fs::remove_file(dest);
                let why = ffmpeg_error_line(&out.stderr);
                (SampleOutcome::Failed, Some(format!("ffmpeg: {why}")))
            }
        }
        RunOutcome::TimedOut => {
            let _ = fs::remove_file(dest);
            (
                SampleOutcome::TimedOut,
                Some(format!("no response after {FFMPEG_TIMEOUT_SECS}s — killed")),
            )
        }
        RunOutcome::Failed => (
            SampleOutcome::Failed,
            Some("could not run ffmpeg (is it installed?)".to_string()),
        ),
    }
}

/// The web-optimised copy of a clip is AAC in an MP4 container (`.m4a`).
///
/// It was Opus until 0.4.0. Opus is the better codec per bit, but a discovery
/// clip is worth exactly as much as the number of places it plays, and AAC plays
/// everywhere — every browser, and Apple's devices in particular, where Opus
/// support has been the weak spot. Reach over efficiency.
///
/// Must match the frontend's WEB_CLIP_EXT (lib/paths.ts): the extension is how
/// both sides recognise a clip that is already compressed.
const WEB_CLIP_EXT: &str = "m4a";

/// AAC bitrate for the web clips. 128 kbps stereo AAC-LC sits where 96 kbps Opus
/// did for transparency on a 10-second clip, at a small fraction of the FLAC.
const WEB_AAC_BITRATE_KBPS: u32 = 128;

/// Every web clip is written at 44.1 kHz. Opus resampled to 48 kHz on its own;
/// AAC keeps whatever rate it is given, and a 96 or 192 kHz AAC file is exactly
/// the kind of thing a phone declines to play. One rate, the universal one.
const WEB_SAMPLE_RATE_HZ: u32 = 44_100;

/// Transcode one already-cut FLAC clip to a web-optimised AAC file. The clip is
/// already trimmed and audio-only, so this is a straight re-encode — no `-ss`/`-t`.
/// `-c:a aac` is ffmpeg's own encoder, present in every build on every platform,
/// so Linux, macOS and Windows produce the same thing (Apple's `aac_at` is
/// better and macOS-only). `+faststart` puts the index at the front so a browser
/// can begin playing before the whole file has arrived. Idempotent: an existing
/// dest is skipped, partial output from a failed run is removed. Mirrors
/// `sample_one`'s outcome + error reporting exactly.
fn compress_one(item: &SampleItem) -> (SampleOutcome, Option<String>) {
    let src = Path::new(&item.src);
    let dest = Path::new(&item.dest);

    // As with clips: an existing web copy is kept unless it is an empty one.
    if dest.exists() && !web_copy_is_empty(dest) {
        return (SampleOutcome::Skipped, None);
    }
    // Nothing to encode. Say so rather than write an empty web copy of it.
    if clip_is_empty(src) {
        let _ = fs::remove_file(dest);
        return (
            SampleOutcome::Failed,
            Some("the clip has no audio — sample the track again first".to_string()),
        );
    }
    if let Some(parent) = dest.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return (
                SampleOutcome::Failed,
                Some(format!("could not create {}: {e}", parent.display())),
            );
        }
    }

    let bitrate = format!("{WEB_AAC_BITRATE_KBPS}k");
    let rate = WEB_SAMPLE_RATE_HZ.to_string();
    let mut cmd = tool_cmd("ffmpeg");
    cmd.args(["-nostdin", "-i"])
        .arg(src)
        // -vn: audio only. Clips carry no video, but stay defensive for the same
        // reason as sample_one (broken embedded art aborting the whole encode).
        // -ac 2: downmix to stereo. Web discovery clips want stereo, and it keeps
        // a 5.1 FLAC from becoming a 5.1 AAC that half the players mishandle.
        // -f mp4: say the container outright rather than leave it to the
        // extension.
        .args([
            "-vn", "-ac", "2", "-ar", &rate, "-c:a", "aac", "-b:a", &bitrate,
            "-movflags", "+faststart", "-f", "mp4", "-y",
        ])
        .arg(dest);

    match run_with_timeout(cmd, Duration::from_secs(FFMPEG_TIMEOUT_SECS)) {
        RunOutcome::Ok(out) => {
            if out.status.success() {
                (SampleOutcome::Created, None)
            } else {
                let _ = fs::remove_file(dest);
                let why = ffmpeg_error_line(&out.stderr);
                (SampleOutcome::Failed, Some(format!("ffmpeg: {why}")))
            }
        }
        RunOutcome::TimedOut => {
            let _ = fs::remove_file(dest);
            (
                SampleOutcome::TimedOut,
                Some(format!("no response after {FFMPEG_TIMEOUT_SECS}s — killed")),
            )
        }
        RunOutcome::Failed => (
            SampleOutcome::Failed,
            Some("could not run ffmpeg (is it installed?)".to_string()),
        ),
    }
}

/// Walk the workspace destination and enumerate already-sampled clips.
/// Returns a list of "source signatures" — the relative path under
/// `dest_root` with the `.<duration_secs>s.flac` suffix stripped. The
/// frontend mirrors this via `sourceSignature(srcPath, srcRoot)` so a
/// scan row is "has-local-sample" iff its signature is in the returned
/// set. Empty list if the dest doesn't exist (fresh setup).
// ---------------------------------------------------------------------------
// ndisc published manifest — cross-app scope
// ---------------------------------------------------------------------------
//
// ntree has no idea what has been published to Nostr; ndisc does. Rather than
// read ndisc's SQLite (coupling ntree to that schema and file location), ndisc
// EXPORTS a manifest to a suite-shared path and ntree reads it. Derived and
// disposable — if it is absent or stale, the filter simply cannot be used, and
// nothing else breaks.

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ManifestRelease {
    id: i64,
    artist: String,
    title: String,
    /// Absolute path of the release folder on disk.
    dir: String,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PublishedManifest {
    version: u32,
    generated_at: i64,
    library_root: Option<String>,
    releases: Vec<ManifestRelease>,
}

/// Read ndisc's published-release manifest from the suite-shared path.
/// `Ok(None)` when it has never been exported — that is a normal state, not an
/// error: the user just has not run "Export published manifest" in ndisc.

/// The suite's shared directory — deliberately OUTSIDE each app's private data
/// dir, because the whole point is that the other suite apps can read it. Every
/// app must resolve this identically. Linux unchanged (installs depend on it);
/// macOS shares it (nothing there uses it yet, so nothing to migrate). Windows
/// uses LOCALAPPDATA not APPDATA on purpose: everything here is MACHINE-specific
/// (roots.json points at local library paths), so it must not roam.
fn suite_shared_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA").map(|b| PathBuf::from(b).join("ndisc-suite"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/ndisc-suite"))
    }
}

#[tauri::command]
fn load_published_manifest() -> Result<Option<PublishedManifest>, String> {
    let path = suite_shared_dir()
        .ok_or("no home directory")?
        .join("published.json");
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    let manifest: PublishedManifest = serde_json::from_str(&text)
        .map_err(|e| format!("parse {}: {e}", path.display()))?;
    Ok(Some(manifest))
}

#[tauri::command]
async fn scan_sample_dest(
    dest_root: String,
    duration_secs: u32,
) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<Vec<String>, String> {
        let root = PathBuf::from(&dest_root);
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        let suffix = format!(".{duration_secs}s.flac");
        let mut sigs = Vec::new();
        for entry in WalkDir::new(&root).into_iter().filter_map(|e| e.ok()) {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            if !name.ends_with(&suffix) {
                continue;
            }
            // A clip with no audio is not a sampled track — leave it out, so the
            // track reads as unsampled and the sampler cuts it again.
            if clip_is_empty(path) {
                continue;
            }
            let rel = match path.strip_prefix(&root) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let parent = rel
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let stem = &name[..name.len() - suffix.len()];
            let sig = if parent.is_empty() {
                stem.to_string()
            } else {
                format!("{parent}/{stem}")
            };
            sigs.push(sig);
        }
        Ok(sigs)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Like `scan_sample_dest`, but for the Compress step: enumerate the already
/// web-encoded `.<duration_secs>s.m4a` clips under the compress dest, returning
/// their signatures (relpath with the suffix stripped). Pair with the sampled
/// signatures to find which FLAC clips still need compressing.
#[tauri::command]
async fn scan_compress_dest(
    dest_root: String,
    duration_secs: u32,
) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<Vec<String>, String> {
        let root = PathBuf::from(&dest_root);
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        let suffix = format!(".{duration_secs}s.{WEB_CLIP_EXT}");
        let mut sigs = Vec::new();
        for entry in WalkDir::new(&root).into_iter().filter_map(|e| e.ok()) {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            if !name.ends_with(&suffix) {
                continue;
            }
            // Likewise an empty web copy: not compressed, to be made again.
            if web_copy_is_empty(path) {
                continue;
            }
            let rel = match path.strip_prefix(&root) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let parent = rel
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let stem = &name[..name.len() - suffix.len()];
            let sig = if parent.is_empty() {
                stem.to_string()
            } else {
                format!("{parent}/{stem}")
            };
            sigs.push(sig);
        }
        Ok(sigs)
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---------------------------------------------------------------------------
// Mirror-tree folder management — manual add / delete on the mirror dest.
// Delete goes to the OS trash (recoverable); add is a plain mkdir. Both are
// strictly confined to inside the configured dest.
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DestFolder {
    /// Path relative to the dest, e.g. "Artist/Release".
    rel: String,
    /// Absolute path (the trash target).
    path: String,
    /// Direct audio-file count — 0 marks an empty folder (a prime delete
    /// candidate, e.g. a stale sampling leftover).
    audio_count: usize,
}

/// List the leaf folders (no child dirs — where files live) under the mirror
/// dest, with their direct audio counts. Empties surface as the obvious
/// deletion targets.
#[tauri::command]
async fn list_dest_folders(dest: String) -> Result<Vec<DestFolder>, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<Vec<DestFolder>, String> {
        let base = PathBuf::from(&dest);
        if !base.is_dir() {
            return Ok(Vec::new());
        }
        let mut out: Vec<DestFolder> = Vec::new();
        for entry in WalkDir::new(&base).into_iter().filter_map(|e| e.ok()) {
            if !entry.file_type().is_dir() {
                continue;
            }
            let p = entry.path();
            let has_subdir = fs::read_dir(p)
                .map(|rd| rd.filter_map(|e| e.ok()).any(|e| e.path().is_dir()))
                .unwrap_or(false);
            if has_subdir {
                continue; // not a leaf
            }
            let rel = match p.strip_prefix(&base) {
                Ok(r) if !r.as_os_str().is_empty() => r,
                _ => continue,
            };
            let audio_count = fs::read_dir(p)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter(|e| e.path().is_file() && has_audio_ext(&e.path()))
                        .count()
                })
                .unwrap_or(0);
            out.push(DestFolder {
                rel: rel.to_string_lossy().into_owned(),
                path: p.to_string_lossy().into_owned(),
                audio_count,
            });
        }
        out.sort_by(|a, b| a.rel.to_lowercase().cmp(&b.rel.to_lowercase()));
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Move a folder to the OS trash. Hard guard: the target must canonicalize to
/// a path strictly *inside* the dest and not be the dest itself — so a stray
/// call can never trash the library or the dest root.
#[tauri::command]
async fn trash_dest_folder(
    dest: String,
    root: String,
    path: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let target = PathBuf::from(&path);
        guard_deletable(Path::new(&dest), Path::new(&root), &target)?;
        trash::delete(target.canonicalize().map_err(|e| e.to_string())?)
            .map_err(|e| format!("trash failed: {e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The one invariant this app has about the filesystem: **nothing may ever be
/// deleted from the source library.** /data/music is the only irreplaceable
/// thing here — the clip tree is derived and can be regenerated from it in
/// minutes, the report is a cache, the BPM store is recoverable. The source is
/// not.
///
/// Every delete path routes through this. It is not enough to check "is the
/// target inside `dest`", because `dest` is a user-editable text field: point it
/// at /data/music by typo or misclick and an orphan prune would cheerfully
/// destroy the library with the old guard's blessing.
fn guard_deletable(dest: &Path, src_root: &Path, target: &Path) -> Result<(), String> {
    let base = dest
        .canonicalize()
        .map_err(|e| format!("destination: {e}"))?;
    let target = target
        .canonicalize()
        .map_err(|e| format!("target: {e}"))?;

    // 1. Never inside the source library, whatever `dest` claims.
    if let Ok(root) = src_root.canonicalize() {
        if target == root || target.starts_with(&root) {
            return Err(format!(
                "REFUSING to delete {} — it is inside the source library ({}). \
                 Nothing in this app deletes from the source.",
                target.display(),
                root.display()
            ));
        }
        // A destination that IS the source (or contains it) is a misconfiguration,
        // not a workspace. Refuse the whole operation rather than pick through it.
        if base == root || root.starts_with(&base) {
            return Err(format!(
                "REFUSING to operate: the destination ({}) is, or contains, the \
                 source library ({}). Point the workspace somewhere else.",
                base.display(),
                root.display()
            ));
        }
    }

    // 2. And still strictly inside the destination.
    if target == base || !target.starts_with(&base) {
        return Err("refusing to trash a path outside the mirror destination".into());
    }
    Ok(())
}

/// Clip files whose SOURCE no longer exists — file-grain orphans.
///
/// The folder-grain check (`orphans` in useMirror) only sees a clip folder with
/// no matching source folder. It cannot see a clip whose source was *renamed
/// inside a still-valid release*: the folder is fine, only the file is stale.
/// Renaming 14 tracks in one release left 14 orphan clips that the folder check
/// was structurally incapable of noticing.
///
/// A clip `<dest>/<rel>/<stem>.<dur>s.flac` is an orphan iff no media file
/// `<root>/<rel>/<stem>.*` exists. Source stems are collected once, so this is
/// two walks, not a readdir per clip.
#[tauri::command]
async fn orphan_clips(
    dest: String,
    root: String,
    duration_secs: u32,
) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<Vec<String>, String> {
        let dest_pb = PathBuf::from(&dest);
        let root_pb = PathBuf::from(&root);
        if !dest_pb.is_dir() {
            return Ok(Vec::new());
        }
        // Every source file, as relpath-minus-extension.
        let mut stems: HashSet<String> = HashSet::new();
        for e in WalkDir::new(&root_pb).into_iter().filter_map(|e| e.ok()) {
            let p = e.path();
            if !e.file_type().is_file() || !(has_audio_ext(p) || has_video_ext(p)) {
                continue;
            }
            if let Ok(rel) = p.strip_prefix(&root_pb) {
                let mut s = rel.to_path_buf();
                s.set_extension("");
                stems.insert(s.to_string_lossy().into_owned());
            }
        }
        // A source set of zero means we cannot know — an unreadable or wrong
        // root must never be reported as "everything is an orphan", because
        // this list feeds a delete button.
        if stems.is_empty() {
            return Ok(Vec::new());
        }

        let suffix = format!(".{duration_secs}s.flac");
        let mut out = Vec::new();
        for e in WalkDir::new(&dest_pb).into_iter().filter_map(|e| e.ok()) {
            let p = e.path();
            if !e.file_type().is_file() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(&suffix) else {
                continue; // not a clip of this duration — leave it alone
            };
            let Ok(rel_dir) = p.parent().unwrap_or(&dest_pb).strip_prefix(&dest_pb) else {
                continue;
            };
            let key = if rel_dir.as_os_str().is_empty() {
                stem.to_string()
            } else {
                format!("{}/{stem}", rel_dir.to_string_lossy())
            };
            if !stems.contains(&key) {
                out.push(p.to_string_lossy().into_owned());
            }
        }
        out.sort();
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// `path` relative to `base`, without its extension, `/`-separated: the key a
/// clip and its compressed copy share (`Artist/Release/01 Track.10s`).
fn rel_stem(base: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(base).ok()?;
    let mut s = rel.to_path_buf();
    s.set_extension("");
    Some(s.to_string_lossy().replace('\\', "/"))
}

/// Of `files` under `comp`, the ones whose key has no clip in `clip_keys`.
fn stale_compressed(comp: &Path, files: &[PathBuf], clip_keys: &HashSet<String>) -> Vec<String> {
    let mut out: Vec<String> = files
        .iter()
        .filter(|p| rel_stem(comp, p).map(|k| !clip_keys.contains(&k)).unwrap_or(false))
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

/// Compressed copies whose CLIP is gone. The compress tree mirrors the clip
/// tree, a `.m4a` per `.flac` under the same relpath, so a compressed file is
/// stale iff no clip shares its relpath-minus-extension. The clip-side Trash
/// buttons never reached this tree, so every clip trashed or renamed left its
/// compressed copy behind (3,685 of them, 616 MB, by 2026-11-13).
///
/// Says nothing rather than guess: no clips at all, or the two trees being one
/// or nested, means "we cannot know", and this list feeds a delete button.
#[tauri::command]
async fn orphan_compressed(comp: String, dest: String) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<Vec<String>, String> {
        let comp_pb = PathBuf::from(&comp);
        let dest_pb = PathBuf::from(&dest);
        if !comp_pb.is_dir() || !dest_pb.is_dir() {
            return Ok(Vec::new());
        }
        let (Ok(c), Ok(d)) = (comp_pb.canonicalize(), dest_pb.canonicalize()) else {
            return Ok(Vec::new());
        };
        if c.starts_with(&d) || d.starts_with(&c) {
            return Ok(Vec::new());
        }
        let clip_keys: HashSet<String> = WalkDir::new(&dest_pb)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| rel_stem(&dest_pb, e.path()))
            .collect();
        if clip_keys.is_empty() {
            return Ok(Vec::new());
        }
        let files: Vec<PathBuf> = WalkDir::new(&comp_pb)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect();
        Ok(stale_compressed(&comp_pb, &files, &clip_keys))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Trash compressed files (same guard as clips: strictly inside `comp`, never
/// in the source library), then remove the folders that leaves empty, walking
/// up from each file but never past `comp` itself. Only an empty folder is
/// removed; one that still holds anything stays.
#[tauri::command]
async fn trash_compressed(comp: String, root: String, paths: Vec<String>) -> Result<usize, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<usize, String> {
        let base = PathBuf::from(&comp)
            .canonicalize()
            .map_err(|e| format!("compress folder: {e}"))?;
        let mut n = 0usize;
        let mut parents: HashSet<PathBuf> = HashSet::new();
        for path in &paths {
            let target = PathBuf::from(path);
            guard_deletable(Path::new(&comp), Path::new(&root), &target)?;
            let canon = target.canonicalize().map_err(|e| e.to_string())?;
            if let Some(p) = canon.parent() {
                parents.insert(p.to_path_buf());
            }
            trash::delete(&canon).map_err(|e| format!("trash failed for {path}: {e}"))?;
            n += 1;
        }
        // Deepest first, so a release folder empties before its artist folder.
        let mut dirs: Vec<PathBuf> = parents.into_iter().collect();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for d in dirs {
            let mut cur = d;
            while cur != base && cur.starts_with(&base) {
                if fs::remove_dir(&cur).is_err() {
                    break; // not empty (or not ours to remove): stop here
                }
                match cur.parent() {
                    Some(p) => cur = p.to_path_buf(),
                    None => break,
                }
            }
        }
        Ok(n)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Trash clip FILES. Same guard as `trash_dest_folder`: every path must
/// canonicalize to something strictly inside the mirror destination. The source
/// library is never a valid target — nothing in this app deletes from it.
#[tauri::command]
async fn trash_dest_files(
    dest: String,
    root: String,
    paths: Vec<String>,
) -> Result<usize, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<usize, String> {
        let mut n = 0usize;
        for path in &paths {
            let target = PathBuf::from(path);
            guard_deletable(Path::new(&dest), Path::new(&root), &target)?;
            trash::delete(target.canonicalize().map_err(|e| e.to_string())?)
                .map_err(|e| format!("trash failed for {path}: {e}"))?;
            n += 1;
        }
        Ok(n)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Create a subfolder (relative path) under the mirror dest; returns its
/// absolute path. Rejects absolute paths and `..` traversal.
#[tauri::command]
async fn create_dest_folder(dest: String, rel: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
        let base = PathBuf::from(&dest);
        if !base.is_dir() {
            return Err(format!("destination is not a directory: {dest}"));
        }
        let clean = rel.trim().trim_matches('/');
        if clean.is_empty() {
            return Err("empty folder name".into());
        }
        if rel.trim().starts_with('/') || clean.split('/').any(|c| c.is_empty() || c == "..") {
            return Err("invalid folder path".into());
        }
        let target = base.join(clean);
        fs::create_dir_all(&target).map_err(|e| e.to_string())?;
        Ok(target.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Read the bytes of a sample clip so the renderer can feed them to an
/// HTMLAudioElement via a Blob URL. The asset:// protocol on WebKit2GTK
/// rejects local sample paths with NotSupportedError despite the scope
/// being wide-open — going through IPC avoids the quirk entirely. Files
/// are small (10s FLAC ≈ 500 KB–1 MB) so the per-play transfer cost is
/// acceptable.
#[tauri::command]
async fn read_audio_bytes(path: String) -> Result<Vec<u8>, String> {
    tauri::async_runtime::spawn_blocking(move || std::fs::read(&path).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn sample_tracks(
    items: Vec<SampleItem>,
    duration_secs: u32,
    start_offset_secs: u32,
    workers: Option<usize>,
    app: AppHandle,
    cancel: tauri::State<'_, SampleCancel>,
) -> Result<SampleReport, String> {
    require_tools(&["ffmpeg"])?;
    let flag = cancel.0.clone();
    flag.store(false, Ordering::Relaxed);
    tauri::async_runtime::spawn_blocking(move || {
        sample_inner(items, duration_secs, start_offset_secs, workers, app, flag)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn cancel_sample(cancel: tauri::State<SampleCancel>) {
    cancel.0.store(true, Ordering::Relaxed);
}

fn sample_inner(
    items: Vec<SampleItem>,
    duration_secs: u32,
    start_offset_secs: u32,
    workers: Option<usize>,
    app: AppHandle,
    cancel: Arc<AtomicBool>,
) -> Result<SampleReport, String> {
    let total = items.len();
    if total == 0 {
        return Err("no items to sample".into());
    }

    let worker_count = workers
        .or_else(|| available_parallelism().ok().map(|n| (n.get() / 2).max(2)))
        .unwrap_or(2);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_count)
        .build()
        .map_err(|e| e.to_string())?;

    let done = AtomicUsize::new(0);

    let outcomes: Vec<(SampleOutcome, Option<String>)> = pool.install(|| {
        items
            .par_iter()
            .map(|item| {
                let (outcome, why) = if cancel.load(Ordering::Relaxed) {
                    (SampleOutcome::Cancelled, None)
                } else {
                    sample_one(item, duration_secs, start_offset_secs)
                };
                let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = app.emit(
                    "sample-progress",
                    SampleProgress {
                        done: d,
                        total,
                        path: item.src.clone(),
                        outcome,
                    },
                );
                (outcome, why)
            })
            .collect()
    });

    let mut report = SampleReport {
        total,
        created: 0,
        skipped: 0,
        failed: 0,
        timed_out: 0,
        cancelled: 0,
        errors: Vec::new(),
    };
    for (item, (o, why)) in items.iter().zip(outcomes.iter()) {
        // The reason travels with the path — "N failed" on its own tells you
        // nothing you can act on.
        let name = Path::new(&item.src)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| item.src.clone());
        match o {
            SampleOutcome::Created => report.created += 1,
            SampleOutcome::Skipped => report.skipped += 1,
            SampleOutcome::Failed => {
                report.failed += 1;
                if report.errors.len() < ERROR_SAMPLE {
                    report.errors.push(match why {
                        Some(w) => format!("{name} — {w}"),
                        None => name,
                    });
                }
            }
            SampleOutcome::TimedOut => {
                report.timed_out += 1;
                if report.errors.len() < ERROR_SAMPLE {
                    report.errors.push(match why {
                        Some(w) => format!("{name} — {w}"),
                        None => format!("{name} — timed out"),
                    });
                }
            }
            SampleOutcome::Cancelled => report.cancelled += 1,
        }
    }

    Ok(report)
}

// ---- Compress: FLAC clips -> web-optimised AAC --------------------------
// A separate step from Sample (own dest, own cancel flag): re-encode the FLAC
// clips under the workspace dest into `.m4a` under the compress dest, mirroring
// the tree. Reuses SampleItem / SampleOutcome / SampleProgress / SampleReport.

#[tauri::command]
async fn compress_tracks(
    items: Vec<SampleItem>,
    workers: Option<usize>,
    app: AppHandle,
    cancel: tauri::State<'_, CompressCancel>,
) -> Result<SampleReport, String> {
    require_tools(&["ffmpeg"])?;
    let flag = cancel.0.clone();
    flag.store(false, Ordering::Relaxed);
    tauri::async_runtime::spawn_blocking(move || compress_inner(items, workers, app, flag))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn cancel_compress(cancel: tauri::State<CompressCancel>) {
    cancel.0.store(true, Ordering::Relaxed);
}

/// Batch AAC-encode FLAC clips. Mirrors `sample_inner` (rayon pool, per-item
/// progress, cancel flag) but calls `compress_one` and emits `compress-progress`.
fn compress_inner(
    items: Vec<SampleItem>,
    workers: Option<usize>,
    app: AppHandle,
    cancel: Arc<AtomicBool>,
) -> Result<SampleReport, String> {
    let total = items.len();
    if total == 0 {
        return Err("no clips to compress".into());
    }

    let worker_count = workers
        .or_else(|| available_parallelism().ok().map(|n| (n.get() / 2).max(2)))
        .unwrap_or(2);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_count)
        .build()
        .map_err(|e| e.to_string())?;

    let done = AtomicUsize::new(0);

    let outcomes: Vec<(SampleOutcome, Option<String>)> = pool.install(|| {
        items
            .par_iter()
            .map(|item| {
                let (outcome, why) = if cancel.load(Ordering::Relaxed) {
                    (SampleOutcome::Cancelled, None)
                } else {
                    compress_one(item)
                };
                let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = app.emit(
                    "compress-progress",
                    SampleProgress {
                        done: d,
                        total,
                        path: item.src.clone(),
                        outcome,
                    },
                );
                (outcome, why)
            })
            .collect()
    });

    let mut report = SampleReport {
        total,
        created: 0,
        skipped: 0,
        failed: 0,
        timed_out: 0,
        cancelled: 0,
        errors: Vec::new(),
    };
    for (item, (o, why)) in items.iter().zip(outcomes.iter()) {
        let name = Path::new(&item.src)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| item.src.clone());
        match o {
            SampleOutcome::Created => report.created += 1,
            SampleOutcome::Skipped => report.skipped += 1,
            SampleOutcome::Failed => {
                report.failed += 1;
                if report.errors.len() < ERROR_SAMPLE {
                    report.errors.push(match why {
                        Some(w) => format!("{name} — {w}"),
                        None => name,
                    });
                }
            }
            SampleOutcome::TimedOut => {
                report.timed_out += 1;
                if report.errors.len() < ERROR_SAMPLE {
                    report.errors.push(match why {
                        Some(w) => format!("{name} — {w}"),
                        None => format!("{name} — timed out"),
                    });
                }
            }
            SampleOutcome::Cancelled => report.cancelled += 1,
        }
    }

    Ok(report)
}

// ---- report cache ------------------------------------------------------

/// Debug builds (`tauri dev`) get a sibling app-data dir with a `.dev`
/// suffix, so dev runs don't pollute the installed binary's scan report.
/// Mirrors the keyring service split above.
fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app_data_dir: {e}"))?;
    let dir = if cfg!(debug_assertions) {
        let name = base
            .file_name()
            .map(|n| {
                let mut s = n.to_os_string();
                s.push(".dev");
                s
            })
            .ok_or_else(|| "app_data_dir has no final component".to_string())?;
        match base.parent() {
            Some(parent) => parent.join(name),
            None => PathBuf::from(name),
        }
    } else {
        base
    };
    fs::create_dir_all(&dir).map_err(|e| format!("create app_data_dir: {e}"))?;
    Ok(dir)
}

// ---- drift: has the library moved under the report? ------------------------
//
// The report is a snapshot. Everything downstream — the Library tree, the
// filters, the sampler's scope — reads it as if it were disk. It is not, and
// nothing ever said so.
//
// This is not hypothetical. ntree's own "Normalize videos" pass transcodes
// .avi/.mpg to .mp4 and moves the originals away, which invalidates its own
// report; the sampler then spent three runs trying to clip files that no longer
// existed, and only owned up once failures started reporting their reason. A
// stale index is silent by nature — that is what makes it worth surfacing.
//
// Cheap on purpose: a directory walk with no analysis. The expensive part of a
// scan is the per-file ffmpeg spectral pass, and drift needs none of it. Uses
// the SAME media predicate as the scanner, so the two cannot disagree about
// what counts as a file.

/// How far the report has drifted from disk. Lists are capped — the counts are
/// the signal; the samples are there to make it concrete.
const DRIFT_SAMPLE: usize = 40;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LibraryDrift {
    root: String,
    /// When the report was generated (its `generated` field, verbatim).
    generated: Option<String>,
    /// Media files the report knows about.
    indexed: usize,
    /// Media files actually on disk under the root, right now.
    on_disk: usize,
    /// On disk but NOT in the report — the sampler cannot see these at all.
    unindexed: Vec<String>,
    unindexed_total: usize,
    /// In the report but GONE from disk — the sampler will try these and fail.
    stale: Vec<String>,
    stale_total: usize,
}

#[tauri::command]
async fn library_drift(app: AppHandle, source: Option<String>) -> Result<Option<LibraryDrift>, String> {
    let report = read_report(&app, source.as_deref())?;
    // No report is not drift — it is simply nothing to compare against.
    let Some(report) = report else {
        return Ok(None);
    };

    tauri::async_runtime::spawn_blocking(move || {
        let root_pb = PathBuf::from(&report.root);
        let mut on_disk: HashSet<String> = HashSet::new();
        for entry in WalkDir::new(&root_pb).into_iter().filter_map(|e| e.ok()) {
            let p = entry.path();
            if entry.file_type().is_file() && (has_audio_ext(p) || has_video_ext(p)) {
                on_disk.insert(p.to_string_lossy().into_owned());
            }
        }
        let indexed: HashSet<String> =
            report.rows.iter().map(|r| r.path.clone()).collect();

        let mut unindexed: Vec<String> =
            on_disk.difference(&indexed).cloned().collect();
        let mut stale: Vec<String> = indexed.difference(&on_disk).cloned().collect();
        unindexed.sort();
        stale.sort();

        let (unindexed_total, stale_total) = (unindexed.len(), stale.len());
        unindexed.truncate(DRIFT_SAMPLE);
        stale.truncate(DRIFT_SAMPLE);

        Ok(Some(LibraryDrift {
            root: report.root.clone(),
            generated: Some(report.generated.clone()),
            indexed: indexed.len(),
            on_disk: on_disk.len(),
            unindexed,
            unindexed_total,
            stale,
            stale_total,
        }))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The saved scan for one library source. The main library keeps the original
/// `last_scan.json` (existing installs depend on it); an extra source from the
/// suite's roots.json gets its own `last_scan.<name>.json`, so scanning one
/// never replaces another.
fn report_path(app: &AppHandle, source: Option<&str>) -> Result<PathBuf, String> {
    Ok(data_dir(app)?.join(report_file_name(source)))
}

fn report_file_name(source: Option<&str>) -> String {
    match source.map(str::trim).filter(|s| !s.is_empty()) {
        None => REPORT_FILENAME.to_string(),
        Some(name) => {
            let safe: String = name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
                .collect();
            format!("last_scan.{safe}.json")
        }
    }
}

fn read_report(app: &AppHandle, source: Option<&str>) -> Result<Option<ScanReport>, String> {
    let p = report_path(app, source)?;
    if !p.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
    let report: ScanReport =
        serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", p.display()))?;
    Ok(Some(report))
}


// ---------------------------------------------------------------------------
// Library sources and publish locks (ndisc docs/library-roots-design-2026-12-08)
//
// The suite's roots.json names the library folders (`type: "source"`) and the
// clip trees that mirror them (`type: "output"`, `mirrorOf`). ntree works on
// one source at a time: the main library is the scanner folder it always had;
// each extra source carries its own clips folder and its own saved scan, so
// switching never mixes one library's clips or orphans with another's.
//
// Publishing a clip is refused when its source track sits in a release ndisc
// has locked (catalogue.json `locked`), or — before ndisc has catalogued it —
// under a source root that ndisc files into a collection.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
struct SuiteRootEntry {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(rename = "mirrorOf", default)]
    mirror_of: Option<String>,
    #[serde(default)]
    collection: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct SuiteRootsManifest {
    #[serde(default)]
    roots: BTreeMap<String, SuiteRootEntry>,
}

/// Config counterpart of `suite_shared_dir`; resolves as ndisc and nsmpl do.
fn suite_config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA").map(|b| PathBuf::from(b).join("ndisc-suite"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/ndisc-suite"))
    }
}

/// Tolerant: missing or malformed is "no roots", never an error.
fn load_suite_roots() -> SuiteRootsManifest {
    suite_config_dir()
        .and_then(|d| fs::read_to_string(d.join("roots.json")).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// One library folder ntree can scan.
#[derive(Debug, Serialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibrarySource {
    pub name: String,
    pub path: String,
    /// The clip tree that mirrors it (`type: "output"`, `mirrorOf` this name).
    pub clips: Option<String>,
    /// The web-copy tree that mirrors those clips, if one is declared.
    pub compress: Option<String>,
    /// ndisc files releases found here into this collection.
    pub collection: Option<String>,
    pub exists: bool,
}

fn first_path(e: &SuiteRootEntry) -> Option<String> {
    e.paths.iter().map(|p| p.trim()).find(|p| !p.is_empty()).map(str::to_owned)
}

/// Every `type: "source"` root with its mirrors. Pure apart from `exists`.
fn library_sources_from(m: &SuiteRootsManifest) -> Vec<LibrarySource> {
    let mirror_of = |name: &str| -> Option<(&String, &SuiteRootEntry)> {
        m.roots.iter().find(|(_, e)| {
            e.kind.as_deref() == Some("output") && e.mirror_of.as_deref() == Some(name)
        })
    };
    m.roots
        .iter()
        .filter(|(_, e)| e.kind.as_deref() == Some("source"))
        .filter_map(|(name, e)| {
            let path = first_path(e)?;
            let clips = mirror_of(name);
            let compress = clips.and_then(|(cn, _)| mirror_of(cn)).and_then(|(_, ce)| first_path(ce));
            Some(LibrarySource {
                name: name.clone(),
                exists: Path::new(&path).is_dir(),
                path,
                clips: clips.and_then(|(_, ce)| first_path(ce)),
                compress,
                collection: e.collection.as_deref().map(str::trim).filter(|c| !c.is_empty()).map(str::to_owned),
            })
        })
        .collect()
}

#[tauri::command]
fn library_sources() -> Vec<LibrarySource> {
    library_sources_from(&load_suite_roots())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogueEntry {
    #[serde(default)]
    artist: String,
    #[serde(default)]
    title: String,
    dir: String,
    #[serde(default)]
    locked: bool,
}

#[derive(Debug, Deserialize, Default)]
struct CatalogueFile {
    /// 2 and up carry `locked`; a version-1 file says nothing about locks.
    #[serde(default)]
    version: u32,
    #[serde(default)]
    releases: Vec<CatalogueEntry>,
}

fn load_catalogue() -> CatalogueFile {
    suite_shared_dir()
        .and_then(|d| fs::read_to_string(d.join("catalogue.json")).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Why a clip of `source_path` must not be published, or None. Pure.
fn publish_block_from(
    source_path: &str,
    catalogue: &CatalogueFile,
    sources: &[LibrarySource],
) -> Option<String> {
    // An older catalogue has no lock flags, so its silence is not "unlocked":
    // read it as no catalogue and let the root rule below decide.
    let entries: &[CatalogueEntry] = if catalogue.version >= 2 { &catalogue.releases } else { &[] };
    let by_dir: HashMap<&str, &CatalogueEntry> = entries
        .iter()
        .map(|r| (r.dir.trim_end_matches('/'), r))
        .collect();
    // Climb from the file's folder: a multi-disc release keeps tracks in
    // <release>/CD1, so the release folder is not always the parent.
    let mut dir = Path::new(source_path).parent();
    while let Some(d) = dir {
        let key = d.to_string_lossy();
        if let Some(r) = by_dir.get(key.trim_end_matches('/')) {
            return r.locked.then(|| {
                format!("{} — {} is in a locked collection in ndisc", r.artist, r.title)
            });
        }
        dir = d.parent();
    }
    // Not catalogued yet. A folder ndisc files into a collection is held back
    // until ndisc has seen it: that collection is created locked.
    sources
        .iter()
        .filter(|s| s.collection.is_some())
        .find(|s| Path::new(source_path).starts_with(Path::new(&s.path)))
        .map(|s| {
            format!(
                "it is under {} ({}), which ndisc files into {}; rescan in ndisc first",
                s.name,
                s.path,
                s.collection.as_deref().unwrap_or("a collection")
            )
        })
}

#[tauri::command]
fn publish_block(source_path: String) -> Option<String> {
    publish_block_from(&source_path, &load_catalogue(), &library_sources())
}

#[tauri::command]
fn load_report(app: AppHandle, source: Option<String>) -> Result<Option<ScanReport>, String> {
    read_report(&app, source.as_deref())
}

#[tauri::command]
fn save_report(report: ScanReport, app: AppHandle, source: Option<String>) -> Result<(), String> {
    let p = report_path(&app, source.as_deref())?;
    let text = serde_json::to_string(&report).map_err(|e| e.to_string())?;
    fs::write(&p, text).map_err(|e| format!("write {}: {e}", p.display()))
}

#[tauri::command]
fn open_folder(path: String) -> Result<(), String> {
    // Was a bare `xdg-open` spawn — Linux's name for this verb, and a name that
    // exists nowhere else, so on macOS the double-click action failed with
    // "No such file or directory" while looking like an app bug.
    //
    // tauri-plugin-opener is already a dependency and already registered in the
    // builder below, and it picks the right verb per platform (`open` on macOS,
    // `xdg-open` on Linux, explorer on Windows). No reason to hand-roll that.
    tauri_plugin_opener::open_path(&path, None::<&str>)
        .map_err(|e| format!("open {path}: {e}"))
}

// ---- nostr identity (OS keychain) -------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Identity {
    npub: String,
    pk: String, // hex pubkey, for relay author filters
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GeneratedIdentity {
    npub: String,
    pk: String,
    /// Returned ONCE on generate so the user can back the key up. After
    /// `get_identity`, only npub + pk are returned; nsec stays in the
    /// keychain.
    nsec: String,
}

/// The keyring backend this build actually compiled in.
///
/// Reported to the UI so the footer can name the real store instead of assuming
/// one. Before 2026-09-22 the macOS build had no backend at all and fell through
/// to keyring's in-memory `mock`, while the UI hardcoded "libsecret" — it named
/// a Linux store, on macOS, for a key that was never written anywhere.
#[tauri::command]
fn keyring_backend() -> &'static str {
    if cfg!(target_os = "macos") {
        "macOS Keychain"
    } else if cfg!(target_os = "windows") {
        "Windows Credential Manager"
    } else if cfg!(target_os = "linux") {
        "libsecret"
    } else {
        "none — in-memory mock, nothing is persisted"
    }
}

/// Which ffmpeg and ffprobe this build is actually driving, as lines fit to
/// show: `ffmpeg 9.1 (/opt/homebrew/bin/ffmpeg)`.
///
/// The app shells out to binaries it does not ship, so its behaviour is partly
/// the host's and changes without a release. That is not hypothetical: clip
/// cutting worked for five releases and then failed on most of a library the
/// day this Mac moved to ffmpeg 9, with the code untouched. Nothing on screen
/// could say which ffmpeg had just run, so the first useful fact cost a
/// reproduction. A version on the failure panel makes a report self-contained
/// and makes drift between boxes visible without anyone going looking.
///
/// Only the tools ntree itself spawns. nplay and nsmpl pass their own sets to
/// the same shared function; aubio is not one of ours.
#[tauri::command]
fn tool_versions() -> Vec<String> {
    tools::tool_versions(&["ffmpeg", "ffprobe"])
        .iter()
        .map(|t| t.line())
        .collect()
}

fn keyring_entry() -> Result<Entry, String> {
    Entry::new(keyring_service(), KEYRING_USER).map_err(|e| e.to_string())
}

fn load_nsec() -> Result<Option<String>, String> {
    match keyring_entry()?.get_password() {
        Ok(s) => Ok(Some(s)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn store_nsec(nsec: &str) -> Result<(), String> {
    keyring_entry()?
        .set_password(nsec)
        .map_err(|e| e.to_string())
}

fn keys_from_nsec(nsec: &str) -> Result<Keys, String> {
    let sk = SecretKey::from_bech32(nsec).map_err(|e| format!("invalid nsec: {e}"))?;
    Ok(Keys::new(sk))
}

fn identity_from_keys(keys: &Keys) -> Result<Identity, String> {
    let npub = keys.public_key().to_bech32().map_err(|e| e.to_string())?;
    let pk = keys.public_key().to_hex();
    Ok(Identity { npub, pk })
}

#[tauri::command]
fn get_identity() -> Result<Option<Identity>, String> {
    let Some(nsec) = load_nsec()? else {
        return Ok(None);
    };
    let keys = keys_from_nsec(&nsec)?;
    Ok(Some(identity_from_keys(&keys)?))
}

#[tauri::command]
fn generate_identity() -> Result<GeneratedIdentity, String> {
    let keys = Keys::generate();
    let nsec = keys
        .secret_key()
        .to_bech32()
        .map_err(|e| e.to_string())?;
    let id = identity_from_keys(&keys)?;
    store_nsec(&nsec)?;
    Ok(GeneratedIdentity {
        npub: id.npub,
        pk: id.pk,
        nsec,
    })
}

#[tauri::command]
fn import_identity(nsec: String) -> Result<Identity, String> {
    let nsec = nsec.trim().to_owned();
    let keys = keys_from_nsec(&nsec)?;
    let id = identity_from_keys(&keys)?;
    store_nsec(&nsec)?;
    Ok(id)
}

#[tauri::command]
fn clear_identity() -> Result<(), String> {
    match keyring_entry()?.delete_credential() {
        Ok(_) => Ok(()),
        Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

// ---- nostr reactions (kind:7 / kind:5) --------------------------------

// The suite's own relay (relay.fizx.uk, the old hub, is decommissioned). Must
// match the frontend's REACTION_RELAYS (hooks/useReactions.ts): what is written
// here is read there.
const REACTION_RELAYS: &[&str] = &["wss://relay.nfunc.xyz"];

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RelayError {
    relay: String,
    error: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReactionResult {
    event_id: String,
    accepted_by: Vec<String>,
    rejected: Vec<RelayError>,
}

async fn build_client(keys: Keys, relays: &[&str]) -> Client {
    let client = Client::builder().signer(keys).build();
    for url in relays {
        let _ = client.add_relay(*url).await;
    }
    client.connect().await;
    client
}

fn split_send_output(output: &Output<nostr::EventId>) -> (Vec<String>, Vec<RelayError>) {
    let accepted: Vec<String> = output.success.iter().map(|u| u.to_string()).collect();
    let rejected: Vec<RelayError> = output
        .failed
        .iter()
        .map(|(url, err)| RelayError {
            relay: url.to_string(),
            error: err.clone(),
        })
        .collect();
    (accepted, rejected)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PublishResult {
    event_id: String,
    accepted_by: Vec<String>,
    rejected: Vec<RelayError>,
}

/// Sign a kind:27235 NIP-98 HTTP-auth event for an outgoing request.
/// Returns the event JSON; the renderer base64-encodes it and prefixes
/// with "Nostr " for the Authorization header. Used by the NIP-96
/// upload to nostr.build — sk stays in the keychain, only the signed
/// event reaches JS.
#[tauri::command]
async fn nip98_sign_event(
    url: String,
    method: String,
    payload_hash: String,
) -> Result<String, String> {
    let nsec = load_nsec()?.ok_or_else(|| "no Nostr identity in keychain".to_string())?;
    let keys = keys_from_nsec(&nsec)?;

    let tags = vec![
        Tag::parse(["u", &url]).map_err(|e| e.to_string())?,
        Tag::parse(["method", &method]).map_err(|e| e.to_string())?,
        Tag::parse(["payload", &payload_hash]).map_err(|e| e.to_string())?,
    ];

    let event = EventBuilder::new(Kind::Custom(27235), "")
        .tags(tags)
        .sign_with_keys(&keys)
        .map_err(|e| e.to_string())?;

    serde_json::to_string(&event).map_err(|e| e.to_string())
}

/// Publish a kind:1063 NIP-94 file metadata event for a hosted file.
/// `t_tag` categorises the file ("sample" or "full"). Relays come from
/// the renderer so the indicator chip + the actual publish target stay
/// in sync (no hardcoded constant). Returns per-relay accept/reject
/// matching publish_reaction's shape.
#[tauri::command]
async fn publish_file_metadata(
    url: String,
    sha256: String,
    size: u64,
    mime: String,
    title: String,
    description: String,
    t_tag: String,
    relays: Vec<String>,
    source_path: Option<String>,
) -> Result<PublishResult, String> {
    // The same check the UI makes before uploading, made again here where the
    // event is signed: the UI is not where a safety property lives.
    if let Some(p) = source_path.as_deref() {
        if let Some(reason) = publish_block(p.to_string()) {
            return Err(format!("not published: {reason}"));
        }
    }
    let nsec = load_nsec()?.ok_or_else(|| "no Nostr identity in keychain".to_string())?;
    let keys = keys_from_nsec(&nsec)?;

    let tags = vec![
        Tag::parse(["url", &url]).map_err(|e| e.to_string())?,
        Tag::parse(["m", &mime]).map_err(|e| e.to_string())?,
        Tag::parse(["x", &sha256]).map_err(|e| e.to_string())?,
        Tag::parse(["size", &size.to_string()]).map_err(|e| e.to_string())?,
        Tag::parse(["title", &title]).map_err(|e| e.to_string())?,
        Tag::parse(["alt", &title]).map_err(|e| e.to_string())?,
        Tag::parse(["t", &t_tag]).map_err(|e| e.to_string())?,
    ];

    let content = if description.trim().is_empty() {
        title.clone()
    } else {
        description
    };

    let event = EventBuilder::new(Kind::Custom(1063), &content)
        .tags(tags)
        .sign_with_keys(&keys)
        .map_err(|e| e.to_string())?;
    let id = event.id.to_string();

    let relay_refs: Vec<&str> = relays.iter().map(String::as_str).collect();
    let client = build_client(keys, &relay_refs).await;
    let send_result = client.send_event(&event).await;
    let _ = client.shutdown().await;

    let output = send_result.map_err(|e| e.to_string())?;
    let (accepted_by, rejected) = split_send_output(&output);

    if accepted_by.is_empty() {
        let first = rejected
            .first()
            .map(|r| format!("{}: {}", r.relay, r.error))
            .unwrap_or_else(|| "no relays accepted the event".to_string());
        return Err(format!("publish failed — {first}"));
    }

    Ok(PublishResult {
        event_id: id,
        accepted_by,
        rejected,
    })
}

/// Publish a kind:7 reaction referencing an arbitrary (non-replaceable)
/// event. For kind:1063 audio in the FeedPanel: target_kind = 1063,
/// content = "+" / "-" / emoji.
#[tauri::command]
async fn publish_reaction(
    event_id: String,
    author_pk: String,
    target_kind: u16,
    content: String,
) -> Result<ReactionResult, String> {
    let nsec = load_nsec()?.ok_or_else(|| "no Nostr identity in keychain".to_string())?;
    let keys = keys_from_nsec(&nsec)?;

    let tags = vec![
        Tag::parse(["e", &event_id]).map_err(|e| e.to_string())?,
        Tag::parse(["p", &author_pk]).map_err(|e| e.to_string())?,
        Tag::parse(["k", &target_kind.to_string()]).map_err(|e| e.to_string())?,
    ];

    let event = EventBuilder::new(Kind::Reaction, &content)
        .tags(tags)
        .sign_with_keys(&keys)
        .map_err(|e| e.to_string())?;
    let id = event.id.to_string();

    let client = build_client(keys, REACTION_RELAYS).await;
    let send_result = client.send_event(&event).await;
    let _ = client.shutdown().await;

    let output = send_result.map_err(|e| e.to_string())?;
    let (accepted_by, rejected) = split_send_output(&output);

    if accepted_by.is_empty() {
        let first = rejected
            .first()
            .map(|r| format!("{}: {}", r.relay, r.error))
            .unwrap_or_else(|| "no relays accepted the event".to_string());
        return Err(format!("publish failed — {first}"));
    }

    Ok(ReactionResult {
        event_id: id,
        accepted_by,
        rejected,
    })
}

/// Publish a kind:5 deletion event for one of *our* prior reactions
/// (undoes a previously-published kind:7).
#[tauri::command]
async fn delete_reaction(reaction_event_id: String) -> Result<ReactionResult, String> {
    let nsec = load_nsec()?.ok_or_else(|| "no Nostr identity in keychain".to_string())?;
    let keys = keys_from_nsec(&nsec)?;

    let tags = vec![
        Tag::parse(["e", &reaction_event_id]).map_err(|e| e.to_string())?,
        Tag::parse(["k", "7"]).map_err(|e| e.to_string())?,
    ];

    let event = EventBuilder::new(Kind::EventDeletion, "")
        .tags(tags)
        .sign_with_keys(&keys)
        .map_err(|e| e.to_string())?;
    let id = event.id.to_string();

    let client = build_client(keys, REACTION_RELAYS).await;
    let send_result = client.send_event(&event).await;
    let _ = client.shutdown().await;

    let output = send_result.map_err(|e| e.to_string())?;
    let (accepted_by, rejected) = split_send_output(&output);

    Ok(ReactionResult {
        event_id: id,
        accepted_by,
        rejected,
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(ScanCancel::new())
        .manage(SampleCancel::new())
        .manage(CompressCancel::new())
        .manage(NormalizeCancel::new())
        .invoke_handler(tauri::generate_handler![
            scan_library,
            cancel_scan,
            sample_tracks,
            cancel_sample,
            scan_sample_dest,
            compress_tracks,
            cancel_compress,
            scan_compress_dest,
            load_published_manifest,
            list_dest_folders,
            trash_dest_folder,
            orphan_clips,
            orphan_compressed,
            trash_compressed,
            trash_dest_files,
            create_dest_folder,
            read_audio_bytes,
            nip98_sign_event,
            publish_file_metadata,
            count_audio_files,
            classify_videos,
            normalize_videos,
            cancel_normalize,
            create_mirror_tree,
            load_report,
            library_drift,
            save_report,
            library_sources,
            publish_block,
            open_folder,
            keyring_backend,
            tool_versions,
            get_identity,
            generate_identity,
            import_identity,
            clear_identity,
            publish_reaction,
            delete_reaction
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod mirror_target_tests {
    use super::*;

    #[test]
    fn a_folder_keeps_its_name_exactly() {
        let dest = Path::new("/clips");
        for rel in [
            "Wipers/ Over The Edge",                   // leading space
            "Kyuss/...And the Circus Leaves Town",      // leading dots
            "Public Image Ltd./This Is What You Want",  // trailing dot
            "Soundtracks/The The/Hyena/CD1",            // any depth
            "Andrew Wasylyk",                           // files straight in the artist folder
        ] {
            assert_eq!(mirror_target(dest, rel), Some(dest.join(rel)), "{rel}");
        }
    }

    #[test]
    fn nothing_outside_the_destination() {
        let dest = Path::new("/clips");
        for rel in ["", "/etc", "../music", "Artist/../../etc", "a\0b"] {
            assert_eq!(mirror_target(dest, rel), None, "{rel:?}");
        }
    }
}

#[cfg(test)]
mod empty_clip_tests {
    use super::*;

    /// A minimal FLAC head: marker, a STREAMINFO block header, and 34 bytes of
    /// STREAMINFO with `total` in its 36-bit sample-count field.
    fn head(total: u64) -> Vec<u8> {
        let mut b = b"fLaC".to_vec();
        b.extend_from_slice(&[0x00, 0x00, 0x00, 0x22]);
        let mut info = [0u8; 34];
        info[13] = 0xA0 | ((total >> 32) as u8 & 0x0f); // high nibble: other fields
        info[14..18].copy_from_slice(&(total as u32).to_be_bytes());
        b.extend_from_slice(&info);
        b
    }

    #[test]
    fn sample_count_is_read_from_streaminfo() {
        assert_eq!(flac_header_total_samples(&head(0)), Some(0));
        assert_eq!(flac_header_total_samples(&head(441_000)), Some(441_000));
        // 36 bits: a count above 2^32 keeps its top nibble.
        assert_eq!(
            flac_header_total_samples(&head(0x3_0000_0001)),
            Some(0x3_0000_0001)
        );
    }

    #[test]
    fn anything_else_is_not_judged() {
        assert_eq!(flac_header_total_samples(b"ID3\x04 not a flac head......."), None);
        assert_eq!(flac_header_total_samples(&head(0)[..20]), None);
        // First block is not STREAMINFO.
        let mut odd = head(0);
        odd[4] = 0x04;
        assert_eq!(flac_header_total_samples(&odd), None);
    }

    #[test]
    fn only_a_readable_zero_makes_a_clip_empty() {
        let dir = std::env::temp_dir().join("ntree-empty-clip-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let p = dir.join(name);
            fs::write(&p, bytes).unwrap();
            p
        };
        assert!(clip_is_empty(&write("empty.flac", &head(0))));
        assert!(!clip_is_empty(&write("real.flac", &head(441_000))));
        // Unreadable or missing is never "empty" — it must not be overwritten.
        assert!(!clip_is_empty(&write("junk.flac", b"not audio")));
        assert!(!clip_is_empty(&dir.join("absent.flac")));

        assert!(web_copy_is_empty(&write("empty.m4a", &[0u8; 491])));
        assert!(!web_copy_is_empty(&write("real.m4a", &[0u8; 2820])));
        assert!(!web_copy_is_empty(&dir.join("absent.m4a")));
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;
    use std::fs;

    // The suite's one hard invariant: nothing is ever deleted from the source
    // library. /data/music is the only irreplaceable thing — clips regenerate,
    // the report is a cache. These pin the guard that enforces it.
    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("ntree-guard-{name}"));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn refuses_to_delete_inside_the_source_library() {
        let root = tmp("src");
        let dest = tmp("dst");
        let victim = root.join("track.flac");
        fs::write(&victim, b"x").unwrap();
        assert!(guard_deletable(&dest, &root, &victim).is_err());
    }

    #[test]
    fn refuses_when_the_destination_is_the_source_library() {
        // The hole this closes: `dest` is a user-editable text field. Point it
        // at the library and the old guard ("is it inside dest?") said yes.
        let root = tmp("src2");
        let victim = root.join("track.flac");
        fs::write(&victim, b"x").unwrap();
        assert!(guard_deletable(&root, &root, &victim).is_err());
    }

    #[test]
    fn allows_a_clip_inside_a_real_destination() {
        let root = tmp("src3");
        let dest = tmp("dst3");
        let clip = dest.join("track.10s.flac");
        fs::write(&clip, b"x").unwrap();
        assert!(guard_deletable(&dest, &root, &clip).is_ok());
    }

    #[test]
    fn still_refuses_outside_the_destination() {
        let root = tmp("src4");
        let dest = tmp("dst4");
        let elsewhere = tmp("other4").join("f");
        fs::write(&elsewhere, b"x").unwrap();
        assert!(guard_deletable(&dest, &root, &elsewhere).is_err());
    }
}

#[cfg(all(test, target_os = "macos"))]
mod applescript_tests {
    use super::*;

    #[test]
    fn escapes_backslash_before_quote() {
        // A backslash must become two, and a quote must gain exactly one
        // leading backslash — not three, which is what escaping in the other
        // order produces.
        assert_eq!(applescript_escape(r#"a\b"c"#), r#"a\\b\"c"#);
    }

    #[test]
    fn survives_shell_quoted_apostrophe() {
        // What shell_quote actually emits for a directory named  Rock 'n' Roll
        let shell_quoted = shell_quote("Rock 'n' Roll");
        let escaped = applescript_escape(&shell_quoted);
        // Every backslash shell_quote produced is doubled for AppleScript.
        assert_eq!(escaped, shell_quoted.replace('\\', "\\\\"));
        assert!(escaped.contains("Rock"), "{escaped}");
    }

    #[test]
    fn leaves_ordinary_paths_alone() {
        let q = shell_quote("/Users/me/Music/Album");
        assert_eq!(applescript_escape(&q), q);
    }
}

#[cfg(test)]
mod compressed_orphans {
    use super::*;

    #[test]
    fn a_compressed_file_is_stale_only_without_its_clip() {
        let comp = Path::new("/c");
        let keys: HashSet<String> = ["A/R/01 One.10s", "A/R/02 Two.10s"]
            .into_iter()
            .map(String::from)
            .collect();
        let files: Vec<PathBuf> = [
            "/c/A/R/01 One.10s.m4a",       // has its clip
            "/c/A/R/03 Gone.10s.m4a",      // clip gone
            "/c/Old/Release/01 X.10s.m4a", // whole release gone
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(
            stale_compressed(comp, &files, &keys),
            vec!["/c/A/R/03 Gone.10s.m4a", "/c/Old/Release/01 X.10s.m4a"]
        );
    }

    #[test]
    fn rel_stem_drops_only_the_last_extension() {
        assert_eq!(
            rel_stem(Path::new("/c"), Path::new("/c/A/R/01 One.10s.m4a")).as_deref(),
            Some("A/R/01 One.10s")
        );
        assert_eq!(rel_stem(Path::new("/c"), Path::new("/elsewhere/x.m4a")), None);
    }
}

#[cfg(test)]
mod compressed_orphans_real {
    use super::*;

    /// Read-only check against a real library: `cargo test -- --ignored`.
    /// Set NTREE_CLIPS and NTREE_COMP to the two folders.
    #[test]
    #[ignore]
    fn count_on_real_trees() {
        let (Ok(clips), Ok(comp)) = (std::env::var("NTREE_CLIPS"), std::env::var("NTREE_COMP")) else {
            return;
        };
        let out = tauri::async_runtime::block_on(orphan_compressed(comp, clips)).unwrap();
        println!("stale compressed: {}", out.len());
        for p in out.iter().take(3) {
            println!("  {p}");
        }
    }
}

#[cfg(test)]
mod ffmpeg_error_line_tests {
    use super::*;

    /// Real stderr from the failure this helper was written for: a clip cut at
    /// 30s from a 44.1kHz/4096 FLAC, where the trimmed first block left the
    /// encoder 8 samples and it refused to open.
    const BLOCK_SIZE_FAILURE: &str = "\
Input #0, flac, from 'track.flac':
  Duration: 00:07:00.00, start: 0.000000, bitrate: 672 kb/s
Stream mapping:
  Stream #0:0 -> #0:0 (flac (native) -> flac (native))
[flac @ 0x7a28815500] invalid block size: 8
[aost#0:0/flac @ 0x7a2884c000] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.
[af#0:0 @ 0x7a28850000] Error sending frames to consumers: Invalid argument
[af#0:0 @ 0x7a28850000] Task finished with error: Invalid argument
[af#0:0 @ 0x7a28850000] Terminating thread with error: Invalid argument
[aost#0:0/flac @ 0x7a2884c000] Could not open encoder before EOF
[out#0/flac @ 0x7a28818300] Nothing was written into output file, because at least one of its streams received no packets.
size=       0KiB time=N/A bitrate=N/A speed=N/A elapsed=0:00:00.00
Conversion failed!
";

    #[test]
    fn names_the_reason_not_the_trailer() {
        let line = ffmpeg_error_line(BLOCK_SIZE_FAILURE.as_bytes());
        assert!(line.contains("invalid block size: 8"), "{line}");
        assert!(!line.contains("Conversion failed"), "{line}");
    }

    #[test]
    fn takes_the_lowest_real_complaint() {
        // Two genuine errors: the later one is the one the user is closest to.
        let err = "[in#0] Error opening input: No such file or directory\n\
                   Error opening input file missing.flac.\n\
                   Conversion failed!\n";
        assert_eq!(
            ffmpeg_error_line(err.as_bytes()),
            "Error opening input file missing.flac."
        );
    }

    #[test]
    fn a_stage_only_line_beats_the_trailer() {
        // The codec said nothing; "which stage" is then all there is to say.
        let err = "[aost#0:0/flac] Error while opening encoder - maybe incorrect \
                   parameters such as bit_rate, rate, width or height.\n\
                   Conversion failed!\n";
        assert!(
            ffmpeg_error_line(err.as_bytes()).contains("Error while opening encoder"),
            "{}",
            ffmpeg_error_line(err.as_bytes())
        );
    }

    #[test]
    fn falls_back_to_the_last_line_when_nothing_complains() {
        // Better a line of ffmpeg than none: the trailer still beats silence.
        assert_eq!(
            ffmpeg_error_line(b"some chatter\nConversion failed!\n"),
            "Conversion failed!"
        );
    }

    #[test]
    fn says_so_when_there_is_nothing_at_all() {
        assert_eq!(ffmpeg_error_line(b""), "no output");
        assert_eq!(ffmpeg_error_line(b"   \n\n  \n"), "no output");
    }
}

#[cfg(test)]
mod library_source_tests {
    use super::*;

    const ROOTS: &str = r#"{"version":1,"roots":{
        "music":       {"type":"source","paths":["/data/music"]},
        "music_clips": {"type":"output","paths":["/data/music_clips"],"mirrorOf":"music"},
        "music_mixes": {"type":"source","paths":["/data/music_mixes"],"collection":"Mixes","category":"mix"},
        "music_mixes_clips": {"type":"output","paths":["/data/music_mixes_clips"],"mirrorOf":"music_mixes"}
    }}"#;

    fn sources() -> Vec<LibrarySource> {
        library_sources_from(&serde_json::from_str(ROOTS).unwrap())
    }

    #[test]
    fn sources_pair_with_their_clip_trees() {
        let s = sources();
        let names: Vec<&str> = s.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, vec!["music", "music_mixes"]);
        assert_eq!(s[0].clips.as_deref(), Some("/data/music_clips"));
        assert_eq!(s[1].clips.as_deref(), Some("/data/music_mixes_clips"));
        assert_eq!(s[1].collection.as_deref(), Some("Mixes"));
        assert_eq!(s[0].compress, None);
    }

    #[test]
    fn each_source_has_its_own_saved_scan() {
        assert_eq!(report_file_name(None), "last_scan.json");
        assert_eq!(report_file_name(Some("  ")), "last_scan.json");
        assert_eq!(report_file_name(Some("music_mixes")), "last_scan.music_mixes.json");
        assert_eq!(report_file_name(Some("../x y")), "last_scan.___x_y.json");
    }

    fn cat(json: &str) -> CatalogueFile {
        let mut c: CatalogueFile = serde_json::from_str(json).unwrap();
        if c.version == 0 {
            c.version = 2;
        }
        c
    }

    #[test]
    fn a_version_1_catalogue_is_not_read_as_unlocked() {
        let old: CatalogueFile = serde_json::from_str(
            r#"{"version":1,"releases":[{"dir":"/data/music_mixes/SDEM/AMKS_live"}]}"#,
        )
        .unwrap();
        let s = sources();
        assert!(publish_block_from("/data/music_mixes/SDEM/AMKS_live/a.mp3", &old, &s).is_some());
    }

    #[test]
    fn locked_releases_block_and_unlocked_ones_do_not() {
        let c = cat(r#"{"releases":[
            {"artist":"FSOL","title":"FSOL 1994","dir":"/data/music_mixes/FSOL/1994","locked":true},
            {"artist":"FSOL","title":"Lifeforms","dir":"/data/music/FSOL/Lifeforms"},
            {"artist":"SDEM","title":"AMKS_mix","dir":"/data/music_mixes/SDEM/AMKS_live"}
        ]}"#);
        let s = sources();
        assert!(publish_block_from("/data/music_mixes/FSOL/1994/a.flac", &c, &s).is_some());
        assert!(publish_block_from("/data/music/FSOL/Lifeforms/CD1/a.flac", &c, &s).is_none());
        // Catalogued and NOT locked (taken out of Mixes): publishable.
        assert!(publish_block_from("/data/music_mixes/SDEM/AMKS_live/a.mp3", &c, &s).is_none());
    }

    #[test]
    fn an_uncatalogued_folder_under_a_filing_root_is_held_back() {
        let c = cat(r#"{"releases":[]}"#);
        let s = sources();
        assert!(publish_block_from("/data/music_mixes/New/Mix/a.mp3", &c, &s).is_some());
        assert!(publish_block_from("/data/music/New/Album/a.flac", &c, &s).is_none());
        // Component-wise: /data/music_mixes is not under /data/music.
        assert!(publish_block_from("/data/music_mixes_x/a.mp3", &c, &s).is_none());
    }
}

#[cfg(test)]
mod video_library_tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ntree-video-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(p: &Path, text: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    #[test]
    fn videos_come_from_every_library_and_are_listed_once() {
        let d = scratch("walk");
        let (music, mixes, inner) = (d.join("music"), d.join("music_mixes"), d.join("music/live"));
        put(&music.join("A/one.mp4"), "");
        put(&music.join("A/cover.jpg"), "");
        put(&inner.join("two.mkv"), "");
        put(&mixes.join("V/three.avi"), "");
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let got = videos_under(&[s(&music), s(&mixes), s(&inner)]);
        let want = vec![
            (music.join("A/one.mp4"), s(&music)),
            (inner.join("two.mkv"), s(&inner)),
            (mixes.join("V/three.avi"), s(&mixes)),
        ];
        assert_eq!(got, want);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_backup_never_replaces_an_earlier_original() {
        let d = scratch("backup");
        let (backup, music, mixes) = (d.join("b"), d.join("music"), d.join("mixes"));
        let at = |root: &Path| backup_path(&backup, root, &root.join("VA/X/mix.mkv"));
        assert_eq!(at(&music), Some(backup.join("VA/X/mix.mkv")));
        put(&backup.join("VA/X/mix.mkv"), "from music");
        assert_eq!(at(&mixes), Some(backup.join("VA/X/mix (2).mkv")));
        put(&backup.join("VA/X/mix (2).mkv"), "from mixes");
        assert_eq!(at(&mixes), Some(backup.join("VA/X/mix (3).mkv")));
        // A file outside its library has no place in the backup.
        assert_eq!(backup_path(&backup, &music, &mixes.join("a.mkv")), None);
        let _ = fs::remove_dir_all(&d);
    }

    /// Needs ffmpeg and a real video: NTREE_TEST_LIBRARY is a folder of COPIES.
    /// Its files are converted in place and the originals moved beside it.
    #[test]
    #[ignore]
    fn converts_a_copied_library() {
        let root = std::env::var("NTREE_TEST_LIBRARY").unwrap();
        let backup = PathBuf::from(format!("{}_backup", root.trim_end_matches('/')));
        let census = || {
            tauri::async_runtime::block_on(classify_videos(vec![root.clone(), "/no/such".into()]))
                .unwrap()
        };
        let before = census();
        assert_eq!(before.missing, vec!["/no/such".to_string()]);
        for r in &before.rows {
            assert!(matches!(r.bucket, VideoBucket::Remux), "{}", r.path);
            let item = NormalizeItem {
                path: r.path.clone(),
                root: r.root.clone(),
                bucket: "remux".into(),
            };
            let (outcome, why) = normalize_one(&item, &backup);
            assert!(outcome == NormalizeOutcome::Converted, "{why:?}");
        }
        let after = census();
        assert_eq!(after.rows.len(), before.rows.len());
        assert!(after.rows.iter().all(|r| matches!(r.bucket, VideoBucket::Plays)));
    }
}

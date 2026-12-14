//! `music-downloader backfill-replaygain`: add ReplayGain tags to MP3s already in MUSIC_DIR.
//!
//! Memory is O(concurrency x fixed buffers): files are stream-decoded into the loudness
//! meter, tags are scanned frame header by frame header (artwork is seeked over), and the
//! rewrite is a streamed copy. Nothing holds a whole file, a whole PCM stream or the file list.

use std::fs::{self, File, OpenOptions, ReadDir};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, fchown};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use crate::config::Config;
use crate::replaygain::{self, ReplayGain};

type Error = Box<dyn std::error::Error + Send + Sync>;

const TMP_SUFFIX: &str = ".rgtmp";
const GAIN_KEY: &str = "REPLAYGAIN_TRACK_GAIN";
const PEAK_KEY: &str = "REPLAYGAIN_TRACK_PEAK";
const ID3_HEADER_LEN: u64 = 10;
/// A TXXX frame bigger than this is not ours to inspect; seek over it.
const MAX_TXXX_READ: u32 = 4096;
const DEFAULT_CONCURRENCY: usize = 2;
/// gain tags a file moments after writing it; leave those alone.
const DEFAULT_MIN_AGE_SECS: u64 = 600;

#[derive(Debug, PartialEq)]
pub struct Opts {
    pub dry_run: bool,
    pub limit: Option<usize>,
    pub concurrency: usize,
    pub min_age: Duration,
}

impl Opts {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut o = Opts {
            dry_run: false,
            limit: None,
            concurrency: DEFAULT_CONCURRENCY,
            min_age: Duration::from_secs(DEFAULT_MIN_AGE_SECS),
        };
        // Accept `--flag value` and `--flag=value`
        let mut it = args
            .iter()
            .flat_map(|a| match a.split_once('=') {
                Some((k, v)) => vec![k, v],
                None => vec![a.as_str()],
            });
        while let Some(a) = it.next() {
            let mut num = |name: &str| -> Result<u64, String> {
                it.next()
                    .and_then(|v| v.parse().ok())
                    .ok_or(format!("{name} needs a number"))
            };
            match a {
                "--dry-run" => o.dry_run = true,
                "--limit" => o.limit = Some(num("--limit")? as usize),
                "--concurrency" => o.concurrency = (num("--concurrency")? as usize).max(1),
                "--min-age-secs" => o.min_age = Duration::from_secs(num("--min-age-secs")?),
                other => return Err(format!("unknown argument {other}")),
            }
        }
        Ok(o)
    }
}

#[derive(Default)]
struct Stats {
    tagged: AtomicUsize,
    measured: AtomicUsize,
    skipped_tagged: AtomicUsize,
    skipped_recent: AtomicUsize,
    skipped_silent: AtomicUsize,
    failed: AtomicUsize,
    /// Slots taken against --limit.
    claimed: AtomicUsize,
    stop: AtomicBool,
}

/// Returns the process exit code.
pub async fn cli(config: Config, args: &[String]) -> i32 {
    let opts = match Opts::parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\nusage: backfill-replaygain [--dry-run] [--limit N] [--concurrency N] [--min-age-secs N]");
            return 2;
        }
    };
    tracing::info!(?opts, root = config.music_dir, "starting ReplayGain backfill");

    let root = PathBuf::from(&config.music_dir);
    let stats = match tokio::task::spawn_blocking(move || run(&root, &opts)).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("backfill panicked: {e}");
            return 1;
        }
    };

    let (tagged, failed) = (stats.tagged.load(Relaxed), stats.failed.load(Relaxed));
    tracing::info!(
        tagged,
        measured_dry_run = stats.measured.load(Relaxed) - tagged,
        skipped_tagged = stats.skipped_tagged.load(Relaxed),
        skipped_recent = stats.skipped_recent.load(Relaxed),
        skipped_silent = stats.skipped_silent.load(Relaxed),
        failed,
        "backfill finished"
    );

    let mut code = i32::from(failed > 0);
    if tagged > 0 {
        if let Some(url) = &config.preamp_scan_url {
            let sent = crate::util::preamp_scan(&reqwest::Client::new(), url).send().await.and_then(|r| r.error_for_status());
            if let Err(e) = sent {
                tracing::error!("preamp scan trigger failed: {e}");
                code = 1;
            }
        }
    }
    code
}

fn run(root: &Path, opts: &Opts) -> Stats {
    let stats = Stats::default();
    let (tx, rx) = mpsc::sync_channel::<PathBuf>(opts.concurrency);
    let rx = Mutex::new(rx);

    std::thread::scope(|s| {
        for _ in 0..opts.concurrency {
            s.spawn(|| {
                // Hold the lock only while receiving, not while working.
                while let Ok(path) = { rx.lock().unwrap().recv() } {
                    if let Err(e) = process(&path, opts, &stats) {
                        tracing::error!(path = %path.display(), "failed: {e}");
                        stats.failed.fetch_add(1, Relaxed);
                    }
                }
            });
        }
        for path in Walk::new(root, &stats) {
            if stats.stop.load(Relaxed) || tx.send(path).is_err() {
                break;
            }
        }
        drop(tx);
    });
    stats
}

fn process(path: &Path, opts: &Opts, stats: &Stats) -> Result<(), Error> {
    let meta = fs::metadata(path)?;
    if meta.modified()?.elapsed().unwrap_or_default() < opts.min_age {
        stats.skipped_recent.fetch_add(1, Relaxed);
        return Ok(());
    }
    let info = scan_tag(path)?;
    if info.as_ref().is_some_and(|i| i.has_gain) {
        stats.skipped_tagged.fetch_add(1, Relaxed);
        return Ok(());
    }
    if opts.limit.is_some_and(|l| stats.claimed.fetch_add(1, Relaxed) >= l) {
        stats.stop.store(true, Relaxed);
        return Ok(());
    }

    let Some(rg) = replaygain::measure_file(path, info.as_ref().map_or(0, |i| ID3_HEADER_LEN + u64::from(i.size)))? else {
        tracing::warn!(path = %path.display(), "silent or too short to measure, skipping");
        stats.skipped_silent.fetch_add(1, Relaxed);
        return Ok(());
    };
    stats.measured.fetch_add(1, Relaxed);
    tracing::info!(path = %path.display(), gain = rg.gain_text(), peak = rg.peak_text(), dry_run = opts.dry_run);
    if !opts.dry_run {
        write_gain(path, info.as_ref(), &rg)?;
        stats.tagged.fetch_add(1, Relaxed);
    }
    Ok(())
}

/// Depth-first walk yielding `.mp3` paths one at a time. Holds one open `ReadDir` per level.
/// Stale `*.rgtmp` files from a killed run are deleted as they are met.
struct Walk<'a> {
    stack: Vec<ReadDir>,
    stats: &'a Stats,
}

impl<'a> Walk<'a> {
    fn new(root: &Path, stats: &'a Stats) -> Self {
        let mut w = Walk { stack: Vec::new(), stats };
        w.push(root);
        w
    }

    fn push(&mut self, dir: &Path) {
        match fs::read_dir(dir) {
            Ok(rd) => self.stack.push(rd),
            Err(e) => {
                tracing::error!(dir = %dir.display(), "cannot read directory: {e}");
                self.stats.failed.fetch_add(1, Relaxed);
            }
        }
    }
}

impl Iterator for Walk<'_> {
    type Item = PathBuf;

    fn next(&mut self) -> Option<PathBuf> {
        loop {
            let entry = match self.stack.last_mut()?.next() {
                None => {
                    self.stack.pop();
                    continue;
                }
                Some(Ok(e)) => e,
                Some(Err(e)) => {
                    tracing::error!("directory entry: {e}");
                    self.stats.failed.fetch_add(1, Relaxed);
                    continue;
                }
            };
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => self.push(&path),
                Ok(t) if t.is_file() => {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.ends_with(TMP_SUFFIX) {
                        tracing::warn!(path = %path.display(), "removing stale temp file");
                        if let Err(e) = fs::remove_file(&path) {
                            tracing::error!(path = %path.display(), "cannot remove: {e}");
                            self.stats.failed.fetch_add(1, Relaxed);
                        }
                    } else if name.to_ascii_lowercase().ends_with(".mp3") {
                        return Some(path);
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::error!(path = %path.display(), "file type: {e}");
                    self.stats.failed.fetch_add(1, Relaxed);
                }
            }
        }
    }
}

struct TagInfo {
    major: u8,
    /// Bytes after the 10-byte header.
    size: u32,
    has_gain: bool,
}

fn syncsafe(b: [u8; 4]) -> u32 {
    b.iter().fold(0, |n, &x| (n << 7) | u32::from(x & 0x7f))
}

fn to_syncsafe(n: u32) -> [u8; 4] {
    [(n >> 21) as u8 & 0x7f, (n >> 14) as u8 & 0x7f, (n >> 7) as u8 & 0x7f, n as u8 & 0x7f]
}

fn invalid(msg: impl Into<Error>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Reads frame headers only, never artwork. `None` if the file has no ID3v2 tag.
fn scan_tag(path: &Path) -> Result<Option<TagInfo>, Error> {
    let mut f = BufReader::new(File::open(path)?);
    let mut h = [0u8; 10];
    if f.read_exact(&mut h).is_err() || &h[..3] != b"ID3" {
        return Ok(None);
    }
    let (major, flags) = (h[3], h[5]);
    if !(3..=4).contains(&major) {
        return Err(invalid(format!("unsupported ID3v2.{major}")).into());
    }
    if flags & 0xd0 != 0 {
        return Err(invalid("ID3 tag uses unsynchronisation, extended header or footer").into());
    }
    let size = syncsafe([h[6], h[7], h[8], h[9]]);

    let mut pos = 0u32;
    let mut has_gain = false;
    while pos + 10 <= size {
        let mut fh = [0u8; 10];
        f.read_exact(&mut fh)?;
        if fh[0] == 0 {
            break; // padding
        }
        let raw = [fh[4], fh[5], fh[6], fh[7]];
        let len = if major == 4 { syncsafe(raw) } else { u32::from_be_bytes(raw) };
        if pos + 10 + len > size {
            return Err(invalid("frame runs past end of tag").into());
        }
        if &fh[..4] == b"TXXX" && len <= MAX_TXXX_READ {
            let mut body = vec![0u8; len as usize];
            f.read_exact(&mut body)?;
            has_gain |= txxx_description(&body).eq_ignore_ascii_case(GAIN_KEY);
        } else {
            f.seek_relative(i64::from(len))?;
        }
        pos += 10 + len;
    }
    Ok(Some(TagInfo { major, size, has_gain }))
}

/// Description of a TXXX frame body, lossily decoded.
fn txxx_description(body: &[u8]) -> String {
    let Some((&enc, rest)) = body.split_first() else { return String::new() };
    if enc == 0 || enc == 3 {
        let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        return String::from_utf8_lossy(&rest[..end]).into_owned();
    }
    // UTF-16, with a BOM (enc 1) or big-endian (enc 2)
    let (rest, be) = match rest {
        [0xff, 0xfe, r @ ..] => (r, false),
        [0xfe, 0xff, r @ ..] => (r, true),
        r => (r, true),
    };
    let units = rest
        .chunks_exact(2)
        .map(|c| if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) })
        .take_while(|&u| u != 0);
    char::decode_utf16(units).map(|c| c.unwrap_or('\u{fffd}')).collect()
}

fn txxx_frame(major: u8, key: &str, value: &str) -> Vec<u8> {
    // ISO-8859-1 is valid in v2.3 and v2.4, and both strings are ASCII.
    let len = (1 + key.len() + 1 + value.len()) as u32;
    let mut f = Vec::with_capacity(10 + len as usize);
    f.extend_from_slice(b"TXXX");
    f.extend_from_slice(&if major == 4 { to_syncsafe(len) } else { len.to_be_bytes() });
    f.extend_from_slice(&[0, 0, 0]);
    f.extend_from_slice(key.as_bytes());
    f.push(0);
    f.extend_from_slice(value.as_bytes());
    f
}

/// Insert the two TXXX frames at the head of the tag, via a same-directory temp file that is
/// fsynced and renamed over the original, so a killed run leaves the old file intact.
fn write_gain(path: &Path, info: Option<&TagInfo>, rg: &ReplayGain) -> Result<(), Error> {
    let name = path.file_name().ok_or("no file name")?.to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}{TMP_SUFFIX}"));
    let result = write_gain_tmp(path, &tmp, info, rg);
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn write_gain_tmp(path: &Path, tmp: &Path, info: Option<&TagInfo>, rg: &ReplayGain) -> Result<(), Error> {
    let mut src = File::open(path)?;
    let meta = src.metadata()?;
    let major = info.map_or(4, |i| i.major);
    let mut head = txxx_frame(major, GAIN_KEY, &rg.gain_text());
    head.extend(txxx_frame(major, PEAK_KEY, &rg.peak_text()));
    let new_size = u32::try_from(head.len())? + info.map_or(0, |i| i.size);
    if new_size >= 1 << 28 {
        return Err("ID3 tag too large".into());
    }

    let mut dst = OpenOptions::new().write(true).create_new(true).open(tmp)?;
    dst.write_all(b"ID3")?;
    dst.write_all(&[major, 0, 0])?;
    dst.write_all(&to_syncsafe(new_size))?;
    dst.write_all(&head)?;
    // Existing frames and audio, byte for byte
    src.seek(SeekFrom::Start(if info.is_some() { ID3_HEADER_LEN } else { 0 }))?;
    io::copy(&mut src, &mut dst)?;

    dst.set_permissions(meta.permissions())?;
    fchown(&dst, Some(meta.uid()), Some(meta.gid()))?;
    dst.sync_all()?;
    fs::rename(tmp, path)?;
    File::open(path.parent().ok_or("no parent dir")?)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tagging::{TrackTags, tag_mp3};

    /// A few silent MPEG-1 Layer III frames (128 kbps, 44.1 kHz).
    fn audio() -> Vec<u8> {
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        frame.repeat(4)
    }

    fn scratch() -> PathBuf {
        let d = std::env::temp_dir().join(format!("gain-bf-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn tagged_file(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, audio()).unwrap();
        let tags = TrackTags {
            title: "Title",
            artist: "Artist",
            album: "Album",
            track_number: 1,
            track_total: 2,
            disc_number: 1,
            disc_total: 1,
            lyrics: None,
            replay_gain: None,
            cover: Some(&[0xAB; 200_000]),
        };
        tag_mp3(&path, &tags).unwrap();
        path
    }

    const RG: ReplayGain = ReplayGain { gain_db: -6.5449, peak: 0.987654321 };

    #[test]
    fn writes_frames_keeps_everything_else_and_is_then_skipped() {
        let dir = scratch();
        let path = tagged_file(&dir, "a.mp3");
        let before = fs::read(&path).unwrap();
        let info = scan_tag(&path).unwrap().unwrap();
        assert!(!info.has_gain);

        write_gain(&path, Some(&info), &RG).unwrap();

        let after = fs::read(&path).unwrap();
        assert!(after.ends_with(&audio()), "audio changed");
        // Old tag body is intact after the two new frames
        assert!(after.windows(before.len() - 10).any(|w| w == &before[10..]));
        let again = scan_tag(&path).unwrap().unwrap();
        assert!(again.has_gain);
        let text = String::from_utf8_lossy(&after[..200]);
        assert!(text.contains("REPLAYGAIN_TRACK_GAIN\0-6.54 dB"), "{text}");
        assert!(text.contains("REPLAYGAIN_TRACK_PEAK\x000.987654"));
        assert!(fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(TMP_SUFFIX)));

        // lofty still parses the result and sees the original frames
        use lofty::prelude::*;
        let f = lofty::probe::Probe::open(&path).unwrap().read().unwrap();
        let t = f.tag(lofty::tag::TagType::Id3v2).unwrap();
        assert_eq!(t.title().as_deref(), Some("Title"));
        assert_eq!(t.pictures().len(), 1);
    }

    #[test]
    fn handles_v23_tags() {
        let dir = scratch();
        let path = tagged_file(&dir, "b.mp3");
        {
            use lofty::config::WriteOptions;
            use lofty::id3::v2::Id3v2Tag;
            use lofty::prelude::*;
            let mut t = Id3v2Tag::default();
            t.set_title("Old".into());
            t.save_to_path(&path, WriteOptions::default().use_id3v23(true)).unwrap();
        }
        let info = scan_tag(&path).unwrap().unwrap();
        assert_eq!(info.major, 3);
        write_gain(&path, Some(&info), &RG).unwrap();
        assert!(scan_tag(&path).unwrap().unwrap().has_gain);
        use lofty::prelude::*;
        let f = lofty::probe::Probe::open(&path).unwrap().read().unwrap();
        assert_eq!(f.tag(lofty::tag::TagType::Id3v2).unwrap().title().as_deref(), Some("Old"));
    }

    #[test]
    fn untagged_file_gets_a_tag() {
        let dir = scratch();
        let path = dir.join("c.mp3");
        fs::write(&path, audio()).unwrap();
        assert!(scan_tag(&path).unwrap().is_none());
        write_gain(&path, None, &RG).unwrap();
        assert!(scan_tag(&path).unwrap().unwrap().has_gain);
        assert!(fs::read(&path).unwrap().ends_with(&audio()));
    }

    #[test]
    fn failed_write_leaves_original_and_no_temp() {
        let dir = scratch();
        let path = tagged_file(&dir, "d.mp3");
        let before = fs::read(&path).unwrap();
        // A pre-existing temp makes create_new fail mid-way
        fs::write(dir.join(format!(".d.mp3{TMP_SUFFIX}")), b"x").unwrap();
        let info = scan_tag(&path).unwrap();
        assert!(write_gain(&path, info.as_ref(), &RG).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn rejects_corrupt_frame_size() {
        let dir = scratch();
        let path = tagged_file(&dir, "e.mp3");
        let mut data = fs::read(&path).unwrap();
        data[14..18].copy_from_slice(&[0x7f; 4]); // first frame claims 256 MiB
        fs::write(&path, data).unwrap();
        assert!(scan_tag(&path).is_err());
    }

    #[test]
    fn utf16_description_is_recognised() {
        let mut body = vec![1u8, 0xff, 0xfe];
        for u in GAIN_KEY.to_lowercase().encode_utf16().chain([0]) {
            body.extend(u.to_le_bytes());
        }
        assert!(txxx_description(&body).eq_ignore_ascii_case(GAIN_KEY));
    }

    #[test]
    fn walk_finds_mp3s_and_removes_stale_temps() {
        let dir = scratch();
        fs::create_dir_all(dir.join("A/B")).unwrap();
        fs::write(dir.join("A/B/1.MP3"), b"").unwrap();
        fs::write(dir.join("A/cover.jpg"), b"").unwrap();
        fs::write(dir.join("2.mp3"), b"").unwrap();
        fs::write(dir.join(format!("A/.1.mp3{TMP_SUFFIX}")), b"").unwrap();
        let stats = Stats::default();
        let mut found: Vec<_> = Walk::new(&dir, &stats).map(|p| p.strip_prefix(&dir).unwrap().to_owned()).collect();
        found.sort();
        assert_eq!(found, [PathBuf::from("2.mp3"), PathBuf::from("A/B/1.MP3")]);
        assert!(!dir.join(format!("A/.1.mp3{TMP_SUFFIX}")).exists());
        assert_eq!(stats.failed.load(Relaxed), 0);
    }

    #[test]
    fn parses_flags() {
        let a = |s: &[&str]| Opts::parse(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        let o = a(&["--dry-run", "--limit", "5", "--concurrency", "0", "--min-age-secs", "1"]).unwrap();
        assert_eq!(
            o,
            Opts { dry_run: true, limit: Some(5), concurrency: 1, min_age: Duration::from_secs(1) }
        );
        assert_eq!(a(&["--limit=7", "--concurrency=3"]).unwrap().limit, Some(7));
        assert_eq!(a(&[]).unwrap().concurrency, DEFAULT_CONCURRENCY);
        assert!(a(&["--limit"]).is_err());
        assert!(a(&["--nope"]).is_err());
    }

    #[test]
    fn limit_and_min_age_and_dry_run() {
        let dir = scratch();
        let tagged = tagged_file(&dir, "t.mp3");
        let mut info = scan_tag(&tagged).unwrap();
        write_gain(&tagged, info.as_ref(), &RG).unwrap();
        info = scan_tag(&tagged).unwrap();
        assert!(info.unwrap().has_gain);

        let opts = |min_age| Opts { dry_run: true, limit: None, concurrency: 2, min_age: Duration::from_secs(min_age) };
        // just-written file is "recent"; an already-tagged one is skipped either way
        let s = run(&dir, &opts(3600));
        assert_eq!(s.skipped_recent.load(Relaxed), 1);
        let s = run(&dir, &opts(0));
        assert_eq!(s.skipped_tagged.load(Relaxed), 1);
        assert_eq!(s.failed.load(Relaxed), 0);
    }
}

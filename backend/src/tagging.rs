use lofty::config::WriteOptions;
use crate::replaygain::ReplayGain;
use lofty::id3::v2::{
    BinaryFrame, ExtendedTextFrame, FrameId, Id3v2Tag, SyncTextContentType, SynchronizedTextFrame, TimestampFormat,
    UnsynchronizedTextFrame,
};
use lofty::prelude::*;
use lofty::TextEncoding;
use std::borrow::Cow;
use std::path::Path;

const LANGUAGE: [u8; 3] = *b"eng";

pub struct TrackTags<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    pub track_number: u32,
    pub track_total: u32,
    pub disc_number: u32,
    pub disc_total: u32,
    /// (text, timestamp_ms) in time order
    pub lyrics: Option<&'a [(String, u32)]>,
    pub replay_gain: Option<ReplayGain>,
    /// JPEG data
    pub cover: Option<&'a [u8]>,
}

/// Replace the file's ID3v2 tag in one write. Frames keep this order: preamp
/// wants the text frames near the start, so lyrics and artwork go after them.
pub fn tag_mp3(path: &Path, t: &TrackTags) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut tag = Id3v2Tag::default();
    tag.set_title(t.title.to_string());
    tag.set_artist(t.artist.to_string());
    tag.set_album(t.album.to_string());
    tag.set_track(t.track_number);
    tag.set_track_total(t.track_total);
    tag.set_disk(t.disc_number);
    tag.set_disk_total(t.disc_total);

    if let Some(rg) = t.replay_gain {
        for (key, value) in [
            ("REPLAYGAIN_TRACK_GAIN", rg.gain_text()),
            ("REPLAYGAIN_TRACK_PEAK", rg.peak_text()),
        ] {
            tag.insert(ExtendedTextFrame::new(TextEncoding::UTF8, key.to_string(), value).into());
        }
    }

    if let Some(lyrics) = t.lyrics {
        // The same lyrics twice: LRC text for players that only read USLT, and SYLT
        tag.insert(
            UnsynchronizedTextFrame::new(
                TextEncoding::UTF8,
                LANGUAGE,
                String::new(),
                to_lrc(lyrics),
            )
            .into(),
        );
        let content = lyrics
            .iter()
            .map(|(text, ms)| (*ms, text.clone()))
            .collect();
        let sylt = SynchronizedTextFrame::new(
            TextEncoding::UTF8,
            LANGUAGE,
            TimestampFormat::MS,
            SyncTextContentType::Lyrics,
            None,
            content,
        );
        tag.insert(binary_frame("SYLT", sylt.as_bytes()?));
    }

    if let Some(image) = t.cover {
        let mut apic = vec![0x00]; // text encoding
        apic.extend_from_slice(b"image/jpeg\0");
        apic.push(0x03); // picture type: front cover
        apic.push(0x00); // empty description
        apic.extend_from_slice(image);
        tag.insert(binary_frame("APIC", apic));
    }

    tag.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

fn binary_frame(id: &'static str, data: Vec<u8>) -> lofty::id3::v2::Frame<'static> {
    BinaryFrame::new(FrameId::Valid(Cow::Borrowed(id)), data).into()
}

fn to_lrc(lyrics: &[(String, u32)]) -> String {
    let lines: Vec<String> = lyrics
        .iter()
        .map(|(text, ms)| {
            let cs = (ms + 5) / 10;
            format!(
                "[{:02}:{:02}.{:02}]{text}",
                cs / 6000,
                cs / 100 % 60,
                cs % 100
            )
        })
        .collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A few silent MPEG-1 Layer III frames (128 kbps, 44.1 kHz).
    fn audio() -> Vec<u8> {
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        frame.repeat(4)
    }

    fn syncsafe(b: &[u8]) -> usize {
        b.iter().fold(0, |n, &x| (n << 7) | x as usize)
    }

    /// (id, body) of each frame in the file's ID3v2.4 tag, in file order.
    fn frames(data: &[u8]) -> Vec<(String, Vec<u8>)> {
        assert_eq!(&data[..4], b"ID3\x04");
        let end = 10 + syncsafe(&data[6..10]);
        let (mut pos, mut out) = (10, Vec::new());
        while pos + 10 <= end && data[pos] != 0 {
            let size = syncsafe(&data[pos + 4..pos + 8]);
            let id = String::from_utf8(data[pos..pos + 4].to_vec()).unwrap();
            out.push((id, data[pos + 10..pos + 10 + size].to_vec()));
            pos += 10 + size;
        }
        out
    }

    /// Tag a fresh file the way the worker does, with long lyrics and a large cover.
    fn tagged() -> Vec<(String, Vec<u8>)> {
        let path = std::env::temp_dir().join(format!("gain-{}.mp3", uuid::Uuid::new_v4()));
        std::fs::write(&path, audio()).unwrap();
        let lyrics: Vec<(String, u32)> = (0..200)
            .map(|i| (format!("line number {i}"), i * 1_000 + 340))
            .collect();

        let tags = TrackTags {
            title: "Title",
            artist: "Artist",
            album: "Album",
            track_number: 3,
            track_total: 12,
            disc_number: 1,
            disc_total: 2,
            lyrics: Some(&lyrics),
            replay_gain: Some(ReplayGain { gain_db: -6.5449, peak: 0.987654321 }),
            cover: Some(&[0xAB; 100_000]),
        };
        tag_mp3(&path, &tags).unwrap();

        let data = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(data.ends_with(&audio()), "audio changed");
        frames(&data)
    }

    #[test]
    fn keeps_every_frame_with_text_first_and_artwork_last() {
        let ids: Vec<String> = tagged().into_iter().map(|(id, _)| id).collect();
        assert_eq!(
            ids,
            ["TIT2", "TPE1", "TALB", "TRCK", "TPOS", "TXXX", "TXXX", "USLT", "SYLT", "APIC"]
        );
    }

    #[test]
    fn writes_replaygain_txxx() {
        let txxx: Vec<String> = tagged()
            .into_iter()
            .filter(|(id, _)| id == "TXXX")
            .map(|(_, b)| String::from_utf8(b[1..].to_vec()).unwrap())
            .collect();
        assert_eq!(
            txxx,
            ["REPLAYGAIN_TRACK_GAIN\0-6.54 dB", "REPLAYGAIN_TRACK_PEAK\00.987654"]
        );
    }

    #[test]
    fn writes_lrc_timestamped_uslt() {
        let frames = tagged();
        let body = &frames
            .iter()
            .find(|(id, _)| id == "USLT")
            .expect("no USLT")
            .1;
        // encoding UTF-8, language, empty description
        assert_eq!(&body[..5], b"\x03eng\x00");
        let text = std::str::from_utf8(&body[5..]).unwrap();
        assert!(
            text.starts_with("[00:00.34]line number 0\n[00:01.34]line number 1\n"),
            "{text:.60}"
        );
        assert!(text.contains("\n[03:19.34]line number 199"));
    }
}

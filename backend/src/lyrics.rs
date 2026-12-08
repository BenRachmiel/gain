use regex::Regex;
use serde::Deserialize;
use std::sync::LazyLock;

const LRCLIB_API: &str = "https://lrclib.net/api";
/// Largest length difference at which a result still counts as the same recording.
const MAX_DURATION_DIFF_S: f64 = 2.0;

static LRC_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\[(\d+):(\d+(?:\.\d+)?)\]").unwrap());

#[derive(Deserialize)]
struct LrclibResult {
    duration: Option<f64>,
    #[serde(rename = "syncedLyrics")]
    synced_lyrics: Option<String>,
}

/// Parse LRC text into (text, timestamp_ms) pairs for SYLT embedding.
/// A line may carry several timestamps, one per time it is sung.
fn parse_lrc(lrc: &str) -> Vec<(String, u32)> {
    let mut lines = Vec::new();
    for mut rest in lrc.lines() {
        let mut stamps = Vec::new();
        while let Some(caps) = LRC_TAG.captures(rest) {
            if let (Ok(mins), Ok(secs)) = (caps[1].parse::<f64>(), caps[2].parse::<f64>()) {
                stamps.push((mins * 60_000.0 + secs * 1_000.0).round() as u32);
            }
            rest = &rest[caps[0].len()..];
        }
        lines.extend(stamps.into_iter().map(|ms| (rest.trim().to_string(), ms)));
    }
    lines.sort_by_key(|(_, ms)| *ms);
    lines
}

/// Choose the synced lyrics whose length is closest to the track's.
/// With an unknown track length (0), take the first synced result.
fn pick(results: &[LrclibResult], duration_s: u64) -> Option<&str> {
    let mut synced = results.iter().filter_map(|r| {
        let lrc = r.synced_lyrics.as_deref().filter(|l| !l.is_empty())?;
        Some((r.duration, lrc))
    });
    if duration_s == 0 {
        return synced.next().map(|(_, lrc)| lrc);
    }
    synced
        .filter_map(|(d, lrc)| Some(((d? - duration_s as f64).abs(), lrc)))
        .filter(|(diff, _)| *diff <= MAX_DURATION_DIFF_S)
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, lrc)| lrc)
}

/// Fetch synced lyrics from lrclib.net. Returns parsed SYLT list or None.
pub async fn fetch_lyrics(
    title: &str,
    artist: &str,
    album: &str,
    duration_s: u64,
) -> Option<Vec<(String, u32)>> {
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{LRCLIB_API}/search"))
        .query(&[
            ("track_name", title),
            ("artist_name", artist),
            ("album_name", album),
        ])
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .ok()?;

    if !resp.status().is_success() {
        tracing::debug!("lrclib search {title:?} → HTTP {}", resp.status());
        return None;
    }

    let results: Vec<LrclibResult> = resp.json().await.ok()?;
    if let Some(lrc) = pick(&results, duration_s) {
        tracing::debug!("lrclib found synced lyrics for {title:?}");
        return Some(parse_lrc(lrc));
    }

    tracing::debug!("lrclib: no synced lyrics for {title:?}");
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(duration: f64, lrc: &str) -> LrclibResult {
        LrclibResult { duration: Some(duration), synced_lyrics: Some(lrc.into()) }
    }

    #[test]
    fn picks_closest_duration_not_first_result() {
        let results = [result(260.0, "live"), result(201.0, "near"), result(200.0, "exact")];
        assert_eq!(pick(&results, 200), Some("exact"));
    }

    #[test]
    fn rejects_results_for_other_versions() {
        assert_eq!(pick(&[result(260.0, "live")], 200), None);
    }

    #[test]
    fn takes_first_result_when_duration_unknown() {
        assert_eq!(pick(&[result(260.0, "a"), result(200.0, "b")], 0), Some("a"));
    }

    #[test]
    fn expands_repeated_timestamps_in_time_order() {
        let lines = parse_lrc("[00:10.00][01:10.00] chorus\n[00:20.50]verse\n[ar:someone]");
        assert_eq!(
            lines,
            [("chorus".into(), 10_000), ("verse".into(), 20_500), ("chorus".into(), 70_000)]
        );
    }
}

use ebur128::{EbuR128, Mode};
use ffmpeg_the_third::format::{sample::Type, Sample};

/// ReplayGain 2.0 reference loudness.
const REFERENCE_LUFS: f64 = -18.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReplayGain {
    pub gain_db: f64,
    /// Linear sample peak, 1.0 = full scale.
    pub peak: f64,
}

impl ReplayGain {
    /// `-6.54 dB`
    pub fn gain_text(&self) -> String {
        format!("{:.2} dB", self.gain_db)
    }

    /// `0.987654`
    pub fn peak_text(&self) -> String {
        format!("{:.6}", self.peak)
    }
}

/// Corrupt packets skipped before a file counts as unreadable. Rips often carry a few bad
/// frames; ffmpeg's CLI drops them the same way, and a handful of 26 ms frames cannot move
/// integrated loudness.
const MAX_BAD_PACKETS: usize = 32;

/// Stream-decode a file into the meter. Only one packet and one frame are alive at a time.
/// `None` if the file is silent or too short to measure.
///
/// `audio_offset` is where the ID3v2 tag ends. libav loads embedded artwork whole, so the
/// tag is skipped with the `subfile` protocol to keep memory independent of cover size.
pub fn measure_file(path: &std::path::Path, audio_offset: u64) -> Result<Option<ReplayGain>, Box<dyn std::error::Error + Send + Sync>> {
    use ffmpeg_the_third as ffmpeg;
    ffmpeg::init()?;

    let url = format!("subfile,,start,{audio_offset},end,0,,:{}", path.display());
    let mut ictx = ffmpeg::format::input(&url)?;
    let stream = ictx.streams().best(ffmpeg::media::Type::Audio).ok_or("no audio stream")?;
    let index = stream.index();
    let mut decoder = ffmpeg::codec::Context::from_parameters(stream.parameters())?.decoder().audio()?;
    let mut meter = Meter::new(decoder.ch_layout().channels() as u32, decoder.rate())?;
    let mut frame = ffmpeg::frame::Audio::empty();
    let mut bad_packets = 0;

    for packet in ictx.packets() {
        let (stream, packet) = packet?;
        if stream.index() != index {
            continue;
        }
        match decoder.send_packet(&packet) {
            Err(ffmpeg::Error::InvalidData) if bad_packets < MAX_BAD_PACKETS => bad_packets += 1,
            r => r?,
        }
        while decoder.receive_frame(&mut frame).is_ok() {
            meter.push(&frame)?;
        }
    }
    decoder.send_eof()?;
    while decoder.receive_frame(&mut frame).is_ok() {
        meter.push(&frame)?;
    }
    Ok(meter.finish()?)
}

/// Measures integrated loudness and sample peak over planar frames fed during transcode.
pub struct Meter(EbuR128);

impl Meter {
    pub fn new(channels: u32, rate: u32) -> Result<Self, ebur128::Error> {
        EbuR128::new(channels, rate, Mode::I | Mode::SAMPLE_PEAK).map(Self)
    }

    pub fn push(&mut self, frame: &ffmpeg_the_third::frame::Audio) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if frame.samples() == 0 {
            return Ok(());
        }
        let ch = frame.ch_layout().channels() as usize;
        match frame.format() {
            Sample::I16(Type::Planar) => {
                let p: Vec<&[i16]> = (0..ch).map(|i| frame.plane::<i16>(i)).collect();
                self.0.add_frames_planar_i16(&p)?;
            }
            Sample::I32(Type::Planar) => {
                let p: Vec<&[i32]> = (0..ch).map(|i| frame.plane::<i32>(i)).collect();
                self.0.add_frames_planar_i32(&p)?;
            }
            Sample::F32(Type::Planar) => {
                let p: Vec<&[f32]> = (0..ch).map(|i| frame.plane::<f32>(i)).collect();
                self.0.add_frames_planar_f32(&p)?;
            }
            f => return Err(format!("unsupported sample format for loudness: {f:?}").into()),
        }
        Ok(())
    }

    /// None for silence or tracks too short to measure (loudness is -inf).
    pub fn finish(&self) -> Result<Option<ReplayGain>, ebur128::Error> {
        let lufs = self.0.loudness_global()?;
        if !lufs.is_finite() {
            return Ok(None);
        }
        let peak = (0..self.0.channels())
            .map(|c| self.0.sample_peak(c))
            .try_fold(0f64, |m, p| p.map(|p| m.max(p)))?;
        Ok(Some(ReplayGain { gain_db: REFERENCE_LUFS - lufs, peak }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_per_contract() {
        let rg = ReplayGain { gain_db: -6.5449, peak: 0.987654321 };
        assert_eq!(rg.gain_text(), "-6.54 dB");
        assert_eq!(rg.peak_text(), "0.987654");
        let rg = ReplayGain { gain_db: 3.0, peak: 1.0 };
        assert_eq!(rg.gain_text(), "3.00 dB");
        assert_eq!(rg.peak_text(), "1.000000");
    }

    fn sine(amp: f32, secs: usize) -> Vec<f32> {
        (0..48_000 * secs)
            .map(|i| amp * (2.0 * std::f32::consts::PI * 997.0 * i as f32 / 48_000.0).sin())
            .collect()
    }

    fn measure(samples: &[f32]) -> Option<ReplayGain> {
        let mut m = Meter(EbuR128::new(1, 48_000, Mode::I | Mode::SAMPLE_PEAK).unwrap());
        m.0.add_frames_planar_f32(&[samples]).unwrap();
        m.finish().unwrap()
    }

    #[test]
    fn louder_track_gets_lower_gain_and_peak_is_amplitude() {
        let quiet = measure(&sine(0.1, 5)).unwrap();
        let loud = measure(&sine(0.5, 5)).unwrap();
        // 5x amplitude is ~14 dB
        assert!((quiet.gain_db - loud.gain_db - 13.98).abs() < 0.05);
        assert!((loud.peak - 0.5).abs() < 0.001);
    }

    #[test]
    fn silence_has_no_gain() {
        assert_eq!(measure(&vec![0.0; 48_000 * 2]), None);
    }

    fn testdata(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata").join(name)
    }

    // Same 4 s sine as clean.mp3, with one frame header corrupted ("Header missing" in libav)
    #[test]
    fn skips_a_corrupt_packet_and_measures_the_rest() {
        let clean = measure_file(&testdata("clean.mp3"), 0).unwrap().unwrap();
        let bad = measure_file(&testdata("one-bad-packet.mp3"), 0).unwrap().unwrap();
        assert!((clean.gain_db - bad.gain_db).abs() < 0.1, "{} vs {}", clean.gain_db, bad.gain_db);
    }

    #[test]
    fn a_missing_file_is_an_error() {
        assert!(measure_file(&testdata("nope.mp3"), 0).is_err());
    }
}

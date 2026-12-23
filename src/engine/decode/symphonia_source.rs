//! Nguồn PCM qua symphonia: FLAC, MP3, AAC/ALAC (MP4), WAV, OGG Vorbis.

use std::fs::File;
use std::io;
use std::path::Path;

use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::{Error as SymError, SeekErrorKind};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase, Timestamp};

use super::{Block, DecodeError, ReadStatus, Source, StreamInfo, StreamKind};

/// Quá số gói hỏng liên tiếp này thì coi cả file là hỏng.
const MAX_CONSECUTIVE_BAD_PACKETS: u32 = 100;

/// Đếm gói hỏng liên tiếp, để không lặp mãi trên file rác.
#[derive(Debug, Default)]
struct BadPacketCounter {
    count: u32,
}

impl BadPacketCounter {
    fn hit(&mut self, what: &str) -> Result<(), DecodeError> {
        self.count += 1;
        if self.count > MAX_CONSECUTIVE_BAD_PACKETS {
            Err(DecodeError::Corrupt(format!(
                "quá {MAX_CONSECUTIVE_BAD_PACKETS} gói hỏng liên tiếp ({what})"
            )))
        } else {
            Ok(())
        }
    }

    fn reset(&mut self) {
        self.count = 0;
    }
}

pub struct SymphoniaSource {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    info: StreamInfo,
    /// Số frame còn phải bỏ sau một lần seek chính xác (gói bắt đầu trước điểm cần tới).
    skip_frames: u64,
    bad: BadPacketCounter,
    ended: bool,
}

fn map_err(e: SymError) -> DecodeError {
    match e {
        SymError::IoError(e) => DecodeError::Io(e),
        SymError::Unsupported(s) => DecodeError::Unsupported(s.to_string()),
        other => DecodeError::Corrupt(other.to_string()),
    }
}

fn is_eof(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::UnexpectedEof
}

/// Đổi timestamp theo timebase của track sang frame (kẹp về 0 nếu âm).
fn ts_to_frames(ts: Timestamp, time_base: Option<TimeBase>, rate: u32) -> u64 {
    let ts = ts.get().max(0) as u128;
    match time_base {
        None => ts as u64,
        Some(tb) => {
            let num = ts * u128::from(tb.numer.get()) * u128::from(rate);
            (num / u128::from(tb.denom.get())) as u64
        }
    }
}

/// Thời điểm (làm tròn lên tới nano giây) của `frame`, để đổi ngược sang timestamp không hụt 1 frame.
fn frame_to_time(frame: u64, rate: u32) -> Option<Time> {
    let rate = u128::from(rate.max(1));
    let nanos = (u128::from(frame) * 1_000_000_000).div_ceil(rate);
    Time::try_from_nanos_u128(nanos)
}

impl SymphoniaSource {
    pub fn open(path: &Path) -> Result<Self, DecodeError> {
        let file = File::open(path)?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(map_err)?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| DecodeError::Unsupported("không có track âm thanh".into()))?;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| DecodeError::Unsupported("thiếu thông số codec".into()))?;
        let sample_rate = params
            .sample_rate
            .filter(|&r| r > 0)
            .ok_or_else(|| DecodeError::Unsupported("không rõ tần số mẫu".into()))?;
        let channels = params
            .channels
            .as_ref()
            .map(|c| c.count())
            .filter(|&c| c > 0 && c <= usize::from(u16::MAX))
            .ok_or_else(|| DecodeError::Unsupported("không rõ số kênh".into()))?
            as u16;
        let bits_per_sample = params.bits_per_sample.and_then(|b| u16::try_from(b).ok());
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())
            .map_err(map_err)?;

        let track_id = track.id;
        let time_base = track.time_base;
        let total_frames = track.num_frames;
        let info = StreamInfo {
            kind: StreamKind::Pcm,
            sample_rate,
            channels,
            bits_per_sample,
            total_frames,
            codec: decoder.codec_info().short_name.to_string(),
            dsd_rate: None,
        };

        Ok(Self {
            format,
            decoder,
            track_id,
            time_base,
            info,
            skip_frames: 0,
            bad: BadPacketCounter::default(),
            ended: false,
        })
    }

    fn finish(&mut self) -> Result<ReadStatus, DecodeError> {
        self.ended = true;
        Ok(ReadStatus::EndOfStream)
    }
}

impl Source for SymphoniaSource {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Block) -> Result<ReadStatus, DecodeError> {
        let buf = out.pcm_mut();
        buf.clear();
        if self.ended {
            return Ok(ReadStatus::EndOfStream);
        }
        let ch = usize::from(self.info.channels);
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return self.finish(),
                // File cắt cụt: phát hết phần còn đọc được rồi dừng như bình thường.
                Err(SymError::IoError(e)) if is_eof(&e) => return self.finish(),
                // Luồng OGG nối tiếp đổi track: coi là hết bài.
                Err(SymError::ResetRequired) => return self.finish(),
                Err(SymError::DecodeError(msg)) => {
                    self.bad.hit(msg)?;
                    continue;
                }
                Err(e) => return Err(map_err(e)),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(audio) => {
                    let spec = audio.spec();
                    if spec.channels().count() != ch || spec.rate() != self.info.sample_rate {
                        return Err(DecodeError::Corrupt("định dạng thay đổi giữa bài".into()));
                    }
                    audio.copy_to_vec_interleaved(buf);
                }
                Err(SymError::DecodeError(msg)) => {
                    self.bad.hit(msg)?;
                    continue;
                }
                Err(SymError::IoError(_)) => {
                    self.bad.hit("gói thiếu dữ liệu")?;
                    continue;
                }
                Err(e) => return Err(map_err(e)),
            }
            self.bad.reset();

            if self.skip_frames > 0 {
                let frames = (buf.len() / ch) as u64;
                let n = self.skip_frames.min(frames);
                buf.drain(..n as usize * ch);
                self.skip_frames -= n;
            }
            if !buf.is_empty() {
                return Ok(ReadStatus::Data);
            }
        }
    }

    fn seek(&mut self, frame: u64) -> Result<u64, DecodeError> {
        let rate = self.info.sample_rate;
        let frame = match self.info.total_frames {
            Some(total) if frame >= total => {
                self.skip_frames = 0;
                self.ended = true;
                return Ok(total);
            }
            _ => frame,
        };
        let to = match self.time_base {
            Some(tb) if tb.numer.get() == 1 && tb.denom.get() == rate => SeekTo::Timestamp {
                ts: Timestamp::new(frame as i64),
                track_id: self.track_id,
            },
            _ => SeekTo::Time {
                time: frame_to_time(frame, rate)
                    .ok_or_else(|| DecodeError::Corrupt("vị trí seek quá lớn".into()))?,
                track_id: Some(self.track_id),
            },
        };
        match self.format.seek(SeekMode::Accurate, to) {
            Ok(seeked) => {
                self.decoder.reset();
                self.bad.reset();
                self.ended = false;
                let required = ts_to_frames(seeked.required_ts, self.time_base, rate);
                let actual = ts_to_frames(seeked.actual_ts, self.time_base, rate);
                self.skip_frames = required.saturating_sub(actual);
                Ok(required.max(actual))
            }
            Err(SymError::SeekError(SeekErrorKind::OutOfRange)) => {
                self.skip_frames = 0;
                self.ended = true;
                Ok(self.info.total_frames.unwrap_or(frame))
            }
            Err(e) => Err(map_err(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::testutil::write_wav;
    use super::*;
    use crate::engine::convert;

    fn read_all(src: &mut dyn Source) -> Vec<f32> {
        let mut out = Block::default();
        let mut all = Vec::new();
        while src.read(&mut out).expect("read") == ReadStatus::Data {
            match &out {
                Block::Pcm(v) => all.extend_from_slice(v),
                Block::Dsd(_) => panic!("nguồn PCM trả DSD"),
            }
        }
        all
    }

    #[test]
    fn wav16_stereo_info_and_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("a.wav");
        let samples: Vec<i32> = vec![0, 1, -1, 16384, -32768, 32767, 100, -100];
        write_wav(&p, 44_100, 2, 16, &samples, None, &[]);

        let mut src = SymphoniaSource::open(&p).expect("open");
        let info = src.info().clone();
        assert_eq!(info.kind, StreamKind::Pcm);
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.channels, 2);
        assert_eq!(info.bits_per_sample, Some(16));
        assert_eq!(info.total_frames, Some(4));

        let got = read_all(&mut src);
        let want: Vec<f32> = samples
            .iter()
            .map(|&s| convert::i16_to_f32(s as i16))
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn wav24_round_trips_bit_exact() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("a.wav");
        let samples: Vec<i32> = vec![0, 1, -1, 8_388_607, -8_388_608, 123_456, -654_321, 42];
        write_wav(&p, 96_000, 2, 24, &samples, None, &[]);

        let mut src = SymphoniaSource::open(&p).expect("open");
        assert_eq!(src.info().bits_per_sample, Some(24));
        let back: Vec<i32> = read_all(&mut src)
            .into_iter()
            .map(convert::f32_to_i24)
            .collect();
        assert_eq!(back, samples);
    }

    #[test]
    fn truncated_wav_plays_what_exists_then_ends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("cut.wav");
        let frames = 3000usize;
        let samples: Vec<i32> = (0..frames * 2).map(|i| (i % 1000) as i32).collect();
        // Header khai 10000 frame, thực có 3000 frame và 3 byte lẻ của frame dở.
        write_wav(&p, 44_100, 2, 16, &samples, Some(10_000), &[1, 2, 3]);

        let mut src = SymphoniaSource::open(&p).expect("open");
        assert_eq!(src.info().total_frames, Some(10_000));
        let got = read_all(&mut src);
        assert_eq!(got.len() % 2, 0, "chỉ trả frame trọn vẹn");
        assert_eq!(got.len(), frames * 2, "đọc hết phần có thật");
        let want: Vec<f32> = samples[..got.len()]
            .iter()
            .map(|&s| convert::i16_to_f32(s as i16))
            .collect();
        assert_eq!(got, want);
        // Đọc tiếp sau khi hết vẫn an toàn.
        let mut out = Block::default();
        assert_eq!(src.read(&mut out).expect("read"), ReadStatus::EndOfStream);
        assert!(out.is_empty());
    }

    #[test]
    fn garbage_and_empty_files_fail_to_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let junk = dir.path().join("junk.flac");
        fs::write(
            &junk,
            b"day khong phai la file nhac, chi la rac rac rac".repeat(50),
        )
        .expect("write");
        assert!(SymphoniaSource::open(&junk).is_err());

        let empty = dir.path().join("empty.mp3");
        fs::write(&empty, b"").expect("write");
        assert!(SymphoniaSource::open(&empty).is_err());

        let missing = dir.path().join("khong_co.wav");
        assert!(matches!(
            SymphoniaSource::open(&missing),
            Err(DecodeError::Io(_))
        ));
    }

    #[test]
    fn header_only_wav_is_empty_not_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("hdr.wav");
        write_wav(&p, 44_100, 2, 16, &[], Some(5000), &[]);
        if let Ok(mut src) = SymphoniaSource::open(&p) {
            assert!(read_all(&mut src).is_empty());
        }
    }

    #[test]
    fn seek_lands_on_exact_frame() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("ramp.wav");
        let samples: Vec<i32> = (0..20_000).map(|i| i - 10_000).collect();
        write_wav(&p, 48_000, 1, 16, &samples, None, &[]);

        let mut src = SymphoniaSource::open(&p).expect("open");
        for target in [12_345u64, 0, 19_999, 7] {
            assert_eq!(src.seek(target).expect("seek"), target);
            let mut out = Block::default();
            assert_eq!(src.read(&mut out).expect("read"), ReadStatus::Data);
            let Block::Pcm(v) = &out else {
                panic!("không phải PCM")
            };
            assert_eq!(v[0], convert::i16_to_f32((target as i32 - 10_000) as i16));
        }
    }

    #[test]
    fn seek_past_end_then_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("short.wav");
        let samples: Vec<i32> = (0..1000).collect();
        write_wav(&p, 44_100, 1, 16, &samples, None, &[]);

        let mut src = SymphoniaSource::open(&p).expect("open");
        assert_eq!(src.seek(5_000).expect("seek"), 1000);
        let mut out = Block::default();
        assert_eq!(src.read(&mut out).expect("read"), ReadStatus::EndOfStream);
        assert_eq!(src.seek(0).expect("seek"), 0);
        assert_eq!(read_all(&mut src).len(), 1000);
    }

    #[test]
    fn read_switches_block_variant_to_pcm() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("a.wav");
        write_wav(&p, 44_100, 1, 16, &[1, 2, 3], None, &[]);
        let mut src = SymphoniaSource::open(&p).expect("open");
        let mut out = Block::Dsd(vec![0x69; 16]);
        assert_eq!(src.read(&mut out).expect("read"), ReadStatus::Data);
        assert!(matches!(&out, Block::Pcm(v) if v.len() == 3));
    }

    #[test]
    fn bad_packet_counter_gives_up_after_limit() {
        let mut c = BadPacketCounter::default();
        for _ in 0..MAX_CONSECUTIVE_BAD_PACKETS {
            assert!(c.hit("x").is_ok());
        }
        assert!(matches!(c.hit("x"), Err(DecodeError::Corrupt(_))));
        c.reset();
        assert!(c.hit("x").is_ok());
    }

    #[test]
    fn timestamp_frame_conversion() {
        let tb_rate = TimeBase::try_from_recip(44_100);
        assert_eq!(ts_to_frames(Timestamp::new(441), tb_rate, 44_100), 441);
        // Timebase 1/1000 (ms) ở 48 kHz.
        let tb_ms = TimeBase::try_new(1, 1000);
        assert_eq!(ts_to_frames(Timestamp::new(1500), tb_ms, 48_000), 72_000);
        assert_eq!(ts_to_frames(Timestamp::new(-5), tb_rate, 44_100), 0);
        assert_eq!(ts_to_frames(Timestamp::new(9), None, 44_100), 9);
        // frame -> time -> timestamp không hụt frame.
        for f in [0u64, 1, 12_345, 44_099, 1_000_000_007] {
            let t = frame_to_time(f, 44_100).expect("time");
            let tb = TimeBase::try_from_recip(44_100).expect("tb");
            let ts = tb.calc_timestamp(t).expect("ts");
            assert_eq!(ts.get() as u64, f);
        }
    }
}

//! Tạo các file thử nối bài: một sin liên tục mức nhỏ, bản liền và bản cắt đôi. Dùng cho
//! `examples/gapless_gen.rs` và test. Không phát tiếng, không ghi đè file có sẵn.

use std::f64::consts::TAU;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::dsd_tone::SigmaDelta;

const LEVEL_DB: f64 = -30.0;
const TONE_HZ: f64 = 440.0;
/// Chỉ ở đầu và cuối bản liền, để tiếng "tách" nếu có chỉ có thể đến từ chỗ nối.
const FADE_SECS: f64 = 0.05;
const CHANNELS: usize = 2;
const WAV_RATE: u32 = 44_100;
const DSD_RATE: u32 = 2_822_400;
/// Số byte mỗi kênh trong một khối DSF, theo chuẩn.
const DSF_BLOCK: usize = 4096;

/// Một sin: bản liền, và hai nửa của chính nó.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pair {
    pub whole: PathBuf,
    pub first: PathBuf,
    pub second: PathBuf,
}

impl Pair {
    fn new(dir: &Path, name: &str, ext: &str) -> Self {
        let file = |part: &str| dir.join(format!("{name}-{part}.{ext}"));
        Self {
            whole: file("lien"),
            first: file("nua-1"),
            second: file("nua-2"),
        }
    }
    fn all(&self) -> [&PathBuf; 3] {
        [&self.whole, &self.first, &self.second]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GaplessFiles {
    pub wav: Pair,
    pub dsf: Pair,
}

/// Tạo 6 file trong `dir`, mỗi nửa dài khoảng `half_secs` giây. Có sẵn file nào trùng tên thì báo
/// lỗi và không ghi gì.
pub fn write_all(dir: &Path, half_secs: f64) -> io::Result<GaplessFiles> {
    fs::create_dir_all(dir)?;
    let files = GaplessFiles {
        wav: Pair::new(dir, "sin-44k1-24bit", "wav"),
        dsf: Pair::new(dir, "sin-dsd64", "dsf"),
    };
    for p in files.wav.all().into_iter().chain(files.dsf.all()) {
        if p.symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("đã có {}, không ghi đè", p.display()),
            ));
        }
    }

    let cut = peak_near(WAV_RATE, half_secs);
    let pcm: Vec<i32> = tone(WAV_RATE, 2 * cut)
        .map(|x| (x * 8_388_607.0).round() as i32)
        .collect();
    let (a, b) = pcm.split_at(cut);
    for (path, part) in files.wav.all().into_iter().zip([&pcm[..], a, b]) {
        create(path, &wav_bytes(part))?;
    }

    // Lẻ bit: không chia hết cho 8, cho 16 bit của một frame DoP, và cho khối 4096 byte.
    let cut = peak_near(DSD_RATE, half_secs) / 16 * 16 + 5;
    let mut modulator = SigmaDelta::default();
    let bits: Vec<bool> = tone(DSD_RATE, 2 * cut + 1)
        .map(|x| modulator.push(x))
        .collect();
    let (a, b) = bits.split_at(cut);
    for (path, part) in files.dsf.all().into_iter().zip([&bits[..], a, b]) {
        create(path, &dsf_bytes(part))?;
    }
    Ok(files)
}

/// Mẫu gần `secs` giây nhất mà sin ở đỉnh: hở hay lệch ở đó nghe rõ nhất.
fn peak_near(rate: u32, secs: f64) -> usize {
    let cycles = (secs * TONE_HZ).floor() + 0.25;
    (cycles / TONE_HZ * f64::from(rate)).round() as usize
}

fn tone(rate: u32, len: usize) -> impl Iterator<Item = f64> {
    let rate = f64::from(rate);
    let amp = 10f64.powf(LEVEL_DB / 20.0);
    (0..len).map(move |i| {
        let edge = i.min(len - i) as f64 / rate;
        amp * (edge / FADE_SECS).min(1.0) * (TAU * TONE_HZ * i as f64 / rate).sin()
    })
}

fn create(path: &Path, bytes: &[u8]) -> io::Result<()> {
    File::create_new(path)?.write_all(bytes)
}

fn wav_bytes(samples: &[i32]) -> Vec<u8> {
    let align = CHANNELS as u32 * 3;
    let data_len = samples.len() as u32 * align;
    let mut f = Vec::with_capacity(44 + data_len as usize);
    f.extend(b"RIFF");
    f.extend((36 + data_len).to_le_bytes());
    f.extend(b"WAVEfmt ");
    f.extend(16u32.to_le_bytes());
    f.extend(1u16.to_le_bytes()); // PCM
    f.extend((CHANNELS as u16).to_le_bytes());
    f.extend(WAV_RATE.to_le_bytes());
    f.extend((WAV_RATE * align).to_le_bytes());
    f.extend((align as u16).to_le_bytes());
    f.extend(24u16.to_le_bytes());
    f.extend(b"data");
    f.extend(data_len.to_le_bytes());
    for s in samples {
        for _ in 0..CHANNELS {
            f.extend(&s.to_le_bytes()[..3]);
        }
    }
    f
}

fn dsf_bytes(bits: &[bool]) -> Vec<u8> {
    let blocks = bits.len().div_ceil(DSF_BLOCK * 8);
    let data_len = (blocks * DSF_BLOCK * CHANNELS) as u64;
    let ch = CHANNELS as u32;
    let mut f = Vec::with_capacity(92 + data_len as usize);
    f.extend(b"DSD ");
    f.extend(28u64.to_le_bytes());
    f.extend((92 + data_len).to_le_bytes());
    f.extend(0u64.to_le_bytes()); // không có thẻ ID3
    f.extend(b"fmt ");
    f.extend(52u64.to_le_bytes());
    // Phiên bản, DSD thô, kiểu kênh (2 = stereo), số kênh, tốc độ, 1 = bit LSB trước.
    for v in [1, 0, ch, ch, DSD_RATE, 1] {
        f.extend(u32::to_le_bytes(v));
    }
    f.extend((bits.len() as u64).to_le_bytes());
    f.extend((DSF_BLOCK as u32).to_le_bytes());
    f.extend(0u32.to_le_bytes());
    f.extend(b"data");
    f.extend((12 + data_len).to_le_bytes());
    for block in bits.chunks(DSF_BLOCK * 8) {
        let mut bytes: Vec<u8> = block
            .chunks(8)
            .map(|c| c.iter().rev().fold(0, |b, &bit| b << 1 | u8::from(bit)))
            .collect();
        bytes.resize(DSF_BLOCK, 0);
        for _ in 0..CHANNELS {
            f.extend(&bytes);
        }
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::decode::testutil::read_all_dsd;
    use crate::engine::decode::{self, Block, DsfSource, ReadStatus, Source};

    fn pcm(path: &Path) -> Vec<f32> {
        let mut s = decode::open(path).expect("mở được");
        let (mut out, mut all) = (Block::default(), Vec::new());
        while s.read(&mut out).expect("read") == ReadStatus::Data {
            if let Block::Pcm(v) = &out {
                all.extend_from_slice(v);
            }
        }
        all
    }

    #[test]
    fn halves_make_up_the_whole_and_cut_is_audible() {
        let dir = tempfile::tempdir().expect("tempdir");
        let f = write_all(dir.path(), 0.3).expect("ghi được");
        let whole = pcm(&f.wav.whole);
        let (a, b) = (pcm(&f.wav.first), pcm(&f.wav.second));
        assert_eq!([a.clone(), b.clone()].concat(), whole);
        let peak = whole.iter().fold(0f32, |m, x| m.max(x.abs()));
        assert!((20.0 * peak.log10() + 30.0).abs() < 0.1, "mức {peak}");
        // Chỗ cắt nằm ở đỉnh sin, không phải ở 0.
        assert!(b[0].abs() > peak * 0.99 && a[a.len() - 1].abs() > peak * 0.99);

        let bits = |p: &Path| {
            let mut s = DsfSource::open(p).expect("dsf");
            let n = s.info().total_frames.expect("biết độ dài") as usize;
            let left: Vec<u8> = read_all_dsd(&mut s).into_iter().step_by(2).collect();
            let bit = |i: usize| left[i / 8] >> (7 - i % 8) & 1;
            (0..n).map(bit).collect::<Vec<_>>()
        };
        let (a, b) = (bits(&f.dsf.first), bits(&f.dsf.second));
        for n in [a.len(), b.len()] {
            assert!(n % 8 != 0 && n % 16 != 0 && n % (DSF_BLOCK * 8) != 0, "{n}");
        }
        assert_eq!([a, b].concat(), bits(&f.dsf.whole));
    }

    #[test]
    fn never_overwrites() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mine = dir.path().join("sin-dsd64-nua-2.dsf");
        fs::write(&mine, b"cua toi").expect("ghi");
        let e = write_all(dir.path(), 0.1).expect_err("phải từ chối");
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&mine).expect("đọc"), b"cua toi");
        let n = fs::read_dir(dir.path()).expect("đọc").count();
        assert_eq!(n, 1, "chưa ghi file nào");
    }
}

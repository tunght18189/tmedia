//! Test player với nguồn và output giả. Mỗi test có giới hạn thời gian.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::fakes::{self, FakeCtl, RATE};
use super::*;

/// Chạy `f` trong luồng riêng; quá `secs` giây thì test hỏng (thay vì treo cả bộ test).
fn with_timeout(secs: u64, f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    let h = thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(()) => {
            let _ = h.join();
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(e) = h.join() {
                std::panic::resume_unwind(e);
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("test treo quá {secs} s"),
    }
}

fn wait_for(p: &Player, what: &str, cond: impl Fn(&PlayerStatus) -> bool) -> PlayerStatus {
    let t = Instant::now();
    loop {
        let s = p.status();
        if cond(&s) {
            return s;
        }
        if t.elapsed() > Duration::from_secs(5) {
            panic!("chờ '{what}' quá 5 s; trạng thái: {s:?}");
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn new_player() -> (Player, Arc<FakeCtl>) {
    let ctl = Arc::new(FakeCtl::default());
    let p = Player::new(fakes::backends(&ctl), 1.0, None, OutputConfig::default());
    (p, ctl)
}

fn open(p: &Player, name: &str, autoplay: bool) {
    p.send(Command::Open {
        path: name.into(),
        autoplay,
    });
}

fn set_output(device: Option<&str>, exclusive: bool) -> Command {
    Command::SetOutput {
        device_id: device.map(Into::into),
        config: OutputConfig {
            exclusive,
            dop_max: None,
        },
    }
}

fn set_dop(device: Option<&str>, dop_max: Option<u32>) -> Command {
    Command::SetOutput {
        device_id: device.map(Into::into),
        config: OutputConfig {
            exclusive: true,
            dop_max,
        },
    }
}

fn secs(f: u64) -> f64 {
    f as f64 / f64::from(RATE)
}

/// Chờ vị trí đứng yên (ramp xuống sau pause đã xong), trả vị trí đó.
fn settled(p: &Player) -> u64 {
    let t = Instant::now();
    let mut last = p.status().position_frames;
    loop {
        thread::sleep(Duration::from_millis(40));
        let now = p.status().position_frames;
        if now == last {
            return now;
        }
        if t.elapsed() > Duration::from_secs(5) {
            panic!("vị trí không đứng yên khi pause");
        }
        last = now;
    }
}

fn playing_past(p: &Player, frames: u64) -> PlayerStatus {
    wait_for(p, "đang phát", |s| {
        s.state == PlayState::Playing && s.position_frames > frames
    })
}

#[test]
fn plays_short_track_to_end() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        open(&p, "short.flac", true);
        let s = wait_for(&p, "dừng sau khi hết bài", |s| {
            s.path.is_some() && s.state == PlayState::Stopped
        });
        assert_eq!(s.error, None);
        assert_eq!(s.position_frames, 0, "hết bài thì về đầu");
        assert_eq!(s.underruns, 0);
        drop(p);
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn position_advances_and_pause_freezes_it() {
    with_timeout(10, || {
        let (p, _ctl) = new_player();
        open(&p, "a.flac", true);
        playing_past(&p, u64::from(RATE) / 2);
        p.send(Command::Pause);
        let s1 = wait_for(&p, "pause", |s| s.state == PlayState::Paused);
        let pos = settled(&p);
        // Ramp xuống chỉ vài trăm frame sau khi đổi trạng thái.
        assert!(pos - s1.position_frames < 2000);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(p.status().position_frames, pos);
        p.send(Command::Play);
        playing_past(&p, pos + 1000);
    });
}

#[test]
fn seek_lands_on_target_while_playing_and_paused() {
    with_timeout(10, || {
        let (p, _ctl) = new_player();
        open(&p, "a.flac", true);
        playing_past(&p, 1000);
        p.send(Command::Seek(30.0));
        playing_past(&p, 30 * u64::from(RATE));
        p.send(Command::Pause);
        wait_for(&p, "pause", |s| s.state == PlayState::Paused);
        p.send(Command::Seek(10.0));
        let s = wait_for(&p, "seek khi pause", |s| {
            s.position_frames == 10 * u64::from(RATE)
        });
        assert_eq!(s.state, PlayState::Paused);
        // Seek khi Stopped: giữ Stopped, Play phát từ đó.
        p.send(Command::Stop);
        wait_for(&p, "stop", |s| {
            s.state == PlayState::Stopped && s.position_frames == 0
        });
        p.send(Command::Seek(20.0));
        wait_for(&p, "seek khi stop", |s| {
            s.position_frames == 20 * u64::from(RATE)
        });
        p.send(Command::Play);
        playing_past(&p, 20 * u64::from(RATE));
    });
}

#[test]
fn queued_seeks_only_last_one_runs() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        open(&p, "a.flac", true);
        playing_past(&p, 1000);
        // Output không ack: các seek dồn lại chỉ đổi đích.
        ctl.stall.store(true, Ordering::SeqCst);
        let before = ctl.source_seeks.load(Ordering::SeqCst);
        for i in 1..=50 {
            p.send(Command::Seek(f64::from(i)));
        }
        thread::sleep(Duration::from_millis(30));
        ctl.stall.store(false, Ordering::SeqCst);
        let s = playing_past(&p, 50 * u64::from(RATE));
        assert!(s.position_frames < 52 * u64::from(RATE), "{s:?}");
        assert_eq!(
            ctl.source_seeks.load(Ordering::SeqCst) - before,
            1,
            "chỉ seek nguồn một lần"
        );
    });
}

#[test]
fn device_lost_while_waiting_for_ack() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        open(&p, "a.flac", true);
        playing_past(&p, 1000);
        ctl.stall.store(true, Ordering::SeqCst);
        p.send(Command::Seek(5.0));
        thread::sleep(Duration::from_millis(30));
        ctl.lose.store(true, Ordering::SeqCst);
        let s = wait_for(&p, "pause vì mất thiết bị", |s| {
            s.state == PlayState::Paused
        });
        assert_eq!(s.error, Some(PlayerError::DeviceLost));
        assert_eq!(s.position_frames, 5 * u64::from(RATE), "chốt ở đích seek");
        assert!(s.negotiated.is_none());
        ctl.stall.store(false, Ordering::SeqCst);
        p.send(Command::Play);
        let s = playing_past(&p, 5 * u64::from(RATE));
        assert_eq!(s.error, None);
        assert!(s.position_frames < 7 * u64::from(RATE));
    });
}

#[test]
fn device_lost_while_ring_full_resumes_at_same_spot() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        open(&p, "a.flac", true);
        playing_past(&p, u64::from(RATE));
        ctl.stall.store(true, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(60)); // ring đầy, decode chỉ chờ lệnh
        let pos = p.status().position_frames;
        // Ring đầy vẫn nhận lệnh.
        p.send(Command::SetVolume(0.3));
        wait_for(&p, "nhận lệnh khi ring đầy", |s| s.volume == 0.3);
        ctl.lose.store(true, Ordering::SeqCst);
        let s = wait_for(&p, "pause", |s| s.state == PlayState::Paused);
        assert_eq!(s.error, Some(PlayerError::DeviceLost));
        assert_eq!(s.position_frames, pos);
        ctl.stall.store(false, Ordering::SeqCst);
        p.send(Command::Play);
        let s = wait_for(&p, "phát lại", |s| s.state == PlayState::Playing);
        assert!(s.position_frames >= pos);
        let s = playing_past(&p, pos);
        assert!(
            s.position_frames < pos + u64::from(RATE),
            "phát tiếp đúng chỗ"
        );
    });
}

#[test]
fn device_lost_while_paused_stays_paused() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        open(&p, "a.flac", true);
        playing_past(&p, 1000);
        p.send(Command::Pause);
        wait_for(&p, "pause", |s| s.state == PlayState::Paused);
        let pos = settled(&p);
        ctl.lose.store(true, Ordering::SeqCst);
        let s = wait_for(&p, "báo mất thiết bị", |s| s.error.is_some());
        assert_eq!(s.state, PlayState::Paused);
        assert_eq!(s.error, Some(PlayerError::DeviceLost));
        assert_eq!(s.position_frames, pos);
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 0, "output cũ đã thoát");
    });
}

#[test]
fn output_failed_or_finished_unexpectedly_pauses() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        open(&p, "a.flac", true);
        playing_past(&p, 1000);
        ctl.fail.store(true, Ordering::SeqCst);
        let s = wait_for(&p, "pause vì lỗi", |s| s.state == PlayState::Paused);
        assert!(matches!(s.error, Some(PlayerError::OutputFailed(_))));
        p.send(Command::Play);
        let s = playing_past(&p, s.position_frames);
        assert_eq!(s.error, None);
        ctl.quit.store(true, Ordering::SeqCst);
        let s = wait_for(&p, "pause vì output tự thoát", |s| {
            s.state == PlayState::Paused
        });
        assert!(matches!(s.error, Some(PlayerError::OutputFailed(_))));
    });
}

#[test]
fn device_change_keeps_position_and_play_state() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        open(&p, "a.flac", true);
        let s = playing_past(&p, u64::from(RATE));
        p.send(set_output(Some("thiet-bi-2"), false));
        let s2 = wait_for(&p, "đổi thiết bị", |s| {
            s.negotiated.as_ref().map(|n| n.device_id.as_str()) == Some("thiet-bi-2")
        });
        assert_eq!(s2.state, PlayState::Playing);
        assert!(s2.position_frames >= s.position_frames);
        assert!(s2.position_frames < s.position_frames + u64::from(RATE));
        assert_eq!(s2.device_id.as_deref(), Some("thiet-bi-2"));

        p.send(Command::Pause);
        wait_for(&p, "pause", |s| s.state == PlayState::Paused);
        let pos = settled(&p);
        p.send(set_output(None, false));
        let s3 = wait_for(&p, "đổi về mặc định", |s| {
            s.negotiated.as_ref().map(|n| n.device_id.as_str()) == Some("mac-dinh")
        });
        assert_eq!(s3.state, PlayState::Paused);
        assert_eq!(s3.position_frames, pos);
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 1, "chỉ còn output mới");
        assert_eq!(*ctl.last_device.lock().expect("lock"), Some(None));
    });
}

#[test]
fn ack_timeout_rebuilds_output_at_seek_target() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        open(&p, "a.flac", true);
        playing_past(&p, 1000);
        ctl.stall.store(true, Ordering::SeqCst);
        let opened = ctl.opened.load(Ordering::SeqCst);
        p.send(Command::Seek(12.0));
        let s = wait_for(&p, "mở lại output sau timeout", |_| {
            ctl.opened.load(Ordering::SeqCst) > opened
        });
        assert_eq!(s.position_frames, 12 * u64::from(RATE));
        ctl.stall.store(false, Ordering::SeqCst);
        playing_past(&p, 12 * u64::from(RATE));
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn open_errors_are_reported_softly() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        open(&p, "missing.flac", true);
        let s = wait_for(&p, "lỗi mở", |s| s.error.is_some());
        assert!(matches!(s.error, Some(PlayerError::OpenFailed(_))));
        assert_eq!(s.state, PlayState::Stopped);
        open(&p, "nhac.dsf-dsd", true);
        let s = wait_for(
            &p,
            "DSD chưa hỗ trợ",
            |s| matches!(&s.error, Some(PlayerError::OpenFailed(m)) if m.contains("DSD")),
        );
        assert_eq!(s.state, PlayState::Stopped);
        // Bài kế vẫn phát được.
        open(&p, "a.flac", true);
        let s = playing_past(&p, 100);
        assert_eq!(s.error, None);
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn decode_failure_mid_track_stops_with_error() {
    with_timeout(10, || {
        let (p, _ctl) = new_player();
        open(&p, "fail.flac", true);
        let s = wait_for(&p, "dừng vì file hỏng", |s| {
            s.state == PlayState::Stopped && s.error.is_some()
        });
        assert!(matches!(s.error, Some(PlayerError::DecodeFailed(_))));
    });
}

#[test]
fn refused_device_pauses_then_recovers() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        ctl.refuse_open.store(true, Ordering::SeqCst);
        open(&p, "a.flac", true);
        let s = wait_for(&p, "không mở được thiết bị", |s| {
            s.error.is_some()
        });
        assert_eq!(s.state, PlayState::Paused);
        assert!(matches!(s.error, Some(PlayerError::OutputOpenFailed(_))));
        ctl.refuse_open.store(false, Ordering::SeqCst);
        p.send(Command::Play);
        let s = playing_past(&p, 100);
        assert_eq!(s.error, None);
    });
}

#[test]
fn dropping_player_while_playing_ends_all_threads() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        open(&p, "a.flac", true);
        playing_past(&p, 1000);
        drop(p);
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 0);
        // Thả khi output đang kẹt (không ack, ring đầy) cũng không treo.
        let (p, ctl) = new_player();
        open(&p, "a.flac", true);
        playing_past(&p, 1000);
        ctl.stall.store(true, Ordering::SeqCst);
        p.send(Command::Seek(3.0));
        drop(p);
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn random_commands_never_hang() {
    with_timeout(60, || {
        let (p, ctl) = new_player();
        let mut seed: u64 = 0x005e_ed7a_3d1a_2024;
        let mut rnd = |n: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let names = [
            "a.flac",
            "short.wav",
            "missing.mp3",
            "fail.flac",
            "x.dsd",
            "sacd.dsf",
            "sacd-2.dsf",
        ];
        for _ in 0..200 {
            let cmd = match rnd(10) {
                0 => Command::Open {
                    path: names[rnd(names.len() as u64) as usize].into(),
                    autoplay: rnd(2) == 0,
                },
                1 | 2 => Command::Play,
                3 => Command::Pause,
                4 => Command::TogglePause,
                5 => Command::Stop,
                6 | 7 => Command::Seek(secs(rnd(70 * u64::from(RATE)))),
                8 => {
                    let dev = [None, Some("d1"), Some("d2")][rnd(3) as usize];
                    match rnd(3) {
                        0 => set_output(dev, rnd(2) == 0),
                        _ => set_dop(dev, [None, Some(64)][rnd(2) as usize]),
                    }
                }
                _ => Command::SetVolume(rnd(101) as f32 / 100.0),
            };
            p.send(cmd);
            // Thỉnh thoảng làm khó output.
            match rnd(40) {
                0 => ctl.lose.store(true, Ordering::SeqCst),
                1 => ctl.fail.store(true, Ordering::SeqCst),
                2 => ctl.stall.store(true, Ordering::SeqCst),
                3 | 4 => ctl.stall.store(false, Ordering::SeqCst),
                _ => {}
            }
            thread::sleep(Duration::from_millis(rnd(4)));
        }
        // Xoá mọi sự cố chưa kịp xảy ra, để nó không đánh trúng lần phát kiểm tra cuối.
        ctl.stall.store(false, Ordering::SeqCst);
        ctl.lose.store(false, Ordering::SeqCst);
        ctl.fail.store(false, Ordering::SeqCst);
        // Player vẫn phản hồi sau chuỗi lệnh.
        p.send(Command::Stop);
        p.send(set_output(None, false));
        p.send(Command::SetVolume(0.42));
        wait_for(&p, "còn phản hồi", |s| {
            s.state == PlayState::Stopped && s.volume == 0.42
        });
        open(&p, "a.flac", true);
        p.send(Command::Play);
        playing_past(&p, 100);
        drop(p);
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 0);
        assert!(
            !ctl.overload.load(Ordering::SeqCst),
            "DoP lọt vào đường PCM"
        );
    });
}

#[test]
fn resync_failure_without_output_stops_with_error() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        open(&p, "noseek.flac", true);
        playing_past(&p, 1000);
        p.send(Command::Stop);
        wait_for(&p, "stop", |s| s.state == PlayState::Stopped);
        // Play phải seek nguồn về 0 trước khi mở output; nguồn không seek được.
        p.send(Command::Play);
        let s = wait_for(&p, "báo lỗi", |s| s.error.is_some());
        assert!(
            matches!(s.error, Some(PlayerError::DecodeFailed(_))),
            "{s:?}"
        );
        thread::sleep(Duration::from_millis(50));
        let s = p.status();
        assert_eq!(s.state, PlayState::Stopped, "không được kẹt ở Playing");
        assert!(matches!(s.error, Some(PlayerError::DecodeFailed(_))));
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn seeking_back_from_end_never_underruns() {
    with_timeout(60, || {
        let (p, _ctl) = new_player();
        open(&p, "a.flac", true);
        playing_past(&p, 1000);
        let r = u64::from(RATE);
        for _ in 0..80 {
            // Gần cuối bài 60 s: ring chứa hết phần còn lại nên decode đã đặt eof.
            p.send(Command::Seek(59.0));
            wait_for(&p, "gần cuối", |s| {
                s.state == PlayState::Playing && s.position_frames > 59 * r + r / 10
            });
            p.send(Command::Seek(10.0));
            wait_for(&p, "về giây 10", |s| {
                s.state == PlayState::Playing
                    && (10 * r + r / 10..20 * r).contains(&s.position_frames)
            });
        }
        assert_eq!(p.status().underruns, 0);
    });
}

fn mode_of(s: &PlayerStatus) -> Option<ShareMode> {
    s.negotiated.as_ref().map(|n| n.mode)
}

#[test]
fn exclusive_plays_and_stop_releases_the_device() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        p.send(set_output(Some("dac"), true));
        open(&p, "a.flac", true);
        p.send(Command::Play);
        let s = playing_past(&p, 1000);
        assert_eq!(mode_of(&s), Some(ShareMode::Exclusive));
        assert!(s.bit_perfect());
        assert_eq!(s.fallback, None);
        p.send(Command::SetVolume(0.5));
        wait_for(&p, "mất nhãn khi giảm volume", |s| !s.bit_perfect());
        p.send(Command::Stop);
        let s = wait_for(&p, "dừng", |s| s.state == PlayState::Stopped);
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 0, "đã trả thiết bị");
        assert_eq!(s.negotiated, None);
    });
}

#[test]
fn rejected_format_falls_back_to_shared_at_same_position() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        *ctl.exclusive_error.lock().expect("lock") = Some(OutputError::FormatRejected {
            sample_rate: RATE,
            channels: 2,
            code: 0x8889_0008,
        });
        p.send(set_output(Some("man-hinh"), false));
        open(&p, "a.flac", false);
        p.send(Command::Seek(20.0));
        p.send(Command::Play);
        playing_past(&p, 20 * u64::from(RATE));
        p.send(Command::Pause);
        wait_for(&p, "pause", |s| s.state == PlayState::Paused);
        let pos = settled(&p);
        p.send(set_output(Some("man-hinh"), true));
        let s = wait_for(&p, "chờ bấm Phát", |s| s.awaiting_play);
        assert_eq!((s.state, s.position_frames), (PlayState::Paused, pos));
        p.send(Command::Play);
        let s = wait_for(&p, "chuyển sang Shared", |s| s.fallback.is_some());
        assert_eq!(mode_of(&s), Some(ShareMode::Shared));
        assert!(s.position_frames >= pos && s.position_frames < pos + u64::from(RATE));
        assert_eq!((s.state, &s.error), (PlayState::Playing, &None));
        assert!(!s.bit_perfect());
        assert!(s.fallback.expect("lý do").contains("48000 Hz, 2 kênh"));
        playing_past(&p, pos);
    });
}

#[test]
fn busy_or_forbidden_is_reported_without_falling_back() {
    with_timeout(10, || {
        for err in [OutputError::Busy, OutputError::ExclusiveNotAllowed] {
            let (p, ctl) = new_player();
            *ctl.exclusive_error.lock().expect("lock") = Some(err.clone());
            p.send(set_output(Some("dac"), true));
            open(&p, "a.flac", true);
            p.send(Command::Play);
            let s = wait_for(&p, "báo lỗi", |s| s.error.is_some());
            assert_eq!(s.state, PlayState::Paused);
            assert_eq!(
                s.error,
                Some(PlayerError::OutputOpenFailed(err.to_string()))
            );
            assert_eq!(
                *ctl.modes.lock().expect("lock"),
                [(ShareMode::Exclusive, WireFormat::Pcm)]
            );
            // Thiết bị rảnh lại: bấm Phát là được.
            *ctl.exclusive_error.lock().expect("lock") = None;
            p.send(Command::Play);
            assert_eq!(mode_of(&playing_past(&p, 100)), Some(ShareMode::Exclusive));
        }
    });
}

#[test]
fn device_removed_while_opening_is_device_lost() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        *ctl.exclusive_error.lock().expect("lock") = Some(OutputError::DeviceLost);
        p.send(set_output(Some("dac"), true));
        open(&p, "a.flac", true);
        p.send(Command::Play);
        let s = wait_for(&p, "báo rút thiết bị", |s| s.error.is_some());
        assert_eq!(s.error, Some(PlayerError::DeviceLost));
        assert_eq!(s.state, PlayState::Paused);
        assert_eq!(
            *ctl.modes.lock().expect("lock"),
            [(ShareMode::Exclusive, WireFormat::Pcm)]
        );
    });
}

fn wire_of(s: &PlayerStatus) -> Option<(ShareMode, WireFormat)> {
    s.negotiated.as_ref().map(|n| (n.mode, n.wire))
}

const EX_DOP: (ShareMode, WireFormat) = (ShareMode::Exclusive, WireFormat::Dop);
const EX_PCM: (ShareMode, WireFormat) = (ShareMode::Exclusive, WireFormat::Pcm);
const SH_PCM: (ShareMode, WireFormat) = (ShareMode::Shared, WireFormat::Pcm);

#[test]
fn dop_is_used_only_when_allowed() {
    with_timeout(20, || {
        for (dev, max, file, want) in [
            (Some("dac"), Some(64), "sacd.dsf", EX_DOP),
            (Some("dac"), Some(256), "sacd.dsf", EX_DOP),
            (Some("dac"), Some(32), "sacd.dsf", EX_PCM),
            (Some("dac"), None, "sacd.dsf", EX_PCM),
            (Some("dac"), Some(64), "a.flac", EX_PCM),
            (None, Some(64), "sacd.dsf", SH_PCM),
        ] {
            let (p, ctl) = new_player();
            p.send(set_dop(dev, max));
            open(&p, file, true);
            p.send(Command::Play);
            let s = playing_past(&p, 100);
            assert_eq!(wire_of(&s), Some(want), "{dev:?} {max:?} {file}");
            assert_eq!(s.fallback, None);
            let dop = want == EX_DOP;
            let info = s.info.as_ref().expect("info");
            assert_eq!(info.kind == decode::StreamKind::Dop, dop);
            assert_eq!(info.sample_rate, if dop { 4 * RATE } else { RATE });
            assert_eq!(s.duration_secs(), Some(60.0));
            drop(p);
            assert!(!ctl.overload.load(Ordering::SeqCst));
        }
    });
}

#[test]
fn rejected_dop_plays_pcm_at_same_position() {
    let rejected = || OutputError::FormatRejected {
        sample_rate: 4 * RATE,
        channels: 2,
        code: 0x8889_0008,
    };
    with_timeout(20, move || {
        // (PCM Exclusive có mở được không, các lần mở mong đợi)
        for (pcm_error, want) in [
            (None, vec![EX_DOP, EX_PCM]),
            (Some(rejected()), vec![EX_DOP, EX_PCM, SH_PCM]),
        ] {
            let (p, ctl) = new_player();
            *ctl.dop_error.lock().expect("lock") = Some(rejected());
            *ctl.exclusive_error.lock().expect("lock") = pcm_error;
            p.send(set_dop(Some("dac"), Some(64)));
            open(&p, "sacd.dsf", false);
            p.send(Command::Seek(20.0));
            p.send(Command::Play);
            let s = playing_past(&p, 20 * u64::from(RATE));
            assert!(s.position_secs() < 25.0);
            assert_eq!(*ctl.modes.lock().expect("lock"), want);
            assert!(s.fallback.expect("lý do").contains("đang phát PCM"));
            assert_eq!(s.error, None);
            drop(p);
            assert!(!ctl.overload.load(Ordering::SeqCst));
        }
    });
}

#[test]
fn busy_dop_is_reported_without_trying_pcm() {
    with_timeout(10, || {
        for err in [OutputError::Busy, OutputError::ExclusiveNotAllowed] {
            let (p, ctl) = new_player();
            *ctl.dop_error.lock().expect("lock") = Some(err.clone());
            p.send(set_dop(Some("dac"), Some(64)));
            open(&p, "sacd.dsf", true);
            p.send(Command::Play);
            let s = wait_for(&p, "báo lỗi", |s| s.error.is_some());
            assert_eq!(
                s.error,
                Some(PlayerError::OutputOpenFailed(err.to_string()))
            );
            assert_eq!(s.state, PlayState::Paused);
            assert_eq!(*ctl.modes.lock().expect("lock"), [EX_DOP]);
        }
    });
}

#[test]
fn toggling_dop_while_paused_keeps_position() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        p.send(set_dop(Some("dac"), Some(64)));
        open(&p, "sacd.dsf", true);
        p.send(Command::Play);
        playing_past(&p, 1000);
        p.send(Command::Seek(30.0));
        let s = wait_for(&p, "seek", |s| s.position_secs() > 30.0);
        assert!(s.position_secs() < 35.0);
        p.send(Command::Pause);
        wait_for(&p, "pause", |s| s.state == PlayState::Paused);
        settled(&p);
        let mut secs0 = p.status().position_secs();
        for (max, want) in [(None, EX_PCM), (Some(64), EX_DOP)] {
            p.send(set_dop(Some("dac"), max));
            let s = wait_for(&p, "chờ bấm Phát", |s| {
                s.awaiting_play && s.negotiated.is_none()
            });
            assert_eq!(s.state, PlayState::Paused);
            assert!((s.position_secs() - secs0).abs() <= 1.0 / f64::from(RATE));
            p.send(Command::Play);
            p.send(Command::Pause);
            let s = wait_for(&p, "đổi dạng", |s| wire_of(s) == Some(want));
            assert!(s.position_secs() >= secs0 - 1.0 / f64::from(RATE));
            settled(&p);
            assert!(p.status().position_secs() < secs0 + 1.0);
            secs0 = p.status().position_secs();
        }
        drop(p);
        assert!(!ctl.overload.load(Ordering::SeqCst));
    });
}

#[test]
fn dop_track_ends_and_releases_device() {
    with_timeout(10, || {
        let (p, ctl) = new_player();
        p.send(set_dop(Some("dac"), Some(64)));
        open(&p, "sacd-short.dsf", true);
        p.send(Command::Play);
        wait_for(&p, "phát", |s| s.state == PlayState::Playing);
        wait_for(&p, "hết bài", |s| s.state == PlayState::Stopped);
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn windows_default_device_is_always_shared() {
    with_timeout(10, || {
        let (p, _ctl) = new_player();
        p.send(set_output(None, true));
        open(&p, "a.flac", true);
        assert_eq!(mode_of(&playing_past(&p, 100)), Some(ShareMode::Shared));
    });
}

#[test]
fn bit_perfect_rules() {
    let info = |bits, channels| StreamInfo {
        kind: decode::StreamKind::Pcm,
        sample_rate: 44_100,
        channels,
        bits_per_sample: bits,
        total_frames: None,
        codec: "x".into(),
        dsd_rate: None,
    };
    let out = |layout| NegotiatedFormat {
        device_id: String::new(),
        device_name: String::new(),
        mode: ShareMode::Exclusive,
        wire: WireFormat::Pcm,
        sample_rate: 44_100,
        channels: 2,
        layout,
        mixer_rate: 0,
        buffer_frames: 441,
    };
    use output::SampleLayout::*;
    for (bits, layout, want) in [
        (Some(16), I16, true),
        (Some(16), I32, true),
        (Some(24), I32, true),
        (Some(24), I24In32, true),
        (Some(24), I24Packed, true),
        (Some(24), I16, false),
        (Some(32), I32, false),
        (None, I32, false),
    ] {
        let got = is_bit_perfect(&info(bits, 2), &out(layout), 1.0);
        assert_eq!(got, want, "{bits:?} ra {layout:?}");
    }
    let (i, o) = (info(Some(16), 2), out(I32));
    assert!(!is_bit_perfect(&i, &o, 0.999));
    assert!(is_bit_perfect(&info(Some(16), 1), &o, 1.0), "mono nhân đôi");
    assert!(!is_bit_perfect(&info(Some(16), 6), &o, 1.0));
    let mut o2 = o.clone();
    o2.mode = ShareMode::Shared;
    assert!(!is_bit_perfect(&i, &o2, 1.0));
    let mut o2 = o.clone();
    o2.sample_rate = 48_000;
    assert!(!is_bit_perfect(&i, &o2, 1.0));
    let mut i2 = i.clone();
    i2.dsd_rate = Some(2_822_400);
    assert!(!is_bit_perfect(&i2, &o, 1.0));
}

/// Mọi output của thiết bị bật DoP phải thấy gain 1.0, mọi output khác không bao giờ thấy 1.0.
fn assert_gains(ctl: &FakeCtl, locked: &str) {
    let gains = ctl.gains.lock().expect("lock");
    assert!(!gains.is_empty());
    for (dev, g) in gains.iter() {
        let is_locked = dev.as_deref() == Some(locked);
        assert_eq!(*g == 1.0, is_locked, "{dev:?} nhận gain {g}; {gains:?}");
    }
}

#[test]
fn dop_device_is_at_full_gain_and_others_keep_slider_value() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        p.send(Command::SetVolume(0.2));
        p.send(set_dop(Some("dac"), Some(64)));
        // Bài PCM trên thiết bị bật DoP cũng ở gain 1.0.
        open(&p, "a.flac", true);
        p.send(Command::Play);
        assert_eq!(playing_past(&p, 100).volume, 1.0);
        // Kéo thanh trượt khi đang khoá: chỉ nhớ.
        p.send(Command::SetVolume(0.3));
        open(&p, "sacd.dsf", true);
        assert_eq!(playing_past(&p, 100).volume, 1.0);

        for dev in [Some("loa"), None] {
            p.send(set_dop(Some("dac"), Some(64)));
            p.send(Command::Play);
            wait_for(&p, "DoP", |s| wire_of(s) == Some(EX_DOP));
            p.send(set_output(dev, false));
            p.send(Command::Play);
            let s = wait_for(&p, "đổi thiết bị", |s| wire_of(s) == Some(SH_PCM));
            assert_eq!(s.volume, 0.3);
        }
        drop(p);
        assert_gains(&ctl, "dac");
    });
}

#[test]
fn rejected_dop_and_exclusive_still_use_locked_gain_only_on_that_device() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        let rejected = OutputError::FormatRejected {
            sample_rate: RATE,
            channels: 2,
            code: 0x8889_0008,
        };
        *ctl.dop_error.lock().expect("lock") = Some(rejected.clone());
        *ctl.exclusive_error.lock().expect("lock") = Some(rejected);
        p.send(Command::SetVolume(0.2));
        p.send(set_dop(Some("dac"), Some(64)));
        open(&p, "sacd.dsf", true);
        p.send(Command::Play);
        let s = playing_past(&p, 100);
        assert_eq!((wire_of(&s), s.volume), (Some(SH_PCM), 1.0));
        p.send(set_output(Some("loa"), true));
        p.send(Command::Play);
        let s = wait_for(&p, "loa", |s| {
            s.negotiated.as_ref().is_some_and(|n| n.device_id == "loa")
        });
        assert_eq!(s.volume, 0.2);
        drop(p);
        assert_gains(&ctl, "dac");
    });
}

#[test]
fn full_gain_never_leaks_under_random_switching() {
    with_timeout(30, || {
        let (p, ctl) = new_player();
        p.send(Command::SetVolume(0.5));
        let mut seed: u64 = 20_261_224;
        let mut rnd = |n: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        for _ in 0..400 {
            p.send(match rnd(9) {
                0 => set_dop(Some("dac"), Some(64)),
                1 => set_output(Some("loa"), false),
                2 => set_output(Some("loa"), true),
                3 => set_dop(None, Some(64)),
                4 => Command::SetVolume(rnd(99) as f32 / 100.0),
                5 => Command::Open {
                    path: ["a.flac", "sacd.dsf"][rnd(2) as usize].into(),
                    autoplay: true,
                },
                6 => Command::Seek(rnd(50) as f64),
                _ => Command::Play,
            });
            thread::sleep(Duration::from_millis(rnd(6)));
        }
        // Máy chậm có thể dồn hết lệnh ở trên mà chưa kịp phát: chủ động phát trên từng thiết bị,
        // chờ ghi được gain rồi mới kiểm tra.
        for (dev, output, wire) in [
            ("dac", set_dop(Some("dac"), Some(64)), EX_DOP),
            ("loa", set_output(Some("loa"), false), SH_PCM),
        ] {
            p.send(output);
            open(&p, "sacd.dsf", true);
            p.send(Command::Play);
            wait_for(&p, dev, |s| {
                let seen = |(d, _): &(Option<String>, f32)| d.as_deref() == Some(dev);
                s.state == PlayState::Playing
                    && wire_of(s) == Some(wire)
                    && ctl.gains.lock().expect("lock").iter().any(seen)
            });
        }
        drop(p);
        assert_gains(&ctl, "dac");
        assert!(!ctl.overload.load(Ordering::SeqCst));
        let gains = ctl.gains.lock().expect("lock");
        assert!(gains.iter().any(|(d, _)| d.as_deref() == Some("dac")));
        assert!(gains.iter().any(|(d, _)| d.as_deref() == Some("loa")));
    });
}

#[test]
fn changing_exclusive_or_dop_stops_and_waits_for_play() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        p.send(set_output(Some("dac"), false));
        open(&p, "a.flac", true);
        playing_past(&p, 1000);
        for cmd in [
            set_output(Some("dac"), true),
            set_dop(Some("dac"), Some(64)),
            set_output(Some("dac"), true),
            set_output(Some("dac"), false),
        ] {
            let opened = ctl.opened.load(Ordering::SeqCst);
            p.send(cmd.clone());
            let s = wait_for(&p, "chờ bấm Phát", |s| s.awaiting_play);
            assert_eq!((s.state, s.negotiated), (PlayState::Paused, None));
            assert!(s.position_frames > 1000, "giữ vị trí");
            // Mở bài mới cũng không tự phát.
            open(&p, "a.flac", true);
            wait_for(&p, "mở bài", |s| s.state == PlayState::Stopped);
            thread::sleep(Duration::from_millis(60));
            assert_eq!(p.status().state, PlayState::Stopped);
            assert_eq!(ctl.opened.load(Ordering::SeqCst), opened, "{cmd:?}");
            p.send(Command::Play);
            assert!(!playing_past(&p, 1000).awaiting_play);
        }
    });
}

#[test]
fn saved_dop_does_not_autoplay_first_file() {
    with_timeout(10, || {
        let start = |dop_max| {
            let ctl = Arc::new(FakeCtl::default());
            let config = OutputConfig {
                exclusive: true,
                dop_max,
            };
            let p = Player::new(fakes::backends(&ctl), 0.4, Some("dac".into()), config);
            open(&p, "a.flac", true);
            (p, ctl)
        };
        let (p, ctl) = start(Some(64));
        let s = wait_for(&p, "mở bài", |s| s.info.is_some());
        assert_eq!((s.state, s.awaiting_play), (PlayState::Stopped, true));
        thread::sleep(Duration::from_millis(60));
        assert_eq!(ctl.opened.load(Ordering::SeqCst), 0);
        p.send(Command::Play);
        playing_past(&p, 100);
        // Đã bấm Phát một lần: bài kế tự phát như thường.
        open(&p, "sacd.dsf", true);
        wait_for(&p, "bài kế tự phát", |s| wire_of(s) == Some(EX_DOP));

        // Không bật DoP thì tự phát như trước.
        let (p, _ctl) = start(None);
        assert_eq!(playing_past(&p, 100).volume, 0.4);
    });
}

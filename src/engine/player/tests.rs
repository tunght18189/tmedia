//! Test player với nguồn và output giả. Mỗi test có giới hạn thời gian.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::fakes::{self, FakeCtl, RATE};
use super::queue::Rng;
use super::*;

/// Chạy `f` trong luồng riêng; quá `secs` giây thì test hỏng (thay vì treo cả bộ test).
pub(super) fn with_timeout(secs: u64, f: impl FnOnce() + Send + 'static) {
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

pub(super) fn wait_for(
    p: &Player,
    what: &str,
    mut cond: impl FnMut(&PlayerStatus) -> bool,
) -> PlayerStatus {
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

/// Seed của test ngẫu nhiên, khác nhau mỗi lần chạy. In ra (chỉ hiện khi test hỏng); chạy lại
/// đúng chuỗi cũ bằng biến môi trường `TMEDIA_SEED`.
pub(in crate::engine) fn random_seed() -> u64 {
    let seed = std::env::var("TMEDIA_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(1, |d| d.as_nanos() as u64)
        });
    println!("chạy lại với TMEDIA_SEED={seed}");
    seed
}

fn open(p: &Player, name: &str, autoplay: bool) {
    open_all(p, &[name], autoplay);
}

pub(super) fn open_all(p: &Player, names: &[&str], autoplay: bool) {
    p.send(Command::Open {
        start: None,
        paths: names.iter().map(Into::into).collect(),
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

pub(super) fn set_dop(device: Option<&str>, dop_max: Option<u32>) -> Command {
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
        let s = track_past(&p, "a.flac", 100);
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
fn random_commands_never_hang_1() {
    random_commands();
}

#[test]
fn random_commands_never_hang_2() {
    random_commands();
}

fn random_commands() {
    with_timeout(60, || {
        let (p, ctl) = new_player();
        let mut rng = Rng::new(random_seed());
        let mut rnd = |n: u64| rng.below(n as usize) as u64;
        let names = [
            "a.flac",
            "short.wav",
            "missing.mp3",
            "fail.flac",
            "x.dsd",
            "sacd.dsf",
            "sacd-2.dsf",
            "r44-short.flac",
            "sacd-short.dsf",
            "dead.flac",
            "zero.wav",
            "slow.flac",
            "slow-sacd.dsf",
            "slow-missing",
        ];
        ctl.slow_ms.store(60, Ordering::SeqCst);
        // Bắt đầu như vừa mở lại app: một bài của phiên trước đang chờ, có thể là bài lỗi.
        let mut session = |n: u64| {
            let mut paths = names.map(|n| Path::new(n).into()).to_vec();
            paths.rotate_left(rnd(n) as usize);
            Command::RestoreSession(Box::new(Session {
                queue: SavedQueue {
                    list: SavedList {
                        paths,
                        order: None,
                        cursor: Cursor::At(rnd(n) as usize),
                    },
                    ..Default::default()
                },
                spot: Some(Spot {
                    frame: rnd(80 * u64::from(RATE)),
                    rate: [RATE, RATE * 4][rnd(2) as usize],
                    total: None,
                }),
            }))
        };
        let late = session(names.len() as u64);
        p.send(session(names.len() as u64));
        for _ in 0..200 {
            let ids: Vec<ItemId> = p.status().queue.items.iter().map(|x| x.id).collect();
            let mut some = |n: u64| -> Vec<ItemId> {
                (0..n)
                    .filter_map(|_| ids.get(rnd(ids.len().max(1) as u64) as usize).copied())
                    .collect()
            };
            let (picked, target) = (some(2), some(1).first().copied());
            let mut files = |n: u64| -> Vec<PathBuf> {
                (0..n)
                    .map(|_| names[rnd(names.len() as u64) as usize].into())
                    .collect()
            };
            let paths = files(4);
            let cmd = match rnd(22) {
                21 => late.clone(),
                20 => Command::RestoreQueue,
                0 => Command::Open {
                    start: [None, Some(2)][rnd(2) as usize],
                    paths,
                    autoplay: rnd(2) == 0,
                },
                10 | 11 => Command::Enqueue {
                    paths,
                    autoplay: true,
                },
                12 | 13 => Command::Next,
                14 => Command::Previous,
                15 => Command::Remove(picked),
                16 => Command::MoveBefore {
                    ids: picked,
                    before: target,
                },
                17 => match target {
                    Some(id) => Command::Jump { id, autoplay: true },
                    None => Command::ClearQueue,
                },
                18 => Command::SetRepeat([Repeat::Off, Repeat::One, Repeat::All][rnd(3) as usize]),
                19 => Command::SetShuffle(rnd(2) == 0),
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
        track_past(&p, "a.flac", 100);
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
        assert_eq!(track_past(&p, "sacd.dsf", 100).volume, 1.0);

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
        let mut rng = Rng::new(random_seed());
        let mut rnd = |n: u64| rng.below(n as usize) as u64;
        for _ in 0..400 {
            p.send(match rnd(12) {
                9 => Command::Next,
                10 => Command::Previous,
                11 => Command::Enqueue {
                    paths: vec!["sacd-short.dsf".into(), "short.flac".into()],
                    autoplay: true,
                },
                0 => set_dop(Some("dac"), Some(64)),
                1 => set_output(Some("loa"), false),
                2 => set_output(Some("loa"), true),
                3 => set_dop(None, Some(64)),
                4 => Command::SetVolume(rnd(99) as f32 / 100.0),
                5 => Command::Open {
                    start: None,
                    paths: vec![
                        ["a.flac", "sacd.dsf"][rnd(2) as usize].into(),
                        "short.flac".into(),
                        "sacd-short.dsf".into(),
                    ],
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
            assert!(!track_past(&p, "a.flac", 1000).awaiting_play);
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

// ---------- hàng đợi ----------

fn name_of(s: &PlayerStatus) -> String {
    s.path
        .as_ref()
        .map_or(String::new(), |p| p.to_string_lossy().into_owned())
}

fn playing(p: &Player, name: &str) -> PlayerStatus {
    track_past(p, name, 0)
}

/// Như [`playing_past`] nhưng đúng bài `name`. Dùng sau khi đổi bài hay đổi danh sách: bài cũ còn
/// đang phát tới khi player xử lý xong lệnh.
fn track_past(p: &Player, name: &str, frames: u64) -> PlayerStatus {
    wait_for(p, name, |s| {
        s.state == PlayState::Playing && name_of(s) == name && s.position_frames > frames
    })
}

fn stopped(p: &Player) -> PlayerStatus {
    wait_for(p, "dừng", |s| {
        s.state == PlayState::Stopped && s.info.is_some()
    })
}

pub(super) fn ids(p: &Player) -> Vec<ItemId> {
    p.status().queue.items.iter().map(|x| x.id).collect()
}

pub(super) fn opens(ctl: &FakeCtl) -> usize {
    ctl.opened.load(Ordering::SeqCst)
}

#[test]
fn same_format_keeps_output_and_other_format_reopens() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        open_all(
            &p,
            &["short-1.flac", "short-2.flac", "r44-short.flac", "b.flac"],
            true,
        );
        let s = playing(&p, "b.flac");
        assert_eq!((s.error, s.notice, s.underruns), (None, None, 0));
        assert_eq!(s.queue.current, Some(s.queue.items[3].id));
        // 48k (hai bài), 44,1k, rồi 48k.
        assert_eq!(opens(&ctl), 3);
        assert_eq!(s.negotiated.map(|n| n.sample_rate), Some(RATE));
    });
}

#[test]
fn dop_tracks_share_output_but_pcm_between_reopens() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        p.send(set_dop(Some("dac"), Some(64)));
        open_all(
            &p,
            &[
                "sacd-short-1.dsf",
                "sacd-short-2.dsf",
                "short.flac",
                "sacd.dsf",
            ],
            true,
        );
        p.send(Command::Play);
        let s = playing(&p, "sacd.dsf");
        assert_eq!(wire_of(&s), Some(EX_DOP));
        let modes = ctl.modes.lock().expect("lock").clone();
        assert_eq!(
            modes,
            [EX_DOP, (ShareMode::Exclusive, WireFormat::Pcm), EX_DOP]
        );
        assert!(!ctl.overload.load(Ordering::SeqCst));
    });
}

#[test]
fn rejected_dop_is_not_asked_again_for_same_format() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        *ctl.dop_error.lock().expect("lock") = Some(OutputError::FormatRejected {
            sample_rate: RATE,
            channels: 2,
            code: 0x8889_0008,
        });
        p.send(set_dop(Some("dac"), Some(64)));
        open_all(&p, &["sacd-short.dsf", "sacd.dsf"], true);
        p.send(Command::Play);
        let s = playing(&p, "sacd.dsf");
        assert_eq!(opens(&ctl), 1);
        assert!(
            s.fallback.is_some_and(|f| f.contains("DoP")),
            "vẫn ghi lý do"
        );
        assert!(!ctl.overload.load(Ordering::SeqCst));
    });
}

#[test]
fn next_and_previous_keep_play_state() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        open_all(&p, &["a.flac", "b.flac", "c.flac"], true);
        playing(&p, "a.flac");
        p.send(Command::Next);
        playing(&p, "b.flac");
        p.send(Command::Pause);
        settled(&p);
        p.send(Command::Next);
        let s = wait_for(&p, "bài c", |s| name_of(s) == "c.flac");
        assert_eq!((s.state, s.position_frames), (PlayState::Paused, 0));
        assert_eq!(settled(&p), 0, "đang tạm dừng thì không chạy");
        assert_eq!(opens(&ctl), 1);
        // Hết hàng đợi: Kế không làm gì.
        p.send(Command::Next);
        p.send(Command::Play);
        playing(&p, "c.flac");
        // Dưới 3 giây: về bài trước. Quá 3 giây: về đầu bài.
        p.send(Command::Seek(2.0));
        p.send(Command::Previous);
        playing(&p, "b.flac");
        p.send(Command::Seek(10.0));
        wait_for(&p, "seek", |s| s.position_secs() >= 10.0);
        p.send(Command::Previous);
        let s = wait_for(&p, "về đầu bài", |s| s.position_secs() < 3.0);
        assert_eq!(name_of(&s), "b.flac");
        p.send(Command::Stop);
        p.send(Command::Previous);
        wait_for(&p, "bài a", |s| name_of(s) == "a.flac");
        thread::sleep(Duration::from_millis(40));
        assert_eq!(p.status().state, PlayState::Stopped);
        assert_eq!(ctl.alive.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn bad_files_are_skipped_with_notice() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        open_all(
            &p,
            &[
                "missing-1",
                "short.flac",
                "missing-2",
                "dead.flac",
                "zero.wav",
                "b.flac",
            ],
            true,
        );
        let s = playing(&p, "b.flac");
        assert_eq!(s.error, None);
        assert!(
            s.notice
                .is_some_and(|n| n.contains("3 bài") && n.contains("zero.wav"))
        );
        let failed: Vec<bool> = s.queue.items.iter().map(|x| x.failed).collect();
        assert_eq!(failed, [true, false, true, true, true, false]);
        // Lùi qua các bài lỗi, tới bài phát được. Output đứng yên để bài ngắn không phát xong trước
        // khi test kịp nhìn; về đầu bài vì quá 3 giây thì Trước không lùi.
        ctl.stall.store(true, Ordering::SeqCst);
        p.send(Command::Seek(0.0));
        p.send(Command::Previous);
        let s = wait_for(&p, "lùi", |s| {
            s.queue.current == Some(s.queue.items[1].id) || name_of(s) == "zero.wav"
        });
        assert!(s.error.is_none());
    });
}

/// Bài ngắn phát trọn giữa hai vòng lặp của worker vẫn là đã phát: chuỗi lỗi đếm lại từ đầu.
#[test]
fn track_played_between_two_worker_ticks_resets_the_failure_count() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        ctl.stall.store(true, Ordering::SeqCst);
        ctl.burst.store(true, Ordering::SeqCst);
        open_all(&p, &["missing-1", "short.flac", "zero.wav", "b.flac"], true);
        // Cả hai bài đã nằm trong ring thì output mới chạy. Máy quá tải thì player có thể thôi chờ
        // nối và báo eof: khi đó cứ cho chạy, kết quả phải như nhau.
        let t = Instant::now();
        while ctl.received.load(Ordering::SeqCst) < RATE as usize
            && t.elapsed() < Duration::from_secs(1)
        {
            thread::sleep(Duration::from_millis(2));
        }
        ctl.stall.store(false, Ordering::SeqCst);
        let s = playing(&p, "b.flac");
        let notice = s.notice.unwrap_or_default();
        assert!(notice.starts_with("Bài lỗi: zero.wav"), "{notice}");
    });
}

/// Kể từ lần mở file thứ `from`, player đã mở đúng các file `names`.
fn opened_since(p: &Player, ctl: &FakeCtl, from: usize, names: &[&str]) {
    let all = || ctl.source_opens.lock().expect("lock").clone();
    wait_for(p, "mở file", |_| all().len() >= from + names.len());
    assert_eq!(all()[from..], *names);
}

#[test]
fn previous_skips_unopenable_files_backwards_then_turns_around() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        let files = || ctl.source_opens.lock().expect("lock").len();
        // Output đứng yên từ trước khi bấm Trước: nó chạy nhanh gấp 10 lần, máy chậm một chút là đã
        // nghe quá 3 giây và Trước chỉ về đầu bài.
        let freeze = |on| ctl.stall.store(on, Ordering::SeqCst);
        open_all(&p, &["a.flac", "missing-1", "missing-2", "b.flac"], true);
        playing(&p, "a.flac");
        freeze(true);
        p.send(Command::Next);
        wait_for(&p, "bài b", |s| name_of(s) == "b.flac" && s.info.is_some());
        let n = files();
        p.send(Command::Previous);
        opened_since(&p, &ctl, n, &["missing-2", "missing-1", "a.flac"]);
        freeze(false);
        playing(&p, "a.flac");

        // Phía trước toàn file lỗi: quay lại bài đang nghe thay vì dừng. Tên bài, trạng thái và
        // thông báo lỗi đã y như vậy từ trước khi bấm Trước, nên phải nhìn các lần mở file.
        open_all(&p, &["missing-1", "b.flac"], true);
        playing(&p, "b.flac");
        freeze(true);
        let (n, before) = (files(), p.status().position_frames);
        p.send(Command::Seek(0.0));
        p.send(Command::Previous);
        opened_since(&p, &ctl, n, &["missing-1", "b.flac"]);
        freeze(false);
        let s = track_past(&p, "b.flac", before + u64::from(RATE) / 10);
        assert!(s.notice.is_some_and(|n| n.contains("missing-1")));
    });
}

#[test]
fn queue_of_only_bad_files_stops() {
    with_timeout(20, || {
        for repeat in [Repeat::Off, Repeat::One, Repeat::All] {
            for names in [
                &["missing-1", "missing-2", "missing-3"][..],
                &["dead-1", "dead-2"],
                &["zero-1", "zero-2"],
                &["dead", "missing", "zero"],
                &["zero"],
            ] {
                let (p, ctl) = new_player();
                p.send(Command::SetRepeat(repeat));
                open_all(&p, names, true);
                wait_for(&p, "dừng", |s| {
                    s.state == PlayState::Stopped
                        && s.queue.items.len() == names.len()
                        && s.queue.items.iter().all(|x| x.failed)
                });
                thread::sleep(Duration::from_millis(30));
                let n = ctl.source_opens.lock().expect("lock").len();
                thread::sleep(Duration::from_millis(50));
                let s = p.status();
                assert_eq!(s.state, PlayState::Stopped, "{repeat:?} {names:?}");
                assert_eq!(
                    ctl.source_opens.lock().expect("lock").len(),
                    n,
                    "{repeat:?} {names:?}"
                );
                assert!(s.notice.is_some());
                assert_eq!(ctl.alive.load(Ordering::SeqCst), 0);
            }
        }
    });
}

#[test]
fn stop_interrupts_a_long_run_of_bad_files() {
    with_timeout(30, || {
        let (p, ctl) = new_player();
        p.send(Command::Open {
            start: None,
            paths: (0..50_000).map(|i| format!("missing-{i}").into()).collect(),
            autoplay: true,
        });
        wait_for(&p, "đang bỏ qua", |s| {
            s.state == PlayState::Playing && s.notice.is_some()
        });
        p.send(Command::Stop);
        wait_for(&p, "dừng", |s| s.state == PlayState::Stopped);
        let n = ctl.source_opens.lock().expect("lock").len();
        thread::sleep(Duration::from_millis(50));
        assert_eq!(ctl.source_opens.lock().expect("lock").len(), n);
        assert!(n < 50_000);
    });
}

#[test]
fn track_failing_midway_moves_on_even_with_repeat_one() {
    with_timeout(20, || {
        let (p, _ctl) = new_player();
        p.send(Command::SetRepeat(Repeat::One));
        open_all(&p, &["fail.flac", "b.flac"], true);
        let s = playing(&p, "b.flac");
        assert!(s.notice.is_some_and(|n| n.contains("fail.flac")));
        assert_eq!(s.error, None);
    });
}

#[test]
fn repeat_one_and_all_replay() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        p.send(Command::SetRepeat(Repeat::One));
        open_all(&p, &["short-1.flac", "short-2.flac"], true);
        let count = |name: &str| {
            let o = ctl.source_opens.lock().expect("lock");
            o.iter().filter(|x| *x == name).count()
        };
        wait_for(&p, "lặp một bài", |_| count("short-1.flac") >= 3);
        assert_eq!(count("short-2.flac"), 0);
        p.send(Command::SetRepeat(Repeat::All));
        wait_for(&p, "lặp tất cả", |_| count("short-2.flac") >= 3);
        assert_eq!(opens(&ctl), 1);
    });
}

#[test]
fn removed_track_plays_out_then_its_successor() {
    with_timeout(20, || {
        let (p, _ctl) = new_player();
        open_all(&p, &["x.flac", "a.flac", "b.flac"], true);
        p.send(Command::Next);
        playing(&p, "a.flac");
        p.send(Command::Remove(vec![ids(&p)[1]]));
        let s = wait_for(&p, "đã xoá", |s| s.queue.items.len() == 2);
        assert_eq!((name_of(&s).as_str(), s.queue.current), ("a.flac", None));
        p.send(Command::Seek(59.9));
        playing(&p, "b.flac");
    });
}

#[test]
fn enqueue_does_not_interrupt_a_removed_but_audible_track() {
    with_timeout(20, || {
        for pause in [false, true] {
            let (p, ctl) = new_player();
            open(&p, "a.flac", true);
            playing(&p, "a.flac");
            p.send(Command::ClearQueue);
            if pause {
                p.send(Command::Pause);
            }
            p.send(Command::Enqueue {
                paths: vec!["b.flac".into()],
                autoplay: true,
            });
            let s = wait_for(&p, "đã thêm", |s| s.queue.items.len() == 1);
            assert_eq!(name_of(&s), "a.flac");
            thread::sleep(Duration::from_millis(40));
            assert_eq!(name_of(&p.status()), "a.flac");
            p.send(Command::Seek(59.9));
            p.send(Command::Play);
            playing(&p, "b.flac");
            assert_eq!(opens(&ctl), 1);
        }
        // Không có bài nào đang phát: phát luôn.
        let (p, _ctl) = new_player();
        p.send(Command::Enqueue {
            paths: vec!["a.flac".into(), "b.flac".into()],
            autoplay: true,
        });
        playing(&p, "a.flac");
        p.send(Command::Enqueue {
            paths: vec!["c.flac".into()],
            autoplay: true,
        });
        let s = wait_for(&p, "đã thêm", |s| s.queue.items.len() == 3);
        assert_eq!(name_of(&s), "a.flac");
    });
}

#[test]
fn changing_track_never_autoplays_while_waiting_for_play() {
    with_timeout(20, || {
        let (p, ctl) = new_player();
        open_all(&p, &["a.flac", "missing", "sacd.dsf"], true);
        playing(&p, "a.flac");
        p.send(set_dop(Some("dac"), Some(64)));
        wait_for(&p, "chờ bấm Phát", |s| s.awaiting_play);
        let opened = opens(&ctl);
        let last = ids(&p)[2];
        for cmd in [
            Command::Next,
            Command::Previous,
            Command::Jump {
                id: last,
                autoplay: true,
            },
            Command::Enqueue {
                paths: vec!["b.flac".into()],
                autoplay: true,
            },
        ] {
            p.send(cmd.clone());
            thread::sleep(Duration::from_millis(50));
            let s = p.status();
            assert!(s.awaiting_play && s.state != PlayState::Playing, "{cmd:?}");
            assert_eq!(opens(&ctl), opened, "{cmd:?}");
        }
        p.send(Command::Play);
        assert_eq!(wire_of(&playing(&p, "sacd.dsf")), Some(EX_DOP));
    });
}

#[test]
fn dead_output_is_not_reused_for_next_track() {
    with_timeout(30, || {
        for cut in [
            |c: &FakeCtl| &c.lose,
            |c: &FakeCtl| &c.fail,
            |c: &FakeCtl| &c.quit,
        ] as [fn(&FakeCtl) -> &std::sync::atomic::AtomicBool; 3]
        {
            for _ in 0..20 {
                let (p, ctl) = new_player();
                open_all(&p, &["a.flac", "b.flac"], true);
                playing(&p, "a.flac");
                // Lệnh Kế và lúc output chết xảy ra gần như cùng lúc, thứ tự nào cũng phải đúng.
                cut(&ctl).store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(1));
                p.send(Command::Next);
                let s = wait_for(&p, "tạm dừng", |s| {
                    s.state == PlayState::Paused && name_of(s) == "b.flac"
                });
                assert!(
                    s.error.as_ref().is_some_and(PlayerError::is_output),
                    "{s:?}"
                );
                assert_eq!((opens(&ctl), s.position_frames), (1, 0));
                p.send(Command::Play);
                playing(&p, "b.flac");
                assert_eq!(opens(&ctl), 2);
            }
        }
    });
}

#[test]
fn shuffle_open_starts_anywhere_but_jump_is_exact() {
    with_timeout(20, || {
        let (p, _ctl) = new_player();
        p.send(Command::SetShuffle(true));
        let names: Vec<String> = (0..10).map(|i| format!("{i}.flac")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut firsts = std::collections::HashSet::new();
        for i in 0..30 {
            // Độ dài khác nhau để biết chắc trạng thái đã là của lần mở này.
            let n = 9 + i % 2;
            open_all(&p, &names[..n], false);
            let s = wait_for(&p, "mở", |s| {
                s.queue.items.len() == n && s.queue.current.is_some()
            });
            firsts.insert(name_of(&s));
        }
        assert!(firsts.len() > 2, "{firsts:?}");
        p.send(Command::Jump {
            id: ids(&p)[7],
            autoplay: true,
        });
        playing(&p, "7.flac");
    });
}

#[test]
fn status_shares_queue_until_it_changes() {
    with_timeout(10, || {
        let (p, _ctl) = new_player();
        open_all(&p, &["a.flac", "b.flac"], true);
        let a = playing(&p, "a.flac");
        let b = playing_past(&p, a.position_frames + 1000);
        assert!(Arc::ptr_eq(&a.queue, &b.queue));
        p.send(Command::Next);
        let c = playing(&p, "b.flac");
        assert!(c.queue.version > a.queue.version);
        assert!(Arc::ptr_eq(&a.queue.items, &c.queue.items));
        p.send(Command::Stop);
        stopped(&p);
    });
}

/// Chốt chặn cuối trong `push()`: từ DoP lọt vào đường PCM là tiếng ồn cực lớn.
#[test]
fn mismatched_output_gets_no_samples_and_pauses() {
    with_timeout(20, || {
        for (dop, wire) in [
            (Some(64), WireFormat::Pcm), // nguồn DoP gặp output PCM
            (None, WireFormat::Dop),     // nguồn PCM gặp output DoP
        ] {
            let (p, ctl) = new_player();
            ctl.swap_wire.store(true, Ordering::SeqCst);
            p.send(set_dop(Some("dac"), dop));
            open(&p, "sacd.dsf", false);
            let halted = |opened| {
                let s = wait_for(&p, "tạm dừng kèm lỗi", |s| {
                    ctl.opened.load(Ordering::SeqCst) == opened
                        && ctl.alive.load(Ordering::SeqCst) == 0
                        && s.state == PlayState::Paused
                        && matches!(s.error, Some(PlayerError::OutputFailed(_)))
                });
                assert_eq!(s.negotiated, None, "đã trả thiết bị");
                assert_eq!(s.position_frames, 0);
                assert_eq!(ctl.received.load(Ordering::SeqCst), 0, "{wire:?}");
                assert_eq!(ctl.alive.load(Ordering::SeqCst), 0);
            };
            p.send(Command::Play);
            halted(1);
            // Phát lại vẫn bị chặn; output đúng dạng thì phát bình thường.
            p.send(Command::Play);
            halted(2);
            ctl.swap_wire.store(false, Ordering::SeqCst);
            p.send(Command::Play);
            let s = playing_past(&p, 1000);
            assert_eq!(s.error, None);
            assert_ne!(s.negotiated.map(|n| n.wire), Some(wire));
            assert!(ctl.received.load(Ordering::SeqCst) > 0);
            assert!(!ctl.overload.load(Ordering::SeqCst));
        }
    });
}

#[test]
fn open_at_a_given_track_respects_shuffle_and_waiting_for_play() {
    with_timeout(20, || {
        let (p, _) = new_player();
        p.send(Command::SetShuffle(true));
        let open_at = |start| Command::Open {
            paths: ["a.flac", "b.flac", "c.flac", "d.flac"]
                .map(Into::into)
                .into(),
            start: Some(start),
            autoplay: true,
        };
        for (i, name) in ["a.flac", "b.flac", "c.flac", "d.flac"].iter().enumerate() {
            p.send(open_at(i));
            playing(&p, name);
        }
        // DoP bật: nạp đúng bài nhưng chờ người dùng bấm Phát, và gain khoá ở 1.0.
        p.send(Command::SetVolume(0.2));
        p.send(set_dop(Some("dac"), Some(64)));
        p.send(open_at(1));
        let s = wait_for(&p, "đã nạp b", |s| {
            s.awaiting_play && name_of(s) == "b.flac"
        });
        assert_eq!(s.state, PlayState::Stopped);
        p.send(Command::Play);
        assert_eq!(playing(&p, "b.flac").volume, 1.0);
    });
}

#[test]
fn restoring_the_queue_does_not_touch_the_playing_track() {
    with_timeout(20, || {
        for paused in [false, true] {
            let (p, ctl) = new_player();
            open_all(&p, &["a.flac", "b.flac", "c.flac"], true);
            playing(&p, "a.flac");
            p.send(Command::Next);
            playing(&p, "b.flac");
            open_all(&p, &["x.flac", "y.flac"], true);
            track_past(&p, "x.flac", 2000);
            if paused {
                p.send(Command::Pause);
                settled(&p);
            }
            let before = p.status();
            assert!(before.queue.can_restore);
            let opened = ctl.opened.load(Ordering::SeqCst);
            p.send(Command::RestoreQueue);
            let s = wait_for(&p, "danh sách cũ", |s| s.queue.items.len() == 3);
            assert_eq!((name_of(&s).as_str(), s.state), ("x.flac", before.state));
            assert_eq!(s.queue.current, None);
            assert!(!s.queue.can_restore && !s.awaiting_play);
            assert!(
                s.position_frames >= before.position_frames,
                "không nhảy về đầu"
            );
            thread::sleep(Duration::from_millis(50));
            assert_eq!(
                ctl.opened.load(Ordering::SeqCst),
                opened,
                "không mở lại output"
            );
            // Bài tới là bài từng bị ngắt.
            p.send(Command::Next);
            let s = wait_for(&p, "bài b", |s| name_of(s) == "b.flac");
            assert_eq!(s.state, before.state);
        }
    });
}

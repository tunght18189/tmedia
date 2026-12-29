//! Máy ngủ rồi thức: player tự tạm dừng, trả thiết bị trước khi máy ngủ, và chỉ người dùng bấm Phát
//! trong app mới phát lại. Tín hiệu đi qua đúng callback mà Windows gọi.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::UI::WindowsAndMessaging::{
    PBT_APMRESUMEAUTOMATIC as WAKE, PBT_APMRESUMESUSPEND as USER_BACK, PBT_APMSUSPEND as SLEEP,
};

use super::fakes::{self, FakeCtl, RATE};
use super::tests::{open_all, opens, wait_for, with_timeout};
use super::*;
use crate::power::fire;

const SHARED: OutputConfig = OutputConfig {
    exclusive: false,
    dop_max: None,
};
const EXCLUSIVE: OutputConfig = OutputConfig {
    exclusive: true,
    dop_max: None,
};
const DOP: OutputConfig = OutputConfig {
    exclusive: true,
    dop_max: Some(64),
};

/// Player nhận được lệnh Phát từ ngoài, âm lượng app 0,25.
fn new_player(config: OutputConfig) -> (Player, SleepBell, Arc<FakeCtl>) {
    let ctl = Arc::new(FakeCtl::default());
    ctl.record.store(true, Ordering::SeqCst);
    let p = Player::new(fakes::backends(&ctl), 0.25, Some("dac".into()), config);
    p.send(Command::HoldRemote(false));
    let bell = p.sleep_bell();
    (p, bell, ctl)
}

fn sleep(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}

fn playing(p: &Player) -> PlayerStatus {
    wait_for(p, "đang phát", |s| {
        s.state == PlayState::Playing && !s.opening && s.position_frames > u64::from(RATE)
    })
}

fn heard(ctl: &FakeCtl) -> usize {
    ctl.pcm_out.lock().expect("lock").len() + ctl.dop_out.lock().expect("lock").len()
}

fn alive(ctl: &FakeCtl) -> usize {
    ctl.alive.load(Ordering::SeqCst)
}

/// Không giữ thiết bị, không mẫu nào ra, và phím Phát ở ngoài không làm khác đi được.
fn stays_silent(p: &Player, ctl: &FakeCtl, state: PlayState) {
    let from = (opens(ctl), heard(ctl), p.status().refusals);
    assert_eq!(alive(ctl), 0);
    p.remote().send(RemoteCmd::Play);
    let s = wait_for(p, "từ chối", |s| s.refusals == from.2 + 1);
    sleep(60);
    assert_eq!((opens(ctl), heard(ctl), alive(ctl)), (from.0, from.1, 0));
    assert_eq!((s.state, s.negotiated, s.error), (state, None, None));
}

#[test]
fn sleep_pauses_and_gives_the_device_back_in_every_mode() {
    with_timeout(40, || {
        for config in [SHARED, EXCLUSIVE, DOP] {
            for paused in [false, true] {
                let (p, bell, ctl) = new_player(config);
                open_all(&p, &["sacd.dsf", "b.flac"], true);
                p.send(Command::Play);
                playing(&p);
                if paused {
                    p.send(Command::Pause);
                    wait_for(&p, "tạm dừng", |s| s.state == PlayState::Paused);
                    sleep(60);
                }
                let before = p.status();
                let wire = before.negotiated.as_ref().map(|n| n.wire);
                let dop = config == DOP;
                assert_eq!(wire == Some(WireFormat::Dop), dop);

                fire(&bell, SLEEP);
                assert_eq!(alive(&ctl), 0, "callback trả về thì thiết bị đã được trả");
                let s = wait_for(&p, "ngủ", |s| s.slept);
                assert_eq!((s.volume, s.awaiting_play), (before.volume, false));
                assert!(s.position_frames >= before.position_frames);
                if paused {
                    assert_eq!(s.position_frames, before.position_frames);
                }
                stays_silent(&p, &ctl, PlayState::Paused);
                fire(&bell, WAKE);
                stays_silent(&p, &ctl, PlayState::Paused);

                p.send(Command::Play);
                let s = wait_for(&p, "phát lại", |s| {
                    s.state == PlayState::Playing && s.negotiated.is_some()
                });
                assert!(!s.slept && !s.remote_refused);
                let (at, rate) = (s.position_frames, s.info.expect("đã mở").sample_rate);
                let stop = p.status().position_frames;
                assert!(at >= before.position_frames && stop >= at);
                // Tín hiệu "người dùng đã trở lại" tới muộn, sau khi đã bấm Phát.
                let opened = opens(&ctl);
                fire(&bell, USER_BACK);
                let s = wait_for(&p, "vẫn phát", |s| {
                    s.position_frames > at + u64::from(rate) / 2
                });
                assert_eq!((s.state, opens(&ctl)), (PlayState::Playing, opened));
                assert!(!ctl.overload.load(Ordering::SeqCst));
            }
        }
    });
}

/// Mẫu đầu tiên sau khi phát lại phải đúng ở chỗ đã dừng, không phải chỉ con số trên màn hình.
#[test]
fn play_after_sleep_starts_at_the_saved_frame() {
    with_timeout(20, || {
        let (p, bell, ctl) = new_player(SHARED);
        open_all(&p, &["a.flac"], true);
        playing(&p);
        fire(&bell, SLEEP);
        let at = wait_for(&p, "ngủ", |s| s.slept).position_frames;
        let from = heard(&ctl);
        p.send(Command::Play);
        wait_for(&p, "phát lại", |s| {
            s.position_frames > at + u64::from(RATE) / 2
        });
        p.send(Command::Stop);
        wait_for(&p, "dừng", |s| s.state == PlayState::Stopped);
        // Nguồn giả: mẫu là (frame % 1000) / 2000. Qua đoạn ramp 5 ms thì đọc được số frame.
        let out = ctl.pcm_out.lock().expect("lock");
        let frames = out[from..].as_chunks::<2>().0;
        let start = frames.iter().position(|f| f[0] != 0.0).expect("có tiếng");
        let code = (f64::from(frames[start + 500][0]) / 0.25 * 2000.0).round() as i64;
        let want = (at as i64 + 500) % 1000;
        // Frame đầu của ramp có thể bằng 0 nên `start` lệch được một hai frame.
        let off = (code - want).rem_euclid(1000);
        assert!(off <= 2, "chờ {want}, nghe {code}");
    });
}

#[test]
fn sleep_while_stopped_only_blocks_play_from_outside() {
    with_timeout(20, || {
        let (p, bell, ctl) = new_player(EXCLUSIVE);
        open_all(&p, &["a.flac"], false);
        wait_for(&p, "mở", |s| s.info.is_some());
        fire(&bell, SLEEP);
        fire(&bell, WAKE);
        stays_silent(&p, &ctl, PlayState::Stopped);
        assert!(!p.status().slept);
        p.send(Command::Play);
        playing(&p);
    });
}

/// Đang mở bài đầu tiên, đang chuyển sang bài mở chậm, và đang mở bản DoP để phát.
#[test]
fn a_file_that_finishes_opening_after_sleep_stays_paused() {
    with_timeout(60, || {
        for (config, first, slow) in [
            (SHARED, None, "slow.flac"),
            (SHARED, Some("a.flac"), "slow.flac"),
            (DOP, None, "slow-sacd.dsf"),
            (DOP, Some("sacd.dsf"), "slow-sacd.dsf"),
        ] {
            let (p, bell, ctl) = new_player(config);
            ctl.slow_ms.store(500, Ordering::SeqCst);
            if let Some(name) = first {
                open_all(&p, &[name, slow], true);
                p.send(Command::Play);
                playing(&p);
                p.send(Command::Next);
            } else {
                open_all(&p, &[slow], false);
                if config == DOP {
                    // Bản PCM đã mở xong, bấm Phát thì mở thêm bản DoP.
                    wait_for(&p, "bản PCM", |s| s.info.is_some() && !s.opening);
                }
                p.send(Command::Play);
            }
            wait_for(&p, "đang mở", |s| {
                s.opening && s.state == PlayState::Playing
            });
            let opened = opens(&ctl);
            fire(&bell, SLEEP);
            assert_eq!(alive(&ctl), 0);
            fire(&bell, WAKE);
            let s = wait_for(&p, "mở xong", |s| !s.opening && s.info.is_some());
            assert!(s.slept && s.path.as_deref() == Some(Path::new(slow)));
            sleep(600);
            assert_eq!(opens(&ctl), opened);
            stays_silent(&p, &ctl, PlayState::Paused);
            p.send(Command::Play);
            playing(&p);
        }
    });
}

#[test]
fn waking_without_a_sleep_signal_pauses_once() {
    with_timeout(20, || {
        let (p, bell, ctl) = new_player(SHARED);
        open_all(&p, &["a.flac"], true);
        playing(&p);
        fire(&bell, WAKE);
        wait_for(&p, "tạm dừng", |s| {
            s.slept && s.state == PlayState::Paused
        });
        stays_silent(&p, &ctl, PlayState::Paused);
        p.send(Command::Play);
        playing(&p);
        // Lần ngủ sau có đủ tín hiệu: tín hiệu thức tới sau khi bấm Phát thì không ngắt nhạc.
        fire(&bell, SLEEP);
        wait_for(&p, "ngủ", |s| s.slept);
        p.send(Command::Play);
        wait_for(&p, "phát", |s| s.state == PlayState::Playing);
        let opened = opens(&ctl);
        fire(&bell, WAKE);
        fire(&bell, USER_BACK);
        let from = p.status().position_frames;
        let s = wait_for(&p, "vẫn phát", |s| {
            s.position_frames > from + u64::from(RATE)
        });
        assert_eq!((s.slept, opens(&ctl)), (false, opened));
    });
}

/// Chưa được phát (DoP vừa bật) thì ngủ dậy vẫn chưa được, và lời nhắc cũ còn nguyên.
#[test]
fn sleep_keeps_the_wait_for_play_after_a_config_change() {
    with_timeout(20, || {
        let (p, bell, ctl) = new_player(DOP);
        open_all(&p, &["sacd.dsf"], true);
        wait_for(&p, "mở", |s| s.info.is_some());
        fire(&bell, SLEEP);
        fire(&bell, WAKE);
        stays_silent(&p, &ctl, PlayState::Stopped);
        assert!(p.status().awaiting_play);
    });
}

/// Driver nhả thiết bị quá chậm, và app đóng đúng lúc callback đang chờ: không bên nào chờ mãi.
#[test]
fn the_callback_never_waits_longer_than_allowed() {
    with_timeout(20, || {
        let (p, bell, ctl) = new_player(SHARED);
        open_all(&p, &["a.flac"], true);
        playing(&p);
        ctl.extra_ms.store(1500, Ordering::SeqCst);
        sleep(50);
        let bell = Arc::new(bell);
        let far = bell.clone();
        let waiting = thread::spawn(move || {
            let t = Instant::now();
            fire(&far, SLEEP);
            t.elapsed()
        });
        sleep(100);
        drop(p);
        let took = waiting.join().expect("join");
        assert!(took >= SLEEP_WAIT && took < SLEEP_WAIT * 2, "{took:?}");
        // Player đã đóng: không chờ gì.
        let t = Instant::now();
        fire(&bell, SLEEP);
        fire(&bell, WAKE);
        assert!(t.elapsed() < SLEEP_WAIT / 2);
    });
}

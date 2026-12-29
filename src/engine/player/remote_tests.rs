//! Lệnh từ phím media: điều khiển được mọi thứ, trừ việc phát ra tiếng khi người dùng cần nhìn thấy
//! app trước.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use super::fakes::{self, FakeCtl, RATE};
use super::tests::{ids, open_all, opens, set_dop, wait_for, with_timeout};
use super::*;

/// Player đã được app cho phép nhận lệnh Phát từ ngoài.
fn new_player(volume: f32) -> (Player, Arc<FakeCtl>) {
    let ctl = Arc::new(FakeCtl::default());
    let config = OutputConfig::default();
    let p = Player::new(fakes::backends(&ctl), volume, None, config);
    p.send(Command::HoldRemote(false));
    (p, ctl)
}

fn is_playing(p: &Player, name: &str) -> PlayerStatus {
    wait_for(p, name, |s| {
        let at = s.path.as_deref() == Some(Path::new(name));
        at && s.state == PlayState::Playing && s.position_frames > 0
    })
}

/// Gửi mọi lệnh từ ngoài rồi bấm Phát: không output nào được mở, không mẫu nào ra thiết bị.
fn nothing_from_outside_makes_sound(p: &Player, ctl: &FakeCtl, what: &str) {
    let before = p.status();
    let (opened, item) = (opens(ctl), ids(p)[0]);
    let heard = ctl.pcm_out.lock().expect("lock").len() + ctl.dop_out.lock().expect("lock").len();
    for cmd in [
        RemoteCmd::Play,
        RemoteCmd::Next,
        RemoteCmd::Play,
        RemoteCmd::Previous,
        RemoteCmd::Seek { item, secs: 9.0 },
        RemoteCmd::Pause,
        RemoteCmd::Play,
        RemoteCmd::Stop,
        RemoteCmd::Play,
    ] {
        p.remote().send(cmd);
    }
    let s = wait_for(p, what, |s| s.refusals == before.refusals + 4);
    thread::sleep(Duration::from_millis(60));
    let heard_now =
        ctl.pcm_out.lock().expect("lock").len() + ctl.dop_out.lock().expect("lock").len();
    assert_eq!((opens(ctl), heard_now), (opened, heard), "{what}");
    assert!(s.remote_refused && s.state != PlayState::Playing, "{what}");
    let now = p.status();
    assert_eq!(now.awaiting_play, before.awaiting_play, "{what}");
    assert_eq!(now.volume, before.volume, "{what}: gain không đổi");
}

#[test]
fn media_keys_control_playback() {
    with_timeout(20, || {
        let (p, _ctl) = new_player(1.0);
        let far = p.remote();
        open_all(&p, &["a.flac", "b.flac"], false);
        wait_for(&p, "mở", |s| s.info.is_some());
        far.send(RemoteCmd::Play);
        is_playing(&p, "a.flac");
        far.send(RemoteCmd::Play);
        far.send(RemoteCmd::Next);
        is_playing(&p, "b.flac");
        let [a, b] = ids(&p)[..] else {
            panic!("hai bài")
        };
        // Tua cho bài vừa qua thì bỏ, cho bài đang nghe thì theo.
        far.send(RemoteCmd::Seek {
            item: b,
            secs: 20.0,
        });
        far.send(RemoteCmd::Seek {
            item: a,
            secs: 50.0,
        });
        let s = wait_for(&p, "tua", |s| s.position_secs() >= 20.0);
        assert!(s.position_secs() < 30.0);
        far.send(RemoteCmd::Pause);
        wait_for(&p, "tạm dừng", |s| s.state == PlayState::Paused);
        far.send(RemoteCmd::Play);
        is_playing(&p, "b.flac");
        far.send(RemoteCmd::Stop);
        let s = wait_for(&p, "dừng", |s| s.state == PlayState::Stopped);
        assert_eq!((s.refusals, s.remote_refused), (0, false));
    });
}

/// DoP đã bật lúc mở app, bật giữa chừng, và đổi Exclusive.
#[test]
fn play_from_outside_waits_for_play_in_the_app() {
    with_timeout(30, || {
        let ctl = Arc::new(FakeCtl::default());
        ctl.record.store(true, Ordering::SeqCst);
        let config = OutputConfig {
            exclusive: true,
            dop_max: Some(64),
        };
        let p = Player::new(fakes::backends(&ctl), 0.25, Some("dac".into()), config);
        p.send(Command::HoldRemote(false));
        open_all(&p, &["a.flac", "sacd.dsf"], true);
        let s = wait_for(&p, "mở", |s| s.info.is_some());
        assert!(s.awaiting_play && s.volume == 1.0);
        nothing_from_outside_makes_sound(&p, &ctl, "vừa mở app với DoP");

        p.send(Command::Play);
        let s = wait_for(&p, "phát", |s| s.state == PlayState::Playing);
        assert!(!s.remote_refused && !s.awaiting_play);
        for (dop, volume) in [(None, 0.25), (Some(64), 1.0)] {
            p.send(set_dop(Some("dac"), dop));
            let s = wait_for(&p, "chờ bấm Phát", |s| s.awaiting_play);
            assert_eq!(s.volume, volume);
            nothing_from_outside_makes_sound(&p, &ctl, "vừa đổi cấu hình");
            // Bấm Phát trong app rồi thì phím media lại dùng được.
            p.send(Command::Play);
            wait_for(&p, "phát", |s| s.state == PlayState::Playing);
            p.remote().send(RemoteCmd::Pause);
            wait_for(&p, "tạm dừng", |s| s.state == PlayState::Paused);
            p.remote().send(RemoteCmd::Play);
            let s = wait_for(&p, "phát", |s| s.state == PlayState::Playing);
            assert!(!s.remote_refused);
        }
        assert!(!ctl.overload.load(Ordering::SeqCst));
    });
}

#[test]
fn play_from_outside_is_refused_after_the_device_is_lost() {
    with_timeout(30, || {
        // Rút DAC, và luồng output chết (có máy báo như vậy khi ngủ rồi thức).
        for (what, paused) in [("lose", false), ("fail", false), ("lose", true)] {
            let (p, ctl) = new_player(1.0);
            ctl.record.store(true, Ordering::SeqCst);
            open_all(&p, &["a.flac", "b.flac"], true);
            is_playing(&p, "a.flac");
            if paused {
                p.send(Command::Pause);
                wait_for(&p, "tạm dừng", |s| s.state == PlayState::Paused);
            }
            let flag = if what == "lose" { &ctl.lose } else { &ctl.fail };
            flag.store(true, Ordering::SeqCst);
            let s = wait_for(&p, "mất thiết bị", |s| s.error.is_some());
            assert_eq!((s.state, s.awaiting_play), (PlayState::Paused, false));
            nothing_from_outside_makes_sound(&p, &ctl, what);

            // Trong app thì như trước: bấm một lần là phát.
            p.send(Command::Play);
            let s = wait_for(&p, "phát", |s| s.state == PlayState::Playing);
            assert!(!s.remote_refused);
            p.send(Command::Pause);
            wait_for(&p, "tạm dừng", |s| s.state == PlayState::Paused);
            p.remote().send(RemoteCmd::Play);
            wait_for(&p, "phát từ ngoài", |s| s.state == PlayState::Playing);
        }
    });
}

/// Máy ngủ rồi thức mà thiết bị vẫn còn: chỉ lệnh Phát từ ngoài bị chặn, mọi thứ khác giữ nguyên.
#[test]
fn play_from_outside_is_refused_after_sleep() {
    with_timeout(30, || {
        for state in [PlayState::Stopped, PlayState::Paused, PlayState::Playing] {
            let (p, ctl) = new_player(0.25);
            ctl.record.store(true, Ordering::SeqCst);
            open_all(&p, &["a.flac", "b.flac"], state != PlayState::Stopped);
            wait_for(&p, "mở", |s| s.info.is_some());
            if state != PlayState::Stopped {
                is_playing(&p, "a.flac");
            }
            if state == PlayState::Paused {
                p.send(Command::Pause);
            }
            let before = wait_for(&p, "trạng thái đầu", |s| s.state == state);
            let opened = opens(&ctl);

            p.sleep_bell().ring();
            if state == PlayState::Playing {
                // Không ngắt nhạc; phím Phát lúc đang phát thì không làm gì.
                p.remote().send(RemoteCmd::Play);
                let from = before.position_frames;
                wait_for(&p, "vẫn phát", |s| {
                    s.position_frames > from + u64::from(RATE)
                });
            } else {
                thread::sleep(Duration::from_millis(60));
            }
            let s = p.status();
            assert_eq!((s.state, opens(&ctl)), (state, opened));
            assert_eq!(s.negotiated, before.negotiated);
            assert_eq!((s.volume, s.awaiting_play), (before.volume, false));
            assert!(s.error.is_none() && !s.remote_refused && s.refusals == 0);

            if state == PlayState::Playing {
                p.remote().send(RemoteCmd::Pause);
                wait_for(&p, "tạm dừng", |s| s.state == PlayState::Paused);
                thread::sleep(Duration::from_millis(60));
            }
            nothing_from_outside_makes_sound(&p, &ctl, "vừa thức");

            p.send(Command::Play);
            let s = wait_for(&p, "phát", |s| s.state == PlayState::Playing);
            assert!(!s.remote_refused);
            p.remote().send(RemoteCmd::Pause);
            wait_for(&p, "tạm dừng", |s| s.state == PlayState::Paused);
            p.remote().send(RemoteCmd::Play);
            wait_for(&p, "phát từ ngoài", |s| s.state == PlayState::Playing);
        }
    });
}

/// Rút DAC lúc đang dừng: lần phát từ ngoài đầu tiên lỗi, cắm lại rồi bấm nữa thì vẫn im.
#[test]
fn a_device_missing_when_opened_counts_as_lost() {
    with_timeout(20, || {
        let (p, ctl) = new_player(1.0);
        open_all(&p, &["a.flac"], false);
        wait_for(&p, "mở", |s| s.info.is_some());
        ctl.refuse_open.store(true, Ordering::SeqCst);
        p.remote().send(RemoteCmd::Play);
        wait_for(&p, "báo lỗi", |s| s.error.is_some());
        ctl.refuse_open.store(false, Ordering::SeqCst);
        nothing_from_outside_makes_sound(&p, &ctl, "vừa cắm lại");
        // Chọn bài trong app cũng là cho phát trong app.
        let id = ids(&p)[0];
        p.send(Command::Jump { id, autoplay: true });
        assert!(!is_playing(&p, "a.flac").remote_refused);
    });
}

#[test]
fn play_from_outside_is_held_until_the_app_allows_it() {
    with_timeout(20, || {
        let ctl = Arc::new(FakeCtl::default());
        let config = OutputConfig::default();
        let p = Player::new(fakes::backends(&ctl), 1.0, None, config);
        open_all(&p, &["a.flac", "b.flac"], false);
        wait_for(&p, "mở", |s| s.info.is_some());
        nothing_from_outside_makes_sound(&p, &ctl, "app chưa biết thiết bị");
        p.send(Command::HoldRemote(false));
        p.remote().send(RemoteCmd::Play);
        is_playing(&p, "a.flac");
        // Chặn lại giữa chừng (mở hộp "Thử DoP") thì không ngắt nhạc.
        p.send(Command::HoldRemote(true));
        let from = p.status().position_frames;
        wait_for(&p, "vẫn phát", |s| {
            s.position_frames > from + u64::from(RATE)
        });
        p.send(Command::Stop);
        wait_for(&p, "dừng", |s| s.state == PlayState::Stopped);
        nothing_from_outside_makes_sound(&p, &ctl, "đang thử DoP");
    });
}

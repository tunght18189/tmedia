//! File mở từ ngoài cửa sổ: phát ngay như bình thường, trừ khi máy vừa ngủ hoặc vừa mất thiết bị.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use super::fakes::{self, FakeCtl};
use super::tests::{ids, open_all, opens, wait_for, with_timeout};
use super::*;

const DOP: OutputConfig = OutputConfig {
    exclusive: true,
    dop_max: Some(64),
};

fn new_player(config: OutputConfig) -> (Player, Arc<FakeCtl>) {
    let ctl = Arc::new(FakeCtl::default());
    let p = Player::new(fakes::backends(&ctl), 0.25, Some("dac".into()), config);
    p.send(Command::HoldRemote(false));
    (p, ctl)
}

fn open_outside(p: &Player, names: &[&str]) {
    p.send(Command::OpenOutside {
        paths: names.iter().map(Into::into).collect(),
        autoplay: true,
        slept: false,
    });
}

fn playing(p: &Player, name: &str) -> PlayerStatus {
    wait_for(p, name, |s| {
        let at = s.path.as_deref() == Some(Path::new(name));
        at && s.state == PlayState::Playing && s.position_frames > 0
    })
}

#[test]
fn files_from_outside_play_at_once_and_late_ones_join() {
    with_timeout(20, || {
        let (p, ctl) = new_player(OutputConfig::default());
        open_all(&p, &["old.flac"], true);
        playing(&p, "old.flac");
        open_outside(&p, &["2.flac", "10.flac"]);
        let s = playing(&p, "2.flac");
        assert!(s.queue.can_restore && !s.open_held);
        let opened = opens(&ctl);
        p.send(Command::JoinOutside(vec!["1.flac".into(), "3.flac".into()]));
        let s = wait_for(&p, "chèn", |s| s.queue.items.len() == 4);
        let names: Vec<_> = s.queue.items.iter().map(|i| i.path.to_path_buf()).collect();
        let want = ["1.flac", "2.flac", "3.flac", "10.flac"].map(PathBuf::from);
        assert_eq!(names, want);
        assert_eq!((s.state, opens(&ctl)), (PlayState::Playing, opened));
        p.send(Command::RestoreQueue);
        let s = wait_for(&p, "lấy lại", |s| s.queue.items.len() == 1);
        assert_eq!(&*s.queue.items[0].path, Path::new("old.flac"));
    });
}

#[test]
fn files_from_outside_wait_after_sleep_or_a_lost_device() {
    with_timeout(60, || {
        for config in [OutputConfig::default(), DOP] {
            for (cause, was) in [
                ("ngủ", PlayState::Playing),
                ("ngủ", PlayState::Stopped),
                ("rút DAC", PlayState::Playing),
            ] {
                let what = format!("{cause}, {was:?}, {config:?}");
                let (p, ctl) = new_player(config);
                open_all(&p, &["sacd.dsf"], false);
                p.send(Command::Play);
                playing(&p, "sacd.dsf");
                if was == PlayState::Stopped {
                    p.send(Command::Stop);
                    wait_for(&p, "dừng", |s| s.state == PlayState::Stopped);
                }
                if cause == "ngủ" {
                    p.sleep_bell().sleeping();
                } else {
                    ctl.lose.store(true, Ordering::SeqCst);
                    wait_for(&p, "mất thiết bị", |s| s.error.is_some());
                }
                let (opened, gain) = (opens(&ctl), p.status().volume);

                open_outside(&p, &["a-sacd.dsf", "b.flac"]);
                let s = wait_for(&p, &what, |s| s.open_held && s.info.is_some());
                p.send(Command::JoinOutside(vec!["c.flac".into()]));
                p.remote().send(RemoteCmd::Play);
                let s2 = wait_for(&p, "từ chối", |s| s.refusals == 1);
                thread::sleep(Duration::from_millis(60));
                assert_eq!(opens(&ctl), opened, "{what}");
                assert_eq!(
                    (s.state, s2.state),
                    (PlayState::Stopped, PlayState::Stopped)
                );
                assert_eq!(s2.path.as_deref(), Some(Path::new("a-sacd.dsf")), "{what}");
                assert_eq!((s2.volume, s2.awaiting_play), (gain, false), "{what}");
                assert!(s2.queue.can_restore && s2.queue.items.len() == 3);

                // Bấm Phát trong app thì phát, và lần mở sau từ ngoài lại tự phát.
                p.send(Command::TogglePause);
                let s = playing(&p, "a-sacd.dsf");
                assert!(!s.open_held && !s.slept);
                open_outside(&p, &["d.flac"]);
                playing(&p, "d.flac");
            }
        }
    });
}

/// Máy ngủ trong lúc file đang được chuyển, và người dùng đã kịp bấm Phát bài cũ.
#[test]
fn files_that_travelled_through_a_sleep_do_not_play() {
    with_timeout(20, || {
        let (p, _ctl) = new_player(OutputConfig::default());
        open_all(&p, &["old.flac"], true);
        playing(&p, "old.flac");
        p.send(Command::OpenOutside {
            paths: vec!["a.flac".into()],
            autoplay: true,
            slept: true,
        });
        let s = wait_for(&p, "chờ", |s| s.open_held && s.info.is_some());
        assert_eq!((s.state, s.negotiated), (PlayState::Stopped, None));
        p.send(Command::Play);
        playing(&p, "a.flac");
    });
}

/// Trong app thì như cũ: nhấp đúp hay mở file là đủ để phát lại.
#[test]
fn opening_inside_the_app_still_plays_after_sleep() {
    with_timeout(20, || {
        let (p, _ctl) = new_player(DOP);
        // DoP vừa bật: mở từ đâu cũng phải chờ bấm Phát.
        open_outside(&p, &["a.flac"]);
        let s = wait_for(&p, "mở", |s| s.info.is_some());
        assert!(s.awaiting_play && s.state == PlayState::Stopped && !s.open_held);
        p.send(Command::Play);
        playing(&p, "a.flac");
        p.sleep_bell().sleeping();
        open_outside(&p, &["b.flac", "c.flac"]);
        wait_for(&p, "chờ", |s| s.open_held);
        let id = ids(&p)[1];
        p.send(Command::Jump { id, autoplay: true });
        assert!(!playing(&p, "c.flac").open_held);
        p.sleep_bell().sleeping();
        open_all(&p, &["d.flac"], true);
        playing(&p, "d.flac");
    });
}

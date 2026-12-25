//! Test mở file chậm: nguồn giả tên "slow" mở mất [`SLOW_MS`]; lệnh phải có tác dụng ngay, và kết
//! quả tới muộn của bài đã bỏ không được phát. Mỗi test chạy cho cả PCM và DoP.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use super::fakes::FakeCtl;
use super::gapless_tests::{heard, player, tags};
use super::tests::{ids, open_all, opens, set_dop, wait_for, with_timeout};
use super::*;

const SLOW_MS: u64 = 2000;
/// Lệnh phải thấy kết quả trong chừng này, ngắn hơn hẳn [`SLOW_MS`].
const PROMPT: Duration = Duration::from_millis(800);

fn slow_player(dop: bool) -> (Player, Arc<FakeCtl>) {
    let (p, ctl) = player(dop);
    ctl.slow_ms.store(SLOW_MS as usize, Ordering::SeqCst);
    (p, ctl)
}

fn both(f: impl Fn(bool) + Send + 'static) {
    with_timeout(60, move || {
        for dop in [false, true] {
            f(dop);
        }
    });
}

fn is(s: &PlayerStatus, name: &str) -> bool {
    s.path.as_ref().is_some_and(|p| p.to_string_lossy() == name)
}

fn playing(p: &Player, name: &str) -> PlayerStatus {
    wait_for(p, name, |s| {
        s.state == PlayState::Playing && is(s, name) && !s.opening && s.position_frames > 0
    })
}

fn opening(p: &Player, name: &str) -> PlayerStatus {
    let t = Instant::now();
    let s = wait_for(p, "đang mở", |s| s.opening && is(s, name));
    assert!(t.elapsed() < PROMPT);
    s
}

/// Số lần mở file có tên này.
fn file_opens(ctl: &FakeCtl, name: &str) -> usize {
    let all = ctl.source_opens.lock().expect("lock");
    all.iter().filter(|n| *n == name).count()
}

fn sleep(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}

/// Bài đang nghe rồi tới một bài mở chậm rồi một bài thường.
const LIST: [&str; 3] = ["@1-sacd", "@2-slow-sacd", "@3-sacd"];

#[test]
fn waiting_is_silent_shown_and_keeps_the_output() {
    both(|dop| {
        let (p, ctl) = slow_player(dop);
        open_all(&p, &LIST, true);
        p.send(Command::Play);
        playing(&p, LIST[0]);
        p.send(Command::Next);
        let s = opening(&p, LIST[1]);
        assert_eq!((s.state, s.info), (PlayState::Playing, None));
        // Tiếng bài cũ ngắt ngay, không phát tiếp phần còn trong ring.
        sleep(100);
        let silent = |ctl: &FakeCtl| match dop {
            true => ctl.dop_out.lock().expect("lock").len(),
            false => ctl.pcm_out.lock().expect("lock").len(),
        };
        let from = silent(&ctl);
        sleep(300);
        if dop {
            let out = ctl.dop_out.lock().expect("lock");
            assert!(out.len() > from && out[from..].iter().all(|w| w & 0xFFFF == 0x6969));
        } else {
            let out = ctl.pcm_out.lock().expect("lock");
            assert!(out.len() > from && out[from..].iter().all(|s| *s == 0.0));
        }
        let s = playing(&p, LIST[1]);
        assert_eq!((s.error, s.notice, s.underruns), (None, None, 0));
        assert_eq!(opens(&ctl), 1, "cùng định dạng: giữ output");
        // `heard` kiểm luôn marker DoP không đứt nhịp suốt lúc chờ.
        assert_eq!(tags(&heard(&ctl, dop)), [1, 2]);
        assert!(!ctl.overload.load(Ordering::SeqCst));
    });
}

#[test]
fn next_while_opening_wins_and_the_late_result_is_dropped() {
    both(|dop| {
        let (p, ctl) = slow_player(dop);
        open_all(&p, &LIST, true);
        p.send(Command::Play);
        playing(&p, LIST[0]);
        p.send(Command::Next);
        opening(&p, LIST[1]);
        let t = Instant::now();
        p.send(Command::Next);
        playing(&p, LIST[2]);
        assert!(t.elapsed() < PROMPT, "{:?}", t.elapsed());
        // Chờ quá lúc bài 2 mở xong.
        sleep(SLOW_MS + 200);
        let s = p.status();
        assert!(is(&s, LIST[2]) && s.state == PlayState::Playing);
        assert_eq!(tags(&heard(&ctl, dop)), [1, 3]);

        // Chọn đích danh một bài khác cũng vậy.
        p.send(Command::Previous);
        p.send(Command::Jump {
            id: ids(&p)[1],
            autoplay: true,
        });
        opening(&p, LIST[1]);
        let t = Instant::now();
        p.send(Command::Jump {
            id: ids(&p)[0],
            autoplay: true,
        });
        playing(&p, LIST[0]);
        assert!(t.elapsed() < PROMPT);
    });
}

#[test]
fn stop_while_opening_never_plays_until_asked() {
    both(|dop| {
        let (p, ctl) = slow_player(dop);
        open_all(&p, &LIST[..2], true);
        p.send(Command::Play);
        playing(&p, LIST[0]);
        p.send(Command::Next);
        opening(&p, LIST[1]);
        let t = Instant::now();
        p.send(Command::Stop);
        wait_for(&p, "dừng", |s| {
            s.state == PlayState::Stopped && !s.opening
        });
        wait_for(&p, "trả thiết bị", |_| {
            ctl.alive.load(Ordering::SeqCst) == 0
        });
        assert!(t.elapsed() < PROMPT);
        sleep(SLOW_MS + 200);
        assert_eq!(p.status().state, PlayState::Stopped);
        assert_eq!(opens(&ctl), 1);
        p.send(Command::Play);
        playing(&p, LIST[1]);
        assert_eq!(tags(&heard(&ctl, false)).len(), if dop { 0 } else { 2 });
    });
}

#[test]
fn pause_while_opening_opens_paused() {
    both(|dop| {
        let (p, _ctl) = slow_player(dop);
        open_all(&p, &LIST[..2], true);
        p.send(Command::Play);
        playing(&p, LIST[0]);
        p.send(Command::Next);
        opening(&p, LIST[1]);
        p.send(Command::Pause);
        let s = wait_for(&p, "tạm dừng", |s| s.state == PlayState::Paused);
        assert!(s.opening);
        wait_for(&p, "mở xong", |s| !s.opening && s.info.is_some());
        sleep(100);
        let s = p.status();
        assert_eq!((s.state, s.position_frames), (PlayState::Paused, 0));
        p.send(Command::Play);
        playing(&p, LIST[1]);
    });
}

#[test]
fn next_track_waits_for_the_preload_already_running() {
    both(|dop| {
        // Bài 1 hết, hoặc người dùng bấm Kế, trước khi bài 2 mở sẵn xong.
        for press in [false, true] {
            let (p, ctl) = slow_player(dop);
            // Phát thử trước để output đã ở dạng cần dùng khi mở sẵn.
            open_all(&p, &["@1-short-sacd", "@2-slow-sacd"], !press);
            if press {
                ctl.stall.store(true, Ordering::SeqCst);
            }
            p.send(Command::Play);
            if press {
                wait_for(&p, "đang mở sẵn", |_| {
                    file_opens(&ctl, "@2-slow-sacd") > 0
                });
                ctl.stall.store(false, Ordering::SeqCst);
                p.send(Command::Next);
            }
            let s = playing(&p, "@2-slow-sacd");
            assert_eq!(s.underruns, 0);
            // DoP: bản PCM rồi bản DoP, mỗi bản một lần.
            let want = if dop { 2 } else { 1 };
            assert_eq!(file_opens(&ctl, "@2-slow-sacd"), want, "press = {press}");
            assert_eq!(opens(&ctl), 1);
        }
    });
}

#[test]
fn slow_bad_file_is_skipped_and_removed_track_is_not_played() {
    both(|dop| {
        let (p, ctl) = slow_player(dop);
        // Không dùng bài 3 ở đây: nó bị ngắt giữa chừng, và 3 * TAG_STEP chia hết cho độ dài ramp
        // nên mẫu đang nhỏ dần có thể trông như một số frame thật.
        open_all(
            &p,
            &["@1-sacd", "slow-missing", "@2-slow-sacd", "@5-sacd"],
            true,
        );
        p.send(Command::Play);
        playing(&p, "@1-sacd");
        p.send(Command::Next);
        opening(&p, "slow-missing");
        let s = opening_after(&p, "@2-slow-sacd");
        assert!(s.notice.is_some_and(|n| n.contains("slow-missing")));
        // Xoá bài đang mở: sang bài sau nó ngay.
        let t = Instant::now();
        p.send(Command::Remove(vec![ids(&p)[2]]));
        playing(&p, "@5-sacd");
        assert!(t.elapsed() < PROMPT);
        // Xoá hết khi đang mở: dừng, không phát gì nữa.
        open_all(&p, &["@4-slow-sacd"], true);
        opening(&p, "@4-slow-sacd");
        p.send(Command::ClearQueue);
        wait_for(&p, "dừng", |s| {
            s.state == PlayState::Stopped && !s.opening
        });
        sleep(SLOW_MS + 200);
        let s = p.status();
        assert_eq!((s.state, s.path), (PlayState::Stopped, None));
        assert!(!tags(&heard_any(&ctl, dop)).contains(&4));
    });
}

/// Như [`opening`] nhưng phải chờ bài trước mở hỏng xong.
fn opening_after(p: &Player, name: &str) -> PlayerStatus {
    wait_for(p, "bài sau bài lỗi", |s| s.opening && is(s, name))
}

/// Số bài đã nghe; output có thể đã mở lại nên không kiểm nhịp marker qua các lần mở.
fn heard_any(ctl: &FakeCtl, dop: bool) -> Vec<super::gapless_tests::Run> {
    if dop {
        let mut out = ctl.dop_out.lock().expect("lock");
        let tags: Vec<u32> = out.iter().map(|w| (w & 0xFFFF) >> 12).collect();
        assert!(!tags.contains(&4));
        out.clear();
    }
    heard(ctl, dop)
}

/// Lần phát DoP đầu tiên mở bản PCM rồi bản DoP: cả hai lần chờ đều không được chặn lệnh.
#[test]
fn switching_to_dop_does_not_block_commands() {
    with_timeout(60, || {
        let (p, ctl) = slow_player(true);
        open_all(&p, &LIST[1..], true);
        p.send(Command::Play);
        let s = wait_for(&p, "đang mở bản DoP", |s| {
            s.opening && s.info.is_some()
        });
        assert_eq!((s.state, opens(&ctl)), (PlayState::Playing, 0));
        p.send(Command::Next);
        playing(&p, LIST[2]);

        // Dừng đúng lúc đó: không mở thiết bị nữa.
        p.send(Command::Stop);
        p.send(Command::Previous);
        p.send(Command::Play);
        wait_for(&p, "đang mở bản DoP", |s| {
            s.opening && s.info.is_some() && is(s, LIST[1])
        });
        let n = opens(&ctl);
        p.send(Command::Stop);
        wait_for(&p, "dừng", |s| {
            s.state == PlayState::Stopped && !s.opening
        });
        sleep(SLOW_MS + 200);
        assert_eq!((p.status().state, opens(&ctl)), (PlayState::Stopped, n));

        // Tắt DoP đúng lúc đó: chờ người dùng bấm Phát, rồi phát PCM.
        p.send(Command::Play);
        wait_for(&p, "đang mở bản DoP", |s| s.opening);
        p.send(set_dop(Some("dac"), None));
        let s = wait_for(&p, "giữ lại", |s| s.awaiting_play);
        assert_eq!(s.state, PlayState::Paused);
        sleep(SLOW_MS + 200);
        assert_eq!((p.status().state, opens(&ctl)), (PlayState::Paused, n));
        p.send(Command::Play);
        let s = playing(&p, LIST[1]);
        assert_eq!(s.negotiated.map(|n| n.wire), Some(WireFormat::Pcm));
        assert!(!ctl.overload.load(Ordering::SeqCst));
    });
}

/// Bật DoP khi đang chờ mở: không bài nào được tự phát ở mức tối đa.
#[test]
fn turning_dop_on_while_opening_waits_for_play() {
    with_timeout(60, || {
        let (p, ctl) = slow_player(false);
        p.send(Command::SetVolume(0.2));
        open_all(&p, &LIST[1..], true);
        opening(&p, LIST[1]);
        p.send(set_dop(Some("dac"), Some(64)));
        let s = wait_for(&p, "giữ lại", |s| s.awaiting_play);
        assert_eq!(s.state, PlayState::Paused);
        wait_for(&p, "mở xong", |s| !s.opening);
        sleep(200);
        assert_eq!((p.status().state, opens(&ctl)), (PlayState::Paused, 0));
        p.send(Command::Play);
        let s = playing(&p, LIST[1]);
        assert_eq!(s.negotiated.map(|n| n.wire), Some(WireFormat::Dop));
        assert_eq!(s.volume, 1.0);
    });
}

/// Rút thiết bị khi đang chờ mở: tạm dừng, không tự phát lại.
#[test]
fn losing_the_device_while_opening_pauses() {
    both(|dop| {
        let (p, ctl) = slow_player(dop);
        open_all(&p, &LIST, true);
        p.send(Command::Play);
        playing(&p, LIST[0]);
        p.send(Command::Next);
        opening(&p, LIST[1]);
        ctl.lose.store(true, Ordering::SeqCst);
        let s = wait_for(&p, "mất thiết bị", |s| s.error.is_some());
        assert_eq!(s.state, PlayState::Paused);
        let s = wait_for(&p, "mở xong", |s| !s.opening);
        assert_eq!(s.error, Some(PlayerError::DeviceLost));
        assert_eq!((s.state, opens(&ctl)), (PlayState::Paused, 1));
    });
}

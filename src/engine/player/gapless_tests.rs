//! Test nối bài: output giả ghi lại mọi mẫu, nguồn giả ghi số bài và số frame vào từng mẫu, nên
//! biết chắc đang nghe bài nào, frame nào.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use super::fakes::{self, FakeCtl, RATE, TAG_STEP};
use super::queue::Rng;
use super::tests::{ids, open_all, opens, random_seed, set_dop, wait_for, with_timeout};
use super::*;
use crate::engine::decode::testutil::{DsfSpec, bit_slice, dsf_bytes, noise_bytes};
use crate::engine::decode::{Block, ReadStatus};
use crate::engine::gapless_files;

/// "mid" và "short" của nguồn giả, tính bằng frame của bản PCM.
const MID: usize = RATE as usize * 3 / 2;
const SHORT: usize = RATE as usize / 20;

/// Một đoạn liền tiếng của một bài.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Run {
    tag: u32,
    frames: usize,
    /// Có im lặng ngay trước đoạn này.
    gap: bool,
}

pub(super) fn player(dop: bool) -> (Player, Arc<FakeCtl>) {
    let ctl = Arc::new(FakeCtl::default());
    ctl.record.store(true, Ordering::SeqCst);
    let p = Player::new(fakes::backends(&ctl), 1.0, None, OutputConfig::default());
    if dop {
        p.send(set_dop(Some("dac"), Some(64)));
        p.send(Command::Play);
    }
    (p, ctl)
}

/// Độ dài thật ở output: DoP của nguồn giả chạy nhanh gấp 4.
fn len(dop: bool, frames: usize) -> usize {
    frames * if dop { 4 } else { 1 }
}

/// Các đoạn đã nghe. Trong một đoạn, frame phải liền nhau (trừ lúc đang ramp thì không đọc được).
pub(super) fn heard(ctl: &FakeCtl, dop: bool) -> Vec<Run> {
    // (bài, số frame nếu đọc được, chu kỳ của số frame); `None` là im lặng.
    let frames: Vec<Option<(u32, Option<u32>, u32)>> = if dop {
        let out = ctl.dop_out.lock().expect("lock");
        let frames = out.as_chunks::<2>().0;
        for (i, f) in frames.iter().enumerate().skip(1) {
            assert_ne!(f[0] >> 16, frames[i - 1][0] >> 16, "marker đứt nhịp ở {i}");
        }
        let words = frames.iter().map(|f| f[0] & 0xFFFF);
        words
            .map(|w| (w != 0x6969).then_some((w >> 12, Some(w & 0xFFF), 0x1000)))
            .collect()
    } else {
        let out = ctl.pcm_out.lock().expect("lock");
        out.as_chunks::<2>()
            .0
            .iter()
            .map(|&[l, r]| {
                (l != 0.0 && r != 0.0).then(|| {
                    let tag = (l / r).log2().round() as u32;
                    let code = l * (1 << 23) as f32;
                    let frame = code.round() as u32;
                    let exact = code.fract() == 0.0 && frame / TAG_STEP == tag;
                    (tag, exact.then_some(frame % TAG_STEP), TAG_STEP)
                })
            })
            .collect()
    };
    let mut runs: Vec<Run> = Vec::new();
    let (mut gap, mut last) = (false, None);
    for f in frames {
        let Some((tag, frame, wrap)) = f else {
            (gap, last) = (true, None);
            continue;
        };
        match runs.last_mut() {
            Some(r) if r.tag == tag && !gap && frame != Some(0) => r.frames += 1,
            // Vòng đếm của DoP quay về 0 giữa bài.
            Some(r) if r.tag == tag && !gap && last == Some(wrap - 1) => r.frames += 1,
            _ => {
                runs.push(Run {
                    tag,
                    frames: 1,
                    gap,
                });
                last = None;
            }
        }
        if let (Some(a), Some(b)) = (last, frame) {
            assert_eq!((a + 1) % wrap, b, "bài {tag}: frame không liền");
        }
        last = frame;
        gap = false;
    }
    runs
}

/// Để hỏi lặp lại khi đang phát: nghỉ giữa hai lần, vì [`heard`] giữ khoá làm output giả đứng chờ.
fn run_count(ctl: &FakeCtl, dop: bool) -> usize {
    thread::sleep(Duration::from_millis(100));
    heard(ctl, dop).len()
}

pub(super) fn tags(runs: &[Run]) -> Vec<u32> {
    runs.iter().map(|r| r.tag).collect()
}

pub(super) fn finished(p: &Player) -> PlayerStatus {
    wait_for(p, "phát hết", |s| {
        s.state == PlayState::Stopped && s.info.is_some() && s.negotiated.is_none()
    })
}

/// Mở danh sách với output đứng yên, chờ tới khi `frames` frame đã nằm trong ring.
fn open_frozen(p: &Player, ctl: &FakeCtl, dop: bool, names: &[&str], frames: usize) {
    ctl.stall.store(true, Ordering::SeqCst);
    open_all(p, names, true);
    p.send(Command::Play);
    let want = len(dop, frames) * 2;
    wait_for(p, "các bài sau đã vào ring", |_| {
        ctl.received.load(Ordering::SeqCst) >= want
    });
}

fn thaw(ctl: &FakeCtl) {
    ctl.stall.store(false, Ordering::SeqCst);
}

#[test]
fn same_format_tracks_play_without_a_single_missing_frame() {
    with_timeout(30, || {
        for dop in [false, true] {
            let (p, ctl) = player(dop);
            // PCM chạy gần tốc độ thật: hai bài đầu chỉ có 100 ms, không đủ để mở bài 3 khi output
            // lấy nhanh gấp 10 lần. (DoP có 200 ms im lặng dẫn vào.)
            ctl.extra_ms
                .store(if dop { 0 } else { 9 }, Ordering::SeqCst);
            let names = ["@1-short", "@2-short", "@3-mid", "@4-short", "@5-mid"];
            let names = names.map(|n| format!("{n}.sacd"));
            open_all(&p, &names.each_ref().map(String::as_str), true);
            p.send(Command::Play);
            wait_for(&p, "đang phát", |s| s.state == PlayState::Playing);
            let s = finished(&p);
            assert_eq!((s.error, s.notice), (None, None));
            let runs = heard(&ctl, dop);
            assert_eq!(tags(&runs), [1, 2, 3, 4, 5], "DoP: {dop}");
            for (r, n) in runs.iter().zip([SHORT, SHORT, MID, SHORT, MID]) {
                assert_eq!(r.frames, len(dop, n), "{r:?}");
            }
            assert!(runs[1..].iter().all(|r| !r.gap), "{runs:?}");
            assert_eq!(opens(&ctl), 1);
        }
    });
}

/// Thiết bị nhân đôi kênh mono: số kênh của thiết bị khác số kênh trong ring.
#[test]
fn mono_tracks_join_too() {
    with_timeout(20, || {
        let (p, ctl) = player(false);
        open_all(&p, &["@1-mid-mono", "@2-short-mono"], true);
        wait_for(&p, "đang phát", |s| s.state == PlayState::Playing);
        finished(&p);
        let out = ctl.pcm_out.lock().expect("lock");
        let codes = out.iter().map(|s| (s * (1 << 23) as f32).round() as u32);
        let codes: Vec<u32> = codes.filter(|&c| c != 0).collect();
        assert_eq!(codes.len(), MID + SHORT);
        assert_eq!(
            codes[MID - 1..=MID],
            [TAG_STEP + MID as u32 - 1, 2 * TAG_STEP]
        );
    });
}

#[test]
fn status_names_the_audible_track_while_the_next_is_already_queued() {
    with_timeout(30, || {
        for dop in [false, true] {
            let (p, ctl) = player(dop);
            open_frozen(
                &p,
                &ctl,
                dop,
                &["@1-mid.sacd", "@2-short.sacd"],
                MID + SHORT,
            );
            let s = p.status();
            assert_eq!(s.path, Some("@1-mid.sacd".into()));
            assert_eq!((s.position_frames, s.state), (0, PlayState::Playing));
            assert_eq!(s.queue.current, Some(s.queue.items[0].id));
            thaw(&ctl);
            let s = wait_for(&p, "bài 2", |s| s.path == Some("@2-short.sacd".into()));
            assert_eq!(s.queue.current, Some(s.queue.items[1].id));
            assert!(s.position_frames <= len(dop, SHORT) as u64);
            finished(&p);
        }
    });
}

type Edit = fn(&[ItemId]) -> Command;

/// Sửa danh sách sau khi ba bài sau đã nằm trong ring.
#[test]
fn editing_after_preload_plays_the_new_order_only() {
    with_timeout(60, || {
        let cases: [(&str, Edit, &[u32]); 9] = [
            ("xoá bài kế", |i| Command::Remove(vec![i[1]]), &[1, 3, 4]),
            (
                "xoá bài sau nữa",
                |i| Command::Remove(vec![i[2]]),
                &[1, 2, 4],
            ),
            (
                "xoá hết phần sau",
                |i| Command::Remove(i[1..].to_vec()),
                &[1],
            ),
            (
                "dời bài kế xuống cuối",
                |i| Command::MoveBefore {
                    ids: vec![i[1]],
                    before: None,
                },
                &[1, 3, 4, 2],
            ),
            (
                "đưa bài cuối lên",
                |i| Command::MoveBefore {
                    ids: vec![i[3]],
                    before: Some(i[1]),
                },
                &[1, 4, 2, 3],
            ),
            (
                "xoá bài đang nghe",
                |i| Command::Remove(vec![i[0]]),
                &[1, 2, 3, 4],
            ),
            ("xoá hết", |_| Command::ClearQueue, &[1]),
            (
                "lặp tất cả",
                |_| Command::SetRepeat(Repeat::All),
                &[1, 2, 3, 4],
            ),
            (
                "thêm bài",
                |_| Command::Enqueue {
                    paths: vec!["@5-short.sacd".into()],
                    autoplay: true,
                },
                &[1, 2, 3, 4, 5],
            ),
        ];
        for dop in [false, true] {
            for (what, edit, want) in cases {
                let (p, ctl) = player(dop);
                let names = [
                    "@1-mid.sacd",
                    "@2-short.sacd",
                    "@3-short.sacd",
                    "@4-short.sacd",
                ];
                open_frozen(&p, &ctl, dop, &names, MID + 3 * SHORT);
                let before = p.status().queue.version;
                p.send(edit(&ids(&p)));
                wait_for(&p, what, |s| s.queue.version > before);
                thaw(&ctl);
                let repeats = what == "lặp tất cả";
                if repeats {
                    wait_for(&p, "vòng hai", |_| run_count(&ctl, dop) > 5);
                } else {
                    finished(&p);
                }
                let mut runs = heard(&ctl, dop);
                if repeats {
                    assert_eq!(tags(&runs)[4..6], [1, 2]);
                    runs.truncate(4);
                }
                assert_eq!(tags(&runs), want, "{what}, DoP: {dop}: {runs:?}");
                // Bài nào cũng trọn vẹn, kể cả bài đang nghe lúc sửa.
                for r in &runs {
                    let n = if r.tag == 1 { MID } else { SHORT };
                    assert_eq!(r.frames, len(dop, n), "{what}, DoP: {dop}: {runs:?}");
                }
                assert_eq!(opens(&ctl), 1, "{what}");
                // Sửa mà bài kế không đổi thì chỗ nối vẫn liền.
                if want.starts_with(&[1, 2, 3]) {
                    assert!(runs[1..].iter().all(|r| !r.gap), "{what}: {runs:?}");
                }
            }
        }
    });
}

/// Khôi phục khi bài kế của danh sách mới đã nằm trong ring: không được nghe thấy nó.
#[test]
fn restoring_after_preload_plays_out_then_goes_back() {
    with_timeout(30, || {
        for dop in [false, true] {
            let (p, ctl) = player(dop);
            let [a, b, c, d, e] = ["short@1", "short@2", "short@3", "mid@4", "short@5"].map(|n| {
                if dop {
                    format!("sacd-{n}")
                } else {
                    n.to_string()
                }
            });
            open_all(&p, &[&a, &b, &c], false);
            wait_for(&p, "danh sách đầu", |s| s.queue.items.len() == 3);
            open_frozen(&p, &ctl, dop, &[&d, &e], MID + SHORT);
            p.send(Command::RestoreQueue);
            wait_for(&p, "danh sách cũ", |s| s.queue.items.len() == 3);
            thaw(&ctl);
            finished(&p);
            let runs = heard(&ctl, dop);
            assert_eq!(tags(&runs), [4, 1, 2, 3], "dop: {dop}");
            assert!(runs[0].frames >= len(dop, MID) - len(dop, RATE as usize / 100));
        }
    });
}

#[test]
fn shuffle_and_repeat_one_after_preload() {
    with_timeout(60, || {
        for dop in [false, true] {
            let names = [
                "@1-mid.sacd",
                "@2-short.sacd",
                "@3-short.sacd",
                "@4-short.sacd",
            ];
            let mut seconds = std::collections::HashSet::new();
            for _ in 0..8 {
                let (p, ctl) = player(dop);
                open_frozen(&p, &ctl, dop, &names, MID + 3 * SHORT);
                p.send(Command::SetShuffle(true));
                wait_for(&p, "shuffle", |s| s.queue.shuffle);
                thaw(&ctl);
                finished(&p);
                let runs = heard(&ctl, dop);
                let mut order = tags(&runs);
                assert_eq!(order[0], 1);
                seconds.insert(order[1]);
                order.sort_unstable();
                assert_eq!(order, [1, 2, 3, 4], "mỗi bài đúng một lần: {runs:?}");
                assert!(runs[1..].iter().all(|r| r.frames == len(dop, SHORT)));
            }
            assert!(seconds.len() > 1, "phải có lần đổi bài kế");

            let (p, ctl) = player(dop);
            open_frozen(&p, &ctl, dop, &names, MID + 3 * SHORT);
            p.send(Command::SetRepeat(Repeat::One));
            wait_for(&p, "lặp", |s| s.queue.repeat == Repeat::One);
            thaw(&ctl);
            wait_for(&p, "vòng ba", |_| run_count(&ctl, dop) >= 3);
            let runs = heard(&ctl, dop);
            assert!(tags(&runs).iter().all(|&t| t == 1), "{runs:?}");
            assert_eq!(runs[0].frames, len(dop, MID));
            // Lần lặp sau thì liền.
            assert!(!runs[2].gap, "{runs:?}");
        }
    });
}

/// Hai lần sửa liên tiếp, khi vạch của lần đầu còn đó.
#[test]
fn second_edit_before_the_first_mark_is_reached() {
    with_timeout(30, || {
        for dop in [false, true] {
            let (p, ctl) = player(dop);
            let names = [
                "@1-mid.sacd",
                "@2-short.sacd",
                "@3-short.sacd",
                "@4-short.sacd",
            ];
            open_frozen(&p, &ctl, dop, &names, MID + 3 * SHORT);
            let i = ids(&p);
            // Vạch đầu đứng trước bài 3, rồi bài 2 cũng bị xoá.
            p.send(Command::Remove(vec![i[2]]));
            wait_for(&p, "xoá 3", |s| s.queue.items.len() == 3);
            p.send(Command::Remove(vec![i[1]]));
            wait_for(&p, "xoá 2", |s| s.queue.items.len() == 2);
            thaw(&ctl);
            finished(&p);
            let runs = heard(&ctl, dop);
            let mut order = tags(&runs);
            // Phải flush giữa bài 1 nên nó thành hai đoạn.
            order.dedup();
            assert_eq!(order, [1, 4], "{runs:?}");
        }
    });
}

#[test]
fn seek_pause_stop_and_unplug_with_next_track_in_ring() {
    with_timeout(60, || {
        for dop in [false, true] {
            // `marked`: danh sách vừa bị sửa nên output đang có vạch.
            for marked in [false, true] {
                let next = if marked { 3 } else { 2 };
                for what in ["seek", "pause", "stop", "rút"] {
                    let (p, ctl) = player(dop);
                    let names = ["@1-mid.sacd", "@2-short.sacd", "@3-short.sacd"];
                    open_frozen(&p, &ctl, dop, &names, MID + 2 * SHORT);
                    if marked {
                        p.send(Command::Remove(vec![ids(&p)[1]]));
                        wait_for(&p, "xoá", |s| s.queue.items.len() == 2);
                    }
                    let mut first = len(dop, MID);
                    match what {
                        "seek" => {
                            p.send(Command::Seek(1.0));
                            wait_for(&p, "seek", |s| s.position_frames > 0);
                            thaw(&ctl);
                            first = len(dop, MID - RATE as usize);
                        }
                        "pause" => {
                            p.send(Command::Pause);
                            wait_for(&p, "pause", |s| s.state == PlayState::Paused);
                            thaw(&ctl);
                            thread::sleep(Duration::from_millis(30));
                            assert_eq!(p.status().position_frames, 0);
                            p.send(Command::Play);
                        }
                        "stop" => {
                            p.send(Command::Stop);
                            finished(&p);
                            thaw(&ctl);
                            p.send(Command::Play);
                        }
                        _ => {
                            ctl.lose.store(true, Ordering::SeqCst);
                            let s = wait_for(&p, "mất", |s| s.state == PlayState::Paused);
                            assert_eq!(s.error, Some(PlayerError::DeviceLost));
                            assert_eq!(s.path, Some("@1-mid.sacd".into()));
                            thaw(&ctl);
                            p.send(Command::Play);
                        }
                    }
                    wait_for(&p, "phát lại", |s| s.state == PlayState::Playing);
                    finished(&p);
                    let runs = heard(&ctl, dop);
                    let mut want = vec![1, next];
                    want.extend((!marked).then_some(3));
                    let ctx = format!("{what}, vạch: {marked}, DoP: {dop}: {runs:?}");
                    assert_eq!(tags(&runs), want, "{ctx}");
                    assert_eq!(runs[0].frames, first, "{ctx}");
                    assert_eq!(runs[1].frames, len(dop, SHORT), "{ctx}");
                }
            }
        }
    });
}

/// Vượt vạch thì phải flush giữa bài đang nghe: chỗ đó hụt hoặc lặp tối đa chừng này frame (thời
/// gian từ lúc đọc vị trí tới lúc output thấy flush).
const OVERRUN_SLACK: usize = 480 * 20;

/// Lần lấp đang chạy đã đọc vạch cũ nên lấy quá vạch: bài sau vạch đã được nghe thì nghe trọn,
/// trạng thái ghi đúng tên nó, rồi mới theo danh sách mới. Không được kẹt ở vạch.
#[test]
fn output_that_missed_the_mark_keeps_playing_the_audible_track() {
    with_timeout(30, || {
        for dop in [false, true] {
            let (p, ctl) = player(dop);
            let names = ["@1-short.sacd", "@2-mid.sacd", "@3-short.sacd"];
            open_frozen(&p, &ctl, dop, &names, SHORT + MID);
            ctl.miss_stop.store(true, Ordering::SeqCst);
            p.send(Command::Remove(vec![ids(&p)[1]]));
            wait_for(&p, "xoá", |s| s.queue.items.len() == 2);
            thaw(&ctl);
            let s = wait_for(&p, "bài 2", |s| s.path == Some("@2-mid.sacd".into()));
            assert_eq!(s.state, PlayState::Playing);
            finished(&p);
            assert!(
                !ctl.miss_stop.load(Ordering::SeqCst),
                "phải có lần vượt vạch"
            );
            let runs = heard(&ctl, dop);
            let mut order = tags(&runs);
            order.dedup();
            assert_eq!(order, [1, 2, 3], "{runs:?}");
            assert_eq!(runs[0].frames, len(dop, SHORT));
            let of = runs.iter().filter(|r| r.tag == 2);
            let off = len(dop, MID).abs_diff(of.map(|r| r.frames).sum());
            assert!(off <= OVERRUN_SLACK, "lệch {off}: {runs:?}");
        }
    });
}

/// Sửa đúng quanh lúc chuyển bài: output có thể vừa lỡ vượt vạch. Khi đó bài đã được nghe thì
/// phải nghe trọn; không bao giờ chỉ lọt một mẩu.
#[test]
fn editing_right_at_the_boundary_never_leaks_a_fragment() {
    with_timeout(60, || {
        let mut rng = Rng::new(random_seed());
        for round in 0..60 {
            let dop = round % 2 == 0;
            let (p, ctl) = player(dop);
            let names = ["@1-short.sacd", "@2-mid.sacd", "@3-short.sacd"];
            open_frozen(&p, &ctl, dop, &names, SHORT + MID);
            let second = ids(&p)[1];
            thaw(&ctl);
            // Bài 1 dài khoảng 5 lần lấp, sau đoạn dẫn vào của DoP.
            thread::sleep(Duration::from_micros(rng.below(60_000) as u64));
            p.send(Command::Remove(vec![second]));
            finished(&p);
            let runs = heard(&ctl, dop);
            let mut order = tags(&runs);
            order.dedup();
            let total = |t| -> usize {
                let of = runs.iter().filter(|r| r.tag == t);
                of.map(|r| r.frames).sum()
            };
            assert!(order == [1, 3] || order == [1, 2, 3], "{runs:?}");
            assert_eq!(total(3), len(dop, SHORT), "{runs:?}");
            if order.len() == 3 {
                let off = len(dop, MID).abs_diff(total(2));
                assert!(off <= OVERRUN_SLACK, "lệch {off}: {runs:?}");
            }
        }
    });
}

#[test]
fn bad_files_between_tracks_are_joined_over() {
    with_timeout(30, || {
        for dop in [false, true] {
            let (p, ctl) = player(dop);
            let names = [
                "@1-mid.sacd",
                "missing-1",
                "dead.sacd",
                "zero.sacd",
                "@2-mid.sacd",
            ];
            open_frozen(&p, &ctl, dop, &names, MID + SHORT);
            assert_eq!(p.status().notice, None, "chưa tới lượt thì chưa báo");
            thaw(&ctl);
            let s = wait_for(&p, "bài 2", |s| s.path == Some("@2-mid.sacd".into()));
            assert!(
                s.notice
                    .is_some_and(|n| n.contains("3 bài") && n.contains("zero"))
            );
            assert_eq!(s.queue.current, Some(s.queue.items[4].id));
            let failed: Vec<bool> = s.queue.items.iter().map(|x| x.failed).collect();
            assert_eq!(failed, [false, true, true, true, false]);
            finished(&p);
            let runs = heard(&ctl, dop);
            assert_eq!(tags(&runs), [1, 2]);
            assert!(!runs[1].gap && opens(&ctl) == 1, "{runs:?}");
        }
    });
}

#[test]
fn slow_disk_only_leaves_a_gap() {
    with_timeout(30, || {
        let (p, ctl) = player(false);
        open_all(&p, &["@1-mid", "@2-short-slow", "@3-short"], true);
        wait_for(&p, "đang phát", |s| s.state == PlayState::Playing);
        finished(&p);
        let runs = heard(&ctl, false);
        assert_eq!(tags(&runs), [1, 2, 3]);
        assert!(runs[1].gap, "{runs:?}");
        assert_eq!(runs[0].frames, MID);
        assert_eq!(runs[1].frames, SHORT);
    });
}

/// Lệnh ngẫu nhiên, thỉnh thoảng tạm dừng và đối chiếu: tên bài và vị trí công bố phải khớp frame
/// cuối cùng output đã lấy.
#[test]
fn published_track_and_position_match_what_was_heard() {
    with_timeout(60, || {
        let mut rng = Rng::new(random_seed());
        let (p, ctl) = player(true);
        let names: Vec<String> = [1, 2, 3, 4, 5, 7, 8]
            .iter()
            .enumerate()
            .map(|(i, t)| format!("@{t}-{}.sacd", ["short", "mid"][i % 2]))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        p.send(Command::SetRepeat(Repeat::All));
        open_all(&p, &names, true);
        p.send(Command::Play);
        wait_for(&p, "mở", |s| s.queue.items.len() == names.len());
        for _ in 0..60 {
            for _ in 0..1 + rng.below(3) {
                let i = ids(&p);
                let mut pick = || i[rng.below(i.len())];
                let (a, b) = (pick(), pick());
                p.send(match rng.below(8) {
                    0 => Command::Next,
                    1 => Command::Previous,
                    2 => Command::MoveBefore {
                        ids: vec![a],
                        before: Some(b),
                    },
                    3 => Command::SetShuffle(rng.below(2) == 0),
                    4 => Command::SetRepeat([Repeat::One, Repeat::All][rng.below(2)]),
                    5 => Command::Seek(rng.below(1400) as f64 / 1000.0),
                    6 => Command::Jump {
                        id: a,
                        autoplay: true,
                    },
                    _ => Command::Play,
                });
                thread::sleep(Duration::from_millis(rng.below(25) as u64));
            }
            // Chờ vị trí chạy thật rồi mới tạm dừng: ngay sau seek, vị trí đã là đích mà bài
            // chưa ra tiếng nào.
            thread::sleep(Duration::from_millis(20));
            let mut before = p.status();
            wait_for(&p, "vị trí chạy", |s| {
                let runs = s.path == before.path && s.position_frames > before.position_frames;
                before = s.clone();
                runs
            });
            p.send(Command::Pause);
            wait_for(&p, "pause", |s| s.state == PlayState::Paused);
            thread::sleep(Duration::from_millis(30));
            let s = p.status();
            let last = {
                let out = ctl.dop_out.lock().expect("lock");
                let words = out.as_chunks::<2>().0.iter().rev().map(|f| f[0] & 0xFFFF);
                words.into_iter().find(|&w| w != 0x6969)
            };
            let last = last.expect("đã có tiếng");
            // Đúng ranh giới thì bài sau đã được công bố ở vị trí 0.
            if s.position_frames > 0 {
                let name = s.path.as_ref().map(|p| p.to_string_lossy().into_owned());
                let tag = name.and_then(|n| n[1..2].parse::<u32>().ok());
                assert_eq!(tag, Some(last >> 12), "{s:?}");
                assert_eq!((s.position_frames - 1) & 0xFFF, u64::from(last & 0xFFF));
                let current = s.queue.items.iter().find(|x| Some(x.id) == s.queue.current);
                assert_eq!(current.map(|x| x.path.to_path_buf()), s.path);
            }
            p.send(Command::Play);
        }
        assert!(!ctl.overload.load(Ordering::SeqCst));
        heard(&ctl, true);
    });
}

// ---------- file thật, bộ giải mã thật ----------

/// Player với bộ giải mã thật, output giả đang ghi lại.
pub(super) fn real_player(extra_ms: usize) -> (Player, Arc<FakeCtl>) {
    let ctl = Arc::new(FakeCtl::default());
    ctl.extra_ms.store(extra_ms, Ordering::SeqCst);
    ctl.record.store(true, Ordering::SeqCst);
    let b = Backends {
        open_source: Arc::new(decode::open_joinable),
        open_dop_source: Arc::new(decode::open_dop),
        ..fakes::backends(&ctl)
    };
    (Player::new(b, 1.0, None, OutputConfig::default()), ctl)
}

/// Mở và phát, nhưng output đứng yên tới khi 1,5 s đầu (hoặc mọi bài đọc được) đã vào ring: bộ
/// giải mã DSD bản debug quá chậm so với output giả.
fn open_buffered(p: &Player, ctl: &FakeCtl, files: &[&PathBuf], dop: bool) {
    let open = if dop { decode::open_dop } else { decode::open };
    let mut frames = 0;
    let mut limit = 0;
    for info in files.iter().filter_map(|f| open(f).ok()) {
        let info = info.info();
        frames += info.total_frames.expect("biết độ dài") as usize;
        limit = info.sample_rate as usize * 3 / 2;
    }
    ctl.stall.store(true, Ordering::SeqCst);
    p.send(Command::Open {
        start: None,
        paths: files.iter().map(|p| p.to_path_buf()).collect(),
        autoplay: true,
    });
    p.send(Command::Play);
    // Vài frame cuối của bài cuối chỉ vào ring khi chắc không có bài kế.
    let want = (frames.min(limit) - 50) * 2;
    wait_for(p, "đã vào ring", |_| {
        ctl.received.load(Ordering::SeqCst) >= want
    });
    thaw(ctl);
}

/// Phát các file bằng bộ giải mã thật, trả mọi thứ output đã ghi, bỏ im lặng hai đầu.
fn play_real(files: &[&PathBuf], dop: bool, extra_ms: usize) -> Vec<[u32; 2]> {
    let (p, ctl) = real_player(extra_ms);
    if dop {
        p.send(set_dop(Some("dac"), Some(64)));
    }
    open_buffered(&p, &ctl, files, dop);
    wait_for(&p, "đang phát", |s| s.state == PlayState::Playing);
    let last = files.last().map(|p| p.to_path_buf());
    let s = finished(&p);
    assert_eq!((s.path, s.error, s.notice), (last, None, None));
    assert!(s.queue.items.iter().all(|x| !x.failed), "không bài nào lỗi");
    assert_eq!((s.underruns, opens(&ctl)), (0, 1));
    let (out, silence): (Vec<[u32; 2]>, u32) = if dop {
        let out = ctl.dop_out.lock().expect("lock");
        let out = out.as_chunks::<2>().0;
        for (i, f) in out.iter().enumerate() {
            let marker = [0x05, 0xFA][i % 2];
            assert_eq!([f[0] >> 16, f[1] >> 16], [marker; 2], "marker ở {i}");
        }
        (out.iter().map(|f| f.map(|w| w & 0xFFFF)).collect(), 0x6969)
    } else {
        let out = ctl.pcm_out.lock().expect("lock");
        let frames = out.as_chunks::<2>().0;
        // So từng bit; 0.0 và -0.0 đều là im lặng.
        (
            frames
                .iter()
                .map(|f| f.map(|x| (x + 0.0).to_bits()))
                .collect(),
            0,
        )
    };
    let loud = |f: &[u32; 2]| *f != [silence; 2];
    let from = out.iter().position(loud).expect("có tiếng");
    let to = out.iter().rposition(loud).expect("có tiếng");
    out[from..=to].to_vec()
}

#[test]
fn cut_sine_plays_identical_to_the_uncut_one() {
    with_timeout(60, || {
        let dir = tempfile::tempdir().expect("tempdir");
        let f = gapless_files::write_all(dir.path(), 1.0).expect("tạo file");
        for (pair, dop) in [(&f.wav, false), (&f.dsf, true)] {
            let whole = play_real(&[&pair.whole], dop, 1);
            let cut = play_real(&[&pair.first, &pair.second], dop, 1);
            assert_eq!(whole.len(), cut.len(), "DoP: {dop}");
            let diff = whole.iter().zip(&cut).position(|(a, b)| a != b);
            assert_eq!(diff, None, "DoP: {dop}");
            // Bản liền thật sự là file đó: gần đủ số frame (hai đầu fade có thể trùng im lặng).
            let open = if dop { decode::open_dop } else { decode::open };
            let total = open(&pair.whole).expect("mở").info().total_frames;
            let total = total.expect("biết độ dài") as usize;
            assert!(whole.len() <= total && whole.len() + 100 > total);
        }
        // DSD sang PCM: bộ lọc chạy liền qua chỗ nối.
        let whole = play_real(&[&f.dsf.whole], false, 5);
        let cut = play_real(&[&f.dsf.first, &f.dsf.second], false, 5);
        assert_eq!(whole.len(), cut.len());
        assert_eq!(whole.iter().zip(&cut).position(|(a, b)| a != b), None);
    });
}

/// Nhiễu DSD stereo; cắt ở `edges` thành các file.
pub(super) fn dsf_pieces(dir: &Path, rate: u32, seed: u64, edges: &[usize]) -> Vec<PathBuf> {
    let bytes = edges[edges.len() - 1].div_ceil(8);
    let chans = [noise_bytes(seed, bytes), noise_bytes(seed + 1, bytes)];
    let pieces = edges.windows(2).enumerate().map(|(i, e)| {
        let part = chans.each_ref().map(|c| bit_slice(c, e[0], e[1] - e[0]));
        let spec = DsfSpec {
            rate,
            sample_count: Some((e[1] - e[0]) as u64),
            ..Default::default()
        };
        let path = dir.join(format!("{rate}-{seed}-{i}-{}.dsf", edges.len()));
        std::fs::write(&path, dsf_bytes(&part, &spec)).expect("ghi");
        path
    });
    pieces.collect()
}

/// Toàn bộ mẫu của một file khi giải mã riêng.
fn decoded(path: &Path) -> Vec<[u32; 2]> {
    let mut s = decode::open(path).expect("mở");
    let (mut out, mut all) = (Block::default(), Vec::new());
    while s.read(&mut out).expect("read") == ReadStatus::Data {
        let Block::Pcm(v) = &out else {
            panic!("không phải PCM")
        };
        all.extend(v.as_chunks::<2>().0.iter().map(|f| f.map(f32::to_bits)));
    }
    all
}

/// Đoạn đầu còn đang ramp âm lượng (5 ms), không so được.
pub(super) const RAMP: usize = 450;

#[test]
fn dsd_cut_at_random_bits_plays_as_one_file() {
    with_timeout(60, || {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut rng = Rng::new(random_seed());
        for round in 0..6 {
            let rate = [2_822_400, 5_644_800][round % 2];
            let total = rate as usize / 2 + rng.below(100);
            let a = total / 4 + rng.below(total / 4);
            // Bài giữa ngắn hơn bộ lọc (khoảng 900 bit ở DSD64), nhưng có ít nhất một mẫu ra.
            let b = a + 64 + rng.below(400);
            let c = b + total / 8 + rng.below(1000);
            let seed = 100 + round as u64 * 10;
            let whole = dsf_pieces(dir.path(), rate, seed, &[0, total]);
            let parts = dsf_pieces(dir.path(), rate, seed, &[0, a, b, c, total]);
            let want = play_real(&[&whole[0]], false, 5);
            let got = play_real(&parts.iter().collect::<Vec<_>>(), false, 5);
            let ctx = format!("{rate}, cắt ở {a}, {b}, {c} / {total}");
            assert_eq!(got.len(), want.len(), "{ctx}");
            let diff = got.iter().zip(&want).position(|(x, y)| x != y);
            assert_eq!(diff, None, "{ctx}");
            // Một bài phát trong player: đủ từng mẫu tới cuối, như giải mã riêng.
            let alone = decoded(&whole[0]);
            assert_eq!(want.len(), alone.len(), "{ctx}");
            assert!(want[RAMP..] == alone[RAMP..], "{ctx}");
        }
    });
}

/// Bài chỉ 10 bit, có đúng một mẫu ra, nằm trọn trong phần cuối mà bộ lọc đang giữ: ở giữa thì
/// không bị coi là file lỗi, đứng đầu danh sách cũng vậy.
#[test]
fn dsd_track_inside_the_filter_overlap_is_not_an_error() {
    with_timeout(60, || {
        let dir = tempfile::tempdir().expect("tempdir");
        for edges in [&[0, 320_000, 320_010, 700_003][..], &[0, 10, 700_003]] {
            let total = edges[edges.len() - 1];
            let whole = dsf_pieces(dir.path(), 2_822_400, 70, &[0, total]);
            let parts = dsf_pieces(dir.path(), 2_822_400, 70, edges);
            let want = play_real(&[&whole[0]], false, 5);
            let got = play_real(&parts.iter().collect::<Vec<_>>(), false, 5);
            assert_eq!(got.len(), want.len(), "{edges:?}");
            assert!(got == want, "{edges:?}");
        }
    });
}

/// Bài kế không nối bit được (khác tốc độ DSD, hỏng, không có): bài trước đủ từng mẫu cuối.
#[test]
fn dsd_end_is_complete_when_the_next_track_cannot_join() {
    with_timeout(60, || {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dsf_pieces(dir.path(), 2_822_400, 1, &[0, 1_000_003]).remove(0);
        let b = dsf_pieces(dir.path(), 5_644_800, 3, &[0, 2_000_005]).remove(0);
        let bad = dir.path().join("hong.dsf");
        std::fs::write(&bad, [0x55; 4000]).expect("ghi");
        let (alone_a, alone_b) = (decoded(&a), decoded(&b));
        // DSD64 rồi DSD128 đều ra 88,2 kHz: liền luồng, mỗi bài lọc riêng.
        let got = play_real(&[&a, &b], false, 5);
        assert_eq!(got.len(), alone_a.len() + alone_b.len());
        let (x, y) = got.split_at(alone_a.len());
        assert!(x[RAMP..] == alone_a[RAMP..] && *y == alone_b[..]);

        let (p, ctl) = real_player(5);
        open_buffered(&p, &ctl, &[&a, &bad], false);
        wait_for(&p, "đang phát", |s| s.state == PlayState::Playing);
        wait_for(&p, "dừng", |s| s.state == PlayState::Stopped);
        let parts = loud_parts(&ctl);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].len(), alone_a.len());
        assert!(parts[0][RAMP..] == alone_a[RAMP..]);
    });
}

/// Các đoạn có tiếng, tách bởi im lặng. Nhiễu đã lọc không bao giờ đúng bằng 0 ở cả hai kênh.
fn loud_parts(ctl: &FakeCtl) -> Vec<Vec<[u32; 2]>> {
    let out = ctl.pcm_out.lock().expect("lock");
    let frames = out.as_chunks::<2>().0;
    frames
        .split(|f| *f == [0.0; 2])
        .filter(|p| !p.is_empty())
        .map(|p| p.iter().map(|f| f.map(f32::to_bits)).collect())
        .collect()
}

/// Xoá bài kế sau khi bit của nó đã được dùng để lọc cuối bài đang nghe.
#[test]
fn removed_dsd_neighbour_only_touches_the_filter_overlap() {
    with_timeout(60, || {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = dsf_pieces(
            dir.path(),
            2_822_400,
            50,
            &[0, 1_000_003, 1_900_010, 2_800_021],
        );
        let (p, ctl) = real_player(5);
        ctl.stall.store(true, Ordering::SeqCst);
        p.send(Command::Open {
            start: None,
            paths: files.clone(),
            autoplay: true,
        });
        let (a, c) = (decoded(&files[0]), decoded(&files[2]));
        let all = 2_800_021usize.div_ceil(32) * 2;
        wait_for(&p, "cả ba bài đã vào ring", |_| {
            ctl.received.load(Ordering::SeqCst) + 100 >= all
        });
        p.send(Command::Remove(vec![ids(&p)[1]]));
        wait_for(&p, "xoá", |s| s.queue.items.len() == 2);
        thaw(&ctl);
        finished(&p);
        let parts = loud_parts(&ctl);
        assert_eq!(parts.len(), 2, "bài 1, hở, bài 3");
        assert_eq!(parts[0].len(), a.len(), "bài đang nghe đủ từng mẫu");
        let safe = a.len() - 16;
        assert!(parts[0][RAMP..safe] == a[RAMP..safe]);
        assert!(parts[0][safe..] != a[safe..], "bài 2 đã được nối");
        // Bài 3 không còn dấu vết của bài 2.
        assert_eq!(parts[1].len(), c.len());
        assert!(parts[1][RAMP..] == c[RAMP..]);
    });
}

//! Test dựng lại phiên trước: chưa bấm Phát thì không mở file hay thiết bị nào, bấm Phát thì mẫu
//! đầu tiên ra thiết bị đã đúng chỗ, và mọi thao tác trong lúc chờ.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use super::fakes::{self, FakeCtl, RATE, TAG_STEP, TOTAL};
use super::gapless_tests::{RAMP, dsf_pieces, finished, heard, real_player, tags};
use super::queue::Rng;
use super::tests::{ids, open_all, opens, random_seed, set_dop, wait_for, with_timeout};
use super::*;
use crate::engine::decode::testutil::write_wav;
use crate::engine::decode::{Block, ReadStatus};

/// Mỗi bài dài 60 giây, ghi số bài và số frame vào từng mẫu, phát được cả PCM lẫn DoP.
const LIST: [&str; 4] = ["@1-a.sacd", "@2-b.sacd", "@3-c.sacd", "@4-d.sacd"];
/// Chỗ đang nghe dở. Số lẻ, để lệch một frame cũng lộ ra.
const AT: u64 = 61_237;
const DOP: OutputConfig = OutputConfig {
    exclusive: true,
    dop_max: Some(64),
};

/// App vừa mở, với cấu hình đã lưu của thiết bị.
fn launch(dop: bool) -> (Player, Arc<FakeCtl>) {
    let ctl = Arc::new(FakeCtl::default());
    ctl.record.store(true, Ordering::SeqCst);
    let (device, config) = match dop {
        true => (Some("dac".to_string()), DOP),
        false => (None, OutputConfig::default()),
    };
    let p = Player::new(fakes::backends(&ctl), 1.0, device, config);
    (p, ctl)
}

fn spot(frame: u64) -> Spot {
    Spot {
        frame,
        rate: RATE,
        total: Some(TOTAL),
    }
}

fn list(names: &[&str], cursor: Cursor) -> SavedList {
    SavedList {
        paths: names.iter().map(|n| Path::new(n).into()).collect(),
        order: None,
        cursor,
    }
}

/// Phiên đang nghe dở bài thứ `at` ở frame [`AT`].
fn session(names: &[&str], at: usize) -> Session {
    Session {
        queue: SavedQueue {
            list: list(names, Cursor::At(at)),
            ..Default::default()
        },
        spot: Some(spot(AT)),
    }
}

fn restore(p: &Player, s: Session) -> PlayerStatus {
    p.send(Command::RestoreSession(Box::new(s)));
    wait_for(p, "đã nhận phiên", |s| s.restored)
}

fn name_of(s: &PlayerStatus) -> String {
    let path = s.path.clone().unwrap_or_default();
    path.to_string_lossy().into_owned()
}

/// Gửi các lệnh rồi trả trạng thái sau khi MỌI lệnh đó đã xong. Đánh dấu bằng một chế độ lặp chưa
/// từng xuất hiện (vô hại với bài đang chờ), rồi trả lại chế độ cũ. Nhiều nhất một lệnh đổi lặp.
fn after(p: &Player, cmds: impl IntoIterator<Item = Command>) -> PlayerStatus {
    let mut seen = vec![p.status().queue.repeat];
    for c in cmds {
        if let Command::SetRepeat(r) = c {
            seen.push(r);
        }
        p.send(c);
    }
    let mut marks = [Repeat::Off, Repeat::One, Repeat::All].into_iter();
    let mark = marks.find(|m| !seen.contains(m)).expect("còn chế độ");
    let last = seen[seen.len() - 1];
    p.send(Command::SetRepeat(mark));
    wait_for(p, "các lệnh đã xong", |s| s.queue.repeat == mark);
    p.send(Command::SetRepeat(last));
    wait_for(p, "trả lại chế độ lặp", |s| {
        s.queue.repeat == last
    })
}

fn files(ctl: &FakeCtl) -> usize {
    ctl.source_opens.lock().expect("lock").len()
}

/// Chưa mở file nào, chưa mở thiết bị nào.
fn assert_untouched(ctl: &FakeCtl) {
    thread::sleep(Duration::from_millis(50));
    let opened = ctl.source_opens.lock().expect("lock").clone();
    assert_eq!((opened, opens(ctl)), (vec![], 0));
}

/// Đang chờ bấm Phát ở bài `name`, frame `frame`.
fn assert_waiting(s: &PlayerStatus, name: &str, frame: u64) {
    assert_eq!((name_of(s).as_str(), s.state), (name, PlayState::Paused));
    assert_eq!(s.spot().map(|x| x.frame), Some(frame), "{s:?}");
    let current = s.queue.items.iter().find(|x| Some(x.id) == s.queue.current);
    assert_eq!(current.map(|x| x.path.to_path_buf()), s.path);
    assert!(!s.opening && s.info.is_none());
}

/// Bài và frame của mẫu ĐẦU TIÊN ra thiết bị. Số frame quay vòng: PCM sau 100.000, DoP sau 4096.
fn first_heard(p: &Player, ctl: &FakeCtl, dop: bool) -> (u32, u64) {
    let mut got = None;
    wait_for(p, "có tiếng", |_| {
        thread::sleep(Duration::from_millis(10));
        got = if dop { first_dop(ctl) } else { first_pcm(ctl) };
        got.is_some()
    });
    assert!(
        !ctl.overload.load(Ordering::SeqCst),
        "DoP lọt vào đường PCM"
    );
    got.expect("vừa chờ xong")
}

fn first_dop(ctl: &FakeCtl) -> Option<(u32, u64)> {
    let first = {
        let out = ctl.dop_out.lock().expect("lock");
        let words = out.as_chunks::<2>().0.iter().map(|f| f[0] & 0xFFFF);
        words.into_iter().find(|w| *w != 0x6969)?
    };
    // Kiểm luôn: các frame liền nhau từ đó, marker không đứt nhịp.
    heard(ctl, true);
    Some((first >> 12, u64::from(first & 0xFFF)))
}

/// Trong 5 ms đầu, lúc âm lượng còn tăng dần, mẫu đã nhân hệ số có thể trông như một số frame khác.
/// Nên chỉ đọc sau đoạn đó, nơi các frame phải chính xác và liền nhau, rồi tính ngược về đầu.
fn first_pcm(ctl: &FakeCtl) -> Option<(u32, u64)> {
    const RAMP_END: usize = 500;
    let out = ctl.pcm_out.lock().expect("lock");
    let frames = out.as_chunks::<2>().0;
    let from = frames.iter().position(|f| f[0] != 0.0)?;
    let codes = frames.get(from + RAMP_END..from + 2 * RAMP_END)?;
    let codes: Vec<f32> = codes.iter().map(|f| f[0] * (1 << 23) as f32).collect();
    assert!(codes.windows(2).all(|c| c[1] == c[0] + 1.0), "{codes:?}");
    let code = codes[0] as u32 - RAMP_END as u32;
    Some((code / TAG_STEP, u64::from(code % TAG_STEP)))
}

/// Số frame của [`first_heard`] khi bài bắt đầu ở frame `frame` của bản PCM.
fn counted(dop: bool, frame: u64) -> u64 {
    if dop { frame * 4 % 4096 } else { frame }
}

#[test]
fn restoring_opens_nothing_until_play_then_starts_at_the_exact_frame() {
    with_timeout(30, || {
        for dop in [false, true] {
            let (p, ctl) = launch(dop);
            let mut old = session(&LIST, 2);
            old.queue.list.order = Some(vec![3, 0, 1, 2]);
            old.queue.repeat = Repeat::All;
            old.queue.previous = Some(list(&["x", "y"], Cursor::At(1)));
            let s = restore(&p, old.clone());
            // Đang trộn: chỗ thứ 2 trong thứ tự phát là "@2-b".
            assert_waiting(&s, LIST[1], AT);
            assert_eq!(s.queue.to_saved(), old.queue);
            assert!(s.queue.shuffle && s.queue.can_restore);
            assert_eq!(s.position_secs(), AT as f64 / f64::from(RATE));
            assert_eq!(s.duration_secs(), Some(60.0));
            assert_eq!((&s.error, &s.notice, &s.info), (&None, &None, &None));
            assert_eq!(s.awaiting_play, dop, "DoP bật thì vẫn phải chờ bấm Phát");
            assert_untouched(&ctl);

            p.send(Command::Play);
            assert_eq!(first_heard(&p, &ctl, dop), (2, counted(dop, AT)));
            let s = p.status();
            assert_eq!(
                (name_of(&s).as_str(), s.state),
                (LIST[1], PlayState::Playing)
            );
            assert_eq!((s.resume, s.awaiting_play, s.underruns), (None, false, 0));
            assert!(s.spot().is_some_and(|x| x.frame >= counted(dop, AT)));
            assert_eq!(opens(&ctl), 1);
        }
    });
}

/// Đóng app khi đang phát DoP thì vị trí đếm theo tần số DoP; mở lại có thể phát PCM, và ngược lại.
#[test]
fn position_survives_a_change_between_dop_and_pcm() {
    with_timeout(30, || {
        for dop in [false, true] {
            let (p, ctl) = launch(dop);
            let mut old = session(&LIST, 0);
            old.spot = Some(Spot {
                frame: AT * 4 + 3,
                rate: RATE * 4,
                total: Some(TOTAL * 4),
            });
            let s = restore(&p, old);
            assert_eq!(s.duration_secs(), Some(60.0));
            p.send(Command::Play);
            // Lệch không quá một frame của bản PCM: file luôn mở ở bản đó trước.
            assert_eq!(first_heard(&p, &ctl, dop), (1, counted(dop, AT)));
        }
    });
}

/// File thật, bộ giải mã thật: từ mẫu đầu tiên trở đi giống hệt bản giải mã trọn file, cắt từ đúng
/// frame đã lưu.
#[test]
fn first_sample_is_exact_for_pcm_dop_and_dsd_to_pcm() {
    with_timeout(60, || {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut rng = Rng::new(random_seed());
        // Nhiễu, để lệch bao nhiêu frame cũng ra khác.
        let wav = dir.path().join("a.wav");
        let noise: Vec<i32> = (0..44_100 * 3)
            .map(|_| rng.below(1 << 24) as i32 - (1 << 23))
            .collect();
        write_wav(&wav, 44_100, 2, 24, &noise, None, &[]);
        let dsf = dsf_pieces(dir.path(), 2_822_400, 7, &[0, 2_822_400 * 3 / 2]).remove(0);
        for (kind, path, dop) in [
            ("PCM", &wav, false),
            ("DoP", &dsf, true),
            ("DSD sang PCM", &dsf, false),
        ] {
            let open = if dop { decode::open_dop } else { decode::open };
            let mut src = open(path).expect("mở");
            let info = src.info().clone();
            let (mut block, mut all) = (Block::default(), Vec::<[f32; 2]>::new());
            while src.read(&mut block).expect("đọc") == ReadStatus::Data {
                let Block::Pcm(v) = &block else {
                    panic!("không phải PCM")
                };
                all.extend(v.as_chunks::<2>().0);
            }
            let total = info.total_frames.expect("biết độ dài");
            // Vị trí DoP lẻ thì lùi về frame PCM chứa nó.
            let start = total / 3 + rng.below(20_000) as u64;
            let start = if dop { start / 2 * 2 } else { start };

            let (p, ctl) = real_player(5);
            if dop {
                p.send(set_dop(Some("dac"), Some(64)));
            }
            restore(
                &p,
                Session {
                    queue: SavedQueue {
                        list: SavedList {
                            paths: vec![path.as_path().into()],
                            order: None,
                            cursor: Cursor::At(0),
                        },
                        ..Default::default()
                    },
                    spot: Some(Spot {
                        frame: start,
                        rate: info.sample_rate,
                        total: Some(total),
                    }),
                },
            );
            assert_eq!(opens(&ctl), 0);
            // Bộ giải mã bản debug chậm hơn output giả: đợi phần còn lại vào hết ring đã.
            ctl.stall.store(true, Ordering::SeqCst);
            p.send(Command::Play);
            let want = (all.len() - start as usize - 50) * 2;
            wait_for(&p, "đã vào ring", |_| {
                ctl.received.load(Ordering::SeqCst) >= want
            });
            ctl.stall.store(false, Ordering::SeqCst);
            let s = finished(&p);
            assert_eq!((s.error, s.notice, s.underruns), (None, None, 0), "{kind}");

            let rest = &all[start as usize..];
            if dop {
                let out = ctl.dop_out.lock().expect("lock");
                let out = out.as_chunks::<2>().0.iter().map(|f| f.map(|w| w & 0xFFFF));
                let out: Vec<[u32; 2]> = out.collect();
                let loud = |f: &[u32; 2]| *f != [0x6969; 2];
                let (from, to) = (out.iter().position(loud), out.iter().rposition(loud));
                let got = &out[from.expect("có tiếng")..=to.expect("có tiếng")];
                let rest: Vec<[u32; 2]> = rest.iter().map(|f| f.map(|x| x as u32)).collect();
                assert!(got == rest, "{kind}: khác từ frame {start}");
            } else {
                let out = ctl.pcm_out.lock().expect("lock");
                let out = out.as_chunks::<2>().0;
                let loud = |f: &[f32; 2]| *f != [0.0; 2];
                let (from, to) = (out.iter().position(loud), out.iter().rposition(loud));
                let got = &out[from.expect("có tiếng")..=to.expect("có tiếng")];
                assert_eq!(got.len(), rest.len(), "{kind}: số frame từ {start}");
                assert!(got[RAMP..] == rest[RAMP..], "{kind}: khác từ frame {start}");
            }
        }
    });
}

#[test]
fn spot_past_the_end_or_unknown_starts_the_track_over() {
    with_timeout(30, || {
        for bad in [Some(spot(TOTAL + 1)), None] {
            let (p, ctl) = launch(false);
            let mut old = session(&LIST, 1);
            old.spot = bad;
            restore(&p, old);
            p.send(Command::Play);
            assert_eq!(first_heard(&p, &ctl, false), (2, 0));
        }
    });
}

/// App bị đóng đúng lúc bài vừa hết: Phát là sang bài kế, bài cũ không bị coi là file lỗi.
#[test]
fn spot_at_the_very_end_goes_on_to_the_next_track() {
    with_timeout(30, || {
        for dop in [false, true] {
            let (p, ctl) = launch(dop);
            let mut old = session(&LIST, 1);
            old.spot = Some(spot(TOTAL));
            restore(&p, old);
            p.send(Command::Play);
            assert_eq!(first_heard(&p, &ctl, dop), (3, 0));
            let s = p.status();
            assert_eq!((s.notice, s.error), (None, None));
            assert!(s.queue.items.iter().all(|x| !x.failed));
        }
    });
}

// ---------- sửa danh sách và đầu ra trong lúc chờ ----------

type Edit = fn(&[ItemId]) -> Vec<Command>;

fn move_to_end(id: ItemId) -> Command {
    Command::MoveBefore {
        ids: vec![id],
        before: None,
    }
}

/// Dời, thêm, xoá bài khác, đổi trộn hay lặp, đổi thiết bị, bật DoP: vẫn chờ đúng bài đó, đúng chỗ
/// đó, không mở gì. Bấm Phát thì ra tiếng ở đúng frame.
#[test]
fn edits_while_waiting_keep_the_track_and_the_position() {
    with_timeout(60, || {
        let cases: [(&str, bool, Edit); 11] = [
            ("dời bài đang chờ", false, |i| vec![move_to_end(i[1])]),
            ("dời bài khác", false, |i| {
                vec![move_to_end(i[0]), move_to_end(i[2])]
            }),
            ("thêm bài", false, |_| {
                vec![Command::Enqueue {
                    paths: vec!["@5-e.sacd".into()],
                    autoplay: true,
                }]
            }),
            ("xoá các bài khác", false, |i| {
                vec![Command::Remove(vec![i[0], i[2], i[3]])]
            }),
            ("bật trộn", false, |_| vec![Command::SetShuffle(true)]),
            ("bật rồi tắt trộn", false, |_| {
                vec![Command::SetShuffle(true), Command::SetShuffle(false)]
            }),
            ("lặp một bài", false, |_| {
                vec![Command::SetRepeat(Repeat::One)]
            }),
            ("đổi thiết bị", false, |_| {
                vec![Command::SetOutput {
                    device_id: Some("loa".into()),
                    config: OutputConfig::default(),
                }]
            }),
            ("bật Exclusive", false, |_| {
                vec![set_dop(Some("dac"), None)]
            }),
            ("bật DoP", true, |_| vec![set_dop(Some("dac"), Some(64))]),
            ("kéo âm lượng, tạm dừng", false, |_| {
                vec![Command::SetVolume(1.0), Command::Pause]
            }),
        ];
        for (what, dop, edit) in cases {
            println!("trường hợp: {what}");
            let (p, ctl) = launch(false);
            restore(&p, session(&LIST, 1));
            let s = after(&p, edit(&ids(&p)));
            assert_waiting(&s, LIST[1], AT);
            assert_eq!((s.error, s.notice), (None, None));
            assert_untouched(&ctl);
            p.send(Command::Play);
            assert_eq!(first_heard(&p, &ctl, dop), (2, counted(dop, AT)));
        }
    });
}

/// Xoá đúng bài đang chờ: bài đứng sau nó chờ thay, từ đầu bài, vẫn không mở gì.
#[test]
fn removing_the_waiting_track_moves_on_to_its_successor() {
    with_timeout(60, || {
        // (bài đang chờ, lặp, các bài bị xoá, bài chờ thay)
        let cases: [(usize, Repeat, &[usize], Option<u32>); 7] = [
            (1, Repeat::Off, &[1], Some(3)),
            (0, Repeat::Off, &[0], Some(2)),
            (1, Repeat::Off, &[0, 1, 2], Some(4)),
            (1, Repeat::One, &[1], Some(3)),
            // Bài cuối: lặp tất cả thì quay về đầu, không thì chẳng còn bài nào phía sau.
            (3, Repeat::All, &[3], Some(1)),
            (3, Repeat::Off, &[3], None),
            (1, Repeat::Off, &[0, 1, 2, 3], None),
        ];
        for dop in [false, true] {
            for (at, repeat, gone, next) in cases {
                println!("DoP {dop}, đang chờ {at}, {repeat:?}, xoá {gone:?}");
                let (p, ctl) = launch(dop);
                let mut old = session(&LIST, at);
                old.queue.repeat = repeat;
                restore(&p, old);
                let all = ids(&p);
                let gone = gone.iter().map(|&i| all[i]).collect();
                let s = after(&p, [Command::Remove(gone)]);
                assert_untouched(&ctl);
                match next {
                    Some(tag) => {
                        assert_waiting(&s, LIST[tag as usize - 1], 0);
                        assert_eq!(s.duration_secs(), None, "chưa biết gì về bài mới");
                        p.send(Command::Play);
                        assert_eq!(first_heard(&p, &ctl, dop), (tag, 0));
                    }
                    None => {
                        assert_eq!((s.state, &s.path), (PlayState::Stopped, &None));
                        assert_eq!((s.spot(), s.queue.current), (None, None));
                        p.send(Command::Play);
                        if s.queue.items.is_empty() {
                            assert_untouched(&ctl);
                        } else {
                            // Không còn bài nào phía sau: Phát thì từ đầu danh sách.
                            assert_eq!(first_heard(&p, &ctl, dop), (1, 0));
                        }
                    }
                }
            }
        }
    });
}

/// Khi đang trộn, "bài đứng sau" là bài kế trong thứ tự phát, không phải trong danh sách.
#[test]
fn removing_the_waiting_track_follows_the_shuffled_order() {
    with_timeout(20, || {
        let (p, ctl) = launch(false);
        let mut old = session(&LIST, 1);
        old.queue.list.order = Some(vec![2, 0, 3, 1]);
        assert_waiting(&restore(&p, old), LIST[0], AT);
        let s = after(&p, [Command::Remove(vec![ids(&p)[0]])]);
        assert_waiting(&s, LIST[3], 0);
        assert_untouched(&ctl);
    });
}

#[test]
fn clearing_and_restoring_the_previous_list_while_waiting() {
    with_timeout(20, || {
        let (p, ctl) = launch(false);
        let mut old = session(&["@5-e", "@6-f"], 0);
        old.queue.previous = Some(list(&LIST, Cursor::At(2)));
        assert_waiting(&restore(&p, old.clone()), "@5-e", AT);
        // Bài từng bị ngắt của danh sách trước chờ từ đầu bài.
        let s = after(&p, [Command::RestoreQueue]);
        assert_eq!(s.queue.items.len(), 4);
        assert_waiting(&s, LIST[2], 0);
        assert_untouched(&ctl);
        p.send(Command::Play);
        assert_eq!(first_heard(&p, &ctl, false), (3, 0));

        let (p, ctl) = launch(false);
        restore(&p, old);
        let s = after(&p, [Command::ClearQueue]);
        assert_eq!(
            (s.state, s.path, s.resume),
            (PlayState::Stopped, None, None)
        );
        assert!(s.queue.items.is_empty() && !s.queue.can_restore);
        p.send(Command::Play);
        assert_untouched(&ctl);
    });
}

// ---------- điều khiển trong lúc chờ ----------

#[test]
fn controls_while_waiting_never_open_a_file() {
    with_timeout(20, || {
        let (p, ctl) = launch(false);
        restore(&p, session(&LIST, 1));
        let s = after(&p, [Command::Seek(30.0)]);
        assert_waiting(&s, LIST[1], 30 * u64::from(RATE));
        // Trước: quá 3 giây thì về đầu bài, không thì sang bài trước.
        assert_waiting(&after(&p, [Command::Previous]), LIST[1], 0);
        assert_waiting(&after(&p, [Command::Previous]), LIST[0], 0);
        assert_waiting(&after(&p, [Command::Previous]), LIST[0], 0);
        // Bài chưa từng mở thì chưa biết độ dài, nên chưa tua được.
        assert_waiting(&after(&p, [Command::Seek(30.0)]), LIST[0], 0);
        assert_waiting(&after(&p, [Command::Next, Command::Next]), LIST[2], 0);
        assert_waiting(&after(&p, [Command::Next, Command::Next]), LIST[3], 0);
        assert_untouched(&ctl);
        p.send(Command::Play);
        assert_eq!(first_heard(&p, &ctl, false), (4, 0));

        let (p, ctl) = launch(false);
        restore(&p, session(&LIST, 1));
        let s = after(&p, [Command::Stop]);
        assert_eq!(
            (name_of(&s).as_str(), s.state),
            (LIST[1], PlayState::Stopped)
        );
        assert_eq!((s.position_secs(), s.duration_secs()), (0.0, Some(60.0)));
        let s = after(&p, [Command::Pause, Command::Seek(20.0)]);
        assert_eq!((s.position_secs(), s.state), (20.0, PlayState::Stopped));
        let s = after(&p, [Command::Next]);
        assert_eq!(
            (name_of(&s).as_str(), s.state),
            (LIST[2], PlayState::Stopped)
        );
        assert_untouched(&ctl);
        p.send(Command::TogglePause);
        assert_eq!(first_heard(&p, &ctl, false), (3, 0));
    });
}

/// Nhấp đúp hay mở danh sách khác là yêu cầu mới: phát từ đầu bài, kể cả chính bài đang chờ.
#[test]
fn choosing_a_track_forgets_the_old_position() {
    with_timeout(20, || {
        for pick in [1, 3] {
            let (p, ctl) = launch(false);
            restore(&p, session(&LIST, 1));
            p.send(Command::Jump {
                id: ids(&p)[pick],
                autoplay: true,
            });
            assert_eq!(first_heard(&p, &ctl, false), (pick as u32 + 1, 0));
        }
    });
}

/// Mở app bằng một file: phát file đó; danh sách của phiên cũ lấy lại được, bài từng bị ngắt phát
/// lại từ đầu bài.
#[test]
fn a_file_opened_right_after_restoring_keeps_the_old_list_recoverable() {
    with_timeout(30, || {
        let (p, ctl) = launch(false);
        let mut old = session(&LIST, 1);
        old.queue.list.order = Some(vec![2, 3, 0, 1]);
        old.queue.repeat = Repeat::All;
        // Output đứng yên, để bài vừa mở không phát hết trước khi test kịp bấm nút.
        ctl.stall.store(true, Ordering::SeqCst);
        p.send(Command::RestoreSession(Box::new(old)));
        p.send(Command::Open {
            paths: vec!["@7-mid".into(), "@8-g".into()],
            start: Some(0),
            autoplay: true,
        });
        let s = wait_for(&p, "bài vừa mở", |s| s.info.is_some());
        assert_eq!(
            (name_of(&s).as_str(), s.state),
            ("@7-mid", PlayState::Playing)
        );
        assert!(s.queue.can_restore && s.resume.is_none());
        assert_eq!((s.queue.shuffle, s.queue.repeat), (true, Repeat::All));
        p.send(Command::RestoreQueue);
        wait_for(&p, "danh sách cũ", |s| s.queue.items.len() == 4);
        let opened = ctl.source_opens.lock().expect("lock").clone();
        let old = opened.iter().any(|n| LIST[..2].contains(&n.as_str()));
        assert!(
            !old,
            "bài của phiên cũ chỉ được mở khi tới lượt: {opened:?}"
        );
        ctl.stall.store(false, Ordering::SeqCst);
        assert_eq!(first_heard(&p, &ctl, false), (7, 0));
        wait_for(&p, "bài từng bị ngắt", |s| {
            s.state == PlayState::Playing && name_of(s) == LIST[3] && s.position_frames > 1000
        });
        assert_eq!(tags(&heard(&ctl, false)), [7, 4]);
    });
}

#[test]
fn a_late_session_does_not_replace_what_the_user_opened() {
    with_timeout(20, || {
        let (p, _ctl) = launch(false);
        assert!(!p.status().restored);
        open_all(&p, &["@5-e"], true);
        let s = restore(&p, session(&LIST, 1));
        assert_eq!((s.queue.items.len(), s.resume), (1, None));
        // Lần đầu dùng app: phiên trống cũng báo là đã nhận.
        let (p, ctl) = launch(false);
        let s = restore(&p, Session::default());
        assert_eq!(
            (s.state, &s.path, s.spot()),
            (PlayState::Stopped, &None, None)
        );
        assert_untouched(&ctl);
        // Danh sách có mà không có bài nào đang chọn: Phát thì từ bài kế.
        let (p, ctl) = launch(false);
        let mut old = session(&LIST, 0);
        old.queue.list.cursor = Cursor::Gap(2);
        let s = restore(&p, old);
        assert_eq!(
            (s.state, &s.path, s.spot()),
            (PlayState::Stopped, &None, None)
        );
        p.send(Command::Play);
        assert_eq!(first_heard(&p, &ctl, false), (3, 0));
    });
}

/// Không có bài nào đang chờ (bài cuối vừa bị xoá, hoặc phiên cũ không đứng ở bài nào): Kế và
/// Trước chỉ chọn bài, bấm Phát mới mở file.
#[test]
fn next_and_previous_without_a_waiting_track_only_select() {
    with_timeout(20, || {
        let (p, ctl) = launch(false);
        restore(&p, session(&LIST, 3));
        after(&p, [Command::Remove(vec![ids(&p)[3]])]);
        let more = Command::Enqueue {
            paths: vec!["@8-h".into()],
            autoplay: true,
        };
        let s = after(&p, [more, Command::Next]);
        assert_eq!(
            (name_of(&s).as_str(), s.state),
            ("@8-h", PlayState::Stopped)
        );
        assert_eq!(s.spot(), Some(Spot::START));
        let s = after(&p, [Command::Previous]);
        assert_eq!(
            (name_of(&s).as_str(), s.state),
            (LIST[2], PlayState::Stopped)
        );
        assert_untouched(&ctl);
        p.send(Command::Play);
        assert_eq!(first_heard(&p, &ctl, false), (3, 0));
    });
}

// ---------- mở hỏng, mở chậm ----------

/// Ổ mạng chưa nối: đứng yên ở bài và chỗ đó, không thử các bài khác. Nối lại rồi bấm Phát là
/// nghe tiếp.
#[test]
fn unreachable_track_stays_put_and_can_be_retried() {
    with_timeout(30, || {
        for dop in [false, true] {
            let (p, ctl) = launch(dop);
            ctl.offline.store(true, Ordering::SeqCst);
            restore(&p, session(&LIST, 1));
            for tries in 1..=3 {
                p.send(Command::Play);
                let s = wait_for(&p, "báo lỗi", |s| {
                    files(&ctl) == tries && s.notice.is_some() && s.state == PlayState::Paused
                });
                assert_waiting(&s, LIST[1], AT);
                let notice = s.notice.unwrap_or_default();
                assert!(notice.contains("Chưa mở được @2-b.sacd"), "{notice}");
                assert_eq!((s.error, s.queue.items.len()), (None, 4));
                let failed: Vec<bool> = s.queue.items.iter().map(|x| x.failed).collect();
                assert_eq!(failed, [false, true, false, false]);
            }
            thread::sleep(Duration::from_millis(50));
            assert_eq!((files(&ctl), opens(&ctl)), (3, 0), "không tự thử lại");

            ctl.offline.store(false, Ordering::SeqCst);
            p.send(Command::Play);
            assert_eq!(first_heard(&p, &ctl, dop), (2, counted(dop, AT)));
            let s = p.status();
            assert_eq!((s.notice, s.error), (None, None));
            assert!(s.queue.items.iter().all(|x| !x.failed));
        }
        // Bỏ qua bằng nút Kế: hết thông báo, bài sau vẫn chờ bấm Phát.
        let (p, ctl) = launch(false);
        restore(&p, session(&["@1-a", "missing", "@3-c"], 1));
        p.send(Command::Play);
        wait_for(&p, "báo lỗi", |s| s.notice.is_some());
        let s = after(&p, [Command::Next]);
        assert_waiting(&s, "@3-c", 0);
        assert_eq!((s.notice, files(&ctl), opens(&ctl)), (None, 1, 0));
        p.send(Command::Play);
        assert_eq!(first_heard(&p, &ctl, false), (3, 0));
    });
}

#[test]
fn slow_track_can_be_paused_stopped_or_skipped_while_it_opens() {
    const NAMES: [&str; 3] = ["@1-a.sacd", "@2-slow.sacd", "@3-c.sacd"];
    const SLOW_MS: usize = 700;
    let past_slow = || thread::sleep(Duration::from_millis(SLOW_MS as u64 + 200));
    with_timeout(60, move || {
        for dop in [false, true] {
            let open = || {
                let (p, ctl) = launch(dop);
                ctl.slow_ms.store(SLOW_MS, Ordering::SeqCst);
                restore(&p, session(&NAMES, 1));
                p.send(Command::Play);
                let s = wait_for(&p, "đang mở", |s| s.opening);
                assert_eq!(
                    (name_of(&s).as_str(), s.state),
                    (NAMES[1], PlayState::Playing)
                );
                assert_eq!(s.spot().map(|x| x.frame), Some(AT), "vẫn hiện đúng vị trí");
                assert!(!s.awaiting_play);
                (p, ctl)
            };
            // Dừng: bỏ lần mở, vị trí còn nguyên, kết quả tới muộn không được phát.
            let (p, ctl) = open();
            assert_waiting(&after(&p, [Command::Stop]), NAMES[1], AT);
            past_slow();
            assert_waiting(&p.status(), NAMES[1], AT);
            assert_eq!(opens(&ctl), 0);
            p.send(Command::Play);
            assert_eq!(first_heard(&p, &ctl, dop), (2, counted(dop, AT)));

            // Tạm dừng: mở xong vẫn im lặng ở đúng chỗ đó.
            let (p, ctl) = open();
            p.send(Command::TogglePause);
            let s = wait_for(&p, "mở xong", |s| s.info.is_some());
            assert_eq!((s.state, s.resume), (PlayState::Paused, None));
            assert_eq!((s.position_frames, opens(&ctl)), (AT, 0));
            p.send(Command::Play);
            assert_eq!(first_heard(&p, &ctl, dop), (2, counted(dop, AT)));

            // Tua khi đang mở.
            let (p, ctl) = open();
            p.send(Command::Seek(1.0));
            assert_eq!(
                first_heard(&p, &ctl, dop),
                (2, counted(dop, u64::from(RATE)))
            );

            // Kế, hoặc xoá đúng bài đó: đã bấm Phát nên bài sau phát luôn, từ đầu bài.
            let (p, ctl) = open();
            p.send(Command::Next);
            assert_eq!(first_heard(&p, &ctl, dop), (3, 0));
            let (p, ctl) = open();
            p.send(Command::Remove(vec![ids(&p)[1]]));
            assert_eq!(first_heard(&p, &ctl, dop), (3, 0));
            past_slow();
            assert_eq!(tags(&heard(&ctl, dop)), [3]);
        }
    });
}

/// Bật DoP khi đang mở file: không được tự phát nữa, phải bấm Phát lại.
#[test]
fn turning_dop_on_while_the_file_opens_waits_for_play_again() {
    with_timeout(20, || {
        let (p, ctl) = launch(false);
        ctl.slow_ms.store(700, Ordering::SeqCst);
        restore(&p, session(&["@2-slow.sacd"], 0));
        p.send(Command::Play);
        wait_for(&p, "đang mở", |s| s.opening);
        p.send(set_dop(Some("dac"), Some(64)));
        let s = wait_for(&p, "mở xong", |s| s.info.is_some());
        assert!(s.awaiting_play && s.state == PlayState::Paused);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(opens(&ctl), 0);
        p.send(Command::Play);
        assert_eq!(first_heard(&p, &ctl, true), (2, counted(true, AT)));
    });
}

#[test]
fn track_that_cannot_seek_reports_and_still_plays_from_the_start() {
    with_timeout(20, || {
        let (p, ctl) = launch(false);
        restore(&p, session(&["@1-noseek", "@2-b"], 0));
        p.send(Command::Play);
        let s = wait_for(&p, "báo lỗi", |s| s.error.is_some());
        assert_eq!((s.state, s.queue.items.len()), (PlayState::Stopped, 2));
        assert_eq!(opens(&ctl), 0);
        p.send(Command::Jump {
            id: ids(&p)[0],
            autoplay: true,
        });
        assert_eq!(first_heard(&p, &ctl, false), (1, 0));
    });
}

/// Mọi lệnh không phải "phát": dù theo thứ tự nào cũng không mở file, không mở thiết bị, không
/// chuyển sang trạng thái đang phát.
#[test]
fn random_edits_while_waiting_never_play() {
    with_timeout(60, || {
        let mut rng = Rng::new(random_seed());
        for _ in 0..40 {
            let (p, ctl) = launch(rng.below(2) == 0);
            let mut old = session(&LIST, rng.below(4));
            if rng.below(2) == 0 {
                old.queue.list.order = Some(vec![1, 3, 0, 2]);
            }
            old.queue.previous = Some(list(&["@5-e", "@6-f", "@7-g"], Cursor::At(rng.below(3))));
            restore(&p, old);
            for _ in 0..25 {
                let all = ids(&p);
                let pick = |rng: &mut Rng| all.get(rng.below(all.len() + 1)).copied();
                let cmd = match rng.below(14) {
                    0 => Command::Remove(pick(&mut rng).into_iter().collect()),
                    1 => Command::MoveBefore {
                        ids: pick(&mut rng).into_iter().collect(),
                        before: pick(&mut rng),
                    },
                    2 if !all.is_empty() => Command::Enqueue {
                        paths: vec!["@8-h".into()],
                        autoplay: true,
                    },
                    3 => Command::Next,
                    4 => Command::Previous,
                    5 => Command::SetShuffle(rng.below(2) == 0),
                    6 => Command::SetRepeat([Repeat::Off, Repeat::One, Repeat::All][rng.below(3)]),
                    7 => Command::Seek(rng.below(60) as f64),
                    8 => Command::Pause,
                    9 => Command::Stop,
                    10 => Command::RestoreQueue,
                    11 => set_dop(
                        [None, Some("d1"), Some("d2")][rng.below(3)],
                        [None, Some(64)][rng.below(2)],
                    ),
                    12 => Command::RestoreSession(Box::new(session(&["@9-i"], 0))),
                    _ => Command::SetVolume(rng.below(101) as f32 / 100.0),
                };
                // Danh sách trống thì phiên khác được nhận, thêm bài thì phát: ngoài phạm vi test.
                println!("{cmd:?}");
                let s = after(&p, [cmd]);
                assert_ne!(s.state, PlayState::Playing);
                assert_eq!(s.resume.is_some(), s.path.is_some());
                assert_eq!(s.resume.is_some(), s.queue.current.is_some());
                if let Some(id) = s.queue.current {
                    let item = s.queue.items.iter().find(|x| x.id == id);
                    let path = item.map(|x| x.path.to_path_buf());
                    assert_eq!(path, s.path, "đang chờ đúng bài hiện tại");
                }
            }
            assert_eq!((files(&ctl), opens(&ctl)), (0, 0));
            let last: Option<PathBuf> = p.status().path;
            // Số bài chỉ đọc được từ mẫu khi không giảm âm lượng.
            p.send(Command::SetVolume(1.0));
            p.send(Command::Play);
            if let Some(last) = last {
                let want: u32 = last.to_string_lossy()[1..2].parse().expect("số bài");
                let dop =
                    p.status().config.dop_max.is_some() && last.to_string_lossy().contains("sacd");
                assert_eq!(first_heard(&p, &ctl, dop).0, want);
            }
        }
    });
}

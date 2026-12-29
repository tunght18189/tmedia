use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::*;
use crate::engine::player::testing::random_seed;

/// Vé trong bộ nhớ.
struct Paper(Arc<AtomicBool>);

impl Ticket for Paper {
    fn take(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }
}

/// `D:\nhac\<name>`, hoặc đường dẫn tuyệt đối tương ứng ở hệ khác.
fn song(name: &str) -> PathBuf {
    std::path::absolute(format!("/nhac/{name}")).expect("tuyệt đối")
}

#[track_caller]
fn songs(names: &[&str]) -> Vec<PathBuf> {
    names.iter().map(|n| song(n)).collect()
}

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Một hộp thư đã qua lúc khởi động, với đồng hồ giả.
struct Desk {
    inbox: Inbox,
    start: Instant,
    sleeps: Arc<AtomicU64>,
}

impl Desk {
    fn new() -> Self {
        let inbox = Inbox::local(Vec::new());
        let sleeps = Arc::new(AtomicU64::new(0));
        let n = sleeps.clone();
        inbox.attach(|| {}, move || n.load(Ordering::SeqCst));
        let start = Instant::now();
        assert_eq!(inbox.collect(start), []);
        Self {
            inbox,
            start,
            sleeps,
        }
    }

    /// Một tiến trình chạy lúc `born` gửi `names`, tới nơi lúc `at`. Trả lá vé.
    fn send(&self, born: u64, at: u64, names: &[&str]) -> Arc<AtomicBool> {
        let taken = Arc::new(AtomicBool::new(false));
        self.inbox.shared.lock().add(Batch {
            paths: songs(names),
            born: ms(100_000 + born),
            arrived: self.start + ms(at),
            sleeps: Some(self.sleeps.load(Ordering::SeqCst)),
            ticket: Some(Box::new(Paper(taken.clone()))),
        });
        taken
    }

    fn collect(&self, at: u64) -> Vec<Delivery> {
        self.inbox.collect(self.start + ms(at))
    }
}

fn delivery(names: &[&str], group: u64) -> Delivery {
    Delivery {
        paths: songs(names),
        group,
        sleeps: Some(0),
    }
}

#[test]
fn files_opened_together_become_one_sorted_list() {
    let d = Desk::new();
    // Explorer chạy các tiến trình theo thứ tự khó đoán.
    let order = ["10.flac", "2.flac", "1.flac", "3.dsf"];
    let taken: Vec<_> = (0..4)
        .map(|i| d.send(i * 60, i * 60 + 40, &[order[i as usize]]))
        .collect();
    assert_eq!(d.collect(400), [], "còn có thể có file tới nữa");
    assert!(taken.iter().all(|t| !t.load(Ordering::SeqCst)));
    let want = ["1.flac", "2.flac", "3.dsf", "10.flac"];
    assert_eq!(d.collect(620), [delivery(&want, 1)]);
    assert!(taken.iter().all(|t| t.load(Ordering::SeqCst)));
    assert_eq!(d.collect(5000), []);

    // Một tiến trình thì giữ thứ tự người dùng gõ, và là lần mở mới.
    d.send(60_000, 60_000, &["9.flac", "4.flac"]);
    assert_eq!(d.collect(60_400), [delivery(&["9.flac", "4.flac"], 2)]);
}

#[test]
fn files_that_come_late_belong_to_the_same_group() {
    let d = Desk::new();
    // Mỗi 100 ms một file: không bao giờ yên, nên mở khi file đầu đã chờ 1,5 s.
    let names: Vec<String> = (0..30).map(|i| format!("{i}.flac")).collect();
    let mut got = Vec::new();
    for i in 0..60u64 {
        if let Some(name) = names.get(i as usize) {
            d.send(i * 100, i * 100, &[name]);
        }
        got.extend(d.collect(i * 100));
    }
    assert!(
        got.len() >= 2 && got.iter().all(|g| g.group == 1),
        "{got:?}"
    );
    let all: Vec<_> = got.iter().flat_map(|g| g.paths.clone()).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    assert_eq!(all, songs(&refs));

    // Nhấp đúp bài khác vài giây sau là một lần mở mới, dù app nhận cả hai cùng lúc.
    d.send(20_000, 21_000, &["a.flac"]);
    d.send(22_000, 21_100, &["b.flac"]);
    assert_eq!(
        d.collect(21_500),
        [delivery(&["a.flac"], 2), delivery(&["b.flac"], 3)]
    );
}

#[test]
fn a_sender_that_gave_up_keeps_its_files() {
    let d = Desk::new();
    let gone = d.send(0, 0, &["a.flac"]);
    d.send(10, 10, &["b.flac"]);
    gone.store(true, Ordering::SeqCst);
    assert_eq!(d.collect(500), [delivery(&["b.flac"], 1)]);
}

#[test]
fn an_empty_request_only_raises_the_window() {
    let d = Desk::new();
    assert!(!d.inbox.take_raise());
    let taken = d.send(0, 0, &[]);
    assert!(d.inbox.take_raise() && !d.inbox.take_raise());
    assert_eq!(d.collect(0), []);
    assert!(taken.load(Ordering::SeqCst), "nhận ngay, không chờ gom");
    assert_eq!(d.inbox.wait(d.start), None);
}

#[test]
fn a_closing_window_gives_everything_back() {
    let mut d = Desk::new();
    let before = d.send(0, 0, &["a.flac"]);
    d.inbox.close();
    let after = d.send(0, 0, &["b.flac"]);
    assert_eq!(d.collect(5000), []);
    for t in [before, after] {
        assert_eq!(Arc::strong_count(&t), 1, "đường nối đã đóng");
        assert!(!t.load(Ordering::SeqCst), "vé còn nguyên cho bên gửi");
    }
}

#[test]
fn a_starting_window_accepts_at_once() {
    let inbox = Inbox::local(songs(&["2.flac"]));
    let taken = Arc::new(AtomicBool::new(false));
    inbox.shared.lock().add(Batch {
        paths: songs(&["1.flac"]),
        born: ms(500),
        arrived: Instant::now(),
        sleeps: Some(0),
        ticket: Some(Box::new(Paper(taken.clone()))),
    });
    assert!(taken.load(Ordering::SeqCst));
    let got = inbox.collect(Instant::now() + QUIET);
    assert_eq!(got, [delivery(&["1.flac", "2.flac"], 1)]);
}

#[test]
fn sleeping_while_files_wait_means_no_autoplay() {
    let d = Desk::new();
    d.send(0, 0, &["a.flac"]);
    d.sleeps.store(1, Ordering::SeqCst);
    d.send(10, 10, &["b.flac"]);
    let [got] = &d.collect(500)[..] else {
        panic!("một nhóm")
    };
    assert_eq!((got.paths.len(), got.sleeps), (2, None));
    d.send(9000, 9000, &["c.flac"]);
    assert_eq!(d.collect(9500)[0].sleeps, Some(1));
}

#[test]
fn the_clock_does_not_count_sleep_but_remembers_it() {
    let mut c = Clock::new();
    c.advance(ms(50));
    assert_eq!(c.advance(ms(1000)), ms(1050));
    assert!(!c.slept);
    assert_eq!(c.advance(Duration::from_secs(3600)), ms(1050));
    assert!(c.slept);
    assert_eq!(c.advance(ms(10)), ms(1060));
}

#[test]
fn arguments_become_absolute_and_never_include_the_app_itself() {
    let here = std::env::current_dir().expect("thư mục");
    let args = [
        "nhac/a.flac",
        "TMedia.exe",
        "D:/x/tmedia.EXE",
        "TMedia-Portable.exe",
        "NUL",
        "",
    ];
    let mut got = files_from(args.iter().map(PathBuf::from));
    if cfg!(not(windows)) {
        got.retain(|p| !p.ends_with("NUL"));
    }
    assert_eq!(got, [here.join("nhac").join("a.flac")]);
    let me = std::env::current_exe().expect("exe");
    assert_eq!(files_from([me].into_iter()), [] as [PathBuf; 0]);
}

#[test]
fn packets_survive_the_trip_and_damage_is_refused() {
    fn decode(bytes: &[u8]) -> Option<(u64, Vec<PathBuf>)> {
        let (head, body) = bytes.split_first_chunk::<{ packet::HEAD }>()?;
        let head = packet::head(head)?;
        Some((head.nonce, packet::body(&head, body)?))
    }
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut paths = songs(&["Diễm xưa.flac", "a b.m3u8"]);
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        // Tên không phải Unicode hợp lệ, và đường dẫn mạng.
        let odd = [0x44, 0x3A, 0x5C, 0xD800, 0x2E, 0x66];
        paths.push(std::ffi::OsString::from_wide(&odd).into());
        paths.push(r"\\nas\nhac\a.dsf".into());
    }
    let good = packet::encode(7, &paths).expect("gói");
    assert_eq!(decode(&good), Some((7, paths)));
    let empty = packet::encode(1, &[]).expect("gói");
    assert_eq!(decode(&empty), Some((1, vec![])));

    for bad in ["nhac/a.flac", ""] {
        assert_eq!(packet::encode(1, &[bad.into()]), None, "{bad:?}");
    }
    #[cfg(windows)]
    for bad in [
        r"\\.\PhysicalDrive0",
        r"\\?\GLOBALROOT\x",
        r"C:a.flac",
        r"\a",
    ] {
        assert_eq!(packet::encode(1, &[bad.into()]), None, "{bad:?}");
    }
    assert_eq!(
        packet::encode(1, &vec![song("a"); packet::MAX_PATHS + 1]),
        None
    );
    let long = vec![song(&"x".repeat(200)); packet::MAX_BYTES / 400];
    assert_eq!(packet::encode(1, &long), None);

    // Cắt cụt, hỏng một byte, và rác: không panic, và không bao giờ lọt đường dẫn không hợp lệ.
    for n in 0..good.len() {
        assert_eq!(decode(&good[..n]), None);
    }
    let seed = random_seed();
    let mut rng = crate::engine::player::testing::Rng::new(seed);
    for _ in 0..20_000 {
        let mut b = good.clone();
        for _ in 0..=rng.below(4) {
            let at = rng.below(b.len());
            b[at] = rng.below(256) as u8;
        }
        if let Some((_, paths)) = decode(&b) {
            assert!(paths.iter().all(|p| acceptable(p)));
        }
        let junk: Vec<u8> = (0..rng.below(80)).map(|_| rng.below(256) as u8).collect();
        assert_eq!(decode(&junk), None);
    }
}

/// Named pipe thật, tên riêng cho từng test.
#[cfg(windows)]
mod real {
    use super::*;

    struct Room {
        dir: tempfile::TempDir,
    }

    impl Room {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            Self { dir }
        }

        fn paths(&self) -> AppPaths {
            AppPaths {
                portable: true,
                fallback: false,
                exe_dir: self.dir.path().into(),
                data_dir: self.dir.path().into(),
            }
        }

        fn door(&self) -> pipe::Door {
            pipe::Door::of(self.dir.path()).expect("tên pipe")
        }

        fn enter(&self, names: &[&str]) -> Option<Entry> {
            enter(&self.paths(), songs(names))
        }
    }

    /// Cửa sổ đang chạy: gọi `collect` đều như `logic()`, tới khi `stop`.
    fn run(entry: &Entry, stop: &AtomicBool) -> Vec<Delivery> {
        let mut got = Vec::new();
        // Test hỏng ở luồng khác thì `stop` không bao giờ bật.
        let start = Instant::now();
        while !stop.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(60) {
            got.extend(entry.inbox.collect(Instant::now()));
            thread::sleep(ms(5));
        }
        got
    }

    /// Nối vào mà chưa gửi gì. Cửa sổ có thể đang bận nhận lần nối trước.
    fn dial(door: &pipe::Door) -> std::os::windows::io::OwnedHandle {
        for _ in 0..500 {
            if let Some(line) = door.dial(false) {
                return line;
            }
            thread::sleep(ms(5));
        }
        panic!("không nối được")
    }

    fn all(got: &[Delivery]) -> Vec<PathBuf> {
        got.iter().flat_map(|d| d.paths.clone()).collect()
    }

    #[test]
    fn many_senders_reach_the_running_window() {
        let room = Room::new();
        let main = room.enter(&[]).expect("cửa sổ chính");
        assert!(main.claim.is_some());
        main.inbox.collect(Instant::now());
        let woken = Arc::new(AtomicU64::new(0));
        let n = woken.clone();
        let wake = move || {
            n.fetch_add(1, Ordering::SeqCst);
        };
        main.inbox.attach(wake, || 0);
        let stop = AtomicBool::new(false);
        let names: Vec<String> = (0..40).map(|i| format!("{i}.flac")).collect();
        let got = thread::scope(|s| {
            let window = s.spawn(|| run(&main, &stop));
            let senders: Vec<_> = names
                .iter()
                .map(|n| s.spawn(|| room.enter(&[n]).is_none()))
                .collect();
            for t in senders {
                assert!(t.join().expect("join"), "tiến trình mới phải thoát");
            }
            stop.store(true, Ordering::SeqCst);
            window.join().expect("join")
        });
        // Cùng một tiến trình test nên cùng một nhóm.
        assert!(got.iter().all(|d| d.group == 1));
        let mut paths = all(&got);
        sort_paths(&mut paths);
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(paths, songs(&refs), "đủ, không thừa");
        assert!(woken.load(Ordering::SeqCst) > 0 && main.inbox.take_raise());
    }

    /// Cửa sổ chính treo: đúng một cửa sổ dự phòng, các lần mở khác vào đó. Cửa sổ chính tỉnh lại
    /// thì không mở gì.
    #[test]
    fn a_frozen_window_is_replaced_by_only_one_more() {
        let room = Room::new();
        let main = room.enter(&[]).expect("cửa sổ chính");
        main.inbox.collect(Instant::now());
        let names = ["1.flac", "2.flac", "3.flac", "4.flac", "5.flac", "6.flac"];
        let t = Instant::now();
        let entries: Vec<Entry> = thread::scope(|s| {
            let all: Vec<_> = names.iter().map(|n| s.spawn(|| room.enter(&[n]))).collect();
            let all = all.into_iter().map(|t| t.join().expect("join"));
            all.flatten().collect()
        });
        let took = t.elapsed();
        assert!(took >= PATIENCE && took < PATIENCE * 3, "{took:?}");
        let [second] = &entries[..] else {
            panic!("{} cửa sổ", entries.len())
        };
        assert!(second.claim.is_none());
        let later = Instant::now() + LONGEST;
        assert_eq!(main.inbox.collect(later), [], "vé đã thuộc về bên gửi");
        assert_eq!(all(&second.inbox.collect(later)), songs(&names));
    }

    /// Cửa sổ chính đóng trong lúc file đang chờ: tiến trình mới lên làm cửa sổ chính.
    #[test]
    fn closing_hands_the_files_to_the_next_window() {
        let room = Room::new();
        let mut main = room.enter(&[]).expect("cửa sổ chính");
        main.inbox.collect(Instant::now());
        thread::scope(|s| {
            let next = s.spawn(|| room.enter(&["a.flac"]));
            while main.inbox.wait(Instant::now()).is_none() {
                thread::sleep(ms(1));
            }
            main.inbox.close();
            thread::sleep(ms(100));
            drop(main);
            let next = next.join().expect("join").expect("mở cửa sổ mới");
            assert!(next.claim.is_some());
            let got = next.inbox.collect(Instant::now() + LONGEST);
            assert_eq!(all(&got), songs(&["a.flac"]));
        });
    }

    /// Hết giờ rơi đúng lúc cửa sổ chính nhận, nhiều lần: luôn đúng một bên mở.
    #[test]
    fn exactly_one_side_wins_when_time_runs_out() {
        for nonce in 0..3000 {
            let (mine, theirs) = pipe::testing::ticket_pair(1 << 40 | nonce);
            let go = std::sync::Barrier::new(2);
            let wins = thread::scope(|s| {
                let far = s.spawn(|| {
                    go.wait();
                    theirs.take()
                });
                go.wait();
                u8::from(mine.take()) + u8::from(far.join().expect("join"))
            });
            assert_eq!(wins, 1);
            assert!(!mine.take() && !theirs.take());
        }
    }

    /// Như trên nhưng qua đường nối thật: cửa sổ chính nhận quanh thời điểm bên gửi bỏ cuộc.
    #[test]
    fn a_late_answer_over_the_pipe_has_one_outcome() {
        let mut sides = [0, 0];
        thread::scope(|s| {
            let runs: Vec<_> = (0..24u64)
                .map(|i| {
                    s.spawn(move || {
                        let room = Room::new();
                        let main = room.enter(&[]).expect("cửa sổ chính");
                        main.inbox.collect(Instant::now());
                        let door = room.door();
                        let files = songs(&["a.flac"]);
                        thread::scope(|s| {
                            let sender = s.spawn(|| {
                                let mut clock = Clock::new();
                                door.send(false, &files, &mut clock, Duration::ZERO)
                            });
                            // Bên gửi bỏ cuộc sau ANSWER, đo từ lúc nối được.
                            thread::sleep(ANSWER - ms(24) + ms(4 * i));
                            let got = main.inbox.collect(Instant::now());
                            let handed = sender.join().expect("join");
                            assert_eq!(handed, all(&got) == files, "lần {i}");
                            assert_eq!(got.is_empty(), !handed, "lần {i}");
                            usize::from(handed)
                        })
                    })
                })
                .collect();
            for r in runs {
                sides[r.join().expect("join")] += 1;
            }
        });
        println!("bên gửi tự mở: {}, cửa sổ chính mở: {}", sides[0], sides[1]);
    }

    #[test]
    fn garbage_and_silence_do_not_block_others() {
        let room = Room::new();
        let main = room.enter(&[]).expect("cửa sổ chính");
        main.inbox.collect(Instant::now());
        let door = room.door();
        let good = packet::encode(u64::MAX, &songs(&["ma.flac"])).expect("gói");
        let silent: Vec<_> = (0..5).map(|_| dial(&door)).collect();
        let patience = Duration::from_secs(5);
        let huge = {
            let mut b = good.clone();
            b[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
            b
        };
        // Cuối cùng: gói đúng nhưng không có vé.
        for bytes in [
            &b"GET / HTTP/1.1\r\n\r\n12345678"[..],
            &good[..30],
            &huge,
            &good,
        ] {
            assert!(
                pipe::testing::send_raw(&dial(&door), bytes, patience),
                "phải đóng đường nối"
            );
        }
        assert_eq!(main.inbox.wait(Instant::now()), None);
        let stop = AtomicBool::new(false);
        let got = thread::scope(|s| {
            let window = s.spawn(|| run(&main, &stop));
            assert!(room.enter(&["a.flac"]).is_none());
            stop.store(true, Ordering::SeqCst);
            window.join().expect("join")
        });
        assert_eq!(all(&got), songs(&["a.flac"]));
        drop(silent);
    }

    /// Bản cài và bản portable: hai thư mục dữ liệu, hai app.
    #[test]
    fn another_data_folder_is_another_app() {
        let (a, b) = (Room::new(), Room::new());
        let first = a.enter(&[]).expect("bản cài");
        let second = b.enter(&["a.flac"]).expect("bản portable");
        assert!(first.claim.is_some() && second.claim.is_some());
        assert_eq!(first.inbox.collect(Instant::now() + LONGEST), []);
    }
}

/// Đuôi đăng ký "Open with" trong bộ cài, cả phần dọn khi cài lại, phải khớp những gì app mở được.
#[test]
fn installer_lists_the_same_types() {
    use crate::library::scan::AUDIO_EXTS;
    use crate::playlist::m3u;
    let iss = include_str!("../../installer/TMedia.iss");
    let mut want: Vec<(String, &str)> = Vec::new();
    want.extend(AUDIO_EXTS.iter().map(|e| (e.to_string(), "TMedia.Audio")));
    want.extend(m3u::EXTS.iter().map(|e| (e.to_string(), "TMedia.Playlist")));
    want.sort();

    let between = |line: &str, a: &str, b: &str| {
        let rest = line.split_once(a)?.1;
        Some(rest.split_once(b)?.0.to_string())
    };
    let collect = |ext: [&str; 2], id: [&str; 2]| {
        let lines = iss.lines().filter_map(|l| {
            let ext = between(l, ext[0], ext[1])?;
            Some((ext, between(l, id[0], id[1]).expect("có ProgID")))
        });
        let mut found: Vec<_> = lines.collect();
        found.sort();
        found
    };
    let want: Vec<_> = want.into_iter().map(|(e, p)| (e, p.to_string())).collect();
    let written = collect(
        [r#"Subkey: "Software\Classes\."#, r"\OpenWithProgids"],
        ["ValueName: \"", "\""],
    );
    assert_eq!(written, want);
    assert_eq!(collect(["  RemoveType('", "'"], ["', '", "'"]), want);

    // Mọi dòng registry chỉ cho người dùng hiện tại, theo ô chọn, và không ở bản portable.
    let registry = iss.split_once("[Registry]").expect("có").1;
    let registry = registry.split_once("[Run]").expect("có").0;
    for line in registry.lines().filter(|l| l.starts_with("Root:")) {
        assert!(line.starts_with("Root: HKCU;"), "{line}");
        assert!(
            line.ends_with("Tasks: openwith; Check: not IsPortable"),
            "{line}"
        );
    }
    assert!(!iss.contains("HKLM") && !iss.contains("UserChoice"));
}

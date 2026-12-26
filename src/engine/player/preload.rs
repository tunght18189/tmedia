//! Mở file ở luồng phụ, để ổ đĩa chậm không chặn luồng phát và không làm hở chỗ nối.

use std::path::Path;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use super::{Backends, ItemId, OpenSourceFn};
use crate::engine::decode::{DecodeError, Source, StreamKind};

/// Những gì quyết định kết quả mở output, trên cùng thiết bị và cấu hình. Hai bài trùng khoá thì
/// dùng chung được output đang mở, kể cả khi nó đã lùi từ DoP về PCM hay từ Exclusive về Shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FormatKey {
    /// Tần số của bản PCM.
    pub sample_rate: u32,
    pub channels: u16,
    /// Tốc độ DSD nếu bài này muốn phát qua DoP.
    pub dop_rate: Option<u32>,
}

pub(super) struct Loaded {
    /// Bản DoP nếu hợp với output đang mở, không thì bản PCM.
    pub source: Box<dyn Source>,
    /// Khoá của file, `dop_rate` là tốc độ DSD gốc (chưa xét cấu hình).
    pub format: FormatKey,
}

/// Mở một file. `dop`: khoá của output DoP đang mở; trùng khoá thì mở bản DoP luôn.
pub(super) fn load(
    open: &OpenSourceFn,
    open_dop: &OpenSourceFn,
    path: &Path,
    dop: Option<FormatKey>,
) -> Result<Loaded, DecodeError> {
    let mut source = open(path)?;
    let info = source.info();
    if info.kind != StreamKind::Pcm {
        return Err(DecodeError::Unsupported(
            "nguồn trả DSD thô cho đường PCM".into(),
        ));
    }
    let format = FormatKey {
        sample_rate: info.sample_rate,
        channels: info.channels,
        dop_rate: info.dsd_rate,
    };
    // Bản DoP không mở được thì để worker thử lại lúc mở output, rồi lùi về PCM kèm lý do.
    if dop == Some(format)
        && let Ok(s) = open_dop(path)
        && s.info().kind == StreamKind::Dop
    {
        source = s;
    }
    Ok(Loaded { source, format })
}

/// Một lần mở file ở luồng riêng: ổ mạng treo thì chỉ kẹt luồng đó, không ai phải chờ nó khi
/// đóng app. Bỏ `Job` thì kết quả tới muộn bị vứt ở chính luồng ấy.
pub(super) struct Job<T> {
    rx: mpsc::Receiver<Result<T, String>>,
    done: Option<Result<T, String>>,
}

impl<T: Send + 'static> Job<T> {
    pub fn spawn(open: impl FnOnce() -> Result<T, DecodeError> + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        // Không tạo được luồng, hoặc bộ giải mã panic: `tx` mất, `poll` trả lỗi, bài bị bỏ qua.
        let _ = thread::Builder::new()
            .name("tmedia-open-file".into())
            .spawn(move || {
                let _ = tx.send(open().map_err(|e| e.to_string()));
            });
        Self { rx, done: None }
    }

    /// Kết quả nếu đã xong, chờ tối đa `wait`.
    pub fn poll(&mut self, wait: Duration) -> Option<&Result<T, String>> {
        if self.done.is_none() {
            self.done = match self.rx.recv_timeout(wait) {
                Ok(r) => Some(r),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Some(Err("luồng mở file đã dừng bất ngờ".into()))
                }
            };
        }
        self.done.as_ref()
    }

    pub fn take(&mut self) -> Option<Result<T, String>> {
        self.poll(Duration::ZERO)?;
        self.done.take()
    }
}

type Outcome = Result<Loaded, String>;

/// Nhiều nhất một bài được mở: bài kế mở sẵn, hoặc bài người dùng vừa chọn.
pub(super) struct Preload {
    open: Arc<OpenSourceFn>,
    open_dop: Arc<OpenSourceFn>,
    job: Option<(ItemId, Job<Loaded>)>,
}

impl Preload {
    pub fn new(b: &Backends) -> Self {
        Self {
            open: b.open_source.clone(),
            open_dop: b.open_dop_source.clone(),
            job: None,
        }
    }

    /// Bài đang mở hoặc đã mở xong.
    pub fn wanted(&self) -> Option<ItemId> {
        self.job.as_ref().map(|j| j.0)
    }

    /// Mở `id`. Đang mở hoặc đã mở đúng bài đó thì không làm gì.
    pub fn request(&mut self, id: ItemId, path: Arc<Path>, dop: Option<FormatKey>) {
        if self.wanted() == Some(id) {
            return;
        }
        let (open, open_dop) = (self.open.clone(), self.open_dop.clone());
        let job = Job::spawn(move || load(&*open, &*open_dop, &path, dop));
        self.job = Some((id, job));
    }

    pub fn cancel(&mut self) {
        self.job = None;
    }

    /// Kết quả của bài đang chờ, nếu đã xong.
    pub fn ready(&mut self) -> Option<&Outcome> {
        self.wait(Duration::ZERO)
    }

    pub fn wait(&mut self, limit: Duration) -> Option<&Outcome> {
        self.job.as_mut()?.1.poll(limit)
    }

    /// Lấy kết quả nếu nó là của `id` và đã xong. Lấy rồi thì yêu cầu đó coi như hết.
    pub fn take(&mut self, id: ItemId) -> Option<Outcome> {
        if self.wanted() != Some(id) {
            return None;
        }
        let r = self.job.as_mut()?.1.take();
        if r.is_some() {
            self.job = None;
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Instant;

    use super::*;
    use crate::engine::player::Queue;
    use crate::engine::player::fakes::{self, FakeCtl};

    fn wait(p: &mut Preload) {
        let t = Instant::now();
        while p.ready().is_none() {
            assert!(t.elapsed() < Duration::from_secs(5), "mở sẵn quá lâu");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn items(names: &[&str]) -> Vec<(ItemId, Arc<Path>)> {
        let mut q = Queue::new(1);
        q.append(names.iter().map(Into::into).collect());
        let s = q.snapshot();
        s.items.iter().map(|x| (x.id, x.path.clone())).collect()
    }

    #[test]
    fn opens_the_form_that_fits_the_output() {
        let ctl = Arc::new(FakeCtl::default());
        let b = fakes::backends(&ctl);
        let load = |name: &str, dop| load(&*b.open_source, &*b.open_dop_source, name.as_ref(), dop);
        let pcm = load("sacd.dsf", None).expect("mở được");
        assert_eq!(pcm.source.info().kind, StreamKind::Pcm);
        let dop = load("sacd.dsf", Some(pcm.format)).expect("mở được");
        assert_eq!(dop.source.info().kind, StreamKind::Dop);
        assert_eq!(
            dop.format, pcm.format,
            "khoá không phụ thuộc bản nào được mở"
        );
        let other = load("a.flac", Some(pcm.format)).expect("mở được");
        assert_eq!(other.source.info().kind, StreamKind::Pcm);
        assert!(load("missing", None).is_err());
        assert!(load("dsd", None).is_err());
    }

    #[test]
    fn result_belongs_to_the_latest_request() {
        let ctl = Arc::new(FakeCtl::default());
        let mut b = fakes::backends(&ctl);
        // File "cham" bị giữ tới khi test cho qua.
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().expect("lock");
        let (inner, g) = (b.open_source.clone(), gate.clone());
        b.open_source = Arc::new(move |p| {
            if p.to_string_lossy().contains("cham") {
                drop(g.lock());
            }
            inner(p)
        });
        let mut p = Preload::new(&b);
        let it = items(&["cham.flac", "b.flac", "missing"]);
        p.request(it[0].0, it[0].1.clone(), None);
        assert!(p.ready().is_none());
        assert!(p.take(it[0].0).is_none());
        p.request(it[1].0, it[1].1.clone(), None);
        wait(&mut p);
        assert!(p.take(it[0].0).is_none(), "sai bài thì không trả");
        drop(held);
        thread::sleep(Duration::from_millis(20));
        assert!(p.take(it[1].0).is_some_and(|r| r.is_ok()));
        assert!(p.ready().is_none(), "kết quả của yêu cầu cũ bị bỏ");
        assert_eq!(p.wanted(), None);

        p.request(it[2].0, it[2].1.clone(), None);
        wait(&mut p);
        assert!(p.take(it[2].0).is_some_and(|r| r.is_err()));
        // Xin lại đúng bài đang chờ: không mở thêm lần nữa.
        let count = || ctl.source_opens.lock().expect("lock").len();
        p.request(it[1].0, it[1].1.clone(), None);
        wait(&mut p);
        let n = count();
        p.request(it[1].0, it[1].1.clone(), None);
        thread::sleep(Duration::from_millis(20));
        assert_eq!(count(), n);
        p.cancel();
        assert!(p.ready().is_none());
    }
}

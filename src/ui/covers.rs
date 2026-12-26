//! Ảnh bìa cho giao diện: một luồng riêng đọc các ảnh đang thấy, giữ tối đa [`MAX_TEXTURES`] ảnh.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

use eframe::egui;
use egui::{ColorImage, TextureHandle, TextureOptions};

use crate::crash::quietly;

/// Mỗi ảnh 320 x 320 RGBA là 400 KB, tổng khoảng 50 MB.
pub const MAX_TEXTURES: usize = 128;

struct Loaded {
    name: String,
    image: Option<ColorImage>,
    /// Phiên bản thư viện lúc bắt đầu đọc.
    version: u64,
}

#[derive(Default)]
struct Work {
    /// Các ảnh khung hình gần nhất cần mà chưa có. Cuộn qua rồi thì ảnh cũ không còn trong đây.
    wanted: Vec<String>,
    loading: Option<String>,
    loaded: Vec<Loaded>,
    /// Phiên bản thư viện đang hiện.
    version: u64,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    work: Mutex<Work>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Work> {
        self.work.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Entry {
    /// `None`: ảnh không đọc được. Thử lại khi thư viện có phiên bản mới, không phải mỗi khung
    /// hình: bìa tạo lại vẫn mang tên cũ.
    texture: Option<TextureHandle>,
    used: u64,
}

#[derive(Default)]
pub struct Covers {
    dir: PathBuf,
    shared: Arc<Shared>,
    started: bool,
    entries: HashMap<String, Entry>,
    wanted: Vec<String>,
    frame: u64,
    version: u64,
}

impl std::fmt::Debug for Covers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Covers({} ảnh)", self.entries.len())
    }
}

impl Drop for Covers {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.wake.notify_all();
    }
}

impl Covers {
    pub fn new(dir: PathBuf) -> Self {
        let mut c = Self::default();
        c.dir = dir;
        c
    }

    /// Đầu khung hình: nhận các ảnh vừa đọc xong. `version`: phiên bản của thư viện.
    pub fn begin(&mut self, ctx: &egui::Context, version: u64) {
        self.frame += 1;
        if self.version != version {
            self.version = version;
            self.entries.retain(|_, e| e.texture.is_some());
        }
        let mut work = self.shared.lock();
        work.version = version;
        let loaded = std::mem::take(&mut work.loaded);
        drop(work);
        for l in loaded {
            // Đọc hỏng từ trước phiên bản này: file có thể vừa được tạo lại.
            if l.image.is_none() && l.version != version {
                continue;
            }
            let (name, image) = (l.name, l.image);
            let options = TextureOptions::LINEAR;
            let texture = image.map(|i| ctx.load_texture(&name, i, options));
            let used = self.frame;
            self.entries.insert(name, Entry { texture, used });
        }
    }

    /// Ảnh theo tên file trong `covers/`; chưa có thì ghi lại để đọc.
    pub fn get(&mut self, name: &str) -> Option<&TextureHandle> {
        match self.entries.get_mut(name) {
            Some(e) => e.used = self.frame,
            None => self.wanted.push(name.to_string()),
        }
        self.entries.get(name)?.texture.as_ref()
    }

    /// Cuối khung hình: bỏ ảnh lâu không dùng, giao danh sách cần đọc.
    pub fn end(&mut self, ctx: &egui::Context) {
        let extra = self.entries.len().saturating_sub(MAX_TEXTURES);
        if extra > 0 {
            let mut old: Vec<(u64, String)> = self
                .entries
                .iter()
                .filter(|(_, e)| e.used < self.frame)
                .map(|(name, e)| (e.used, name.clone()))
                .collect();
            old.sort_unstable();
            for (_, name) in old.into_iter().take(extra) {
                self.entries.remove(&name);
            }
        }
        let mut wanted = std::mem::take(&mut self.wanted);
        if !wanted.is_empty() && !self.started {
            self.started = self.start(ctx.clone());
        }
        let mut work = self.shared.lock();
        wanted.retain(|n| {
            work.loading.as_ref() != Some(n) && work.loaded.iter().all(|l| l.name != *n)
        });
        // Đọc từ cuối danh sách: đảo lại để ảnh trên cùng hiện trước.
        wanted.reverse();
        let wake = !wanted.is_empty();
        work.wanted = wanted;
        drop(work);
        if wake {
            self.shared.wake.notify_one();
        }
    }

    fn start(&self, ctx: egui::Context) -> bool {
        let (shared, dir) = (self.shared.clone(), self.dir.clone());
        let run = move || {
            let mut work = shared.lock();
            while !work.closed {
                let Some(name) = work.wanted.pop() else {
                    let woken = shared.wake.wait(work);
                    work = woken.unwrap_or_else(PoisonError::into_inner);
                    continue;
                };
                work.loading = Some(name.clone());
                let version = work.version;
                drop(work);
                let image = fs::read(dir.join(&name)).ok().and_then(|b| decode(&b));
                work = shared.lock();
                work.loading = None;
                work.loaded.push(Loaded {
                    name,
                    image,
                    version,
                });
                ctx.request_repaint();
            }
        };
        let thread = thread::Builder::new().name("tmedia-covers".into());
        thread.spawn(run).is_ok()
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.entries.len()
    }
}

fn decode(bytes: &[u8]) -> Option<ColorImage> {
    let image = quietly(|| image::load_from_memory(bytes).ok()).ok()??;
    let image = image.to_rgb8();
    let size = [image.width() as usize, image.height() as usize];
    Some(ColorImage::from_rgb(size, image.as_raw()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::covers::testutil::picture;
    use std::time::{Duration, Instant};

    /// Vẽ khung hình cần `names` tới khi mọi ảnh có kết quả.
    fn show(c: &mut Covers, ctx: &egui::Context, names: &[String]) -> Vec<bool> {
        let start = Instant::now();
        loop {
            c.begin(ctx, c.version);
            let got: Vec<bool> = names.iter().map(|n| c.get(n).is_some()).collect();
            c.end(ctx);
            if names.iter().all(|n| c.entries.contains_key(n)) {
                return got;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "chờ quá lâu");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn keeps_a_bounded_number_and_reloads_on_return() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bytes = picture(image::ImageFormat::Jpeg, 8, 8, [9, 9, 9]);
        let names: Vec<String> = (0..500).map(|i| format!("{i}.jpg")).collect();
        for n in &names {
            fs::write(tmp.path().join(n), &bytes).expect("ghi");
        }
        let ctx = egui::Context::default();
        let mut c = Covers::new(tmp.path().into());
        for page in names.chunks(50) {
            show(&mut c, &ctx, page);
            assert!(c.count() <= MAX_TEXTURES + 50, "{}", c.count());
        }
        c.begin(&ctx, 0);
        c.end(&ctx);
        assert_eq!(c.count(), MAX_TEXTURES);
        assert!(!c.entries.contains_key(&names[0]));
        show(&mut c, &ctx, &names[..50]);
        assert!(c.get(&names[0]).is_some());
    }

    #[test]
    fn unreadable_pictures_are_tried_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("rac.jpg"), b"rac").expect("ghi");
        let ctx = egui::Context::default();
        let mut c = Covers::new(tmp.path().into());
        let names = ["rac.jpg".to_string(), "khong-co.jpg".to_string()];
        assert_eq!(show(&mut c, &ctx, &names), [false, false]);
        for _ in 0..3 {
            c.begin(&ctx, 0);
            assert!(c.get("rac.jpg").is_none());
            assert!(c.wanted.is_empty());
            c.end(&ctx);
        }
    }

    #[test]
    fn unreadable_pictures_are_tried_again_when_the_library_changes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let good = picture(image::ImageFormat::Jpeg, 8, 8, [9, 9, 9]);
        fs::write(tmp.path().join("tot.jpg"), &good).expect("ghi");
        let ctx = egui::Context::default();
        let mut c = Covers::new(tmp.path().into());
        let names = ["tot.jpg".to_string(), "mat.jpg".to_string()];
        assert_eq!(show(&mut c, &ctx, &names), [true, false]);
        let kept = c.get("tot.jpg").map(TextureHandle::id);

        // File được tạo lại với tên cũ: chờ phiên bản mới mới đọc lại.
        fs::write(tmp.path().join("mat.jpg"), &good).expect("ghi");
        assert_eq!(show(&mut c, &ctx, &names), [true, false]);
        c.begin(&ctx, 1);
        assert!(!c.entries.contains_key("mat.jpg"));
        assert_eq!(c.get("tot.jpg").map(TextureHandle::id), kept);
        c.end(&ctx);
        assert_eq!(show(&mut c, &ctx, &names), [true, true]);
    }

    /// Bắt đầu đọc trước khi file được tạo lại, xong sau khi đã có phiên bản mới.
    #[test]
    fn a_failure_from_an_older_version_is_not_remembered() {
        let ctx = egui::Context::default();
        let mut c = Covers::default();
        let mut fail = |now: u64, started: u64| {
            c.shared.lock().loaded.push(Loaded {
                name: "a.jpg".into(),
                image: None,
                version: started,
            });
            c.begin(&ctx, now);
            c.entries.contains_key("a.jpg")
        };
        assert!(!fail(2, 1));
        assert!(fail(2, 2));
    }
}

//! Hộp "Thử DoP": máy trạng thái thuần và phần vẽ. App lo việc dừng player và phát sin.

use eframe::egui;

use crate::engine::output::DeviceInfo;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Cảnh báo âm lượng, chờ người dùng bấm phát.
    Warn,
    /// Chờ player trả thiết bị.
    Releasing,
    Playing,
    /// Đã phát xong, hỏi người dùng nghe và thấy gì.
    Ask,
    Failed(String),
}

/// Việc app phải làm sau khi vẽ hộp thử.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DopDialogAction {
    /// Dừng player, chờ nó trả thiết bị, rồi phát sin.
    Start,
    /// Dừng sin đang phát.
    CancelTone,
    /// Người dùng xác nhận cả hai ý.
    Confirmed,
    /// Người dùng nói không đạt.
    Rejected,
    Close,
}

#[derive(Clone, Debug)]
pub struct DopTest {
    pub device: DeviceInfo,
    /// Mức đang thử: 64, 128, 256.
    pub level: u32,
    pub step: Step,
    clean: bool,
    dsd_light: bool,
    cancelled: bool,
}

impl DopTest {
    pub fn new(device: DeviceInfo, level: u32) -> Self {
        Self {
            device,
            level,
            step: Step::Warn,
            clean: false,
            dsd_light: false,
            cancelled: false,
        }
    }

    /// Tốc độ DSD (họ 44,1k) của mức đang thử.
    pub fn dsd_rate(&self) -> u32 {
        self.level * 44_100
    }

    pub fn start(&mut self) {
        if matches!(self.step, Step::Warn | Step::Ask | Step::Failed(_)) {
            self.clean = false;
            self.dsd_light = false;
            self.cancelled = false;
            self.step = Step::Releasing;
        }
    }

    /// Player đã trả thiết bị. Trả true nếu app phải bắt đầu phát sin.
    pub fn released(&mut self) -> bool {
        let go = self.step == Step::Releasing;
        if go {
            self.step = Step::Playing;
        }
        go
    }

    pub fn cancel(&mut self) {
        self.cancelled = true;
        if self.step == Step::Releasing {
            self.step = Step::Warn;
        }
    }

    /// Sin kết thúc. Bị dừng giữa chừng thì chưa nghe đủ, không được hỏi xác nhận.
    pub fn finished(&mut self, result: Result<(), String>) {
        if self.step != Step::Playing {
            return;
        }
        self.step = match result {
            Err(e) => Step::Failed(e),
            Ok(()) if self.cancelled => Step::Warn,
            Ok(()) => Step::Ask,
        };
    }

    /// Chỉ xác nhận được sau khi nghe hết sin và đánh dấu đủ hai ý.
    pub fn can_confirm(&self) -> bool {
        self.step == Step::Ask && self.clean && self.dsd_light
    }
}

/// Vẽ hộp thử, chặn mọi thao tác phía sau.
pub fn draw(ctx: &egui::Context, t: &mut DopTest) -> Option<DopDialogAction> {
    use DopDialogAction as A;
    let mut action = None;
    egui::Modal::new(egui::Id::unique("thu-dop")).show(ctx, |ui| {
        ui.set_width(440.0);
        ui.heading(format!("Thử DoP ở DSD{}", t.level));
        ui.label(&t.device.name);
        ui.add_space(8.0);
        let warn = egui::Color32::from_rgb(230, 160, 60);
        match t.step.clone() {
            Step::Warn => {
                ui.colored_label(warn, "Vặn nhỏ âm lượng trên DAC/ampli trước.");
                ui.label(
                    "TMedia sẽ dừng bài đang phát và phát một tiếng sin nhỏ trong 4 giây. \
                     Nếu DAC không hiểu DoP, bạn sẽ nghe tiếng xì. \
                     App và Windows không giảm được âm lượng của DoP.",
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Đã vặn nhỏ, phát thử").clicked() {
                        action = Some(A::Start);
                    }
                    if ui.button("Đóng").clicked() {
                        action = Some(A::Close);
                    }
                });
            }
            Step::Releasing | Step::Playing => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(if t.step == Step::Playing {
                        "Đang phát sin. Nhìn đèn hoặc màn hình của DAC."
                    } else {
                        "Đang chờ thiết bị…"
                    });
                });
                ui.add_space(8.0);
                if ui.button("Dừng").clicked() {
                    action = Some(A::CancelTone);
                }
            }
            Step::Ask => {
                ui.label("Đánh dấu những gì bạn thấy đúng:");
                ui.checkbox(&mut t.clean, "Tiếng sin sạch, KHÔNG có tiếng xì");
                ui.checkbox(&mut t.dsd_light, "Đèn hoặc màn hình của DAC báo DSD");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let ok = ui
                        .add_enabled(t.can_confirm(), egui::Button::new("Xác nhận"))
                        .on_disabled_hover_text("Cần đúng cả hai ý");
                    if ok.clicked() {
                        action = Some(A::Confirmed);
                    }
                    if ui.button("Không đạt").clicked() {
                        action = Some(A::Rejected);
                    }
                    if ui.button("Phát lại").clicked() {
                        action = Some(A::Start);
                    }
                });
            }
            Step::Failed(e) => {
                ui.colored_label(warn, format!("Không phát được DoP: {e}"));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Thử lại").clicked() {
                        action = Some(A::Start);
                    }
                    if ui.button("Đóng").clicked() {
                        action = Some(A::Close);
                    }
                });
            }
        }
    });
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test() -> DopTest {
        DopTest::new(
            DeviceInfo {
                id: "dac".into(),
                name: "DAC".into(),
                is_default: false,
            },
            128,
        )
    }

    #[test]
    fn confirm_needs_full_tone_and_both_answers() {
        let mut t = test();
        assert_eq!(t.dsd_rate(), 5_644_800);
        (t.clean, t.dsd_light) = (true, true);
        assert!(!t.can_confirm(), "chưa phát gì");
        assert!(!t.released(), "chưa bấm phát thì không được phát");
        t.start();
        assert!(t.released());
        assert!(!t.released(), "chỉ phát một lần");
        assert!(!t.can_confirm());
        t.finished(Ok(()));
        assert_eq!(t.step, Step::Ask);
        assert!(!t.can_confirm(), "đánh dấu cũ đã bị xoá");
        t.clean = true;
        assert!(!t.can_confirm());
        (t.clean, t.dsd_light) = (false, true);
        assert!(!t.can_confirm());
        t.clean = true;
        assert!(t.can_confirm());
    }

    #[test]
    fn cancelled_or_failed_tone_never_reaches_the_question() {
        let mut t = test();
        t.start();
        t.cancel();
        assert_eq!(t.step, Step::Warn);
        assert!(!t.released());
        t.start();
        assert!(t.released());
        t.cancel();
        t.finished(Ok(()));
        assert_eq!(t.step, Step::Warn);
        t.start();
        t.released();
        t.finished(Err("bận".into()));
        assert_eq!(t.step, Step::Failed("bận".into()));
        assert!(!t.can_confirm());
    }

    #[test]
    fn every_step_draws() {
        let ctx = egui::Context::default();
        for step in [
            Step::Warn,
            Step::Releasing,
            Step::Playing,
            Step::Ask,
            Step::Failed("lỗi".into()),
        ] {
            let mut t = test();
            t.step = step;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                assert_eq!(draw(ui.ctx(), &mut t), None);
            });
            out.textures_delta.clear();
            assert!(!out.shapes.is_empty());
        }
    }
}

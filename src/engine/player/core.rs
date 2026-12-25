//! Máy trạng thái phát, thuần: không I/O, không luồng. Luồng decode thực thi các [`Effect`].

use std::fmt;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlayState {
    #[default]
    Stopped,
    Playing,
    Paused,
}

/// Lỗi hiện cho người dùng (báo nhẹ, không làm sập app).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayerError {
    OpenFailed(String),
    DecodeFailed(String),
    DeviceLost,
    OutputFailed(String),
    OutputOpenFailed(String),
}

impl PlayerError {
    /// Lỗi thuộc về thiết bị: tự xoá khi mở được output.
    pub fn is_output(&self) -> bool {
        matches!(
            self,
            PlayerError::DeviceLost
                | PlayerError::OutputFailed(_)
                | PlayerError::OutputOpenFailed(_)
        )
    }
}

impl fmt::Display for PlayerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlayerError::OpenFailed(m) => write!(f, "Không mở được file: {m}"),
            PlayerError::DecodeFailed(m) => write!(f, "Lỗi khi đọc file, dừng bài: {m}"),
            PlayerError::DeviceLost => write!(f, "Thiết bị âm thanh đã bị ngắt. Đã tạm dừng."),
            PlayerError::OutputFailed(m) => write!(f, "Lỗi đầu ra, đã tạm dừng: {m}"),
            PlayerError::OutputOpenFailed(m) => write!(f, "Không mở được thiết bị: {m}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Bài mới đã nạp (từ đầu bài). `Paused`: chuyển bài khi đang tạm dừng.
    Opened {
        state: PlayState,
    },
    /// Bài được chọn còn đang mở ở luồng phụ: chưa có bài nào. `state`: trạng thái sẽ vào khi
    /// mở xong. Output được giữ nếu còn định phát tiếp.
    Opening {
        state: PlayState,
    },
    /// Bài kế đã nối liền và vừa thành bài đang nghe: output và trạng thái giữ nguyên.
    Advanced,
    /// File lỗi, đang thử bài khác: chưa có bài nào.
    Skipped,
    OpenFailed(String),
    Play,
    Pause,
    TogglePause,
    Stop,
    /// Seek tới frame (đã kẹp theo độ dài bài).
    Seek(u64),
    DeviceChanged,
    /// Cấu hình đầu ra đổi (Exclusive, DoP): trả thiết bị, giữ vị trí, chờ người dùng bấm Phát.
    OutputHeld,
    /// Output báo đã phát hết mẫu cuối.
    Drained,
    OutputLost,
    OutputFailed(String),
    OutputOpenFailed(String),
    DecodeFailed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Mở output nếu chưa có (đồng bộ lại nguồn về vị trí đã chốt nếu cần).
    EnsureOutput,
    SetPaused(bool),
    /// Chốt vị trí hiện tại rồi bỏ output.
    ReleaseOutput,
    /// Về đầu bài.
    Rewind,
    SeekTo(u64),
    /// Không đọc nguồn nữa; báo eof cho output để phát nốt phần còn lại.
    EndOfStream,
}

#[derive(Debug, Default)]
pub struct PlayerCore {
    state: PlayState,
    has_track: bool,
    error: Option<PlayerError>,
}

impl PlayerCore {
    pub fn state(&self) -> PlayState {
        self.state
    }
    pub fn has_track(&self) -> bool {
        self.has_track
    }
    pub fn error(&self) -> Option<&PlayerError> {
        self.error.as_ref()
    }

    /// Output vừa mở thành công: xoá lỗi thiết bị cũ.
    pub fn output_opened(&mut self) {
        if self.error.as_ref().is_some_and(PlayerError::is_output) {
            self.error = None;
        }
    }

    pub fn handle(&mut self, ev: Event) -> Vec<Effect> {
        use Effect as F;
        use PlayState::*;
        match ev {
            Event::Opened { state } => {
                self.has_track = true;
                // Đang tạm dừng vì mất thiết bị: chuyển bài không làm mất thông báo.
                if state != Paused || !self.error.as_ref().is_some_and(PlayerError::is_output) {
                    self.error = None;
                }
                self.state = state;
                if state == Playing {
                    vec![F::EnsureOutput, F::SetPaused(false)]
                } else {
                    vec![]
                }
            }
            Event::Opening { state } => {
                self.has_track = false;
                if !self.error.as_ref().is_some_and(PlayerError::is_output) {
                    self.error = None;
                }
                if state == Stopped && self.state != Stopped {
                    self.state = Stopped;
                    vec![F::ReleaseOutput]
                } else {
                    vec![]
                }
            }
            Event::Advanced => {
                if !self.error.as_ref().is_some_and(PlayerError::is_output) {
                    self.error = None;
                }
                vec![]
            }
            Event::Skipped => {
                self.has_track = false;
                self.state = Stopped;
                vec![F::ReleaseOutput]
            }
            Event::OpenFailed(m) => {
                self.has_track = false;
                self.state = Stopped;
                self.error = Some(PlayerError::OpenFailed(m));
                vec![F::ReleaseOutput]
            }
            Event::Play => self.play(),
            Event::Pause => self.pause(),
            Event::TogglePause => {
                if self.state == Playing {
                    self.pause()
                } else {
                    self.play()
                }
            }
            Event::Stop => {
                if self.state == Stopped {
                    return vec![];
                }
                self.state = Stopped;
                vec![F::ReleaseOutput, F::Rewind]
            }
            Event::Seek(frame) => {
                if self.has_track {
                    vec![F::SeekTo(frame)]
                } else {
                    vec![]
                }
            }
            Event::DeviceChanged => match self.state {
                Playing | Paused => vec![
                    F::ReleaseOutput,
                    F::EnsureOutput,
                    F::SetPaused(self.state == Paused),
                ],
                Stopped => vec![],
            },
            Event::OutputHeld => {
                if self.state == Stopped {
                    return vec![];
                }
                self.state = Paused;
                vec![F::ReleaseOutput]
            }
            Event::Drained => {
                if self.state == Playing {
                    self.state = Stopped;
                    vec![F::ReleaseOutput, F::Rewind]
                } else {
                    vec![]
                }
            }
            Event::OutputLost => self.lose_output(PlayerError::DeviceLost),
            Event::OutputFailed(m) => self.lose_output(PlayerError::OutputFailed(m)),
            Event::OutputOpenFailed(m) => {
                if self.state == Playing {
                    self.state = Paused;
                }
                self.error = Some(PlayerError::OutputOpenFailed(m));
                vec![]
            }
            Event::DecodeFailed(m) => {
                self.error = Some(PlayerError::DecodeFailed(m));
                vec![F::EndOfStream]
            }
        }
    }

    fn play(&mut self) -> Vec<Effect> {
        if !self.has_track || self.state == PlayState::Playing {
            return vec![];
        }
        self.state = PlayState::Playing;
        if self.error.as_ref().is_some_and(PlayerError::is_output) {
            self.error = None;
        }
        vec![Effect::EnsureOutput, Effect::SetPaused(false)]
    }

    fn pause(&mut self) -> Vec<Effect> {
        if self.state != PlayState::Playing {
            return vec![];
        }
        self.state = PlayState::Paused;
        vec![Effect::SetPaused(true)]
    }

    fn lose_output(&mut self, err: PlayerError) -> Vec<Effect> {
        if self.state != PlayState::Stopped {
            self.state = PlayState::Paused;
            self.error = Some(err);
        }
        vec![Effect::ReleaseOutput]
    }
}

#[cfg(test)]
mod tests {
    use super::Effect as F;
    use super::*;

    fn opened(autoplay: bool) -> Event {
        let state = if autoplay {
            PlayState::Playing
        } else {
            PlayState::Stopped
        };
        Event::Opened { state }
    }

    fn loaded(autoplay: bool) -> PlayerCore {
        let mut c = PlayerCore::default();
        c.handle(opened(autoplay));
        c
    }

    #[test]
    fn open_without_and_with_autoplay() {
        let c = loaded(false);
        assert_eq!(c.state(), PlayState::Stopped);
        assert!(c.has_track());
        let mut c = PlayerCore::default();
        assert_eq!(
            c.handle(opened(true)),
            vec![F::EnsureOutput, F::SetPaused(false)]
        );
        assert_eq!(c.state(), PlayState::Playing);
    }

    #[test]
    fn play_without_track_does_nothing() {
        let mut c = PlayerCore::default();
        assert!(c.handle(Event::Play).is_empty());
        assert!(c.handle(Event::TogglePause).is_empty());
        assert!(c.handle(Event::Seek(10)).is_empty());
        assert_eq!(c.state(), PlayState::Stopped);
    }

    #[test]
    fn pause_play_toggle() {
        let mut c = loaded(true);
        assert_eq!(c.handle(Event::Pause), vec![F::SetPaused(true)]);
        assert_eq!(c.state(), PlayState::Paused);
        assert!(c.handle(Event::Pause).is_empty());
        assert_eq!(
            c.handle(Event::TogglePause),
            vec![F::EnsureOutput, F::SetPaused(false)]
        );
        assert_eq!(c.state(), PlayState::Playing);
        assert!(c.handle(Event::Play).is_empty());
        assert_eq!(c.handle(Event::TogglePause), vec![F::SetPaused(true)]);
    }

    #[test]
    fn stop_releases_and_rewinds() {
        let mut c = loaded(true);
        assert_eq!(c.handle(Event::Stop), vec![F::ReleaseOutput, F::Rewind]);
        assert_eq!(c.state(), PlayState::Stopped);
        assert!(c.handle(Event::Stop).is_empty());
        // Play lại từ Stopped.
        assert_eq!(
            c.handle(Event::Play),
            vec![F::EnsureOutput, F::SetPaused(false)]
        );
    }

    #[test]
    fn seek_keeps_state() {
        let mut c = loaded(true);
        c.handle(Event::Pause);
        assert_eq!(c.handle(Event::Seek(500)), vec![F::SeekTo(500)]);
        assert_eq!(c.state(), PlayState::Paused);
        c.handle(Event::Stop);
        assert_eq!(c.handle(Event::Seek(7)), vec![F::SeekTo(7)]);
        assert_eq!(c.state(), PlayState::Stopped);
    }

    #[test]
    fn device_lost_pauses_with_error_and_play_recovers() {
        let mut c = loaded(true);
        assert_eq!(c.handle(Event::OutputLost), vec![F::ReleaseOutput]);
        assert_eq!(c.state(), PlayState::Paused);
        assert_eq!(c.error(), Some(&PlayerError::DeviceLost));
        assert_eq!(
            c.handle(Event::Play),
            vec![F::EnsureOutput, F::SetPaused(false)]
        );
        assert_eq!(c.error(), None);
        // Mất khi đang pause: vẫn pause.
        c.handle(Event::Pause);
        c.handle(Event::OutputFailed("x".into()));
        assert_eq!(c.state(), PlayState::Paused);
        assert!(matches!(c.error(), Some(PlayerError::OutputFailed(_))));
        c.output_opened();
        assert_eq!(c.error(), None);
    }

    #[test]
    fn device_change_keeps_play_or_pause() {
        let mut c = loaded(true);
        assert_eq!(
            c.handle(Event::DeviceChanged),
            vec![F::ReleaseOutput, F::EnsureOutput, F::SetPaused(false)]
        );
        assert_eq!(c.state(), PlayState::Playing);
        c.handle(Event::Pause);
        assert_eq!(
            c.handle(Event::DeviceChanged),
            vec![F::ReleaseOutput, F::EnsureOutput, F::SetPaused(true)]
        );
        assert_eq!(c.state(), PlayState::Paused);
        c.handle(Event::Stop);
        assert!(c.handle(Event::DeviceChanged).is_empty());
    }

    #[test]
    fn drained_stops_only_when_playing() {
        let mut c = loaded(true);
        c.handle(Event::Pause);
        assert!(c.handle(Event::Drained).is_empty());
        c.handle(Event::Play);
        assert_eq!(c.handle(Event::Drained), vec![F::ReleaseOutput, F::Rewind]);
        assert_eq!(c.state(), PlayState::Stopped);
    }

    #[test]
    fn decode_failure_ends_stream_then_drained_stops() {
        let mut c = loaded(true);
        assert_eq!(
            c.handle(Event::DecodeFailed("x".into())),
            vec![F::EndOfStream]
        );
        assert_eq!(c.state(), PlayState::Playing);
        c.handle(Event::Drained);
        assert_eq!(c.state(), PlayState::Stopped);
        assert!(matches!(c.error(), Some(PlayerError::DecodeFailed(_))));
    }

    #[test]
    fn open_failure_clears_track() {
        let mut c = loaded(true);
        assert_eq!(
            c.handle(Event::OpenFailed("x".into())),
            vec![F::ReleaseOutput]
        );
        assert!(!c.has_track());
        assert_eq!(c.state(), PlayState::Stopped);
        assert!(c.handle(Event::Play).is_empty());
    }

    #[test]
    fn changing_track_while_paused_stays_paused_and_keeps_device_error() {
        let state = PlayState::Paused;
        let mut c = loaded(true);
        c.handle(Event::OutputLost);
        assert!(c.handle(Event::Opened { state }).is_empty());
        assert_eq!(c.state(), PlayState::Paused);
        assert_eq!(c.error(), Some(&PlayerError::DeviceLost));
        // Lỗi của bài cũ thì không theo sang bài mới.
        c.handle(Event::DecodeFailed("x".into()));
        c.handle(Event::Opened { state });
        assert_eq!(c.error(), None);
    }

    #[test]
    fn skipped_file_leaves_no_track() {
        let mut c = loaded(true);
        assert_eq!(c.handle(Event::Skipped), vec![F::ReleaseOutput]);
        assert!(!c.has_track());
        assert_eq!((c.state(), c.error()), (PlayState::Stopped, None));
    }

    #[test]
    fn output_open_failure_pauses() {
        let mut c = loaded(true);
        c.handle(Event::OutputOpenFailed("không thấy".into()));
        assert_eq!(c.state(), PlayState::Paused);
        assert!(matches!(c.error(), Some(PlayerError::OutputOpenFailed(_))));
    }

    #[test]
    fn lost_while_stopped_keeps_stopped_without_error() {
        let mut c = loaded(false);
        assert_eq!(c.handle(Event::OutputLost), vec![F::ReleaseOutput]);
        assert_eq!(c.state(), PlayState::Stopped);
        assert_eq!(c.error(), None);
    }
}

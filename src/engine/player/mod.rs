//! Player: UI gửi [`Command`] qua hàng đợi, luồng decode thực thi và ghi [`PlayerStatus`].
//!
//! Ba luồng: UI -> (mpsc) -> decode -> (rtrb) -> output. Chỉ UI và decode khoá `status`;
//! luồng output không bao giờ khoá. Mở nguồn và mở output đi qua [`Backends`] để test bằng bản giả.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use crate::engine::decode::{self, DecodeError, Source, StreamInfo};
use crate::engine::output::{
    self, NegotiatedFormat, Output, OutputError, OutputRequest, OutputShared,
};

mod core;
pub mod position;
mod worker;

pub use self::core::{Effect, Event, PlayState, PlayerCore, PlayerError};

pub type OpenSourceFn = dyn Fn(&Path) -> Result<Box<dyn Source>, DecodeError> + Send;
pub type OpenOutputFn = dyn Fn(
        OutputRequest,
        rtrb::Consumer<f32>,
        Arc<OutputShared>,
    ) -> Result<Box<dyn Output>, OutputError>
    + Send;

/// Cách mở nguồn và output. Bản thật: [`Backends::real`].
pub struct Backends {
    pub open_source: Box<OpenSourceFn>,
    pub open_output: Box<OpenOutputFn>,
}

impl Backends {
    pub fn real() -> Self {
        Self {
            open_source: Box::new(decode::open),
            open_output: Box::new(output::open),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Open {
        path: PathBuf,
        autoplay: bool,
    },
    Play,
    Pause,
    TogglePause,
    Stop,
    /// Seek tới giây thứ `secs` (kẹp trong độ dài bài).
    Seek(f64),
    /// Âm lượng tuyến tính 0..=1.
    SetVolume(f32),
    /// `None`: thiết bị mặc định của Windows.
    SetDevice(Option<String>),
    Shutdown,
}

/// Nhiều lệnh Seek dồn trong một lô: chỉ giữ lệnh cuối, ở đúng vị trí của nó.
pub fn coalesce_seeks(batch: Vec<Command>) -> Vec<Command> {
    let Some(last) = batch.iter().rposition(|c| matches!(c, Command::Seek(_))) else {
        return batch;
    };
    batch
        .into_iter()
        .enumerate()
        .filter(|(i, c)| !matches!(c, Command::Seek(_)) || *i == last)
        .map(|(_, c)| c)
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlayerStatus {
    pub state: PlayState,
    pub path: Option<PathBuf>,
    pub info: Option<StreamInfo>,
    /// Vị trí hiện tại (frame của nguồn).
    pub position_frames: u64,
    pub negotiated: Option<NegotiatedFormat>,
    /// Thiết bị người dùng chọn (`None` = mặc định Windows).
    pub device_id: Option<String>,
    pub error: Option<PlayerError>,
    /// Tổng underrun của bài hiện tại (cộng qua các lần mở lại output).
    pub underruns: u64,
    pub volume: f32,
}

impl PlayerStatus {
    pub fn position_secs(&self) -> f64 {
        self.info.as_ref().map_or(0.0, |i| {
            position::frames_to_secs(self.position_frames, i.sample_rate)
        })
    }
    pub fn duration_secs(&self) -> Option<f64> {
        let i = self.info.as_ref()?;
        Some(position::frames_to_secs(i.total_frames?, i.sample_rate))
    }
}

pub(crate) fn lock(status: &Mutex<PlayerStatus>) -> MutexGuard<'_, PlayerStatus> {
    status.lock().unwrap_or_else(|e| e.into_inner())
}

/// Handle cho UI. Thả ra thì luồng decode và output kết thúc.
pub struct Player {
    tx: mpsc::Sender<Command>,
    status: Arc<Mutex<PlayerStatus>>,
    thread: Option<JoinHandle<()>>,
}

impl Player {
    pub fn new(backends: Backends, volume: f32, device_id: Option<String>) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(PlayerStatus {
            volume,
            device_id: device_id.clone(),
            ..Default::default()
        }));
        let st = status.clone();
        let thread = thread::Builder::new()
            .name("tmedia-decode".into())
            .spawn(move || worker::Worker::new(backends, rx, st, volume, device_id).run())
            .ok();
        if thread.is_none() {
            lock(&status).error = Some(PlayerError::OutputFailed(
                "không tạo được luồng decode".into(),
            ));
        }
        Self { tx, status, thread }
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }

    pub fn status(&self) -> PlayerStatus {
        lock(&self.status).clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod fakes;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod coalesce_tests {
    use super::*;

    #[test]
    fn keeps_only_last_seek_in_place() {
        let b = vec![
            Command::Seek(1.0),
            Command::Pause,
            Command::Seek(2.0),
            Command::SetVolume(0.5),
            Command::Seek(3.0),
            Command::Play,
        ];
        assert_eq!(
            coalesce_seeks(b),
            vec![
                Command::Pause,
                Command::SetVolume(0.5),
                Command::Seek(3.0),
                Command::Play
            ]
        );
        assert_eq!(
            coalesce_seeks(vec![Command::Play, Command::Stop]),
            vec![Command::Play, Command::Stop]
        );
        assert!(coalesce_seeks(vec![]).is_empty());
    }
}

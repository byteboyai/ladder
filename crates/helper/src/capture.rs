//! Frames of one window, from ScreenCaptureKit.

use ladder_proto::ErrorCode;

use crate::publish::{Capture, FrameSink};

pub struct ScreenCapture;

impl Capture for ScreenCapture {
    fn watch(&self, _window_id: u32, _sink: FrameSink) -> Result<Box<dyn Send + Sync>, ErrorCode> {
        Err(ErrorCode::Internal)
    }
}

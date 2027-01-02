//! Frames of one window, from ScreenCaptureKit. Nothing is written to disk.

use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};

use base64::Engine as _;
use ladder_proto::{ErrorCode, Frame, NoFrames};
use screencapturekit::{
    cm::{CMSampleBufferExt, CMSampleBufferSCExt, CMTime, SCFrameStatus},
    shareable_content::SCShareableContent,
    stream::{
        SCStream, configuration::PixelFormat, configuration::SCStreamConfiguration,
        content_filter::SCContentFilter, delegate_trait::StreamCallbacks,
        output_type::SCStreamOutputType,
    },
};

use crate::journal;
use crate::publish::{Capture, FrameSink, Latest};

/// What one stream delivered, for the journal. Counts and states only.
#[derive(Default)]
struct Tally {
    samples: AtomicU64,
    skipped: AtomicU64,
    unreadable: AtomicU64,
    frames: AtomicU64,
    /// The first sample that gave no frame has been written down.
    told: AtomicBool,
}

impl Tally {
    fn summary(&self) -> String {
        let count = |n: &AtomicU64| n.load(Ordering::Relaxed);
        format!(
            "samples={} skipped={} unreadable={} frames={}",
            count(&self.samples),
            count(&self.skipped),
            count(&self.unreadable),
            count(&self.frames)
        )
    }

    fn miss(&self, counter: &AtomicU64, window_id: u32, why: &str) {
        counter.fetch_add(1, Ordering::Relaxed);
        if !self.told.swap(true, Ordering::Relaxed) {
            journal::record(&format!("capture window={window_id} no frame: {why}"));
        }
    }
}

/// The longer side of a frame, at most.
const LONG_EDGE: u32 = 1600;
const FRAMES_PER_SECOND: i32 = 10;
const JPEG_QUALITY: u8 = 70;

/// Shrinks to `long_edge`, keeping the shape; never enlarges.
pub fn fit(width: u32, height: u32, long_edge: u32) -> (u32, u32) {
    let longer = width.max(height);
    if width == 0 || height == 0 {
        return (0, 0);
    }
    if longer <= long_edge {
        return (width, height);
    }
    let scale = |side: u32| (u64::from(side) * u64::from(long_edge) / u64::from(longer)) as u32;
    (scale(width).max(1), scale(height).max(1))
}

/// Idle and blank samples carry nothing new. A status that cannot be read
/// decides nothing: such samples have no image, which is checked next.
fn may_hold_picture(status: Option<SCFrameStatus>) -> bool {
    matches!(
        status,
        None | Some(SCFrameStatus::Complete | SCFrameStatus::Started)
    )
}

/// Rows of `bytes_per_row` bytes, the first `width * 4` of each being pixels.
/// Returns those pixels without the padding.
fn pack(bgra: &[u8], width: u32, height: u32, bytes_per_row: usize) -> Option<Vec<u8>> {
    let row = width as usize * 4;
    if row == 0 || height == 0 || bytes_per_row < row {
        return None;
    }
    let mut pixels = Vec::with_capacity(row * height as usize);
    for line in bgra.chunks(bytes_per_row).take(height as usize) {
        pixels.extend_from_slice(line.get(..row)?);
    }
    (pixels.len() == row * height as usize).then_some(pixels)
}

/// Whether this picture differs from the one before it, which it replaces. The
/// stream repeats a still window at the full frame rate.
fn changed(last: &mut (u32, Vec<u8>), width: u32, pixels: Vec<u8>) -> bool {
    if last.0 == width && last.1 == pixels {
        return false;
    }
    *last = (width, pixels);
    true
}

fn jpeg(pixels: &[u8], width: u32, height: u32) -> Option<String> {
    let (wide, high) = (u16::try_from(width).ok()?, u16::try_from(height).ok()?);
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, JPEG_QUALITY)
        .encode(pixels, wide, high, jpeg_encoder::ColorType::Bgra)
        .ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(out))
}

pub struct ScreenCapture;

/// Dropping it ends the stream.
struct Running(#[allow(dead_code)] mpsc::Sender<()>);

impl Capture for ScreenCapture {
    fn watch(
        &self,
        window_id: u32,
        pid: i32,
        sink: FrameSink,
    ) -> Result<Box<dyn Send + Sync>, ErrorCode> {
        // Setting a stream up blocks, so it gets a thread, which then waits to
        // be told to stop.
        let (running, stop) = mpsc::channel();
        std::thread::Builder::new()
            .name("capture".into())
            .spawn(move || match start(window_id, pid, sink.clone()) {
                Ok((stream, tally)) => {
                    // Ends when the sender is dropped.
                    let _ = stop.recv();
                    let _ = stream.stop_capture();
                    journal::record(&format!(
                        "capture window={window_id} stopped {}",
                        tally.summary()
                    ));
                }
                Err(why) => {
                    journal::record(&format!("capture window={window_id} failed: {why:?}"));
                    let _ = sink.send(Some(Latest::None(why)));
                }
            })
            .map_err(|_| ErrorCode::Internal)?;
        Ok(Box::new(Running(running)))
    }
}

fn start(window_id: u32, pid: i32, sink: FrameSink) -> Result<(SCStream, Arc<Tally>), NoFrames> {
    let content = SCShareableContent::create()
        .with_on_screen_windows_only(false)
        .get()
        .map_err(|_| NoFrames::Failed)?;
    let window = content
        .windows()
        .into_iter()
        // Ids are reused, so the owner has to match too.
        .find(|w| {
            w.window_id() == window_id
                && w.owning_application()
                    .is_some_and(|app| app.process_id() == pid)
        })
        .ok_or(NoFrames::Gone)?;
    let filter = SCContentFilter::create().with_window(&window).build();
    let scale = f64::from(filter.point_pixel_scale()).max(1.0);
    let frame = window.frame();
    let (width, height) = fit(
        (frame.size.width * scale) as u32,
        (frame.size.height * scale) as u32,
        LONG_EDGE,
    );
    if width == 0 {
        return Err(NoFrames::Gone);
    }
    let configuration = SCStreamConfiguration::new()
        .with_width(width)
        .with_height(height)
        .with_pixel_format(PixelFormat::BGRA)
        .with_shows_cursor(false)
        .with_queue_depth(3)
        .with_minimum_frame_interval(&CMTime::new(1, FRAMES_PER_SECOND));
    let failed = sink.clone();
    let callbacks = StreamCallbacks::new().on_error(move |error| {
        journal::record(&format!("capture window={window_id} stream error: {error}"));
        let _ = failed.send(Some(Latest::None(NoFrames::Failed)));
    });
    let mut stream = SCStream::new_with_delegate(&filter, &configuration, callbacks);
    let tally = Arc::new(Tally::default());
    let seen = tally.clone();
    let last = Mutex::new((0, Vec::new()));
    let registered = stream.add_output_handler(
        move |sample: screencapturekit::cm::CMSampleBuffer, _: SCStreamOutputType| {
            seen.samples.fetch_add(1, Ordering::Relaxed);
            let status = sample.frame_status();
            if !may_hold_picture(status) {
                seen.miss(&seen.skipped, window_id, &format!("status={status:?}"));
                return;
            }
            let Some(buffer) = sample.image_buffer() else {
                seen.miss(&seen.unreadable, window_id, "no image buffer");
                return;
            };
            let Ok(pixels) = buffer.lock_read_only() else {
                seen.miss(&seen.unreadable, window_id, "buffer not locked");
                return;
            };
            let (width, height) = (pixels.width() as u32, pixels.height() as u32);
            let Some(packed) = pack(pixels.as_slice(), width, height, pixels.bytes_per_row())
            else {
                seen.miss(&seen.unreadable, window_id, "not readable");
                return;
            };
            let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
            if !changed(&mut last, width, packed) {
                seen.skipped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let Some(jpeg_base64) = jpeg(&last.1, width, height) else {
                seen.miss(&seen.unreadable, window_id, "not encoded");
                return;
            };
            let seq = seen.frames.fetch_add(1, Ordering::Relaxed) + 1;
            if seq == 1 {
                journal::record(&format!(
                    "capture window={window_id} first frame {width}x{height}"
                ));
            }
            let _ = sink.send(Some(Latest::Frame(Frame {
                window_id,
                seq,
                width,
                height,
                jpeg_base64,
            })));
        },
        SCStreamOutputType::Screen,
    );
    registered.ok_or(NoFrames::Failed)?;
    stream.start_capture().map_err(|_| NoFrames::Failed)?;
    journal::record(&format!(
        "capture window={window_id} started {width}x{height}"
    ));
    Ok((stream, tally))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_small_sizes_and_caps_the_long_edge() {
        assert_eq!(fit(800, 600, 1600), (800, 600));
        assert_eq!(fit(3200, 1800, 1600), (1600, 900));
        assert_eq!(fit(1000, 4000, 1600), (400, 1600));
        assert_eq!(fit(0, 10, 1600), (0, 0));
    }

    /// screencapturekit 8.0.1 reports no status at all on a real stream.
    #[test]
    fn a_sample_without_a_status_may_still_hold_a_picture() {
        assert!(may_hold_picture(None));
        assert!(may_hold_picture(Some(SCFrameStatus::Complete)));
        assert!(may_hold_picture(Some(SCFrameStatus::Started)));
        for status in [
            SCFrameStatus::Idle,
            SCFrameStatus::Blank,
            SCFrameStatus::Suspended,
            SCFrameStatus::Stopped,
        ] {
            assert!(!may_hold_picture(Some(status)), "{status:?}");
        }
    }

    #[test]
    fn packing_skips_the_padding_of_each_row() {
        // Two rows of two pixels, four bytes of padding after each.
        let bgra = [128u8; 24];
        let packed = pack(&bgra, 2, 2, 12).unwrap();
        assert_eq!(packed.len(), 16);
        assert!(jpeg(&packed, 2, 2).unwrap().starts_with("/9j/"));
        assert!(pack(&bgra, 2, 3, 12).is_none());
        assert!(pack(&bgra, 4, 2, 12).is_none());
    }

    #[test]
    fn a_still_picture_is_passed_on_once() {
        let mut last = (0, Vec::new());
        assert!(changed(&mut last, 2, vec![1; 16]));
        assert!(!changed(&mut last, 2, vec![1; 16]));
        assert!(changed(&mut last, 2, vec![2; 16]));
        // The same bytes in another shape are another picture.
        assert!(changed(&mut last, 4, vec![2; 16]));
    }
}

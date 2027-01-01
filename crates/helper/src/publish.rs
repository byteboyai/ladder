//! What a subscribed controller is told: status, the windows of approved apps,
//! the activity log and the frames of one watched window.

use ladder_policy::{AppIdentity, Approver};
use ladder_proto::{ErrorCode, Event, Frame, NoFrames, Status, WindowInfo};
use tokio::sync::watch;

use crate::journal;
use crate::tools::{Desktop, Tools, Window};
use crate::ui::approval::claim;

/// A source of one window's frames.
pub trait Capture: Send + Sync + 'static {
    /// Frames go to `sink` until the returned guard is dropped.
    fn watch(
        &self,
        window_id: u32,
        pid: i32,
        sink: FrameSink,
    ) -> Result<Box<dyn Send + Sync>, ErrorCode>;
}

/// Holds only the newest, so a slow reader costs no memory.
pub type FrameSink = watch::Sender<Option<Latest>>;

#[derive(Debug, Clone)]
pub enum Latest {
    Frame(Frame),
    None(NoFrames),
}

struct Watched {
    window_id: u32,
    pid: i32,
    app: AppIdentity,
    /// The size the source was started for.
    size: (u32, u32),
    /// `None` while the window is minimized, or after the source failed.
    source: Option<Source>,
    /// The source gave up; the next look at the windows says why.
    failed: bool,
}

struct Source {
    frames: watch::Receiver<Option<Latest>>,
    _capture: Box<dyn Send + Sync>,
}

impl Watched {
    /// A closing window often fails its stream before it leaves the list.
    fn fail(&mut self) {
        self.source = None;
        self.failed = true;
    }
}

#[derive(Default)]
pub(crate) struct Feed {
    status: Option<Status>,
    windows: Option<Vec<WindowInfo>>,
    /// The last activity sent.
    activity: u64,
    /// Asked for and not started yet: the window list may be busy.
    wanted: Option<u32>,
    watched: Option<Watched>,
}

fn no_frames(window_id: u32, reason: NoFrames) -> Event {
    Event::NoFrames { window_id, reason }
}

impl Feed {
    pub(crate) fn watch(&mut self, window_id: Option<u32>) {
        self.watched = None;
        self.wanted = window_id;
    }

    /// Everything that changed since the last call.
    pub(crate) async fn tick<D: Desktop, A: Approver>(
        &mut self,
        tools: &Tools<D, A>,
        capture: &dyn Capture,
        stopped: bool,
    ) -> Vec<Event> {
        let mut events = Vec::new();
        let (accessibility, screen_recording) = tools.desktop.permissions();
        let status = Status {
            stopped,
            accessibility,
            screen_recording,
            asking: tools.gate.is_asking(),
        };
        if self.status != Some(status) {
            self.status = Some(status);
            events.push(Event::Status(status));
        }
        // Listing only reads, so it does not wait its turn: the host watches
        // most closely while an action is under way.
        let listed = tools.desktop.windows().await.ok();
        if let Some(listed) = &listed {
            let windows = approved(tools, listed);
            if self.windows.as_ref() != Some(&windows) {
                self.windows = Some(windows.clone());
                events.push(Event::Windows(windows));
            }
        }
        for entry in tools.activity.since(self.activity) {
            self.activity = entry.seq;
            events.push(Event::Activity(entry));
        }
        self.check(tools, listed.as_deref(), &mut events).await;
        if let Some(listed) = &listed {
            self.start(tools, capture, listed, &mut events).await;
        }
        events
    }

    /// Drops the watched window once it is someone else's or no longer
    /// approved; follows it into the Dock and through changes of size.
    async fn check<D: Desktop, A: Approver>(
        &mut self,
        tools: &Tools<D, A>,
        listed: Option<&[Window]>,
        events: &mut Vec<Event>,
    ) {
        let Some(watched) = &mut self.watched else {
            return;
        };
        let window_id = watched.window_id;
        let now = listed.map(|listed| {
            listed
                .iter()
                .find(|w| w.window_id == window_id && w.pid == watched.pid && w.app == watched.app)
        });
        let lost = if matches!(now, Some(None)) {
            Some(NoFrames::Gone)
        } else if !tools.gate.is_visible(&watched.app) {
            Some(NoFrames::NotApproved)
        } else if watched.failed {
            // Still listed, or the windows could not be listed.
            Some(NoFrames::Failed)
        } else {
            None
        };
        if let Some(reason) = lost {
            events.push(no_frames(window_id, reason));
            self.watched = None;
            return;
        }
        let Some(Some(window)) = now else {
            return;
        };
        if tools.desktop.minimized(watched.pid, window_id).await {
            if watched.source.take().is_some() {
                journal::record(&format!("watch window={window_id} went into the Dock"));
                events.push(no_frames(window_id, NoFrames::Minimized));
            }
        } else if watched.source.is_none() || watched.size != window.size {
            // A source keeps the size it was started with, so start another.
            self.watch(Some(window_id));
        }
    }

    async fn start<D: Desktop, A: Approver>(
        &mut self,
        tools: &Tools<D, A>,
        capture: &dyn Capture,
        listed: &[Window],
        events: &mut Vec<Event>,
    ) {
        let Some(window_id) = self.wanted.take() else {
            return;
        };
        let Some(window) = listed.iter().find(|w| w.window_id == window_id) else {
            events.push(no_frames(window_id, NoFrames::Gone));
            return;
        };
        if !tools.gate.is_visible(&window.app) {
            events.push(no_frames(window_id, NoFrames::NotApproved));
            return;
        }
        let source = if tools.desktop.minimized(window.pid, window_id).await {
            journal::record(&format!("watch window={window_id} is in the Dock"));
            events.push(no_frames(window_id, NoFrames::Minimized));
            None
        } else {
            let (sink, frames) = watch::channel(None);
            let Ok(guard) = capture.watch(window_id, window.pid, sink) else {
                events.push(no_frames(window_id, NoFrames::Failed));
                return;
            };
            Some(Source {
                frames,
                _capture: guard,
            })
        };
        self.watched = Some(Watched {
            window_id,
            pid: window.pid,
            app: window.app.clone(),
            size: window.size,
            source,
            failed: false,
        });
    }

    /// Resolves when the source has something new; never, without a source.
    /// `false` means the source went away.
    pub(crate) async fn changed(feed: &mut Option<Feed>) -> bool {
        let watched = feed.as_mut().and_then(|f| f.watched.as_mut());
        match watched.and_then(|w| w.source.as_mut()) {
            Some(source) => source.frames.changed().await.is_ok(),
            None => std::future::pending().await,
        }
    }

    /// The newest thing the source said, if it may still be shown.
    pub(crate) fn newest<D: Desktop, A: Approver>(
        &mut self,
        tools: &Tools<D, A>,
        alive: bool,
    ) -> Option<Event> {
        let watched = self.watched.as_mut()?;
        let window_id = watched.window_id;
        let latest = watched.source.as_mut()?.frames.borrow_and_update().clone();
        if !tools.gate.is_visible(&watched.app) {
            self.watched = None;
            return Some(no_frames(window_id, NoFrames::NotApproved));
        }
        let event = match latest {
            Some(Latest::None(NoFrames::Failed)) => {
                watched.fail();
                return None;
            }
            _ if !alive => {
                watched.fail();
                return None;
            }
            Some(Latest::Frame(frame)) => return Some(Event::Frame(frame)),
            Some(Latest::None(reason)) => no_frames(window_id, reason),
            None => return None,
        };
        self.watched = None;
        Some(event)
    }
}

/// The windows whose app some connection may look at.
fn approved<D: Desktop, A: Approver>(tools: &Tools<D, A>, listed: &[Window]) -> Vec<WindowInfo> {
    listed
        .iter()
        .filter(|w| tools.gate.is_visible(&w.app))
        .map(|w| WindowInfo {
            window_id: w.window_id,
            app: w.app.name.clone(),
            bundle_id: w.app.bundle_id.clone().unwrap_or_default(),
            title: claim(&w.title),
        })
        .collect()
}

//! The tools agents can call, over an abstract desktop.

use std::future::Future;

use ladder_policy::{Access, AppIdentity, Approver, Gate, Verdict};
use ladder_proto::{ErrorCode, Image, ToolOutput};

use crate::{
    journal,
    tree::{self, Snapshot},
    ui::approval::claim,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub window_id: u32,
    pub pid: i32,
    pub app: AppIdentity,
    pub title: String,
}

pub trait Desktop: Send + Sync + 'static {
    fn windows(&self) -> impl Future<Output = Result<Vec<Window>, ErrorCode>> + Send;
    fn observe(
        &self,
        window: &Window,
        max_elements: u32,
    ) -> impl Future<Output = Result<Observation, ErrorCode>> + Send;
    /// Fails when the screen cannot be captured right now.
    fn ready(&self) -> Result<(), ErrorCode>;
    /// `(accessibility, screen_recording)`.
    fn permissions(&self) -> (bool, bool);
}

/// One look at a window, as the driver reports it.
pub struct Observation {
    /// Unfiltered: it still has the menu bar.
    pub tree: String,
    pub snapshot_id: String,
    /// Of the screenshot.
    pub width: u32,
    pub height: u32,
    pub truncated: bool,
    pub images: Vec<Image>,
}

/// What the agent is told about a window.
fn describe(window_id: u32, seen: Observation) -> (ToolOutput, Snapshot) {
    let (tree, snapshot) = tree::window_only(&seen.tree, seen.width, seen.height);
    let mut text = format!(
        "window_id={window_id} size={}x{}\nTo act on row [N] pass element \"{}:N\"; x and y \
         are pixels of this screenshot.\n",
        seen.width, seen.height, seen.snapshot_id
    );
    if seen.truncated {
        text.push_str("The list of controls was cut short; raise max_elements to see more.\n");
    }
    text.push('\n');
    text.push_str(&tree);
    let output = ToolOutput {
        text,
        images: seen.images,
        is_error: false,
    };
    (output, snapshot)
}

const DEFAULT_MAX_ELEMENTS: u32 = 500;
const MAX_ELEMENTS: u32 = 2000;

/// Everything a tool call needs to know about its caller.
pub struct Caller<'a> {
    pub conn: u64,
    pub client: &'a str,
    pub cwd: Option<&'a str>,
}

pub struct Failure {
    pub code: ErrorCode,
    pub message: String,
}

pub fn failure(code: ErrorCode) -> Failure {
    let message = match code {
        ErrorCode::Forbidden => "this app can never be viewed or operated",
        ErrorCode::Denied => {
            "access to this app was not approved; a refusal lasts until this MCP server restarts"
        }
        ErrorCode::PermissionMissing => {
            "Ladder AI Helper needs Accessibility and Screen Recording in System Settings"
        }
        ErrorCode::ScreenLocked => "the screen is locked",
        ErrorCode::Stopped => "the user stopped Ladder AI Helper",
        ErrorCode::NoSuchWindow => "no such window; call computer_list_windows again",
        ErrorCode::Driver => "the desktop driver failed",
        ErrorCode::Version => "protocol version mismatch",
        ErrorCode::Internal => "bad request",
    };
    Failure {
        code,
        message: message.into(),
    }
}

impl From<ErrorCode> for Failure {
    fn from(code: ErrorCode) -> Self {
        failure(code)
    }
}

#[derive(serde::Deserialize)]
struct ObserveArgs {
    window_id: u32,
    max_elements: Option<u32>,
}

pub struct Tools<D, A: Approver> {
    pub desktop: D,
    pub gate: Gate<A>,
    /// The desktop does one thing at a time. Not held while the user decides.
    turn: tokio::sync::Mutex<()>,
}

impl<D: Desktop, A: Approver> Tools<D, A> {
    pub fn new(desktop: D, gate: Gate<A>) -> Self {
        Self {
            desktop,
            gate,
            turn: Default::default(),
        }
    }

    /// `stopped` is asked again after approval, which can take minutes.
    pub async fn call(
        &self,
        caller: Caller<'_>,
        name: &str,
        args_json: &str,
        stopped: impl Fn() -> bool,
    ) -> Result<ToolOutput, Failure> {
        let check_stopped = || match stopped() {
            true => Err(failure(ErrorCode::Stopped)),
            false => Ok(()),
        };
        check_stopped()?;
        match name {
            "computer_list_windows" => {
                let _turn = self.turn.lock().await;
                Ok(list(&self.desktop.windows().await?))
            }
            "computer_observe" => {
                let args: ObserveArgs =
                    serde_json::from_str(args_json).map_err(|error| Failure {
                        code: ErrorCode::Internal,
                        message: format!("bad arguments: {error}"),
                    })?;
                let window = self.find(args.window_id).await?;
                if !ladder_policy::is_forbidden(&window.app) {
                    self.desktop.ready()?;
                }
                let window = self.approve(&caller, Access::View, window).await?;
                check_stopped()?;
                let max = args
                    .max_elements
                    .unwrap_or(DEFAULT_MAX_ELEMENTS)
                    .clamp(1, MAX_ELEMENTS);
                let _turn = self.turn.lock().await;
                self.desktop.ready()?;
                let seen = self.desktop.observe(&window, max).await?;
                // The user may have pressed stop while the capture ran.
                check_stopped()?;
                if seen.images.is_empty() {
                    // The driver reports a failed capture as success with text.
                    self.desktop.ready()?;
                    return Err(Failure {
                        code: ErrorCode::Driver,
                        message: "no screenshot could be taken of this window; if Screen \
                                  Recording was just changed, quit and reopen Ladder AI Helper"
                            .into(),
                    });
                }
                Ok(describe(window.window_id, seen).0)
            }
            other => Err(Failure {
                code: ErrorCode::Internal,
                message: format!("unknown tool {other}"),
            }),
        }
    }

    async fn find(&self, window_id: u32) -> Result<Window, Failure> {
        let _turn = self.turn.lock().await;
        self.desktop
            .windows()
            .await?
            .into_iter()
            .find(|w| w.window_id == window_id)
            .ok_or_else(|| failure(ErrorCode::NoSuchWindow))
    }

    /// Returns the window only if the app that owns it now is approved.
    async fn approve(
        &self,
        caller: &Caller<'_>,
        access: Access,
        window: Window,
    ) -> Result<Window, Failure> {
        let verdict = self
            .gate
            .check(caller.conn, access, &window.app, caller.client, caller.cwd)
            .await;
        journal::record(&format!(
            "conn={} app={} verdict={verdict:?}",
            caller.conn,
            claim(window.app.bundle_id.as_deref().unwrap_or("?"))
        ));
        match verdict {
            Verdict::Forbidden => Err(failure(ErrorCode::Forbidden)),
            Verdict::Denied => Err(failure(ErrorCode::Denied)),
            Verdict::Allowed => {
                // Window ids can be reused while the question was on screen.
                let now = self.find(window.window_id).await?;
                if now.app != window.app || now.pid != window.pid {
                    return Err(failure(ErrorCode::NoSuchWindow));
                }
                Ok(now)
            }
        }
    }
}

fn list(windows: &[Window]) -> ToolOutput {
    let rows: Vec<_> = windows
        .iter()
        .filter(|w| !ladder_policy::is_forbidden(&w.app))
        .map(|w| {
            serde_json::json!({
                "window_id": w.window_id,
                "app": w.app.name,
                "bundle_id": w.app.bundle_id,
                "title": w.title,
            })
        })
        .collect();
    ToolOutput {
        text: serde_json::json!({ "windows": rows }).to_string(),
        images: Vec::new(),
        is_error: false,
    }
}

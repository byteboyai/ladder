//! The tools agents can call, over an abstract desktop.

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::AtomicBool},
};

use ladder_policy::Requester;
use ladder_policy::{Access, AppIdentity, Approver, Gate, Verdict};
use ladder_proto::{Activity, ErrorCode, Image, ToolOutput};

use crate::{
    act,
    actions::{self, Action},
    activity::{self, Log},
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
    /// In points.
    pub size: (u32, u32),
}

pub trait Desktop: Send + Sync + 'static {
    fn windows(&self) -> impl Future<Output = Result<Vec<Window>, ErrorCode>> + Send;
    /// `session` names the caller's snapshots inside the driver.
    fn observe(
        &self,
        window: &Window,
        session: &str,
        max_elements: u32,
    ) -> impl Future<Output = Result<Observation, ErrorCode>> + Send;
    /// Sends one input to the window, in the background.
    fn perform(
        &self,
        window: &Window,
        session: &str,
        action: &Action,
    ) -> impl Future<Output = Result<Outcome, ErrorCode>> + Send;
    /// An installed app by bundle id, if its signature holds up.
    fn installed(&self, bundle_id: &str) -> impl Future<Output = Option<AppIdentity>> + Send;
    /// Starts the app without bringing it to the front.
    fn launch(&self, app: &AppIdentity) -> impl Future<Output = Result<(), ErrorCode>> + Send;
    /// Whether typing into this window could reach a password field.
    fn may_hold_password(&self, window: &Window) -> impl Future<Output = bool> + Send;
    /// Whether the window is in the Dock, where nothing of it can be captured.
    fn minimized(&self, pid: i32, window_id: u32) -> impl Future<Output = bool> + Send;
    /// Brings the app to the front with this window out of the Dock, for the
    /// user to take over.
    fn activate(&self, pid: i32, window_id: u32);
    /// The app in front, to be handed back after input.
    fn front(&self) -> Option<i32>;
    /// Lets the app react, then puts `front` back if `pid` took its place.
    fn settle(&self, front: Option<i32>, pid: i32) -> impl Future<Output = ()> + Send;
    /// Fails when the screen cannot be captured right now.
    fn ready(&self) -> Result<(), ErrorCode>;
    /// `(accessibility, screen_recording)`.
    fn permissions(&self) -> (bool, bool);
}

/// What came of an input. The driver often cannot tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Confirmed,
    Unverified,
    Refused(String),
}

impl Outcome {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Unverified => "unverified",
            Self::Refused(_) => "refused",
        }
    }
}

/// What one connection was last shown of one window.
pub(crate) struct Seen {
    pub pid: i32,
    pub app: AppIdentity,
    pub snapshot_id: String,
    pub snapshot: Snapshot,
    /// The window's, when it was looked at.
    pub size: (u32, u32),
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
pub(crate) fn describe(window_id: u32, seen: Observation) -> (ToolOutput, Snapshot) {
    let (tree, snapshot) = tree::window_only(&seen.tree, seen.width, seen.height);
    let mut text = format!(
        "window_id={window_id} size={}x{}\n",
        seen.width, seen.height
    );
    match seen.snapshot_id.as_str() {
        "" => text.push_str(
            "This window's controls cannot be read; act by x and y, pixels of this screenshot.\n",
        ),
        id => text.push_str(&format!(
            "To act on row [N] pass element \"{id}:N\"; x and y are pixels of this screenshot.\n"
        )),
    }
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
    /// The hosted session the caller runs in.
    pub host_alias: Option<&'a str>,
    /// Held while input is being sent, so that leaving does not cut it off.
    pub input: &'a tokio::sync::Mutex<()>,
    pub gone: &'a AtomicBool,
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
        ErrorCode::NotObserved => {
            "call computer_observe on this window first, and use what it returns"
        }
        ErrorCode::WindowBusy => "another agent is operating this window",
        ErrorCode::SecureField => {
            "not typed: this window has a password field or cannot be checked for one, or \
             secure input is on; Ladder never types where a password could go"
        }
        ErrorCode::OutOfBounds => "that point is outside the window's screenshot",
        ErrorCode::NoSuchApp => "no app with that bundle id is installed with a valid signature",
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
#[serde(deny_unknown_fields)]
struct OpenArgs {
    bundle_id: String,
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
    pub(crate) turn: tokio::sync::Mutex<()>,
    /// By connection and window.
    shown: Mutex<HashMap<(u64, u32), Seen>>,
    /// The connection operating each window.
    operators: Mutex<HashMap<u32, u64>>,
    /// What was asked of this helper, for the host to show.
    pub activity: Arc<Log>,
}

impl<D: Desktop, A: Approver> Tools<D, A> {
    pub fn new(desktop: D, gate: Gate<A>) -> Self {
        Self {
            desktop,
            gate,
            turn: Default::default(),
            shown: Default::default(),
            operators: Default::default(),
            activity: Arc::new(Log::new(activity::KEPT)),
        }
    }

    pub async fn call(
        &self,
        caller: Caller<'_>,
        name: &str,
        args_json: &str,
        stopped: impl Fn() -> bool,
    ) -> Result<ToolOutput, Failure> {
        let mut entry = Activity {
            client: claim(caller.client),
            host_alias: caller.host_alias.map(claim),
            tool: claim(name),
            ..Default::default()
        };
        let result = self
            .dispatch(caller, name, args_json, stopped, &mut entry)
            .await;
        // Listing changes nothing and would drown the rest.
        if name != "computer_list_windows" {
            entry.outcome = match &result {
                // An action says how it went on its first line.
                Ok(output) => output
                    .text
                    .lines()
                    .next()
                    .and_then(|line| line.strip_prefix("outcome: "))
                    .unwrap_or("ok")
                    .into(),
                Err(failure) => format!("{:?}", failure.code),
            };
            self.activity.push(entry);
        }
        result
    }

    /// `stopped` is asked again after approval, which can take minutes.
    async fn dispatch(
        &self,
        caller: Caller<'_>,
        name: &str,
        args_json: &str,
        stopped: impl Fn() -> bool,
        entry: &mut Activity,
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
                entry.window_id = Some(args.window_id);
                let window = self.find(args.window_id).await?;
                entry.app = claim(&window.app.name);
                if !ladder_policy::is_forbidden(&window.app) {
                    self.desktop.ready()?;
                }
                let window = self.approve(&caller, Access::View, window).await?;
                check_stopped()?;
                let _turn = self.turn.lock().await;
                self.desktop.ready()?;
                let view = self.look(caller.conn, &window, args.max_elements).await?;
                // The user may have pressed stop while the capture ran.
                check_stopped()?;
                Ok(view)
            }
            "computer_open_app" => {
                let args: OpenArgs = serde_json::from_str(args_json).map_err(|error| Failure {
                    code: ErrorCode::Internal,
                    message: format!("bad arguments: {error}"),
                })?;
                let app = self
                    .desktop
                    .installed(&args.bundle_id)
                    .await
                    .ok_or_else(|| failure(ErrorCode::NoSuchApp))?;
                entry.app = claim(&app.name);
                if !ladder_policy::is_forbidden(&app) {
                    self.desktop.ready()?;
                }
                self.permit(&caller, Access::Operate, &app).await?;
                let _turn = self.turn.lock().await;
                // Stop may have been pressed while the user was deciding.
                check_stopped()?;
                self.desktop.ready()?;
                self.desktop.launch(&app).await?;
                check_stopped()?;
                let windows = self.desktop.windows().await?;
                let of_app: Vec<_> = windows.into_iter().filter(|w| w.app == app).collect();
                Ok(list(&of_app))
            }
            "computer_click" | "computer_type" | "computer_press_key" | "computer_scroll"
            | "computer_drag" => {
                let call = actions::parse(name, args_json).map_err(|message| Failure {
                    code: ErrorCode::Internal,
                    message,
                })?;
                entry.window_id = Some(call.window_id);
                self.act(caller, call, stopped, entry).await
            }
            other => Err(Failure {
                code: ErrorCode::Internal,
                message: format!("unknown tool {other}"),
            }),
        }
    }

    /// A screenshot and the controls, remembered as what this connection saw.
    /// The caller holds `turn`.
    pub(crate) async fn look(
        &self,
        conn: u64,
        window: &Window,
        max_elements: Option<u32>,
    ) -> Result<ToolOutput, Failure> {
        let max = max_elements
            .unwrap_or(DEFAULT_MAX_ELEMENTS)
            .clamp(1, MAX_ELEMENTS);
        let observed = self
            .desktop
            .observe(window, &act::session(conn), max)
            .await?;
        if observed.images.is_empty() {
            // The driver reports a failed capture as success with text.
            self.desktop.ready()?;
            return Err(Failure {
                code: ErrorCode::Driver,
                message: "no screenshot could be taken of this window; if Screen Recording was \
                          just changed, quit and reopen Ladder AI Helper"
                    .into(),
            });
        }
        let snapshot_id = observed.snapshot_id.clone();
        let (output, snapshot) = describe(window.window_id, observed);
        let seen = Seen {
            pid: window.pid,
            app: window.app.clone(),
            snapshot_id,
            snapshot,
            size: window.size,
        };
        self.shown().insert((conn, window.window_id), seen);
        Ok(output)
    }

    pub(crate) fn shown(&self) -> MutexGuard<'_, HashMap<(u64, u32), Seen>> {
        lock(&self.shown)
    }

    pub(crate) fn forget(&self, conn: u64, window_id: u32) {
        lock(&self.shown).remove(&(conn, window_id));
    }

    /// A window is operated by one connection until that connection ends.
    pub(crate) fn claim_window(&self, conn: u64, window_id: u32) -> Result<(), Failure> {
        match *lock(&self.operators).entry(window_id).or_insert(conn) == conn {
            true => Ok(()),
            false => Err(failure(ErrorCode::WindowBusy)),
        }
    }

    pub fn drop_connection(&self, conn: u64) {
        self.gate.drop_connection(conn);
        lock(&self.shown).retain(|(c, _), _| *c != conn);
        lock(&self.operators).retain(|_, c| *c != conn);
    }

    pub(crate) async fn find(&self, window_id: u32) -> Result<Window, Failure> {
        let _turn = self.turn.lock().await;
        self.desktop
            .windows()
            .await?
            .into_iter()
            .find(|w| w.window_id == window_id)
            .ok_or_else(|| failure(ErrorCode::NoSuchWindow))
    }

    /// Returns the window only if the app that owns it now is approved.
    pub(crate) async fn approve(
        &self,
        caller: &Caller<'_>,
        access: Access,
        window: Window,
    ) -> Result<Window, Failure> {
        self.permit(caller, access, &window.app).await?;
        // Window ids can be reused while the question was on screen.
        let now = self.find(window.window_id).await?;
        if now.app != window.app || now.pid != window.pid {
            return Err(failure(ErrorCode::NoSuchWindow));
        }
        Ok(now)
    }

    async fn permit(
        &self,
        caller: &Caller<'_>,
        access: Access,
        app: &AppIdentity,
    ) -> Result<(), Failure> {
        let verdict = self
            .gate
            .check(
                caller.conn,
                access,
                app,
                Requester {
                    client: caller.client,
                    cwd: caller.cwd,
                    host_alias: caller.host_alias,
                },
            )
            .await;
        journal::record(&format!(
            "conn={} app={} verdict={verdict:?}",
            caller.conn,
            claim(app.bundle_id.as_deref().unwrap_or("?"))
        ));
        match verdict {
            Verdict::Forbidden => Err(failure(ErrorCode::Forbidden)),
            Verdict::Denied => Err(failure(ErrorCode::Denied)),
            Verdict::Allowed => Ok(()),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_without_controls_says_to_act_by_position() {
        let seen = Observation {
            tree: String::new(),
            snapshot_id: String::new(),
            width: 10,
            height: 20,
            truncated: false,
            images: Vec::new(),
        };
        let text = describe(5, seen).0.text;
        assert!(
            text.contains("cannot be read") && text.contains("x and y"),
            "{text}"
        );
        assert!(!text.contains(":N"), "{text}");
    }
}

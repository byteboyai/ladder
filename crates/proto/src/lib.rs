//! Wire types between Ladder clients and the resident helper.

use serde::{Deserialize, Serialize};

mod codec;
pub use codec::{CodecError, Decoder, encode};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Agent,
    Controller,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Hello {
        version: u32,
        role: Role,
        client_name: String,
        cwd: Option<String>,
    },
    Tool {
        name: String,
        args_json: String,
    },
    PermissionStatus,
    Stop,
    Resume,
    /// Controller only, like the four below: start receiving `Event`s.
    Subscribe,
    /// Send frames of this window; replaces the one watched before.
    Watch {
        window_id: u32,
    },
    Unwatch,
    /// Bring the app of this window to the front, for the user to take over.
    Show {
        window_id: u32,
    },
    /// Reply, then exit, so that the host can start the helper afresh.
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Hello {
        version: u32,
        helper_version: String,
    },
    Tool(ToolOutput),
    Permissions {
        accessibility: bool,
        screen_recording: bool,
    },
    Ok,
    Error {
        code: ErrorCode,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub text: String,
    pub images: Vec<Image>,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub mime: String,
    pub base64: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    Version,
    Forbidden,
    Denied,
    PermissionMissing,
    ScreenLocked,
    Stopped,
    NoSuchWindow,
    Driver,
    Internal,
    NotObserved,
    WindowBusy,
    SecureField,
    OutOfBounds,
    NoSuchApp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    Request {
        id: u64,
        body: Request,
    },
    Reply {
        id: u64,
        body: Reply,
    },
    /// Sent by the helper unasked, to a subscribed controller.
    Event {
        body: Event,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Status(Status),
    /// The windows of approved apps; only these can be watched.
    Windows(Vec<WindowInfo>),
    Activity(Activity),
    Frame(Frame),
    NoFrames {
        window_id: u32,
        reason: NoFrames,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub stopped: bool,
    pub accessibility: bool,
    pub screen_recording: bool,
    /// A confirmation window is open.
    pub asking: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: u32,
    pub app: String,
    pub bundle_id: String,
    pub title: String,
}

/// One tool call. Never carries what was typed or seen.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    pub seq: u64,
    pub at_ms: u64,
    pub client: String,
    pub app: String,
    pub window_id: Option<u32>,
    pub tool: String,
    pub outcome: String,
    /// Where a click by position landed, in thousandths of the window.
    pub at_permille: Option<(u16, u16)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame {
    pub window_id: u32,
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub jpeg_base64: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoFrames {
    Gone,
    Minimized,
    NotApproved,
    Failed,
}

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
    Request { id: u64, body: Request },
    Reply { id: u64, body: Reply },
}

//! The real desktop: the embedded Cua driver plus what it does not tell us.

use std::{collections::HashMap, sync::Arc};

use cua_driver_sdk::{CuaDriver, ToolResult};
use ladder_policy::AppIdentity;
use ladder_proto::{ErrorCode, Image};
use objc2_app_kit::NSRunningApplication;

use crate::{
    actions::Action,
    journal, permissions,
    tools::{Desktop, Observation, Outcome, Window},
};

/// Long edge of screenshots sent to agents.
const MAX_IMAGE_DIMENSION: u32 = 1600;

/// A row of the driver's `list_windows`.
#[derive(Debug, PartialEq, Eq)]
struct RawWindow {
    window_id: u32,
    pid: i32,
    title: String,
}

/// Ordinary windows only: layer 0, and either visible or titled (a minimized
/// window). `None` when the list cannot be read.
fn parse_windows(structured_json: &str) -> Option<Vec<RawWindow>> {
    #[derive(serde::Deserialize)]
    struct List {
        windows: Vec<Row>,
    }
    #[derive(serde::Deserialize)]
    struct Row {
        window_id: u32,
        pid: i32,
        #[serde(default)]
        title: String,
        layer: i64,
        is_on_screen: bool,
    }
    let list: List = serde_json::from_str(structured_json).ok()?;
    let rows = list.windows.into_iter();
    Some(
        rows.filter(|w| w.layer == 0 && (w.is_on_screen || !w.title.is_empty()))
            .map(|w| RawWindow {
                window_id: w.window_id,
                pid: w.pid,
                title: w.title,
            })
            .collect(),
    )
}

/// A `get_window_state` result, without its images. A failed capture has no
/// screenshot size.
fn parse_state(structured_json: &str) -> Option<Observation> {
    #[derive(serde::Deserialize)]
    struct State {
        tree_markdown: String,
        snapshot_id: String,
        #[serde(default)]
        screenshot_width: u32,
        #[serde(default)]
        screenshot_height: u32,
        #[serde(default)]
        truncated: bool,
    }
    let state: State = serde_json::from_str(structured_json).ok()?;
    Some(Observation {
        tree: state.tree_markdown,
        snapshot_id: state.snapshot_id,
        width: state.screenshot_width,
        height: state.screenshot_height,
        truncated: state.truncated,
        images: Vec::new(),
    })
}

/// Who owns a process. `None` (not an app, or unsigned) hides its windows:
/// an app that cannot be identified cannot be approved.
fn identify(pid: i32) -> Option<AppIdentity> {
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    let bundle_id = app.bundleIdentifier()?.to_string();
    let signing = ladder_codesign::signing_identity_of(pid).ok()?;
    let name = app.localizedName().map(|n| n.to_string());
    Some(AppIdentity {
        name: name.unwrap_or_else(|| bundle_id.clone()),
        bundle_id: Some(bundle_id),
        signing,
    })
}

pub struct CuaDesktop {
    driver: Arc<CuaDriver>,
}

impl CuaDesktop {
    pub fn new() -> Result<Self, String> {
        let driver = CuaDriver::create(None).map_err(|e| e.to_string())?;
        Ok(Self { driver })
    }

    async fn call(&self, name: &str, args: serde_json::Value) -> Result<ToolResult, ErrorCode> {
        self.driver
            .call_tool(name.into(), args.to_string())
            .await
            .map_err(|error| {
                journal::record(&format!("driver {name} failed: {error}"));
                ErrorCode::Driver
            })
    }
}

impl Desktop for CuaDesktop {
    async fn windows(&self) -> Result<Vec<Window>, ErrorCode> {
        let result = self.call("list_windows", serde_json::json!({})).await?;
        let raw = result
            .structured_json
            .as_deref()
            .and_then(parse_windows)
            .ok_or(ErrorCode::Driver)?;
        let mut apps = HashMap::new();
        Ok(raw
            .into_iter()
            .filter_map(|w| {
                let app = apps.entry(w.pid).or_insert_with(|| identify(w.pid));
                Some(Window {
                    window_id: w.window_id,
                    pid: w.pid,
                    app: app.clone()?,
                    title: w.title,
                })
            })
            .collect())
    }

    async fn observe(
        &self,
        window: &Window,
        session: &str,
        max_elements: u32,
    ) -> Result<Observation, ErrorCode> {
        let args = serde_json::json!({
            "pid": window.pid,
            "window_id": window.window_id,
            "session": session,
            "max_elements": max_elements,
            "max_image_dimension": MAX_IMAGE_DIMENSION,
        });
        let result = self.call("get_window_state", args).await?;
        if result.is_error {
            return Err(ErrorCode::Driver);
        }
        let mut seen = result
            .structured_json
            .as_deref()
            .and_then(parse_state)
            .ok_or(ErrorCode::Driver)?;
        seen.images = result
            .images
            .into_iter()
            .map(|i| Image {
                mime: i.mime_type,
                base64: i.data_base64,
            })
            .collect();
        Ok(seen)
    }

    async fn perform(
        &self,
        _window: &Window,
        _session: &str,
        _action: &Action,
    ) -> Result<Outcome, ErrorCode> {
        Err(ErrorCode::Driver)
    }

    fn focus_is_secure(&self, _pid: i32) -> bool {
        true
    }

    fn ready(&self) -> Result<(), ErrorCode> {
        if permissions::screen_locked() {
            return Err(ErrorCode::ScreenLocked);
        }
        if permissions::status() != (true, true) {
            permissions::request();
            return Err(ErrorCode::PermissionMissing);
        }
        Ok(())
    }

    fn permissions(&self) -> (bool, bool) {
        permissions::status()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_ordinary_windows_and_drops_overlays_and_hidden_untitled_ones() {
        let json = r#"{"windows":[
            {"window_id":1,"pid":10,"title":"Doc","layer":0,"is_on_screen":true},
            {"window_id":2,"pid":10,"title":"","layer":0,"is_on_screen":true},
            {"window_id":3,"pid":10,"title":"Minimized","layer":0,"is_on_screen":false},
            {"window_id":4,"pid":11,"title":"","layer":0,"is_on_screen":false},
            {"window_id":5,"pid":12,"title":"Menu bar","layer":25,"is_on_screen":true}
        ]}"#;
        let ids: Vec<u32> = parse_windows(json)
            .unwrap()
            .iter()
            .map(|w| w.window_id)
            .collect();
        assert_eq!(ids, [1, 2, 3]);
    }

    #[test]
    fn unreadable_list_is_an_error_not_an_empty_desktop() {
        assert_eq!(parse_windows("{}"), None);
        assert_eq!(parse_windows("nonsense"), None);
    }
}

//! The real desktop: the embedded Cua driver plus what it does not tell us.

use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use cua_driver_sdk::{CuaDriver, ToolResult};
use ladder_policy::AppIdentity;
use ladder_proto::{ErrorCode, Image};
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_foundation::{NSBundle, NSString};
use serde_json::{Value, json};

use crate::{
    actions::{Action, Button, Direction, Modifier, Target},
    focus,
    identity_cache::{PerProcess, instance},
    journal, permissions,
    tools::{Desktop, Observation, Outcome, Window},
};

/// Long edge of screenshots sent to agents.
const MAX_IMAGE_DIMENSION: u32 = 1600;

/// How long an app gets to react to input before it is looked at again.
const SETTLE: Duration = Duration::from_millis(400);

/// The driver call for one action. Only these keys are ever sent, and always
/// without bringing anything to the front.
fn driver_args(window: &Window, session: &str, action: &Action) -> (&'static str, Value) {
    let mut args = json!({
        "pid": window.pid,
        "window_id": window.window_id,
        "session": session,
        "delivery_mode": "background",
    });
    let aim = |args: &mut Value, target: &Option<Target>| match target {
        Some(Target::Element { token, .. }) => args["element_token"] = json!(token),
        Some(Target::Point { x, y }) => {
            args["x"] = json!(x);
            args["y"] = json!(y);
        }
        None => {}
    };
    let name = match action {
        Action::Click {
            target,
            button,
            count,
        } => {
            aim(&mut args, &Some(target.clone()));
            args["button"] = json!(match button {
                Button::Left => "left",
                Button::Right => "right",
                Button::Middle => "middle",
            });
            args["count"] = json!(count);
            "click"
        }
        Action::Type { target, text } => {
            aim(&mut args, target);
            args["text"] = json!(text);
            // As written: the driver otherwise trims what looks like markup.
            args["literal"] = json!(true);
            "type_text"
        }
        Action::Key {
            target,
            key,
            modifiers,
        } => {
            aim(&mut args, target);
            args["key"] = json!(key);
            let modifiers: Vec<_> = modifiers
                .iter()
                .map(|m| match m {
                    Modifier::Cmd => "cmd",
                    Modifier::Shift => "shift",
                })
                .collect();
            args["modifiers"] = json!(modifiers);
            "press_key"
        }
        Action::Scroll {
            target,
            direction,
            amount,
        } => {
            aim(&mut args, target);
            args["direction"] = json!(match direction {
                Direction::Up => "up",
                Direction::Down => "down",
                Direction::Left => "left",
                Direction::Right => "right",
            });
            args["amount"] = json!(amount);
            "scroll"
        }
        Action::Drag { from, to } => {
            args["from_x"] = json!(from.0);
            args["from_y"] = json!(from.1);
            args["to_x"] = json!(to.0);
            args["to_y"] = json!(to.1);
            "drag"
        }
    };
    (name, args)
}

/// What the driver says came of it. It is refused only when the driver says
/// nothing happened; an error after input went out is merely unverified, so
/// that it is looked at rather than repeated. Only the code is kept: the
/// message can quote the app's menus and titles.
fn outcome_of(structured_json: Option<&str>, is_error: bool) -> Outcome {
    let said: Value = structured_json
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let effect = said["effect"].as_str();
    let nothing_happened =
        said["status"].as_str() == Some("refused") || matches!(effect, Some("refused" | "none"));
    if nothing_happened {
        return Outcome::Refused(code_of(&said).to_owned());
    }
    match effect {
        Some("confirmed") if !is_error => Outcome::Confirmed,
        _ => Outcome::Unverified,
    }
}

fn code_of(said: &Value) -> &str {
    said["refusal"]["code"]
        .as_str()
        .or_else(|| said["code"].as_str())
        .unwrap_or("driver_error")
}

/// A row of the driver's `list_windows`.
#[derive(Debug, PartialEq, Eq)]
struct RawWindow {
    window_id: u32,
    pid: i32,
    title: String,
    size: (u32, u32),
}

/// Ordinary windows (layer 0, visible or titled, so minimized ones too) and
/// modal dialogs on screen (layer 8). `None` when the list cannot be read.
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
        #[serde(default)]
        bounds: Bounds,
    }
    #[derive(Default, serde::Deserialize)]
    struct Bounds {
        width: f64,
        height: f64,
    }
    let list: List = serde_json::from_str(structured_json).ok()?;
    let rows = list.windows.into_iter();
    Some(
        rows.filter(|w| {
            (w.layer == 0 && (w.is_on_screen || !w.title.is_empty()))
                || (w.layer == 8 && w.is_on_screen)
        })
        .map(|w| RawWindow {
            window_id: w.window_id,
            pid: w.pid,
            title: w.title,
            size: (
                w.bounds.width.round() as u32,
                w.bounds.height.round() as u32,
            ),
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
        /// Absent when the controls cannot be read.
        #[serde(default)]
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

/// The app LaunchServices would start for `bundle_id`, under its own id (the
/// lookup ignores case, and the forbidden list must see the real one).
fn installed_app(bundle_id: &str) -> Option<AppIdentity> {
    let url = NSWorkspace::sharedWorkspace()
        .URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle_id))?;
    let bundle_id = NSBundle::bundleWithURL(&url)?
        .bundleIdentifier()?
        .to_string();
    let path = PathBuf::from(url.path()?.to_string());
    let signing = ladder_codesign::signing_identity_at(&path).ok()?;
    let name = path.file_stem()?.to_string_lossy().into_owned();
    Some(AppIdentity {
        name,
        bundle_id: Some(bundle_id),
        signing,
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
    identities: PerProcess<AppIdentity>,
}

impl CuaDesktop {
    pub fn new() -> Result<Self, String> {
        let driver = CuaDriver::create(None).map_err(|e| e.to_string())?;
        Ok(Self {
            driver,
            identities: PerProcess::default(),
        })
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
        self.identities
            .keep(|pid| raw.iter().any(|window| window.pid == pid));
        let mut apps = HashMap::new();
        Ok(raw
            .into_iter()
            .filter_map(|w| {
                let app = apps.entry(w.pid).or_insert_with(|| {
                    self.identities
                        .get(w.pid, instance(w.pid), || identify(w.pid))
                });
                Some(Window {
                    window_id: w.window_id,
                    pid: w.pid,
                    app: app.clone()?,
                    title: w.title,
                    size: w.size,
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
        let said: Value = result
            .structured_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let state = result.structured_json.as_deref().and_then(parse_state);
        let Some(mut seen) = state.filter(|_| !result.is_error) else {
            // The code only: messages can quote titles.
            journal::record(&format!(
                "driver get_window_state gave nothing usable: {}",
                code_of(&said)
            ));
            return Err(ErrorCode::Driver);
        };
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
        window: &Window,
        session: &str,
        action: &Action,
    ) -> Result<Outcome, ErrorCode> {
        let (name, args) = driver_args(window, session, action);
        let result = self.call(name, args).await?;
        Ok(outcome_of(
            result.structured_json.as_deref(),
            result.is_error,
        ))
    }

    async fn installed(&self, bundle_id: &str) -> Option<AppIdentity> {
        let bundle_id = bundle_id.to_owned();
        // Checking a large app's files takes a while.
        tokio::task::spawn_blocking(move || installed_app(&bundle_id))
            .await
            .ok()?
    }

    async fn launch(&self, app: &AppIdentity) -> Result<(), ErrorCode> {
        let front = focus::frontmost_pid();
        let args = json!({ "bundle_id": app.bundle_id });
        let result = self.call("launch_app", args).await?;
        let pid = result
            .structured_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|said| said["pid"].as_i64());
        // Some apps come forward a moment after starting.
        for _ in 0..3 {
            tokio::time::sleep(SETTLE).await;
            if let Some(pid) = pid {
                focus::give_back(front, pid as i32);
            }
        }
        match result.is_error {
            true => Err(ErrorCode::Driver),
            false => Ok(()),
        }
    }

    async fn may_hold_password(&self, window: &Window) -> bool {
        let (pid, window_id) = (window.pid, window.window_id);
        tokio::task::spawn_blocking(move || focus::may_hold_password(pid, window_id))
            .await
            .unwrap_or(true)
    }

    async fn minimized(&self, pid: i32, window_id: u32) -> bool {
        tokio::task::spawn_blocking(move || focus::is_minimized(pid, window_id))
            .await
            .unwrap_or(false)
    }

    fn activate(&self, pid: i32, window_id: u32) {
        focus::unminimize(pid, window_id);
        focus::activate(pid);
    }

    fn front(&self) -> Option<i32> {
        focus::frontmost_pid()
    }

    async fn settle(&self, front: Option<i32>, pid: i32) {
        tokio::time::sleep(SETTLE).await;
        focus::give_back(front, pid);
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
    fn keeps_modal_panels_and_the_size_of_each_window() {
        let json = r#"{"windows":[
            {"window_id":1,"pid":10,"title":"Save","layer":8,"is_on_screen":true,
             "bounds":{"x":1,"y":2,"width":300.0,"height":200.5}},
            {"window_id":2,"pid":10,"title":"Old","layer":8,"is_on_screen":false,
             "bounds":{"x":0,"y":0,"width":1,"height":1}}
        ]}"#;
        let windows = parse_windows(json).unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!((windows[0].window_id, windows[0].size), (1, (300, 201)));
    }

    #[test]
    fn a_window_whose_controls_cannot_be_read_still_has_its_screenshot() {
        // What an app-modal alert gave on 2026-12-30: no snapshot id.
        let json = r#"{"tree_markdown":"","screenshot_width":820,"screenshot_height":652}"#;
        let seen = parse_state(json).unwrap();
        assert_eq!((seen.width, seen.height), (820, 652));
        assert_eq!(seen.snapshot_id, "");
        // Without a tree at all it is still not an observation.
        assert!(parse_state(r#"{"screenshot_width":1}"#).is_none());
    }

    #[test]
    fn unreadable_list_is_an_error_not_an_empty_desktop() {
        assert_eq!(parse_windows("{}"), None);
        assert_eq!(parse_windows("nonsense"), None);
    }

    fn window() -> Window {
        Window {
            window_id: 7,
            pid: 42,
            app: AppIdentity {
                bundle_id: Some("com.a".into()),
                signing: "s".into(),
                name: "A".into(),
            },
            title: "t".into(),
            size: (1, 1),
        }
    }

    #[test]
    fn every_action_is_sent_in_the_background_with_only_known_keys() {
        let point = Target::Point { x: 3, y: 4 };
        let element = Target::Element {
            token: "s0000002a:1".into(),
            row: 1,
        };
        let cases = [
            (
                Action::Click {
                    target: point,
                    button: Button::Right,
                    count: 2,
                },
                "click",
                vec!["button", "count", "x", "y"],
            ),
            (
                Action::Type {
                    target: None,
                    text: "a".into(),
                },
                "type_text",
                vec!["literal", "text"],
            ),
            (
                Action::Key {
                    key: "z".into(),
                    modifiers: vec![Modifier::Cmd, Modifier::Shift],
                    target: None,
                },
                "press_key",
                vec!["key", "modifiers"],
            ),
            (
                Action::Scroll {
                    target: Some(element),
                    direction: Direction::Down,
                    amount: 3,
                },
                "scroll",
                vec!["amount", "direction", "element_token"],
            ),
            (
                Action::Drag {
                    from: (1, 2),
                    to: (3, 4),
                },
                "drag",
                vec!["from_x", "from_y", "to_x", "to_y"],
            ),
        ];
        for (action, tool, extra) in cases {
            let (name, args) = driver_args(&window(), "ladder-1", &action);
            assert_eq!(name, tool);
            assert_eq!(args["delivery_mode"], "background", "{tool}");
            assert_eq!((&args["pid"], &args["window_id"]), (&42.into(), &7.into()));
            assert_eq!(args["session"], "ladder-1");
            let mut keys: Vec<&str> = args
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            let mut expected = extra;
            expected.extend(["delivery_mode", "pid", "session", "window_id"]);
            keys.sort_unstable();
            expected.sort_unstable();
            assert_eq!(keys, expected, "{tool}");
        }
        let (_, args) = driver_args(
            &window(),
            "s",
            &Action::Key {
                key: "a".into(),
                modifiers: vec![Modifier::Cmd],
                target: None,
            },
        );
        assert_eq!(args["modifiers"], serde_json::json!(["cmd"]));
    }

    #[test]
    fn refusal_and_error_map_to_refused_and_unknown_effect_to_unverified() {
        // As the signed app returned them on 2026-12-30.
        let confirmed = r#"{"effect":"confirmed","route":"accessibility"}"#;
        let unverifiable = r#"{"effect":"unverifiable","route":"synthetic_events"}"#;
        let stale =
            r#"{"refusal":{"code":"stale_element_token","message":"x"},"status":"refused"}"#;
        let menu = r#"{"code":"menu_path_unavailable","effect":"refused","status":"refused"}"#;
        assert_eq!(outcome_of(Some(confirmed), false), Outcome::Confirmed);
        assert_eq!(outcome_of(Some(unverifiable), false), Outcome::Unverified);
        assert_eq!(outcome_of(Some("{}"), false), Outcome::Unverified);
        assert_eq!(outcome_of(None, false), Outcome::Unverified);
        let refused = |code: &str| Outcome::Refused(code.to_owned());
        assert_eq!(
            outcome_of(Some(stale), true),
            refused("stale_element_token")
        );
        assert_eq!(
            outcome_of(Some(menu), true),
            refused("menu_path_unavailable")
        );
        // Sent, then an error: repeating it could do it twice.
        let uncertain = r#"{"code":"operation_failed","effect":"uncertain","status":"failed"}"#;
        assert_eq!(outcome_of(Some(uncertain), true), Outcome::Unverified);
        assert_eq!(outcome_of(None, true), Outcome::Unverified);
        let nothing = r#"{"code":"operation_failed","effect":"none","status":"failed"}"#;
        assert_eq!(outcome_of(Some(nothing), true), refused("operation_failed"));
    }
}

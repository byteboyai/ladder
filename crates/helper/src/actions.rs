//! What an agent may ask to have done. Its JSON is parsed into these types and
//! the driver's arguments are built from them, so nothing it sends is passed on
//! as it is.

use serde::{Deserialize, de::DeserializeOwned};

const MAX_TEXT_CHARS: usize = 2000;
const MAX_CLICKS: u8 = 3;
const MAX_SCROLL: u8 = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A control from the tree, as `snapshot:row`.
    Element { token: String, row: u32 },
    /// A pixel of the window's last screenshot.
    Point { x: u32, y: u32 },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Modifier {
    Cmd,
    Shift,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Click {
        target: Target,
        button: Button,
        count: u8,
    },
    Type {
        target: Option<Target>,
        text: String,
    },
    Key {
        key: String,
        modifiers: Vec<Modifier>,
        target: Option<Target>,
    },
    Scroll {
        target: Option<Target>,
        direction: Direction,
        amount: u8,
    },
    Drag {
        from: (u32, u32),
        to: (u32, u32),
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionCall {
    pub window_id: u32,
    pub action: Action,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClickArgs {
    window_id: u32,
    element: Option<String>,
    x: Option<u32>,
    y: Option<u32>,
    #[serde(default)]
    button: Button,
    count: Option<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TypeArgs {
    window_id: u32,
    text: String,
    element: Option<String>,
    x: Option<u32>,
    y: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyArgs {
    window_id: u32,
    key: String,
    #[serde(default)]
    modifiers: Vec<Modifier>,
    element: Option<String>,
    x: Option<u32>,
    y: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScrollArgs {
    window_id: u32,
    direction: Direction,
    amount: Option<u8>,
    element: Option<String>,
    x: Option<u32>,
    y: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DragArgs {
    window_id: u32,
    from_x: u32,
    from_y: u32,
    to_x: u32,
    to_y: u32,
}

fn read<T: DeserializeOwned>(args_json: &str) -> Result<T, String> {
    serde_json::from_str(args_json).map_err(|e| format!("bad arguments: {e}"))
}

fn element(token: String) -> Result<Target, String> {
    let row = token.split_once(':').and_then(|(snapshot, row)| {
        let hex = snapshot.strip_prefix('s')?;
        let plain = !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit());
        let digits = !row.is_empty() && row.chars().all(|c| c.is_ascii_digit());
        (plain && digits).then(|| row.parse().ok())?
    });
    match row {
        Some(row) => Ok(Target::Element { token, row }),
        None => Err("element must look like s0000002a:3, from the last observe".into()),
    }
}

fn target(token: Option<String>, x: Option<u32>, y: Option<u32>) -> Result<Option<Target>, String> {
    match (token, x, y) {
        (Some(token), None, None) => element(token).map(Some),
        (None, Some(x), Some(y)) => Ok(Some(Target::Point { x, y })),
        (None, None, None) => Ok(None),
        _ => Err("give either element, or both x and y".into()),
    }
}

/// Plain keys and shift, and a few shortcuts that stay inside the document.
/// Nothing that touches the clipboard, quits, closes, opens or leaves the app.
fn allowed_key(key: &str, modifiers: &[Modifier]) -> bool {
    const NAMED: [&str; 25] = [
        "return", "tab", "escape", "space", "delete", "home", "end", "pageup", "pagedown", "up",
        "down", "left", "right", "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10",
        "f11", "f12",
    ];
    let single = key.len() == 1
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if !single && !NAMED.contains(&key) {
        return false;
    }
    let command = modifiers.contains(&Modifier::Cmd);
    let shift = modifiers.contains(&Modifier::Shift);
    !command || matches!((key, shift), ("a" | "f" | "s", false) | ("z", _))
}

/// The action a tool call asks for.
pub fn parse(tool: &str, args_json: &str) -> Result<ActionCall, String> {
    let (window_id, action) = match tool {
        "computer_click" => {
            let a: ClickArgs = read(args_json)?;
            let target = target(a.element, a.x, a.y)?.ok_or("say where to click")?;
            let count = a.count.unwrap_or(1);
            if !(1..=MAX_CLICKS).contains(&count) {
                return Err(format!("count must be 1 to {MAX_CLICKS}"));
            }
            let click = Action::Click {
                target,
                button: a.button,
                count,
            };
            (a.window_id, click)
        }
        "computer_type" => {
            let a: TypeArgs = read(args_json)?;
            if a.text.is_empty() || a.text.chars().count() > MAX_TEXT_CHARS {
                return Err(format!("text must be 1 to {MAX_TEXT_CHARS} characters"));
            }
            // A tab or other control character would act as a key press,
            // past the checks made before typing.
            let text = a.text.replace("\r\n", "\n");
            if text.chars().any(|c| c.is_control() && c != '\n') {
                return Err(
                    "text may contain newlines but no other control characters; \
                            use computer_press_key"
                        .into(),
                );
            }
            let target = target(a.element, a.x, a.y)?;
            (a.window_id, Action::Type { target, text })
        }
        "computer_press_key" => {
            let a: KeyArgs = read(args_json)?;
            if !allowed_key(&a.key, &a.modifiers) {
                return Err("that key or shortcut is not allowed".into());
            }
            let target = target(a.element, a.x, a.y)?;
            let key = Action::Key {
                key: a.key,
                modifiers: a.modifiers,
                target,
            };
            (a.window_id, key)
        }
        "computer_scroll" => {
            let a: ScrollArgs = read(args_json)?;
            let amount = a.amount.unwrap_or(3);
            if !(1..=MAX_SCROLL).contains(&amount) {
                return Err(format!("amount must be 1 to {MAX_SCROLL}"));
            }
            let target = target(a.element, a.x, a.y)?;
            let scroll = Action::Scroll {
                target,
                direction: a.direction,
                amount,
            };
            (a.window_id, scroll)
        }
        "computer_drag" => {
            let a: DragArgs = read(args_json)?;
            let drag = Action::Drag {
                from: (a.from_x, a.from_y),
                to: (a.to_x, a.to_y),
            };
            (a.window_id, drag)
        }
        other => return Err(format!("unknown tool {other}")),
    };
    Ok(ActionCall { window_id, action })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(args: &str) -> Result<ActionCall, String> {
        parse("computer_press_key", args)
    }

    #[test]
    fn allows_plain_keys_shift_and_the_listed_shortcuts() {
        for args in [
            r#"{"window_id":1,"key":"return"}"#,
            r#"{"window_id":1,"key":"a"}"#,
            r#"{"window_id":1,"key":"tab","modifiers":["shift"]}"#,
            r#"{"window_id":1,"key":"a","modifiers":["cmd"]}"#,
            r#"{"window_id":1,"key":"z","modifiers":["cmd","shift"]}"#,
            r#"{"window_id":1,"key":"s","modifiers":["cmd"]}"#,
        ] {
            assert!(key(args).is_ok(), "{args}: {:?}", key(args));
        }
    }

    #[test]
    fn refuses_clipboard_quit_and_global_shortcuts() {
        for (name, modifiers) in [
            ("v", "\"cmd\""),
            ("c", "\"cmd\""),
            ("x", "\"cmd\""),
            ("q", "\"cmd\""),
            ("w", "\"cmd\""),
            ("o", "\"cmd\""),
            ("tab", "\"cmd\""),
            ("space", "\"cmd\""),
            ("up", "\"ctrl\""),
            ("a", "\"fn\""),
            ("a", "\"option\""),
            ("s", "\"cmd\",\"shift\""),
        ] {
            let args = format!(r#"{{"window_id":1,"key":"{name}","modifiers":[{modifiers}]}}"#);
            assert!(key(&args).is_err(), "{args}");
        }
    }

    #[test]
    fn key_string_cannot_smuggle_modifiers() {
        for name in ["cmd+v", "cmd-v", "⌘v", "shift+a", "A", "", "f13", "power"] {
            let args = format!(r#"{{"window_id":1,"key":"{name}"}}"#);
            assert!(key(&args).is_err(), "{args}");
        }
    }

    #[test]
    fn unknown_fields_are_rejected() {
        for extra in [
            r#""delivery_mode":"foreground""#,
            r#""scope":"desktop""#,
            r#""debug_image_out":"/tmp/a""#,
            r#""pid":1"#,
        ] {
            let args = format!(r#"{{"window_id":1,"x":1,"y":1,{extra}}}"#);
            assert!(parse("computer_click", &args).is_err(), "{args}");
        }
    }

    #[test]
    fn needs_exactly_one_of_element_or_point() {
        for args in [
            r#"{"window_id":1}"#,
            r#"{"window_id":1,"x":1}"#,
            r#"{"window_id":1,"element":"s0000002a:3","x":1,"y":1}"#,
            r#"{"window_id":1,"element":"3"}"#,
            r#"{"window_id":1,"element":"s1:3:4"}"#,
            r#"{"window_id":1,"element":"x/../y:3"}"#,
        ] {
            assert!(parse("computer_click", args).is_err(), "{args}");
        }
        let call = parse(
            "computer_click",
            r#"{"window_id":7,"element":"s0000002a:3"}"#,
        )
        .unwrap();
        assert_eq!(call.window_id, 7);
        assert_eq!(
            call.action,
            Action::Click {
                target: Target::Element {
                    token: "s0000002a:3".into(),
                    row: 3
                },
                button: Button::Left,
                count: 1,
            }
        );
    }

    #[test]
    fn caps_text_count_and_amount() {
        let text = |n: usize| format!(r#"{{"window_id":1,"text":"{}"}}"#, "字".repeat(n));
        assert!(parse("computer_type", &text(2000)).is_ok());
        assert!(parse("computer_type", &text(2001)).is_err());
        assert!(parse("computer_type", &text(0)).is_err());
        let click = |n: u32| format!(r#"{{"window_id":1,"x":1,"y":1,"count":{n}}}"#);
        assert!(parse("computer_click", &click(3)).is_ok());
        assert!(parse("computer_click", &click(4)).is_err());
        assert!(parse("computer_click", &click(0)).is_err());
        let scroll = |n: u32| format!(r#"{{"window_id":1,"direction":"down","amount":{n}}}"#);
        assert!(parse("computer_scroll", &scroll(20)).is_ok());
        assert!(parse("computer_scroll", &scroll(21)).is_err());
    }

    #[test]
    fn drag_takes_two_points() {
        let args = r#"{"window_id":1,"from_x":1,"from_y":2,"to_x":3,"to_y":4}"#;
        assert_eq!(
            parse("computer_drag", args).unwrap().action,
            Action::Drag {
                from: (1, 2),
                to: (3, 4)
            }
        );
        assert!(parse("computer_drag", r#"{"window_id":1,"from_x":1,"from_y":2}"#).is_err());
    }

    #[test]
    fn text_may_have_newlines_but_no_other_control_characters() {
        let typed = |text: &str| {
            let args = serde_json::json!({"window_id": 1, "text": text}).to_string();
            parse("computer_type", &args)
        };
        for text in ["a\tb", "a\u{7f}", "a\u{1b}b", "a\rb"] {
            assert!(typed(text).is_err(), "{text:?}");
        }
        match typed("a\r\nb").unwrap().action {
            Action::Type { text, .. } => assert_eq!(text, "a\nb"),
            other => panic!("{other:?}"),
        }
    }
}

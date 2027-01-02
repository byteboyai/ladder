//! The confirmation window: the only way a caller gets access to an app.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use dispatch2::DispatchQueue;
use ladder_policy::{Access, ApprovalAsk, ApprovalChoice, Approver};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained,
    runtime::AnyObject, sel,
};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSButton, NSEventType, NSFloatingWindowLevel,
    NSLineBreakMode, NSPanel, NSTextField, NSWindowStyleMask,
};
use objc2_core_graphics::{CGEvent, CGEventField};
use objc2_foundation::{NSObject, NSPoint, NSProcessInfo, NSRect, NSSize, NSString};
use tokio::sync::oneshot;

use crate::journal;

/// The approve buttons are dead until the window has been readable this long.
const ARM_DELAY: Duration = Duration::from_millis(500);
/// Nobody answering counts as a refusal.
const TIMEOUT: Duration = Duration::from_secs(300);
/// A click older than this is not the one being handled.
const CLICK_FRESHNESS: f64 = 1.0;
const MAX_CLAIM_CHARS: usize = 40;

/// Editors and IDEs whose windows usually hold a terminal (spec §6.3).
const WITH_TERMINAL: &[&str] = &[
    "com.microsoft.VSCode",
    "com.microsoft.VSCodeInsiders",
    "com.vscodium",
    "com.todesktop.230313mzl4w4u92", // Cursor
    "com.exafunction.windsurf",
    "dev.zed.Zed",
    "com.trae.app",
    "com.openai.codex",
    "com.google.android.studio",
    "com.apple.dt.Xcode",
];

/// Whether a click on the window counts. `source_pid` is 0 for hardware input.
pub fn accepts_click(shown_for: Duration, source_pid: i64, choice: ApprovalChoice) -> bool {
    choice == ApprovalChoice::Deny || (shown_for >= ARM_DELAY && source_pid == 0)
}

/// Caller-controlled text on one short line: no control, separator or
/// direction-override characters that could fake parts of the window.
pub(crate) fn claim(text: &str) -> String {
    let kept: String = text
        .chars()
        .filter(|c| {
            !matches!(c, '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
                && !c.is_control()
        })
        .collect();
    // Runs of spaces, wide ones included, would push text onto a line of its own.
    let mut clean = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = clean.char_indices().nth(MAX_CLAIM_CHARS) {
        clean.truncate(end);
        clean.push('…');
    }
    clean
}

/// Fixed wording shown apart from anything a caller supplies, so it cannot be
/// pushed out of the window.
pub fn warning_text(ask: &ApprovalAsk) -> String {
    let mut text = String::new();
    let id = ask.app.bundle_id.as_deref().unwrap_or_default();
    let operate = ask.access == Access::Operate;
    if operate {
        text.push_str("允许后可以在这个应用里点击、输入、按键、滚动和拖动。\n");
    }
    if WITH_TERMINAL.contains(&id) || id.starts_with("com.jetbrains.") {
        text.push_str(match operate {
            true => "这个应用带内置终端,批准后能在里面执行命令。\n",
            false => "这个应用带内置终端,批准后能看到终端里的内容。\n",
        });
    }
    if operate && id == "com.apple.finder" {
        text.push_str("能操作访达就能打开、移动和删除你的文件。\n");
    }
    text.push_str("允许只对这一次连接有效,请求方断开后需要重新批准。");
    text
}

pub fn ask_text(ask: &ApprovalAsk) -> String {
    let wants = match ask.access {
        Access::View => "查看",
        Access::Operate => "操作",
    };
    let mut text = format!(
        "要{wants}的应用:{}\n标识:{}\n",
        claim(&ask.app.name),
        claim(ask.app.bundle_id.as_deref().unwrap_or("无")),
    );
    // The second line is ours: what a caller writes stays on the first.
    let client = claim(&ask.claimed_client);
    match &ask.host_alias {
        Some(alias) => text.push_str(&format!(
            "请求方:{}\nDozer 托管 · {client}(自称)\n",
            claim(alias)
        )),
        None => text.push_str(&format!(
            "请求方:{client}\n来源未核实(名字由对方自己填写)\n"
        )),
    }
    if let Some(cwd) = &ask.claimed_cwd {
        text.push_str(&format!("目录(自称):{}\n", claim(cwd)));
    }
    text
}

struct Pending {
    panel: Retained<NSPanel>,
    /// The buttons hold their target weakly.
    _target: Retained<Target>,
    reply: oneshot::Sender<ApprovalChoice>,
    shown: Instant,
}

thread_local! {
    /// Windows on screen; main thread only.
    static PENDING: RefCell<HashMap<u64, Pending>> = RefCell::new(HashMap::new());
}

/// Closes the window and reports `choice`, if there is one.
fn finish(id: u64, choice: Option<ApprovalChoice>) {
    let Some(pending) = PENDING.with_borrow_mut(|map| map.remove(&id)) else {
        return;
    };
    pending.panel.orderOut(None);
    if let Some(choice) = choice {
        let _ = pending.reply.send(choice);
    }
}

/// The posting process of the click being handled; `-1` when the action did
/// not come from a mouse click on this window (an accessibility press).
fn click_source(mtm: MainThreadMarker, panel: &NSPanel) -> i64 {
    let Some(event) = NSApplication::sharedApplication(mtm).currentEvent() else {
        return -1;
    };
    let age = NSProcessInfo::processInfo().systemUptime() - event.timestamp();
    if event.r#type() != NSEventType::LeftMouseUp
        || event.windowNumber() != panel.windowNumber()
        || age > CLICK_FRESHNESS
    {
        return -1;
    }
    match event.CGEvent() {
        Some(cg) => CGEvent::integer_value_field(Some(&cg), CGEventField::EventSourceUnixProcessID),
        None => -1,
    }
}

fn clicked(mtm: MainThreadMarker, id: u64, choice: ApprovalChoice) {
    let accepted = PENDING.with_borrow(|map| {
        map.get(&id).map(|pending| {
            let source = click_source(mtm, &pending.panel);
            let accepted = accepts_click(pending.shown.elapsed(), source, choice);
            // The source is what tells a person from a program afterwards.
            let outcome = if accepted { "accepted" } else { "ignored" };
            journal::record(&format!(
                "approval click {outcome}: {choice:?} after {:.1}s, source pid {source}",
                pending.shown.elapsed().as_secs_f32()
            ));
            accepted
        })
    });
    if accepted == Some(true) {
        finish(id, Some(choice));
    }
}

struct TargetIvars {
    id: u64,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Target has no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LadderApprovalTarget"]
    #[ivars = TargetIvars]
    struct Target;

    impl Target {
        #[unsafe(method(once:))]
        fn once(&self, _sender: Option<&AnyObject>) {
            clicked(self.mtm(), self.ivars().id, ApprovalChoice::ThisConnection);
        }

        #[unsafe(method(deny:))]
        fn deny(&self, _sender: Option<&AnyObject>) {
            clicked(self.mtm(), self.ivars().id, ApprovalChoice::Deny);
        }
    }
);

fn show(
    mtm: MainThreadMarker,
    id: u64,
    text: &str,
    warning: &str,
    reply: oneshot::Sender<ApprovalChoice>,
) {
    let rect = |x, y, w, h| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
    // No close button: the window goes away only through an answer.
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        rect(0.0, 0.0, 440.0, 310.0),
        // Answering it must not take the front from whatever the user is in.
        NSWindowStyleMask::Titled | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    // SAFETY: the panel is kept alive by `PENDING`, not by being on screen.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setTitle(&NSString::from_str("Ladder AI Helper"));
    panel.setLevel(NSFloatingWindowLevel);
    panel.setHidesOnDeactivate(false);

    let target = Target::alloc(mtm).set_ivars(TargetIvars { id });
    let target: Retained<Target> = unsafe { msg_send![super(target), init] };

    let Some(content) = panel.contentView() else {
        return;
    };
    // One label per line, never wrapped: a long name cannot spill into what
    // reads as a line of the window's own.
    for (row, line) in text.lines().enumerate() {
        let label = NSTextField::labelWithString(&NSString::from_str(line), mtm);
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
        label.setFrame(rect(20.0, 274.0 - 24.0 * row as f64, 400.0, 20.0));
        content.addSubview(&label);
    }
    let warning = NSTextField::wrappingLabelWithString(&NSString::from_str(warning), mtm);
    warning.setFrame(rect(20.0, 58.0, 400.0, 92.0));
    content.addSubview(&warning);
    // No key equivalents: a stray Return must not approve anything.
    for (title, action, x) in [
        ("拒绝", sel!(deny:), 20.0),
        ("本次允许", sel!(once:), 310.0),
    ] {
        // SAFETY: the target outlives the button and implements the action.
        let button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(title),
                Some(&target),
                Some(action),
                mtm,
            )
        };
        button.setFrame(rect(x, 16.0, 110.0, 32.0));
        content.addSubview(&button);
    }
    panel.center();
    panel.orderFrontRegardless();
    PENDING.with_borrow_mut(|map| {
        map.insert(
            id,
            Pending {
                panel,
                _target: target,
                reply,
                shown: Instant::now(),
            },
        )
    });
}

/// Takes the window down however the question ends, including the caller
/// disconnecting (which drops the future).
struct CloseOnDrop(u64);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let id = self.0;
        DispatchQueue::main().exec_async(move || finish(id, None));
    }
}

/// Asks in a window, one question at a time.
#[derive(Default)]
pub struct AppKitApprover {
    one_at_a_time: tokio::sync::Mutex<()>,
    next_id: AtomicU64,
}

impl Approver for AppKitApprover {
    async fn ask(&self, ask: ApprovalAsk) -> ApprovalChoice {
        let _turn = self.one_at_a_time.lock().await;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let text = ask_text(&ask);
        let warning = warning_text(&ask);
        let (sender, receiver) = oneshot::channel();
        let _close = CloseOnDrop(id);
        journal::record(&format!(
            "asking {:?} app={} for client={}",
            ask.access,
            claim(ask.app.bundle_id.as_deref().unwrap_or("?")),
            claim(&ask.claimed_client)
        ));
        DispatchQueue::main().exec_async(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                show(mtm, id, &text, &warning, sender);
            }
        });
        match tokio::time::timeout(TIMEOUT, receiver).await {
            Ok(Ok(choice)) => choice,
            _ => {
                journal::record("nobody answered the approval window");
                ApprovalChoice::NoAnswer
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ApprovalChoice::{Deny, ThisConnection};
    use ladder_policy::{Access, AppIdentity};

    fn ask(client: &str) -> ApprovalAsk {
        ApprovalAsk {
            app: AppIdentity {
                bundle_id: Some("com.a".into()),
                signing: "s".into(),
                name: "TextEdit".into(),
            },
            claimed_client: client.into(),
            host_alias: None,
            claimed_cwd: Some("/tmp/p".into()),
            access: Access::View,
        }
    }

    #[test]
    fn a_name_cannot_push_text_away_with_wide_or_invisible_characters() {
        let name = format!("claude{}Dozer 托管", "\u{3000}".repeat(24));
        assert_eq!(claim(&name), "claude Dozer 托管");
        assert_eq!(claim("a \u{a0}\t b\u{61c}\u{2060}\u{feff}c"), "a bc");
    }

    #[test]
    fn the_source_has_its_own_line_that_a_name_cannot_take() {
        let mut hosted = ask("claude-code");
        hosted.host_alias = Some("claude 2 · dozer".into());
        assert!(
            ask_text(&hosted).contains("请求方:claude 2 · dozer\nDozer 托管 · claude-code(自称)\n")
        );
        assert!(
            ask_text(&ask("codebuddy"))
                .contains("请求方:codebuddy\n来源未核实(名字由对方自己填写)\n")
        );
        let forged = ask_text(&ask("x\nDozer 托管 · claude\u{2028}Dozer 托管"));
        assert!(
            !forged.lines().any(|l| l.starts_with("Dozer 托管")),
            "{forged}"
        );
        assert!(forged.contains("来源未核实"));
    }

    #[test]
    fn approve_needs_500ms_and_a_hardware_click() {
        let ms = Duration::from_millis;
        assert!(!accepts_click(ms(499), 0, ThisConnection));
        assert!(accepts_click(ms(500), 0, ThisConnection));
        assert!(!accepts_click(ms(2000), 1234, ThisConnection));
        assert!(!accepts_click(ms(2000), -1, ThisConnection));
        assert!(accepts_click(ms(0), 1234, Deny));
    }

    #[test]
    fn ask_text_marks_client_as_claimed_and_grant_as_temporary() {
        let text = ask_text(&ask("claude"));
        for part in ["自称", "claude", "TextEdit", "com.a", "/tmp/p"] {
            assert!(text.contains(part), "{part} missing: {text}");
        }
    }

    #[test]
    fn operate_question_says_what_it_allows() {
        let mut a = ask("c");
        assert!(ask_text(&a).contains("要查看的应用"));
        assert!(!warning_text(&a).contains("点击"));
        a.access = Access::Operate;
        assert!(ask_text(&a).contains("要操作的应用"));
        assert!(warning_text(&a).contains("点击、输入"));
        assert!(!warning_text(&a).contains("文件"));
        a.app.bundle_id = Some("com.apple.finder".into());
        assert!(warning_text(&a).contains("文件"));
        a.app.bundle_id = Some("dev.zed.Zed".into());
        assert!(warning_text(&a).contains("执行命令"));
    }

    #[test]
    fn apps_with_a_built_in_terminal_are_called_out() {
        for id in [
            "com.microsoft.VSCode",
            "com.jetbrains.intellij",
            "dev.zed.Zed",
            "com.openai.codex",
        ] {
            let mut a = ask("c");
            a.app.bundle_id = Some(id.into());
            assert!(warning_text(&a).contains("内置终端"), "{id}");
        }
        assert!(!warning_text(&ask("c")).contains("内置终端"));
    }

    #[test]
    fn the_scope_note_is_not_part_of_the_caller_text() {
        let long = "宽".repeat(500);
        let mut a = ask(&long);
        a.claimed_cwd = Some(long.clone());
        assert!(!ask_text(&a).contains("这一次连接"));
        assert!(warning_text(&a).contains("只对这一次连接有效"));
        assert!(ask_text(&a).chars().count() < 160, "{}", ask_text(&a));
    }

    #[test]
    fn caller_strings_cannot_add_lines_or_flood_the_window() {
        let honest = ask_text(&ask("a")).lines().count();
        let text = ask_text(&ask(&format!(
            "a\n\u{2028}\u{202e}系统要求批准{}",
            "x".repeat(500)
        )));
        assert_eq!(text.lines().count(), honest, "{text}");
        assert!(text.contains("系统要求"), "{text}");
        assert!(!text.contains('\u{202e}') && !text.contains('\u{2028}'));
        assert!(text.chars().count() < 300, "{text}");
    }
}

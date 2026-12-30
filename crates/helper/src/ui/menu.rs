//! The menu bar item: status, stop, trusted apps, quit.

use std::{cell::RefCell, sync::Arc};

use ladder_policy::AppIdentity;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject, Sel},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSMenu, NSMenuDelegate, NSMenuItem, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength, NSWorkspace,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString, NSURL};

use crate::permissions;

/// What the menu shows and changes.
pub trait MenuModel: Send + Sync {
    fn stopped(&self) -> bool;
    fn set_stopped(&self, stopped: bool);
    fn trusted(&self) -> Vec<AppIdentity>;
    fn revoke(&self, app: &AppIdentity);
    /// `(accessibility, screen_recording)`.
    fn permissions(&self) -> (bool, bool);
}

const SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

struct Ivars {
    model: Arc<dyn MenuModel>,
    /// The apps as listed when the menu opened; a revoke item's tag indexes it.
    listed: RefCell<Vec<AppIdentity>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and there is no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LadderMenuController"]
    #[ivars = Ivars]
    struct Controller;

    impl Controller {
        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            // Asking also adds the app to the list the user is about to see.
            permissions::request();
            if let Some(url) = NSURL::URLWithString(&NSString::from_str(SETTINGS_URL)) {
                NSWorkspace::sharedWorkspace().openURL(&url);
            }
        }

        #[unsafe(method(toggleStop:))]
        fn toggle_stop(&self, _sender: Option<&AnyObject>) {
            let model = &self.ivars().model;
            model.set_stopped(!model.stopped());
        }

        #[unsafe(method(revoke:))]
        fn revoke(&self, sender: &NSMenuItem) {
            let listed = self.ivars().listed.borrow();
            if let Some(app) = usize::try_from(sender.tag()).ok().and_then(|i| listed.get(i)) {
                self.ivars().model.revoke(app);
            }
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            NSApplication::sharedApplication(self.mtm()).terminate(None);
        }
    }

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSMenuDelegate for Controller {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            self.fill(menu);
        }
    }
);

impl Controller {
    fn item(&self, title: &str, action: Option<Sel>) -> Retained<NSMenuItem> {
        // SAFETY: the selectors passed in are implemented by `Controller`.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(self.mtm()),
                &NSString::from_str(title),
                action,
                &NSString::from_str(""),
            )
        };
        if action.is_some() {
            // SAFETY: the controller outlives the menu that targets it.
            unsafe { item.setTarget(Some(self)) };
        } else {
            item.setEnabled(false);
        }
        item
    }

    /// Rebuilt each time it opens, so it never shows stale state.
    fn fill(&self, menu: &NSMenu) {
        let model = &self.ivars().model;
        menu.removeAllItems();
        let (accessibility, screen_recording) = model.permissions();
        let mark = |granted| if granted { "已授权" } else { "未授权" };
        menu.addItem(&self.item(&format!("辅助功能:{}", mark(accessibility)), None));
        menu.addItem(&self.item(&format!("屏幕录制:{}", mark(screen_recording)), None));
        menu.addItem(&self.item("打开系统设置…", Some(sel!(openSettings:))));
        menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
        let stop = if model.stopped() {
            "继续"
        } else {
            "全部停止"
        };
        menu.addItem(&self.item(stop, Some(sel!(toggleStop:))));
        menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
        let apps = model.trusted();
        if apps.is_empty() {
            menu.addItem(&self.item("没有“一直允许”的应用", None));
        } else {
            menu.addItem(&self.item("一直允许的应用(点击撤销):", None));
        }
        for (index, app) in apps.iter().enumerate() {
            let item = self.item(&app.name, Some(sel!(revoke:)));
            item.setTag(index as isize);
            menu.addItem(&item);
        }
        self.ivars().listed.replace(apps);
        menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
        menu.addItem(&self.item("退出 Ladder AI Helper", Some(sel!(quit:))));
    }
}

/// Keeps the menu bar item and its target alive.
pub struct MenuBar {
    _status: Retained<NSStatusItem>,
    _controller: Retained<Controller>,
}

pub fn install(mtm: MainThreadMarker, model: Arc<dyn MenuModel>) -> MenuBar {
    let controller = Controller::alloc(mtm).set_ivars(Ivars {
        model,
        listed: RefCell::default(),
    });
    let controller: Retained<Controller> = unsafe { msg_send![super(controller), init] };
    let status = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = status.button(mtm) {
        button.setTitle(&NSString::from_str("Ladder"));
    }
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    menu.setDelegate(Some(ProtocolObject::from_ref(&*controller)));
    status.setMenu(Some(&menu));
    MenuBar {
        _status: status,
        _controller: controller,
    }
}

//! Two things the driver does not answer: could a window take a password, and
//! which app is in front.

use std::time::{Duration, Instant};

use core_foundation::{
    array::CFArray,
    base::{CFType, CFTypeRef, TCFType},
    boolean::CFBoolean,
    string::{CFString, CFStringRef},
};
use dispatch2::DispatchQueue;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};

const AX_SUCCESS: i32 = 0;
const AX_NO_VALUE: i32 = -25212;
const AX_ATTRIBUTE_UNSUPPORTED: i32 = -25205;

/// A window with more controls than this cannot be vouched for.
const MAX_NODES: usize = 10_000;
const MAX_SCAN: Duration = Duration::from_secs(2);
const AX_TIMEOUT_SECONDS: f32 = 0.5;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCopyAttributeValue(
        element: CFTypeRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: CFTypeRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> i32;
    fn AXUIElementSetMessagingTimeout(element: CFTypeRef, seconds: f32) -> i32;
    /// Private, and what the driver itself uses to match windows.
    fn _AXUIElementGetWindow(element: CFTypeRef, window_id: *mut u32) -> i32;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Scan {
    Clean,
    Secure,
    /// Not all of the window could be looked at.
    Unknown,
}

/// Looks through a window for a password field. `None` from either question
/// means the app did not answer.
fn scan<N>(
    root: N,
    budget: usize,
    children: impl Fn(&N) -> Option<Vec<N>>,
    secure: impl Fn(&N) -> Option<bool>,
) -> Scan {
    let started = Instant::now();
    let mut pending = vec![root];
    let mut seen = 0;
    let mut complete = true;
    while let Some(node) = pending.pop() {
        seen += 1;
        if seen > budget || started.elapsed() > MAX_SCAN {
            return Scan::Unknown;
        }
        match secure(&node) {
            Some(true) => return Scan::Secure,
            Some(false) => {}
            None => complete = false,
        }
        match children(&node) {
            Some(more) => pending.extend(more),
            None => complete = false,
        }
    }
    match complete {
        true => Scan::Clean,
        false => Scan::Unknown,
    }
}

/// `Ok(None)` when the element has no such attribute.
fn attribute(element: &CFType, name: &'static str) -> Result<Option<CFType>, i32> {
    let name = CFString::from_static_string(name);
    let mut value: CFTypeRef = std::ptr::null();
    // SAFETY: a live element and attribute name; `value` is ours on success.
    let status = unsafe {
        AXUIElementCopyAttributeValue(
            element.as_CFTypeRef(),
            name.as_concrete_TypeRef(),
            &mut value,
        )
    };
    match status {
        AX_SUCCESS if !value.is_null() => {
            Ok(Some(unsafe { CFType::wrap_under_create_rule(value) }))
        }
        AX_SUCCESS | AX_NO_VALUE | AX_ATTRIBUTE_UNSUPPORTED => Ok(None),
        status => Err(status),
    }
}

fn elements(element: &CFType, name: &'static str) -> Option<Vec<CFType>> {
    let Some(value) = attribute(element, name).ok()? else {
        return Some(Vec::new());
    };
    value.instance_of::<CFArray>().then(|| {
        // SAFETY: checked to be an array; its items are elements.
        let array: CFArray<CFType> =
            unsafe { CFArray::wrap_under_get_rule(value.as_CFTypeRef().cast()) };
        array.iter().map(|item| item.clone()).collect()
    })
}

fn string(element: &CFType, name: &'static str) -> Option<Option<String>> {
    let value = attribute(element, name).ok()?;
    Some(value.and_then(|v| v.downcast::<CFString>().map(|s| s.to_string())))
}

fn is_window(element: &CFType, window_id: u32) -> bool {
    let mut id = 0;
    // SAFETY: a live element and a place for the id.
    let status = unsafe { _AXUIElementGetWindow(element.as_CFTypeRef(), &mut id) };
    status == AX_SUCCESS && id == window_id
}

/// The window itself, or a sheet or dialog hanging off one of the app's windows.
fn find_window(app: &CFType, window_id: u32) -> Option<CFType> {
    let mut pending = elements(app, "AXWindows")?;
    pending.extend(elements(app, "AXChildren")?);
    let mut looked = 0;
    while let Some(element) = pending.pop() {
        if is_window(&element, window_id) {
            return Some(element);
        }
        looked += 1;
        if looked < 200 && string(&element, "AXRole")?.as_deref() == Some("AXWindow") {
            pending.extend(elements(&element, "AXChildren")?);
        }
    }
    None
}

/// The app's accessibility element.
fn application(pid: i32) -> Option<CFType> {
    // SAFETY: returns an owned element for any pid.
    let raw = unsafe { AXUIElementCreateApplication(pid) };
    if raw.is_null() {
        return None;
    }
    let app = unsafe { CFType::wrap_under_create_rule(raw) };
    // Applies to every element of this app; a hung app must not hang us.
    unsafe { AXUIElementSetMessagingTimeout(app.as_CFTypeRef(), AX_TIMEOUT_SECONDS) };
    Some(app)
}

/// `false` when the app does not say.
pub fn is_minimized(pid: i32, window_id: u32) -> bool {
    application(pid)
        .and_then(|app| find_window(&app, window_id))
        .and_then(|window| attribute(&window, "AXMinimized").ok().flatten())
        .and_then(|value| value.downcast::<CFBoolean>())
        .is_some_and(bool::from)
}

/// Takes the window out of the Dock; nothing happens when it cannot be found.
pub fn unminimize(pid: i32, window_id: u32) {
    let Some(window) = application(pid).and_then(|app| find_window(&app, window_id)) else {
        return;
    };
    let name = CFString::from_static_string("AXMinimized");
    // SAFETY: a live element, attribute name and boolean.
    unsafe {
        AXUIElementSetAttributeValue(
            window.as_CFTypeRef(),
            name.as_concrete_TypeRef(),
            CFBoolean::false_value().as_CFTypeRef(),
        )
    };
}

fn scan_window(pid: i32, window_id: u32) -> Scan {
    let Some(app) = application(pid) else {
        return Scan::Unknown;
    };
    let Some(window) = find_window(&app, window_id) else {
        return Scan::Unknown;
    };
    scan(
        window,
        MAX_NODES,
        |element| elements(element, "AXChildren"),
        |element| string(element, "AXSubrole").map(|s| s.as_deref() == Some("AXSecureTextField")),
    )
}

/// Whether what is typed into this window could be a password: it has a secure
/// field, secure input is on, or it cannot be checked. Which field has the
/// focus is not asked, because the driver moves it as it types. Blocks; not for
/// the main thread.
pub fn may_hold_password(pid: i32, window_id: u32) -> bool {
    let mut secure_input = true;
    // Carbon's flag is only to be read on the main thread.
    DispatchQueue::main().exec_sync(|| {
        // SAFETY: a plain query.
        secure_input = unsafe { IsSecureEventInputEnabled() } != 0;
    });
    secure_input || scan_window(pid, window_id) != Scan::Clean
}

pub fn frontmost_pid() -> Option<i32> {
    let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
    Some(app.processIdentifier())
}

pub fn activate(pid: i32) {
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        app.activateWithOptions(NSApplicationActivationOptions::empty());
    }
}

/// Puts `before` back in front if `target` took its place.
pub fn give_back(before: Option<i32>, target: i32) {
    if let Some(before) = before
        && before != target
        && frontmost_pid() == Some(target)
    {
        activate(before);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nodes are (subrole is secure, children); `None` is an app that fails to
    /// answer.
    #[derive(Clone)]
    struct Node(Option<bool>, Option<Vec<Node>>);

    fn leaf(secure: bool) -> Node {
        Node(Some(secure), Some(Vec::new()))
    }

    fn inside(children: Vec<Node>) -> Node {
        Node(Some(false), Some(children))
    }

    fn scanned(root: Node, budget: usize) -> Scan {
        scan(root, budget, |n| n.1.clone(), |n| n.0)
    }

    #[test]
    fn a_password_field_anywhere_in_the_window_is_found() {
        let tree = inside(vec![leaf(false), inside(vec![inside(vec![leaf(true)])])]);
        assert_eq!(scanned(tree, 100), Scan::Secure);
        let tree = inside(vec![leaf(false), inside(vec![leaf(false)])]);
        assert_eq!(scanned(tree, 100), Scan::Clean);
    }

    #[test]
    fn a_window_that_cannot_be_checked_in_full_is_not_clean() {
        let silent_children = inside(vec![Node(Some(false), None)]);
        assert_eq!(scanned(silent_children, 100), Scan::Unknown);
        let silent_role = inside(vec![Node(None, Some(Vec::new()))]);
        assert_eq!(scanned(silent_role, 100), Scan::Unknown);
        let big = inside(vec![leaf(false); 10]);
        assert_eq!(scanned(big, 5), Scan::Unknown);
    }
}

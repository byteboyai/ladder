//! Two things the driver does not answer: is a password field focused, and
//! which app is in front.

use core_foundation::{
    base::{CFType, CFTypeRef, TCFType},
    string::{CFString, CFStringRef},
};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};

const AX_SUCCESS: i32 = 0;
const AX_NO_VALUE: i32 = -25212;
const AX_ATTRIBUTE_UNSUPPORTED: i32 = -25205;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCopyAttributeValue(
        element: CFTypeRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> i32;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

/// What the app says about its focus.
#[derive(Debug, PartialEq, Eq)]
enum Focus {
    Nothing,
    Field {
        subrole: Option<String>,
    },
    /// The app did not answer.
    Unknown,
}

fn is_secure(secure_input: bool, focus: &Focus) -> bool {
    secure_input
        || match focus {
            Focus::Nothing => false,
            Focus::Field { subrole } => subrole.as_deref() == Some("AXSecureTextField"),
            // Not knowing is not permission.
            Focus::Unknown => true,
        }
}

fn attribute(element: &CFType, name: &'static str) -> Result<CFType, i32> {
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
        AX_SUCCESS if !value.is_null() => Ok(unsafe { CFType::wrap_under_create_rule(value) }),
        AX_SUCCESS => Err(AX_NO_VALUE),
        status => Err(status),
    }
}

fn focus_of(pid: i32) -> Focus {
    // SAFETY: returns an owned element for any pid.
    let raw = unsafe { AXUIElementCreateApplication(pid) };
    if raw.is_null() {
        return Focus::Unknown;
    }
    let app = unsafe { CFType::wrap_under_create_rule(raw) };
    let field = match attribute(&app, "AXFocusedUIElement") {
        Ok(field) => field,
        Err(AX_NO_VALUE) => return Focus::Nothing,
        Err(_) => return Focus::Unknown,
    };
    match attribute(&field, "AXSubrole") {
        Ok(value) => Focus::Field {
            subrole: value.downcast::<CFString>().map(|s| s.to_string()),
        },
        Err(AX_NO_VALUE | AX_ATTRIBUTE_UNSUPPORTED) => Focus::Field { subrole: None },
        Err(_) => Focus::Unknown,
    }
}

/// Whether what is typed into `pid` now could be a password.
pub fn focused_is_secure(pid: i32) -> bool {
    // SAFETY: a plain query.
    let secure_input = unsafe { IsSecureEventInputEnabled() } != 0;
    is_secure(secure_input, &focus_of(pid))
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

    #[test]
    fn secure_fields_secure_input_and_silence_all_block_typing() {
        let field = |subrole: Option<&str>| Focus::Field {
            subrole: subrole.map(str::to_owned),
        };
        assert!(is_secure(false, &field(Some("AXSecureTextField"))));
        assert!(is_secure(true, &field(None)));
        assert!(is_secure(true, &Focus::Nothing));
        assert!(is_secure(false, &Focus::Unknown));
        assert!(!is_secure(false, &field(None)));
        assert!(!is_secure(false, &field(Some("AXSearchField"))));
        assert!(!is_secure(false, &Focus::Nothing));
    }
}

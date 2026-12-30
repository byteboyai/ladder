//! The two system permissions and the lock screen. Only `serve` calls these, so
//! the grants belong to the app and to nothing that launched it.

use core_foundation::{
    base::{CFType, TCFType},
    boolean::CFBoolean,
    dictionary::{CFDictionary, CFDictionaryRef},
    number::CFNumber,
    string::{CFString, CFStringRef},
};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> u8;
    fn AXIsProcessTrusted() -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
}

/// `(accessibility, screen_recording)`, without prompting.
pub fn status() -> (bool, bool) {
    // SAFETY: both only read the caller's own grant.
    unsafe { (AXIsProcessTrusted() != 0, CGPreflightScreenCaptureAccess()) }
}

/// Shows the system prompts for whatever is missing.
pub fn request() {
    let (accessibility, screen_recording) = status();
    if !accessibility {
        // SAFETY: a constant string exported by the framework.
        let key = unsafe { CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt) };
        let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
        unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) };
    }
    if !screen_recording {
        unsafe { CGRequestScreenCaptureAccess() };
    }
}

/// True also when there is no window server session to ask.
pub fn screen_locked() -> bool {
    let raw = unsafe { CGSessionCopyCurrentDictionary() };
    if raw.is_null() {
        return true;
    }
    // SAFETY: a non-null Copy result we own.
    let session: CFDictionary<CFString, CFType> =
        unsafe { CFDictionary::wrap_under_create_rule(raw) };
    let key = CFString::from_static_string("CGSSessionScreenIsLocked");
    session.find(&key).is_some_and(|value| {
        value
            .downcast::<CFBoolean>()
            .map(bool::from)
            .or_else(|| value.downcast::<CFNumber>()?.to_i64().map(|n| n != 0))
            .unwrap_or(true)
    })
}

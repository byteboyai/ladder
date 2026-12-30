//! Security.framework calls. Every object returned by a `Copy`/`Create` call is
//! owned by a `CFType`, which releases it.

use std::{
    ffi::c_void,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::Path,
    ptr,
};

use core_foundation::{
    array::CFArray,
    base::{CFType, CFTypeRef, TCFType},
    data::{CFData, CFDataRef},
    dictionary::{CFDictionary, CFDictionaryRef},
    number::CFNumber,
    string::{CFString, CFStringRef},
    url::{CFURL, CFURLRef},
};

use crate::{PeerError, requirement_for};

type OSStatus = i32;

/// `kSecCSSigningInformation`: include the certificate chain.
const SIGNING_INFORMATION: u32 = 1 << 1;
/// `CS_RUNTIME`: signed with the hardened runtime.
const CS_RUNTIME: i64 = 0x0001_0000;
/// `kSecCSCheckAllArchitectures | kSecCSCheckNestedCode | kSecCSStrictValidate`.
const WHOLE_APP: u32 = 1 | 1 << 3 | 1 << 4;
const SOL_LOCAL: libc::c_int = 0;
const LOCAL_PEERTOKEN: libc::c_int = 0x006;

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecGuestAttributeAudit: CFStringRef;
    static kSecGuestAttributePid: CFStringRef;
    static kSecCodeInfoCertificates: CFStringRef;
    static kSecCodeInfoFlags: CFStringRef;

    fn SecCodeCopySelf(flags: u32, code: *mut CFTypeRef) -> OSStatus;
    fn SecCodeCopyGuestWithAttributes(
        host: CFTypeRef,
        attributes: CFDictionaryRef,
        flags: u32,
        guest: *mut CFTypeRef,
    ) -> OSStatus;
    fn SecCodeCopyStaticCode(code: CFTypeRef, flags: u32, out: *mut CFTypeRef) -> OSStatus;
    fn SecCodeCheckValidity(code: CFTypeRef, flags: u32, requirement: CFTypeRef) -> OSStatus;
    fn SecRequirementCreateWithString(
        text: CFStringRef,
        flags: u32,
        out: *mut CFTypeRef,
    ) -> OSStatus;
    fn SecRequirementCopyString(
        requirement: CFTypeRef,
        flags: u32,
        out: *mut CFStringRef,
    ) -> OSStatus;
    fn SecStaticCodeCreateWithPath(path: CFURLRef, flags: u32, code: *mut CFTypeRef) -> OSStatus;
    fn SecStaticCodeCheckValidity(code: CFTypeRef, flags: u32, requirement: CFTypeRef) -> OSStatus;
    fn SecCodeCopyDesignatedRequirement(
        code: CFTypeRef,
        flags: u32,
        out: *mut CFTypeRef,
    ) -> OSStatus;
    fn SecCodeCopySigningInformation(
        code: CFTypeRef,
        flags: u32,
        out: *mut CFDictionaryRef,
    ) -> OSStatus;
    fn SecCertificateCopyData(certificate: CFTypeRef) -> CFDataRef;
}

unsafe extern "C" {
    fn CC_SHA1(data: *const c_void, len: u32, digest: *mut u8) -> *mut u8;
}

/// Runs a Security call that hands back a +1 object.
fn copy(call: impl FnOnce(*mut CFTypeRef) -> OSStatus) -> Result<CFType, PeerError> {
    let mut out: CFTypeRef = ptr::null();
    let status = call(&mut out);
    if status != 0 || out.is_null() {
        return Err(PeerError::Os(format!("Security error {status}")));
    }
    // SAFETY: a successful Copy/Create call returns an object we own.
    Ok(unsafe { CFType::wrap_under_create_rule(out) })
}

fn signing_information(code: &CFType) -> Result<CFDictionary<CFString, CFType>, PeerError> {
    let static_code = copy(|out| unsafe { SecCodeCopyStaticCode(code.as_CFTypeRef(), 0, out) })?;
    static_information(&static_code)
}

fn static_information(static_code: &CFType) -> Result<CFDictionary<CFString, CFType>, PeerError> {
    let mut info: CFDictionaryRef = ptr::null();
    let status = unsafe {
        SecCodeCopySigningInformation(static_code.as_CFTypeRef(), SIGNING_INFORMATION, &mut info)
    };
    if status != 0 || info.is_null() {
        return Err(PeerError::Os(format!("Security error {status}")));
    }
    // SAFETY: a successful Copy call returns a dictionary we own.
    Ok(unsafe { CFDictionary::wrap_under_create_rule(info) })
}

/// SHA-1 of the leaf certificate that signed this process.
fn own_leaf() -> Result<[u8; 20], PeerError> {
    let me = copy(|out| unsafe { SecCodeCopySelf(0, out) })?;
    let info = signing_information(&me).map_err(|_| PeerError::SelfNotSigned)?;
    // SAFETY: a constant string exported by Security.framework.
    let key = unsafe { CFString::wrap_under_get_rule(kSecCodeInfoCertificates) };
    let certificates = info.find(&key).ok_or(PeerError::SelfNotSigned)?;
    // SAFETY: the value under this key is an array of certificates.
    let certificates: CFArray<CFType> =
        unsafe { CFArray::wrap_under_get_rule(certificates.as_CFTypeRef().cast()) };
    let leaf = certificates.get(0).ok_or(PeerError::SelfNotSigned)?;
    let der = unsafe { SecCertificateCopyData(leaf.as_CFTypeRef()) };
    if der.is_null() {
        return Err(PeerError::SelfNotSigned);
    }
    // SAFETY: a non-null Copy result we own.
    let der = unsafe { CFData::wrap_under_create_rule(der) };
    let mut digest = [0u8; 20];
    unsafe {
        CC_SHA1(
            der.bytes().as_ptr().cast(),
            der.bytes().len() as u32,
            digest.as_mut_ptr(),
        );
    }
    Ok(digest)
}

/// The kernel's identity of the process at the other end; unlike a pid it
/// cannot be reused by another process.
fn requirement_of_ours(identifier: &str, leaf: &[u8; 20]) -> Result<CFType, PeerError> {
    let text = CFString::new(&requirement_for(identifier, leaf));
    copy(|out| unsafe { SecRequirementCreateWithString(text.as_concrete_TypeRef(), 0, out) })
}

fn require_hardened_runtime(
    info: &CFDictionary<CFString, CFType>,
    identifier: &str,
) -> Result<(), PeerError> {
    // SAFETY: a constant string exported by Security.framework.
    let key = unsafe { CFString::wrap_under_get_rule(kSecCodeInfoFlags) };
    let flags = info
        .find(&key)
        .and_then(|value| value.downcast::<CFNumber>())
        .and_then(|number| number.to_i64())
        .unwrap_or(0);
    if flags & CS_RUNTIME == 0 {
        return Err(PeerError::Rejected(format!(
            "{identifier} is not using the hardened runtime"
        )));
    }
    Ok(())
}

fn static_code_at(path: &Path) -> Result<CFType, PeerError> {
    let url = CFURL::from_path(path, path.is_dir())
        .ok_or_else(|| PeerError::Os("not a usable path".into()))?;
    copy(|out| unsafe { SecStaticCodeCreateWithPath(url.as_concrete_TypeRef(), 0, out) })
}

/// Accepts the app at `path` only if it is `identifier`, unchanged since it was
/// signed with our certificate, with the hardened runtime. For a host about to
/// launch it.
pub fn verify_at(path: &Path, identifier: &str) -> Result<(), PeerError> {
    verify_signed(path, identifier, &own_leaf()?)
}

pub(crate) fn verify_signed(
    path: &Path,
    identifier: &str,
    leaf: &[u8; 20],
) -> Result<(), PeerError> {
    let requirement = requirement_of_ours(identifier, leaf)?;
    let code = static_code_at(path)?;
    let status = unsafe {
        SecStaticCodeCheckValidity(code.as_CFTypeRef(), WHOLE_APP, requirement.as_CFTypeRef())
    };
    if status != 0 {
        return Err(PeerError::Rejected(format!(
            "not {identifier} signed by us (Security error {status})"
        )));
    }
    require_hardened_runtime(&static_information(&code)?, identifier)
}

fn audit_token(stream: &UnixStream) -> Result<[u8; 32], PeerError> {
    let mut token = [0u8; 32];
    let mut len = token.len() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            SOL_LOCAL,
            LOCAL_PEERTOKEN,
            token.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if result != 0 || len as usize != token.len() {
        return Err(PeerError::Os(std::io::Error::last_os_error().to_string()));
    }
    Ok(token)
}

/// Accepts the peer only if it is `identifier`, signed with our certificate,
/// with the hardened runtime (so nothing can be injected into it).
pub fn verify_peer(stream: &UnixStream, identifier: &str) -> Result<(), PeerError> {
    let requirement = requirement_of_ours(identifier, &own_leaf()?)?;

    let token = CFData::from_buffer(&audit_token(stream)?);
    // SAFETY: a constant string exported by Security.framework.
    let key = unsafe { CFString::wrap_under_get_rule(kSecGuestAttributeAudit) };
    let attributes = CFDictionary::from_CFType_pairs(&[(key, token.as_CFType())]);
    let peer = copy(|out| unsafe {
        SecCodeCopyGuestWithAttributes(ptr::null(), attributes.as_concrete_TypeRef(), 0, out)
    })?;

    let status =
        unsafe { SecCodeCheckValidity(peer.as_CFTypeRef(), 0, requirement.as_CFTypeRef()) };
    if status != 0 {
        return Err(PeerError::Rejected(format!(
            "not {identifier} signed by us (Security error {status})"
        )));
    }
    require_hardened_runtime(&signing_information(&peer)?, identifier)
}

/// The designated requirement of the running process: stable across updates for
/// properly signed apps, tied to the exact binary for ad-hoc ones. A signature
/// can claim any requirement it likes, so the process must also satisfy it.
pub fn signing_identity_of(pid: i32) -> Result<String, PeerError> {
    // SAFETY: a constant string exported by Security.framework.
    let key = unsafe { CFString::wrap_under_get_rule(kSecGuestAttributePid) };
    let attributes = CFDictionary::from_CFType_pairs(&[(key, CFNumber::from(pid).as_CFType())]);
    let code = copy(|out| unsafe {
        SecCodeCopyGuestWithAttributes(ptr::null(), attributes.as_concrete_TypeRef(), 0, out)
    })?;
    let static_code = copy(|out| unsafe { SecCodeCopyStaticCode(code.as_CFTypeRef(), 0, out) })?;
    let requirement = designated_requirement(&static_code)?;
    let status =
        unsafe { SecCodeCheckValidity(code.as_CFTypeRef(), 0, requirement.as_CFTypeRef()) };
    if status != 0 {
        return Err(PeerError::Rejected(format!(
            "process {pid} does not satisfy its own requirement (Security error {status})"
        )));
    }
    requirement_text(&requirement)
}

/// The same identity read from an app on disk, before it is launched. Its
/// files must match their signature and satisfy what it claims to be.
pub fn signing_identity_at(path: &Path) -> Result<String, PeerError> {
    let static_code = static_code_at(path)?;
    let requirement = designated_requirement(&static_code)?;
    let status = unsafe {
        SecStaticCodeCheckValidity(static_code.as_CFTypeRef(), 0, requirement.as_CFTypeRef())
    };
    if status != 0 {
        return Err(PeerError::Rejected(format!(
            "the app does not satisfy its own requirement (Security error {status})"
        )));
    }
    requirement_text(&requirement)
}

fn designated_requirement(static_code: &CFType) -> Result<CFType, PeerError> {
    copy(|out| unsafe { SecCodeCopyDesignatedRequirement(static_code.as_CFTypeRef(), 0, out) })
}

fn requirement_text(requirement: &CFType) -> Result<String, PeerError> {
    let mut text: CFStringRef = ptr::null();
    let status = unsafe { SecRequirementCopyString(requirement.as_CFTypeRef(), 0, &mut text) };
    if status != 0 || text.is_null() {
        return Err(PeerError::Os(format!("Security error {status}")));
    }
    // SAFETY: a non-null Copy result we own.
    Ok(unsafe { CFString::wrap_under_create_rule(text) }.to_string())
}

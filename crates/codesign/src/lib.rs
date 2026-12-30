//! Code-signature checks: who is on the other end of a socket, and which app is
//! which.

#[derive(Debug, PartialEq, Eq)]
pub enum PeerError {
    Unsupported,
    /// This process has no signing certificate, so it cannot vouch for anyone.
    SelfNotSigned,
    Rejected(String),
    Os(String),
}

/// The requirement a peer must satisfy: this identifier, signed with our own
/// certificate. `identifier` is a compile-time constant of the caller; anything
/// that is not a plain bundle id is a programming error.
pub fn requirement_for(identifier: &str, leaf_sha1: &[u8; 20]) -> String {
    assert!(
        identifier
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'),
        "not a bundle identifier: {identifier}"
    );
    let hash: String = leaf_sha1.iter().map(|b| format!("{b:02x}")).collect();
    format!(r#"identifier "{identifier}" and certificate leaf = H"{hash}""#)
}

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
pub use macos::{signing_identity_of, verify_peer};

#[cfg(not(target_os = "macos"))]
pub fn verify_peer(
    _stream: &std::os::unix::net::UnixStream,
    _identifier: &str,
) -> Result<(), PeerError> {
    Err(PeerError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn signing_identity_of(_app_path: &std::path::Path) -> Result<String, PeerError> {
    Err(PeerError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixStream, path::Path};

    #[test]
    fn requirement_pins_identifier_and_leaf() {
        assert_eq!(
            requirement_for("com.byteboy.dozer", &[1; 20]),
            r#"identifier "com.byteboy.dozer" and certificate leaf = H"0101010101010101010101010101010101010101""#
        );
    }

    #[test]
    #[should_panic]
    fn requirement_rejects_quote_in_identifier() {
        requirement_for(r#"a" or anchor apple or identifier "b"#, &[1; 20]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unsigned_test_binary_is_self_not_signed() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert_eq!(
            verify_peer(&a, "com.byteboy.dozer"),
            Err(PeerError::SelfNotSigned)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_app_has_a_signing_identity() {
        let path = Path::new("/System/Applications/TextEdit.app");
        let first = signing_identity_of(path).unwrap();
        assert!(first.contains("com.apple.TextEdit"), "{first}");
        assert_eq!(signing_identity_of(path).unwrap(), first);
    }
}

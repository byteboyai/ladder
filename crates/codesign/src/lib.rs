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
pub use macos::{signing_identity_at, signing_identity_of, verify_at, verify_peer};

#[cfg(not(target_os = "macos"))]
pub fn verify_peer(
    _stream: &std::os::unix::net::UnixStream,
    _identifier: &str,
) -> Result<(), PeerError> {
    Err(PeerError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn verify_at(_path: &std::path::Path, _identifier: &str) -> Result<(), PeerError> {
    Err(PeerError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn signing_identity_at(_path: &std::path::Path) -> Result<String, PeerError> {
    Err(PeerError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn signing_identity_of(_pid: i32) -> Result<String, PeerError> {
    Err(PeerError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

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

    /// A tiny program that sleeps, signed ad hoc with the given requirement.
    #[cfg(target_os = "macos")]
    fn sleeper(name: &str, requirement: Option<&str>) -> std::process::Child {
        sleeper_at(name, requirement).0
    }

    #[cfg(target_os = "macos")]
    fn sleeper_at(
        name: &str,
        requirement: Option<&str>,
    ) -> (std::process::Child, std::path::PathBuf) {
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("lc-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("s.c");
        std::fs::write(&source, "#include <unistd.h>\nint main(){sleep(30);}\n").unwrap();
        let binary = dir.join(name);
        let built = Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(&binary)
            .status();
        assert!(built.unwrap().success());
        let mut sign = Command::new("codesign");
        sign.args(["-f", "-s", "-"]);
        if let Some(requirement) = requirement {
            sign.arg(format!("-r=designated => {requirement}"));
        }
        assert!(sign.arg(&binary).output().unwrap().status.success());
        (Command::new(&binary).spawn().unwrap(), binary)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn running_process_has_a_stable_signing_identity() {
        let mut child = sleeper("honest", None);
        let first = signing_identity_of(child.id() as i32);
        let second = signing_identity_of(child.id() as i32);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(first.as_ref().unwrap().contains("cdhash"), "{first:?}");
        assert_eq!(first, second);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn process_claiming_another_apps_identity_is_refused() {
        let claim = r#"identifier "com.apple.TextEdit" and anchor apple"#;
        let mut child = sleeper("forged", Some(claim));
        let identity = signing_identity_of(child.id() as i32);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            matches!(identity, Err(PeerError::Rejected(_))),
            "{identity:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn static_and_running_identity_match_for_a_signed_app() {
        let (mut child, path) = sleeper_at("twice", None);
        let running = signing_identity_of(child.id() as i32);
        let on_disk = signing_identity_at(&path);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(running.is_ok(), "{running:?}");
        assert_eq!(running, on_disk);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn verify_at_needs_a_signed_self() {
        let (mut child, path) = sleeper_at("unsigned-self", None);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(
            verify_at(&path, "com.byteboy.ladder"),
            Err(PeerError::SelfNotSigned)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_ad_hoc_app_is_not_one_of_ours() {
        let (mut child, path) = sleeper_at("ad-hoc", None);
        child.kill().unwrap();
        child.wait().unwrap();
        let verdict = macos::verify_signed(&path, "ad-hoc", &[1; 20]);
        assert!(
            matches!(verdict, Err(PeerError::Rejected(_))),
            "{verdict:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bundle_claiming_another_identity_is_rejected() {
        let claim = r#"identifier "com.apple.TextEdit" and anchor apple"#;
        let (mut child, path) = sleeper_at("claims", Some(claim));
        child.kill().unwrap();
        child.wait().unwrap();
        let identity = signing_identity_at(&path);
        assert!(
            matches!(identity, Err(PeerError::Rejected(_))),
            "{identity:?}"
        );
    }
}

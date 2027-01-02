//! Who may see or operate which app. Pure logic: no UI, no system calls.

mod forbidden;
mod gate;

pub use forbidden::is_forbidden;
pub use gate::{Access, ApprovalAsk, ApprovalChoice, Approver, Gate, Requester, Verdict};

/// An app as approval sees it: the same bundle id under another code signature
/// is another app.
#[derive(Debug, Clone)]
pub struct AppIdentity {
    pub bundle_id: Option<String>,
    pub signing: String,
    /// Display only, never part of the identity.
    pub name: String,
}

/// The name differs between the running app and its file, so it must not
/// decide whether two are the same app.
impl PartialEq for AppIdentity {
    fn eq(&self, other: &Self) -> bool {
        (&self.bundle_id, &self.signing) == (&other.bundle_id, &other.signing)
    }
}

impl Eq for AppIdentity {}

impl AppIdentity {
    pub(crate) fn key(&self) -> (Option<String>, String) {
        (self.bundle_id.clone(), self.signing.clone())
    }
}

#[cfg(test)]
pub(crate) fn app(bundle_id: &str, signing: &str) -> AppIdentity {
    AppIdentity {
        bundle_id: Some(bundle_id.into()),
        signing: signing.into(),
        name: bundle_id.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_display_name_is_not_part_of_an_identity() {
        let english = app("com.a", "s");
        let mut localized = english.clone();
        localized.name = "文本编辑".into();
        assert_eq!(english, localized);
    }
}

//! Who may see or operate which app. Pure logic: no UI, no system calls.

mod forbidden;
mod gate;

pub use forbidden::is_forbidden;
pub use gate::{Access, ApprovalAsk, ApprovalChoice, Approver, Gate, Verdict};

/// An app as approval sees it: the same bundle id under another code signature
/// is another app.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AppIdentity {
    pub bundle_id: Option<String>,
    pub signing: String,
    /// Display only, never part of the identity.
    pub name: String,
}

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

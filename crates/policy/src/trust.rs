use std::{io, path::PathBuf};

use crate::AppIdentity;

/// Apps the user chose to always allow, kept in a user-level file.
pub struct TrustStore {
    path: PathBuf,
    apps: Vec<AppIdentity>,
}

impl TrustStore {
    /// Any problem reading the file means nothing is trusted.
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let apps = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self { path, apps }
    }

    pub fn is_trusted(&self, app: &AppIdentity) -> bool {
        self.apps.iter().any(|a| a.key() == app.key())
    }

    pub fn trust(&mut self, app: &AppIdentity) -> io::Result<()> {
        let mut apps = self.apps.clone();
        apps.retain(|a| a.key() != app.key());
        apps.push(app.clone());
        self.replace(apps)
    }

    pub fn revoke(&mut self, app: &AppIdentity) -> io::Result<()> {
        let mut apps = self.apps.clone();
        apps.retain(|a| a.key() != app.key());
        self.replace(apps)
    }

    pub fn entries(&self) -> Vec<AppIdentity> {
        self.apps.clone()
    }

    /// Writes first; memory changes only if the file did.
    fn replace(&mut self, apps: Vec<AppIdentity>) -> io::Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let tmp = self.path.with_extension("tmp");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(&apps)?)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &self.path)?;
        self.apps = apps;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ladder-trust-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn trust_is_keyed_by_bundle_id_and_signing() {
        let path = dir("key").join("trust.json");
        let _ = std::fs::remove_file(&path);
        let mut store = TrustStore::load(&path);
        store.trust(&app("com.a", "sig1")).unwrap();
        let reloaded = TrustStore::load(&path);
        assert!(reloaded.is_trusted(&app("com.a", "sig1")));
        assert!(!reloaded.is_trusted(&app("com.a", "sig2")));
        assert!(!reloaded.is_trusted(&app("com.b", "sig1")));
    }

    #[test]
    fn revoke_removes_the_app_on_disk() {
        let path = dir("revoke").join("trust.json");
        let _ = std::fs::remove_file(&path);
        let mut store = TrustStore::load(&path);
        store.trust(&app("com.a", "s")).unwrap();
        store.revoke(&app("com.a", "s")).unwrap();
        assert!(TrustStore::load(&path).entries().is_empty());
    }

    #[test]
    fn corrupt_or_unwritable_store_trusts_nothing() {
        let d = dir("bad");
        let corrupt = d.join("trust.json");
        std::fs::write(&corrupt, "{not json").unwrap();
        assert!(TrustStore::load(&corrupt).entries().is_empty());
        // The parent is a file, so nothing can be written under it.
        let mut store = TrustStore::load(corrupt.join("trust.json"));
        assert!(store.trust(&app("com.a", "s")).is_err());
        assert!(!store.is_trusted(&app("com.a", "s")));
    }
}

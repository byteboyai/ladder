use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::{AppIdentity, TrustStore, is_forbidden};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalChoice {
    ThisConnection,
    Always,
    Deny,
    /// Nobody answered: refused this time, asked again next time.
    NoAnswer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalAsk {
    pub app: AppIdentity,
    /// Self-reported by the caller, shown as a claim.
    pub claimed_client: String,
    pub claimed_cwd: Option<String>,
}

pub trait Approver: Send + Sync {
    fn ask(&self, ask: ApprovalAsk) -> impl Future<Output = ApprovalChoice> + Send;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allowed,
    Forbidden,
    Denied,
}

type Key = (Option<String>, String);

#[derive(Default)]
struct Connections {
    /// What this connection was told, until it goes away.
    answers: HashMap<(u64, Key), Verdict>,
    /// Ids are never reused, so a dropped one stays dropped.
    dropped: HashSet<u64>,
}

pub struct Gate<A: Approver> {
    trust: Mutex<TrustStore>,
    approver: A,
    connections: Mutex<Connections>,
    /// One question per app at a time.
    asking: Mutex<HashMap<Key, Arc<tokio::sync::Mutex<()>>>>,
}

impl<A: Approver> Gate<A> {
    pub fn new(trust: TrustStore, approver: A) -> Self {
        Self {
            trust: Mutex::new(trust),
            approver,
            connections: Mutex::default(),
            asking: Mutex::default(),
        }
    }

    /// The store, for listing and revoking.
    pub fn trust(&self) -> &Mutex<TrustStore> {
        &self.trust
    }

    pub async fn check(
        &self,
        conn: u64,
        app: &AppIdentity,
        client: &str,
        cwd: Option<&str>,
    ) -> Verdict {
        if is_forbidden(app) {
            return Verdict::Forbidden;
        }
        let lock = lock(&self.asking).entry(app.key()).or_default().clone();
        let _turn = lock.lock().await;
        if let Some(known) = self.known(conn, app) {
            return known;
        }
        let choice = self
            .approver
            .ask(ApprovalAsk {
                app: app.clone(),
                claimed_client: client.to_owned(),
                claimed_cwd: cwd.map(str::to_owned),
            })
            .await;
        let mut connections = self::lock(&self.connections);
        if connections.dropped.contains(&conn) {
            return Verdict::Denied;
        }
        let verdict = match choice {
            ApprovalChoice::Deny | ApprovalChoice::NoAnswer => Verdict::Denied,
            ApprovalChoice::ThisConnection => Verdict::Allowed,
            ApprovalChoice::Always => {
                // Failing to write leaves only this connection's grant below.
                if let Err(error) = self::lock(&self.trust).trust(app) {
                    eprintln!("ladder: could not save trust: {error}");
                }
                Verdict::Allowed
            }
        };
        // "Always" is answered from the store, so revoking it takes effect at once.
        let stored = choice == ApprovalChoice::Always && self::lock(&self.trust).is_trusted(app);
        if !stored && choice != ApprovalChoice::NoAnswer {
            connections.answers.insert((conn, app.key()), verdict);
        }
        verdict
    }

    fn known(&self, conn: u64, app: &AppIdentity) -> Option<Verdict> {
        let connections = lock(&self.connections);
        if connections.dropped.contains(&conn) {
            return Some(Verdict::Denied);
        }
        if lock(&self.trust).is_trusted(app) {
            return Some(Verdict::Allowed);
        }
        connections.answers.get(&(conn, app.key())).copied()
    }

    pub fn drop_connection(&self, conn: u64) {
        let mut connections = lock(&self.connections);
        connections.dropped.insert(conn);
        connections.answers.retain(|(c, _), _| *c != conn);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    /// Answers `choice`, after `open` gets a permit; counts how often it was asked.
    #[derive(Clone)]
    struct Fake {
        choice: ApprovalChoice,
        asked: Arc<AtomicUsize>,
        open: Arc<Semaphore>,
    }

    impl Fake {
        fn new(choice: ApprovalChoice) -> Self {
            Self {
                choice,
                asked: Arc::default(),
                open: Arc::new(Semaphore::new(1000)),
            }
        }
        fn held(choice: ApprovalChoice) -> Self {
            Self {
                open: Arc::new(Semaphore::new(0)),
                ..Self::new(choice)
            }
        }
        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }
    }

    impl Approver for Fake {
        async fn ask(&self, _ask: ApprovalAsk) -> ApprovalChoice {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.open.acquire().await.unwrap().forget();
            self.choice
        }
    }

    fn store(name: &str) -> (std::path::PathBuf, TrustStore) {
        let path =
            std::env::temp_dir().join(format!("ladder-gate-{}-{name}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (path.clone(), TrustStore::load(path))
    }

    #[tokio::test]
    async fn forbidden_app_never_asks() {
        let fake = Fake::new(ApprovalChoice::Always);
        let gate = Gate::new(store("forbidden").1, fake.clone());
        let verdict = gate
            .check(1, &app("com.apple.Terminal", "s"), "c", None)
            .await;
        assert_eq!(verdict, Verdict::Forbidden);
        assert_eq!(fake.asked(), 0);
    }

    #[tokio::test]
    async fn this_connection_grant_does_not_carry_over() {
        let fake = Fake::new(ApprovalChoice::ThisConnection);
        let gate = Gate::new(store("conn").1, fake.clone());
        let a = app("com.a", "s");
        assert_eq!(gate.check(1, &a, "c", None).await, Verdict::Allowed);
        assert_eq!(gate.check(1, &a, "c", None).await, Verdict::Allowed);
        assert_eq!(fake.asked(), 1);
        assert_eq!(gate.check(2, &a, "c", None).await, Verdict::Allowed);
        assert_eq!(fake.asked(), 2);
    }

    #[tokio::test]
    async fn deny_is_remembered_for_that_connection_only() {
        let fake = Fake::new(ApprovalChoice::Deny);
        let gate = Gate::new(store("deny").1, fake.clone());
        let a = app("com.a", "s");
        assert_eq!(gate.check(1, &a, "c", None).await, Verdict::Denied);
        assert_eq!(gate.check(1, &a, "c", None).await, Verdict::Denied);
        assert_eq!(fake.asked(), 1);
        assert_eq!(gate.check(2, &a, "c", None).await, Verdict::Denied);
        assert_eq!(fake.asked(), 2);
    }

    #[tokio::test]
    async fn an_unanswered_question_is_asked_again() {
        let fake = Fake::new(ApprovalChoice::NoAnswer);
        let gate = Gate::new(store("noanswer").1, fake.clone());
        let a = app("com.a", "s");
        assert_eq!(gate.check(1, &a, "c", None).await, Verdict::Denied);
        assert_eq!(gate.check(1, &a, "c", None).await, Verdict::Denied);
        assert_eq!(fake.asked(), 2);
    }

    #[tokio::test]
    async fn always_survives_reload_and_applies_to_any_client() {
        let (path, trust) = store("always");
        let a = app("com.a", "s");
        let gate = Gate::new(trust, Fake::new(ApprovalChoice::Always));
        assert_eq!(gate.check(1, &a, "one", None).await, Verdict::Allowed);
        let fake = Fake::new(ApprovalChoice::Deny);
        let gate = Gate::new(TrustStore::load(path), fake.clone());
        assert_eq!(gate.check(9, &a, "two", None).await, Verdict::Allowed);
        assert_eq!(fake.asked(), 0);
    }

    #[tokio::test]
    async fn always_degrades_to_this_connection_when_the_store_cannot_be_written() {
        let (path, _) = store("unwritable");
        std::fs::write(&path, "").unwrap();
        let fake = Fake::new(ApprovalChoice::Always);
        let gate = Gate::new(TrustStore::load(path.join("trust.json")), fake.clone());
        let a = app("com.a", "s");
        assert_eq!(gate.check(1, &a, "c", None).await, Verdict::Allowed);
        assert_eq!(gate.check(1, &a, "c", None).await, Verdict::Allowed);
        assert_eq!(fake.asked(), 1);
        assert_eq!(gate.check(2, &a, "c", None).await, Verdict::Allowed);
        assert_eq!(fake.asked(), 2);
    }

    #[tokio::test]
    async fn concurrent_checks_for_one_app_ask_once() {
        let fake = Fake::held(ApprovalChoice::ThisConnection);
        let gate = Arc::new(Gate::new(store("concurrent").1, fake.clone()));
        let spawn = || {
            let gate = gate.clone();
            tokio::spawn(async move { gate.check(1, &app("com.a", "s"), "c", None).await })
        };
        let (first, second) = (spawn(), spawn());
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        fake.open.add_permits(10);
        assert_eq!(first.await.unwrap(), Verdict::Allowed);
        assert_eq!(second.await.unwrap(), Verdict::Allowed);
        assert_eq!(fake.asked(), 1);
    }

    #[tokio::test]
    async fn dropped_connection_while_asking_records_nothing() {
        let fake = Fake::held(ApprovalChoice::Always);
        let gate = Arc::new(Gate::new(store("dropped").1, fake.clone()));
        let task = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.check(1, &app("com.a", "s"), "c", None).await })
        };
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        gate.drop_connection(1);
        fake.open.add_permits(1);
        assert_eq!(task.await.unwrap(), Verdict::Denied);
        assert!(gate.trust().lock().unwrap().entries().is_empty());
    }
}

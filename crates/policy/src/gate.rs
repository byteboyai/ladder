use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

use crate::{AppIdentity, is_forbidden};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalChoice {
    ThisConnection,
    Deny,
    /// Nobody answered: refused this time, asked again next time.
    NoAnswer,
}

/// What is being asked for. Operating includes viewing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    View,
    Operate,
}

/// The user's answers about one app on one connection; `None` is not asked yet.
#[derive(Debug, Clone, Copy, Default)]
struct Answers {
    view: Option<bool>,
    operate: Option<bool>,
}

impl Answers {
    fn verdict(self, access: Access) -> Option<Verdict> {
        let answer = match access {
            Access::View => self.view,
            // Whoever may not look may certainly not act.
            Access::Operate if self.view == Some(false) => self.view,
            Access::Operate => self.operate,
        };
        answer.map(|yes| match yes {
            true => Verdict::Allowed,
            false => Verdict::Denied,
        })
    }

    fn record(&mut self, access: Access, yes: bool) {
        match access {
            Access::View => self.view = Some(yes),
            Access::Operate => {
                self.operate = Some(yes);
                if yes {
                    self.view = Some(true);
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalAsk {
    pub access: Access,
    pub app: AppIdentity,
    /// Self-reported by the caller, shown as a claim.
    pub claimed_client: String,
    pub claimed_cwd: Option<String>,
    /// The hosted session the caller runs in, checked by the helper itself.
    pub host_alias: Option<String>,
}

/// Who is asking.
#[derive(Debug, Clone, Copy, Default)]
pub struct Requester<'a> {
    pub client: &'a str,
    pub cwd: Option<&'a str>,
    pub host_alias: Option<&'a str>,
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
    answers: HashMap<(u64, Key), Answers>,
    /// Ids are never reused, so a dropped one stays dropped.
    dropped: HashSet<u64>,
}

/// Grants live only as long as the connection: nothing is kept on disk, where
/// any process of this user could write itself one.
pub struct Gate<A: Approver> {
    approver: A,
    connections: Mutex<Connections>,
    /// One question per app at a time.
    asking: Mutex<HashMap<Key, Arc<tokio::sync::Mutex<()>>>>,
    /// Confirmation windows open right now.
    open: AtomicUsize,
}

/// Counts one open question, also when the caller gives up on it.
struct Open<'a>(&'a AtomicUsize);

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl<A: Approver> Gate<A> {
    pub fn new(approver: A) -> Self {
        Self {
            approver,
            connections: Mutex::default(),
            asking: Mutex::default(),
            open: AtomicUsize::new(0),
        }
    }

    pub async fn check(
        &self,
        conn: u64,
        access: Access,
        app: &AppIdentity,
        from: Requester<'_>,
    ) -> Verdict {
        if is_forbidden(app) {
            return Verdict::Forbidden;
        }
        let lock = lock(&self.asking).entry(app.key()).or_default().clone();
        let _turn = lock.lock().await;
        if let Some(known) = self.known(conn, access, app) {
            return known;
        }
        self.open.fetch_add(1, Ordering::SeqCst);
        let asking = Open(&self.open);
        let choice = self
            .approver
            .ask(ApprovalAsk {
                access,
                app: app.clone(),
                claimed_client: from.client.to_owned(),
                claimed_cwd: from.cwd.map(str::to_owned),
                host_alias: from.host_alias.map(str::to_owned),
            })
            .await;
        drop(asking);
        let mut connections = self::lock(&self.connections);
        if connections.dropped.contains(&conn) {
            return Verdict::Denied;
        }
        let allowed = choice == ApprovalChoice::ThisConnection;
        if choice != ApprovalChoice::NoAnswer {
            let key = (conn, app.key());
            let answers = connections.answers.entry(key).or_default();
            answers.record(access, allowed);
        }
        match allowed {
            true => Verdict::Allowed,
            false => Verdict::Denied,
        }
    }

    fn known(&self, conn: u64, access: Access, app: &AppIdentity) -> Option<Verdict> {
        let connections = lock(&self.connections);
        if connections.dropped.contains(&conn) {
            return Some(Verdict::Denied);
        }
        connections.answers.get(&(conn, app.key()))?.verdict(access)
    }

    /// Whether some connection still here may look at this app.
    pub fn is_visible(&self, app: &AppIdentity) -> bool {
        let key = app.key();
        !is_forbidden(app)
            && lock(&self.connections)
                .answers
                .iter()
                .any(|((_, held), answers)| *held == key && answers.view == Some(true))
    }

    pub fn is_asking(&self) -> bool {
        self.open.load(Ordering::SeqCst) > 0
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

    fn from(client: &str) -> Requester<'_> {
        Requester {
            client,
            ..Default::default()
        }
    }
    use crate::app;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    /// Answers `choice`, after `open` gets a permit; counts how often it was asked.
    #[derive(Clone)]
    struct Fake {
        choice: Arc<Mutex<ApprovalChoice>>,
        seen: Arc<Mutex<Vec<Access>>>,
        asked: Arc<AtomicUsize>,
        open: Arc<Semaphore>,
    }

    impl Fake {
        fn new(choice: ApprovalChoice) -> Self {
            Self {
                choice: Arc::new(Mutex::new(choice)),
                seen: Arc::default(),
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
        fn answer(&self, choice: ApprovalChoice) {
            *self.choice.lock().unwrap() = choice;
        }
        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }
    }

    impl Approver for Fake {
        async fn ask(&self, ask: ApprovalAsk) -> ApprovalChoice {
            self.seen.lock().unwrap().push(ask.access);
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.open.acquire().await.unwrap().forget();
            *self.choice.lock().unwrap()
        }
    }

    #[tokio::test]
    async fn forbidden_app_never_asks() {
        let fake = Fake::new(ApprovalChoice::ThisConnection);
        let gate = Gate::new(fake.clone());
        let verdict = gate
            .check(1, Access::View, &app("com.apple.Terminal", "s"), from("c"))
            .await;
        assert_eq!(verdict, Verdict::Forbidden);
        assert_eq!(fake.asked(), 0);
    }

    #[tokio::test]
    async fn this_connection_grant_does_not_carry_over() {
        let fake = Fake::new(ApprovalChoice::ThisConnection);
        let gate = Gate::new(fake.clone());
        let a = app("com.a", "s");
        assert_eq!(
            gate.check(1, Access::View, &a, from("c")).await,
            Verdict::Allowed
        );
        assert_eq!(
            gate.check(1, Access::View, &a, from("c")).await,
            Verdict::Allowed
        );
        assert_eq!(fake.asked(), 1);
        assert_eq!(
            gate.check(2, Access::View, &a, from("c")).await,
            Verdict::Allowed
        );
        assert_eq!(fake.asked(), 2);
    }

    #[tokio::test]
    async fn deny_is_remembered_for_that_connection_only() {
        let fake = Fake::new(ApprovalChoice::Deny);
        let gate = Gate::new(fake.clone());
        let a = app("com.a", "s");
        assert_eq!(
            gate.check(1, Access::View, &a, from("c")).await,
            Verdict::Denied
        );
        assert_eq!(
            gate.check(1, Access::View, &a, from("c")).await,
            Verdict::Denied
        );
        assert_eq!(fake.asked(), 1);
        assert_eq!(
            gate.check(2, Access::View, &a, from("c")).await,
            Verdict::Denied
        );
        assert_eq!(fake.asked(), 2);
    }

    #[tokio::test]
    async fn an_unanswered_question_is_asked_again() {
        let fake = Fake::new(ApprovalChoice::NoAnswer);
        let gate = Gate::new(fake.clone());
        let a = app("com.a", "s");
        assert_eq!(
            gate.check(1, Access::View, &a, from("c")).await,
            Verdict::Denied
        );
        assert_eq!(
            gate.check(1, Access::View, &a, from("c")).await,
            Verdict::Denied
        );
        assert_eq!(fake.asked(), 2);
    }

    #[tokio::test]
    async fn concurrent_checks_for_one_app_ask_once() {
        let fake = Fake::held(ApprovalChoice::ThisConnection);
        let gate = Arc::new(Gate::new(fake.clone()));
        let spawn = || {
            let gate = gate.clone();
            tokio::spawn(async move {
                gate.check(1, Access::View, &app("com.a", "s"), from("c"))
                    .await
            })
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
        let fake = Fake::held(ApprovalChoice::ThisConnection);
        let gate = Arc::new(Gate::new(fake.clone()));
        let task = {
            let gate = gate.clone();
            tokio::spawn(async move {
                gate.check(1, Access::View, &app("com.a", "s"), from("c"))
                    .await
            })
        };
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        gate.drop_connection(1);
        fake.open.add_permits(1);
        assert_eq!(task.await.unwrap(), Verdict::Denied);
        assert_eq!(
            gate.check(1, Access::View, &app("com.a", "s"), from("c"))
                .await,
            Verdict::Denied
        );
    }

    #[tokio::test]
    async fn visible_only_while_an_approving_connection_lives() {
        let fake = Fake::new(ApprovalChoice::ThisConnection);
        let gate = Gate::new(fake.clone());
        let editor = app("com.a", "s");
        assert!(!gate.is_visible(&editor));
        gate.check(1, Access::View, &editor, from("c")).await;
        assert!(gate.is_visible(&editor));
        assert!(!gate.is_visible(&app("com.a", "other-signature")));
        fake.answer(ApprovalChoice::Deny);
        gate.check(2, Access::View, &app("com.b", "s"), from("c"))
            .await;
        assert!(!gate.is_visible(&app("com.b", "s")));
        gate.drop_connection(1);
        assert!(!gate.is_visible(&editor));
    }

    #[tokio::test]
    async fn asking_while_the_question_is_open() {
        let fake = Fake::held(ApprovalChoice::ThisConnection);
        let gate = Arc::new(Gate::new(fake.clone()));
        assert!(!gate.is_asking());
        let question = tokio::spawn({
            let gate = gate.clone();
            async move {
                gate.check(1, Access::View, &app("com.a", "s"), from("c"))
                    .await
            }
        });
        while fake.asked() == 0 {
            tokio::task::yield_now().await;
        }
        assert!(gate.is_asking());
        fake.open.add_permits(1);
        question.await.unwrap();
        assert!(!gate.is_asking());
        // A caller that leaves takes its question with it.
        let left = tokio::spawn({
            let gate = gate.clone();
            async move {
                gate.check(2, Access::View, &app("com.a", "s"), from("c"))
                    .await
            }
        });
        while fake.asked() == 1 {
            tokio::task::yield_now().await;
        }
        left.abort();
        let _ = left.await;
        assert!(!gate.is_asking());
    }

    #[tokio::test]
    async fn view_grant_does_not_allow_operating() {
        let fake = Fake::new(ApprovalChoice::ThisConnection);
        let gate = Gate::new(fake.clone());
        let a = app("com.a", "s");
        assert_eq!(
            gate.check(1, Access::View, &a, from("c")).await,
            Verdict::Allowed
        );
        assert_eq!(
            gate.check(1, Access::Operate, &a, from("c")).await,
            Verdict::Allowed
        );
        assert_eq!(*fake.seen.lock().unwrap(), [Access::View, Access::Operate]);
    }

    #[tokio::test]
    async fn operate_grant_includes_viewing() {
        let fake = Fake::new(ApprovalChoice::ThisConnection);
        let gate = Gate::new(fake.clone());
        let a = app("com.a", "s");
        assert_eq!(
            gate.check(1, Access::Operate, &a, from("c")).await,
            Verdict::Allowed
        );
        assert_eq!(
            gate.check(1, Access::View, &a, from("c")).await,
            Verdict::Allowed
        );
        assert_eq!(fake.asked(), 1);
    }

    #[tokio::test]
    async fn denying_operate_keeps_the_view_grant() {
        let fake = Fake::new(ApprovalChoice::ThisConnection);
        let gate = Gate::new(fake.clone());
        let a = app("com.a", "s");
        assert_eq!(
            gate.check(1, Access::View, &a, from("c")).await,
            Verdict::Allowed
        );
        fake.answer(ApprovalChoice::Deny);
        assert_eq!(
            gate.check(1, Access::Operate, &a, from("c")).await,
            Verdict::Denied
        );
        assert_eq!(
            gate.check(1, Access::Operate, &a, from("c")).await,
            Verdict::Denied
        );
        assert_eq!(
            gate.check(1, Access::View, &a, from("c")).await,
            Verdict::Allowed
        );
        assert_eq!(fake.asked(), 2);
    }

    #[tokio::test]
    async fn denying_view_also_refuses_operating_without_asking() {
        let fake = Fake::new(ApprovalChoice::Deny);
        let gate = Gate::new(fake.clone());
        let a = app("com.a", "s");
        assert_eq!(
            gate.check(1, Access::View, &a, from("c")).await,
            Verdict::Denied
        );
        assert_eq!(
            gate.check(1, Access::Operate, &a, from("c")).await,
            Verdict::Denied
        );
        assert_eq!(fake.asked(), 1);
    }
}

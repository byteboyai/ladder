//! The daemon's connection handling.

use std::{
    os::unix::net::UnixStream as StdUnixStream,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use ladder_policy::{Approver, Gate};
use ladder_proto::{Decoder, ErrorCode, Message, PROTOCOL_VERSION, Reply, Request, Role, encode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream, unix::OwnedWriteHalf},
    sync::mpsc,
};

use crate::origin::{self, Hosted};
use crate::{
    journal,
    publish::{Capture, Feed},
    tools::{Caller, Desktop, Failure, Tools, failure},
    ui::{approval::claim, menu::MenuModel},
};

pub struct Helper<D, A: Approver> {
    tools: Tools<D, A>,
    /// The sessions a controller says it hosts.
    hosted: Hosted,
    /// Is the peer a host allowed to take the Controller role?
    is_controller: fn(&StdUnixStream) -> bool,
    stopped: AtomicBool,
    stop_marker: Option<PathBuf>,
    connections: AtomicU64,
    capture: Arc<dyn Capture>,
    quit: Box<dyn Fn() + Send + Sync>,
}

impl<D: Desktop, A: Approver + 'static> Helper<D, A> {
    pub fn new(
        desktop: D,
        gate: Gate<A>,
        is_controller: fn(&StdUnixStream) -> bool,
        capture: Arc<dyn Capture>,
    ) -> Self {
        Self {
            tools: Tools::new(desktop, gate),
            hosted: Hosted::new(origin::process),
            is_controller,
            stopped: AtomicBool::new(false),
            stop_marker: None,
            connections: AtomicU64::new(1),
            capture,
            quit: Box::new(|| {}),
        }
    }

    /// How to end the process when the host asks for a fresh one.
    pub fn quit_with(mut self, quit: impl Fn() + Send + Sync + 'static) -> Self {
        self.quit = Box::new(quit);
        self
    }
}

impl<D: Desktop, A: Approver + 'static> Helper<D, A> {
    #[cfg(test)]
    fn activity(&self) -> Arc<crate::activity::Log> {
        self.tools.activity.clone()
    }
}

impl<D: Desktop, A: Approver + 'static> MenuModel for Helper<D, A> {
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
    fn set_stopped(&self, stopped: bool) {
        self.stopped.store(stopped, Ordering::SeqCst);
        journal::record(if stopped { "stop all" } else { "resume" });
        let Some(marker) = &self.stop_marker else {
            return;
        };
        let saved = match stopped {
            true => std::fs::write(marker, b""),
            false => std::fs::remove_file(marker),
        };
        if let Err(error) = saved
            && error.kind() != std::io::ErrorKind::NotFound
        {
            journal::record(&format!("could not save the stop state: {error}"));
        }
    }
    fn permissions(&self) -> (bool, bool) {
        self.tools.desktop.permissions()
    }
}

impl<D: Desktop, A: Approver + 'static> Helper<D, A> {
    /// "Stop all" then outlives the process: quitting or killing the helper
    /// does not undo it. The stop is in force while `marker` exists.
    pub fn remember_stop_in(mut self, marker: PathBuf) -> Self {
        self.stopped = AtomicBool::new(marker.exists());
        self.stop_marker = Some(marker);
        self
    }
}

/// How often a subscribed controller's view is compared with what it was told.
const TICK: std::time::Duration =
    std::time::Duration::from_millis(if cfg!(test) { 20 } else { 500 });

/// No more requests are taken up from a host that has this much left to read.
const MAX_PENDING: usize = 16 * 1024 * 1024;

/// Between answering `quit` and doing it.
const QUIT_AFTER: std::time::Duration = std::time::Duration::from_millis(50);

struct Session {
    conn: u64,
    role: Role,
    client: String,
    cwd: Option<String>,
    /// The process on the other end.
    peer: Option<u32>,
}

pub async fn run<D: Desktop, A: Approver + 'static>(
    listener: UnixListener,
    helper: Arc<Helper<D, A>>,
) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(serve(stream, helper.clone()));
            }
            Err(error) => {
                journal::record(&format!("accept failed: {error}"));
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}

/// Whether a caller is still there, and whether it is in the middle of input.
#[derive(Default)]
struct Presence {
    gone: AtomicBool,
    input: tokio::sync::Mutex<()>,
}

/// Requests are read while the current one is handled, so a caller that goes
/// away cancels what it asked for, including a pending approval.
async fn serve<D: Desktop, A: Approver + 'static>(stream: UnixStream, helper: Arc<Helper<D, A>>) {
    // The peer is identified before anything it sends is looked at.
    let Ok(stream) = stream.into_std() else {
        return;
    };
    let trusted_host = (helper.is_controller)(&stream);
    let peer = origin::peer_pid(&stream);
    let Ok(stream) = UnixStream::from_std(stream) else {
        return;
    };
    let (mut read, write) = stream.into_split();
    let conn = helper.connections.fetch_add(1, Ordering::SeqCst);
    let (sender, requests) = mpsc::channel(16);
    let presence = Arc::new(Presence::default());
    let mut worker = tokio::spawn(handle(
        requests,
        write,
        helper.clone(),
        conn,
        trusted_host,
        peer,
        presence.clone(),
    ));
    let reader = async {
        let mut decoder = Decoder::new();
        let mut chunk = [0; 8192];
        loop {
            match decoder.next() {
                Ok(Some(Message::Request { id, body })) => {
                    // Never wait for room: a caller that floods and leaves
                    // must still be noticed, so an overfull queue ends it.
                    if sender.try_send((id, body)).is_err() {
                        return;
                    }
                }
                Ok(Some(Message::Reply { .. } | Message::Event { .. })) | Err(_) => return,
                Ok(None) => match read.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => decoder.push(&chunk[..n]),
                },
            }
        }
    };
    tokio::select! {
        () = reader => {
            presence.gone.store(true, Ordering::SeqCst);
            // Input under way is finished first: the window stays claimed and
            // the front app is handed back.
            let _input = presence.input.lock().await;
            worker.abort();
            // Gone for certain before its claims are released.
            let _ = (&mut worker).await;
        }
        _ = &mut worker => {}
    }
    helper.tools.drop_connection(conn);
    helper.hosted.drop_owner(conn);
    journal::record(&format!("conn={conn} closed"));
}

async fn handle<D: Desktop, A: Approver + 'static>(
    mut requests: mpsc::Receiver<(u64, Request)>,
    mut write: OwnedWriteHalf,
    helper: Arc<Helper<D, A>>,
    conn: u64,
    trusted_host: bool,
    peer: Option<u32>,
    presence: Arc<Presence>,
) {
    let mut session: Option<Session> = None;
    // Set once a controller has subscribed.
    let mut feed: Option<Feed> = None;
    // Written as the host takes it, so that a slow one never keeps `Stop` from
    // being read. While anything is waiting, no frames or ticks are taken up.
    let mut pending: Vec<u8> = Vec::new();
    let mut written = 0;
    let mut tick = tokio::time::interval(TICK);
    // Ticks missed while a slow host was being written to are not made up.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let mut out = Vec::new();
        let (mut close, mut quit, mut refresh) = (false, false, false);
        let idle = written == pending.len();
        tokio::select! {
            sent = write.write(&pending[written..]), if !idle => {
                let Ok(sent @ 1..) = sent else {
                    return;
                };
                written += sent;
                if written == pending.len() {
                    pending.clear();
                    written = 0;
                }
                continue;
            }
            received = requests.recv(), if pending.len() - written < MAX_PENDING => {
                let Some((id, request)) = received else {
                    return;
                };
                let reply = match (&session, request) {
                    (
                        None,
                        Request::Hello {
                            version,
                            role,
                            client_name,
                            cwd,
                        },
                    ) => {
                        if version != PROTOCOL_VERSION {
                            close = true;
                            error(failure(ErrorCode::Version))
                        } else if role == Role::Controller && !trusted_host {
                            journal::record(&format!("conn={conn} refused the controller role"));
                            close = true;
                            error(failure(ErrorCode::Forbidden))
                        } else {
                            journal::record(&format!(
                                "conn={conn} hello role={role:?} client={}",
                                claim(&client_name)
                            ));
                            session = Some(Session {
                                conn,
                                role,
                                client: client_name,
                                cwd,
                                peer,
                            });
                            Reply::Hello {
                                version: PROTOCOL_VERSION,
                                helper_version: env!("CARGO_PKG_VERSION").into(),
                            }
                        }
                    }
                    // Anything before a successful hello, or a second hello, ends it.
                    (None, _) | (Some(_), Request::Hello { .. }) => {
                        close = true;
                        error(failure(ErrorCode::Version))
                    }
                    (Some(session), request) if session.role == Role::Controller => match request {
                        Request::Subscribe => {
                            feed.get_or_insert_default();
                            refresh = true;
                            Reply::Ok
                        }
                        Request::Watch { window_id } => {
                            feed.get_or_insert_default().watch(Some(window_id));
                            refresh = true;
                            Reply::Ok
                        }
                        Request::Unwatch => {
                            if let Some(feed) = &mut feed {
                                feed.watch(None);
                            }
                            Reply::Ok
                        }
                        Request::Show { window_id } => show(&helper, window_id).await,
                        Request::Sessions { sessions } => {
                            helper.hosted.replace(session.conn, sessions);
                            Reply::Ok
                        }
                        Request::Quit => {
                            quit = true;
                            Reply::Ok
                        }
                        other => answer(&helper, session, &presence, other).await,
                    },
                    (Some(session), request) => {
                        answer(&helper, session, &presence, request).await
                    }
                };
                out.push(Message::Reply { id, body: reply });
            }
            _ = tick.tick(), if idle && feed.is_some() => refresh = true,
            alive = Feed::changed(&mut feed), if idle => {
                let newest = feed.as_mut().and_then(|f| f.newest(&helper.tools, alive));
                out.extend(newest.map(|body| Message::Event { body }));
            }
        }
        // After the reply, and before the next request is read, so that a
        // window asked for is being watched by then.
        if refresh && let Some(feed) = &mut feed {
            let stopped = helper.stopped.load(Ordering::SeqCst);
            let events = feed.tick(&helper.tools, &*helper.capture, stopped).await;
            out.extend(events.into_iter().map(|body| Message::Event { body }));
        }
        if quit {
            // On its own task, so that it outlives a host that leaves at once;
            // not in the middle of someone's input.
            let helper = helper.clone();
            tokio::spawn(async move {
                // Time for the reply to be written first.
                tokio::time::sleep(QUIT_AFTER).await;
                let _turn = helper.tools.turn.lock().await;
                (helper.quit)();
            });
        }
        for message in out {
            let Ok(frame) = encode(&message) else {
                return;
            };
            pending.extend_from_slice(&frame);
        }
        if close {
            let _ = write.write_all(&pending[written..]).await;
            return;
        }
    }
}

async fn show<D: Desktop, A: Approver + 'static>(helper: &Helper<D, A>, window_id: u32) -> Reply {
    match helper.tools.find(window_id).await {
        Ok(window) if helper.tools.gate.is_visible(&window.app) => {
            helper.tools.desktop.activate(window.pid, window_id);
            Reply::Ok
        }
        Ok(_) => error(failure(ErrorCode::NoSuchWindow)),
        Err(failed) => error(failed),
    }
}

async fn answer<D: Desktop, A: Approver + 'static>(
    helper: &Helper<D, A>,
    session: &Session,
    presence: &Presence,
    request: Request,
) -> Reply {
    match request {
        Request::Tool { name, args_json } => {
            // Asked each time: the host may register after the caller connects.
            let host_alias = session.peer.and_then(|pid| helper.hosted.alias_of(pid));
            let caller = Caller {
                host_alias: host_alias.as_deref(),
                conn: session.conn,
                client: &session.client,
                cwd: session.cwd.as_deref(),
                input: &presence.input,
                gone: &presence.gone,
            };
            let stopped = || helper.stopped.load(Ordering::SeqCst);
            let result = helper.tools.call(caller, &name, &args_json, stopped).await;
            let outcome = match &result {
                Ok(_) => "ok".into(),
                Err(failure) => format!("{:?}", failure.code),
            };
            journal::record(&format!(
                "conn={} {} -> {outcome}",
                session.conn,
                claim(&name)
            ));
            match result {
                Ok(output) => Reply::Tool(output),
                Err(failure) => error(failure),
            }
        }
        Request::PermissionStatus => {
            let (accessibility, screen_recording) = helper.tools.desktop.permissions();
            Reply::Permissions {
                accessibility,
                screen_recording,
            }
        }
        Request::Stop
        | Request::Resume
        | Request::Subscribe
        | Request::Watch { .. }
        | Request::Unwatch
        | Request::Show { .. }
        | Request::Quit
        | Request::Sessions { .. }
            if session.role != Role::Controller =>
        {
            error(failure(ErrorCode::Forbidden))
        }
        Request::Stop => {
            MenuModel::set_stopped(helper, true);
            Reply::Ok
        }
        Request::Resume => {
            MenuModel::set_stopped(helper, false);
            Reply::Ok
        }
        // Served in `handle`, which owns the feed.
        Request::Subscribe
        | Request::Watch { .. }
        | Request::Unwatch
        | Request::Show { .. }
        | Request::Quit
        | Request::Sessions { .. } => error(failure(ErrorCode::Internal)),
        Request::Hello { .. } => error(failure(ErrorCode::Version)),
    }
}

fn error(failure: Failure) -> Reply {
    Reply::Error {
        code: failure.code,
        message: failure.message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::{Action, Target};
    use crate::publish::{Capture, FrameSink, Latest};
    use crate::tools::{Observation, Outcome, Window};
    use ladder_policy::{AppIdentity, ApprovalAsk, ApprovalChoice};
    use ladder_proto::{Event, Frame, Image, NoFrames, ToolOutput};
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Clone)]
    struct FakeDesktop(
        Arc<Mutex<Vec<Window>>>,
        Arc<Mutex<Fault>>,
        Arc<Mutex<Hands>>,
    );

    /// What the fake was asked to do, and how it should behave.
    #[derive(Default)]
    struct Hands {
        done: Vec<Action>,
        secure: bool,
        secure_after_click: bool,
        closes_window: bool,
        opens_window: bool,
        resizes_window: bool,
        slow: bool,
        refuses: bool,
        launched: Vec<String>,
        secure_after_return: bool,
        /// Inputs that were finished and handed the screen back.
        settled: usize,
        activated: Vec<(i32, u32)>,
        /// How often the windows were listed.
        listed: usize,
        minimized: bool,
        /// The name LaunchServices gives differs from the running app's.
        renamed_on_disk: bool,
    }

    /// What goes wrong during a capture.
    #[derive(Clone, Copy, Default, PartialEq)]
    enum Fault {
        #[default]
        None,
        NoImage,
        RevokedDuringCapture,
        Revoked,
        Slow,
    }

    impl Desktop for FakeDesktop {
        async fn windows(&self) -> Result<Vec<Window>, ErrorCode> {
            self.2.lock().unwrap().listed += 1;
            Ok(self.0.lock().unwrap().clone())
        }
        async fn observe(
            &self,
            window: &Window,
            _session: &str,
            _max: u32,
        ) -> Result<Observation, ErrorCode> {
            let fault = *self.1.lock().unwrap();
            if fault == Fault::Slow {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            if fault == Fault::RevokedDuringCapture {
                *self.1.lock().unwrap() = Fault::Revoked;
            }
            if matches!(fault, Fault::NoImage | Fault::RevokedDuringCapture) {
                return Ok(observation(window, Vec::new()));
            }
            let image = Image {
                mime: "image/png".into(),
                base64: "AAAA".into(),
            };
            Ok(observation(window, vec![image]))
        }
        async fn perform(
            &self,
            window: &Window,
            _session: &str,
            action: &Action,
        ) -> Result<Outcome, ErrorCode> {
            let slow = self.2.lock().unwrap().slow;
            if slow {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            let mut hands = self.2.lock().unwrap();
            hands.done.push(action.clone());
            if hands.secure_after_click && matches!(action, Action::Click { .. }) {
                hands.secure = true;
            }
            if hands.secure_after_return && matches!(action, Action::Key { .. }) {
                hands.secure = true;
            }
            let mut windows = self.0.lock().unwrap();
            if hands.closes_window {
                windows.retain(|w| w.window_id != window.window_id);
            }
            if hands.resizes_window {
                for w in windows
                    .iter_mut()
                    .filter(|w| w.window_id == window.window_id)
                {
                    w.size = (80, 50);
                }
            }
            if hands.opens_window {
                let mut new = window.clone();
                new.window_id = 77;
                new.title = "Save dialog".into();
                windows.push(new);
            }
            Ok(match hands.refuses {
                true => Outcome::Refused("stale_element_token".into()),
                false => Outcome::Unverified,
            })
        }
        async fn installed(&self, bundle_id: &str) -> Option<AppIdentity> {
            let mut app = ["com.a", "com.apple.Terminal"]
                .contains(&bundle_id)
                .then(|| window(1, bundle_id).app)?;
            if self.2.lock().unwrap().renamed_on_disk {
                app.name = "Another Name".into();
            }
            Some(app)
        }
        async fn launch(&self, app: &AppIdentity) -> Result<(), ErrorCode> {
            let mut hands = self.2.lock().unwrap();
            hands.launched.extend(app.bundle_id.clone());
            Ok(())
        }
        async fn may_hold_password(&self, _window: &Window) -> bool {
            self.2.lock().unwrap().secure
        }
        async fn minimized(&self, _pid: i32, _window_id: u32) -> bool {
            self.2.lock().unwrap().minimized
        }
        fn activate(&self, pid: i32, window_id: u32) {
            self.2.lock().unwrap().activated.push((pid, window_id));
        }
        fn front(&self) -> Option<i32> {
            None
        }
        async fn settle(&self, _front: Option<i32>, _pid: i32) {
            self.2.lock().unwrap().settled += 1;
        }
        fn ready(&self) -> Result<(), ErrorCode> {
            // The grant looks fine until a capture has failed.
            static_ready(*self.1.lock().unwrap())
        }
        fn permissions(&self) -> (bool, bool) {
            (true, true)
        }
    }

    /// Rows 0 and 1 are the window's; 2 and 3 are the menu bar's.
    fn observation(window: &Window, images: Vec<Image>) -> Observation {
        Observation {
            tree: format!(
                "- [0] AXWindow \"{}\"\n  - [1] AXTextArea\n- [2] AXMenuBar\n  - [3] AXMenuBarItem \"Apple\"\n",
                window.title
            ),
            snapshot_id: "s0000002a".into(),
            width: 100,
            height: 50,
            truncated: false,
            images,
        }
    }

    fn static_ready(fault: Fault) -> Result<(), ErrorCode> {
        match fault {
            Fault::Revoked => Err(ErrorCode::PermissionMissing),
            _ => Ok(()),
        }
    }

    #[derive(Clone)]
    struct Answer(ApprovalChoice, Arc<AtomicUsize>);

    impl Approver for Answer {
        async fn ask(&self, _ask: ApprovalAsk) -> ApprovalChoice {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0
        }
    }

    fn window(window_id: u32, bundle_id: &str) -> Window {
        Window {
            window_id,
            pid: 1,
            app: AppIdentity {
                bundle_id: Some(bundle_id.into()),
                signing: "s".into(),
                name: bundle_id.into(),
            },
            title: format!("{bundle_id} window"),
            size: (100, 50),
        }
    }

    struct Daemon {
        path: std::path::PathBuf,
        windows: Arc<Mutex<Vec<Window>>>,
        asked: Arc<AtomicUsize>,
        menu: Arc<dyn MenuModel>,
        fault: Arc<Mutex<Fault>>,
        hands: Arc<Mutex<Hands>>,
        activity: Arc<crate::activity::Log>,
        camera: Camera,
        quits: Arc<AtomicUsize>,
    }

    /// A screen source the test feeds by hand.
    #[derive(Clone, Default)]
    struct Camera {
        sink: Arc<Mutex<Option<FrameSink>>>,
        dropped: Arc<AtomicUsize>,
        started: Arc<AtomicUsize>,
        /// The process the last source was asked for.
        owner: Arc<AtomicUsize>,
    }

    struct Rolling(Arc<AtomicUsize>);

    impl Drop for Rolling {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Capture for Camera {
        fn watch(
            &self,
            _window_id: u32,
            pid: i32,
            sink: FrameSink,
        ) -> Result<Box<dyn Send + Sync>, ErrorCode> {
            self.owner.store(pid as usize, Ordering::SeqCst);
            *self.sink.lock().unwrap() = Some(sink);
            self.started.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Rolling(self.dropped.clone())))
        }
    }

    impl Camera {
        fn show(&self, seq: u64) {
            self.show_sized(seq, 4);
        }

        fn show_sized(&self, seq: u64, bytes: usize) {
            let frame = Frame {
                window_id: 1,
                seq,
                width: 100,
                height: 50,
                jpeg_base64: "A".repeat(bytes),
            };
            if let Some(sink) = self.sink.lock().unwrap().as_ref() {
                let _ = sink.send(Some(Latest::Frame(frame)));
            }
        }
    }

    fn daemon(name: &str, choice: ApprovalChoice, controller: bool) -> Daemon {
        let base = std::env::temp_dir().join(format!("ls-{}-{name}", std::process::id()));
        let path = base.with_extension("sock");
        let _ = std::fs::remove_file(&path);
        let windows = Arc::new(Mutex::new(vec![
            window(1, "com.a"),
            window(2, "com.apple.Terminal"),
        ]));
        let asked = Arc::new(AtomicUsize::new(0));
        let fault = Arc::new(Mutex::new(Fault::None));
        let hands = Arc::new(Mutex::new(Hands::default()));
        let camera = Camera::default();
        let quits = Arc::new(AtomicUsize::new(0));
        let quit = quits.clone();
        let helper = Helper::new(
            FakeDesktop(windows.clone(), fault.clone(), hands.clone()),
            Gate::new(Answer(choice, asked.clone())),
            if controller { |_| true } else { |_| false },
            Arc::new(camera.clone()),
        )
        .quit_with(move || {
            quit.fetch_add(1, Ordering::SeqCst);
        });
        let listener = UnixListener::bind(&path).unwrap();
        let activity = helper.activity();
        let helper = Arc::new(helper);
        let menu = helper.clone();
        tokio::spawn(run(listener, helper));
        Daemon {
            path,
            windows,
            asked,
            menu,
            fault,
            hands,
            activity,
            camera,
            quits,
        }
    }

    struct Client {
        stream: UnixStream,
        decoder: Decoder,
        id: u64,
        /// Pushed while a reply was being waited for.
        events: std::collections::VecDeque<Event>,
    }

    impl Client {
        async fn message(&mut self) -> Message {
            loop {
                if let Some(message) = self.decoder.next().unwrap() {
                    return message;
                }
                let mut chunk = [0; 4096];
                let n = self.stream.read(&mut chunk).await.unwrap();
                assert!(n > 0, "daemon closed the connection");
                self.decoder.push(&chunk[..n]);
            }
        }

        /// The next pushed event that `wanted` accepts; others are dropped.
        async fn event(&mut self, wanted: impl Fn(&Event) -> bool) -> Event {
            let read = async {
                loop {
                    let event = match self.events.pop_front() {
                        Some(event) => event,
                        None => match self.message().await {
                            Message::Event { body } => body,
                            other => panic!("expected an event, got {other:?}"),
                        },
                    };
                    if wanted(&event) {
                        return event;
                    }
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(5), read)
                .await
                .expect("no such event")
        }
        async fn raw(daemon: &Daemon) -> Self {
            Self {
                stream: UnixStream::connect(&daemon.path).await.unwrap(),
                decoder: Decoder::new(),
                id: 0,
                events: Default::default(),
            }
        }

        async fn connect(daemon: &Daemon, role: Role) -> Self {
            let mut client = Self::raw(daemon).await;
            let reply = client.call(hello(role, PROTOCOL_VERSION)).await;
            assert!(matches!(reply, Reply::Hello { .. }), "{reply:?}");
            client
        }

        async fn call(&mut self, body: Request) -> Reply {
            self.id += 1;
            let frame = encode(&Message::Request { id: self.id, body }).unwrap();
            self.stream.write_all(&frame).await.unwrap();
            let read = async {
                loop {
                    match self.message().await {
                        Message::Event { body } => self.events.push_back(body),
                        Message::Reply { id, body } => {
                            assert_eq!(id, self.id);
                            return body;
                        }
                        other => panic!("unexpected {other:?}"),
                    }
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(5), read)
                .await
                .expect("no reply")
        }

        async fn tool(&mut self, name: &str, args: &str) -> Reply {
            self.call(Request::Tool {
                name: name.into(),
                args_json: args.into(),
            })
            .await
        }
    }

    fn hello(role: Role, version: u32) -> Request {
        Request::Hello {
            version,
            role,
            client_name: "test".into(),
            cwd: None,
        }
    }

    fn code(reply: Reply) -> ErrorCode {
        match reply {
            Reply::Error { code, .. } => code,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    fn output(reply: Reply) -> ToolOutput {
        match reply {
            Reply::Tool(output) => output,
            other => panic!("expected tool output, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_later_registration_names_an_agent_already_connected() {
        let d = daemon("hosted", ApprovalChoice::ThisConnection, true);
        let mut agent = Client::connect(&d, Role::Agent).await;
        let mut controller = Client::connect(&d, Role::Controller).await;
        assert_eq!(controller.call(Request::Subscribe).await, Reply::Ok);
        // This test process is on both ends, so it is the root to register.
        let sessions = vec![ladder_proto::HostedSession {
            root_pid: std::process::id(),
            root_started: crate::origin::process(std::process::id()).unwrap().started,
            alias: "claude · dozer".into(),
        }];
        let reply = controller.call(Request::Sessions { sessions }).await;
        assert_eq!(reply, Reply::Ok);
        output(agent.tool("computer_observe", r#"{"window_id":1}"#).await);
        let event = controller.event(|e| matches!(e, Event::Activity(_))).await;
        let Event::Activity(entry) = event else {
            unreachable!()
        };
        assert_eq!(entry.host_alias.as_deref(), Some("claude · dozer"));
    }

    #[tokio::test]
    async fn first_message_must_be_hello_with_matching_version() {
        let d = daemon("hello", ApprovalChoice::ThisConnection, false);
        let mut skipped = Client::raw(&d).await;
        assert_eq!(
            code(skipped.tool("computer_list_windows", "{}").await),
            ErrorCode::Version
        );
        let mut old = Client::raw(&d).await;
        let reply = old.call(hello(Role::Agent, PROTOCOL_VERSION + 1)).await;
        assert_eq!(code(reply), ErrorCode::Version);
    }

    #[tokio::test]
    async fn list_windows_omits_forbidden_apps() {
        let d = daemon("list", ApprovalChoice::ThisConnection, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        let text = output(client.tool("computer_list_windows", "{}").await).text;
        assert!(text.contains("com.a"), "{text}");
        assert!(!text.contains("Terminal"), "{text}");
        assert_eq!(d.asked.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn observe_without_approval_returns_no_image() {
        let d = daemon("deny", ApprovalChoice::Deny, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        let reply = client.tool("computer_observe", r#"{"window_id":1}"#).await;
        assert_eq!(code(reply), ErrorCode::Denied);
        let reply = client.tool("computer_observe", r#"{"window_id":2}"#).await;
        assert_eq!(code(reply), ErrorCode::Forbidden);
        let reply = client.tool("computer_observe", r#"{"window_id":99}"#).await;
        assert_eq!(code(reply), ErrorCode::NoSuchWindow);
    }

    #[tokio::test]
    async fn observe_rechecks_the_window_owner() {
        let d = daemon("owner", ApprovalChoice::ThisConnection, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        for _ in 0..2 {
            let out = output(client.tool("computer_observe", r#"{"window_id":1}"#).await);
            assert_eq!(out.images.len(), 1);
        }
        assert_eq!(d.asked.load(Ordering::SeqCst), 1);
        d.windows.lock().unwrap()[0] = window(1, "com.b");
        output(client.tool("computer_observe", r#"{"window_id":1}"#).await);
        assert_eq!(d.asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn stop_refuses_tools_until_resume() {
        let d = daemon("stop", ApprovalChoice::ThisConnection, true);
        let mut agent = Client::connect(&d, Role::Agent).await;
        let mut controller = Client::connect(&d, Role::Controller).await;
        assert_eq!(controller.call(Request::Stop).await, Reply::Ok);
        let reply = agent.tool("computer_list_windows", "{}").await;
        assert_eq!(code(reply), ErrorCode::Stopped);
        assert_eq!(controller.call(Request::Resume).await, Reply::Ok);
        output(agent.tool("computer_list_windows", "{}").await);
    }

    #[tokio::test]
    async fn controller_role_from_unverified_peer_is_refused() {
        let d = daemon("unverified", ApprovalChoice::ThisConnection, false);
        let mut client = Client::raw(&d).await;
        let reply = client.call(hello(Role::Controller, PROTOCOL_VERSION)).await;
        assert_eq!(code(reply), ErrorCode::Forbidden);
    }

    #[tokio::test]
    async fn failed_capture_is_an_error_that_says_why() {
        let d = daemon("noimage", ApprovalChoice::ThisConnection, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        *d.fault.lock().unwrap() = Fault::NoImage;
        let reply = client.tool("computer_observe", r#"{"window_id":1}"#).await;
        assert_eq!(code(reply), ErrorCode::Driver);
    }

    #[tokio::test]
    async fn permission_revoked_during_capture_is_reported_as_missing() {
        let d = daemon("revoked", ApprovalChoice::ThisConnection, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        *d.fault.lock().unwrap() = Fault::RevokedDuringCapture;
        let reply = client.tool("computer_observe", r#"{"window_id":1}"#).await;
        assert_eq!(code(reply), ErrorCode::PermissionMissing);
    }

    #[tokio::test]
    async fn stop_pressed_during_capture_withholds_the_screenshot() {
        let d = daemon("midstop", ApprovalChoice::ThisConnection, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        *d.fault.lock().unwrap() = Fault::Slow;
        let menu = d.menu.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            menu.set_stopped(true);
        });
        let reply = client.tool("computer_observe", r#"{"window_id":1}"#).await;
        assert_eq!(code(reply), ErrorCode::Stopped);
    }

    #[tokio::test]
    async fn flooding_and_disconnecting_still_cancels_the_question() {
        struct Held(Arc<AtomicUsize>);
        struct OnDrop(Arc<AtomicUsize>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        impl Approver for Held {
            async fn ask(&self, _ask: ApprovalAsk) -> ApprovalChoice {
                let _closed = OnDrop(self.0.clone());
                std::future::pending().await
            }
        }
        let base = std::env::temp_dir().join(format!("ls-{}-flood", std::process::id()));
        let path = base.with_extension("sock");
        let _ = std::fs::remove_file(&path);
        let closed = Arc::new(AtomicUsize::new(0));
        let helper = Helper::new(
            FakeDesktop(
                Arc::new(Mutex::new(vec![window(1, "com.a")])),
                Arc::default(),
                Arc::default(),
            ),
            Gate::new(Held(closed.clone())),
            |_| false,
            Arc::new(Camera::default()),
        );
        tokio::spawn(run(UnixListener::bind(&path).unwrap(), Arc::new(helper)));
        let mut stream = UnixStream::connect(&path).await.unwrap();
        let mut bytes = encode(&Message::Request {
            id: 1,
            body: hello(Role::Agent, PROTOCOL_VERSION),
        })
        .unwrap();
        let mut flood = Vec::new();
        for id in 2..60 {
            let body = Request::Tool {
                name: "computer_observe".into(),
                args_json: r#"{"window_id":1}"#.into(),
            };
            let frame = encode(&Message::Request { id, body }).unwrap();
            match id {
                2 => bytes.extend(frame),
                _ => flood.extend(frame),
            }
        }
        stream.write_all(&bytes).await.unwrap();
        // Let the question open before burying it.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let _ = stream.write_all(&flood).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(stream);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            closed.load(Ordering::SeqCst),
            1,
            "the question is still open"
        );
    }

    #[tokio::test]
    async fn stop_survives_a_restart() {
        let file = std::env::temp_dir().join(format!("ls-{}-stopmark", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let start = || {
            Helper::new(
                FakeDesktop(Arc::default(), Arc::default(), Arc::default()),
                Gate::new(Answer(ApprovalChoice::Deny, Arc::default())),
                |_| false,
                Arc::new(Camera::default()),
            )
            .remember_stop_in(file.clone())
        };
        assert!(!start().stopped());
        start().set_stopped(true);
        assert!(start().stopped());
        start().set_stopped(false);
        assert!(!start().stopped());
    }

    #[tokio::test]
    async fn observe_hides_the_menu_bar_from_the_agent() {
        let d = daemon("menus", ApprovalChoice::ThisConnection, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        let text = match client.tool("computer_observe", r#"{"window_id":1}"#).await {
            Reply::Tool(output) => output.text,
            other => panic!("{other:?}"),
        };
        assert!(
            !text.contains("AXMenu") && !text.contains("Apple"),
            "{text}"
        );
        for part in ["AXTextArea", "s0000002a:", "size=100x50", "window_id=1"] {
            assert!(text.contains(part), "{part} missing: {text}");
        }
    }

    #[tokio::test]
    async fn events_are_logged_without_window_contents() {
        let file = std::env::temp_dir().join(format!("ls-{}-events.log", std::process::id()));
        let _ = std::fs::remove_file(&file);
        crate::journal::init(file.clone());
        let d = daemon("events", ApprovalChoice::Deny, false);
        let mut client = Client::raw(&d).await;
        client
            .call(Request::Hello {
                version: PROTOCOL_VERSION,
                role: Role::Agent,
                client_name: "log-test-client".into(),
                cwd: None,
            })
            .await;
        client.tool("computer_observe", r#"{"window_id":1}"#).await;
        d.menu.set_stopped(true);
        let text = std::fs::read_to_string(&file).unwrap();
        for part in [
            "client=log-test-client",
            "app=com.a",
            "verdict=Denied",
            "computer_observe -> Denied",
            "stop all",
        ] {
            assert!(text.contains(part), "{part} missing:\n{text}");
        }
        assert!(!text.contains("com.a window"), "a window title was logged");
    }

    #[tokio::test]
    async fn agent_role_cannot_stop_or_resume() {
        let d = daemon("agentstop", ApprovalChoice::ThisConnection, true);
        let mut client = Client::connect(&d, Role::Agent).await;
        assert_eq!(code(client.call(Request::Stop).await), ErrorCode::Forbidden);
        assert_eq!(
            code(client.call(Request::Resume).await),
            ErrorCode::Forbidden
        );
        output(client.tool("computer_list_windows", "{}").await);
    }

    #[tokio::test]
    async fn the_log_records_calls_without_what_was_typed() {
        let d = daemon("log", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        client
            .tool("computer_type", r#"{"window_id":1,"text":"secret-words"}"#)
            .await;
        client.tool("computer_observe", r#"{"window_id":2}"#).await;
        client.tool("computer_list_windows", "{}").await;
        let entries = d.activity.since(0);
        assert!(!format!("{entries:?}").contains("secret-words"));
        let said: Vec<_> = entries
            .iter()
            .map(|e| (e.tool.as_str(), e.outcome.as_str(), e.window_id))
            .collect();
        assert_eq!(
            said,
            [
                ("computer_observe", "ok", Some(1)),
                ("computer_type", "unverified", Some(1)),
                ("computer_observe", "Forbidden", Some(2)),
            ]
        );
        assert_eq!(entries[0].client, "test");
    }

    #[tokio::test]
    async fn a_click_by_position_records_where() {
        let d = daemon("log-where", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        // The screenshot is 100 by 50.
        client
            .tool("computer_click", r#"{"window_id":1,"x":50,"y":10}"#)
            .await;
        client
            .tool(
                "computer_click",
                r#"{"window_id":1,"element":"s0000002a:1"}"#,
            )
            .await;
        let entries = d.activity.since(1);
        assert_eq!(entries[0].at_permille, Some((500, 200)));
        assert_eq!(entries[1].at_permille, None);
    }

    /// A controller that is subscribed, and an agent that was let into window 1.
    async fn watching(name: &str) -> (Daemon, Client, Client) {
        let d = daemon(name, ApprovalChoice::ThisConnection, true);
        let agent = looked(&d).await;
        let mut host = Client::connect(&d, Role::Controller).await;
        assert_eq!(host.call(Request::Subscribe).await, Reply::Ok);
        (d, host, agent)
    }

    fn is_frame(event: &Event) -> bool {
        matches!(event, Event::Frame(_))
    }

    fn is_no_frames(event: &Event) -> bool {
        matches!(event, Event::NoFrames { .. })
    }

    async fn watch(host: &mut Client, window_id: u32) {
        let reply = host.call(Request::Watch { window_id }).await;
        assert_eq!(reply, Reply::Ok);
    }

    #[tokio::test]
    async fn an_agent_cannot_subscribe_watch_show_or_quit() {
        let d = daemon("agent-host", ApprovalChoice::ThisConnection, true);
        let mut agent = Client::connect(&d, Role::Agent).await;
        for request in [
            Request::Subscribe,
            Request::Watch { window_id: 1 },
            Request::Unwatch,
            Request::Show { window_id: 1 },
            Request::Quit,
            Request::Sessions {
                sessions: Vec::new(),
            },
        ] {
            assert_eq!(code(agent.call(request).await), ErrorCode::Forbidden);
        }
        assert_eq!(d.quits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn subscribing_sends_status_windows_and_past_activity() {
        let (_d, mut host, _agent) = watching("subscribe").await;
        let status = host.event(|e| matches!(e, Event::Status(_))).await;
        assert!(matches!(status, Event::Status(s) if !s.stopped && !s.asking));
        let Event::Windows(windows) = host.event(|e| matches!(e, Event::Windows(_))).await else {
            unreachable!()
        };
        // Only the approved app's window, not the terminal's.
        assert_eq!(windows.iter().map(|w| w.window_id).collect::<Vec<_>>(), [1]);
        let past = host.event(|e| matches!(e, Event::Activity(_))).await;
        assert!(matches!(past, Event::Activity(a) if a.tool == "computer_observe"));
    }

    #[tokio::test]
    async fn the_source_is_asked_for_the_owner_of_the_window() {
        let (d, mut host, _agent) = watching("owner").await;
        watch(&mut host, 1).await;
        assert_eq!(d.camera.owner.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_unapproved_window_cannot_be_watched() {
        let (d, mut host, _agent) = watching("unapproved").await;
        watch(&mut host, 2).await;
        let said = host.event(is_no_frames).await;
        assert_eq!(
            said,
            Event::NoFrames {
                window_id: 2,
                reason: NoFrames::NotApproved
            }
        );
        assert!(d.camera.sink.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn frames_stop_when_the_approving_agent_leaves() {
        let (d, mut host, agent) = watching("leaves").await;
        watch(&mut host, 1).await;
        d.camera.show(1);
        host.event(is_frame).await;
        drop(agent);
        let said = host.event(is_no_frames).await;
        assert!(matches!(
            said,
            Event::NoFrames {
                reason: NoFrames::NotApproved,
                ..
            }
        ));
        assert_eq!(d.camera.dropped.load(Ordering::SeqCst), 1);
        d.camera.show(2);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        d.menu.set_stopped(true);
        // Whatever comes next is not a frame.
        let next = host.event(|_| true).await;
        assert!(!is_frame(&next), "{next:?}");
    }

    #[tokio::test]
    async fn a_reused_window_id_of_another_app_is_gone() {
        let (d, mut host, _agent) = watching("reused").await;
        watch(&mut host, 1).await;
        d.windows.lock().unwrap()[0] = window(1, "com.other");
        let said = host.event(is_no_frames).await;
        assert!(matches!(
            said,
            Event::NoFrames {
                reason: NoFrames::Gone,
                ..
            }
        ));
        assert_eq!(d.camera.dropped.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_source_that_gives_up_says_why() {
        let (d, mut host, _agent) = watching("gives-up").await;
        watch(&mut host, 1).await;
        let sink = d.camera.sink.lock().unwrap().take().unwrap();
        sink.send(Some(Latest::None(NoFrames::Gone))).unwrap();
        drop(sink);
        let said = host.event(is_no_frames).await;
        assert!(
            matches!(
                said,
                Event::NoFrames {
                    reason: NoFrames::Gone,
                    ..
                }
            ),
            "{said:?}"
        );
    }

    #[tokio::test]
    async fn a_slow_controller_gets_only_the_newest_frame() {
        let (d, mut host, _agent) = watching("slow-host").await;
        watch(&mut host, 1).await;
        for seq in 1..=100 {
            d.camera.show(seq);
        }
        let first = host.event(is_frame).await;
        assert!(
            matches!(&first, Event::Frame(f) if f.seq == 100),
            "{first:?}"
        );
    }

    /// The stream of a window that closes often errors before the window list
    /// has been looked at again.
    #[tokio::test]
    async fn a_closed_window_whose_source_failed_first_is_gone() {
        let (d, mut host, _agent) = watching("closed-fails").await;
        watch(&mut host, 1).await;
        let sink = d.camera.sink.lock().unwrap().take().unwrap();
        d.windows.lock().unwrap().remove(0);
        sink.send(Some(Latest::None(NoFrames::Failed))).unwrap();
        let said = host.event(is_no_frames).await;
        assert_eq!(
            said,
            Event::NoFrames {
                window_id: 1,
                reason: NoFrames::Gone
            }
        );
    }

    #[tokio::test]
    async fn a_source_that_fails_for_an_open_window_still_says_failed() {
        let (d, mut host, _agent) = watching("open-fails").await;
        watch(&mut host, 1).await;
        drop(d.camera.sink.lock().unwrap().take().unwrap());
        let said = host.event(is_no_frames).await;
        assert_eq!(
            said,
            Event::NoFrames {
                window_id: 1,
                reason: NoFrames::Failed
            }
        );
        assert_eq!(d.camera.started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stop_is_heard_while_a_frame_waits_to_be_read() {
        let (d, mut host, mut agent) = watching("stop-behind").await;
        watch(&mut host, 1).await;
        // Far more than a socket holds, and the host reads none of it.
        d.camera.show_sized(1, 4 * 1024 * 1024);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let frame = encode(&Message::Request {
            id: 99,
            body: Request::Stop,
        })
        .unwrap();
        host.stream.write_all(&frame).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let refused = agent.tool("computer_click", CLICK).await;
        assert_eq!(code(refused), ErrorCode::Stopped);
    }

    #[tokio::test]
    async fn titles_are_cleaned_before_the_host_sees_them() {
        let (d, mut host, _agent) = watching("titles").await;
        d.windows.lock().unwrap()[0].title = "a\nb\u{202e}c".into();
        let cleaned = host
            .event(|e| matches!(e, Event::Windows(w) if w.iter().any(|w| w.title == "abc")))
            .await;
        assert!(matches!(cleaned, Event::Windows(_)));
    }

    #[tokio::test]
    async fn stop_keeps_frames_but_refuses_actions() {
        let (d, mut host, mut agent) = watching("stopped-watch").await;
        watch(&mut host, 1).await;
        assert_eq!(host.call(Request::Stop).await, Reply::Ok);
        d.camera.show(7);
        host.event(is_frame).await;
        let refused = agent.tool("computer_click", CLICK).await;
        assert_eq!(code(refused), ErrorCode::Stopped);
    }

    #[tokio::test]
    async fn show_activates_only_an_approved_app() {
        let (d, mut host, _agent) = watching("show").await;
        assert_eq!(host.call(Request::Show { window_id: 1 }).await, Reply::Ok);
        let refused = host.call(Request::Show { window_id: 2 }).await;
        assert_eq!(code(refused), ErrorCode::NoSuchWindow);
        assert_eq!(d.hands.lock().unwrap().activated, [(1, 1)]);
    }

    #[tokio::test]
    async fn leaving_controller_drops_the_capture() {
        let (d, mut host, _agent) = watching("host-leaves").await;
        watch(&mut host, 1).await;
        drop(host);
        for _ in 0..100 {
            if d.camera.dropped.load(Ordering::SeqCst) == 1 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the capture was kept");
    }

    #[tokio::test]
    async fn quit_replies_before_exiting() {
        let d = daemon("quit", ApprovalChoice::ThisConnection, true);
        let mut host = Client::connect(&d, Role::Controller).await;
        assert_eq!(host.call(Request::Quit).await, Reply::Ok);
        for _ in 0..100 {
            if d.quits.load(Ordering::SeqCst) == 1 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("did not quit");
    }

    /// Waits for something the daemon does on its own.
    async fn until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("never {what}");
    }

    /// An agent in the middle of a click, which holds the desktop for a while.
    async fn clicking(d: &Daemon, mut agent: Client) -> tokio::task::JoinHandle<Reply> {
        d.hands.lock().unwrap().slow = true;
        let click = tokio::spawn(async move { agent.tool("computer_click", CLICK).await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        click
    }

    #[tokio::test]
    async fn a_stalled_host_is_not_followed_by_a_burst_of_listings() {
        let (d, mut host, _agent) = watching("burst").await;
        watch(&mut host, 1).await;
        // Far more than the socket holds, so the write waits for the host.
        d.camera.show_sized(1, 4 * 1024 * 1024);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let before = d.hands.lock().unwrap().listed;
        host.event(is_frame).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let listed = d.hands.lock().unwrap().listed - before;
        assert!(listed < 20, "{listed} listings after the stall");
    }

    #[tokio::test]
    async fn a_resized_window_is_captured_again() {
        let (d, mut host, _agent) = watching("resized").await;
        watch(&mut host, 1).await;
        d.windows.lock().unwrap()[0].size = (60, 90);
        until("restarted", || d.camera.started.load(Ordering::SeqCst) == 2).await;
        assert_eq!(d.camera.dropped.load(Ordering::SeqCst), 1);
        d.camera.show(1);
        host.event(is_frame).await;
    }

    #[tokio::test]
    async fn a_minimized_window_says_so_and_comes_back() {
        let (d, mut host, _agent) = watching("minimized").await;
        watch(&mut host, 1).await;
        d.hands.lock().unwrap().minimized = true;
        let said = host.event(is_no_frames).await;
        assert_eq!(
            said,
            Event::NoFrames {
                window_id: 1,
                reason: NoFrames::Minimized
            }
        );
        assert_eq!(d.camera.dropped.load(Ordering::SeqCst), 1);
        d.hands.lock().unwrap().minimized = false;
        until("restarted", || d.camera.started.load(Ordering::SeqCst) == 2).await;
        d.camera.show(1);
        host.event(is_frame).await;
    }

    #[tokio::test]
    async fn a_window_watched_while_minimized_says_so() {
        let (d, mut host, _agent) = watching("watched-minimized").await;
        d.hands.lock().unwrap().minimized = true;
        watch(&mut host, 1).await;
        let said = host.event(is_no_frames).await;
        assert!(matches!(
            said,
            Event::NoFrames {
                reason: NoFrames::Minimized,
                ..
            }
        ));
        assert_eq!(d.camera.started.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn watching_during_a_long_action_starts_at_once() {
        let (d, mut host, agent) = watching("busy").await;
        let click = clicking(&d, agent).await;
        watch(&mut host, 1).await;
        assert_eq!(d.camera.started.load(Ordering::SeqCst), 1);
        click.await.unwrap();
    }

    #[tokio::test]
    async fn quit_is_not_lost_when_the_host_leaves_first() {
        let (d, mut host, agent) = watching("quit-leave").await;
        let click = clicking(&d, agent).await;
        assert_eq!(host.call(Request::Quit).await, Reply::Ok);
        drop(host);
        until("quit", || d.quits.load(Ordering::SeqCst) == 1).await;
        click.await.unwrap();
    }

    async fn looked(d: &Daemon) -> Client {
        let mut client = Client::connect(d, Role::Agent).await;
        output(client.tool("computer_observe", r#"{"window_id":1}"#).await);
        client
    }

    const CLICK: &str = r#"{"window_id":1,"x":5,"y":5}"#;
    const TYPE: &str = r#"{"window_id":1,"text":"hunter2"}"#;

    fn done(d: &Daemon) -> Vec<Action> {
        d.hands.lock().unwrap().done.clone()
    }

    #[tokio::test]
    async fn acting_needs_a_prior_observe() {
        let d = daemon("blind", ApprovalChoice::ThisConnection, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        let reply = client.tool("computer_click", CLICK).await;
        assert_eq!(code(reply), ErrorCode::NotObserved);
        assert_eq!(done(&d), []);
        assert_eq!(d.asked.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn point_outside_the_screenshot_never_reaches_the_driver() {
        let d = daemon("bounds", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        for (tool, args) in [
            ("computer_click", r#"{"window_id":1,"x":100,"y":5}"#),
            ("computer_click", r#"{"window_id":1,"x":5,"y":50}"#),
            (
                "computer_drag",
                r#"{"window_id":1,"from_x":5,"from_y":5,"to_x":500,"to_y":5}"#,
            ),
        ] {
            assert_eq!(code(client.tool(tool, args).await), ErrorCode::OutOfBounds);
        }
        assert_eq!(done(&d), []);
    }

    #[tokio::test]
    async fn element_row_not_shown_to_the_agent_is_refused() {
        let d = daemon("menurow", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        // Row 3 is in the menu bar.
        let args = r#"{"window_id":1,"element":"s0000002a:3"}"#;
        let reply = client.tool("computer_click", args).await;
        assert_eq!(code(reply), ErrorCode::NotObserved);
        assert_eq!(done(&d), []);
    }

    #[tokio::test]
    async fn typing_and_keys_are_refused_on_a_secure_field() {
        let d = daemon("secure", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        d.hands.lock().unwrap().secure = true;
        let reply = client.tool("computer_type", TYPE).await;
        assert_eq!(code(reply), ErrorCode::SecureField);
        let key = r#"{"window_id":1,"key":"a"}"#;
        let reply = client.tool("computer_press_key", key).await;
        assert_eq!(code(reply), ErrorCode::SecureField);
        assert_eq!(done(&d), []);
    }

    #[tokio::test]
    async fn secure_focus_after_the_click_still_blocks_typing() {
        let d = daemon("secure-click", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        d.hands.lock().unwrap().secure_after_click = true;
        let args = r#"{"window_id":1,"element":"s0000002a:1","text":"hunter2"}"#;
        let reply = client.tool("computer_type", args).await;
        assert_eq!(code(reply), ErrorCode::SecureField);
        assert!(
            matches!(done(&d)[..], [Action::Click { .. }]),
            "{:?}",
            done(&d)
        );
    }

    #[tokio::test]
    async fn typing_at_a_target_clicks_it_then_types_into_the_focus() {
        let d = daemon("click-type", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        let args = r#"{"window_id":1,"x":5,"y":5,"text":"hi"}"#;
        output(client.tool("computer_type", args).await);
        match &done(&d)[..] {
            [
                Action::Click {
                    target: Target::Point { x: 5, y: 5 },
                    ..
                },
                Action::Type { target: None, text },
            ] => assert_eq!(text, "hi"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn second_connection_gets_window_busy_until_the_first_leaves() {
        let d = daemon("busy", ApprovalChoice::ThisConnection, false);
        let mut first = looked(&d).await;
        let mut second = looked(&d).await;
        output(first.tool("computer_click", CLICK).await);
        let reply = second.tool("computer_click", CLICK).await;
        assert_eq!(code(reply), ErrorCode::WindowBusy);
        drop(first);
        for _ in 0..100 {
            if let Reply::Tool(_) = second.tool("computer_click", CLICK).await {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the window was never released");
    }

    #[tokio::test]
    async fn result_carries_outcome_and_a_new_screenshot() {
        let d = daemon("result", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        let out = output(client.tool("computer_click", CLICK).await);
        assert!(
            out.text.starts_with("outcome: unverified\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("s0000002a:"));
        assert_eq!(out.images.len(), 1);
        assert!(!out.is_error);
        // Once to view, once to operate.
        assert_eq!(d.asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_refusal_is_an_error_with_a_fresh_screenshot_and_stops_there() {
        let d = daemon("refused", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        d.hands.lock().unwrap().refuses = true;
        let args = r#"{"window_id":1,"x":5,"y":5,"text":"hi"}"#;
        let out = output(client.tool("computer_type", args).await);
        assert!(out.is_error);
        assert!(
            out.text
                .starts_with("outcome: refused\nreason: stale_element_token\n"),
            "{}",
            out.text
        );
        assert_eq!(out.images.len(), 1);
        // The click was refused, so nothing was typed.
        assert!(
            matches!(done(&d)[..], [Action::Click { .. }]),
            "{:?}",
            done(&d)
        );
    }

    #[tokio::test]
    async fn a_refusal_that_opened_a_window_is_only_unverified() {
        // Pressing a button that opens a modal dialog comes back as failed.
        let d = daemon("refused-opened", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        d.hands.lock().unwrap().refuses = true;
        d.hands.lock().unwrap().opens_window = true;
        let out = output(client.tool("computer_click", CLICK).await);
        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text.starts_with("outcome: unverified\n"),
            "{}",
            out.text
        );
        assert_eq!(d.hands.lock().unwrap().settled, 1);
    }

    #[tokio::test]
    async fn closed_window_returns_outcome_without_screenshot() {
        let d = daemon("closed", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        d.hands.lock().unwrap().closes_window = true;
        let out = output(client.tool("computer_click", CLICK).await);
        assert!(out.text.contains("window is gone"), "{}", out.text);
        assert!(out.images.is_empty());
    }

    #[tokio::test]
    async fn a_refusal_that_took_the_window_away_is_only_unverified() {
        let d = daemon("refused-closed", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        d.hands.lock().unwrap().refuses = true;
        d.hands.lock().unwrap().closes_window = true;
        let out = output(client.tool("computer_click", CLICK).await);
        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text.starts_with("outcome: unverified\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("window is gone"), "{}", out.text);
    }

    #[tokio::test]
    async fn new_windows_of_the_app_are_listed_in_the_result() {
        let d = daemon("dialog", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        d.hands.lock().unwrap().opens_window = true;
        let out = output(client.tool("computer_click", CLICK).await);
        assert!(
            out.text.contains("77") && out.text.contains("Save dialog"),
            "{}",
            out.text
        );
    }

    #[tokio::test]
    async fn stop_before_or_during_an_action_is_honoured() {
        let d = daemon("stop-act", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        d.menu.set_stopped(true);
        let reply = client.tool("computer_click", CLICK).await;
        assert_eq!(code(reply), ErrorCode::Stopped);
        assert_eq!(done(&d), []);
        d.menu.set_stopped(false);
        d.hands.lock().unwrap().slow = true;
        let menu = d.menu.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            menu.set_stopped(true);
        });
        let reply = client.tool("computer_click", CLICK).await;
        assert_eq!(code(reply), ErrorCode::Stopped);
    }

    #[tokio::test]
    async fn typed_text_is_not_logged() {
        let file = std::env::temp_dir().join(format!("ls-{}-events.log", std::process::id()));
        crate::journal::init(file.clone());
        let d = daemon("quiet", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        output(client.tool("computer_type", TYPE).await);
        // Which file the process logs to was decided by whoever came first.
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        assert!(!text.contains("hunter2"), "{text}");
    }

    const OPEN: &str = r#"{"bundle_id":"com.a"}"#;

    fn launched(d: &Daemon) -> Vec<String> {
        d.hands.lock().unwrap().launched.clone()
    }

    #[tokio::test]
    async fn open_app_refuses_forbidden_ids_before_asking() {
        let d = daemon("open-forbidden", ApprovalChoice::ThisConnection, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        let args = r#"{"bundle_id":"com.apple.Terminal"}"#;
        let reply = client.tool("computer_open_app", args).await;
        assert_eq!(code(reply), ErrorCode::Forbidden);
        let args = r#"{"bundle_id":"com.nothing"}"#;
        let reply = client.tool("computer_open_app", args).await;
        assert_eq!(code(reply), ErrorCode::NoSuchApp);
        assert_eq!(d.asked.load(Ordering::SeqCst), 0);
        assert!(launched(&d).is_empty());
    }

    #[tokio::test]
    async fn open_app_asks_to_operate_then_launches() {
        let d = daemon("open", ApprovalChoice::ThisConnection, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        let text = output(client.tool("computer_open_app", OPEN).await).text;
        assert!(text.contains("com.a window"), "{text}");
        assert_eq!(launched(&d), ["com.a"]);
        // The grant covers looking and acting; no second question.
        output(client.tool("computer_observe", r#"{"window_id":1}"#).await);
        output(client.tool("computer_click", CLICK).await);
        assert_eq!(d.asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn denied_or_stopped_open_app_launches_nothing() {
        let d = daemon("open-denied", ApprovalChoice::Deny, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        let reply = client.tool("computer_open_app", OPEN).await;
        assert_eq!(code(reply), ErrorCode::Denied);
        d.menu.set_stopped(true);
        let reply = client.tool("computer_open_app", OPEN).await;
        assert_eq!(code(reply), ErrorCode::Stopped);
        assert!(launched(&d).is_empty());
    }

    #[tokio::test]
    async fn open_app_takes_only_a_bundle_id() {
        let d = daemon("open-args", ApprovalChoice::ThisConnection, false);
        let mut client = Client::connect(&d, Role::Agent).await;
        let args = r#"{"bundle_id":"com.a","urls":["file:///etc/passwd"]}"#;
        let reply = client.tool("computer_open_app", args).await;
        assert_eq!(code(reply), ErrorCode::Internal);
        assert!(launched(&d).is_empty());
    }

    #[tokio::test]
    async fn a_changed_window_is_refused_with_a_new_look() {
        let d = daemon("changed", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        let stale = r#"{"window_id":1,"element":"s00000001:1"}"#;
        let out = output(client.tool("computer_click", stale).await);
        assert!(
            out.is_error && out.text.starts_with("outcome: refused\n"),
            "{}",
            out.text
        );
        assert_eq!(out.images.len(), 1);
        // Resized since the screenshot: the old pixel means something else now.
        d.windows.lock().unwrap()[0].size = (80, 50);
        let out = output(client.tool("computer_click", CLICK).await);
        assert!(out.is_error && out.text.contains("changed"), "{}", out.text);
        assert_eq!(done(&d), []);
        // The new look is what the next action is checked against.
        output(client.tool("computer_click", CLICK).await);
        assert_eq!(done(&d).len(), 1);
    }

    #[tokio::test]
    async fn the_look_after_a_resizing_click_is_good_for_the_next_one() {
        let d = daemon("resized-by-click", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        d.hands.lock().unwrap().resizes_window = true;
        output(client.tool("computer_click", CLICK).await);
        let out = output(client.tool("computer_click", CLICK).await);
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(done(&d).len(), 2);
    }

    fn typed(d: &Daemon) -> Vec<String> {
        done(d)
            .iter()
            .map(|a| match a {
                Action::Type { text, .. } => text.clone(),
                Action::Key { key, .. } => format!("<{key}>"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    const TWO_LINES: &str = r#"{"window_id":1,"text":"ab\ncd"}"#;

    #[tokio::test]
    async fn a_newline_is_sent_as_return_and_the_window_is_checked_again() {
        let d = daemon("lines", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        output(client.tool("computer_type", TWO_LINES).await);
        assert_eq!(typed(&d), ["ab", "<return>", "cd"]);
        // Return led to a password field.
        d.hands.lock().unwrap().done.clear();
        d.hands.lock().unwrap().secure_after_return = true;
        match client.tool("computer_type", TWO_LINES).await {
            Reply::Error { code, message } => {
                assert_eq!(code, ErrorCode::SecureField);
                assert!(message.contains("already been sent"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(typed(&d), ["ab", "<return>"]);
    }

    #[tokio::test]
    async fn long_text_goes_in_pieces_and_stop_halts_it() {
        let d = daemon("pieces", ApprovalChoice::ThisConnection, false);
        let mut client = looked(&d).await;
        let args = format!(r#"{{"window_id":1,"text":"{}"}}"#, "字".repeat(120));
        output(client.tool("computer_type", &args).await);
        let lengths: Vec<_> = typed(&d).iter().map(|t| t.chars().count()).collect();
        assert_eq!(lengths, [50, 50, 20]);
        assert_eq!(d.hands.lock().unwrap().settled, 1);
        d.hands.lock().unwrap().done.clear();
        d.hands.lock().unwrap().slow = true;
        let menu = d.menu.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            menu.set_stopped(true);
        });
        let reply = client.tool("computer_type", &args).await;
        assert_eq!(code(reply), ErrorCode::Stopped);
        assert_eq!(done(&d).len(), 1);
    }

    #[tokio::test]
    async fn leaving_mid_action_keeps_the_window_until_the_input_is_done() {
        let d = daemon("leave", ApprovalChoice::ThisConnection, false);
        let mut first = looked(&d).await;
        let mut second = looked(&d).await;
        d.hands.lock().unwrap().slow = true;
        let frame = encode(&Message::Request {
            id: 99,
            body: Request::Tool {
                name: "computer_click".into(),
                args_json: CLICK.into(),
            },
        })
        .unwrap();
        first.stream.write_all(&frame).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        drop(first);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        output(second.tool("computer_click", CLICK).await);
        assert_eq!(done(&d).len(), 2, "the first input was cut off");
        assert_eq!(d.hands.lock().unwrap().settled, 2);
    }

    #[tokio::test]
    async fn open_app_lists_windows_even_when_the_names_differ() {
        let d = daemon("open-name", ApprovalChoice::ThisConnection, false);
        d.hands.lock().unwrap().renamed_on_disk = true;
        let mut client = Client::connect(&d, Role::Agent).await;
        let text = output(client.tool("computer_open_app", OPEN).await).text;
        assert!(text.contains("com.a window"), "{text}");
    }
}

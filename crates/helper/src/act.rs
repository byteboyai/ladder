//! Doing something in an approved window. Every check sits between the
//! agent's request and the desktop.

use std::sync::atomic::Ordering;

use ladder_policy::{Access, Approver};
use ladder_proto::{Activity, ErrorCode, ToolOutput};

use crate::{
    actions::{Action, ActionCall, Button, Target},
    journal,
    tools::{Caller, Desktop, Failure, Outcome, Seen, Tools, Window, failure},
    ui::approval::claim,
};

/// Text is sent in pieces this long, so that stop takes effect between them.
const PIECE_CHARS: usize = 50;

/// How an action stands against what the agent was shown.
#[derive(Debug, PartialEq, Eq)]
enum Fit {
    Good,
    /// The window is not what was looked at any more.
    Changed,
}

/// The points and rows of an action must come from what the agent was shown.
fn check_against(seen: &Seen, window: &Window, action: &Action) -> Result<Fit, ErrorCode> {
    let resized = seen.size != window.size;
    let inside = |(x, y): (u32, u32)| match x < seen.snapshot.width && y < seen.snapshot.height {
        true => Ok(Fit::Good),
        false => Err(ErrorCode::OutOfBounds),
    };
    let target = match action {
        Action::Click { target, .. } => Some(target),
        Action::Type { target, .. }
        | Action::Key { target, .. }
        | Action::Scroll { target, .. } => target.as_ref(),
        Action::Drag { from, to } if !resized => return inside(*from).and(inside(*to)),
        Action::Drag { .. } => return Ok(Fit::Changed),
    };
    match target {
        None => Ok(Fit::Good),
        Some(Target::Point { .. }) if resized => Ok(Fit::Changed),
        Some(Target::Point { x, y }) => inside((*x, *y)),
        Some(Target::Element { token, row }) => {
            let current = token
                .split_once(':')
                .is_some_and(|(snapshot, _)| snapshot == seen.snapshot_id);
            match (current, seen.snapshot.rows.contains(row)) {
                (false, _) => Ok(Fit::Changed),
                (true, true) => Ok(Fit::Good),
                (true, false) => Err(ErrorCode::NotObserved),
            }
        }
    }
}

/// Text as pieces and Return presses, each checked on its own.
fn pieces(text: &str) -> Vec<Action> {
    let mut steps = Vec::new();
    for (number, line) in text.split('\n').enumerate() {
        if number > 0 {
            steps.push(Action::Key {
                target: None,
                key: "return".into(),
                modifiers: Vec::new(),
            });
        }
        let characters: Vec<char> = line.chars().collect();
        steps.extend(characters.chunks(PIECE_CHARS).map(|piece| Action::Type {
            target: None,
            text: piece.iter().collect(),
        }));
    }
    steps
}

fn point(target: &Target) -> Option<(u32, u32)> {
    match target {
        Target::Point { x, y } => Some((*x, *y)),
        Target::Element { .. } => None,
    }
}

/// Typing and keys go to whatever has the focus, so a targeted one is split:
/// click there first, then send to the focus.
fn steps(action: Action) -> Vec<Action> {
    let click = |target| Action::Click {
        target,
        button: Button::Left,
        count: 1,
    };
    match action {
        Action::Type { target, text } => {
            let first = target.map(click);
            first.into_iter().chain(pieces(&text)).collect()
        }
        Action::Key {
            target,
            key,
            modifiers,
        } => {
            let key = Action::Key {
                target: None,
                key,
                modifiers,
            };
            target.map(click).into_iter().chain([key]).collect()
        }
        other => vec![other],
    }
}

impl<D: Desktop, A: Approver> Tools<D, A> {
    pub(crate) async fn act(
        &self,
        caller: Caller<'_>,
        call: ActionCall,
        stopped: impl Fn() -> bool,
        entry: &mut Activity,
    ) -> Result<ToolOutput, Failure> {
        let ActionCall { window_id, action } = call;
        let check_stopped = || match stopped() || caller.gone.load(Ordering::SeqCst) {
            true => Err(failure(ErrorCode::Stopped)),
            false => Ok(()),
        };
        let window = self.find(window_id).await?;
        entry.app = claim(&window.app.name);
        if !ladder_policy::is_forbidden(&window.app) {
            // Refuse a request the agent could not have meant before asking.
            self.fit(caller.conn, &window, &action)?;
            self.desktop.ready()?;
        }
        let window = self.approve(&caller, Access::Operate, window).await?;
        check_stopped()?;

        let _turn = self.turn.lock().await;
        let _input = caller.input.lock().await;
        // Both may have changed while the user was deciding or another acted.
        check_stopped()?;
        self.desktop.ready()?;
        let before = self.desktop.windows().await?;
        let window = before
            .iter()
            .find(|w| same_owner(w, &window))
            .cloned()
            .ok_or_else(|| failure(ErrorCode::NoSuchWindow))?;
        if self.fit(caller.conn, &window, &action)? == Fit::Changed {
            let why = "the window changed since you last looked".into();
            return self
                .after(&caller, &window, &before, Outcome::Refused(why))
                .await;
        }
        self.claim_window(caller.conn, window_id)?;
        entry.at_permille = self.permille(caller.conn, window_id, &action);

        let front = self.desktop.front();
        let mut sent = 0;
        let done = self
            .send(&caller, &window, steps(action), &check_stopped, &mut sent)
            .await;
        if sent > 0 {
            self.desktop.settle(front, window.pid).await;
        }
        // Saying nothing would invite doing it all again.
        let told = |mut failure: Failure| {
            if sent > 0 {
                failure
                    .message
                    .push_str("; some input had already been sent, so look before repeating it");
            }
            failure
        };
        let outcome = done.map_err(told)?;
        journal::record(&format!("conn={} action {}", caller.conn, outcome.name()));
        check_stopped().map_err(told)?;
        let output = self
            .after(&caller, &window, &before, outcome)
            .await
            .map_err(told)?;
        check_stopped().map_err(told)?;
        Ok(output)
    }

    /// Where a position given to this action is, in thousandths of the window.
    fn permille(&self, conn: u64, window_id: u32, action: &Action) -> Option<(u16, u16)> {
        let (x, y) = match action {
            Action::Drag { from, .. } => *from,
            Action::Click { target, .. } => point(target)?,
            Action::Type { target, .. }
            | Action::Key { target, .. }
            | Action::Scroll { target, .. } => point(target.as_ref()?)?,
        };
        let shown = self.shown();
        let snapshot = &shown.get(&(conn, window_id))?.snapshot;
        let part =
            |at: u32, of: u32| (u64::from(at) * 1000 / u64::from(of.max(1))).min(1000) as u16;
        Some((part(x, snapshot.width), part(y, snapshot.height)))
    }

    /// Sends the steps in order until one is refused.
    async fn send(
        &self,
        caller: &Caller<'_>,
        window: &Window,
        steps: Vec<Action>,
        check_stopped: &impl Fn() -> Result<(), Failure>,
        sent: &mut u32,
    ) -> Result<Outcome, Failure> {
        let session = session(caller.conn);
        let mut outcome = Outcome::Confirmed;
        for step in steps {
            check_stopped()?;
            if matches!(step, Action::Type { .. } | Action::Key { .. })
                && self.desktop.may_hold_password(window).await
            {
                return Err(failure(ErrorCode::SecureField));
            }
            let came = self.desktop.perform(window, &session, &step).await?;
            // Even a refused one was handed to the app, and may have done something.
            *sent += 1;
            match came {
                Outcome::Refused(_) => return Ok(came),
                Outcome::Unverified => outcome = came,
                Outcome::Confirmed => {}
            }
        }
        Ok(outcome)
    }

    /// What this connection was last shown of the window, if the action fits it.
    fn fit(&self, conn: u64, window: &Window, action: &Action) -> Result<Fit, Failure> {
        let seen = self.shown();
        let seen = seen
            .get(&(conn, window.window_id))
            .filter(|s| s.pid == window.pid && s.app == window.app)
            .ok_or_else(|| failure(ErrorCode::NotObserved))?;
        check_against(seen, window, action).map_err(failure)
    }

    /// The outcome and how things look now.
    async fn after(
        &self,
        caller: &Caller<'_>,
        window: &Window,
        before: &[Window],
        outcome: Outcome,
    ) -> Result<ToolOutput, Failure> {
        let now = self.desktop.windows().await?;
        let of_app = || now.iter().filter(|w| w.pid == window.pid);
        let opened = of_app().any(|w| before.iter().all(|b| b.window_id != w.window_id));
        let gone = of_app().all(|w| w.window_id != window.window_id);
        // A window that came or went shows that something did happen,
        // whatever was reported.
        let outcome = match outcome {
            Outcome::Refused(_) if opened || gone => Outcome::Unverified,
            outcome => outcome,
        };
        let mut head = format!("outcome: {}\n", outcome.name());
        let refused = matches!(outcome, Outcome::Refused(_));
        if let Outcome::Refused(why) = &outcome {
            head.push_str(&format!("reason: {why}\n"));
        }
        if opened {
            let list: Vec<_> = of_app()
                .map(|w| serde_json::json!({ "window_id": w.window_id, "title": w.title }))
                .collect();
            head.push_str(&format!(
                "the app opened a window; its windows now: {}\n",
                serde_json::Value::from(list)
            ));
        }
        let mut output = ToolOutput {
            text: head,
            images: Vec::new(),
            is_error: refused,
        };
        // As it is now: the action may have changed its size, and the next one is
        // checked against what this look records.
        let Some(window) = now.iter().find(|w| same_owner(w, window)) else {
            self.forget(caller.conn, window.window_id);
            output.text.push_str("the window is gone\n");
            return Ok(output);
        };
        match self.look(caller.conn, window, None).await {
            Ok(view) => {
                output.text.push_str(&view.text);
                output.images = view.images;
            }
            // The action happened; losing the picture must not hide that.
            Err(failure) => output
                .text
                .push_str(&format!("no new screenshot: {}\n", failure.message)),
        }
        Ok(output)
    }
}

fn same_owner(a: &Window, b: &Window) -> bool {
    a.window_id == b.window_id && a.pid == b.pid && a.app == b.app
}

/// The driver keeps element tokens and screenshots per session.
pub(crate) fn session(conn: u64) -> String {
    format!("ladder-{conn}")
}

//! Doing something in an approved window. Every check sits between the
//! agent's request and the desktop.

use ladder_policy::{Access, Approver};
use ladder_proto::{ErrorCode, ToolOutput};

use crate::{
    actions::{Action, ActionCall, Button, Target},
    journal,
    tools::{Caller, Desktop, Failure, Outcome, Seen, Tools, Window, failure},
};

/// The points and rows of an action must come from what the agent was shown.
fn check_against(seen: &Seen, action: &Action) -> Result<(), ErrorCode> {
    let inside = |(x, y): (u32, u32)| match x < seen.snapshot.width && y < seen.snapshot.height {
        true => Ok(()),
        false => Err(ErrorCode::OutOfBounds),
    };
    let target = match action {
        Action::Click { target, .. } => Some(target),
        Action::Type { target, .. }
        | Action::Key { target, .. }
        | Action::Scroll { target, .. } => target.as_ref(),
        Action::Drag { from, to } => return inside(*from).and(inside(*to)),
    };
    match target {
        None => Ok(()),
        Some(Target::Point { x, y }) => inside((*x, *y)),
        Some(Target::Element { token, row }) => {
            let current = token
                .split_once(':')
                .is_some_and(|(snapshot, _)| snapshot == seen.snapshot_id);
            match current && seen.snapshot.rows.contains(row) {
                true => Ok(()),
                false => Err(ErrorCode::NotObserved),
            }
        }
    }
}

/// Typing and keys go to whatever has the focus, so a targeted one is split:
/// click there, look at the focus, then send it to the focus.
fn steps(action: Action) -> (Option<Action>, Action) {
    let click = |target| Action::Click {
        target,
        button: Button::Left,
        count: 1,
    };
    match action {
        Action::Type { target, text } => (target.map(click), Action::Type { target: None, text }),
        Action::Key {
            target,
            key,
            modifiers,
        } => (
            target.map(click),
            Action::Key {
                target: None,
                key,
                modifiers,
            },
        ),
        other => (None, other),
    }
}

impl<D: Desktop, A: Approver> Tools<D, A> {
    pub(crate) async fn act(
        &self,
        caller: Caller<'_>,
        call: ActionCall,
        stopped: impl Fn() -> bool,
    ) -> Result<ToolOutput, Failure> {
        let check_stopped = || match stopped() {
            true => Err(failure(ErrorCode::Stopped)),
            false => Ok(()),
        };
        let ActionCall { window_id, action } = call;
        let window = self.find(window_id).await?;
        if !ladder_policy::is_forbidden(&window.app) {
            // Refuse a request the agent could not have meant before asking.
            self.seen(caller.conn, &window, &action)?;
            self.desktop.ready()?;
        }
        let window = self.approve(&caller, Access::Operate, window).await?;
        check_stopped()?;

        let _turn = self.turn.lock().await;
        // Both may have changed while the user was deciding or another acted.
        check_stopped()?;
        self.desktop.ready()?;
        self.seen(caller.conn, &window, &action)?;
        self.claim_window(caller.conn, window_id)?;
        let before = self.desktop.windows().await?;
        if !before.iter().any(|w| same_owner(w, &window)) {
            return Err(failure(ErrorCode::NoSuchWindow));
        }

        let session = session(caller.conn);
        let (first, action) = steps(action);
        let types = matches!(action, Action::Type { .. } | Action::Key { .. });
        let mut outcome = Outcome::Confirmed;
        if let Some(click) = first {
            outcome = self.desktop.perform(&window, &session, &click).await?;
        }
        if !matches!(outcome, Outcome::Refused(_)) {
            check_stopped()?;
            if types && self.desktop.focus_is_secure(window.pid) {
                return Err(failure(ErrorCode::SecureField));
            }
            outcome = self.desktop.perform(&window, &session, &action).await?;
        }
        journal::record(&format!("conn={} action {}", caller.conn, outcome.name()));
        check_stopped()?;
        let output = self.after(&caller, &window, &before, outcome).await?;
        check_stopped()?;
        Ok(output)
    }

    /// What this connection was last shown of the window, if the action fits it.
    fn seen(&self, conn: u64, window: &Window, action: &Action) -> Result<(), Failure> {
        let seen = self.shown();
        let seen = seen
            .get(&(conn, window.window_id))
            .filter(|s| s.pid == window.pid && s.app == window.app)
            .ok_or_else(|| failure(ErrorCode::NotObserved))?;
        check_against(seen, action).map_err(failure)
    }

    /// The outcome and how things look now.
    async fn after(
        &self,
        caller: &Caller<'_>,
        window: &Window,
        before: &[Window],
        outcome: Outcome,
    ) -> Result<ToolOutput, Failure> {
        let mut head = format!("outcome: {}\n", outcome.name());
        let refused = matches!(outcome, Outcome::Refused(_));
        if let Outcome::Refused(why) = &outcome {
            head.push_str(&format!("reason: {why}\n"));
        }
        let now = self.desktop.windows().await?;
        let of_app = || now.iter().filter(|w| w.pid == window.pid);
        if of_app().any(|w| before.iter().all(|b| b.window_id != w.window_id)) {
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
        if !now.iter().any(|w| same_owner(w, window)) {
            self.forget(caller.conn, window.window_id);
            output.text.push_str("the window is gone\n");
            return Ok(output);
        }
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

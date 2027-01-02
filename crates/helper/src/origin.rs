//! Which hosted session a caller runs in: the system says which process is on
//! the other end of the socket, and its parents lead to the session's root.

use std::{
    collections::HashMap,
    os::unix::net::UnixStream,
    sync::{Mutex, PoisonError},
};

use ladder_proto::HostedSession;

const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proc {
    pub parent: u32,
    /// Tells a process from a later one that got the same id.
    pub started: u64,
}

pub type Lookup = fn(u32) -> Option<Proc>;

#[cfg(target_os = "macos")]
pub fn process(pid: u32) -> Option<Proc> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer is `size` bytes long, as the call is told.
    let read = unsafe {
        libc::proc_pidinfo(
            i32::try_from(pid).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    // SAFETY: the call filled the whole structure.
    let info = unsafe { info.assume_init() };
    Some(Proc {
        parent: info.pbi_ppid,
        started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
    })
}

#[cfg(target_os = "macos")]
pub fn peer_pid(stream: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd as _;
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `pid` and `len` describe one `pid_t` for the call to fill.
    let failed = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &raw mut len,
        )
    };
    u32::try_from(pid)
        .ok()
        .filter(|&pid| failed == 0 && pid > 0)
}

#[cfg(not(target_os = "macos"))]
pub fn process(_: u32) -> Option<Proc> {
    None
}

#[cfg(not(target_os = "macos"))]
pub fn peer_pid(_: &UnixStream) -> Option<u32> {
    None
}

struct Root {
    /// The connection that registered it.
    owner: u64,
    started: u64,
    alias: String,
}

pub struct Hosted {
    lookup: Lookup,
    roots: Mutex<HashMap<u32, Root>>,
}

impl Hosted {
    pub fn new(lookup: Lookup) -> Self {
        Self {
            lookup,
            roots: Mutex::default(),
        }
    }

    fn roots(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Root>> {
        self.roots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `owner` now hosts exactly `sessions`.
    pub fn replace(&self, owner: u64, sessions: Vec<HostedSession>) {
        let mut roots = self.roots();
        roots.retain(|_, root| root.owner != owner);
        for session in sessions {
            if (self.lookup)(session.root_pid)
                .is_none_or(|found| found.started != session.root_started)
            {
                continue;
            }
            roots.insert(
                session.root_pid,
                Root {
                    owner,
                    started: session.root_started,
                    alias: session.alias,
                },
            );
        }
    }

    pub fn drop_owner(&self, owner: u64) {
        self.roots().retain(|_, root| root.owner != owner);
    }

    /// The nearest hosted session `pid` descends from.
    pub fn alias_of(&self, mut pid: u32) -> Option<String> {
        let roots = self.roots();
        for _ in 0..MAX_DEPTH {
            if pid <= 1 || roots.is_empty() {
                break;
            }
            let found = (self.lookup)(pid)?;
            if let Some(root) = roots.get(&pid)
                && root.started == found.started
            {
                return Some(root.alias.clone());
            }
            pid = found.parent;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 40 → 30 → 20 → 1, and 99 → 1.
    fn table(pid: u32) -> Option<Proc> {
        let parent = match pid {
            40 => 30,
            30 => 20,
            20 | 99 => 1,
            _ => return None,
        };
        Some(Proc { parent, started: 7 })
    }

    fn restarted(pid: u32) -> Option<Proc> {
        table(pid).map(|found| Proc {
            started: 8,
            ..found
        })
    }

    fn one() -> Vec<HostedSession> {
        vec![HostedSession {
            root_pid: 20,
            alias: "claude 2 · dozer".into(),
            root_started: 7,
        }]
    }

    #[test]
    fn a_descendant_of_a_registered_root_gets_its_alias() {
        let hosted = Hosted::new(table);
        hosted.replace(1, one());
        assert_eq!(hosted.alias_of(40).as_deref(), Some("claude 2 · dozer"));
        assert_eq!(hosted.alias_of(99), None);
        hosted.drop_owner(1);
        assert_eq!(hosted.alias_of(40), None);
    }

    #[test]
    fn a_reused_process_id_is_not_the_registered_one() {
        let mut hosted = Hosted::new(table);
        hosted.replace(1, one());
        hosted.lookup = restarted;
        assert_eq!(hosted.alias_of(40), None);
    }

    #[test]
    fn a_list_sent_again_does_not_adopt_the_process_that_took_the_id() {
        let mut hosted = Hosted::new(table);
        hosted.replace(1, one());
        hosted.lookup = restarted;
        hosted.replace(1, one());
        assert_eq!(hosted.alias_of(40), None);
    }

    #[test]
    fn a_new_list_replaces_the_old_one() {
        let hosted = Hosted::new(table);
        hosted.replace(1, one());
        hosted.replace(1, Vec::new());
        assert_eq!(hosted.alias_of(40), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_real_lookup_finds_our_parent() {
        let found = process(std::process::id()).unwrap();
        assert_eq!(found.parent, std::os::unix::process::parent_id());
        let (near, _far) = UnixStream::pair().unwrap();
        assert_eq!(peer_pid(&near), Some(std::process::id()));
    }
}

//! What was found out about a process, kept for as long as it runs the same
//! program. Checking a signature costs tens of milliseconds and the windows are
//! listed twice a second.

use std::{
    collections::HashMap,
    os::unix::fs::MetadataExt,
    sync::{Mutex, PoisonError},
};

/// One run of one program. A reused process id starts at another time, and
/// `exec` changes the file being run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    started: (u64, u64),
    /// Device, inode and modification time of the executable.
    file: (u64, u64, i64, i64),
}

/// `None` when the process cannot be looked at; nothing about it is kept then.
pub fn instance(pid: i32) -> Option<Instance> {
    // SAFETY: both calls write only into the buffer whose size they are given.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if read != size {
        return None;
    }
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    let path = std::str::from_utf8(path.get(..usize::try_from(length).ok()?)?).ok()?;
    let file = std::fs::metadata(path).ok()?;
    Some(Instance {
        started: (info.pbi_start_tvsec, info.pbi_start_tvusec),
        file: (file.dev(), file.ino(), file.mtime(), file.mtime_nsec()),
    })
}

pub struct PerProcess<V>(Mutex<HashMap<i32, (Instance, V)>>);

impl<V> Default for PerProcess<V> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<V: Clone> PerProcess<V> {
    /// What `find` said about this run of the process. A `None` from it is not
    /// kept: an app is not known the instant it starts.
    pub fn get(
        &self,
        pid: i32,
        instance: Option<Instance>,
        find: impl FnOnce() -> Option<V>,
    ) -> Option<V> {
        let Some(instance) = instance else {
            return find();
        };
        let lock = || self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((held, value)) = lock().get(&pid)
            && *held == instance
        {
            return Some(value.clone());
        }
        let value = find()?;
        lock().insert(pid, (instance, value.clone()));
        Some(value)
    }

    /// Forgets the processes `listed` does not name.
    pub fn keep(&self, listed: impl Fn(i32) -> bool) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|pid, _| listed(*pid));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };

    use super::*;

    #[test]
    fn a_process_keeps_its_instance_until_it_runs_another_program() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "echo up; read _; exec /bin/cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = String::new();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        out.read_line(&mut said).unwrap();
        let pid = child.id() as i32;
        let before = instance(pid).unwrap();
        assert_eq!(instance(pid), Some(before.clone()));

        // A line for `read`, then one `cat` echoes once it is running.
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(b"go\nthere\n").unwrap();
        said.clear();
        out.read_line(&mut said).unwrap();
        assert_ne!(instance(pid), Some(before));

        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(instance(pid), None);
    }

    #[test]
    fn a_process_is_looked_into_once_for_each_instance() {
        let cache = PerProcess::default();
        let mine = instance(std::process::id() as i32).unwrap();
        let other = Instance {
            started: (0, 0),
            ..mine.clone()
        };
        let looks = std::cell::Cell::new(0);
        let look = |value: Option<u8>| {
            looks.set(looks.get() + 1);
            value
        };
        assert_eq!(cache.get(1, Some(mine.clone()), || look(Some(1))), Some(1));
        assert_eq!(cache.get(1, Some(mine.clone()), || look(Some(2))), Some(1));
        assert_eq!(cache.get(1, Some(other), || look(Some(3))), Some(3));
        assert_eq!(cache.get(2, Some(mine.clone()), || look(None)), None);
        assert_eq!(cache.get(2, Some(mine.clone()), || look(Some(4))), Some(4));
        assert_eq!(looks.get(), 4);
        cache.keep(|pid| pid == 2);
        assert_eq!(cache.get(1, Some(mine), || look(Some(5))), Some(5));
    }
}

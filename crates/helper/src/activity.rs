//! What agents did, newest last. In memory only, and never what was typed or seen.

use std::{
    collections::VecDeque,
    sync::{Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use ladder_proto::Activity;

pub const KEPT: usize = 200;

pub struct Log {
    cap: usize,
    /// The last number given out, and the entries kept.
    held: Mutex<(u64, VecDeque<Activity>)>,
}

impl Log {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            held: Default::default(),
        }
    }

    /// Numbers and dates the entry.
    pub fn push(&self, mut entry: Activity) -> u64 {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.0 += 1;
        entry.seq = held.0;
        entry.at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        held.1.push_back(entry);
        while held.1.len() > self.cap {
            held.1.pop_front();
        }
        held.0
    }

    /// The entries numbered after `seq`.
    pub fn since(&self, seq: u64) -> Vec<Activity> {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.1.iter().filter(|e| e.seq > seq).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_and_numbers_them() {
        let log = Log::new(3);
        for _ in 0..5 {
            log.push(Activity::default());
        }
        let numbers: Vec<_> = log.since(0).iter().map(|e| e.seq).collect();
        assert_eq!(numbers, [3, 4, 5]);
        assert_eq!(log.since(4).len(), 1);
        assert!(log.since(0)[0].at_ms > 0);
    }
}

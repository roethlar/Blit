//! TREE_FIDELITY D5 (slice 2): the parents a destination's writers hold.
//!
//! Where the kernel cannot open a name beneath the destination's root in
//! one call (`openat2`: off Linux always, and on a Linux without it), each
//! entry is reached from the root a name at a time, never through a link
//! that leads out (`resume::Walk`). Walked for every file, that costs three
//! calls for each directory on the way to it. So the directory an entry is
//! in, once reached, is HELD for the run — a bounded set of descriptors, the
//! least recently used let go at the bound — and the next entry in it is
//! opened by its name there, in one call.
//!
//! A held parent answers only while the place it was reached at still leads
//! to it: each use first asks the kernel what the place names now (one
//! `fstatat` from the held root) and finds the directory held. A directory
//! on the way exchanged since — for a link, or for another directory — no
//! longer leads there; the held one is let go and the place walked again, as
//! the first time, so what was exchanged is judged as the walk judges it:
//! a link out is refused. Gone, it is let go too.
//!
//! What stays open: between that look and the open in the held directory a
//! directory on the way may still be exchanged — the open then lands in the
//! directory held, the one the look found, never through what replaced it.
//! And one moved, whole, out of the destination to a place that another
//! name in the destination leads to is the same directory to the look.
//!
//! The bound is the process's, shared by every destination at once: at most
//! [`budget`] descriptors are held in all — 64, or an eighth of the
//! process's limit on open files where that is lower (macOS gives a process
//! 256: 32) — so that many transfers at once cannot hold the descriptors
//! their files need. At the bound a cache lets its own least recently used
//! go to hold another; one holding none holds nothing more, and its writers
//! walk from the root, as without it.

use std::collections::HashMap;
use std::os::unix::io::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Which directory a held one is: its device and number.
pub(crate) type Identity = (u64, u64);

/// The descriptors every cache holds now, together.
static HELD: AtomicUsize = AtomicUsize::new(0);

/// At most this many descriptors are held in all caches at once: 64, or an
/// eighth of the soft limit on this process's open files where that is
/// lower.
pub(crate) fn budget() -> usize {
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        const MOST: usize = 64;
        // SAFETY: `rlimit` is plain integers, filled by the call.
        let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
        // SAFETY: `limit` is a properly sized `rlimit` that outlives it.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0
            || limit.rlim_cur == libc::RLIM_INFINITY
        {
            return MOST;
        }
        usize::try_from(limit.rlim_cur / 8).map_or(MOST, |eighth| eighth.min(MOST))
    })
}

/// One more of the budget taken, where one is left.
fn take_one() -> bool {
    let most = budget();
    let mut now = HELD.load(Ordering::Acquire);
    while now < most {
        match HELD.compare_exchange_weak(now, now + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(seen) => now = seen,
        }
    }
    false
}

/// The descriptors held by every cache now (for the guards).
#[cfg(test)]
pub(crate) fn held_now() -> usize {
    HELD.load(Ordering::Relaxed)
}

#[derive(Debug)]
struct Held {
    directory: Arc<OwnedFd>,
    identity: Identity,
    used: u64,
}

#[derive(Debug, Default)]
struct Inner {
    held: HashMap<PathBuf, Held>,
    tick: u64,
}

/// One destination's held parents, by where each lies beneath its root.
#[derive(Debug)]
pub(crate) struct Parents {
    inner: Mutex<Inner>,
    /// This cache's own bound, below the process's ([`budget`]).
    most: usize,
}

impl Default for Parents {
    fn default() -> Self {
        Self::bounded(usize::MAX)
    }
}

impl Parents {
    /// A cache holding at most `most` of the process's budget.
    pub(crate) fn bounded(most: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            most,
        }
    }

    /// The directory held for `place`, if one is — and `still` says the
    /// place leads to it now (see the module). One that no longer answers
    /// is let go.
    pub(crate) fn get(
        &self,
        place: &Path,
        still: impl FnOnce(Identity) -> bool,
    ) -> Option<Arc<OwnedFd>> {
        let (directory, identity) = {
            let mut inner = self.inner.lock().ok()?;
            inner.tick += 1;
            let tick = inner.tick;
            let held = inner.held.get_mut(place)?;
            held.used = tick;
            (Arc::clone(&held.directory), held.identity)
        };
        if still(identity) {
            return Some(directory);
        }
        self.forget(place, &directory);
        None
    }

    /// Hold `directory`, which is `identity`, for `place` — within the
    /// bound: at it, this cache's least recently used is let go; holding
    /// none, nothing is held.
    pub(crate) fn put(&self, place: PathBuf, directory: Arc<OwnedFd>, identity: Identity) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        inner.tick += 1;
        let used = inner.tick;
        let held = Held {
            directory,
            identity,
            used,
        };
        if let Some(standing) = inner.held.get_mut(&place) {
            *standing = held;
            return;
        }
        let room = inner.held.len() < self.most && take_one();
        if !room {
            // Its own least recently used makes room: the count stays.
            let Some(oldest) = inner
                .held
                .iter()
                .min_by_key(|(_, held)| held.used)
                .map(|(place, _)| place.clone())
            else {
                return;
            };
            inner.held.remove(&oldest);
        }
        inner.held.insert(place, held);
    }

    /// Let go what is held for `place`, if it is still `directory`.
    pub(crate) fn forget(&self, place: &Path, directory: &Arc<OwnedFd>) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner
            .held
            .get(place)
            .is_some_and(|held| Arc::ptr_eq(&held.directory, directory))
        {
            inner.held.remove(place);
            HELD.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// How many this cache holds (for the guards).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().map_or(0, |inner| inner.held.len())
    }
}

impl Drop for Parents {
    fn drop(&mut self) {
        let held = self.inner.get_mut().map_or(0, |inner| inner.held.len());
        HELD.fetch_sub(held, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_directory() -> (tempfile::TempDir, Arc<OwnedFd>) {
        let dir = tempfile::tempdir().unwrap();
        let fd = OwnedFd::from(std::fs::File::open(dir.path()).unwrap());
        (dir, Arc::new(fd))
    }

    /// At its bound a cache lets its least recently used go, and the
    /// process's count is what its caches hold.
    #[test]
    fn a_cache_holds_no_more_than_its_bound_and_lets_the_oldest_go() {
        let cache = Parents::bounded(2);
        let (_a, a) = a_directory();
        let (_b, b) = a_directory();
        let (_c, c) = a_directory();
        cache.put("a".into(), Arc::clone(&a), (1, 1));
        cache.put("b".into(), Arc::clone(&b), (1, 2));
        assert!(cache.get(Path::new("a"), |_| true).is_some(), "a used last");
        cache.put("c".into(), Arc::clone(&c), (1, 3));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(Path::new("b"), |_| true).is_none(), "b let go");
        assert!(cache.get(Path::new("a"), |_| true).is_some());
        assert!(cache.get(Path::new("c"), |_| true).is_some());
        // One that no longer answers is let go.
        assert!(cache.get(Path::new("c"), |_| false).is_none());
        assert_eq!(cache.len(), 1);
        drop(cache);
        assert!(held_now() <= budget());
    }
}

//! Share the large object buffers across roots, including manual barriers,
//! background jobs, reconnects and speculative indexed reads.
use std::sync::{Condvar, Mutex};

pub(super) static TRANSFERS: Budget = Budget {
    available: Mutex::new(2),
    ready: Condvar::new(),
};

pub(super) struct Budget {
    available: Mutex<usize>,
    ready: Condvar,
}

pub(super) struct Permit<'a>(&'a Budget);

impl Budget {
    pub(super) fn acquire(&self) -> Permit<'_> {
        let available = self.available.lock().unwrap();
        *self.ready.wait_while(available, |n| *n == 0).unwrap() -= 1;
        Permit(self)
    }

    // A root already holding a permit must never wait for a second one.
    pub(super) fn try_extra(&self) -> Option<Permit<'_>> {
        let mut available = self.available.lock().unwrap();
        *available = available.checked_sub(1)?;
        Some(Permit(self))
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        *self.0.available.lock().unwrap() += 1;
        self.0.ready.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speculative_reads_share_the_limit_and_release_on_error() {
        let budget = Budget {
            available: Mutex::new(2),
            ready: Condvar::new(),
        };
        let first = budget.acquire();
        let second = budget.try_extra().unwrap();
        assert!(budget.try_extra().is_none());
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let _transfer = budget.acquire();
                assert!(budget.try_extra().is_none());
                Err::<(), _>("interrupted")
            });
            drop(second);
            assert!(waiter.join().unwrap().is_err());
        });
        assert!(budget.try_extra().is_some());
        drop(first);
        assert_eq!(*budget.available.lock().unwrap(), 2);
    }
}

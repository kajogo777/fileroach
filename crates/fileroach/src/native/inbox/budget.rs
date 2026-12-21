//! The two permits own their scratch space. Reuse it across parts, roots and
//! background jobs so the allocator never has to cache a file's worth of parts.
use std::sync::{Condvar, Mutex};
use zeroize::Zeroize;

pub(super) static TRANSFERS: Budget = Budget::new();

pub(super) struct Budget {
    available: Mutex<Vec<Buffers>>,
    ready: Condvar,
    count: Mutex<usize>,
}

#[derive(Default)]
pub(super) struct Buffers {
    pub wire: Vec<u8>,
    pub scratch: Vec<u8>,
}

pub(super) struct Permit<'a>(&'a Budget, pub Buffers);

impl Budget {
    const fn new() -> Self {
        Self {
            available: Mutex::new(Vec::new()),
            ready: Condvar::new(),
            count: Mutex::new(2),
        }
    }
    pub(super) fn acquire(&self) -> Permit<'_> {
        let available = self.count.lock().unwrap();
        *self.ready.wait_while(available, |n| *n == 0).unwrap() -= 1;
        Permit(
            self,
            self.available.lock().unwrap().pop().unwrap_or_default(),
        )
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.1.wire.zeroize();
        self.1.scratch.zeroize();
        self.0
            .available
            .lock()
            .unwrap()
            .push(std::mem::take(&mut self.1));
        *self.0.count.lock().unwrap() += 1;
        self.0.ready.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn permits_bound_concurrency_and_reuse_cleared_buffers() {
        let budget = Budget::new();
        let first = budget.acquire();
        let mut second = budget.acquire();
        second.1.wire.extend_from_slice(b"sensitive");
        let capacity = second.1.wire.capacity();
        assert_eq!(*budget.count.lock().unwrap(), 0);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let transfer = budget.acquire();
                assert!(transfer.1.wire.is_empty());
                assert_eq!(transfer.1.wire.capacity(), capacity);
                Err::<(), _>("interrupted")
            });
            drop(second);
            assert!(waiter.join().unwrap().is_err());
        });
        drop(first);
        assert_eq!(*budget.count.lock().unwrap(), 2);
    }
}

//! Shared bounded preparation workers. Demand work always precedes speculative
//! frames; only one speculative job executes, leaving the second worker for
//! demand on CPUs that support two preparation workers.
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

type Run = Box<dyn FnOnce() + Send + 'static>;
struct Work { run: Run, promotion: Option<Promotion> }

#[derive(Debug, Clone)]
pub(super) struct Promotion(Arc<()>);
impl Promotion {
    pub(super) fn demand(&self) {
        let Some(pool) = pool() else { return; };
        let mut queue = pool.queue.lock().unwrap_or_else(|poison| poison.into_inner());
        if queue.promote(self) { pool.changed.notify_one(); }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Priority { Demand, Explicit, Ahead, Prefetch }
#[derive(Default)]
struct Queue { demand: VecDeque<Work>, explicit: VecDeque<Work>, ahead: VecDeque<Work>, prefetch: VecDeque<Work>, speculative: usize }
impl Queue {
    fn next(&mut self) -> Option<(Work, bool)> {
        if let Some(work) = self.demand.pop_front() { return Some((work, false)); }
        if self.speculative == 0 && let Some(work) = self.explicit.pop_front()
            .or_else(|| self.ahead.pop_front()).or_else(|| self.prefetch.pop_front()) {
            self.speculative += 1; return Some((work, true));
        }
        None
    }
    fn admits(&self, priority: Priority) -> bool {
        self.demand.len() + self.explicit.len() + self.ahead.len() + self.prefetch.len() < MAX_QUEUED
            && match priority {
                Priority::Demand => true,
                Priority::Explicit => self.explicit.len() < MAX_PREFETCH,
                Priority::Ahead => self.ahead.len() < MAX_PREFETCH,
                Priority::Prefetch => self.prefetch.len() < MAX_PREFETCH,
            }
    }

    fn promote(&mut self, promotion: &Promotion) -> bool {
        for queue in [&mut self.explicit, &mut self.ahead, &mut self.prefetch] {
            if let Some(index) = queue.iter().position(|work| work.promotion.as_ref()
                .is_some_and(|target| Arc::ptr_eq(&target.0, &promotion.0)))
                && let Some(work) = queue.remove(index)
            {
                self.demand.push_back(work);
                return true;
            }
        }
        false
    }
}
struct Pool { queue: Mutex<Queue>, changed: Condvar }
const MAX_QUEUED: usize = 16;
const MAX_PREFETCH: usize = 4;

fn pool() -> Option<&'static Arc<Pool>> {
    static POOL: OnceLock<Option<Arc<Pool>>> = OnceLock::new();
    POOL.get_or_init(|| {
        let pool = Arc::new(Pool { queue: Mutex::default(), changed: Condvar::new() });
        let count = std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).clamp(1, 2));
        let mut started = 0;
        for id in 0..count {
            let worker = pool.clone();
            if std::thread::Builder::new().name(format!("cs2-resource-{id}")).spawn(move || loop {
                let (work, speculative) = {
                    let mut queue = worker.queue.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(work) = queue.next() { break work; }
                        queue = worker.changed.wait(queue).unwrap_or_else(|e| e.into_inner());
                    }
                };
                // A malformed resource must not permanently consume a worker.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work.run));
                if speculative {
                    let mut queue = worker.queue.lock().unwrap_or_else(|e| e.into_inner());
                    queue.speculative -= 1;
                    worker.changed.notify_all();
                }
            }).is_ok() { started += 1; }
        }
        (started != 0).then_some(pool)
    }).as_ref()
}

pub(super) fn start() { let _ = pool(); }

/// Returns the original value when admission fails, so a demand invocation
/// can retry without losing its immutable request or byte-budget charge.
pub(super) fn submit<T: Send + 'static>(priority: Priority, value: T, run: fn(T)) -> Result<(), T> {
    enqueue(priority, value, run, None)
}

pub(super) fn submit_promotable<T: Send + 'static>(priority: Priority, value: T, run: fn(T)) -> Result<Promotion, T> {
    let promotion = Promotion(Arc::new(()));
    enqueue(priority, value, run, Some(promotion.clone())).map(|()| promotion)
}

fn enqueue<T: Send + 'static>(priority: Priority, value: T, run: fn(T), promotion: Option<Promotion>) -> Result<(), T> {
    let Some(pool) = pool() else { return Err(value); };
    let mut queue = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
    if !queue.admits(priority) { return Err(value); }
    let work = Work { run: Box::new(move || run(value)), promotion };
    match priority {
        Priority::Demand => queue.demand.push_back(work),
        Priority::Explicit => queue.explicit.push_back(work),
        Priority::Ahead => queue.ahead.push_back(work),
        Priority::Prefetch => queue.prefetch.push_back(work),
    }
    pool.changed.notify_one();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn demand_precedes_speculation_and_admission_is_bounded() {
        let mut queue = Queue::default();
        let work = || Work { run: Box::new(|| {}), promotion: None };
        for _ in 0..MAX_PREFETCH { queue.prefetch.push_back(work()); }
        assert!(!queue.admits(Priority::Prefetch));
        assert!(queue.admits(Priority::Demand));
        queue.demand.push_back(work());
        assert!(!queue.next().unwrap().1);
        assert!(queue.next().unwrap().1);
        assert!(queue.next().is_none()); // second worker remains available for demand
        let promotion = Promotion(Arc::new(()));
        queue.explicit.push_back(Work { promotion: Some(promotion.clone()), ..work() });
        queue.demand.push_back(work());
        assert!(queue.promote(&promotion));
        assert!(!queue.promote(&promotion));
        assert!(queue.next().unwrap().0.promotion.is_none());
        let (promoted, speculative) = queue.next().unwrap();
        assert!(!speculative);
        assert!(Arc::ptr_eq(&promoted.promotion.unwrap().0, &promotion.0));
        while queue.demand.len() + queue.prefetch.len() < MAX_QUEUED { queue.demand.push_back(work()); }
        assert!(!queue.admits(Priority::Demand));
    }
}

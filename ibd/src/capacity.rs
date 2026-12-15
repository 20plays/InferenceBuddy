//! Owner-side admission control: how many requests run at once, how many wait, and who
//! gets the next free slot.
//!
//! Without this, a shared machine accepts every stream a friend opens. One friend can
//! occupy the GPU and starve everyone else, and the owner has no way to see a queue.
//! The queue is per process and in memory: a request waits for a slot, or is told
//! `busy` with a retry hint when there is no room. Our own machines jump friends'
//! queued requests when `own_preempts` is set.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::sync::oneshot;

#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    /// Running requests, or 0 for unlimited.
    pub max_concurrent: usize,
    /// Waiting requests. 0 = never queue; answer busy instead.
    pub max_queue: usize,
    /// How long a request may wait for a slot.
    pub queue_timeout: Duration,
    /// One person's running requests, or None for only the global limit.
    pub friend_max: Option<usize>,
    /// Our own machines take the next free slot before friends' queued requests.
    pub own_preempts: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_concurrent: 1,
            max_queue: 8,
            queue_timeout: Duration::from_secs(60),
            friend_max: Some(1),
            own_preempts: true,
        }
    }
}

impl Limits {
    /// What a friend is told to wait when there is no room.
    pub fn retry_after_s(&self) -> u32 {
        self.queue_timeout.as_secs().clamp(1, 60) as u32
    }
}

/// A request was refused because the machine is full (not because it is offline).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy {
    pub retry_after_s: u32,
}

#[derive(Debug)]
struct Waiting {
    id: u64,
    person: String,
    own: bool,
    /// This person's own limit, over the shared friend limit.
    person_max: Option<usize>,
    tx: oneshot::Sender<()>,
}

#[derive(Debug, Default)]
struct State {
    running: usize,
    by: HashMap<String, usize>,
    waiting: VecDeque<Waiting>,
    next: u64,
}

#[derive(Debug)]
pub struct Capacity {
    inner: Mutex<State>,
    limits: Mutex<Limits>,
}

impl Capacity {
    pub fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(State::default()),
            limits: Mutex::new(limits),
        })
    }

    pub fn set_limits(&self, limits: Limits) {
        *self.limits.lock().unwrap() = limits;
        // A raised limit may let waiting requests in now.
        self.pump();
    }

    pub fn limits(&self) -> Limits {
        self.limits.lock().unwrap().clone()
    }

    pub fn running(&self) -> usize {
        self.inner.lock().unwrap().running
    }

    pub fn queued(&self) -> usize {
        self.inner.lock().unwrap().waiting.len()
    }

    /// Wait for a slot. `own`: one of our own machines (never refused for being a friend,
    /// and jumps the queue when the owner said so).
    pub async fn acquire(self: &Arc<Self>, person: &str, own: bool, person_max: Option<usize>) -> Result<Permit, Busy> {
        let limits = self.limits();
        let deadline = Instant::now() + limits.queue_timeout;
        loop {
            let (id, rx) = {
                let mut st = self.inner.lock().unwrap();
                if startable(&st, &limits, person, own, person_max) {
                    begin(&mut st, person);
                    return Ok(Permit {
                        cap: self.clone(),
                        person: person.to_string(),
                    });
                }
                if !own && (limits.max_queue == 0 || st.waiting.len() >= limits.max_queue) {
                    return Err(Busy {
                        retry_after_s: limits.retry_after_s(),
                    });
                }
                let id = st.next;
                st.next += 1;
                let (tx, rx) = oneshot::channel();
                let w = Waiting {
                    id,
                    person: person.to_string(),
                    own,
                    person_max,
                    tx,
                };
                let at = if own && limits.own_preempts {
                    st.waiting
                        .iter()
                        .position(|w| !w.own)
                        .unwrap_or(st.waiting.len())
                } else {
                    st.waiting.len()
                };
                st.waiting.insert(at, w);
                (id, rx)
            };
            tokio::pin!(rx);
            let sleep = tokio::time::sleep_until(deadline.into());
            tokio::pin!(sleep);
            tokio::select! {
                granted = &mut rx => {
                    // A sender only goes away after a grant or a shutdown.
                    if granted.is_ok() {
                        return Ok(Permit { cap: self.clone(), person: person.to_string() });
                    }
                }
                _ = &mut sleep => {
                    let removed = {
                        let mut st = self.inner.lock().unwrap();
                        st.waiting.iter().position(|w| w.id == id).map(|i| st.waiting.remove(i).is_some()).unwrap_or(false)
                    };
                    if removed {
                        return Err(Busy { retry_after_s: limits.retry_after_s() });
                    }
                    // The grant raced the timeout: the slot is already ours.
                    let _ = rx.await;
                    return Ok(Permit { cap: self.clone(), person: person.to_string() });
                }
            }
        }
    }

    fn release(&self, person: &str) {
        let mut st = self.inner.lock().unwrap();
        st.running = st.running.saturating_sub(1);
        if let Some(n) = st.by.get_mut(person) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                st.by.remove(person);
            }
        }
        self.grant(&mut st);
    }

    fn pump(&self) {
        let mut st = self.inner.lock().unwrap();
        self.grant(&mut st);
    }

    fn grant(&self, st: &mut State) {
        let limits = self.limits();
        loop {
            let Some(i) = st
                .waiting
                .iter()
                .position(|w| startable(st, &limits, &w.person, w.own, w.person_max))
            else {
                return;
            };
            let w = st.waiting.remove(i).unwrap();
            begin(st, &w.person);
            let _ = w.tx.send(());
        }
    }
}

fn startable(st: &State, limits: &Limits, person: &str, own: bool, person_max: Option<usize>) -> bool {
    if limits.max_concurrent > 0 && st.running >= limits.max_concurrent {
        return false;
    }
    if !own && let Some(max) = person_max.or(limits.friend_max) {
        return st.by.get(person).copied().unwrap_or(0) < max;
    }
    true
}

fn begin(st: &mut State, person: &str) {
    st.running += 1;
    *st.by.entry(person.to_string()).or_default() += 1;
}

/// One running request. Releasing happens on drop, including on error or a dropped stream.
#[derive(Debug)]
pub struct Permit {
    cap: Arc<Capacity>,
    person: String,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.cap.release(&self.person);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn limits(max: usize, queue: usize) -> Limits {
        Limits {
            max_concurrent: max,
            max_queue: queue,
            queue_timeout: Duration::from_secs(5),
            friend_max: None,
            own_preempts: true,
        }
    }

    #[tokio::test]
    async fn limits_running_and_queues() {
        let cap = Capacity::new(limits(1, 2));
        let a = cap.acquire("sam", false, None).await.unwrap();
        assert_eq!(cap.running(), 1);
        let c2 = cap.clone();
        let waiting = tokio::spawn(async move { c2.acquire("kim", false, None).await.map(|p| p) });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(cap.queued(), 1);
        drop(a);
        let b = waiting.await.unwrap().unwrap();
        assert_eq!(cap.running(), 1);
        drop(b);
        assert_eq!(cap.running(), 0);
    }

    #[tokio::test]
    async fn full_queue_is_busy() {
        let cap = Capacity::new(limits(1, 0));
        let _a = cap.acquire("sam", false, None).await.unwrap();
        let err = cap.acquire("kim", false, None).await.unwrap_err();
        assert!(err.retry_after_s >= 1);
    }

    #[tokio::test]
    async fn friend_limit_does_not_block_owners() {
        let mut l = limits(2, 4);
        l.friend_max = Some(1);
        let cap = Capacity::new(l);
        let a = cap.acquire("sam", false, None).await.unwrap();
        // Our own machine doesn't count against a friend's limit.
        let own = cap.acquire("me", true, None).await.unwrap();
        assert_eq!(cap.running(), 2);
        drop(own);
        drop(a);
        assert_eq!(cap.running(), 0);
    }

    #[tokio::test]
    async fn one_friend_cannot_take_every_slot() {
        let mut l = limits(2, 4);
        l.friend_max = Some(1);
        let cap = Capacity::new(l);
        let a = cap.acquire("sam", false, None).await.unwrap();
        let c2 = cap.clone();
        let second = tokio::spawn(async move { c2.acquire("sam", false, None).await.map(|p| p) });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(cap.queued(), 1);
        // Another friend can still run in the second slot.
        let kim = cap.acquire("kim", false, None).await.unwrap();
        assert_eq!(cap.running(), 2);
        drop(a);
        let _second = second.await.unwrap().unwrap();
        drop(kim);
    }

    #[tokio::test]
    async fn own_jumps_the_queue() {
        let cap = Capacity::new(limits(1, 4));
        let running = cap.acquire("sam", false, None).await.unwrap();
        let c2 = cap.clone();
        let friend = tokio::spawn(async move {
            let p = c2.acquire("kim", false, None).await.unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
            drop(p);
            "friend"
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let c3 = cap.clone();
        let own = tokio::spawn(async move {
            let p = c3.acquire("me", true, None).await.unwrap();
            drop(p);
            "own"
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(running);
        // The owner was placed ahead of the friend, so it gets the slot first.
        assert_eq!(own.await.unwrap(), "own");
        assert_eq!(friend.await.unwrap(), "friend");
    }
}

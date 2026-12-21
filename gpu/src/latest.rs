use std::sync::{Arc, Condvar, Mutex};

struct State<T> {
    pending: Option<T>,
    closed: bool,
}
type Slot<T> = Arc<(Mutex<State<T>>, Condvar)>;

pub struct Capture<T>(Slot<T>);
pub struct Consumer<T>(Slot<T>);

/// Single pending **complete source image**. Never put encoded records,
/// partial damage updates or reference-changing control events in this slot.
pub fn latest<T>() -> (Capture<T>, Consumer<T>) {
    let slot = Arc::new((
        Mutex::new(State {
            pending: None,
            closed: false,
        }),
        Condvar::new(),
    ));
    (Capture(slot.clone()), Consumer(slot))
}

impl<T> Capture<T> {
    /// Returns a superseded capture for accounting / buffer reclamation,
    /// or the new capture in Err if the consumer has exited.
    pub fn publish(&mut self, image: T) -> Result<Option<T>, T> {
        let mut state = self.0 .0.lock().unwrap();
        if state.closed {
            return Err(image);
        }
        let skipped = state.pending.replace(image);
        drop(state);
        self.0 .1.notify_one();
        Ok(skipped)
    }
}

impl<T> Iterator for Consumer<T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        let state = self.0 .0.lock().unwrap();
        let mut ready = self
            .0
             .1
            .wait_while(state, |s| !s.closed && s.pending.is_none())
            .unwrap();
        ready.pending.take()
    }
}

impl<T> Drop for Capture<T> {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().closed = true;
        self.0 .1.notify_one();
    }
}

impl<T> Drop for Consumer<T> {
    fn drop(&mut self) {
        let mut state = self.0 .0.lock().unwrap();
        state.closed = true;
        let pending = state.pending.take();
        drop(state);
        drop(pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_pending_work_can_be_replaced_and_close_drains_last() {
        let (mut tx, mut rx) = latest();
        assert_eq!(tx.publish(1), Ok(None));
        assert_eq!(rx.next(), Some(1));
        assert_eq!(tx.publish(2), Ok(None));
        assert_eq!(tx.publish(3), Ok(Some(2)));
        drop(tx);
        assert_eq!(rx.collect::<Vec<_>>(), [3]);
        let (mut tx, rx) = latest();
        drop(rx);
        assert_eq!(tx.publish(5), Err(5));
    }
}

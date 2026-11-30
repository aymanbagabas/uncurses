//! Ordered event storage with compact Win32 repeat runs.
//!
//! Moving a run between the decoder and source preserves its count.
//! Only delivery to a caller expands a run into individual events.
//! Counts above one represent Win32 key events. Additional key-down
//! occurrences carry repeat metadata; releases retain their original payload.
use super::Event;
use std::collections::VecDeque;

pub(super) struct EventRun {
    event: Event,
    count: u16,
}

impl EventRun {
    pub(super) fn new(event: Event, count: u16) -> Self {
        Self {
            event,
            count: count.max(1),
        }
    }

    pub(super) fn take_first(mut self) -> (Event, Option<Self>) {
        if self.count == 1 {
            return (self.event, None);
        }
        let first = self.event.clone();
        self.count -= 1;
        if let Event::KeyPress(key) = &mut self.event {
            key.repeat = true;
        }
        (first, Some(self))
    }
}

#[derive(Default)]
pub(super) struct EventQueue {
    runs: VecDeque<EventRun>,
}

impl EventQueue {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self {
            runs: VecDeque::with_capacity(capacity),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    #[cfg(all(test, unix))]
    pub(super) fn len(&self) -> usize {
        self.runs.len()
    }

    pub(super) fn push_back(&mut self, event: Event) {
        self.push_run(EventRun::new(event, 1));
    }

    pub(super) fn push_front(&mut self, event: Event) {
        self.push_front_run(EventRun::new(event, 1));
    }

    pub(super) fn push_run(&mut self, run: EventRun) {
        self.runs.push_back(run);
    }

    pub(super) fn push_front_run(&mut self, run: EventRun) {
        self.runs.push_front(run);
    }

    pub(super) fn pop_run(&mut self) -> Option<EventRun> {
        self.runs.pop_front()
    }

    pub(super) fn pop_front(&mut self) -> Option<Event> {
        let (event, rest) = self.pop_run()?.take_first();
        if let Some(rest) = rest {
            self.push_front_run(rest);
        }
        Some(event)
    }
}

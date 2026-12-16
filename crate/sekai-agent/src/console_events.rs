use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::stream::{Stream, unfold};
use serde::Serialize;
use tokio::sync::watch;

const LIMIT: usize = 512;

pub(crate) struct ConsoleEvents {
    instance: String,
    journal: Mutex<Journal>,
    changed: watch::Sender<()>,
}

#[derive(Default)]
struct Journal {
    sequence: u64,
    events: VecDeque<Change>,
    closed: bool,
}

#[derive(Clone, Copy, Serialize)]
struct Change {
    sequence: u64,
    kind: &'static str,
    session: Option<i64>,
}

impl ConsoleEvents {
    pub(crate) fn new(instance: String) -> Self {
        Self {
            instance,
            journal: Mutex::default(),
            changed: watch::channel(()).0,
        }
    }

    pub(crate) fn publish(&self, kind: &'static str, session: Option<i64>) {
        let mut journal = self.journal.lock().unwrap();
        if journal.closed {
            return;
        }
        journal.sequence += 1;
        let sequence = journal.sequence;
        if journal.events.len() == LIMIT {
            journal.events.pop_front();
        }
        journal.events.push_back(Change {
            sequence,
            kind,
            session,
        });
        self.changed.send_replace(());
    }

    pub(crate) fn close(&self) {
        self.journal.lock().unwrap().closed = true;
        self.changed.send_replace(());
    }

    pub(crate) fn stream(
        self: Arc<Self>,
        cursor: Option<&str>,
    ) -> Sse<impl Stream<Item = Result<Event, Infallible>> + use<>> {
        let cursor = cursor
            .and_then(|value| value.split_once(':'))
            .filter(|(instance, _)| *instance == self.instance)
            .and_then(|(_, sequence)| sequence.parse::<u64>().ok());
        let receiver = self.changed.subscribe();
        Sse::new(unfold(
            (self, receiver, cursor),
            |(events, mut receiver, cursor)| async move {
                loop {
                    // Observe the notification before reading the journal to avoid a lost wake.
                    receiver.borrow_and_update();
                    let next = {
                        let journal = events.journal.lock().unwrap();
                        if journal.closed {
                            return None;
                        }
                        match cursor {
                            Some(seq)
                                if seq <= journal.sequence
                                    && seq.saturating_add(1)
                                        >= journal
                                            .events
                                            .front()
                                            .map_or(0, |item| item.sequence) =>
                            {
                                journal
                                    .events
                                    .iter()
                                    .find(|item| item.sequence > seq)
                                    .copied()
                            }
                            _ => Some(Change {
                                sequence: journal.sequence,
                                kind: "reset",
                                session: None,
                            }),
                        }
                    };
                    if let Some(change) = next {
                        let event = Event::default()
                            .id(format!("{}:{}", events.instance, change.sequence))
                            .json_data(change)
                            .expect("console change is serializable");
                        return Some((Ok(event), (events, receiver, Some(change.sequence))));
                    }
                    receiver.changed().await.ok()?;
                }
            },
        ))
        .keep_alive(KeepAlive::default())
    }
}

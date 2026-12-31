//! What a client is told while an operation runs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use harmonia_protocol::log::{
    Activity, ActivityResult, ActivityType, Field, LogMessage, Message, ResultType, StopActivity,
    Verbosity,
};
use store::{Event, StorePath};
use tokio::sync::mpsc;

/// The number of messages that wait for the client. After that, builders wait.
const WAITING: usize = 64;

/// Passes on the events of the operation that runs.
#[derive(Debug, Default)]
pub(super) struct Events(Mutex<State>);

/// The length of the longest line of a builder. A longer one arrives as several.
const MAX_LINE: usize = 1 << 16;

#[derive(Debug, Default)]
struct State {
    client: Option<mpsc::Sender<LogMessage>>,
    /// The number of the last activity.
    last: u64,
    /// The copies and the builds that run, with the last line of their output as far as it is there.
    running: HashMap<StorePath, (u64, Vec<u8>)>,
}

/// An operation about which the client is told.
#[derive(Debug)]
pub(super) struct Operation(Arc<Events>);

impl Drop for Operation {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.client = None;
        state.running.clear();
    }
}

impl Events {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the messages about the operation that begins, and what ends them when it is dropped.
    pub(super) fn begin(self: &Arc<Self>) -> (Operation, mpsc::Receiver<LogMessage>) {
        let (client, messages) = mpsc::channel(WAITING);
        self.state().client = Some(client);
        (Operation(self.clone()), messages)
    }

    /// Tells the client about `event`. This may wait, and is not called in an asynchronous runtime.
    pub(super) fn report(&self, event: Event<'_>) {
        let mut state = self.state();
        let State { client: Some(client), last, running } = &mut *state else { return };
        let client = client.clone();
        let mut messages = Vec::new();
        let line = |id, line: &[u8]| {
            LogMessage::Result(ActivityResult {
                fields: vec![Field::String(line.to_owned().into())],
                id,
                result_type: ResultType::BuildLogLine,
            })
        };
        match event {
            Event::Copying(path) | Event::Building(path) => {
                let is_build = matches!(event, Event::Building(_));
                let path_field = Field::String(path.to_string().into());
                let empty = || Field::String(Vec::new().into());
                *last += 1;
                running.insert(path.clone(), (*last, Vec::new()));
                messages.push(LogMessage::StartActivity(Activity {
                    // After the path of a build come the machine, and the number of the repetition
                    // with that of all. After the path of a copy come the two stores.
                    fields: if is_build {
                        vec![path_field, empty(), Field::Int(1), Field::Int(1)]
                    } else {
                        vec![path_field, empty(), empty()]
                    },
                    id: *last,
                    level: Verbosity::Info,
                    parent: 0,
                    text: format!(
                        "{} '{path}'",
                        if is_build { "building" } else { "copying path" }
                    )
                    .into(),
                    activity_type: if is_build {
                        ActivityType::Build
                    } else {
                        ActivityType::CopyPath
                    },
                }));
            }
            Event::Output(path, output) => {
                let Some((id, rest)) = running.get_mut(path) else { return };
                rest.extend(output);
                if let Some(end) = rest.iter().rposition(|&byte| byte == b'\n') {
                    messages
                        .extend(rest[..end].split(|&byte| byte == b'\n').map(|it| line(*id, it)));
                    rest.drain(..=end);
                }
                while rest.len() >= MAX_LINE {
                    messages.push(line(*id, &rest[..MAX_LINE]));
                    rest.drain(..MAX_LINE);
                }
            }
            Event::Done(path) => {
                let Some((id, rest)) = running.remove(path) else { return };
                if !rest.is_empty() {
                    messages.push(line(id, &rest));
                }
                messages.push(LogMessage::StopActivity(StopActivity { id }));
            }
            Event::Message(text) => messages.push(LogMessage::Message(Message {
                level: Verbosity::Notice,
                text: text.to_owned().into(),
            })),
        }
        // Another thread may report meanwhile, but the lines of one builder stay in order, as one
        // thread reports them.
        drop(state);
        for message in messages {
            // The client may be gone, and then this process ends soon.
            let _ = client.blocking_send(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A builder may write without ever ending a line.
    #[test]
    fn a_long_line_arrives_in_parts() {
        let events = Arc::new(Events::default());
        let (operation, mut messages) = events.begin();
        let reading = std::thread::spawn(move || {
            let mut longest = 0;
            let mut sum = 0;
            while let Some(message) = messages.blocking_recv() {
                if let LogMessage::Result(result) = message
                    && let Some(Field::String(line)) = result.fields.first()
                {
                    longest = longest.max(line.len());
                    sum += line.len();
                }
            }
            (longest, sum)
        });
        let path = "/nix/store/00000000000000000000000000000000-a.drv".parse().unwrap();
        events.report(Event::Building(&path));
        for _ in 0..1000 {
            events.report(Event::Output(&path, &[b'x'; 1 << 12]));
            assert!(events.state().running[&path].1.capacity() <= 4 * MAX_LINE);
        }
        events.report(Event::Done(&path));
        drop(operation);
        let (longest, sum) = reading.join().unwrap();
        assert_eq!(sum, 1000 << 12);
        assert!(longest <= MAX_LINE);
    }
}

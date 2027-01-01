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

#[derive(Debug, Default)]
struct State {
    client: Option<mpsc::Sender<LogMessage>>,
    /// The number of the last activity.
    last: u64,
    /// The numbers of the copies and the builds that run.
    running: HashMap<StorePath, u64>,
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
        let message = match event {
            Event::Copying(path) | Event::Building(path) => {
                let is_build = matches!(event, Event::Building(_));
                let path_field = Field::String(path.to_string().into());
                let empty = || Field::String(Vec::new().into());
                *last += 1;
                running.insert(path.clone(), *last);
                LogMessage::StartActivity(Activity {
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
                })
            }
            Event::Output(path, line) => {
                let Some(&id) = running.get(path) else { return };
                LogMessage::Result(ActivityResult {
                    fields: vec![Field::String(line.to_owned().into())],
                    id,
                    result_type: ResultType::BuildLogLine,
                })
            }
            Event::Done(path) => {
                let Some(id) = running.remove(path) else { return };
                LogMessage::StopActivity(StopActivity { id })
            }
            Event::Message(text) => LogMessage::Message(Message {
                level: Verbosity::Notice,
                text: text.to_owned().into(),
            }),
        };
        // Another thread may report meanwhile, but the lines of one builder stay in order, as one
        // thread reports them.
        drop(state);
        // The client may be gone, and then this process ends soon.
        let _ = client.blocking_send(message);
    }
}

//! Archives between the asynchronous connection and the synchronous store.

use std::io::{self, Read, Write};
use std::pin::pin;

use bytes::Bytes;
use futures_util::{Stream, StreamExt as _, stream};
use harmonia_protocol::daemon::{AddToStoreItem, DaemonError, DaemonResult};
use harmonia_protocol::valid_path_info::ValidPathInfo;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, BufReader};
use tokio::sync::mpsc;
use tokio_util::io::StreamReader;

/// The number of parts that wait to be read or written.
const WAITING: usize = 8;

const BUFFER: usize = 1 << 16;

/// Part of what a client sends.
#[derive(Debug)]
pub(super) enum Part {
    /// What follows is the archive of this object.
    Object(Box<ValidPathInfo>),
    Data(Bytes),
    /// The rest cannot be read.
    Failure(DaemonError),
}

/// Sends the objects of `items` to `parts`, until nobody reads them any more.
pub(super) async fn send_objects<R: AsyncBufRead + Unpin>(
    items: impl Stream<Item = DaemonResult<AddToStoreItem<R>>>,
    parts: mpsc::Sender<Part>,
) {
    let mut items = pin!(items);
    while let Some(item) = items.next().await {
        let (part, reader) = match item {
            Ok(AddToStoreItem { info, reader }) => (Part::Object(Box::new(info)), Some(reader)),
            Err(error) => (Part::Failure(error), None),
        };
        if parts.send(part).await.is_err() {
            return;
        }
        let Some(reader) = reader else { return };
        send_data(reader, parts.clone()).await;
    }
}

/// Sends what `reader` contains to `parts`, until nobody reads it any more.
pub(super) async fn send_data(mut reader: impl AsyncBufRead + Unpin, parts: mpsc::Sender<Part>) {
    loop {
        let (part, length) = match reader.fill_buf().await {
            Ok([]) => return,
            Ok(data) => (Part::Data(Bytes::copy_from_slice(data)), data.len()),
            Err(error) => (Part::Failure(error.into()), 0),
        };
        if parts.send(part).await.is_err() || length == 0 {
            return;
        }
        reader.consume(length);
    }
}

/// Reads parts outside an asynchronous runtime.
#[derive(Debug)]
pub(super) struct Parts {
    receiver: mpsc::Receiver<Part>,
    /// The object that comes next.
    next: Option<Box<ValidPathInfo>>,
    data: Bytes,
}

impl Parts {
    pub(super) fn new() -> (mpsc::Sender<Part>, Self) {
        let (sender, receiver) = mpsc::channel(WAITING);
        (sender, Self { receiver, next: None, data: Bytes::new() })
    }

    /// The next object. What is left of the archive before it is skipped.
    pub(super) fn next_object(&mut self) -> io::Result<Option<ValidPathInfo>> {
        while self.next.is_none() && self.fill()? {
            self.data.clear();
        }
        Ok(self.next.take().map(|info| *info))
    }

    /// Waits for data. Returns whether there is more before the next object.
    fn fill(&mut self) -> io::Result<bool> {
        while self.data.is_empty() && self.next.is_none() {
            match self.receiver.blocking_recv() {
                None => return Ok(false),
                Some(Part::Object(info)) => self.next = Some(info),
                Some(Part::Data(data)) => self.data = data,
                Some(Part::Failure(error)) => return Err(io::Error::other(error)),
            }
        }
        Ok(!self.data.is_empty())
    }
}

/// Reads the archive of the current object.
impl Read for Parts {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if !self.fill()? {
            return Ok(0);
        }
        let length = buffer.len().min(self.data.len());
        buffer[..length].copy_from_slice(&self.data.split_to(length));
        Ok(length)
    }
}

/// What `write` writes in a thread of its own. Its error is that of the reader.
pub(super) fn written_by(
    write: impl FnOnce(&mut (dyn Write + Send)) -> store::Result<()> + Send + 'static,
) -> impl AsyncBufRead + Send {
    struct Writer(mpsc::Sender<io::Result<Bytes>>);

    impl Write for Writer {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let part = Bytes::copy_from_slice(data);
            self.0.blocking_send(Ok(part)).map_err(|_| io::ErrorKind::BrokenPipe)?;
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let (sender, mut parts) = mpsc::channel(WAITING);
    tokio::task::spawn_blocking(move || {
        if let Err(error) = write(&mut Writer(sender.clone())) {
            let _ = sender.blocking_send(Err(io::Error::other(error)));
        }
    });
    let parts = stream::poll_fn(move |context| parts.poll_recv(context));
    BufReader::with_capacity(BUFFER, StreamReader::new(parts))
}

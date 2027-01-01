//! A server for tests.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;

pub(crate) const NOT_FOUND: &str = "404 Not Found";

/// Answers requests over HTTP until the process ends, and returns the address. `answer` has the contents of a path, or
/// the status of an error.
#[expect(clippy::unwrap_used, reason = "a failure is a panic")]
pub(crate) fn serve(
    answer: impl Fn(&str) -> Result<Vec<u8>, &'static str> + Send + Sync + 'static,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, answer) = (stream.unwrap(), answer.clone());
            thread::spawn(move || {
                let mut lines = BufReader::new(&stream).lines();
                let request = lines.next().unwrap().unwrap();
                while !lines.next().unwrap().unwrap().is_empty() {}
                let answer = answer(request.split(' ').nth(1).unwrap());
                let (status, body) = answer.map_or_else(|it| (it, vec![]), |it| ("200 OK", it));
                let length = body.len();
                let head = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n"
                );
                // The client may not want the whole body.
                let _ = stream.write_all(&[head.as_bytes(), &body].concat());
            });
        }
    });
    address
}

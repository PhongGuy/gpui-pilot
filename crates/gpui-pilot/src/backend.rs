//! The request-reply exchange with a launched host over its Unix socket.

use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use gpui_pilot_protocol::{BackendFrame, ClientFrame, Outcome, Request};

#[derive(Debug, PartialEq)]
pub(crate) enum BackendError {
    /// The host closed the socket, or a write failed: it has exited or is exiting.
    Closed,
    /// No reply within the limit; the host is still connected.
    Timeout,
    /// A line that is not a `BackendFrame`.
    Malformed(String),
    /// The stream can no longer be trusted (a request half sent, or a frame past the cap), so
    /// the connection was shut down; the text says which. Every later call is `Closed`.
    Stalled(&'static str),
}

/// What a half-sent request means: the host no longer drains its socket.
const STOPPED_READING: &str = "the host stopped reading";
/// What an oversized reply means, whether or not its newline ever came.
const FRAME_TOO_LARGE: &str = "the host sent a frame over the size limit";
/// The most bytes one reply frame may hold.
const MAX_FRAME: usize = 64 * 1024 * 1024;
const READ_CHUNK: usize = 64 * 1024;

/// A socket timeout or an interrupted call: the caller's deadline check decides what follows.
fn retry(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

pub(crate) struct Backend {
    stream: UnixStream,
    /// Reply bytes read but not yet answered for: whole lines of later frames and the start of
    /// an unfinished one; kept across a timeout.
    pending: Vec<u8>,
    /// How much of `pending` is already known to hold no newline.
    scanned: usize,
    next_id: u64,
    max_frame: usize,
    /// Set by a stall; the stream is shut down and never used again.
    broken: bool,
}

impl Backend {
    pub fn new(stream: UnixStream) -> std::io::Result<Backend> {
        Ok(Backend {
            stream,
            pending: Vec::new(),
            scanned: 0,
            next_id: 1,
            max_frame: MAX_FRAME,
            broken: false,
        })
    }

    /// A backend that refuses reply frames over `max_frame` bytes.
    #[cfg(test)]
    fn with_max_frame(stream: UnixStream, max_frame: usize) -> std::io::Result<Backend> {
        let mut backend = Backend::new(stream)?;
        backend.max_frame = max_frame;
        Ok(backend)
    }

    /// Sends `request` and waits for the reply carrying its id; `limit` covers the write and the
    /// read together. Replies to earlier requests that timed out arrive first and are discarded.
    pub fn call(&mut self, request: Request, limit: Duration) -> Result<Outcome, BackendError> {
        if self.broken {
            return Err(BackendError::Closed);
        }
        let id = self.next_id;
        self.next_id += 1;
        let deadline = Instant::now() + limit;
        let mut line =
            serde_json::to_vec(&ClientFrame::new(id, request)).map_err(|_| BackendError::Closed)?;
        line.push(b'\n');
        self.send(&line, deadline)?;
        loop {
            while let Some(frame) = self.next_line()? {
                let frame: BackendFrame = serde_json::from_slice(&frame)
                    .map_err(|e| BackendError::Malformed(e.to_string()))?;
                if frame.id == id {
                    return Ok(frame.outcome);
                }
            }
            self.fill(deadline)?;
        }
    }

    /// Writes all of `line` by `deadline`. Each write gets only the time left, so a host that
    /// drains slowly cannot restart the clock; a request cut off part-way is a stall.
    fn send(&mut self, line: &[u8], deadline: Instant) -> Result<(), BackendError> {
        let mut sent = 0;
        while sent < line.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(match sent {
                    0 => BackendError::Timeout,
                    _ => self.stall(STOPPED_READING),
                });
            }
            self.stream
                .set_write_timeout(Some(left))
                .map_err(|_| BackendError::Closed)?;
            match self.stream.write(&line[sent..]) {
                Ok(0) => return Err(BackendError::Closed),
                Ok(n) => sent += n,
                Err(e) if retry(&e) => {}
                Err(_) => return Err(BackendError::Closed),
            }
        }
        Ok(())
    }

    /// Takes the first whole line out of `pending`, leaving what follows it for later.
    fn next_line(&mut self) -> Result<Option<Vec<u8>>, BackendError> {
        let Some(at) = self.pending[self.scanned..]
            .iter()
            .position(|b| *b == b'\n')
        else {
            self.scanned = self.pending.len();
            return Ok(None);
        };
        let line: Vec<u8> = self.pending.drain(..=self.scanned + at).collect();
        self.scanned = 0;
        if line.len() > self.max_frame {
            return Err(self.stall(FRAME_TOO_LARGE));
        }
        Ok(Some(line))
    }

    /// Reads one chunk into `pending`, waiting no longer than `deadline`. An unfinished frame
    /// already past the cap is a stall; a timeout keeps the partial bytes for the next call.
    fn fill(&mut self, deadline: Instant) -> Result<(), BackendError> {
        if self.pending.len() > self.max_frame {
            return Err(self.stall(FRAME_TOO_LARGE));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(BackendError::Timeout);
        }
        self.stream
            .set_read_timeout(Some(left))
            .map_err(|_| BackendError::Closed)?;
        let mut chunk = [0u8; READ_CHUNK];
        match self.stream.read(&mut chunk) {
            Ok(0) => Err(BackendError::Closed),
            Ok(n) => {
                self.pending.extend_from_slice(&chunk[..n]);
                Ok(())
            }
            Err(e) if retry(&e) => Ok(()),
            Err(_) => Err(BackendError::Closed),
        }
    }

    /// Gives the connection up: the two ends no longer agree where a frame starts.
    fn stall(&mut self, why: &'static str) -> BackendError {
        self.broken = true;
        self.pending = Vec::new();
        self.scanned = 0;
        self.shutdown();
        BackendError::Stalled(why)
    }

    /// Shuts both directions down, so the host sees end of stream.
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Write};
    use std::thread;

    use gpui_pilot_protocol::{ClientFrame, Reply, read_line, write_line};

    /// A fake host on the other end of a socket pair, running `script` on its stream.
    fn fake_host(
        script: impl FnOnce(BufReader<UnixStream>, UnixStream) + Send + 'static,
    ) -> Backend {
        let (ours, theirs) = UnixStream::pair().unwrap();
        thread::spawn(move || {
            let reader = BufReader::new(theirs.try_clone().unwrap());
            script(reader, theirs);
        });
        Backend::new(ours).unwrap()
    }

    fn key() -> Request {
        Request::Key {
            keys: "escape".into(),
            settle_ms: 0,
            phase: None,
        }
    }

    #[test]
    fn a_reply_is_matched_to_its_request() {
        let mut backend = fake_host(|mut reader, mut writer| {
            while let Some(frame) = read_line::<ClientFrame>(&mut reader).unwrap() {
                let outcome = Outcome::Ok(Reply::Key {
                    settled: frame.id == 2,
                    held: Vec::new(),
                });
                write_line(&mut writer, &BackendFrame::new(frame.id, outcome)).unwrap();
            }
        });
        let limit = Duration::from_secs(5);
        assert_eq!(
            backend.call(key(), limit),
            Ok(Outcome::Ok(Reply::Key {
                settled: false,
                held: Vec::new()
            }))
        );
        assert_eq!(
            backend.call(key(), limit),
            Ok(Outcome::Ok(Reply::Key {
                settled: true,
                held: Vec::new()
            }))
        );
    }

    #[test]
    fn a_late_reply_is_discarded_after_a_timeout() {
        let mut backend = fake_host(|mut reader, mut writer| {
            let first: ClientFrame = read_line(&mut reader).unwrap().unwrap();
            let second: ClientFrame = read_line(&mut reader).unwrap().unwrap();
            for (id, settled) in [(first.id, false), (second.id, true)] {
                let outcome = Outcome::Ok(Reply::Key {
                    settled,
                    held: Vec::new(),
                });
                write_line(&mut writer, &BackendFrame::new(id, outcome)).unwrap();
            }
            thread::sleep(Duration::from_millis(200));
        });
        assert_eq!(
            backend.call(key(), Duration::from_millis(50)),
            Err(BackendError::Timeout)
        );
        let outcome = backend.call(key(), Duration::from_secs(5));
        assert_eq!(
            outcome,
            Ok(Outcome::Ok(Reply::Key {
                settled: true,
                held: Vec::new()
            }))
        );
    }

    #[test]
    fn a_partial_line_survives_a_timeout() {
        let mut backend = fake_host(|mut reader, mut writer| {
            let first: ClientFrame = read_line(&mut reader).unwrap().unwrap();
            let line = format!(
                "{{\"id\":{},\"outcome\":{{\"ok\":{{\"op\":\"key\",\"settled\":false}}}}}}\n",
                first.id
            );
            let (head, tail) = line.split_at(10);
            writer.write_all(head.as_bytes()).unwrap();
            thread::sleep(Duration::from_millis(150));
            writer.write_all(tail.as_bytes()).unwrap();
            let second: ClientFrame = read_line(&mut reader).unwrap().unwrap();
            let outcome = Outcome::Ok(Reply::Key {
                settled: true,
                held: Vec::new(),
            });
            write_line(&mut writer, &BackendFrame::new(second.id, outcome)).unwrap();
            thread::sleep(Duration::from_millis(200));
        });
        assert_eq!(
            backend.call(key(), Duration::from_millis(50)),
            Err(BackendError::Timeout)
        );
        let outcome = backend.call(key(), Duration::from_secs(5));
        assert_eq!(
            outcome,
            Ok(Outcome::Ok(Reply::Key {
                settled: true,
                held: Vec::new()
            }))
        );
    }

    /// Runs `calls` on `backend` off the test thread, so a blocked call fails the test instead
    /// of hanging it. Returns each call's result and how long it took.
    fn bounded(
        mut backend: Backend,
        calls: Vec<(Request, Duration)>,
    ) -> Vec<(Result<Outcome, BackendError>, Duration)> {
        let (done, wait) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let results: Vec<_> = calls
                .into_iter()
                .map(|(request, limit)| {
                    let started = Instant::now();
                    (backend.call(request, limit), started.elapsed())
                })
                .collect();
            let _ = done.send(results);
        });
        wait.recv_timeout(Duration::from_secs(5))
            .expect("Backend::call blocked past its limit")
    }

    #[test]
    fn a_request_to_a_host_that_stopped_reading_stalls_and_closes() {
        // The peer stays open and unread, so the request fills the socket buffer and stops.
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let big = Request::Clipboard {
            set: Some("x".repeat(1024 * 1024)),
            settle_ms: 0,
        };
        let results = bounded(
            Backend::new(ours).unwrap(),
            vec![
                (big, Duration::from_millis(200)),
                (key(), Duration::from_secs(5)),
            ],
        );
        assert_eq!(results[0].0, Err(BackendError::Stalled(STOPPED_READING)));
        assert!(results[0].1 < Duration::from_secs(1), "{:?}", results[0].1);
        assert_eq!(results[1].0, Err(BackendError::Closed));
        assert!(results[1].1 < Duration::from_secs(1), "{:?}", results[1].1);
    }

    #[test]
    fn a_host_dripping_bytes_cannot_stretch_the_deadline() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let drip = thread::spawn(move || {
            for _ in 0..150 {
                if theirs.write_all(b"x").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let results = bounded(
            Backend::new(ours).unwrap(),
            vec![(key(), Duration::from_millis(200))],
        );
        assert_eq!(results[0].0, Err(BackendError::Timeout));
        assert!(results[0].1 < Duration::from_secs(1), "{:?}", results[0].1);
        drip.join().unwrap();
    }

    #[test]
    fn a_frame_over_the_cap_stalls_with_or_without_its_newline() {
        for end in ["", "\n"] {
            let (ours, mut theirs) = UnixStream::pair().unwrap();
            theirs
                .write_all(format!("{}{end}", "x".repeat(4096)).as_bytes())
                .unwrap();
            let results = bounded(
                Backend::with_max_frame(ours, 1024).unwrap(),
                vec![
                    (key(), Duration::from_secs(3)),
                    (key(), Duration::from_secs(3)),
                ],
            );
            assert_eq!(results[0].0, Err(BackendError::Stalled(FRAME_TOO_LARGE)));
            assert!(results[0].1 < Duration::from_secs(1), "{:?}", results[0].1);
            assert_eq!(results[1].0, Err(BackendError::Closed));
            drop(theirs);
        }
    }

    #[test]
    fn a_limit_spent_before_the_request_is_sent_leaves_the_stream_usable() {
        let mut backend = fake_host(|mut reader, mut writer| {
            while let Some(frame) = read_line::<ClientFrame>(&mut reader).unwrap() {
                let outcome = Outcome::Ok(Reply::Key {
                    settled: frame.id == 2,
                    held: Vec::new(),
                });
                write_line(&mut writer, &BackendFrame::new(frame.id, outcome)).unwrap();
            }
        });
        assert_eq!(
            backend.call(key(), Duration::ZERO),
            Err(BackendError::Timeout)
        );
        assert_eq!(
            backend.call(key(), Duration::from_secs(5)),
            Ok(Outcome::Ok(Reply::Key {
                settled: true,
                held: Vec::new()
            }))
        );
    }

    #[test]
    fn a_closed_socket_and_a_bad_frame_are_reported() {
        let mut closed = fake_host(|_, _| {});
        assert_eq!(
            closed.call(key(), Duration::from_secs(5)),
            Err(BackendError::Closed)
        );
        let mut junk = fake_host(|mut reader, mut writer| {
            let _: Option<ClientFrame> = read_line(&mut reader).unwrap();
            writer.write_all(b"{not json\n").unwrap();
            thread::sleep(Duration::from_millis(200));
        });
        assert!(matches!(
            junk.call(key(), Duration::from_secs(5)),
            Err(BackendError::Malformed(_))
        ));
    }
}

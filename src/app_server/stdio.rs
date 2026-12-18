//! stdio transport: one dedicated thread reads newline-delimited frames from
//! stdin, one writes them to stdout (plan §5.1). The async side only sees
//! channels.

use std::io::{self, BufRead, Write};
use tokio::sync::mpsc;

/// A request line may be at most this long; a longer one is read to its end,
/// dropped, and answered with `LIMIT_EXCEEDED`.
pub(crate) const LINE_LIMIT: usize = 64 * 1024 * 1024;

/// Outbound queue length. When the client stops reading, the writer blocks
/// on stdout, this queue fills, and senders wait; the session broadcast
/// keeps going and the forwarder that falls behind gets `Lagged`.
pub(crate) const OUTBOUND_CAPACITY: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Frame {
    Line(Vec<u8>),
    /// A line longer than the limit, with its length.
    Oversized(usize),
}

/// Reads one frame; `None` at end of input. A final line without a newline
/// still counts. Empty lines are skipped.
pub(crate) fn read_frame(reader: &mut impl BufRead, limit: usize) -> io::Result<Option<Frame>> {
    let mut line = Vec::new();
    let mut length = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(match length {
                0 => None,
                _ if length > limit => Some(Frame::Oversized(length)),
                _ => Some(Frame::Line(line)),
            });
        }
        let (chunk, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(end) => (&available[..end], Some(end + 1)),
            None => (available, None),
        };
        length += chunk.len();
        if length <= limit {
            line.extend_from_slice(chunk);
        } else {
            line = Vec::new();
        }
        let consumed = done.unwrap_or(available.len());
        reader.consume(consumed);
        if done.is_some() {
            if length == 0 {
                continue;
            }
            return Ok(Some(if length > limit {
                Frame::Oversized(length)
            } else {
                Frame::Line(line)
            }));
        }
    }
}

/// Starts the reader thread. The receiver ends (returns `None`) at stdin EOF
/// or a read error, which is reported on stderr.
pub(crate) fn spawn_reader() -> io::Result<mpsc::Receiver<Frame>> {
    let (sender, receiver) = mpsc::channel(64);
    std::thread::Builder::new()
        .name("app-server-stdin".into())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            loop {
                match read_frame(&mut stdin, LINE_LIMIT) {
                    Ok(Some(frame)) => {
                        if sender.blocking_send(frame).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        return;
                    }
                    Err(error) => {
                        eprintln!("[app-server] stdin read failed: {error}");
                        return;
                    }
                }
            }
        })?;
    Ok(receiver)
}

/// The writer thread; its result is the first write error, if any.
pub(crate) type Writer = std::thread::JoinHandle<io::Result<()>>;

/// Starts the writer thread; it ends when every sender is dropped. A write
/// error (the client closed stdout) is returned from the join.
pub(crate) fn spawn_writer() -> io::Result<(mpsc::Sender<Vec<u8>>, Writer)> {
    let (sender, mut receiver) = mpsc::channel::<Vec<u8>>(OUTBOUND_CAPACITY);
    let handle = std::thread::Builder::new()
        .name("app-server-stdout".into())
        .spawn(move || {
            let mut stdout = io::stdout().lock();
            while let Some(mut line) = receiver.blocking_recv() {
                line.push(b'\n');
                if let Err(error) = stdout.write_all(&line).and_then(|_| stdout.flush()) {
                    return Err(error);
                }
            }
            Ok(())
        })?;
    Ok((sender, handle))
}

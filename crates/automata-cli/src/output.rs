//! Writing to the terminal without panicking on a closed pipe.
//!
//! `println!` panics when the reader is gone, so `automata doctor --json | head -1`
//! prints one line and then reports `Broken pipe` as a panic. That is a bad
//! failure for two reasons: a panic is not an exit code, and the command had
//! already done its work. `head` closing the pipe is not an error in the
//! command that was being read.
//!
//! So every verb writes through these two functions. A broken pipe ends the
//! output silently and the process exits with the code the verb computed; any
//! other write failure is reported once, on stderr, and also does not panic,
//! because a verb that panics cannot report its exit code either.

use std::io::{ErrorKind, Write as _};

/// Whether a command prints human text or JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputFormat {
    /// Human-readable text.
    Text,
    /// JSON output.
    Json,
}

/// Write text to stdout, tolerating a reader that has gone away.
pub fn out(text: &str) {
    write(&mut std::io::stdout().lock(), text, SinkKind::Stdout);
}

/// Write text to stderr, tolerating a reader that has gone away.
pub fn err(text: &str) {
    write(&mut std::io::stderr().lock(), text, SinkKind::Stderr);
}

/// Write and flush, treating a closed pipe as the end of the output.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SinkKind {
    Stdout,
    Stderr,
}

fn write<W: std::io::Write>(sink: &mut W, text: &str, kind: SinkKind) {
    let mut buffered = std::io::BufWriter::new(sink);
    match buffered
        .write_all(text.as_bytes())
        .and_then(|()| buffered.flush())
    {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::BrokenPipe => {}
        Err(error) => {
            // Reporting a failure to report, without a panic: a write error
            // here must not become the exit code of a check that already
            // reached its verdict.
            if kind == SinkKind::Stdout {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "automata: cannot write to stdout: {error}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sink that refuses every write the way a closed pipe does.
    struct Closed;

    impl std::io::Write for Closed {
        fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(ErrorKind::BrokenPipe, "closed"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::new(ErrorKind::BrokenPipe, "closed"))
        }
    }

    /// A sink that counts the bytes it was given.
    #[derive(Default)]
    struct Sink(Vec<u8>);

    impl std::io::Write for Sink {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_pipe_is_not_a_panic() {
        // The assertion is that this returns at all; a panic would fail the
        // test by unwinding out of it.
        write(&mut Closed, "one line\n", SinkKind::Stdout);
    }

    #[test]
    fn the_text_reaches_the_sink() {
        let mut sink = Sink::default();
        write(&mut sink, "two\nlines\n", SinkKind::Stdout);
        assert_eq!(sink.0, b"two\nlines\n");
    }
}

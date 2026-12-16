#![cfg(feature = "rocksdb-store")]

use std::io::{self, Cursor, Read, Write};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::AsyncWrite;
use xrockscache::resp::{AsyncReader, AsyncWriter, Reader, Writer, MAX_BULK_BYTES};

#[test]
fn test_read_command_array() {
    let mut r = Reader::new(Cursor::new(b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\nv\r\n"));
    let args = r.read_command().unwrap().unwrap();
    assert_eq!(args, vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()]);
}

#[test]
fn test_writer() {
    let mut buf = Vec::new();
    {
        let mut w = Writer::new(&mut buf);
        w.simple_string("OK").unwrap();
        w.integer(3).unwrap();
        w.nil().unwrap();
        w.error("ERR bad\r\ninjected").unwrap();
        w.flush().unwrap();
    }
    assert_eq!(
        String::from_utf8(buf).unwrap(),
        "+OK\r\n:3\r\n$-1\r\n-ERR bad  injected\r\n"
    );
}

#[test]
fn test_reject_oversized_declarations() {
    let inputs = vec![
        "*9223372036854775807\r\n".to_string(),
        "*1025\r\n".to_string(),
        "*1\r\n$9223372036854775807\r\n".to_string(),
        format!("*1\r\n${}\r\n", MAX_BULK_BYTES + 1),
        "a".repeat(65537),
    ];
    for input in inputs {
        let mut r = Reader::new(Cursor::new(input.into_bytes()));
        assert!(r.read_command().is_err(), "oversized input accepted");
        r.close();
    }
}

#[test]
fn test_five_mib_value_request() {
    let v = vec![b'v'; 5 * 1024 * 1024];
    let k = vec![b'k'; 512 * 1024];
    let mut payload = Vec::new();
    payload.extend_from_slice(format!("*3\r\n$3\r\nSET\r\n${}\r\n", k.len()).as_bytes());
    payload.extend_from_slice(&k);
    payload.extend_from_slice(format!("\r\n${}\r\n", v.len()).as_bytes());
    payload.extend_from_slice(&v);
    payload.extend_from_slice(b"\r\n");

    let mut r = Reader::new(Cursor::new(payload));
    let args = r.read_command().unwrap().unwrap();
    assert_eq!(args.len(), 3);
    assert_eq!(args[1], k);
    assert_eq!(args[2], v);
}

#[test]
fn test_total_request_budget() {
    let bulk = format!("$1048576\r\n{}\r\n", "v".repeat(1_048_576));
    let req = format!("*9\r\n{}", bulk.repeat(9));
    let mut r = Reader::new(Cursor::new(req.into_bytes()));
    assert!(r.read_command().is_err());
}

#[test]
fn test_reader_releases_budget_between_commands() {
    let bulk = format!("$1048576\r\n{}\r\n", "v".repeat(1_048_576));
    let req = format!("*1\r\n{}*1\r\n$1\r\na\r\n", bulk);
    let mut r = Reader::new(Cursor::new(req.into_bytes()));
    assert!(r.read_command().unwrap().is_some());
    assert!(r.read_command().unwrap().is_some());
}

#[test]
fn test_reader_rejects_malformed_bulk_terminator() {
    let mut r = Reader::new(Cursor::new(b"*1\r\n$1\r\naX"));
    assert!(r.read_command().is_err());
}

#[test]
fn test_read_line_bounded_sync_infinite_stream() {
    // Unbounded stream without newline must fail immediately at MAX_LINE_BYTES instead of OOMing.
    let mut r = Reader::new(io::repeat(b'a'));
    let err = r.read_command().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // Array length line with no newline must also be bounded.
    let chain = Cursor::new(b"*").chain(io::repeat(b'9'));
    let mut r2 = Reader::new(chain);
    let err2 = r2.read_command().unwrap_err();
    assert_eq!(err2.kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn test_read_line_bounded_async_infinite_stream() {
    let mut r = AsyncReader::new(tokio::io::repeat(b'a'));
    let err = r.read_command().await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn test_writer_unbuffered() {
    let mut buf = Vec::new();
    {
        let mut w = Writer::unbuffered(&mut buf);
        w.array_len(2).unwrap();
        w.bulk_string("hello").unwrap();
        w.integer(-42).unwrap();
        w.simple_string("PONG").unwrap();
        w.nil().unwrap();
        w.error("ERR plain").unwrap();
        w.error("ERR with\r\nnewline").unwrap();
        w.flush().unwrap();
    }
    assert_eq!(
        String::from_utf8(buf).unwrap(),
        "*2\r\n$5\r\nhello\r\n:-42\r\n+PONG\r\n$-1\r\n-ERR plain\r\n-ERR with  newline\r\n"
    );
}

struct FailingWriter {
    fail_on_write: bool,
    fail_on_flush: bool,
}

impl Write for FailingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.fail_on_write {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.fail_on_flush {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "flush broken"))
        } else {
            Ok(())
        }
    }
}

impl AsyncWrite for FailingWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.fail_on_write {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "async write failed",
            )))
        } else {
            Poll::Ready(Ok(buf.len()))
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.fail_on_flush {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "async flush failed",
            )))
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[test]
fn test_sync_reader_inline_eof_and_malformed() {
    // Inline command + EOF
    let mut r = Reader::new(Cursor::new(b"PING hello\r\n"));
    let cmd = r.read_command().unwrap().unwrap();
    assert_eq!(cmd, vec![b"PING".to_vec(), b"hello".to_vec()]);
    assert!(r.read_command().unwrap().is_none());

    // Malformed cases
    for bad in [
        b"*abc\r\n".as_slice(),
        b"*-1\r\n",
        b"*1\r\n+notbulk\r\n",
        b"*1\r\n$abc\r\n",
        b"*1\r\n$-1\r\n",
        b"*",
        b"*1\r\n$",
    ] {
        let mut r = Reader::new(Cursor::new(bad));
        assert!(r.read_command().is_err(), "accepted {:?}", bad);
    }
}

#[test]
fn test_sync_writer_error_caching_and_into_inner() {
    let mut w = Writer::unbuffered(FailingWriter {
        fail_on_write: true,
        fail_on_flush: false,
    });
    assert!(w.err().is_none());
    assert!(w.simple_string("OK").is_err());
    assert!(w.err().is_some());
    // Subsequent calls return cached error
    assert!(w.simple_string("AGAIN").is_err());
    assert!(w.flush().is_err());

    let mut w2 = Writer::new(FailingWriter {
        fail_on_write: false,
        fail_on_flush: true,
    });
    w2.simple_string("OK").unwrap();
    assert!(w2.flush().is_err());
    assert!(w2.err().is_some());

    let w3 = Writer::new(Vec::<u8>::new());
    assert!(w3.into_inner().is_ok());
    let mut w4 = Writer::unbuffered(Vec::<u8>::new());
    w4.simple_string("OK").unwrap();
    assert_eq!(w4.into_inner().unwrap(), b"+OK\r\n");
}

#[tokio::test]
async fn test_async_reader_and_writer_full_paths() {
    // Valid array + inline + EOF
    let input = b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\nPING hi\r\n";
    let mut r = AsyncReader::new(Cursor::new(input.as_slice()));
    let c1 = r.read_command().await.unwrap().unwrap();
    assert_eq!(c1, vec![b"GET".to_vec(), b"k".to_vec()]);
    let c2 = r.read_command().await.unwrap().unwrap();
    assert_eq!(c2, vec![b"PING".to_vec(), b"hi".to_vec()]);
    assert!(r.read_command().await.unwrap().is_none());

    // Malformed async cases
    let too_big_bulk = format!("*1\r\n${}\r\n", MAX_BULK_BYTES + 1);
    for bad in [
        b"*abc\r\n".as_slice(),
        b"*1025\r\n",
        b"*1\r\n+notbulk\r\n",
        b"*1\r\n$abc\r\n",
        too_big_bulk.as_bytes(),
        b"*1\r\n$1\r\naX",
        b"*",
    ] {
        let mut r = AsyncReader::new(Cursor::new(bad));
        assert!(r.read_command().await.is_err(), "accepted {:?}", bad);
    }

    // AsyncWriter success & error caching
    let mut out = Vec::new();
    let mut aw = AsyncWriter::new(&mut out);
    aw.write_raw(b"+OK\r\n").await.unwrap();
    aw.error("ERR bad\r\nline").await.unwrap();
    aw.flush().await.unwrap();
    assert_eq!(out, b"+OK\r\n-ERR bad  line\r\n");

    let mut aw_fail = AsyncWriter::new(FailingWriter {
        fail_on_write: false,
        fail_on_flush: true,
    });
    aw_fail.write_raw(b"+OK\r\n").await.unwrap();
    assert!(aw_fail.flush().await.is_err());
    assert!(aw_fail.write_raw(b"+NO\r\n").await.is_err());
    assert!(aw_fail.flush().await.is_err());

    let mut aw_write_fail = AsyncWriter::new(FailingWriter {
        fail_on_write: true,
        fail_on_flush: false,
    });
    // Write > 64KiB so BufWriter flushes underlying write immediately
    let big = vec![b'x'; 70 * 1024];
    assert!(aw_write_fail.write_raw(&big).await.is_err());
}

#[tokio::test]
async fn test_non_utf8_headers_and_global_memory_budget_exhaustion() {
    // Non-UTF8 array length & bulk length (sync and async)
    let mut r1 = Reader::new(Cursor::new(b"*\xff\r\n".as_slice()));
    assert!(r1.read_command().is_err());
    let mut r2 = Reader::new(Cursor::new(b"*1\r\n$\xff\r\n".as_slice()));
    assert!(r2.read_command().is_err());

    let mut ar1 = AsyncReader::new(Cursor::new(b"*\xff\r\n".as_slice()));
    assert!(ar1.read_command().await.is_err());
    let mut ar2 = AsyncReader::new(Cursor::new(b"*1\r\n$\xff\r\n".as_slice()));
    assert!(ar2.read_command().await.is_err());

    // Exhaust global 64MiB BUFFERED_BYTES across multiple concurrent readers, then release cleanly.
    let chunk_size = 5 * 1024 * 1024;
    let mut payload = format!("*1\r\n${}\r\n", chunk_size).into_bytes();
    payload.resize(payload.len() + chunk_size, b'a');
    payload.extend_from_slice(b"\r\n");

    let mut readers = Vec::new();
    let mut hit_oom = false;
    for _ in 0..8 {
        let mut r = Reader::new(Cursor::new(payload.clone()));
        match r.read_command() {
            Ok(Some(_)) => readers.push(r),
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => {
                hit_oom = true;
                break;
            }
            other => panic!("unexpected result: {:?}", other),
        }
    }
    assert!(hit_oom, "expected global request memory budget exhaustion");
    for mut r in readers {
        r.close();
    }
    // Budget must be fully released after closing readers.
    let mut ok_reader = Reader::new(Cursor::new(b"*1\r\n$4\r\nPING\r\n".as_slice()));
    assert!(ok_reader.read_command().unwrap().is_some());
}

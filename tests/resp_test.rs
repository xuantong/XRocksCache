#![cfg(feature = "rocksdb-store")]

use std::io::{self, Cursor, Read};

use xrockscache::resp::{AsyncReader, Reader, Writer, MAX_BULK_BYTES};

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

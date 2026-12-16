use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::sync::atomic::{AtomicI64, Ordering};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_ARGUMENTS: usize = 1024;
pub const MAX_BULK_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_BUFFERED_BYTES: i64 = 64 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 4096;

static BUFFERED_BYTES: AtomicI64 = AtomicI64::new(0);

fn reserve_budget(reserved: &mut i64, n: i64) -> io::Result<()> {
    if *reserved + n > 2 * (MAX_REQUEST_BYTES as i64) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request too large",
        ));
    }
    let prev = BUFFERED_BYTES.fetch_add(n, Ordering::SeqCst);
    if prev + n > MAX_BUFFERED_BYTES {
        BUFFERED_BYTES.fetch_sub(n, Ordering::SeqCst);
        return Err(io::Error::new(
            io::ErrorKind::OutOfMemory,
            "request memory budget exhausted",
        ));
    }
    *reserved += n;
    Ok(())
}

fn release_budget(reserved: &mut i64) {
    if *reserved != 0 {
        BUFFERED_BYTES.fetch_sub(*reserved, Ordering::SeqCst);
        *reserved = 0;
    }
}

/// Synchronous RESP2 command reader with per-connection and global memory budgets.
pub struct Reader<R: Read> {
    r: BufReader<R>,
    reserved: i64,
}

impl<R: Read> Reader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            r: BufReader::with_capacity(64 * 1024, inner),
            reserved: 0,
        }
    }

    pub fn close(&mut self) {
        release_budget(&mut self.reserved);
    }

    pub fn read_command(&mut self) -> io::Result<Option<Vec<Vec<u8>>>> {
        self.close();

        let mut first = [0u8; 1];
        match self.r.read(&mut first)? {
            0 => return Ok(None),
            _ => {}
        }

        if first[0] != b'*' {
            let mut line = read_line_sync(&mut self.r)?;
            let mut full = Vec::with_capacity(1 + line.len());
            full.push(first[0]);
            full.append(&mut line);
            let text = String::from_utf8_lossy(&full);
            let args: Vec<Vec<u8>> = text
                .split_whitespace()
                .map(|s| s.as_bytes().to_vec())
                .collect();
            return Ok(Some(args));
        }

        let line = read_line_sync(&mut self.r)?;
        let n_str = std::str::from_utf8(&line)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid array length"))?;
        let n: isize = n_str
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid array length"))?;
        if n < 0 || (n as usize) > MAX_ARGUMENTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid array length",
            ));
        }

        let count = n as usize;
        let mut args = Vec::with_capacity(count);
        for _ in 0..count {
            let mut prefix = [0u8; 1];
            self.r.read_exact(&mut prefix)?;
            if prefix[0] != b'$' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected bulk string",
                ));
            }
            let len_line = read_line_sync(&mut self.r)?;
            let len_str = std::str::from_utf8(&len_line).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid bulk string length")
            })?;
            let size: isize = len_str.parse().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid bulk string length")
            })?;
            if size < 0 || (size as usize) > MAX_BULK_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid bulk string length",
                ));
            }
            let size = size as usize;
            reserve_budget(&mut self.reserved, (2 * (size + 2)) as i64)?;
            let mut buf = vec![0u8; size + 2];
            self.r.read_exact(&mut buf)?;
            if buf[size] != b'\r' || buf[size + 1] != b'\n' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid bulk string terminator",
                ));
            }
            buf.truncate(size);
            args.push(buf);
        }

        Ok(Some(args))
    }
}

impl<R: Read> Drop for Reader<R> {
    fn drop(&mut self) {
        self.close();
    }
}

fn read_line_sync<R: Read>(r: &mut BufReader<R>) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let n = r
        .by_ref()
        .take((MAX_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "unexpected EOF",
        ));
    }
    if line.len() > MAX_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "protocol line too long",
        ));
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(line)
}

/// Asynchronous RESP2 command reader for tokio TCP connections.
pub struct AsyncReader<R: AsyncRead + Unpin> {
    r: tokio::io::BufReader<R>,
    reserved: i64,
}

impl<R: AsyncRead + Unpin> AsyncReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            r: tokio::io::BufReader::with_capacity(64 * 1024, inner),
            reserved: 0,
        }
    }

    pub fn close(&mut self) {
        release_budget(&mut self.reserved);
    }

    pub async fn read_command(&mut self) -> io::Result<Option<Vec<Vec<u8>>>> {
        self.close();

        let mut first = [0u8; 1];
        match self.r.read(&mut first).await? {
            0 => return Ok(None),
            _ => {}
        }

        if first[0] != b'*' {
            let mut line = read_line_async(&mut self.r).await?;
            let mut full = Vec::with_capacity(1 + line.len());
            full.push(first[0]);
            full.append(&mut line);
            let text = String::from_utf8_lossy(&full);
            let args: Vec<Vec<u8>> = text
                .split_whitespace()
                .map(|s| s.as_bytes().to_vec())
                .collect();
            return Ok(Some(args));
        }

        let line = read_line_async(&mut self.r).await?;
        let n_str = std::str::from_utf8(&line)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid array length"))?;
        let n: isize = n_str
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid array length"))?;
        if n < 0 || (n as usize) > MAX_ARGUMENTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid array length",
            ));
        }

        let count = n as usize;
        let mut args = Vec::with_capacity(count);
        for _ in 0..count {
            let mut prefix = [0u8; 1];
            self.r.read_exact(&mut prefix).await?;
            if prefix[0] != b'$' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected bulk string",
                ));
            }
            let len_line = read_line_async(&mut self.r).await?;
            let len_str = std::str::from_utf8(&len_line).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid bulk string length")
            })?;
            let size: isize = len_str.parse().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid bulk string length")
            })?;
            if size < 0 || (size as usize) > MAX_BULK_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid bulk string length",
                ));
            }
            let size = size as usize;
            reserve_budget(&mut self.reserved, (2 * (size + 2)) as i64)?;
            let mut buf = vec![0u8; size + 2];
            self.r.read_exact(&mut buf).await?;
            if buf[size] != b'\r' || buf[size + 1] != b'\n' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid bulk string terminator",
                ));
            }
            buf.truncate(size);
            args.push(buf);
        }

        Ok(Some(args))
    }
}

impl<R: AsyncRead + Unpin> Drop for AsyncReader<R> {
    fn drop(&mut self) {
        self.close();
    }
}

async fn read_line_async<R: AsyncRead + Unpin>(
    r: &mut tokio::io::BufReader<R>,
) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let n = (&mut *r)
        .take((MAX_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut line)
        .await?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "unexpected EOF",
        ));
    }
    if line.len() > MAX_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "protocol line too long",
        ));
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(line)
}

enum WriterInner<W: Write> {
    Buffered(BufWriter<W>),
    Unbuffered(W),
}

impl<W: Write> Write for WriterInner<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            WriterInner::Buffered(w) => w.write(buf),
            WriterInner::Unbuffered(w) => w.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            WriterInner::Buffered(w) => w.flush(),
            WriterInner::Unbuffered(w) => w.flush(),
        }
    }
}

/// Synchronous RESP2 writer that caches the first I/O error.
pub struct Writer<W: Write> {
    w: WriterInner<W>,
    first_err: Option<io::Error>,
}

impl<W: Write> Writer<W> {
    pub fn new(inner: W) -> Self {
        Self {
            w: WriterInner::Buffered(BufWriter::with_capacity(64 * 1024, inner)),
            first_err: None,
        }
    }

    /// Creates a RESP2 writer that writes directly to `inner` without allocating an intermediate
    /// 64KiB buffer. Ideal when `inner` is already an in-memory buffer such as `&mut Vec<u8>`.
    pub fn unbuffered(inner: W) -> Self {
        Self {
            w: WriterInner::Unbuffered(inner),
            first_err: None,
        }
    }

    pub fn err(&self) -> Option<&io::Error> {
        self.first_err.as_ref()
    }

    fn write_all_checked(&mut self, data: &[u8]) -> io::Result<()> {
        if let Some(ref e) = self.first_err {
            return Err(io::Error::new(e.kind(), e.to_string()));
        }
        if let Err(e) = self.w.write_all(data) {
            let cloned = io::Error::new(e.kind(), e.to_string());
            self.first_err = Some(e);
            return Err(cloned);
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(ref e) = self.first_err {
            return Err(io::Error::new(e.kind(), e.to_string()));
        }
        if let Err(e) = self.w.flush() {
            let cloned = io::Error::new(e.kind(), e.to_string());
            self.first_err = Some(e);
            return Err(cloned);
        }
        Ok(())
    }

    pub fn simple_string(&mut self, s: &str) -> io::Result<()> {
        self.write_all_checked(b"+")?;
        self.write_all_checked(s.as_bytes())?;
        self.write_all_checked(b"\r\n")
    }

    pub fn error(&mut self, s: &str) -> io::Result<()> {
        self.write_all_checked(b"-")?;
        if s.bytes().any(|b| b == b'\r' || b == b'\n') {
            let sanitized = s.replace(['\r', '\n'], " ");
            self.write_all_checked(sanitized.as_bytes())?;
        } else {
            self.write_all_checked(s.as_bytes())?;
        }
        self.write_all_checked(b"\r\n")
    }

    pub fn integer(&mut self, v: i64) -> io::Result<()> {
        let mut buf = [0u8; 32];
        let mut cur = io::Cursor::new(&mut buf[..]);
        let _ = write!(cur, ":{}\r\n", v);
        let len = cur.position() as usize;
        self.write_all_checked(&buf[..len])
    }

    pub fn bulk_string(&mut self, s: &str) -> io::Result<()> {
        self.bulk_bytes(s.as_bytes())
    }

    pub fn bulk_bytes(&mut self, b: &[u8]) -> io::Result<()> {
        let mut buf = [0u8; 32];
        let mut cur = io::Cursor::new(&mut buf[..]);
        let _ = write!(cur, "${}\r\n", b.len());
        let len = cur.position() as usize;
        self.write_all_checked(&buf[..len])?;
        self.write_all_checked(b)?;
        self.write_all_checked(b"\r\n")
    }

    pub fn nil(&mut self) -> io::Result<()> {
        self.write_all_checked(b"$-1\r\n")
    }

    pub fn array_len(&mut self, n: usize) -> io::Result<()> {
        let mut buf = [0u8; 32];
        let mut cur = io::Cursor::new(&mut buf[..]);
        let _ = write!(cur, "*{}\r\n", n);
        let len = cur.position() as usize;
        self.write_all_checked(&buf[..len])
    }

    pub fn into_inner(self) -> io::Result<W> {
        match self.w {
            WriterInner::Buffered(bw) => bw.into_inner().map_err(|e| e.into_error()),
            WriterInner::Unbuffered(w) => Ok(w),
        }
    }
}

/// Asynchronous RESP2 writer for tokio connections.
pub struct AsyncWriter<W: AsyncWrite + Unpin> {
    w: tokio::io::BufWriter<W>,
    first_err: Option<io::Error>,
}

impl<W: AsyncWrite + Unpin> AsyncWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            w: tokio::io::BufWriter::with_capacity(64 * 1024, inner),
            first_err: None,
        }
    }

    async fn write_all_checked(&mut self, data: &[u8]) -> io::Result<()> {
        if let Some(ref e) = self.first_err {
            return Err(io::Error::new(e.kind(), e.to_string()));
        }
        if let Err(e) = self.w.write_all(data).await {
            let cloned = io::Error::new(e.kind(), e.to_string());
            self.first_err = Some(e);
            return Err(cloned);
        }
        Ok(())
    }

    pub async fn flush(&mut self) -> io::Result<()> {
        if let Some(ref e) = self.first_err {
            return Err(io::Error::new(e.kind(), e.to_string()));
        }
        if let Err(e) = self.w.flush().await {
            let cloned = io::Error::new(e.kind(), e.to_string());
            self.first_err = Some(e);
            return Err(cloned);
        }
        Ok(())
    }

    pub async fn write_raw(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_all_checked(data).await
    }

    pub async fn error(&mut self, s: &str) -> io::Result<()> {
        let sanitized = s.replace(['\r', '\n'], " ");
        self.write_all_checked(b"-").await?;
        self.write_all_checked(sanitized.as_bytes()).await?;
        self.write_all_checked(b"\r\n").await
    }
}

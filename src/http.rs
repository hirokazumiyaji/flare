//! One HTTP/1.1 request for each connection, to an emulator.
//!
//! Proxy settings are ignored and redirects are not followed, so the
//! credentials in a request reach no other host.

use std::fmt::{self, Display};
use std::io::{self, BufRead, BufReader, BufWriter, ErrorKind, Read, Take, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::services::{extract_host_and_port, validate_emulator_host};

/// Without it, an unreachable host fails after the minutes that the operating
/// system waits for an answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The status line and the headers together, or the line before a chunk.
const MAX_HEAD_BYTES: u64 = 64 * 1024;

pub(crate) struct Request<'a> {
    pub(crate) method: &'a str,
    /// The path and the query, with everything escaped that has to be.
    pub(crate) target: &'a str,
    pub(crate) headers: &'a [(String, String)],
    pub(crate) body: &'a [u8],
    /// The longest response body to accept. A longer one is not received.
    pub(crate) body_limit: Option<usize>,
}

#[derive(Debug)]
pub(crate) struct Response {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum HttpError {
    Connect {
        address: String,
        error: io::Error,
    },
    TimedOut,
    Interrupted {
        action: &'static str,
        error: io::Error,
    },
    InvalidResponse(String),
    BodyTooLarge {
        size: usize,
        max: usize,
    },
}

impl Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect { address, error } => {
                write!(f, "connection failed for {address}: {error}")
            }
            Self::TimedOut => write!(f, "operation timed out"),
            Self::Interrupted { action, error } => write!(f, "{action} failed: {error}"),
            Self::InvalidResponse(what) => write!(f, "response is invalid: {what}"),
            Self::BodyTooLarge { size, max } => {
                write!(f, "response body size exceeds limit: {size} (max {max})")
            }
        }
    }
}

/// The `host:port` of an emulator, which may be given as a URL.
pub(crate) fn emulator_address(host: &str) -> Result<&str, String> {
    let host = host.trim();
    let malformed = || format!("{host:?} (expected host:port)");
    if host.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return Err(malformed());
    }
    validate_emulator_host(host)?;
    let address = host.strip_prefix("http://").unwrap_or(host);
    let address = address.trim_end_matches('/');
    let (_, port) = extract_host_and_port(address)?;
    if port.is_none() || address.contains('/') {
        return Err(malformed());
    }
    Ok(address)
}

pub(crate) fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Whether something accepts connections at the address.
pub(crate) fn probe(address: &str) -> Result<(), HttpError> {
    connect(address, Some(Instant::now() + CONNECT_TIMEOUT)).map(drop)
}

/// The timeout is for everything from the connection to the last byte.
pub(crate) fn send(
    address: &str,
    timeout: Option<Duration>,
    request: &Request,
) -> Result<Response, HttpError> {
    let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
    let stream = connect(address, deadline)?;
    let mut connection = Connection { stream, deadline };
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Length: {}\r\n",
        request.method,
        request.target,
        request.body.len()
    );
    for (name, value) in request.headers {
        head.extend([name, ": ", value, "\r\n"]);
    }
    head.push_str("\r\n");
    // A small body goes out with the headers. On its own, it could have to wait
    // until the server has acknowledged them.
    let mut writer = BufWriter::new(&mut connection);
    writer
        .write_all(head.as_bytes())
        .and_then(|()| writer.write_all(request.body))
        .and_then(|()| writer.flush())
        .map_err(|error| interrupted("request", error))?;
    drop(writer);
    read_response(BufReader::new(connection), request.body_limit)
}

fn connect(address: &str, deadline: Option<Instant>) -> Result<TcpStream, HttpError> {
    let connect = || {
        let mut failure = io::Error::new(ErrorKind::InvalidInput, "the host did not resolve");
        for address in address.to_socket_addrs()? {
            let timeout = time_left(deadline)?.unwrap_or(CONNECT_TIMEOUT);
            match TcpStream::connect_timeout(&address, timeout.min(CONNECT_TIMEOUT)) {
                Ok(stream) => return Ok(stream),
                Err(error) => failure = error,
            }
        }
        Err(failure)
    };
    connect().map_err(|error| HttpError::Connect {
        address: address.to_string(),
        error,
    })
}

/// Everything that is sent and received has to fit into the time of the
/// request, not only each part of it.
struct Connection {
    stream: TcpStream,
    deadline: Option<Instant>,
}

impl Read for Connection {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(time_left(self.deadline)?)?;
        self.stream.read(buffer)
    }
}

impl Write for Connection {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(time_left(self.deadline)?)?;
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn time_left(deadline: Option<Instant>) -> io::Result<Option<Duration>> {
    let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
    match left {
        Some(Duration::ZERO) => Err(ErrorKind::TimedOut.into()),
        left => Ok(left),
    }
}

fn interrupted(action: &'static str, error: io::Error) -> HttpError {
    match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => HttpError::TimedOut,
        _ => HttpError::Interrupted { action, error },
    }
}

fn invalid(what: impl Display) -> HttpError {
    HttpError::InvalidResponse(what.to_string())
}

pub(crate) fn check_body_size(size: usize, limit: Option<usize>) -> Result<(), HttpError> {
    match limit {
        Some(max) if size > max => Err(HttpError::BodyTooLarge { size, max }),
        _ => Ok(()),
    }
}

/// Stops at the end of the response, as the server may keep the connection
/// open, or as soon as the body gets longer than `body_limit`.
fn read_response(
    mut reader: impl BufRead,
    body_limit: Option<usize>,
) -> Result<Response, HttpError> {
    let mut head = reader.by_ref().take(MAX_HEAD_BYTES);
    let status_line = read_line(&mut head)?;
    let mut words = status_line.split(' ');
    let version = words.next().filter(|word| word.starts_with("HTTP/"));
    let status = words.next().and_then(|word| word.parse().ok());
    let (Some(_), Some(status)) = (version, status) else {
        return Err(invalid(format!("status line {status_line:?}")));
    };
    let mut headers = vec![];
    loop {
        let line = read_line(&mut head)?;
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(invalid(format!("header {line:?}")));
        };
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    let body = read_body(reader, &headers, body_limit)?;
    Ok(Response {
        status,
        headers,
        body,
    })
}

fn read_body(
    mut reader: impl BufRead,
    headers: &[(String, String)],
    limit: Option<usize>,
) -> Result<Vec<u8>, HttpError> {
    let values = |name: &str| -> Vec<&str> {
        let same_name = headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name));
        same_name.map(|(_, value)| value.as_str()).collect()
    };
    let codings = values("Transfer-Encoding");
    let lengths = values("Content-Length");
    let mut body = vec![];
    match (&codings[..], &lengths[..]) {
        ([], []) => {
            let most = limit.map_or(u64::MAX, |max| (max as u64).saturating_add(1));
            let rest = reader.take(most).read_to_end(&mut body);
            rest.map_err(|error| interrupted("response read", error))?;
            check_body_size(body.len(), limit)?;
        }
        ([], [length]) => {
            let length = length
                .parse()
                .map_err(|error| invalid(format!("Content-Length {length:?}: {error}")))?;
            read_exactly(&mut reader, length, limit, &mut body)?;
        }
        ([], _) => return Err(invalid("more than one Content-Length header")),
        ([coding], _) if coding.eq_ignore_ascii_case("chunked") => loop {
            let line = read_line(&mut reader.by_ref().take(MAX_HEAD_BYTES))?;
            let size = line.split(';').next().unwrap_or_default().trim();
            let size = usize::from_str_radix(size, 16)
                .map_err(|error| invalid(format!("chunk size {size:?}: {error}")))?;
            if size == 0 {
                break;
            }
            read_exactly(&mut reader, size, limit, &mut body)?;
            if !read_line(&mut reader.by_ref().take(MAX_HEAD_BYTES))?.is_empty() {
                return Err(invalid("a chunk is longer than its size"));
            }
        },
        _ => {
            let codings = codings.join(", ");
            return Err(invalid(format!(
                "unsupported Transfer-Encoding {codings:?}"
            )));
        }
    }
    Ok(body)
}

fn read_line(reader: &mut Take<impl BufRead>) -> Result<String, HttpError> {
    let mut line = vec![];
    reader
        .read_until(b'\n', &mut line)
        .map_err(|error| interrupted("response read", error))?;
    if line.pop() != Some(b'\n') {
        return Err(match reader.limit() {
            0 => invalid(format!("more than {MAX_HEAD_BYTES} bytes of headers")),
            _ => invalid("it is incomplete"),
        });
    }
    if line.pop() != Some(b'\r') {
        return Err(invalid("a line does not end with CRLF"));
    }
    String::from_utf8(line).map_err(invalid)
}

/// Add the next `length` bytes to `body`.
fn read_exactly(
    reader: &mut impl BufRead,
    length: usize,
    limit: Option<usize>,
    body: &mut Vec<u8>,
) -> Result<(), HttpError> {
    let expected = body.len().saturating_add(length);
    check_body_size(expected, limit)?;
    reader
        .take(length as u64)
        .read_to_end(body)
        .map_err(|error| interrupted("response read", error))?;
    match body.len() == expected {
        true => Ok(()),
        false => Err(invalid("it is incomplete")),
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};

    use super::*;

    const CHUNKED: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";

    #[test]
    fn the_body_ends_where_the_headers_say() {
        let accepted = [
            ("HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabcdef", "abcdef"),
            ("HTTP/1.1 200 OK\r\ncontent-length:3\r\n\r\nabcdef", "abc"),
            ("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", ""),
            ("HTTP/1.1 200 OK\r\n\r\nabc\r\n\r\ndef", "abc\r\n\r\ndef"),
            ("HTTP/1.0 200\r\n\r\n", ""),
            (
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\nA;x=y\r\n0123456789\r\n0\r\n\r\nrest",
                "abc0123456789",
            ),
            (
                "HTTP/1.1 200 OK\r\ntransfer-encoding:  CHUNKED \r\nContent-Length: 1\r\n\r\n2\r\n\r\n\r\n0\r\n",
                "\r\n",
            ),
        ];
        for (raw, body) in accepted {
            // The network decides in which pieces a response arrives.
            for capacity in 1..=raw.len() {
                let pieces = BufReader::with_capacity(capacity, raw.as_bytes());
                let response = read_response(pieces, None).unwrap();
                assert_eq!(response.status, 200, "{raw:?}");
                assert_eq!(response.body, body.as_bytes(), "{raw:?}");
            }
        }
    }

    #[test]
    fn a_response_that_ends_too_early_is_incomplete() {
        for raw in [
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n",
        ] {
            for end in 0..raw.len() {
                let error = read_response(&raw.as_bytes()[..end], None).unwrap_err();
                assert!(
                    error.to_string().ends_with("it is incomplete"),
                    "{end} {error}"
                );
            }
            read_response(raw.as_bytes(), None).unwrap();
        }
    }

    #[test]
    fn a_malformed_response_is_an_error() {
        let long = format!("HTTP/1.1 200 OK\r\nX: {}", "x".repeat(64 * 1024));
        for (raw, message) in [
            (
                "SSH-2.0-OpenSSH\r\n\r\n",
                r#"status line "SSH-2.0-OpenSSH""#,
            ),
            ("HTTP/1.1 OK\r\n\r\n", r#"status line "HTTP/1.1 OK""#),
            ("HTTP/1.1 200 OK\n\n", "a line does not end with CRLF"),
            ("HTTP/1.1 200 OK\r\nX\r\n\r\n", r#"header "X""#),
            (&long, "more than 65536 bytes of headers"),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n",
                r#"Content-Length "x": invalid digit found in string"#,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\ncontent-length: 2\r\n\r\nab",
                "more than one Content-Length header",
            ),
            (
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
                r#"unsupported Transfer-Encoding "gzip, chunked""#,
            ),
            (
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n",
                r#"unsupported Transfer-Encoding "gzip, chunked""#,
            ),
            (
                &format!("{CHUNKED}x\r\n"),
                r#"chunk size "x": invalid digit found in string"#,
            ),
            (
                &format!("{CHUNKED}3\r\nabcd\r\n"),
                "a chunk is longer than its size",
            ),
        ] {
            let error = read_response(raw.as_bytes(), None).unwrap_err();
            assert_eq!(error.to_string(), format!("response is invalid: {message}"));
        }
        let error = read_response(&b"HTTP/1.1 200 \xff\r\n\r\n"[..], None).unwrap_err();
        assert!(error.to_string().contains("invalid utf-8"), "{error}");
    }

    #[test]
    fn a_body_over_the_limit_is_refused() {
        for raw in [
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabcd",
            "HTTP/1.1 200 OK\r\n\r\nabcd",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n1\r\nd\r\n0\r\n",
        ] {
            let read = |limit| read_response(raw.as_bytes(), limit).map(|response| response.body);
            assert_eq!(read(None).unwrap(), b"abcd");
            assert_eq!(read(Some(4)).unwrap(), b"abcd");
            assert_eq!(read(Some(usize::MAX)).unwrap(), b"abcd");
            let error = read(Some(3)).unwrap_err().to_string();
            assert_eq!(error, "response body size exceeds limit: 4 (max 3)");
        }
        let huge = format!("{CHUNKED}1\r\na\r\n{:x}\r\n", usize::MAX);
        read_response(huge.as_bytes(), Some(3)).unwrap_err();
        read_response(huge.as_bytes(), None).unwrap_err();
    }

    /// A server that hands its only connection to `answer`.
    fn serve<T: Send + 'static>(
        answer: impl FnOnce(TcpStream) -> T + Send + 'static,
    ) -> (String, JoinHandle<T>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || answer(listener.accept().unwrap().0));
        (address, server)
    }

    const GET: Request = Request {
        method: "GET",
        target: "/o",
        headers: &[],
        body: &[],
        body_limit: None,
    };

    #[test]
    fn a_request_is_sent_and_its_response_is_received() {
        let (address, server) = serve(|mut stream| {
            let mut request = vec![0; 128];
            let length = stream.read(&mut request).unwrap();
            request.truncate(length);
            while !request.ends_with(b"\r\n\r\n\0\xff") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            stream
                .write_all(b"HTTP/1.1 201 Created\r\nX: y\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
            // The client does not wait for the end of the connection.
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            request
        });
        let request = Request {
            method: "POST",
            target: "/o?name=a",
            headers: &[("Content-Type".to_string(), "image/png".to_string())],
            body: &[0, 0xff],
            body_limit: None,
        };
        let response = send(&address, None, &request).unwrap();
        assert_eq!((response.status, &response.body[..]), (201, &b"ok"[..]));
        assert_eq!(response.headers[0], ("X".to_string(), "y".to_string()));
        let expected = format!(
            "POST /o?name=a HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Length: 2\r\nContent-Type: image/png\r\n\r\n"
        );
        let expected = [expected.as_bytes(), b"\0\xff"].concat();
        assert_eq!(server.join().unwrap(), expected);
    }

    #[test]
    fn a_request_has_one_deadline_for_all_that_it_receives() {
        let (address, server) = serve(|mut stream| {
            let mut sent = 0;
            while stream.write_all(b"HTTP/1.1 ").is_ok() && sent < 100 {
                thread::sleep(Duration::from_millis(20));
                sent += 1;
            }
            sent
        });
        let error = send(&address, Some(Duration::from_millis(100)), &GET).unwrap_err();
        assert!(matches!(error, HttpError::TimedOut), "{error}");
        assert!(server.join().unwrap() < 100);
    }

    #[test]
    fn a_request_that_the_server_does_not_read_times_out() {
        let (address, server) = serve(|stream| {
            thread::sleep(Duration::from_millis(200));
            drop(stream);
        });
        let body = &vec![0; 64 << 20];
        let request = Request { body, ..GET };
        let error = send(&address, Some(Duration::from_millis(50)), &request).unwrap_err();
        assert!(matches!(error, HttpError::TimedOut), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn a_body_over_the_limit_is_cut_off_while_it_is_received() {
        const REPLY: usize = 64 << 20;
        for framing in [
            "Content-Length: 67108864",
            "Transfer-Encoding: chunked",
            "X: y",
        ] {
            let (address, server) = serve(move |mut stream| {
                let head = format!("HTTP/1.1 200 OK\r\n{framing}\r\n\r\n");
                let chunk = [b"2000\r\n".as_slice(), &[b'x'; 0x2000], b"\r\n"].concat();
                let _ = stream.write_all(head.as_bytes());
                let mut sent = 0;
                while sent < REPLY && stream.write_all(&chunk).is_ok() {
                    sent += chunk.len();
                }
                sent
            });
            let body_limit = Some(1 << 20);
            let error = send(&address, None, &Request { body_limit, ..GET }).unwrap_err();
            let too_large = matches!(error, HttpError::BodyTooLarge { .. });
            assert!(too_large, "{framing}: {error}");
            assert!(server.join().unwrap() < REPLY, "{framing}");
        }
    }

    #[test]
    fn a_host_is_an_address_on_this_computer() {
        for (host, address) in [
            ("127.0.0.1:9199", "127.0.0.1:9199"),
            (" http://localhost:9199/ ", "localhost:9199"),
            ("[::1]:9199", "[::1]:9199"),
        ] {
            assert_eq!(emulator_address(host), Ok(address));
        }
        for (host, message) in [
            ("", "emulator host must not be empty"),
            ("https://localhost:9199", "must use http://"),
            ("localhost:9199/path", "expected host:port"),
            ("localhost:9199\r\nX: y", "expected host:port"),
            ("localhost", "expected host:port"),
            (
                "192.168.1.1:9199",
                "emulator host must be a loopback address",
            ),
        ] {
            let error = emulator_address(host).unwrap_err();
            assert!(error.contains(message), "{host:?}: {error}");
        }
    }
}

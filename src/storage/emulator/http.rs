//! One HTTP/1.1 request for each connection.

use std::error::Error;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Take, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use super::{check_body_size, StorageRequest, StorageResponse, StorageTransport};
use crate::storage::StorageError;

/// Without it, an unreachable host fails after the minutes that the operating
/// system waits for an answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The status line and the headers together, or the line before a chunk.
const MAX_HEAD_BYTES: u64 = 64 * 1024;

/// Minimal HTTP transport for `FIREBASE_STORAGE_EMULATOR_HOST` (which is an
/// HTTP endpoint, normally `127.0.0.1:9199`).
#[derive(Debug)]
pub struct HttpStorageTransport {
    address: String,
    timeout: Option<Duration>,
}

impl HttpStorageTransport {
    pub fn new(host: impl AsRef<str>) -> Result<Self, StorageError> {
        let host = host.as_ref().trim();
        if host.starts_with("https://") {
            return Err(StorageError::backend(
                "storage emulator host must use http:// (TLS is not supported by the local emulator transport)",
            ));
        }
        let address = host.strip_prefix("http://").unwrap_or(host);
        let address = address.trim_end_matches('/');
        if address.contains('/') || address.contains(char::is_control) {
            return Err(StorageError::backend(format!(
                "invalid storage emulator host: {host:?} (expected host:port)"
            )));
        }
        crate::services::validate_emulator_host(address)
            .map_err(|e| StorageError::backend(format!("storage emulator host is invalid: {e}")))?;
        Ok(Self {
            address: address.to_string(),
            timeout: Some(Duration::from_secs(30)),
        })
    }

    /// Verify that the configured emulator endpoint accepts TCP connections.
    pub fn probe(&self) -> Result<(), StorageError> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        self.connect(Some(deadline)).map(drop)
    }

    fn connect(&self, deadline: Option<Instant>) -> Result<TcpStream, StorageError> {
        let connect = || {
            let mut failure = io::Error::new(ErrorKind::InvalidInput, "the host did not resolve");
            for address in self.address.to_socket_addrs()? {
                let timeout = time_left(deadline)?.unwrap_or(CONNECT_TIMEOUT);
                match TcpStream::connect_timeout(&address, timeout.min(CONNECT_TIMEOUT)) {
                    Ok(stream) => return Ok(stream),
                    Err(error) => failure = error,
                }
            }
            Err(failure)
        };
        connect().map_err(|error| {
            StorageError::backend(format!(
                "storage emulator connection failed for {}: {error}",
                self.address
            ))
        })
    }
}

impl StorageTransport for HttpStorageTransport {
    fn send(&self, request: &StorageRequest) -> Result<StorageResponse, Box<dyn Error>> {
        let deadline = self
            .timeout
            .and_then(|timeout| Instant::now().checked_add(timeout));
        let stream = self.connect(deadline)?;
        let mut connection = Connection { stream, deadline };
        let mut head = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            request.method,
            request.target,
            self.address,
            request.body.len()
        );
        for (name, value) in &request.headers {
            head.extend([name, ": ", value, "\r\n"]);
        }
        head.push_str("\r\n");
        connection
            .write_all(head.as_bytes())
            .and_then(|()| connection.write_all(&request.body))
            .map_err(|error| io_error("request", error))?;
        let response = read_response(BufReader::new(connection), request.response_body_limit)?;
        Ok(response)
    }

    fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }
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

fn io_error(action: &str, error: io::Error) -> StorageError {
    StorageError::backend(match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            "storage emulator operation timed out".to_string()
        }
        _ => format!("storage emulator {action} failed: {error}"),
    })
}

fn invalid(what: impl std::fmt::Display) -> StorageError {
    StorageError::backend(format!("invalid storage emulator response: {what}"))
}

/// Stops at the end of the response, as the server may keep the connection
/// open, or as soon as the body gets longer than `body_limit`.
fn read_response(
    mut reader: impl BufRead,
    body_limit: Option<usize>,
) -> Result<StorageResponse, StorageError> {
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
    Ok(StorageResponse {
        status,
        headers,
        body,
    })
}

fn read_body(
    mut reader: impl BufRead,
    headers: &[(String, String)],
    limit: Option<usize>,
) -> Result<Vec<u8>, StorageError> {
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
            rest.map_err(|error| io_error("response read", error))?;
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

fn read_line(reader: &mut Take<impl BufRead>) -> Result<String, StorageError> {
    let mut line = vec![];
    reader
        .read_until(b'\n', &mut line)
        .map_err(|error| io_error("response read", error))?;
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
) -> Result<(), StorageError> {
    let expected = body.len().saturating_add(length);
    check_body_size(expected, limit)?;
    reader
        .take(length as u64)
        .read_to_end(body)
        .map_err(|error| io_error("response read", error))?;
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
                assert!(error.message.ends_with("it is incomplete"), "{end} {error}");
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
            let expected = format!("invalid storage emulator response: {message}");
            assert_eq!(error.message, expected);
        }
        let error = read_response(&b"HTTP/1.1 200 \xff\r\n\r\n"[..], None).unwrap_err();
        assert!(error.message.contains("invalid utf-8"), "{error}");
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
            assert_eq!(
                read(Some(3)).unwrap_err(),
                check_body_size(4, Some(3)).unwrap_err()
            );
        }
        let huge = format!("{CHUNKED}1\r\na\r\n{:x}\r\n", usize::MAX);
        read_response(huge.as_bytes(), Some(3)).unwrap_err();
        read_response(huge.as_bytes(), None).unwrap_err();
    }

    /// A server that hands its only connection to `answer`.
    fn serve<T: Send + 'static>(
        answer: impl FnOnce(TcpStream) -> T + Send + 'static,
    ) -> (HttpStorageTransport, JoinHandle<T>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || answer(listener.accept().unwrap().0));
        (HttpStorageTransport::new(address).unwrap(), server)
    }

    #[test]
    fn a_request_is_sent_and_its_response_is_received() {
        let (transport, server) = serve(|mut stream| {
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
        let mut request = StorageRequest::new("POST", "/o?name=a", vec![0, 0xff]);
        request.headers = vec![("Content-Type".to_string(), "image/png".to_string())];
        let response = transport.send(&request).unwrap();
        assert_eq!((response.status, &response.body[..]), (201, &b"ok"[..]));
        assert_eq!(response.header("x"), Some("y"));
        let expected = format!(
            "POST /o?name=a HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: 2\r\nContent-Type: image/png\r\n\r\n",
            transport.address
        );
        let expected = [expected.as_bytes(), b"\0\xff"].concat();
        assert_eq!(server.join().unwrap(), expected);
    }

    #[test]
    fn a_request_has_one_deadline_for_all_that_it_receives() {
        let (mut transport, server) = serve(|mut stream| {
            let mut sent = 0;
            while stream.write_all(b"HTTP/1.1 ").is_ok() && sent < 100 {
                thread::sleep(Duration::from_millis(20));
                sent += 1;
            }
            sent
        });
        transport.set_timeout(Some(Duration::from_millis(100)));
        let request = StorageRequest::new("GET", "/o", vec![]);
        let error = transport.send(&request).unwrap_err().to_string();
        assert_eq!(error, "storage emulator operation timed out");
        assert!(server.join().unwrap() < 100);
    }

    #[test]
    fn a_request_that_the_server_does_not_read_times_out() {
        let (mut transport, server) = serve(|stream| {
            thread::sleep(Duration::from_millis(200));
            drop(stream);
        });
        transport.set_timeout(Some(Duration::from_millis(50)));
        let request = StorageRequest::new("POST", "/o", vec![0; 64 << 20]);
        let error = transport.send(&request).unwrap_err().to_string();
        assert_eq!(error, "storage emulator operation timed out");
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
            let (transport, server) = serve(move |mut stream| {
                let head = format!("HTTP/1.1 200 OK\r\n{framing}\r\n\r\n");
                let chunk = [b"2000\r\n".as_slice(), &[b'x'; 0x2000], b"\r\n"].concat();
                let _ = stream.write_all(head.as_bytes());
                let mut sent = 0;
                while sent < REPLY && stream.write_all(&chunk).is_ok() {
                    sent += chunk.len();
                }
                sent
            });
            let mut request = StorageRequest::new("GET", "/o", vec![]);
            request.response_body_limit = Some(1 << 20);
            let error = transport.send(&request).unwrap_err().to_string();
            assert!(error.contains("exceeds limit"), "{framing}: {error}");
            assert!(server.join().unwrap() < REPLY, "{framing}");
        }
    }

    #[test]
    fn a_host_is_an_address_on_this_computer() {
        for (host, address) in [
            ("127.0.0.1:9199", "127.0.0.1:9199"),
            (" http://localhost:9199/ ", "localhost:9199"),
        ] {
            assert_eq!(HttpStorageTransport::new(host).unwrap().address, address);
        }
        for (host, message) in [
            ("", "emulator host must not be empty"),
            ("https://localhost:9199", "must use http://"),
            ("localhost:9199/path", "expected host:port"),
            ("localhost:9199\r\nX: y", "expected host:port"),
            (
                "192.168.1.1:9199",
                "emulator host must be a loopback address",
            ),
        ] {
            let error = HttpStorageTransport::new(host).unwrap_err();
            assert!(error.message.contains(message), "{host:?}: {error}");
        }
    }
}

//! One HTTP/1.1 request for each connection.

use std::error::Error;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use super::{
    HttpResponseRecv, StorageRequest, StorageResponse, StorageTransport,
    STORAGE_HEADER_ALLOWANCE_BYTES,
};
use crate::storage::StorageError;

/// Without it, an unreachable host fails after the minutes that the operating
/// system waits for an answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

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
        let limit = request.response_body_limit;
        let max_response = limit.map(|max| max.saturating_add(STORAGE_HEADER_ALLOWANCE_BYTES));
        let mut recv = HttpResponseRecv::new(limit);
        let mut buffer = [0; 8192];
        loop {
            let read = connection.read(&mut buffer);
            let read = read.map_err(|error| io_error("response read", error))?;
            if read == 0 || recv.push(&buffer[..read], max_response)? {
                break;
            }
        }
        Ok(recv.finish()?)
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

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};

    use super::*;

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

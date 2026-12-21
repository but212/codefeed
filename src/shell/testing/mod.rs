//! Test fixtures and temporary directory guard for shell unit tests.

use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use flate2::Compression;
use flate2::write::GzEncoder;
use tar::{Builder, EntryType};

mod temp_dir;
pub(super) use temp_dir::TempDirGuard;

#[cfg(any(unix, windows))]
pub(super) fn symlink_file(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(src, dst)
    }
}

/// Sample PAX global header record encoding a 40-hex commit SHA.
pub(super) const PAX_COMMENT: &[u8] = b"52 comment=c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n";

/// Builds a gzipped tarball by letting `fill` append entries, for cases that need raw entry headers.
pub(super) fn gzip_archive(fill: impl FnOnce(&mut Builder<&mut GzEncoder<Vec<u8>>>)) -> Vec<u8> {
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut tar = Builder::new(&mut gz);
        fill(&mut tar);
        tar.finish().unwrap();
    }
    gz.finish().unwrap()
}

/// Appends one tar entry with default mode `0o644` and a computed GNU header checksum.
pub(super) fn append_entry<W: Write>(
    tar: &mut Builder<W>,
    path: impl AsRef<Path>,
    body: &[u8],
    entry_type: EntryType,
) {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(entry_type);
    header.set_size(body.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, path, body).unwrap();
}

/// Builds a gzipped tarball from `(path, content, entry type)` triples.
pub(super) fn gzip_tarball(entries: &[(&str, &[u8], EntryType)]) -> Vec<u8> {
    gzip_archive(|tar| {
        for &(name, content, entry_type) in entries {
            append_entry(tar, name, content, entry_type);
        }
    })
}

/// Builds a raw HTTP/1.1 response with `Content-Length` and `Connection: close`.
pub(super) fn http_response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\n").into_bytes();
    for (name, value) in headers {
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    );
    out.extend_from_slice(body);
    out
}

/// Wraps gzipped tarball bytes in an HTTP 200 response.
pub(super) fn tarball_response(gz: &[u8]) -> Vec<u8> {
    http_response("200 OK", &[("Content-Type", "application/x-gzip")], gz)
}

pub(super) struct MockServer {
    port: u16,
    handle: thread::JoinHandle<Vec<String>>,
}

impl MockServer {
    pub(super) fn spawn<F>(expected_connections: usize, mut handler: F) -> Self
    where
        F: FnMut(usize, &str, u16) -> Vec<u8> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();
        listener.set_nonblocking(true).expect("set nonblocking");

        let handle = thread::spawn(move || {
            let mut recorded = Vec::new();
            let accept_timeout = Duration::from_secs(5);

            for index in 0..expected_connections {
                let deadline = Instant::now() + accept_timeout;
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                return recorded;
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => return recorded,
                    }
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));

                let mut req_buf = Vec::new();
                let mut temp = [0u8; 512];
                loop {
                    if req_buf.windows(4).any(|w| w == b"\r\n\r\n") || req_buf.len() > (8192 - 1) {
                        break;
                    }
                    match stream.read(&mut temp) {
                        Ok(0) => break,
                        Ok(n) => req_buf.extend_from_slice(&temp[..n]),
                        Err(ref e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut =>
                        {
                            break;
                        }
                        Err(_) => break,
                    }
                }

                let req_str = String::from_utf8_lossy(&req_buf).to_string();
                let response_bytes = handler(index, &req_str, port);
                recorded.push(req_str);
                if !response_bytes.is_empty() {
                    let _ = stream.write_all(&response_bytes);
                }
            }

            recorded
        });

        Self { port, handle }
    }

    pub(super) fn join(self) -> Vec<String> {
        self.handle.join().expect("mock server thread finish")
    }

    pub(super) fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

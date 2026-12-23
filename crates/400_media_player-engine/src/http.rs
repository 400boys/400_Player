//! 100% pure-Rust (`#![forbid(unsafe_code)]`) HTTP/1.1 streaming reader with `Range` random access,
//! read-ahead caching, redirect following, and `Transfer-Encoding: chunked` decoding.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;

use crate::container::MediaReader;
use crate::error::{EngineError, Result};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const READ_POLL_SLICE: Duration = Duration::from_millis(500);
const INITIAL_PROBE_WINDOW: usize = 64 * 1024;
const RANGE_CHUNK_SIZE: usize = 256 * 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_NON_RANGE_BYTES: usize = 256 << 20;
const RETRY_DELAY: Duration = Duration::from_millis(150);

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedUrl {
    host_header: String,
    addr: String,
    path: String,
}

fn parse_http_url(url: &str) -> Result<ParsedUrl> {
    let trimmed = url.trim();
    if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        return Err(EngineError::Open { input: url.to_owned(), reason: "HTTPS streams are not supported yet in standalone pure-Rust mode (only http:// is supported)".into() });
    }
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("http://") {
        return Err(EngineError::Open { input: url.to_owned(), reason: "only http:// network streams are supported in standalone mode".into() });
    }
    let rest = &trimmed[7..];
    let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if host_port.is_empty() || host_port.contains(['\r', '\n', ' ', '\t']) || path.contains(['\r', '\n', ' ', '\t']) {
        return Err(EngineError::Open { input: url.to_owned(), reason: "invalid HTTP URL".into() });
    }
    let (host_header, addr) = if host_port.starts_with('[') {
        match host_port.find(']') {
            Some(end) => {
                let host = &host_port[..=end];
                let port = &host_port[end + 1..];
                if port.is_empty() {
                    (host.to_owned(), format!("{host}:80"))
                } else if port.starts_with(':') && port[1..].chars().all(|c| c.is_ascii_digit()) && !port[1..].is_empty() {
                    (host_port.to_owned(), host_port.to_owned())
                } else {
                    return Err(EngineError::Open { input: url.to_owned(), reason: "invalid IPv6 port".into() });
                }
            }
            None => return Err(EngineError::Open { input: url.to_owned(), reason: "invalid IPv6 host".into() }),
        }
    } else if let Some((h, port)) = host_port.rsplit_once(':') {
        if h.is_empty() || port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return Err(EngineError::Open { input: url.to_owned(), reason: "invalid HTTP host/port".into() });
        }
        (host_port.to_owned(), host_port.to_owned())
    } else {
        (host_port.to_owned(), format!("{host_port}:80"))
    };
    Ok(ParsedUrl { host_header, addr, path: path.to_owned() })
}

fn resolve_redirect(base: &ParsedUrl, location: &str) -> Result<String> {
    let loc = location.trim();
    if loc.is_empty() || loc.contains(['\r', '\n']) {
        return Err(EngineError::Open { input: loc.to_owned(), reason: "invalid redirect location".into() });
    }
    if loc.len() >= 7 && loc[..7].eq_ignore_ascii_case("http://") {
        return Ok(loc.to_owned());
    }
    if loc.contains("://") {
        return Err(EngineError::Open { input: loc.to_owned(), reason: "redirect to unsupported scheme (only http:// is supported in standalone mode)".into() });
    }
    if loc.starts_with("//") {
        return Ok(format!("http:{loc}"));
    }
    if loc.starts_with('/') {
        return Ok(format!("http://{}{loc}", base.host_header));
    }
    let dir = match base.path.rfind('/') {
        Some(i) => &base.path[..=i],
        None => "/",
    };
    Ok(format!("http://{}{dir}{loc}", base.host_header))
}

struct HttpResponse {
    status: u16,
    status_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn connect_with_timeout(addr: &str, url_for_err: &str, stop: &AtomicBool) -> Result<TcpStream> {
    if stop.load(Ordering::Relaxed) {
        return Err(EngineError::Other("cancelled".into()));
    }
    let addrs: Vec<_> = addr.to_socket_addrs().map_err(|e| EngineError::Open { input: url_for_err.to_owned(), reason: e.to_string() })?.collect();
    if addrs.is_empty() {
        return Err(EngineError::Open { input: url_for_err.to_owned(), reason: "host resolved to no addresses".into() });
    }
    let mut last_err = None;
    for sock_addr in addrs {
        if stop.load(Ordering::Relaxed) {
            return Err(EngineError::Other("cancelled".into()));
        }
        match TcpStream::connect_timeout(&sock_addr, CONNECT_TIMEOUT) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(READ_POLL_SLICE));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                return Ok(stream);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(EngineError::Open { input: url_for_err.to_owned(), reason: last_err.map_or_else(|| "connection failed".into(), |e| e.to_string()) })
}

/// Reads from `stream` while checking `stop` every `READ_POLL_SLICE` so cancellation never blocks
/// for the full `IO_TIMEOUT`.
fn read_cancelable(stream: &mut TcpStream, dst: &mut [u8], stop: &AtomicBool, orig_url: &str) -> Result<usize> {
    let started = std::time::Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(EngineError::Other("cancelled".into()));
        }
        match stream.read(dst) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                if started.elapsed() >= IO_TIMEOUT {
                    return Err(EngineError::Open { input: orig_url.to_owned(), reason: "HTTP read timed out".into() });
                }
            }
            Err(e) => return Err(EngineError::Open { input: orig_url.to_owned(), reason: e.to_string() }),
        }
    }
}

fn perform_get(url: &ParsedUrl, orig_url: &str, range: Option<(u64, u64)>, stop: &AtomicBool) -> Result<HttpResponse> {
    let mut stream = connect_with_timeout(&url.addr, orig_url, stop)?;
    let mut req =
        format!("GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: 400_media_player/{}\r\nAccept: */*\r\nConnection: close\r\n", url.path, url.host_header, env!("CARGO_PKG_VERSION"));
    if let Some((start, end)) = range {
        req.push_str(&format!("Range: bytes={start}-{end}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| EngineError::Open { input: orig_url.to_owned(), reason: e.to_string() })?;

    let mut raw = Vec::with_capacity(16 * 1024);
    let mut chunk = [0u8; 16 * 1024];
    let mut hdr_end = None;
    while hdr_end.is_none() {
        let n = read_cancelable(&mut stream, &mut chunk, stop, orig_url)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = raw.array_windows::<4>().position(|w| w == b"\r\n\r\n") {
            hdr_end = Some(pos);
        } else if raw.len() > MAX_HEADER_BYTES {
            return Err(EngineError::Open { input: orig_url.to_owned(), reason: "HTTP response headers too large".into() });
        }
    }

    let Some(hdr_end) = hdr_end else {
        return Err(EngineError::Open { input: orig_url.to_owned(), reason: "invalid HTTP response".into() });
    };
    let hdr_text = String::from_utf8_lossy(&raw[..hdr_end]);
    let mut lines = hdr_text.split("\r\n");
    let status_line = lines.next().unwrap_or("").to_owned();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| EngineError::Open { input: orig_url.to_owned(), reason: format!("invalid HTTP status: {status_line}") })?;

    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }

    let mut body = raw[hdr_end + 4..].to_vec();
    let is_redirect = matches!(status, 301 | 302 | 303 | 307 | 308);
    if !is_redirect {
        let max_bytes = range.map_or(MAX_NON_RANGE_BYTES, |(s, e)| (e.saturating_sub(s) as usize).saturating_add(64 * 1024).min(MAX_NON_RANGE_BYTES));
        let content_len = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse::<usize>().ok());
        let is_chunked = headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked"));
        while body.len() < max_bytes {
            if let Some(cl) = content_len
                && !is_chunked
                && body.len() >= cl
            {
                body.truncate(cl);
                break;
            }
            let n = read_cancelable(&mut stream, &mut chunk, stop, orig_url)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        if is_chunked {
            body = decode_chunked(&body).ok_or_else(|| EngineError::Open { input: orig_url.to_owned(), reason: "malformed chunked HTTP body".into() })?;
        }
    }

    Ok(HttpResponse { status, status_line, headers, body })
}

/// Decodes an HTTP/1.1 `Transfer-Encoding: chunked` body.
fn decode_chunked(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        let rel = raw[i..].array_windows::<2>().position(|w| w == b"\r\n")?;
        let line = std::str::from_utf8(&raw[i..i + rel]).ok()?;
        let hex = line.split(';').next()?.trim();
        let len = usize::from_str_radix(hex, 16).ok()?;
        i += rel + 2;
        if len == 0 {
            return Some(out);
        }
        let end = i.checked_add(len)?;
        if end > raw.len() {
            return None;
        }
        out.extend_from_slice(&raw[i..end]);
        i = end;
        if raw.get(i..i + 2) != Some(b"\r\n") {
            return None;
        }
        i += 2;
    }
    Some(out)
}

/// Parses `Content-Range: bytes <start>-<end>/<total>` and returns `Some(total)` when known.
fn parse_content_range_total(header: &str) -> Option<u64> {
    let rest = header.trim().strip_prefix("bytes ")?;
    let (_, total_str) = rest.split_once('/')?;
    let total_str = total_str.trim();
    if total_str == "*" { None } else { total_str.parse::<u64>().ok() }
}

#[derive(Default)]
struct HttpCache {
    base: u64,
    data: Vec<u8>,
}

/// Random-access HTTP/1.1 streaming reader backed by `Range` requests and a read-ahead window cache.
pub struct HttpRangeReader {
    orig_url: String,
    url: ParsedUrl,
    len: u64,
    stop: Arc<AtomicBool>,
    cache: Mutex<HttpCache>,
}

impl std::fmt::Debug for HttpRangeReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRangeReader").field("url", &self.orig_url).field("len", &self.len).finish()
    }
}

impl HttpRangeReader {
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn read_at(&self, offset: u64, dst: &mut [u8]) -> io::Result<usize> {
        if offset >= self.len || dst.is_empty() {
            return Ok(0);
        }
        let wanted = (self.len - offset).min(dst.len() as u64) as usize;
        let mut cache = self.cache.lock();

        // Fast path: fully served from the cached read-ahead window.
        let cache_end = cache.base.saturating_add(cache.data.len() as u64);
        if offset >= cache.base && offset.saturating_add(wanted as u64) <= cache_end {
            let from = (offset - cache.base) as usize;
            dst[..wanted].copy_from_slice(&cache.data[from..from + wanted]);
            return Ok(wanted);
        }

        // Fetch a window covering at least `wanted` bytes (up to `RANGE_CHUNK_SIZE` read-ahead),
        // with one automatic retry on transient connection drops.
        let fetch_len = wanted.max(RANGE_CHUNK_SIZE).min((self.len - offset) as usize);
        let end_inclusive = offset + fetch_len as u64 - 1;
        let resp = match perform_get(&self.url, &self.orig_url, Some((offset, end_inclusive)), &self.stop) {
            Ok(r) => r,
            Err(_) if !self.stop.load(Ordering::Relaxed) => {
                std::thread::sleep(RETRY_DELAY);
                perform_get(&self.url, &self.orig_url, Some((offset, end_inclusive)), &self.stop).map_err(|e| io::Error::other(e.to_string()))?
            }
            Err(e) => return Err(io::Error::other(e.to_string())),
        };
        if resp.status != 206 && resp.status != 200 {
            return Err(io::Error::other(format!("HTTP range request failed: {}", resp.status_line)));
        }
        let body = if resp.status == 200 {
            // Server ignored Range and returned from offset 0: keep only a bounded window in cache.
            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            if start >= resp.body.len() {
                return Ok(0);
            }
            let keep = fetch_len.min(resp.body.len() - start);
            resp.body[start..start + keep].to_vec()
        } else {
            resp.body
        };

        let copied = wanted.min(body.len());
        dst[..copied].copy_from_slice(&body[..copied]);
        cache.base = offset;
        cache.data = body;
        Ok(copied)
    }
}

/// Opens an HTTP/1.1 URL as a streaming [`MediaReader`].
///
/// Uses `Range` requests (`MediaReader::Http`) whenever the server supports partial content so
/// large remote files are streamed on demand without loading their full payload into RAM; falls
/// back to a buffered `MediaReader::Memory` for non-rangeable responses (with chunked decoding).
pub(crate) fn open_http(url: &str, stop: Arc<AtomicBool>) -> Result<MediaReader> {
    let mut current_str = url.trim().to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let parsed = parse_http_url(&current_str)?;
        let resp = perform_get(&parsed, &current_str, Some((0, (INITIAL_PROBE_WINDOW - 1) as u64)), &stop)?;
        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            let loc = resp.header("location").ok_or_else(|| EngineError::Open { input: current_str.clone(), reason: "HTTP redirect without Location header".into() })?;
            current_str = resolve_redirect(&parsed, loc)?;
            continue;
        }
        if resp.status == 206
            && let Some(cr) = resp.header("content-range")
            && let Some(total) = parse_content_range_total(cr)
        {
            if total <= resp.body.len() as u64 {
                return Ok(MediaReader::from_vec(resp.body));
            }
            return Ok(MediaReader::Http(Arc::new(HttpRangeReader {
                orig_url: current_str,
                url: parsed,
                len: total,
                stop,
                cache: Mutex::new(HttpCache { base: 0, data: resp.body }),
            })));
        }
        if resp.status == 200 || resp.status == 206 {
            return Ok(MediaReader::from_vec(resp.body));
        }
        return Err(EngineError::Open { input: current_str, reason: resp.status_line });
    }
    Err(EngineError::Open { input: url.to_owned(), reason: "too many HTTP redirects".into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn parses_http_urls_and_rejects_injection() {
        let u = parse_http_url("HTTP://example.com:8080/video/test.mp4").unwrap();
        assert_eq!(u.host_header, "example.com:8080");
        assert_eq!(u.addr, "example.com:8080");
        assert_eq!(u.path, "/video/test.mp4");

        let v6 = parse_http_url("http://[::1]:9000/a.mkv").unwrap();
        assert_eq!(v6.addr, "[::1]:9000");

        let v6_def = parse_http_url("http://[::1]/a.mkv").unwrap();
        assert_eq!(v6_def.addr, "[::1]:80");

        assert!(parse_http_url("https://example.com/a.mp4").is_err());
        assert!(parse_http_url("http://example.com/a.mp4\r\nX-Inject: 1").is_err());
        assert!(parse_http_url("http://[::1/a.mp4").is_err());
    }

    #[test]
    fn resolves_redirects() {
        let base = parse_http_url("http://media.local:8080/dir/clip.mp4").unwrap();
        assert_eq!(resolve_redirect(&base, "/other.mp4").unwrap(), "http://media.local:8080/other.mp4");
        assert_eq!(resolve_redirect(&base, "next.mp4").unwrap(), "http://media.local:8080/dir/next.mp4");
        assert_eq!(resolve_redirect(&base, "http://cdn.local/v.mp4").unwrap(), "http://cdn.local/v.mp4");
        assert!(resolve_redirect(&base, "https://cdn.local/v.mp4").is_err());
    }

    #[test]
    fn decodes_chunked_transfer_encoding() {
        let raw = b"4;ext=1\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(raw).unwrap(), b"Wikipedia");
        assert!(decode_chunked(b"5\r\nabc").is_none());
    }

    #[test]
    fn parses_content_range_header() {
        assert_eq!(parse_content_range_total("bytes 0-65535/1048576"), Some(1_048_576));
        assert_eq!(parse_content_range_total("bytes 0-10/*"), None);
        assert_eq!(parse_content_range_total("invalid"), None);
    }

    #[test]
    fn streams_large_http_file_with_range_requests() {
        let payload: Vec<u8> = (0..(400 * 1024)).map(|i| (i % 251) as u8).collect();
        let server_data = payload.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let handle = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept() else { break };
                let mut req_buf = [0u8; 4096];
                let n = sock.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let range_line = req.lines().find(|l| l.to_ascii_lowercase().starts_with("range:")).unwrap();
                let spec = range_line.split_once("bytes=").unwrap().1.trim();
                let (s, e) = spec.split_once('-').unwrap();
                let start: usize = s.parse().unwrap();
                let end: usize = e.parse::<usize>().unwrap().min(server_data.len() - 1);
                let slice = &server_data[start..=end];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    server_data.len(),
                    slice.len()
                );
                let _ = sock.write_all(hdr.as_bytes());
                let _ = sock.write_all(slice);
            }
        });

        let url = format!("http://{addr}/movie.bin");
        let reader = open_http(&url, Arc::new(AtomicBool::new(false))).unwrap();
        assert!(matches!(reader, MediaReader::Http(_)));
        assert_eq!(reader.len(), payload.len() as u64);
        // Served from initial cached probe window (request #1).
        assert_eq!(reader.read_vec_at(100, 32), payload[100..132]);
        // Triggers a second Range request near the end of the file (request #2).
        let tail_off = 350 * 1024;
        assert_eq!(reader.read_vec_at(tail_off as u64, 64), payload[tail_off..tail_off + 64]);
        handle.join().unwrap();
    }

    #[test]
    fn follows_redirect_and_decodes_chunked_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept() else { break };
                let mut req_buf = [0u8; 4096];
                let n = sock.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                if req.starts_with("GET /old ") {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: /new\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes());
                } else {
                    let resp = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nHello\r\n6\r\n World\r\n0\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes());
                }
            }
        });

        let url = format!("http://{addr}/old");
        let reader = open_http(&url, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(reader.read_vec_at(0, 32), b"Hello World");
        handle.join().unwrap();
    }

    #[test]
    fn retries_transient_range_drop_and_honours_stop_cancellation() {
        let payload: Vec<u8> = (0..(320 * 1024)).map(|i| ((i * 7) % 251) as u8).collect();
        let server_data = payload.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for attempt in 0..3 {
                let Ok((mut sock, _)) = listener.accept() else { break };
                let mut req_buf = [0u8; 4096];
                let n = sock.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                if attempt == 1 {
                    drop(sock);
                    continue;
                }
                let range_line = req.lines().find(|l| l.to_ascii_lowercase().starts_with("range:")).unwrap();
                let spec = range_line.split_once("bytes=").unwrap().1.trim();
                let (s, e) = spec.split_once('-').unwrap();
                let start: usize = s.parse().unwrap();
                let end: usize = e.parse::<usize>().unwrap().min(server_data.len() - 1);
                let slice = &server_data[start..=end];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    server_data.len(),
                    slice.len()
                );
                let _ = sock.write_all(hdr.as_bytes());
                let _ = sock.write_all(slice);
            }
        });

        let url = format!("http://{addr}/retry.bin");
        let reader = open_http(&url, Arc::new(AtomicBool::new(false))).unwrap();
        let tail = 280 * 1024;
        assert_eq!(reader.read_vec_at(tail as u64, 32), payload[tail..tail + 32]);
        handle.join().unwrap();

        let stall_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stall_addr = stall_listener.local_addr().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_srv = done.clone();
        let stall_handle = thread::spawn(move || {
            if let Ok((_sock, _)) = stall_listener.accept() {
                while !done_srv.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            stop_bg.store(true, Ordering::Relaxed);
        });
        let t0 = std::time::Instant::now();
        let res = open_http(&format!("http://{stall_addr}/stall"), stop);
        assert!(res.is_err());
        assert!(t0.elapsed() < Duration::from_secs(3), "cancellation took {:?}", t0.elapsed());
        done.store(true, Ordering::Relaxed);
        stall_handle.join().unwrap();
    }
}

//! Single-window handover on Windows and macOS over an authenticated loopback TCP socket.
//!
//! The primary window binds an ephemeral `127.0.0.1` port and atomically writes `{port, token, pid}`
//! to the user's local data directory. Subsequent launches authenticate with that random 128-bit
//! token, forward their absolutized CLI arguments, and exit immediately. System media-control APIs
//! (Windows SMTC / macOS Now Playing) are not wired up yet, so [`Service::publish`] is a no-op.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use media_player_400_core::settings::write_atomic;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::{Command, HandOver, State, Waker};
use crate::cli::Cli;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_LINE_BYTES: usize = 256 * 1024;
const MAX_ARGS: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct InstanceInfo {
    port: u16,
    token: String,
    pid: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct IpcRequest {
    token: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    ping: bool,
}

fn instance_file() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join(crate::APP_ID).join("instance.json"))
}

fn generate_token() -> String {
    let mut out = String::with_capacity(32);
    for i in 0..2u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u32(std::process::id());
        let v = h.finish();
        out.push_str(&format!("{v:016x}"));
    }
    out
}

fn read_instance(path: &Path) -> Option<InstanceInfo> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn remove_if_matching(path: &Path, expected: &InstanceInfo) {
    if read_instance(path).as_ref() == Some(expected) {
        let _ = std::fs::remove_file(path);
    }
}

fn read_bounded_line(stream: &mut TcpStream, max_bytes: usize) -> io::Result<String> {
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 1024];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
            if buf.len().saturating_add(pos) > max_bytes {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC line too large"));
            }
            buf.extend_from_slice(&chunk[..pos]);
            break;
        }
        if buf.len().saturating_add(n) > max_bytes {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC line too large"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "IPC line is not UTF-8"))
}

fn ping_instance(info: &InstanceInfo) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, info.port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(CONNECT_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONNECT_TIMEOUT));
    let req = IpcRequest { token: info.token.clone(), args: Vec::new(), ping: true };
    let Ok(mut line) = serde_json::to_string(&req) else { return false };
    line.push('\n');
    if stream.write_all(line.as_bytes()).is_err() {
        return false;
    }
    read_bounded_line(&mut stream, 128).is_ok_and(|resp| resp.trim() == "PONG")
}

/// Local loopback single-instance IPC service for Windows and macOS.
pub struct Service {
    rx: Receiver<Command>,
    waker: Arc<Mutex<Option<Waker>>>,
    stop: Arc<AtomicBool>,
    info: InstanceInfo,
    state_path: PathBuf,
    handle: Option<JoinHandle<()>>,
}

impl Service {
    pub fn start() -> Option<Self> {
        Self::start_at(instance_file()?)
    }

    fn start_at(state_path: PathBuf) -> Option<Self> {
        // Do not steal ownership from an already-running primary window (`--new-instance`).
        if let Some(existing) = read_instance(&state_path)
            && ping_instance(&existing)
        {
            return None;
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
        let port = listener.local_addr().ok()?.port();
        let info = InstanceInfo { port, token: generate_token(), pid: std::process::id() };
        let payload = serde_json::to_vec(&info).ok()?;
        if let Err(e) = write_atomic(&state_path, &payload) {
            tracing::warn!("cannot write single-instance file {}: {e}", state_path.display());
            return None;
        }

        let (tx, rx) = channel();
        let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));

        let expected_token = info.token.clone();
        let waker_bg = waker.clone();
        let stop_bg = stop.clone();

        let handle = std::thread::Builder::new()
            .name("400_media_player-ipc".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(mut stream) = incoming else { continue };
                    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                    let Ok(line) = read_bounded_line(&mut stream, MAX_LINE_BYTES) else { continue };
                    if line.trim().is_empty() {
                        continue;
                    }
                    let req: IpcRequest = match serde_json::from_str(&line) {
                        Ok(r) => r,
                        Err(_) => {
                            let _ = stream.write_all(b"ERR malformed request\n");
                            continue;
                        }
                    };
                    if req.token != expected_token {
                        let _ = stream.write_all(b"ERR auth\n");
                        continue;
                    }
                    if req.ping {
                        let _ = stream.write_all(b"PONG\n");
                        continue;
                    }
                    if req.args.len() > MAX_ARGS {
                        let _ = stream.write_all(b"ERR too many arguments\n");
                        continue;
                    }
                    match Cli::from_args(&req.args) {
                        Ok(cli) => {
                            if tx.send(Command::Open(Box::new(cli))).is_ok() {
                                if let Some(w) = waker_bg.lock().as_ref() {
                                    w();
                                }
                                let _ = stream.write_all(b"OK\n");
                            } else {
                                let _ = stream.write_all(b"ERR closing\n");
                                break;
                            }
                        }
                        Err(e) => {
                            let msg = e.replace(['\r', '\n'], " ");
                            let _ = stream.write_all(format!("ERR {msg}\n").as_bytes());
                        }
                    }
                }
            })
            .ok()?;

        Some(Self { rx, waker, stop, info, state_path, handle: Some(handle) })
    }

    pub fn set_waker(&mut self, waker: Waker) {
        *self.waker.lock() = Some(waker);
    }

    pub fn poll(&mut self) -> Vec<Command> {
        self.rx.try_iter().collect()
    }

    pub fn publish(&mut self, _state: State) {}
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        remove_if_matching(&self.state_path, &self.info);
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.info.port));
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(100));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub fn hand_over(cli: &Cli) -> HandOver {
    let Some(path) = instance_file() else {
        return HandOver::NoRunningWindow;
    };
    hand_over_at(&path, cli)
}

fn hand_over_at(state_path: &Path, cli: &Cli) -> HandOver {
    let Some(info) = read_instance(state_path) else {
        return HandOver::NoRunningWindow;
    };
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, info.port));
    let mut stream = match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
        Ok(s) => s,
        Err(_) => {
            // Stale file from a crashed or already closed window.
            remove_if_matching(state_path, &info);
            return HandOver::NoRunningWindow;
        }
    };
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let forwarded = Cli { inputs: super::absolutize(&cli.inputs), ..cli.clone() };
    let req = IpcRequest { token: info.token, args: forwarded.to_args(), ping: false };
    let mut payload = match serde_json::to_string(&req) {
        Ok(s) => s,
        Err(e) => return HandOver::Failed(e.to_string()),
    };
    payload.push('\n');
    if let Err(e) = stream.write_all(payload.as_bytes()) {
        return HandOver::Failed(e.to_string());
    }
    match read_bounded_line(&mut stream, 4096) {
        Ok(resp) if resp.trim() == "OK" => HandOver::Delivered,
        Ok(resp) if resp.is_empty() => HandOver::Failed("empty response".into()),
        Ok(resp) => HandOver::Failed(resp),
        Err(e) => HandOver::Failed(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn temp_state_path(tag: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-ipc");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("instance-{tag}-{}.json", std::process::id()))
    }

    #[test]
    fn single_instance_hand_over_round_trip() {
        let path = temp_state_path("roundtrip");
        let _ = std::fs::remove_file(&path);

        let args: Vec<String> = ["--paused", "--start=1:30", "--", "movie.mkv", "http://example.org/a.mp4"].iter().map(|s| (*s).to_owned()).collect();
        let launch = Cli::from_args(&args).unwrap();

        assert_eq!(hand_over_at(&path, &launch), HandOver::NoRunningWindow);

        let mut service = Service::start_at(path.clone()).expect("IPC service starts");
        let woken = Arc::new(AtomicUsize::new(0));
        let w = woken.clone();
        service.set_waker(Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));

        // A second window must not steal ownership of the primary instance file.
        assert!(Service::start_at(path.clone()).is_none());

        assert_eq!(hand_over_at(&path, &launch), HandOver::Delivered);
        let cmds = service.poll();
        assert_eq!(cmds.len(), 1);
        let Command::Open(cli) = &cmds[0] else { panic!("expected Open, got {:?}", cmds[0]) };
        assert!(cli.paused);
        assert_eq!(cli.start.as_deref(), Some("1:30"));
        assert!(Path::new(&cli.inputs[0]).is_absolute() && cli.inputs[0].ends_with("movie.mkv"));
        assert_eq!(cli.inputs[1], "http://example.org/a.mp4");
        assert!(woken.load(Ordering::SeqCst) >= 1);

        // Bare launch raises the existing window.
        assert_eq!(hand_over_at(&path, &Cli::default()), HandOver::Delivered);
        let cmds = service.poll();
        assert_eq!(cmds.len(), 1);
        assert!(matches!(&cmds[0], Command::Open(c) if c.inputs.is_empty()));

        drop(service);
        assert!(!path.exists(), "instance file is cleaned up on drop");
        assert_eq!(hand_over_at(&path, &launch), HandOver::NoRunningWindow);
    }

    #[test]
    fn rejects_wrong_token_and_invalid_args() {
        let path = temp_state_path("auth");
        let _ = std::fs::remove_file(&path);
        let mut service = Service::start_at(path.clone()).expect("IPC service starts");
        let info = read_instance(&path).expect("instance file written");

        // Wrong token must be rejected.
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, info.port)).unwrap();
        let bad = serde_json::to_string(&IpcRequest { token: "0000".into(), args: vec![], ping: false }).unwrap();
        s.write_all(format!("{bad}\n").as_bytes()).unwrap();
        assert_eq!(read_bounded_line(&mut s, 256).unwrap(), "ERR auth");

        // Valid token with bogus CLI flag must fail cleanly.
        let mut s2 = TcpStream::connect((Ipv4Addr::LOCALHOST, info.port)).unwrap();
        let bogus = serde_json::to_string(&IpcRequest { token: info.token, args: vec!["--not-a-flag".into()], ping: false }).unwrap();
        s2.write_all(format!("{bogus}\n").as_bytes()).unwrap();
        assert!(read_bounded_line(&mut s2, 512).unwrap().starts_with("ERR "));

        assert!(service.poll().is_empty(), "rejected requests must not emit commands");
        drop(service);
    }
}

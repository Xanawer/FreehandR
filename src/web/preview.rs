//! One lazy, independent document origin. An opaque grant names one folder, never a session or an app token.
use super::{access, files, Reply, Request};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use std::collections::VecDeque;
use std::io::{self, BufReader};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::Duration;

type Grants = Arc<Mutex<VecDeque<(String, PathBuf)>>>;
#[derive(Default)]
pub(super) struct Previews(Mutex<Option<Server>>);

struct Server {
    host: String,
    grants: Grants,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.worker.take() {
            let _ = t.join();
        }
        self.grants.lock().unwrap().clear();
    }
}

impl Previews {
    pub fn url(&self, path: &Path) -> io::Result<String> {
        let root = path.parent().ok_or(io::ErrorKind::NotFound)?;
        let mut state = self.0.lock().unwrap();
        if state.is_none() {
            *state = Some(Server::start()?);
        }
        let server = state.as_ref().unwrap();
        let mut grants = server.grants.lock().unwrap();
        let key = if let Some((key, _)) = grants.iter().find(|(_, dir)| dir == root) {
            key.clone()
        } else {
            let key = access::token();
            if grants.len() >= 128 {
                grants.pop_front();
            }
            grants.push_back((key.clone(), root.to_owned()));
            key
        };
        let name = files::encoded(&path.file_name().unwrap_or_default().to_string_lossy());
        Ok(format!("http://{}/{key}/{name}", server.host))
    }
}

impl Server {
    fn start() -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let host = listener.local_addr()?.to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let grants = Grants::default();
        let (address, closing, roots) = (host.clone(), stop.clone(), grants.clone());
        let worker = thread::Builder::new().name("freehand-documents".into()).spawn(move || {
            let active = Arc::new(AtomicUsize::new(0));
            while !closing.load(Ordering::Acquire) {
                let stream = match listener.accept() {
                    Ok((s, addr)) if addr.ip().is_loopback() && active.load(Ordering::Acquire) < 32 => s,
                    Ok(_) => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        let mut fds = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
                        let _ = poll(&mut fds, PollTimeout::from(100u16));
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let (host, grants, count) = (address.clone(), roots.clone(), active.clone());
                active.fetch_add(1, Ordering::AcqRel);
                if thread::Builder::new()
                    .name("freehand-document".into())
                    .spawn(move || {
                        let _ = handle(stream, &host, &grants);
                        count.fetch_sub(1, Ordering::AcqRel);
                    })
                    .is_err()
                {
                    active.fetch_sub(1, Ordering::AcqRel);
                }
            }
        })?;
        Ok(Self { host, stop, grants, worker: Some(worker) })
    }
}

fn handle(stream: TcpStream, host: &str, roots: &Grants) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(&stream);
    for served in 0..64usize {
        let req = match Request::read(&mut reader) {
            Ok(Some(r)) => r,
            Ok(None) if served > 0 => return Ok(()),
            Ok(None) | Err(_) => return Reply::text(400, "Invalid request.").send(&stream),
        };
        let (reply, source) = if req.header("host") != host {
            (Reply::text(403, "Not a local preview address."), "'none'".into())
        } else if req.post {
            (Reply::text(501, "Unsupported method."), "'none'".into())
        } else {
            resource(&req.path, host, roots)
                .unwrap_or_else(|| (Reply::text(404, "Preview file not found."), "'none'".into()))
        };
        let policy = format!(
            "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' {source}; \
            style-src 'unsafe-inline' {source}; img-src data: blob: {source}; font-src data: {source}; \
            media-src {source}; connect-src {source}; base-uri 'none'; form-action 'none'; object-src 'none'"
        );
        let alive = req.keep_alive && reply.status < 400 && served + 1 < 64;
        reply
            .header("Access-Control-Allow-Origin", "*")
            .header("Content-Security-Policy", policy)
            .send_conn(&stream, alive)?;
        if !alive {
            break;
        }
    }
    Ok(())
}

fn resource(raw: &str, host: &str, roots: &Grants) -> Option<(Reply, String)> {
    let raw = percent_encoding::percent_decode_str(raw).decode_utf8().ok()?;
    let (key, rel) = raw.strip_prefix('/')?.split_once('/')?;
    // Use the server-issued name and host in the security policy.
    let (key, root) = roots.lock().unwrap().iter().find(|(k, _)| k == key)?.clone();
    let bad = |s: &str| s.is_empty() || s.starts_with('.') || s.contains('\\') || s.chars().any(|ch| ch < ' ');
    if rel.split('/').any(bad) {
        return None;
    }
    let path = root.join(rel).canonicalize().ok()?;
    if path.strip_prefix(&root).ok()?.iter().any(|s| bad(&s.to_string_lossy())) {
        return None;
    }
    let mime = match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        _ => return None,
    };
    let reply = match files::read(&path, 30_000_000, "This preview asset is too large.") {
        Ok(bytes) => Reply::data(mime, bytes),
        Err(e) if e.status == 413 => Reply::text(413, "This preview asset is too large."),
        Err(_) => return None,
    };
    Some((reply, format!("http://{host}/{key}/")))
}

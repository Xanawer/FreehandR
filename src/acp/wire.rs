//! Only protocol frames go to stdout. A slow reader applies backpressure to replay, and when it disappears
//! even a sender waiting on a full channel is released when the writer drops its receiver.
use super::{codex::Catalog, Server, MAX_BYTES};
use crate::platform::{nonblocking, ready};
use crate::{pyjson, util::Obj};
use nix::poll::PollFlags;
use serde_json::Value;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};
use std::{io, thread};

#[derive(Clone)]
pub(super) struct Output {
    messages: mpsc::SyncSender<String>,
    gone: Arc<AtomicBool>,
}

impl Output {
    pub(super) fn send(&self, msg: &Value) {
        if !self.gone.load(Ordering::Acquire) {
            let _ = self.messages.send(pyjson::to_string_with_newline(msg, pyjson::UNICODE));
        }
    }
}

fn write_all(messages: mpsc::Receiver<String>, gone: &AtomicBool) -> io::Result<()> {
    // This process only writes protocol frames to stdout.
    let stdout = io::stdout();
    nonblocking(&stdout)?;
    for message in messages {
        let mut deadline: Option<Instant> = None;
        let mut bytes = message.as_bytes();
        while !bytes.is_empty() {
            if gone.load(Ordering::Acquire) || deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match rustix::io::write(&stdout, bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    bytes = &bytes[n..];
                    if !bytes.is_empty() && deadline.is_none() {
                        deadline = Some(Instant::now() + Duration::from_secs(5));
                    }
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(rustix::io::Errno::AGAIN) => {
                    if deadline.is_none() {
                        deadline = Some(Instant::now() + Duration::from_secs(5));
                    }
                    let _ = ready(&stdout, PollFlags::POLLOUT)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

fn read(server: &mut Server, gone: &AtomicBool) {
    let mut buf = vec![0u8; 65536];
    let mut frame = vec![];
    let stdin = io::stdin();
    while !gone.load(Ordering::Acquire) {
        let Ok(input) = ready(&stdin, PollFlags::POLLIN) else { break };
        if !input {
            continue;
        }
        let n = match rustix::io::read(&stdin, &mut buf[..]) {
            Err(rustix::io::Errno::INTR) => continue,
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for part in buf[..n].split_inclusive(|c| *c == b'\n') {
            if gone.load(Ordering::Acquire) {
                return;
            }
            let body = part.strip_suffix(b"\n").unwrap_or(part);
            if frame.len() + body.len() > MAX_BYTES {
                server.error(-32600, "ACP message exceeds 16 MiB.");
                return;
            }
            if frame.is_empty() && body.len() < part.len() {
                server.receive(body);
            } else {
                frame.extend_from_slice(body);
                if body.len() < part.len() {
                    server.receive(&frame);
                    frame.clear();
                }
            }
        }
    }
}

pub(crate) fn run(mut overrides: Obj, catalog: Option<&std::path::Path>) -> i32 {
    let catalog = if crate::runtime::cliproxy::active(&overrides) {
        Catalog::proxy(&overrides).map(Some)
    } else {
        catalog.map(|path| Catalog::load(path, &mut overrides)).transpose().map_err(str::to_owned)
    };
    let catalog = match catalog {
        Ok(catalog) => catalog,
        Err(message) => {
            eprintln!("freehand acp: {message}");
            return 2;
        }
    };
    let (messages, rx) = mpsc::sync_channel(128);
    let gone = Arc::new(AtomicBool::new(false));
    if let Err(e) = crate::platform::stop_on_signal(&gone) {
        eprintln!("freehand acp: {e}");
        return 2;
    }
    let ended = gone.clone();
    let writer = thread::spawn(move || {
        let _ = write_all(rx, &ended);
        ended.store(true, Ordering::Release);
    });
    {
        let mut server = Server::new(Output { messages, gone: gone.clone() }, overrides, catalog);
        read(&mut server, &gone);
        server.close();
    }
    let _ = writer.join();
    0
}

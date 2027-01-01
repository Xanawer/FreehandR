//! Share a local desktop server across launches. The old build is kept while a session or terminal is active.
use super::Hub;
use crate::{
    pyjson,
    runtime::{agent::VERSION, auth},
    util::{self, s, FileLock},
};
use serde_json::{json, Value};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

pub(super) fn build() -> io::Result<String> {
    if let Ok(name) = std::env::var("FREEHAND_WEB_BUILD") {
        if !name.is_empty() {
            return Ok(name);
        }
    }
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    // Fingerprint the executable via its inode/size/mtime + release version instead of reading 40+ MB twice on launch.
    static BUILD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(build) = BUILD.get() {
        return Ok(build.clone());
    }
    let exe = std::env::current_exe()?;
    let meta = fs::metadata(&exe)?;
    let mut hash = Sha256::new();
    hash.update(crate::runtime::agent::RUST_VERSION.as_bytes());
    hash.update(meta.dev().to_le_bytes());
    hash.update(meta.ino().to_le_bytes());
    hash.update(meta.len().to_le_bytes());
    hash.update(meta.mtime().to_le_bytes());
    hash.update(meta.mtime_nsec().to_le_bytes());
    Ok(BUILD.get_or_init(|| format!("{:x}", hash.finalize())[..16].to_string()).clone())
}

pub(super) fn state() -> Option<Value> {
    let path = auth::home().join("web.json");
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let v = util::read_json(&path).ok()?;
    valid_address(&v).then_some(v)
}

fn valid_address(v: &Value) -> bool {
    let token = s(v, "token");
    let address = s(v, "url");
    let Some(port) = url::Url::parse(address).ok().and_then(|url| url.port()) else { return false };
    port != 0
        && !token.is_empty()
        && token.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && address == format!("http://127.0.0.1:{port}/?token={token}")
}

fn call(v: &Value, shutdown: bool) -> io::Result<Option<Value>> {
    let Some((base, _)) = s(v, "url").split_once("/?") else { return Ok(None) };
    let client = ureq::AgentBuilder::new()
        .redirects(0)
        .try_proxy_from_env(false)
        .timeout(Duration::from_secs(3))
        .tls_config(crate::runtime::http::plain_tls_config())
        .build();
    let req =
        if shutdown { client.post(&format!("{base}/api/shutdown")) } else { client.get(&format!("{base}/api/ping")) }
            .set("Authorization", &format!("Bearer {}", s(v, "token")))
            .set("Content-Type", "application/json");
    let mut raw = vec![];
    let resp =
        match if shutdown { req.send_string(&crate::pyjson::dumps(&json!({"only_if_idle":true}))) } else { req.call() }
        {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            // A service can exit while writing its shutdown reply. Check again before replacing it.
            Err(_) => return Ok(None),
        };
    match resp.status() {
        200..=299 => {}
        409 if shutdown => return Ok(Some(json!({"busy":true}))),
        code if shutdown => {
            return Err(io::Error::other(format!("The earlier server refused to stop (HTTP {code}).")));
        }
        _ => return Ok(None),
    }
    if resp.into_reader().take(65536).read_to_end(&mut raw).is_err() {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&raw).ok())
}

pub(super) fn ensure() -> io::Result<Value> {
    let home = auth::home();
    fs::DirBuilder::new().mode(0o700).recursive(true).create(&home)?;
    let _guard = FileLock::exclusive(&home.join("web.lock"))?;
    let build = build()?;
    let wait = Duration::from_millis(70);
    if let Some(old) = state() {
        if let Some(hello) = call(&old, false)? {
            let stale = hello["build"] != build;
            if !stale || hello["busy"] == true || call(&old, true)?.is_some_and(|r| r["busy"] == true) {
                return Ok(json!({"url":old["url"],"version":hello["version"],"reused":true,"stale":stale}));
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while call(&old, false)?.is_some() {
                if Instant::now() >= deadline {
                    return Err(io::Error::other("The earlier server is still running."));
                }
                thread::sleep(wait);
            }
        }
    }
    let path = home.join("web.log");
    if path.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() > 5_000_000) {
        let _ = fs::rename(&path, home.join("web.log.1"));
    }
    let log =
        fs::OpenOptions::new().create(true).append(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&path)?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["web", "--daemon"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    crate::platform::new_session(&mut cmd);
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline && child.try_wait()?.is_none() {
        if let Some(v) = state().filter(|v| v["build"] == build && v["pid"] == child.id()) {
            if call(&v, false)?.is_some() {
                return Ok(json!({"url":v["url"],"version":VERSION,"reused":false,"stale":false}));
            }
        }
        thread::sleep(wait);
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(io::Error::other(format!("The background server did not start. See {}", path.display())))
}

pub(super) struct Published;
impl Published {
    pub fn open(hub: &Hub) -> io::Result<Self> {
        let root = auth::home();
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&root)?;
        let data = json!({"url":hub.address(),"token":hub.token,"pid":std::process::id(),
            "build":hub.build,"version":VERSION,"started":util::float(util::now())});
        let mut tmp = tempfile::NamedTempFile::new_in(&root)?;
        tmp.write_all(pyjson::dumps(&data).as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(root.join("web.json"))?;
        Ok(Published)
    }
}
impl Drop for Published {
    fn drop(&mut self) {
        if state().is_some_and(|v| v["pid"] == std::process::id()) {
            let _ = fs::remove_file(auth::home().join("web.json"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_requires_a_single_consistent_loopback_address() {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let url = format!("http://127.0.0.1:9876/?token={token}");
        assert!(valid_address(&json!({"url":url,"token":token})));
        for bad in [
            format!("{url}#different"),
            format!("{url}&token={token}"),
            url.replace("127.0.0.1", "example.invalid"),
            url.replace(&token, &uuid::Uuid::new_v4().simple().to_string()),
        ] {
            assert!(!valid_address(&json!({"url":bad,"token":token})));
        }
    }
}

use super::{Error, Hub, Reply, Request, Result};
use crate::{mcp, modelicons, runtime::auth, session, util::s};
use rand::RngCore;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

const BOOTSTRAP: &str = "/api/workbench/bootstrap.js";
pub(super) const TTL: u64 = 1800;
const CSP: &str = "default-src 'self'; img-src 'self' data: blob: https://www.google.com https://*.gstatic.com; \
    frame-src 'self' blob: http://localhost:* http://127.0.0.1:*; frame-ancestors 'none'";

pub(super) fn token() -> String {
    let mut bytes = [0; 24];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    auth::b64url(&bytes)
}

#[derive(Default)]
pub(super) struct Tickets(HashMap<String, (String, Instant)>);
impl Tickets {
    fn issue(&mut self, now: Instant, scope: &str, held: &str) -> Result<String> {
        if scope != BOOTSTRAP
            && !scope.strip_prefix("/api/sessions/").and_then(|s| s.strip_suffix('/')).is_some_and(mcp::valid_name)
        {
            return Err(Error::bad("That scope cannot receive a ticket."));
        }
        self.0.retain(|_, (_, expires)| *expires > now);
        let value = if self.0.get(held).is_some_and(|(p, _)| p == scope) { held.into() } else { token() };
        self.0.insert(value.clone(), (scope.into(), now + Duration::from_secs(TTL)));
        Ok(value)
    }

    fn allows(&mut self, now: Instant, ticket: &str, path: &str) -> bool {
        let Some((scope, expires)) = self.0.get(ticket) else { return false };
        if now >= *expires {
            self.0.remove(ticket);
            return false;
        }
        if scope == BOOTSTRAP {
            return path == scope;
        }
        matches!(
            path.strip_prefix(scope).and_then(|p| p.split('/').next()),
            Some("images" | "queued-images" | "file" | "pdf" | "events")
        )
    }
}

fn same(left: &str, right: &str) -> bool {
    left.as_bytes().ct_eq(right.as_bytes()).into()
}

impl Hub {
    pub(super) fn issue(&self, scope: &str, held: &str) -> Result<String> {
        self.tickets.lock().unwrap().issue(Instant::now(), scope, held)
    }

    pub(super) fn ticket(&self, q: &Value) -> Result<Value> {
        Ok(json!({"ticket":self.issue(s(q,"scope"),s(q,"held"))?,"expires_in":TTL}))
    }

    pub(super) fn authorize(&self, req: &Request) -> Result<Option<Reply>> {
        let matches_host = |v: &str| v == self.host_ip || v == self.host_local;
        let own = matches_host(req.header("host"));
        if !req.post {
            if !own {
                return Ok(Some(Reply::text(403, "Not this server's host.\n")));
            }
            if let Some(slug) = req.path.strip_prefix("/api/model-icons/").and_then(|s| s.strip_suffix(".svg")) {
                return Ok(Some(match modelicons::svg(slug) {
                    Some(svg) => Reply::data("image/svg+xml", svg.as_bytes())
                        .header("Cache-Control", "max-age=604800")
                        .header("Content-Security-Policy", "sandbox; default-src 'none'; style-src 'unsafe-inline'"),
                    None => Reply::text(404, "No such icon.\n"),
                }));
            }
            if req.path == "/" && req.query["token"].as_str().is_some_and(|v| !same(v, &self.token)) {
                return Ok(Some(Reply::text(403, "This link is not valid for the running server.\n")));
            }
            if let Some(page) = asset(&req.path, req.header("if-none-match")) {
                return Ok(Some(page.header("Content-Security-Policy", CSP)));
            }
        }
        let origin = req.headers.get("origin").is_none_or(|v| v.strip_prefix("http://").is_some_and(matches_host));
        let json = req.header("content-type").split(';').next().unwrap_or("").trim() == "application/json";
        let bearer = req.header("authorization").strip_prefix("Bearer ").is_some_and(|v| same(v, &self.token));
        let ticket = !req.post
            && req.query["ticket"]
                .as_str()
                .is_some_and(|key| self.tickets.lock().unwrap().allows(Instant::now(), key, &req.path));
        if own && origin && (!req.post || json) && (ticket || bearer) {
            return Ok(None);
        }
        if req.post {
            return Err(Error::new(403, "This request did not come from Freehand's own page.").code("forbidden"));
        }
        Ok(Some(Reply::text(
            403,
            "Open Freehand with the address `freehand web` printed; this one carries no sign-in.\n",
        )))
    }
}

fn etag_for(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("\"{:x}-{:x}\"", bytes.len(), hash)
}

fn etag_matches(header: &str, tag: &str) -> bool {
    !header.is_empty()
        && header.split(',').any(|part| {
            let p = part.trim();
            p == tag || p.strip_prefix("W/") == Some(tag) || p == "*"
        })
}

type AssetEntry = (&'static str, &'static [u8], String);
static ASSET_ETAGS: LazyLock<HashMap<&'static str, AssetEntry>> = LazyLock::new(|| {
    let items: &[(&'static str, &'static [u8])] = &[
        ("/logo-on-dark.svg", include_bytes!("../../assets/logo-on-dark.svg")),
        ("/logo-on-light.svg", include_bytes!("../../assets/logo-on-light.svg")),
        ("/app.css", include_bytes!("../../assets/web/app.css")),
        ("/app.js", include_bytes!("../../assets/web/app.js")),
        ("/auth.js", include_bytes!("../../assets/web/auth.js")),
        ("/favicon.svg", include_bytes!("../../assets/web/favicon.svg")),
        ("/file-icons.css", include_bytes!("../../assets/web/file-icons.css")),
        ("/file-icons.js", include_bytes!("../../assets/web/file-icons.js")),
        ("/i18n.js", include_bytes!("../../assets/web/i18n.js")),
        ("/locale-de.js", include_bytes!("../../assets/web/locale-de.js")),
        ("/locale-es.js", include_bytes!("../../assets/web/locale-es.js")),
        ("/locale-fr.js", include_bytes!("../../assets/web/locale-fr.js")),
        ("/locale-id.js", include_bytes!("../../assets/web/locale-id.js")),
        ("/locale-it.js", include_bytes!("../../assets/web/locale-it.js")),
        ("/locale-ja.js", include_bytes!("../../assets/web/locale-ja.js")),
        ("/locale-ko.js", include_bytes!("../../assets/web/locale-ko.js")),
        ("/locale-pl.js", include_bytes!("../../assets/web/locale-pl.js")),
        ("/locale-pt-BR.js", include_bytes!("../../assets/web/locale-pt-BR.js")),
        ("/locale-ru.js", include_bytes!("../../assets/web/locale-ru.js")),
        ("/locale-tr.js", include_bytes!("../../assets/web/locale-tr.js")),
        ("/locale-uk.js", include_bytes!("../../assets/web/locale-uk.js")),
        ("/locale-vi.js", include_bytes!("../../assets/web/locale-vi.js")),
        ("/locale-zh-TW.js", include_bytes!("../../assets/web/locale-zh-TW.js")),
        ("/md.js", include_bytes!("../../assets/web/md.js")),
        ("/panels.css", include_bytes!("../../assets/web/panels.css")),
        ("/panels.js", include_bytes!("../../assets/web/panels.js")),
        ("/pen.js", include_bytes!("../../assets/web/pen.js")),
        ("/splash.js", include_bytes!("../../assets/web/splash.js")),
        ("/splash.svg", include_bytes!("../../assets/web/splash.svg")),
        ("/state.js", include_bytes!("../../assets/web/state.js")),
        ("/suggestions.js", include_bytes!("../../assets/web/suggestions.js")),
        ("/terminal.js", include_bytes!("../../assets/web/terminal.js")),
        ("/timeline.js", include_bytes!("../../assets/web/timeline.js")),
        ("/welcome-motion.js", include_bytes!("../../assets/web/welcome-motion.js")),
        ("/workbench.css", include_bytes!("../../assets/web/workbench.css")),
        ("/workbench.js", include_bytes!("../../assets/web/workbench.js")),
        ("/welcome-tagline.svg", include_bytes!("../../assets/welcome-tagline.svg")),
    ];
    items
        .iter()
        .map(|&(path, body)| {
            let mime = if path.ends_with(".svg") {
                "image/svg+xml"
            } else if path.ends_with(".css") {
                "text/css; charset=utf-8"
            } else {
                "text/javascript; charset=utf-8"
            };
            (path, (mime, body, etag_for(body)))
        })
        .collect()
});

fn asset(path: &str, if_none_match: &str) -> Option<Reply> {
    if path == "/" {
        let settings = session::load_settings();
        let theme = settings.get("web_theme").and_then(Value::as_str).unwrap_or("dark");
        let mut html = include_str!("../../assets/web/index.html").to_owned();
        if matches!(theme, "light" | "dark") {
            html = html.replacen("<html lang=\"en\">", &format!("<html lang=\"en\" data-theme=\"{theme}\">"), 1);
        }
        return Some(Reply::data("text/html; charset=utf-8", html.into_bytes()));
    }
    let &(mime, body, ref tag) = ASSET_ETAGS.get(path)?;
    let reply =
        if etag_matches(if_none_match, tag) { Reply::data(mime, &[][..]).status(304) } else { Reply::data(mime, body) };
    Some(reply.header("ETag", tag.clone()).header("Cache-Control", "public, max-age=3600, must-revalidate"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_held_ticket_is_renewed_only_within_its_own_scope_and_lifetime() {
        let mut tickets = Tickets::default();
        let now = Instant::now();
        let scope = "/api/sessions/abc/";
        let current = tickets.issue(now, scope, "").unwrap();
        let later = now + Duration::from_secs(TTL / 2 + 1);
        assert!(tickets.allows(later, &current, "/api/sessions/abc/events"));
        assert!(!tickets.allows(later, &current, "/api/sessions/abc/context"));
        assert!(!tickets.allows(later, &current, "/api/sessions/abcd/events"));
        assert!(tickets.issue(later, "/api/sessions/../", "").is_err());
        assert!(tickets.issue(later, scope, &current).unwrap() == current);
        assert!(tickets.issue(later, BOOTSTRAP, &current).unwrap() != current);
        let expired = later + Duration::from_secs(TTL);
        assert!(!tickets.allows(expired, &current, "/api/sessions/abc/events"));
        assert!(tickets.issue(expired, scope, &current).unwrap() != current);
    }

    #[test]
    fn static_assets_return_304_on_matching_etag() {
        let first = asset("/app.js", "").unwrap();
        assert_eq!(first.status, 200);
        let tag = first.headers.iter().find(|(k, _)| *k == "ETag").map(|(_, v)| v.clone()).unwrap();
        let cached = asset("/app.js", &tag).unwrap();
        assert_eq!(cached.status, 304);
        let weak = asset("/app.js", &format!("W/{tag}")).unwrap();
        assert_eq!(weak.status, 304);
        let miss = asset("/app.js", "\"other\"").unwrap();
        assert_eq!(miss.status, 200);
    }
}

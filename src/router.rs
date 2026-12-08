//! Request routing and handlers: static files, directory listing, redirects,
//! uploads (multipart / raw), DELETE, CGI dispatch and the demo session page.
//!
//! `handle` is a pure function of (request, config, session store) so it can be
//! unit tested without any sockets.

use crate::config::{Route, ServerConfig};
use crate::http::{error_page_html, Request, Response};
use crate::session::{SessionStore, COOKIE_NAME};
use crate::util::*;
use std::fs;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

pub struct Ctx<'a> {
    pub server: &'a ServerConfig,
    pub peer: SocketAddr,
    pub local: SocketAddr,
}

pub struct CgiSpec {
    pub interpreter: String,
    pub script: PathBuf,
    pub workdir: PathBuf,
    pub env: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub enum Outcome {
    Response(Response),
    Cgi(CgiSpec),
}

const MAX_STATIC_FILE: u64 = 256 << 20;

/// Builds an error response, using the configured custom page when it can be read.
pub fn error_response(server: Option<&ServerConfig>, status: u16) -> Response {
    if let Some(path) = server.and_then(|s| s.error_pages.get(&status)) {
        if let Ok(data) = fs::read(path) {
            return Response::with_body(status, "text/html; charset=utf-8", data);
        }
    }
    Response::html(status, error_page_html(status))
}

/// Longest-prefix route match on path-segment boundaries.
pub fn match_route<'a>(server: &'a ServerConfig, path: &str) -> Option<&'a Route> {
    let mut best: Option<&Route> = None;
    for r in &server.routes {
        let hit = if r.path == "/" {
            path.starts_with('/')
        } else {
            path == r.path || (path.starts_with(&r.path) && path.as_bytes().get(r.path.len()) == Some(&b'/'))
        };
        if hit && best.map_or(true, |b| r.path.len() > b.path.len()) {
            best = Some(r);
        }
    }
    best
}

/// Maps a request path to a filesystem path below the route root.
/// `..` segments are rejected outright (403) and symlink escapes are detected.
pub fn resolve_path(route: &Route, path: &str) -> Result<PathBuf, u16> {
    let root = route.root.as_ref().ok_or(404u16)?;
    let rest = if route.path == "/" { path } else { &path[route.path.len()..] };
    let decoded = pct_decode(rest).ok_or(400u16)?;
    if decoded.contains('\0') {
        return Err(400);
    }
    let mut p = PathBuf::from(root);
    for seg in decoded.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Err(403),
            s => p.push(s),
        }
    }
    if let (Ok(c), Ok(r)) = (fs::canonicalize(&p), fs::canonicalize(root)) {
        if !c.starts_with(&r) {
            return Err(403);
        }
    }
    Ok(p)
}

fn io_status(e: &std::io::Error) -> u16 {
    match e.kind() {
        ErrorKind::NotFound => 404,
        ErrorKind::PermissionDenied => 403,
        _ => 500,
    }
}

pub fn handle(req: &Request, ctx: &Ctx, sessions: &mut SessionStore) -> Outcome {
    let server = ctx.server;
    let err = |c: u16| Outcome::Response(error_response(Some(server), c));
    let path = req.head.path.as_str();
    if !path.starts_with('/') {
        return err(400);
    }
    let route = match match_route(server, path) {
        Some(r) => r,
        None => return err(404),
    };

    if let Some((code, loc)) = &route.redirect {
        let body = format!(
            "<!DOCTYPE html><html><body>Redirecting to <a href=\"{0}\">{0}</a></body></html>",
            html_escape(loc)
        );
        return Outcome::Response(Response::html(*code, body).header("Location", loc));
    }

    let m = req.head.method.as_str();
    let allowed = route.methods.iter().any(|x| x == m)
        || (m == "HEAD" && route.methods.iter().any(|x| x == "GET"));
    if !allowed {
        let mut allow = route.methods.clone();
        if allow.iter().any(|x| x == "GET") && !allow.iter().any(|x| x == "HEAD") {
            allow.push("HEAD".into());
        }
        let resp = error_response(Some(server), 405).header("Allow", &allow.join(", "));
        return Outcome::Response(resp);
    }

    if route.handler.as_deref() == Some("session") {
        return Outcome::Response(session_handler(req, route, sessions));
    }

    let mut outcome = dispatch(req, route, ctx);

    if route.session {
        if let Outcome::Response(r) = &mut outcome {
            let cookie = req.head.header("cookie").and_then(|c| get_cookie(c, COOKIE_NAME));
            let (id, is_new) = sessions.begin(cookie);
            if is_new {
                r.headers.push(("Set-Cookie".into(), sessions.set_cookie_header(&id)));
            }
        }
    }
    outcome
}

fn dispatch(req: &Request, route: &Route, ctx: &Ctx) -> Outcome {
    let server = ctx.server;
    let err = |c: u16| Outcome::Response(error_response(Some(server), c));
    let fs_path = match resolve_path(route, &req.head.path) {
        Ok(p) => p,
        Err(c) => return err(c),
    };
    match req.head.method.as_str() {
        "GET" | "HEAD" => serve(req, route, ctx, &fs_path),
        "POST" => {
            if let Some(o) = cgi_target(route, &fs_path).map(|(f, i)| build_cgi(req, ctx, &f, &i)) {
                return o;
            }
            match &route.upload_dir {
                Some(dir) => Outcome::Response(handle_upload(req, route, ctx, dir)),
                None => Outcome::Response(Response::html(
                    200,
                    format!("<!DOCTYPE html><html><body>POST received ({} bytes)</body></html>", req.body.len()),
                )),
            }
        }
        "DELETE" => Outcome::Response(handle_delete(ctx, &fs_path)),
        _ => err(405),
    }
}

// ------------------------------------------------------------------ static

fn serve(req: &Request, route: &Route, ctx: &Ctx, fs_path: &Path) -> Outcome {
    let server = ctx.server;
    let err = |c: u16| Outcome::Response(error_response(Some(server), c));
    let md = match fs::metadata(fs_path) {
        Ok(m) => m,
        Err(e) => return err(io_status(&e)),
    };
    if md.is_dir() {
        if !req.head.path.ends_with('/') {
            let mut loc = format!("{}/", req.head.path);
            if !req.head.query.is_empty() {
                loc.push('?');
                loc.push_str(&req.head.query);
            }
            return Outcome::Response(
                Response::html(301, "<html><body>Moved Permanently</body></html>").header("Location", &loc),
            );
        }
        if let Some(idx) = &route.index {
            let f = fs_path.join(idx);
            if f.is_file() {
                if let Some((file, interp)) = cgi_target(route, &f) {
                    return build_cgi(req, ctx, &file, &interp);
                }
                return Outcome::Response(serve_file(ctx, &f));
            }
        }
        if route.autoindex {
            return match list_dir(fs_path, &req.head.path) {
                Ok(r) => Outcome::Response(r),
                Err(c) => err(c),
            };
        }
        return err(403);
    }
    if let Some((file, interp)) = cgi_target(route, fs_path) {
        return build_cgi(req, ctx, &file, &interp);
    }
    Outcome::Response(serve_file(ctx, fs_path))
}

fn serve_file(ctx: &Ctx, path: &Path) -> Response {
    let md = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return error_response(Some(ctx.server), io_status(&e)),
    };
    if md.len() > MAX_STATIC_FILE {
        return error_response(Some(ctx.server), 500);
    }
    match fs::read(path) {
        Ok(data) => {
            let mut r = Response::with_body(200, mime_type(path), data);
            if let Ok(t) = md.modified() {
                r = r.header("Last-Modified", &http_date(t));
            }
            r
        }
        Err(e) => error_response(Some(ctx.server), io_status(&e)),
    }
}

fn list_dir(dir: &Path, req_path: &str) -> Result<Response, u16> {
    let rd = fs::read_dir(dir).map_err(|e| io_status(&e))?;
    let mut entries: Vec<(String, bool)> = rd
        .filter_map(|e| e.ok())
        .map(|e| {
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false)
                || fs::metadata(e.path()).map(|m| m.is_dir()).unwrap_or(false);
            (e.file_name().to_string_lossy().into_owned(), is_dir)
        })
        .collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    let title = html_escape(&pct_decode(req_path).unwrap_or_else(|| req_path.to_string()));
    let mut body = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Index of {0}</title></head>\
         <body><h1>Index of {0}</h1><hr><ul>",
        title
    );
    if req_path != "/" {
        body.push_str("<li><a href=\"../\">../</a></li>");
    }
    for (name, is_dir) in entries {
        let suffix = if is_dir { "/" } else { "" };
        body.push_str(&format!(
            "<li><a href=\"{}{}\">{}{}</a></li>",
            pct_encode_path(&name),
            suffix,
            html_escape(&name),
            suffix
        ));
    }
    body.push_str("</ul><hr></body></html>");
    Ok(Response::html(200, body))
}

// ------------------------------------------------------------------ CGI

fn cgi_interpreter(route: &Route, file: &Path) -> Option<String> {
    let ext = file.extension()?.to_str()?;
    route
        .cgi
        .iter()
        .find(|(e, _)| e.trim_start_matches('.').eq_ignore_ascii_case(ext))
        .map(|(_, i)| i.clone())
}

/// If `path` is (or has as index) an existing file with a CGI extension, returns it with its interpreter.
fn cgi_target(route: &Route, path: &Path) -> Option<(PathBuf, String)> {
    let md = fs::metadata(path).ok()?;
    let file = if md.is_dir() {
        let f = path.join(route.index.as_ref()?);
        if !f.is_file() {
            return None;
        }
        f
    } else {
        path.to_path_buf()
    };
    cgi_interpreter(route, &file).map(|i| (file, i))
}

fn build_cgi(req: &Request, ctx: &Ctx, file: &Path, interp: &str) -> Outcome {
    let script = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let workdir = script.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("/"));
    let h = &req.head;
    let mut env: Vec<(String, String)> = vec![
        ("GATEWAY_INTERFACE".into(), "CGI/1.1".into()),
        ("SERVER_SOFTWARE".into(), "localhost-rs".into()),
        ("SERVER_PROTOCOL".into(), h.version.clone()),
        ("SERVER_NAME".into(), h.host().unwrap_or("localhost").to_string()),
        ("SERVER_PORT".into(), ctx.local.port().to_string()),
        ("REQUEST_METHOD".into(), h.method.clone()),
        ("REQUEST_URI".into(), h.target.clone()),
        ("SCRIPT_NAME".into(), h.path.clone()),
        // The spec says the CGI uses PATH_INFO to find the full path of the resource.
        ("PATH_INFO".into(), h.path.clone()),
        ("PATH_TRANSLATED".into(), script.to_string_lossy().into_owned()),
        ("SCRIPT_FILENAME".into(), script.to_string_lossy().into_owned()),
        ("QUERY_STRING".into(), h.query.clone()),
        ("REMOTE_ADDR".into(), ctx.peer.ip().to_string()),
        ("REMOTE_PORT".into(), ctx.peer.port().to_string()),
        ("CONTENT_LENGTH".into(), req.body.len().to_string()),
        ("REDIRECT_STATUS".into(), "200".into()),
    ];
    if let Some(ct) = h.header("content-type") {
        env.push(("CONTENT_TYPE".into(), ct.to_string()));
    }
    for (k, v) in &h.headers {
        let lk = k.to_ascii_lowercase();
        if lk == "content-type" || lk == "content-length" || lk == "proxy" {
            continue;
        }
        env.push((format!("HTTP_{}", k.to_ascii_uppercase().replace('-', "_")), v.clone()));
    }
    Outcome::Cgi(CgiSpec {
        interpreter: interp.to_string(),
        script,
        workdir,
        env,
        body: req.body.clone(),
    })
}

// ------------------------------------------------------------------ upload / delete

pub struct Part {
    pub name: String,
    pub filename: Option<String>,
    pub data: Vec<u8>,
}

fn disposition_param(value: &str, key: &str) -> Option<String> {
    value.split(';').skip(1).find_map(|seg| {
        let (k, v) = seg.trim().split_once('=')?;
        if k.trim().eq_ignore_ascii_case(key) {
            Some(v.trim().trim_matches('"').to_string())
        } else {
            None
        }
    })
}

pub fn multipart_boundary(content_type: &str) -> Option<String> {
    if !content_type.to_ascii_lowercase().starts_with("multipart/form-data") {
        return None;
    }
    let idx = content_type.to_ascii_lowercase().find("boundary=")?;
    let b = content_type[idx + 9..].split(';').next()?.trim().trim_matches('"');
    if b.is_empty() || b.len() > 200 {
        None
    } else {
        Some(b.to_string())
    }
}

pub fn parse_multipart(body: &[u8], boundary: &str) -> Option<Vec<Part>> {
    let delim = format!("--{}", boundary).into_bytes();
    let crlf_delim = format!("\r\n--{}", boundary).into_bytes();
    let first = find_subslice(body, &delim, 0)?;
    let mut cur = first + delim.len();
    let mut parts = Vec::new();
    loop {
        if body[cur..].starts_with(b"--") {
            break;
        }
        if !body[cur..].starts_with(b"\r\n") {
            return None;
        }
        cur += 2;
        let hend = find_subslice(body, b"\r\n\r\n", cur)?;
        let head = std::str::from_utf8(&body[cur..hend]).ok()?;
        let data_start = hend + 4;
        let next = find_subslice(body, &crlf_delim, data_start)?;
        let mut name = String::new();
        let mut filename = None;
        for line in head.split("\r\n") {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-disposition") {
                    name = disposition_param(v, "name").unwrap_or_default();
                    filename = disposition_param(v, "filename");
                }
            }
        }
        parts.push(Part { name, filename, data: body[data_start..next].to_vec() });
        cur = next + crlf_delim.len();
    }
    Some(parts)
}

pub fn sanitize_filename(name: &str) -> String {
    let base = name.rsplit(|c| c == '/' || c == '\\').next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    let cleaned = cleaned.trim_start_matches('.');
    let cleaned: String = cleaned.chars().take(100).collect();
    if cleaned.is_empty() {
        "file".to_string()
    } else {
        cleaned
    }
}

fn handle_upload(req: &Request, route: &Route, ctx: &Ctx, dir: &str) -> Response {
    let server = ctx.server;
    let dirp = Path::new(dir);
    let mut saved: Vec<(String, usize)> = Vec::new();

    let boundary = req.head.header("content-type").and_then(multipart_boundary);
    if let Some(b) = boundary {
        let parts = match parse_multipart(&req.body, &b) {
            Some(p) => p,
            None => return error_response(Some(server), 400),
        };
        for p in parts {
            if let Some(f) = &p.filename {
                if f.is_empty() {
                    continue;
                }
                let name = sanitize_filename(f);
                if let Err(e) = fs::write(dirp.join(&name), &p.data) {
                    return error_response(Some(server), io_status(&e));
                }
                saved.push((name, p.data.len()));
            }
        }
        if saved.is_empty() {
            return error_response(Some(server), 400);
        }
    } else {
        if req.body.is_empty() {
            return error_response(Some(server), 400);
        }
        let rest = req.head.path.get(route.path.len()..).unwrap_or("");
        let decoded = pct_decode(rest).unwrap_or_default();
        let last = decoded.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
        let name = if last.is_empty() {
            format!("upload-{}.bin", random_hex(4))
        } else {
            sanitize_filename(&last)
        };
        if let Err(e) = fs::write(dirp.join(&name), &req.body) {
            return error_response(Some(server), io_status(&e));
        }
        saved.push((name, req.body.len()));
    }

    let mut html = String::from("<!DOCTYPE html><html><body><h1>Upload complete</h1><ul>");
    for (n, len) in &saved {
        html.push_str(&format!("<li>{} ({} bytes)</li>", html_escape(n), len));
    }
    html.push_str("</ul></body></html>");
    let mut resp = Response::html(201, html);
    if let Some((n, _)) = saved.first() {
        resp = resp.header("Location", &format!("{}/{}", route.path.trim_end_matches('/'), pct_encode_path(n)));
    }
    resp
}

fn handle_delete(ctx: &Ctx, fs_path: &Path) -> Response {
    let server = Some(ctx.server);
    match fs::metadata(fs_path) {
        Err(e) => error_response(server, io_status(&e)),
        Ok(m) if m.is_dir() => error_response(server, 403),
        Ok(_) => match fs::remove_file(fs_path) {
            Ok(()) => Response::new(204),
            Err(e) => error_response(server, io_status(&e)),
        },
    }
}

// ------------------------------------------------------------------ session demo

fn parse_form(body: &[u8]) -> Vec<(String, String)> {
    let s = String::from_utf8_lossy(body);
    s.split('&')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((form_decode(k)?, form_decode(v)?))
        })
        .collect()
}

fn session_handler(req: &Request, route: &Route, sessions: &mut SessionStore) -> Response {
    let cookie = req.head.header("cookie").and_then(|c| get_cookie(c, COOKIE_NAME));
    match req.head.method.as_str() {
        "DELETE" => {
            if let Some(id) = cookie {
                sessions.destroy(id);
            }
            Response::html(200, "<html><body>Session destroyed</body></html>")
                .header("Set-Cookie", &format!("{}=; Path=/; HttpOnly; Max-Age=0", COOKIE_NAME))
        }
        "POST" => {
            let (id, is_new) = sessions.begin(cookie);
            if let Some(s) = sessions.get_mut(&id) {
                for (k, v) in parse_form(&req.body) {
                    if k == "name" {
                        s.data.insert(k, v.chars().take(100).collect());
                    }
                }
            }
            let mut r = Response::html(200, "<html><body>Saved</body></html>");
            if is_new {
                r = r.header("Set-Cookie", &sessions.set_cookie_header(&id));
            }
            r
        }
        _ => {
            let (id, is_new) = sessions.begin(cookie);
            let (visits, name) = sessions
                .get_mut(&id)
                .map(|s| (s.visits, s.data.get("name").cloned().unwrap_or_default()))
                .unwrap_or((0, String::new()));
            let page = format!(
                "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Session</title></head><body>\
                 <h1>Session demo</h1>\
                 <p>Session id: <code id=\"sid\">{id}</code></p>\
                 <p>Visits: <b id=\"visits\">{visits}</b> ({new})</p>\
                 <p>Stored name: <b id=\"name\">{name}</b></p>\
                 <input id=\"n\" placeholder=\"your name\"> <button onclick=\"save()\">Save (POST)</button> \
                 <button onclick=\"destroy()\">Destroy session (DELETE)</button>\
                 <script>\
                 const url='{url}';\
                 function save(){{fetch(url,{{method:'POST',headers:{{'Content-Type':'application/x-www-form-urlencoded'}},\
                 body:'name='+encodeURIComponent(document.getElementById('n').value)}}).then(()=>location.reload())}}\
                 function destroy(){{fetch(url,{{method:'DELETE'}}).then(()=>location.reload())}}\
                 </script></body></html>",
                id = id,
                visits = visits,
                new = if is_new { "new session" } else { "returning" },
                name = html_escape(&name),
                url = route.path,
            );
            let mut r = Response::html(200, page);
            if is_new {
                r = r.header("Set-Cookie", &sessions.set_cookie_header(&id));
            }
            r
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::http::{parse_head, Parse};
    use std::time::Duration;

    struct Site {
        cfg: Config,
        dir: PathBuf,
    }

    fn site(name: &str) -> Site {
        let dir = std::env::temp_dir().join(format!("localhost-router-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        for d in ["www", "www/sub", "www/cgi", "other", "uploads"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::write(dir.join("www/index.html"), "ROOT").unwrap();
        fs::write(dir.join("www/a.txt"), "A").unwrap();
        fs::write(dir.join("www/sub/index.html"), "SUB").unwrap();
        fs::write(dir.join("www/cgi/run.py"), "print()").unwrap();
        fs::write(dir.join("other/o.txt"), "OTHER").unwrap();
        let d = dir.to_string_lossy();
        let text = format!(
            "server {{\n ports 18999\n client_max_body_size 1M\n\
             route / {{\n methods GET HEAD\n root {d}/www\n index index.html\n }}\n\
             route /files {{\n methods GET DELETE\n root {d}/www\n autoindex on\n }}\n\
             route /other {{\n methods GET\n root {d}/other\n }}\n\
             route /up {{\n methods POST\n root {d}/www\n upload_dir {d}/uploads\n }}\n\
             route /cgi {{\n methods GET POST\n root {d}/www/cgi\n cgi .py /usr/bin/python3\n }}\n\
             route /moved {{\n methods GET\n redirect 302 /files\n }}\n\
             route /s {{\n methods GET POST DELETE\n handler session\n }}\n}}\n"
        );
        Site { cfg: Config::parse(&text).unwrap(), dir }
    }

    fn req(raw: &str, body: &[u8]) -> Request {
        match parse_head(raw.as_bytes()) {
            Parse::Done(head, _) => Request { head, body: body.to_vec() },
            o => panic!("{:?}", o),
        }
    }

    fn run(s: &Site, method: &str, path: &str, extra: &str, body: &[u8]) -> Outcome {
        let raw = format!("{method} {path} HTTP/1.1\r\nHost: x\r\n{extra}\r\n");
        let r = req(&raw, body);
        let ctx = Ctx {
            server: &s.cfg.servers[0],
            peer: "127.0.0.1:1".parse().unwrap(),
            local: "127.0.0.1:18999".parse().unwrap(),
        };
        let mut sessions = SessionStore::new(Duration::from_secs(60), 100);
        handle(&r, &ctx, &mut sessions)
    }

    fn resp(o: Outcome) -> Response {
        match o {
            Outcome::Response(r) => r,
            Outcome::Cgi(_) => panic!("expected response"),
        }
    }

    #[test]
    fn route_matching_is_longest_prefix_on_segments() {
        let s = site("match");
        let srv = &s.cfg.servers[0];
        assert_eq!(match_route(srv, "/").unwrap().path, "/");
        assert_eq!(match_route(srv, "/a.txt").unwrap().path, "/");
        assert_eq!(match_route(srv, "/files").unwrap().path, "/files");
        assert_eq!(match_route(srv, "/files/x/y").unwrap().path, "/files");
        assert_eq!(match_route(srv, "/filesystem").unwrap().path, "/", "no partial-segment match");
        assert_eq!(match_route(srv, "/cgi/run.py").unwrap().path, "/cgi");
    }

    #[test]
    fn maps_to_correct_directory_root() {
        let s = site("roots");
        let srv = &s.cfg.servers[0];
        let r = match_route(srv, "/other/o.txt").unwrap();
        let p = resolve_path(r, "/other/o.txt").unwrap();
        assert!(p.ends_with("other/o.txt"), "{:?}", p);
        let r = match_route(srv, "/files/sub/index.html").unwrap();
        let p = resolve_path(r, "/files/sub/index.html").unwrap();
        assert!(p.ends_with("www/sub/index.html"), "{:?}", p);
        assert_eq!(resp(run(&s, "GET", "/other/o.txt", "", b"")).body, b"OTHER");
    }

    #[test]
    fn serves_index_file_and_files() {
        let s = site("serve");
        assert_eq!(resp(run(&s, "GET", "/", "", b"")).body, b"ROOT");
        assert_eq!(resp(run(&s, "GET", "/a.txt", "", b"")).body, b"A");
        let r = resp(run(&s, "GET", "/sub/", "", b""));
        assert_eq!(r.body, b"SUB");
    }

    #[test]
    fn directory_without_slash_redirects() {
        let s = site("dirslash");
        let r = resp(run(&s, "GET", "/sub", "", b""));
        assert_eq!(r.status, 301);
        assert!(r.headers.iter().any(|(k, v)| k == "Location" && v == "/sub/"));
    }

    #[test]
    fn redirect_route() {
        let s = site("redir");
        let r = resp(run(&s, "GET", "/moved", "", b""));
        assert_eq!(r.status, 302);
        assert!(r.headers.iter().any(|(k, v)| k == "Location" && v == "/files"));
    }

    #[test]
    fn status_codes_for_errors() {
        let s = site("status");
        assert_eq!(resp(run(&s, "GET", "/missing.html", "", b"")).status, 404);
        assert_eq!(resp(run(&s, "POST", "/a.txt", "", b"")).status, 405);
        assert_eq!(resp(run(&s, "PATCH", "/", "", b"")).status, 405);
        let r = resp(run(&s, "DELETE", "/", "", b""));
        assert_eq!(r.status, 405);
        assert!(r.headers.iter().any(|(k, v)| k == "Allow" && v.contains("GET") && v.contains("HEAD")));
        assert_eq!(resp(run(&s, "GET", "/%zz", "", b"")).status, 400);
        assert_eq!(resp(run(&s, "GET", "/a%00b", "", b"")).status, 400);
        // directory without index and without autoindex
        assert_eq!(resp(run(&s, "GET", "/other/", "", b"")).status, 403);
    }

    #[test]
    fn path_traversal_is_forbidden() {
        let s = site("traversal");
        assert_eq!(resp(run(&s, "GET", "/../other/o.txt", "", b"")).status, 403);
        assert_eq!(resp(run(&s, "GET", "/sub/../../other/o.txt", "", b"")).status, 403);
        assert_eq!(resp(run(&s, "GET", "/%2e%2e/other/o.txt", "", b"")).status, 403);
        assert_eq!(resp(run(&s, "GET", "/files/..%2f..%2fother/o.txt", "", b"")).status, 403);
    }

    #[test]
    fn symlink_escape_is_forbidden() {
        let s = site("symlink");
        std::os::unix::fs::symlink(s.dir.join("other"), s.dir.join("www/escape")).unwrap();
        assert_eq!(resp(run(&s, "GET", "/escape/o.txt", "", b"")).status, 403);
    }

    #[test]
    fn directory_listing() {
        let s = site("listing");
        let r = resp(run(&s, "GET", "/files/", "", b""));
        assert_eq!(r.status, 200);
        let body = String::from_utf8(r.body).unwrap();
        assert!(body.contains("a.txt") && body.contains("sub/"));
    }

    #[test]
    fn delete_removes_file() {
        let s = site("delete");
        fs::write(s.dir.join("www/gone.txt"), "x").unwrap();
        assert_eq!(resp(run(&s, "DELETE", "/files/gone.txt", "", b"")).status, 204);
        assert!(!s.dir.join("www/gone.txt").exists());
        assert_eq!(resp(run(&s, "DELETE", "/files/gone.txt", "", b"")).status, 404);
        assert_eq!(resp(run(&s, "DELETE", "/files/sub", "", b"")).status, 403);
    }

    #[test]
    fn cgi_selected_by_extension() {
        let s = site("cgi");
        match run(&s, "GET", "/cgi/run.py?x=1", "", b"") {
            Outcome::Cgi(spec) => {
                assert_eq!(spec.interpreter, "/usr/bin/python3");
                assert!(spec.script.ends_with("www/cgi/run.py"));
                assert!(spec.workdir.ends_with("www/cgi"));
                let env = |k: &str| spec.env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
                assert_eq!(env("REQUEST_METHOD").as_deref(), Some("GET"));
                assert_eq!(env("QUERY_STRING").as_deref(), Some("x=1"));
                assert_eq!(env("PATH_INFO").as_deref(), Some("/cgi/run.py"));
            }
            _ => panic!("expected CGI"),
        }
        // non-CGI file on a CGI route is served statically
        fs::write(s.dir.join("www/cgi/plain.txt"), "plain").unwrap();
        assert_eq!(resp(run(&s, "GET", "/cgi/plain.txt", "", b"")).body, b"plain");
    }

    #[test]
    fn multipart_upload_is_stored_and_sanitised() {
        let s = site("upload");
        let body = b"--XX\r\nContent-Disposition: form-data; name=\"f\"; filename=\"../../evil name.txt\"\r\n\
Content-Type: text/plain\r\n\r\nhello\r\n--XX\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nignored\r\n--XX--\r\n";
        let r = resp(run(&s, "POST", "/up", "Content-Type: multipart/form-data; boundary=XX\r\n", body));
        assert_eq!(r.status, 201);
        assert_eq!(fs::read(s.dir.join("uploads/evil_name.txt")).unwrap(), b"hello");
    }

    #[test]
    fn raw_upload_and_empty_upload() {
        let s = site("rawup");
        let r = resp(run(&s, "POST", "/up/data.bin", "", b"\x00\x01\x02"));
        assert_eq!(r.status, 201);
        assert_eq!(fs::read(s.dir.join("uploads/data.bin")).unwrap(), b"\x00\x01\x02");
        assert_eq!(resp(run(&s, "POST", "/up", "", b"")).status, 400);
        let bad = resp(run(&s, "POST", "/up", "Content-Type: multipart/form-data; boundary=ZZ\r\n", b"garbage"));
        assert_eq!(bad.status, 400);
    }

    #[test]
    fn multipart_parser_binary_safe() {
        let mut body = b"--B\r\nContent-Disposition: form-data; name=\"f\"; filename=\"b.bin\"\r\n\r\n".to_vec();
        let payload: Vec<u8> = (0..=255u8).collect();
        body.extend_from_slice(&payload);
        body.extend_from_slice(b"\r\n--B--\r\n");
        let parts = parse_multipart(&body, "B").unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].filename.as_deref(), Some("b.bin"));
        assert_eq!(parts[0].data, payload);
        assert_eq!(multipart_boundary("multipart/form-data; boundary=\"abc\"").as_deref(), Some("abc"));
        assert_eq!(multipart_boundary("text/plain"), None);
    }

    #[test]
    fn filename_sanitising() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename(".hidden"), "hidden");
        assert_eq!(sanitize_filename("a b$c.txt"), "a_b_c.txt");
        assert_eq!(sanitize_filename(""), "file");
    }

    #[test]
    fn session_page_sets_cookie_once() {
        let s = site("session");
        let r = resp(run(&s, "GET", "/s", "", b""));
        assert_eq!(r.status, 200);
        let cookie = r.headers.iter().find(|(k, _)| k == "Set-Cookie").map(|(_, v)| v.clone()).unwrap();
        assert!(cookie.starts_with("SESSID=") && cookie.contains("HttpOnly"));
    }

    #[test]
    fn custom_error_page_is_used() {
        let mut s = site("errpage");
        let page = s.dir.join("404.html");
        fs::write(&page, "CUSTOM404").unwrap();
        s.cfg.servers[0].error_pages.insert(404, page.to_string_lossy().into_owned());
        let r = resp(run(&s, "GET", "/nope", "", b""));
        assert_eq!((r.status, r.body), (404, b"CUSTOM404".to_vec()));
    }
}

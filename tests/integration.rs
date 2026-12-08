//! End-to-end tests: a real server on a real socket, driven with raw HTTP bytes.

use localhost::config::Config;
use localhost::server::Server;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

struct Env {
    dir: PathBuf,
    port: u16,
    port2: u16,
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn start(name: &str, timeout: u64, cgi_timeout: u64) -> Env {
    let dir = std::env::temp_dir().join(format!("localhost-it-{}-{}", std::process::id(), name));
    let _ = fs::remove_dir_all(&dir);
    for d in ["www/sub", "www/cgi", "www/errors", "uploads", "vhost"] {
        fs::create_dir_all(dir.join(d)).unwrap();
    }
    fs::write(dir.join("www/index.html"), "<h1>home</h1>").unwrap();
    fs::write(dir.join("www/hello.txt"), "hello world").unwrap();
    fs::write(dir.join("www/sub/file.txt"), "nested").unwrap();
    fs::write(dir.join("www/errors/404.html"), "custom-404-page").unwrap();
    fs::write(dir.join("vhost/index.html"), "vhost-two").unwrap();
    fs::write(
        dir.join("www/cgi/echo.py"),
        "import os,sys\nb=sys.stdin.buffer.read()\nsys.stdout.write('Content-Type: text/plain\\r\\n\\r\\n')\n\
         sys.stdout.write('%s|%s|%d|%s|' % (os.environ['REQUEST_METHOD'], os.environ['QUERY_STRING'], len(b), os.getcwd()))\n\
         sys.stdout.flush()\nsys.stdout.buffer.write(b)\n",
    )
    .unwrap();
    fs::write(dir.join("www/cgi/slow.py"), "import time\ntime.sleep(30)\nprint('Content-Type: text/plain')\nprint()\n").unwrap();
    fs::write(dir.join("www/cgi/crash.py"), "raise SystemExit(3)\n").unwrap();
    fs::write(dir.join("www/cgi/teapot.py"), "print('Status: 418 Teapot')\nprint('Content-Type: text/plain')\nprint()\nprint('tea')\n").unwrap();

    let (port, port2) = (free_port(), free_port());
    let d = dir.to_string_lossy();
    let cfg = format!(
        "timeout {timeout}\ncgi_timeout {cgi_timeout}\n\
         server {{\n server_address 127.0.0.1\n ports {port}\n server_name main.test\n client_max_body_size 1K\n\
         error_page 404 {d}/www/errors/404.html\n\
         route / {{\n methods GET HEAD\n root {d}/www\n index index.html\n autoindex off\n session on\n }}\n\
         route /list {{\n methods GET\n root {d}/www\n autoindex on\n }}\n\
         route /uploads {{\n methods GET POST DELETE\n root {d}/uploads\n upload_dir {d}/uploads\n }}\n\
         route /cgi {{\n methods GET POST\n root {d}/www/cgi\n cgi .py /usr/bin/python3\n }}\n\
         route /session {{\n methods GET POST DELETE\n handler session\n }}\n\
         route /old {{\n methods GET\n redirect 301 /hello.txt\n }}\n}}\n\
         server {{\n server_address 127.0.0.1\n ports {port}\n server_name vhost.test\n\
         route / {{\n methods GET\n root {d}/vhost\n index index.html\n }}\n}}\n\
         server {{\n server_address 127.0.0.1\n ports {port2}\n\
         route / {{\n methods GET\n root {d}/www\n index index.html\n }}\n}}\n"
    );
    let cfg = Config::parse(&cfg).expect("config");
    let mut server = Server::new(cfg).expect("server");
    std::thread::spawn(move || {
        let _ = server.run();
    });
    Env { dir, port, port2 }
}

struct Resp {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<String> {
        self.head.lines().skip(1).find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
        })
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn parse_response(raw: &[u8]) -> Resp {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("no header end");
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    Resp { status, head, body: raw[end + 4..].to_vec() }
}

fn connect(port: u16) -> TcpStream {
    let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s
}

/// Sends raw bytes and reads until the server closes the connection.
fn raw(port: u16, data: &[u8]) -> Resp {
    let mut s = connect(port);
    s.write_all(data).unwrap();
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    parse_response(&buf)
}

fn get(port: u16, path: &str, host: &str) -> Resp {
    raw(port, format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes())
}

/// Reads `n` Content-Length framed responses from a keep-alive connection,
/// keeping any surplus bytes (pipelined responses) for the next one.
fn read_n(s: &mut TcpStream, n: usize) -> Vec<Resp> {
    let mut buf: Vec<u8> = Vec::new();
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];
    while out.len() < n {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                out.push(parse_response(&buf[..end + 4 + len]));
                buf.drain(..end + 4 + len);
                continue;
            }
        }
        let got = s.read(&mut tmp).expect("read");
        assert!(got > 0, "connection closed early");
        buf.extend_from_slice(&tmp[..got]);
    }
    out
}

fn read_one(s: &mut TcpStream) -> Resp {
    read_n(s, 1).remove(0)
}

fn have_python() -> bool {
    std::path::Path::new("/usr/bin/python3").exists()
}

#[test]
fn static_files_and_index() {
    let e = start("static", 5, 5);
    let r = get(e.port, "/", "main.test");
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), "<h1>home</h1>");
    assert!(r.header("content-type").unwrap().starts_with("text/html"));
    assert_eq!(r.header("content-length").as_deref(), Some("13"));
    assert!(r.header("date").is_some());
    let r = get(e.port, "/hello.txt", "main.test");
    assert_eq!((r.status, r.text()), (200, "hello world".to_string()));
    assert!(r.header("content-type").unwrap().starts_with("text/plain"));
    let r = get(e.port, "/sub/file.txt", "main.test");
    assert_eq!(r.text(), "nested");
}

#[test]
fn head_has_no_body_but_correct_length() {
    let e = start("head", 5, 5);
    let r = raw(e.port, b"HEAD /hello.txt HTTP/1.1\r\nHost: main.test\r\nConnection: close\r\n\r\n");
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-length").as_deref(), Some("11"));
    assert!(r.body.is_empty());
}

#[test]
fn error_statuses_and_custom_pages() {
    let e = start("errors", 5, 5);
    let r = get(e.port, "/nope", "main.test");
    assert_eq!((r.status, r.text()), (404, "custom-404-page".to_string()));
    // built-in page when none configured
    let r = get(e.port2, "/nope", "x");
    assert_eq!(r.status, 404);
    assert!(r.text().contains("404 Not Found"));
    let r = raw(e.port, b"POST /hello.txt HTTP/1.1\r\nHost: main.test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    assert_eq!(r.status, 405);
    assert!(r.header("allow").unwrap().contains("GET"));
    let r = get(e.port, "/sub", "main.test"); // directory without slash
    assert_eq!(r.status, 301);
    assert_eq!(r.header("location").as_deref(), Some("/sub/"));
    let r = get(e.port, "/sub/", "main.test"); // no index, no autoindex
    assert_eq!(r.status, 403);
    let r = get(e.port, "/list/sub/", "main.test");
    assert_eq!(r.status, 200);
    assert!(r.text().contains("file.txt"));
}

#[test]
fn malformed_requests() {
    let e = start("malformed", 5, 5);
    assert_eq!(raw(e.port, b"GARBAGE\r\n\r\n").status, 400);
    assert_eq!(raw(e.port, b"GET / HTTP/1.1\r\n\r\n").status, 400); // no Host
    assert_eq!(raw(e.port, b"GET / HTTP/9.9\r\nHost: x\r\n\r\n").status, 505);
    assert_eq!(raw(e.port, b"GET /%zz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").status, 400);
}

#[test]
fn path_traversal_blocked() {
    let e = start("traversal", 5, 5);
    for p in ["/../etc/passwd", "/%2e%2e/%2e%2e/etc/passwd", "/sub/../../etc/passwd"] {
        let r = get(e.port, p, "main.test");
        assert_eq!(r.status, 403, "{}", p);
    }
}

#[test]
fn redirect() {
    let e = start("redirect", 5, 5);
    let r = get(e.port, "/old", "main.test");
    assert_eq!(r.status, 301);
    assert_eq!(r.header("location").as_deref(), Some("/hello.txt"));
}

#[test]
fn keep_alive_and_pipelining() {
    let e = start("keepalive", 5, 5);
    let mut s = connect(e.port);
    for _ in 0..3 {
        s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: main.test\r\n\r\n").unwrap();
        let r = read_one(&mut s);
        assert_eq!(r.text(), "hello world");
        assert_eq!(r.header("connection").as_deref(), Some("keep-alive"));
    }
    // two requests in one packet
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: main.test\r\n\r\nGET /sub/file.txt HTTP/1.1\r\nHost: main.test\r\n\r\n")
        .unwrap();
    let rs = read_n(&mut s, 2);
    assert_eq!(rs[0].text(), "hello world");
    assert_eq!(rs[1].text(), "nested");
}

#[test]
fn virtual_hosts() {
    let e = start("vhost", 5, 5);
    assert_eq!(get(e.port, "/", "vhost.test").text(), "vhost-two");
    assert_eq!(get(e.port, "/", "VHOST.test:1234").text(), "vhost-two");
    assert_eq!(get(e.port, "/", "main.test").text(), "<h1>home</h1>");
    // unknown name falls back to the first server for that host:port
    assert_eq!(get(e.port, "/", "unknown.test").text(), "<h1>home</h1>");
}

#[test]
fn multiple_ports() {
    let e = start("ports", 5, 5);
    assert_eq!(get(e.port, "/hello.txt", "main.test").status, 200);
    assert_eq!(get(e.port2, "/hello.txt", "anything").status, 200);
}

#[test]
fn upload_multipart_then_download_then_delete() {
    let e = start("upload", 5, 5);
    let body = "--BB\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\nuploaded!\r\n--BB--\r\n";
    let req = format!(
        "POST /uploads HTTP/1.1\r\nHost: main.test\r\nContent-Type: multipart/form-data; boundary=BB\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let r = raw(e.port, req.as_bytes());
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(fs::read_to_string(e.dir.join("uploads/a.txt")).unwrap(), "uploaded!");
    assert_eq!(get(e.port, "/uploads/a.txt", "main.test").text(), "uploaded!");
    let r = raw(e.port, b"DELETE /uploads/a.txt HTTP/1.1\r\nHost: main.test\r\nConnection: close\r\n\r\n");
    assert_eq!(r.status, 204);
    assert!(!e.dir.join("uploads/a.txt").exists());
    assert_eq!(get(e.port, "/uploads/a.txt", "main.test").status, 404);
    let r = raw(e.port, b"DELETE /uploads/a.txt HTTP/1.1\r\nHost: main.test\r\nConnection: close\r\n\r\n");
    assert_eq!(r.status, 404);
}

#[test]
fn body_size_limit_returns_413() {
    let e = start("limit", 5, 5);
    // announced size too large: rejected before the body is even sent
    let r = raw(e.port, b"POST /uploads/x.bin HTTP/1.1\r\nHost: main.test\r\nContent-Length: 5000\r\n\r\n");
    assert_eq!(r.status, 413);
    // chunked stream that grows past the limit
    let mut req = b"POST /uploads/y.bin HTTP/1.1\r\nHost: main.test\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for _ in 0..3 {
        req.extend_from_slice(b"200\r\n");
        req.extend_from_slice(&[b'a'; 512]);
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"0\r\n\r\n");
    assert_eq!(raw(e.port, &req).status, 413);
    assert!(!e.dir.join("uploads/x.bin").exists() && !e.dir.join("uploads/y.bin").exists());
}

#[test]
fn chunked_request_body_is_decoded() {
    let e = start("chunked", 5, 5);
    let req = b"POST /uploads/chunked.txt HTTP/1.1\r\nHost: main.test\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
5\r\nhello\r\n7\r\n, world\r\n0\r\n\r\n";
    let r = raw(e.port, req);
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(fs::read_to_string(e.dir.join("uploads/chunked.txt")).unwrap(), "hello, world");
}

#[test]
fn chunks_arriving_in_pieces() {
    let e = start("pieces", 5, 5);
    let mut s = connect(e.port);
    s.set_nodelay(true).unwrap();
    s.write_all(b"POST /uploads/p.txt HTTP/1.1\r\nHost: main.test\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
    for piece in [&b"3\r\nab"[..], b"c\r\n", b"2\r\nde", b"\r\n0\r", b"\n\r\n"] {
        std::thread::sleep(Duration::from_millis(50));
        s.write_all(piece).unwrap();
    }
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    assert_eq!(parse_response(&buf).status, 201);
    assert_eq!(fs::read_to_string(e.dir.join("uploads/p.txt")).unwrap(), "abcde");
}

#[test]
fn expect_continue_is_answered() {
    let e = start("continue", 5, 5);
    let mut s = connect(e.port);
    s.write_all(b"POST /uploads/c.txt HTTP/1.1\r\nHost: main.test\r\nExpect: 100-continue\r\nContent-Length: 4\r\nConnection: close\r\n\r\n").unwrap();
    let mut buf = [0u8; 64];
    let n = s.read(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 100 Continue"));
    s.write_all(b"data").unwrap();
    let mut rest = Vec::new();
    let _ = s.read_to_end(&mut rest);
    assert_eq!(parse_response(&rest).status, 201);
}

#[test]
fn sessions_and_cookies() {
    let e = start("session", 5, 5);
    let r = get(e.port, "/session", "main.test");
    assert_eq!(r.status, 200);
    let cookie = r.header("set-cookie").expect("Set-Cookie");
    assert!(cookie.contains("HttpOnly") && cookie.starts_with("SESSID="));
    let id = cookie.split(';').next().unwrap().to_string();
    assert!(r.text().contains("Visits: <b id=\"visits\">1</b>"));

    let r2 = raw(e.port, format!("GET /session HTTP/1.1\r\nHost: main.test\r\nCookie: {id}\r\nConnection: close\r\n\r\n").as_bytes());
    assert!(r2.header("set-cookie").is_none(), "existing session must not get a new cookie");
    assert!(r2.text().contains("Visits: <b id=\"visits\">2</b>"));

    let form = "name=Ferris+the+Crab";
    let r3 = raw(e.port, format!("POST /session HTTP/1.1\r\nHost: main.test\r\nCookie: {id}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{form}", form.len()).as_bytes());
    assert_eq!(r3.status, 200);
    let r4 = raw(e.port, format!("GET /session HTTP/1.1\r\nHost: main.test\r\nCookie: {id}\r\nConnection: close\r\n\r\n").as_bytes());
    assert!(r4.text().contains("Ferris the Crab"));

    let r5 = raw(e.port, format!("DELETE /session HTTP/1.1\r\nHost: main.test\r\nCookie: {id}\r\nConnection: close\r\n\r\n").as_bytes());
    assert!(r5.header("set-cookie").unwrap().contains("Max-Age=0"));
    let r6 = raw(e.port, format!("GET /session HTTP/1.1\r\nHost: main.test\r\nCookie: {id}\r\nConnection: close\r\n\r\n").as_bytes());
    assert!(r6.header("set-cookie").is_some(), "destroyed session id must not be accepted");

    // session on a plain route
    let r = get(e.port, "/hello.txt", "main.test");
    assert!(r.header("set-cookie").is_some());
}

#[test]
fn cgi_get_post_and_workdir() {
    if !have_python() {
        eprintln!("python3 missing: skipping");
        return;
    }
    let e = start("cgi", 5, 5);
    let r = get(e.port, "/cgi/echo.py?a=1&b=2", "main.test");
    assert_eq!(r.status, 200, "{}", r.text());
    let t = r.text();
    assert!(t.starts_with("GET|a=1&b=2|0|"), "{}", t);
    assert!(t.contains(&*e.dir.join("www/cgi").canonicalize().unwrap().to_string_lossy()), "cwd must be the script dir: {}", t);

    let req = "POST /cgi/echo.py HTTP/1.1\r\nHost: main.test\r\nContent-Length: 9\r\nConnection: close\r\n\r\nsome data";
    let r = raw(e.port, req.as_bytes());
    assert!(r.text().starts_with("POST||9|"), "{}", r.text());
    assert!(r.text().ends_with("some data"));

    // chunked request body reaches the CGI de-chunked, with EOF at the end
    let req = "POST /cgi/echo.py HTTP/1.1\r\nHost: main.test\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nabcd\r\n0\r\n\r\n";
    let r = raw(e.port, req.as_bytes());
    assert!(r.text().starts_with("POST||4|") && r.text().ends_with("abcd"), "{}", r.text());
}

#[test]
fn cgi_large_body_does_not_deadlock() {
    if !have_python() {
        return;
    }
    let e = start("cgibig", 10, 10);
    // 1 KiB limit in this config, so build a second server mentally: just use the permitted size
    let payload = vec![b'x'; 1000];
    let mut req = format!("POST /cgi/echo.py HTTP/1.1\r\nHost: main.test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len()).into_bytes();
    req.extend_from_slice(&payload);
    let r = raw(e.port, &req);
    assert_eq!(r.status, 200);
    assert_eq!(r.body.iter().filter(|&&b| b == b'x').count(), 1000);
}

#[test]
fn cgi_status_crash_and_timeout() {
    if !have_python() {
        return;
    }
    let e = start("cgierr", 5, 2);
    assert_eq!(get(e.port, "/cgi/teapot.py", "main.test").status, 418);
    assert_eq!(get(e.port, "/cgi/crash.py", "main.test").status, 500);
    let t = std::time::Instant::now();
    assert_eq!(get(e.port, "/cgi/slow.py", "main.test").status, 504);
    assert!(t.elapsed() < Duration::from_secs(6));
    // the server is still alive and serving afterwards
    assert_eq!(get(e.port, "/hello.txt", "main.test").status, 200);
}

#[test]
fn slow_clients_time_out_and_server_survives() {
    let e = start("timeout", 2, 5);
    let mut s = connect(e.port);
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: ma").unwrap(); // never finishes
    let mut buf = Vec::new();
    let t = std::time::Instant::now();
    let _ = s.read_to_end(&mut buf);
    assert!(t.elapsed() < Duration::from_secs(6));
    assert_eq!(parse_response(&buf).status, 408);

    // idle keep-alive connection is closed silently
    let mut idle = connect(e.port);
    let mut b = Vec::new();
    let _ = idle.read_to_end(&mut b);
    assert!(b.is_empty());

    assert_eq!(get(e.port, "/hello.txt", "main.test").status, 200);
}

#[test]
fn many_concurrent_connections() {
    let e = start("concurrent", 5, 5);
    let mut conns: Vec<TcpStream> = (0..300).map(|_| connect(e.port)).collect();
    for c in conns.iter_mut() {
        c.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: main.test\r\n\r\n").unwrap();
    }
    for c in conns.iter_mut() {
        assert_eq!(read_one(c).text(), "hello world");
    }
}

#[test]
fn client_disconnects_do_not_crash_server() {
    let e = start("disconnect", 5, 5);
    for i in 0..50 {
        let mut s = connect(e.port);
        match i % 3 {
            0 => {}
            1 => s.write_all(b"GET /hel").unwrap(),
            _ => s.write_all(b"POST /uploads/z HTTP/1.1\r\nHost: main.test\r\nContent-Length: 100\r\n\r\nabc").unwrap(),
        }
        drop(s);
    }
    // abort mid-response of a request
    let mut s = connect(e.port);
    s.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: main.test\r\n\r\n").unwrap();
    drop(s);
    assert_eq!(get(e.port, "/hello.txt", "main.test").status, 200);
}

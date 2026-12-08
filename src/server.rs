//! The event loop.
//!
//! One process, one thread, one epoll instance. Every socket (listeners, clients)
//! and every CGI pipe is non-blocking and registered in epoll. Each loop
//! iteration calls `epoll_wait` exactly once and then performs at most one
//! `read` or one `write` per ready descriptor, so every I/O operation is
//! gated by epoll readiness.
//!
//! Connection state machine:
//!
//! ```text
//!            request complete                 response written
//!  Reading ───────────────────► Writing ───────────────────────► Reading   (keep-alive)
//!     │  └── CGI route ──► Cgi ──► (CGI output ready) ──► Writing └────────► Lingering ► close
//! ```

use crate::cgi::{self, CgiJob, MAX_CGI_OUTPUT};
use crate::config::Config;
use crate::epoll::{self, Epoll, ERR, HUP, IN, OUT};
use crate::http::{parse_body, parse_head, Head, Parse, Request, Response};
use crate::router::{self, CgiSpec, Ctx, Outcome};
use crate::session::SessionStore;
use std::collections::{BTreeMap, HashMap};
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::io::{AsRawFd, RawFd};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::Child;
use std::time::{Duration, Instant};

const MAX_CGI_JOBS: usize = 64;
const LINGER: Duration = Duration::from_secs(2);

#[derive(PartialEq, Clone, Copy, Debug)]
enum State {
    Reading,
    Cgi,
    Writing,
    /// Response sent, write side shut down; draining the client's remaining bytes so
    /// that closing does not reset the connection before the client reads our answer.
    Lingering,
}

struct Listener {
    sock: TcpListener,
    local: SocketAddr,
    /// Indices into `Config::servers`; the first is the default server.
    servers: Vec<usize>,
}

struct Conn {
    stream: TcpStream,
    peer: SocketAddr,
    local: SocketAddr,
    listener_fd: RawFd,
    server_idx: usize,
    rbuf: Vec<u8>,
    head: Option<Head>,
    wbuf: Vec<u8>,
    woff: usize,
    state: State,
    close_after: bool,
    last_active: Instant,
    req_started: Option<Instant>,
    linger_since: Instant,
    cgi: Option<CgiJob>,
    cgi_keep: bool,
    cgi_head_only: bool,
    sent_continue: bool,
    interest: u32,
}

impl Conn {
    fn new(stream: TcpStream, peer: SocketAddr, local: SocketAddr, listener_fd: RawFd, server_idx: usize) -> Conn {
        let now = Instant::now();
        Conn {
            stream,
            peer,
            local,
            listener_fd,
            server_idx,
            rbuf: Vec::new(),
            head: None,
            wbuf: Vec::new(),
            woff: 0,
            state: State::Reading,
            close_after: false,
            last_active: now,
            req_started: None,
            linger_since: now,
            cgi: None,
            cgi_keep: false,
            cgi_head_only: false,
            sent_continue: false,
            interest: IN,
        }
    }
}

enum CgiAct {
    Nothing,
    CloseStdin,
    Finish(Option<u16>),
}

pub struct Server {
    cfg: Config,
    epoll: Epoll,
    listeners: HashMap<RawFd, Listener>,
    conns: HashMap<RawFd, Conn>,
    /// CGI pipe fd -> owning client fd
    cgi_fds: HashMap<RawFd, RawFd>,
    sessions: SessionStore,
    zombies: Vec<Child>,
    max_conns: usize,
    last_sweep: Instant,
    last_session_sweep: Instant,
}

impl Server {
    pub fn new(cfg: Config) -> Result<Server, String> {
        let fd_limit = epoll::raise_fd_limit();
        let epoll = Epoll::new().map_err(|e| format!("epoll_create: {}", e))?;

        // One listening socket per distinct host:port; servers sharing it are virtual hosts.
        let mut groups: BTreeMap<SocketAddr, Vec<usize>> = BTreeMap::new();
        for (i, s) in cfg.servers.iter().enumerate() {
            let ip = s.ip()?;
            for &p in &s.ports {
                groups.entry(SocketAddr::new(ip, p)).or_default().push(i);
            }
        }
        let mut listeners = HashMap::new();
        let mut bind_errors = Vec::new();
        for (addr, servers) in groups {
            // A failing address (port in use, ...) only disables the servers on it.
            let sock = match TcpListener::bind(addr) {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("cannot bind {}: {}", addr, e);
                    eprintln!("error: {} (servers on this address are not started)", msg);
                    bind_errors.push(msg);
                    continue;
                }
            };
            if sock.set_nonblocking(true).is_err() {
                continue;
            }
            let fd = sock.as_raw_fd();
            if epoll.add(fd, IN).is_err() {
                continue;
            }
            listeners.insert(fd, Listener { sock, local: addr, servers });
        }
        if listeners.is_empty() {
            return Err(if bind_errors.is_empty() { "no listening socket".to_string() } else { bind_errors.join("; ") });
        }
        let now = Instant::now();
        Ok(Server {
            cfg,
            epoll,
            listeners,
            conns: HashMap::new(),
            cgi_fds: HashMap::new(),
            sessions: SessionStore::new(Duration::from_secs(3600), 10_000),
            zombies: Vec::new(),
            max_conns: fd_limit.saturating_sub(128).clamp(64, 60_000),
            last_sweep: now,
            last_session_sweep: now,
        })
    }

    pub fn local_addrs(&self) -> Vec<SocketAddr> {
        let mut v: Vec<SocketAddr> = self.listeners.values().map(|l| l.local).collect();
        v.sort();
        v
    }

    /// Runs forever. Panics inside a single event handler only drop that connection.
    pub fn run(&mut self) -> std::io::Result<()> {
        let mut events = epoll::empty_events(512);
        loop {
            let n = match self.epoll.wait(&mut events, 1000) {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("epoll_wait failed: {}", e);
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            };
            for ev in events.iter().take(n) {
                let fd = ev.u64 as RawFd;
                let flags = ev.events;
                let r = catch_unwind(AssertUnwindSafe(|| self.handle_event(fd, flags)));
                if r.is_err() {
                    eprintln!("internal error while handling fd {}; dropping connection", fd);
                    self.close_conn(fd);
                }
            }
            self.maintenance();
        }
    }

    fn handle_event(&mut self, fd: RawFd, flags: u32) {
        if self.listeners.contains_key(&fd) {
            self.accept(fd);
        } else if self.conns.contains_key(&fd) {
            self.conn_event(fd, flags);
        } else if self.cgi_fds.contains_key(&fd) {
            self.cgi_event(fd, flags);
        } else {
            self.epoll.delete(fd); // stale event for an fd we no longer track
        }
    }

    // ------------------------------------------------------------ accepting

    fn accept(&mut self, lfd: RawFd) {
        for _ in 0..128 {
            let res = match self.listeners.get(&lfd) {
                Some(l) => l.sock.accept(),
                None => return,
            };
            match res {
                Ok((stream, peer)) => {
                    if self.conns.len() >= self.max_conns {
                        continue; // dropping the stream closes it
                    }
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let _ = stream.set_nodelay(true);
                    let fd = stream.as_raw_fd();
                    if self.epoll.add(fd, IN).is_err() {
                        continue;
                    }
                    let (local_default, idx) = match self.listeners.get(&lfd) {
                        Some(l) => (l.local, l.servers[0]),
                        None => return,
                    };
                    let local = stream.local_addr().unwrap_or(local_default);
                    self.conns.insert(fd, Conn::new(stream, peer, local, lfd, idx));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::ConnectionAborted) => continue,
                Err(_) => return, // e.g. EMFILE: try again on the next epoll round
            }
        }
    }

    // ------------------------------------------------------------ client I/O

    fn conn_event(&mut self, fd: RawFd, flags: u32) {
        if flags & ERR != 0 {
            self.close_conn(fd);
            return;
        }
        if flags & IN != 0 {
            self.on_readable(fd);
        }
        if flags & OUT != 0 {
            self.on_writable(fd);
        }
        if flags & HUP != 0 && flags & (IN | OUT) == 0 {
            self.close_conn(fd);
        }
    }

    fn on_readable(&mut self, fd: RawFd) {
        let mut buf = [0u8; 65536];
        let (res, state) = match self.conns.get_mut(&fd) {
            Some(c) if c.state == State::Reading || c.state == State::Lingering => (c.stream.read(&mut buf), c.state),
            _ => return,
        };
        match res {
            Ok(0) => self.close_conn(fd),
            Ok(n) => {
                if state == State::Lingering {
                    return; // discard
                }
                if let Some(c) = self.conns.get_mut(&fd) {
                    if c.rbuf.is_empty() && c.head.is_none() {
                        c.req_started = Some(Instant::now());
                    }
                    c.rbuf.extend_from_slice(&buf[..n]);
                    c.last_active = Instant::now();
                }
                self.advance(fd);
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(_) => self.close_conn(fd),
        }
    }

    fn on_writable(&mut self, fd: RawFd) {
        let mut failed = false;
        let mut drained = false;
        match self.conns.get_mut(&fd) {
            None => return,
            Some(c) => {
                if c.woff < c.wbuf.len() {
                    match c.stream.write(&c.wbuf[c.woff..]) {
                        Ok(n) => {
                            c.woff += n;
                            c.last_active = Instant::now();
                        }
                        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => return,
                        Err(_) => failed = true,
                    }
                }
                if !failed && c.woff >= c.wbuf.len() {
                    drained = true;
                }
            }
        }
        if failed {
            self.close_conn(fd);
            return;
        }
        if !drained {
            return;
        }
        let mut resume = false;
        if let Some(c) = self.conns.get_mut(&fd) {
            c.wbuf.clear();
            c.woff = 0;
            if c.wbuf.capacity() > (256 << 10) {
                c.wbuf = Vec::new();
            }
            if c.state == State::Writing {
                if c.close_after {
                    let _ = c.stream.shutdown(Shutdown::Write);
                    c.state = State::Lingering;
                    c.linger_since = Instant::now();
                    c.rbuf.clear();
                    c.head = None;
                } else {
                    c.state = State::Reading;
                    c.last_active = Instant::now();
                    resume = !c.rbuf.is_empty();
                }
            }
        }
        self.set_interest(fd);
        if resume {
            self.advance(fd); // pipelined request already buffered
        }
    }

    fn set_interest(&mut self, fd: RawFd) {
        let mut bad = false;
        if let Some(c) = self.conns.get_mut(&fd) {
            let mut ev = 0;
            if c.state == State::Reading || c.state == State::Lingering {
                ev |= IN;
            }
            if c.woff < c.wbuf.len() {
                ev |= OUT;
            }
            if ev != c.interest {
                if self.epoll.modify(fd, ev).is_err() {
                    bad = true;
                } else {
                    c.interest = ev;
                }
            }
        }
        if bad {
            self.close_conn(fd);
        }
    }

    // ------------------------------------------------------------ request pipeline

    fn pick_server(&self, lfd: RawFd, host: Option<&str>) -> usize {
        let l = match self.listeners.get(&lfd) {
            Some(l) => l,
            None => return 0,
        };
        if let Some(h) = host {
            let h = h.to_ascii_lowercase();
            for &i in &l.servers {
                if self.cfg.servers[i].names.iter().any(|n| *n == h) {
                    return i;
                }
            }
        }
        l.servers[0]
    }

    /// Parses as many complete requests as are buffered, one at a time.
    fn advance(&mut self, fd: RawFd) {
        loop {
            let need_head = match self.conns.get(&fd) {
                Some(c) if c.state == State::Reading => c.head.is_none(),
                _ => return,
            };
            if need_head {
                let parsed = match self.conns.get(&fd) {
                    Some(c) if !c.rbuf.is_empty() => parse_head(&c.rbuf),
                    _ => return,
                };
                match parsed {
                    Parse::Incomplete => return,
                    Parse::Err(code) => {
                        self.respond_error(fd, code);
                        return;
                    }
                    Parse::Done(head, used) => {
                        let lfd = match self.conns.get(&fd) {
                            Some(c) => c.listener_fd,
                            None => return,
                        };
                        let idx = self.pick_server(lfd, head.host());
                        if let Some(c) = self.conns.get_mut(&fd) {
                            c.rbuf.drain(..used);
                            c.server_idx = idx;
                            c.head = Some(head);
                        }
                    }
                }
            }
            let parsed = match self.conns.get(&fd) {
                Some(c) => match &c.head {
                    Some(h) => parse_body(h, &c.rbuf, self.cfg.servers[c.server_idx].max_body),
                    None => return,
                },
                None => return,
            };
            match parsed {
                Parse::Incomplete => {
                    self.maybe_send_continue(fd);
                    return;
                }
                Parse::Err(code) => {
                    self.respond_error(fd, code);
                    return;
                }
                Parse::Done(body, used) => {
                    let head = match self.conns.get_mut(&fd) {
                        Some(c) => {
                            c.rbuf.drain(..used);
                            c.req_started = if c.rbuf.is_empty() { None } else { Some(Instant::now()) };
                            c.sent_continue = false;
                            match c.head.take() {
                                Some(h) => h,
                                None => return,
                            }
                        }
                        None => return,
                    };
                    self.dispatch_request(fd, Request { head, body });
                }
            }
        }
    }

    fn maybe_send_continue(&mut self, fd: RawFd) {
        if let Some(c) = self.conns.get_mut(&fd) {
            if let Some(h) = &c.head {
                if h.expects_continue() && !c.sent_continue {
                    c.sent_continue = true;
                    c.wbuf.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
                }
            }
        }
        self.set_interest(fd);
    }

    fn dispatch_request(&mut self, fd: RawFd, req: Request) {
        let (idx, peer, local) = match self.conns.get(&fd) {
            Some(c) => (c.server_idx, c.peer, c.local),
            None => return,
        };
        let keep = req.head.keep_alive();
        let head_only = req.head.method == "HEAD";
        let outcome = {
            let ctx = Ctx { server: &self.cfg.servers[idx], peer, local };
            router::handle(&req, &ctx, &mut self.sessions)
        };
        match outcome {
            Outcome::Response(r) => self.queue_response(fd, r, keep, head_only),
            Outcome::Cgi(spec) => self.start_cgi(fd, spec, keep, head_only),
        }
    }

    fn queue_response(&mut self, fd: RawFd, resp: Response, keep: bool, head_only: bool) {
        match self.conns.get_mut(&fd) {
            Some(c) => {
                let bytes = resp.serialize(head_only, keep);
                c.wbuf.extend_from_slice(&bytes);
                c.close_after = !keep;
                c.state = State::Writing;
                c.last_active = Instant::now();
            }
            None => return,
        }
        self.set_interest(fd);
    }

    /// Protocol-level error: answer and close.
    fn respond_error(&mut self, fd: RawFd, code: u16) {
        let resp = match self.conns.get(&fd) {
            Some(c) => router::error_response(Some(&self.cfg.servers[c.server_idx]), code),
            None => return,
        };
        self.queue_response(fd, resp, false, false);
    }

    // ------------------------------------------------------------ CGI

    fn start_cgi(&mut self, fd: RawFd, spec: CgiSpec, keep: bool, head_only: bool) {
        let idx = match self.conns.get(&fd) {
            Some(c) => c.server_idx,
            None => return,
        };
        if self.cgi_fds.len() >= MAX_CGI_JOBS * 2 {
            let r = router::error_response(Some(&self.cfg.servers[idx]), 503);
            self.queue_response(fd, r, keep, head_only);
            return;
        }
        let mut job = match CgiJob::spawn(spec) {
            Ok(j) => j,
            Err(_) => {
                let r = router::error_response(Some(&self.cfg.servers[idx]), 500);
                self.queue_response(fd, r, keep, head_only);
                return;
            }
        };
        let mut ok = true;
        if let Some(o) = job.stdout_fd() {
            ok = self.epoll.add(o, IN).is_ok();
            if ok {
                self.cgi_fds.insert(o, fd);
            }
        }
        if ok {
            if let Some(i) = job.stdin_fd() {
                ok = self.epoll.add(i, OUT).is_ok();
                if ok {
                    self.cgi_fds.insert(i, fd);
                }
            }
        }
        if !ok {
            for p in [job.stdin_fd(), job.stdout_fd()].into_iter().flatten() {
                self.epoll.delete(p);
                self.cgi_fds.remove(&p);
            }
            let _ = job.child.kill();
            let _ = job.child.wait();
            let r = router::error_response(Some(&self.cfg.servers[idx]), 500);
            self.queue_response(fd, r, keep, head_only);
            return;
        }
        if let Some(c) = self.conns.get_mut(&fd) {
            c.cgi = Some(job);
            c.cgi_keep = keep;
            c.cgi_head_only = head_only;
            c.state = State::Cgi;
            c.last_active = Instant::now();
        }
        self.set_interest(fd);
    }

    fn cgi_event(&mut self, pfd: RawFd, flags: u32) {
        let cfd = match self.cgi_fds.get(&pfd) {
            Some(&c) => c,
            None => {
                self.epoll.delete(pfd);
                return;
            }
        };
        let mut act = CgiAct::Nothing;
        let mut orphan = false;
        match self.conns.get_mut(&cfd).and_then(|c| c.cgi.as_mut()) {
            None => orphan = true,
            Some(job) => {
                if job.stdout_fd() == Some(pfd) {
                    if flags & (IN | HUP | ERR) != 0 {
                        let mut buf = [0u8; 65536];
                        let r = match job.stdout.as_mut() {
                            Some(s) => s.read(&mut buf),
                            None => Ok(0),
                        };
                        match r {
                            Ok(0) => act = CgiAct::Finish(None),
                            Ok(n) => {
                                job.output.extend_from_slice(&buf[..n]);
                                if job.output.len() > MAX_CGI_OUTPUT {
                                    act = CgiAct::Finish(Some(502));
                                }
                            }
                            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                            Err(_) => act = CgiAct::Finish(Some(502)),
                        }
                    }
                } else if job.stdin_fd() == Some(pfd) {
                    if flags & OUT != 0 {
                        let r = match job.stdin.as_mut() {
                            Some(s) => s.write(&job.input[job.in_off..]),
                            None => Ok(0),
                        };
                        match r {
                            Ok(n) => {
                                job.in_off += n;
                                if job.in_off >= job.input.len() {
                                    act = CgiAct::CloseStdin;
                                }
                            }
                            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                            Err(_) => act = CgiAct::CloseStdin, // child stopped reading: not fatal
                        }
                    } else if flags & (ERR | HUP) != 0 {
                        act = CgiAct::CloseStdin;
                    }
                }
            }
        }
        if orphan {
            self.cgi_fds.remove(&pfd);
            self.epoll.delete(pfd);
            return;
        }
        match act {
            CgiAct::Nothing => {}
            CgiAct::CloseStdin => {
                self.epoll.delete(pfd);
                self.cgi_fds.remove(&pfd);
                if let Some(j) = self.conns.get_mut(&cfd).and_then(|c| c.cgi.as_mut()) {
                    j.stdin = None; // dropping closes the pipe: the script sees EOF
                }
            }
            CgiAct::Finish(code) => self.finish_cgi(cfd, code),
        }
    }

    fn finish_cgi(&mut self, cfd: RawFd, failure: Option<u16>) {
        let (mut job, keep, head_only, idx) = match self.conns.get_mut(&cfd) {
            Some(c) => match c.cgi.take() {
                Some(j) => (j, c.cgi_keep, c.cgi_head_only, c.server_idx),
                None => return,
            },
            None => return,
        };
        for p in [job.stdin_fd(), job.stdout_fd()].into_iter().flatten() {
            self.epoll.delete(p);
            self.cgi_fds.remove(&p);
        }
        job.stdin = None;
        job.stdout = None;
        if failure.is_some() {
            let _ = job.child.kill();
        }
        let server = &self.cfg.servers[idx];
        let resp = match failure {
            Some(code) => router::error_response(Some(server), code),
            None => cgi::parse_output(&job.output).unwrap_or_else(|| router::error_response(Some(server), 500)),
        };
        // Reap now if possible, otherwise later (never block the loop).
        if !matches!(job.child.try_wait(), Ok(Some(_))) {
            self.zombies.push(job.child);
        }
        self.queue_response(cfd, resp, keep, head_only);
    }

    // ------------------------------------------------------------ housekeeping

    fn close_conn(&mut self, fd: RawFd) {
        if let Some(mut c) = self.conns.remove(&fd) {
            self.epoll.delete(fd);
            if let Some(mut job) = c.cgi.take() {
                for p in [job.stdin_fd(), job.stdout_fd()].into_iter().flatten() {
                    self.epoll.delete(p);
                    self.cgi_fds.remove(&p);
                }
                job.stdin = None;
                job.stdout = None;
                let _ = job.child.kill();
                if !matches!(job.child.try_wait(), Ok(Some(_))) {
                    self.zombies.push(job.child);
                }
            }
            // `c.stream` is dropped here, closing the socket.
        }
    }

    fn maintenance(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_sweep) < Duration::from_millis(500) {
            return;
        }
        self.last_sweep = now;
        let timeout = Duration::from_secs(self.cfg.timeout);
        let cgi_timeout = Duration::from_secs(self.cfg.cgi_timeout);

        let mut close = Vec::new();
        let mut timed_out = Vec::new();
        let mut cgi_timed_out = Vec::new();
        for (&fd, c) in &self.conns {
            match c.state {
                State::Reading => match c.req_started {
                    Some(t) if now.duration_since(t) > timeout => timed_out.push(fd),
                    Some(_) => {}
                    None => {
                        if now.duration_since(c.last_active) > timeout {
                            close.push(fd); // idle keep-alive connection
                        }
                    }
                },
                State::Writing => {
                    if now.duration_since(c.last_active) > timeout {
                        close.push(fd);
                    }
                }
                State::Cgi => {
                    if let Some(j) = &c.cgi {
                        if now.duration_since(j.started) > cgi_timeout {
                            cgi_timed_out.push(fd);
                        }
                    }
                }
                State::Lingering => {
                    if now.duration_since(c.linger_since) > LINGER {
                        close.push(fd);
                    }
                }
            }
        }
        for fd in close {
            self.close_conn(fd);
        }
        for fd in timed_out {
            self.respond_error(fd, 408);
        }
        for fd in cgi_timed_out {
            self.finish_cgi(fd, Some(504));
        }
        self.zombies.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        if now.duration_since(self.last_session_sweep) > Duration::from_secs(10) {
            self.last_session_sweep = now;
            self.sessions.sweep();
        }
    }
}

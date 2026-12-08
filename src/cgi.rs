//! CGI support: spawning the interpreter and parsing its output.
//!
//! The child's stdin/stdout are non-blocking pipes registered in the server's
//! epoll instance, so CGI I/O never blocks the event loop.

use crate::epoll::set_nonblocking;
use crate::http::Response;
use crate::router::CgiSpec;
use crate::util::find_subslice;
use std::io;
use std::os::unix::io::{AsRawFd, RawFd};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Instant;

pub const MAX_CGI_OUTPUT: usize = 64 << 20;

pub struct CgiJob {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub input: Vec<u8>,
    pub in_off: usize,
    pub output: Vec<u8>,
    pub started: Instant,
}

impl CgiJob {
    pub fn spawn(spec: CgiSpec) -> io::Result<CgiJob> {
        let mut cmd = Command::new(&spec.interpreter);
        cmd.arg(&spec.script)
            .current_dir(&spec.workdir) // relative paths inside the script work as expected
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Ok(p) = std::env::var("PATH") {
            cmd.env("PATH", p);
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let setup = (|| -> io::Result<()> {
            if let Some(s) = &stdin {
                set_nonblocking(s.as_raw_fd())?;
            }
            if let Some(s) = &stdout {
                set_nonblocking(s.as_raw_fd())?;
            }
            Ok(())
        })();
        if let Err(e) = setup {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        let mut job = CgiJob {
            child,
            stdin,
            stdout,
            input: spec.body,
            in_off: 0,
            output: Vec::new(),
            started: Instant::now(),
        };
        if job.input.is_empty() {
            job.stdin = None; // EOF immediately: the script sees an empty body
        }
        Ok(job)
    }

    pub fn stdin_fd(&self) -> Option<RawFd> {
        self.stdin.as_ref().map(|s| s.as_raw_fd())
    }

    pub fn stdout_fd(&self) -> Option<RawFd> {
        self.stdout.as_ref().map(|s| s.as_raw_fd())
    }
}

/// Parses CGI output: header block, blank line, body. Honors `Status:`.
pub fn parse_output(out: &[u8]) -> Option<Response> {
    let (head_end, sep_len) = match (find_subslice(out, b"\r\n\r\n", 0), find_subslice(out, b"\n\n", 0)) {
        (Some(a), Some(b)) if b < a => (b, 2),
        (Some(a), _) => (a, 4),
        (None, Some(b)) => (b, 2),
        (None, None) => return None,
    };
    let head = std::str::from_utf8(&out[..head_end]).ok()?;
    let body = out[head_end + sep_len..].to_vec();
    let mut status = 200u16;
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in head.lines() {
        if line.is_empty() {
            continue;
        }
        let (k, v) = line.split_once(':')?;
        let (k, v) = (k.trim(), v.trim());
        if k.eq_ignore_ascii_case("status") {
            status = v.split_whitespace().next()?.parse().ok()?;
            if !(100..=599).contains(&status) {
                return None;
            }
        } else {
            headers.push((k.to_string(), v.to_string()));
        }
    }
    if let Some((_, loc)) = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("location")) {
        let _ = loc;
        if status == 200 {
            status = 302;
        }
    }
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) && !body.is_empty() {
        headers.push(("Content-Type".into(), "text/plain; charset=utf-8".into()));
    }
    Some(Response { status, headers, body })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_output() {
        let r = parse_output(b"Content-Type: text/html\r\n\r\n<p>hi</p>").unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"<p>hi</p>");
    }

    #[test]
    fn parses_status_and_lf_only() {
        let r = parse_output(b"Status: 404 Not Found\nContent-Type: text/plain\n\nnope").unwrap();
        assert_eq!(r.status, 404);
        assert_eq!(r.body, b"nope");
    }

    #[test]
    fn location_implies_redirect() {
        let r = parse_output(b"Location: /x\n\n").unwrap();
        assert_eq!(r.status, 302);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_output(b"").is_none());
        assert!(parse_output(b"no header separator").is_none());
        assert!(parse_output(b"Status: 999\n\n").is_none());
        assert!(parse_output(b"not a header\n\nbody").is_none());
    }
}

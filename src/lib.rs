//! localhost — a single-process, single-thread, epoll-driven HTTP/1.1 server.
//!
//! Module map:
//! * `config`  – configuration file parsing + validation
//! * `http`    – request parsing (incl. chunked bodies) and response serialisation
//! * `router`  – route matching, static files, uploads, DELETE, redirects, session page
//! * `cgi`     – CGI process management and CGI output parsing
//! * `session` – in-memory cookie sessions
//! * `epoll`   – thin safe wrapper over the epoll syscalls (libc)
//! * `server`  – the event loop and connection state machine
//! * `util`    – small helpers (dates, percent-encoding, MIME types, ...)

pub mod cgi;
pub mod config;
pub mod epoll;
pub mod http;
pub mod router;
pub mod server;
pub mod session;
pub mod util;

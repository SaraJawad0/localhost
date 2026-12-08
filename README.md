# localhost — an HTTP/1.1 server in Rust

Single process, single thread, **epoll**-driven, no `tokio`/`nix`; the only dependency is `libc`.

```
cargo run --release -- config/server.conf     # then open http://127.0.0.1:8080
cargo test                                    # unit tests + end-to-end tests
tests/stress.sh                               # siege + curl checks (server must be running)
```

## Features (mapped to the subject)

| Requirement | Where / how |
|---|---|
| Never crashes | No `unwrap` on I/O paths; every event handler runs inside `catch_unwind`; SIGPIPE ignored by the Rust runtime; fd exhaustion handled by a connection cap |
| Timeouts | Per request (`timeout`, default 15 s → `408`), idle keep-alive connections, stalled writers, CGI (`cgi_timeout` → child killed, `504`) |
| Several ports / servers | One listener per distinct `host:port`; servers sharing it are virtual hosts chosen by `Host`, first one is the default |
| One process, one thread | `server.rs`: a single `epoll_wait` loop; CGI is a child *process*, but its pipes are polled by the same loop |
| GET / POST / DELETE (+HEAD) | `router.rs` |
| Uploads | `multipart/form-data` (binary safe) and raw bodies → route's `upload_dir`, file names sanitised |
| Cookies & sessions | `SESSID` cookie (`HttpOnly`, `SameSite=Lax`), TTL 1 h, capped at 10 000 sessions (LRU) – `session on` per route, plus a demo `handler session` |
| Error pages | 400 403 404 405 413 500 shipped in `www/errors`; built-in pages exist for every other code (408 501 502 503 504 505 …) |
| epoll only, non-blocking | Sockets *and* CGI pipes are `O_NONBLOCK`; one `epoll_wait` per loop turn, at most one `read`/`write` per ready fd |
| Chunked and unchunked requests | `http::decode_chunked` (incremental, extensions/trailers tolerated, size-limited) |
| Correct status codes | 200 201 204 301/302 400 403 404 405 408 413 500 501 502 503 504 505 (+ CGI `Status:`) |
| CGI | by extension; Python, Perl and sh are configured (`cgi .py /usr/bin/python3`, `cgi .pl /usr/bin/perl`, `cgi .sh /bin/sh`), script path = first argument, cwd = script directory, `PATH_INFO` etc., body piped to stdin and closed for EOF |
| Config file | see `config/server.conf` (host, ports, server_name, error pages, body limit, routes with methods/redirect/root/index/autoindex/cgi/upload_dir) |

## Configuration reference

```
timeout 15            # global, seconds
cgi_timeout 10        # global, seconds

server {
    server_address 127.0.0.1
    ports 8080 8081
    server_name localhost
    client_max_body_size 10M          # bytes, or K / M / G suffix (1 B … 1 GiB)
    error_page 404 www/errors/404.html

    route /path {
        methods GET POST DELETE       # HEAD is implied by GET
        root www                      # /path/x.html -> www/x.html
        index index.html              # default file for directories
        autoindex on|off              # directory listing
        redirect 301 /elsewhere       # (instead of root)
        cgi .py /usr/bin/python3
        upload_dir www/uploads
        session on|off
        handler session               # built-in cookie/session demo page
    }
}
```
**Broken blocks do not take the server down:** each `server {}` is validated on its own. A server with an
invalid setting (missing root, same port twice, bad limit, conflicting name, port already in use) is skipped with an
`error in configuration:` message on stderr and the remaining servers keep running. If *no* server is valid the
program exits with code 1. Syntax errors (unclosed block, unknown directive) are fatal.

Validation rejects: duplicate ports, two servers with the same `host:port` *and* `server_name`,
missing roots / error pages / upload dirs / CGI interpreters, bad methods or redirect codes, body limits
outside 1 B – 1 GiB, syntax errors (reported with line numbers).

## Architecture

```
src/config.rs   parse + validate the config file
src/http.rs     parse_head / parse_body (Content-Length, chunked) / Response::serialize
src/router.rs   handle(request, config, sessions) -> Response | CgiSpec   (pure, unit-tested)
src/cgi.rs      spawn interpreter with piped non-blocking stdio, parse CGI output
src/session.rs  cookie sessions
src/epoll.rs    epoll_create1/ctl/wait wrapper
src/server.rs   event loop and per-connection state machine
```

Connection states: `Reading → (Cgi →) Writing → Reading` (keep-alive) or `→ Lingering → close`.
`Lingering` shuts down the write side and drains the client's remaining bytes for ≤ 2 s so that an early
error (e.g. `413` while the client is still uploading) is not destroyed by a TCP reset.

## Tests

* **Unit tests** (`cargo test --lib`): request parsing (GET/POST/DELETE, chunked, malformed input), configuration
  validation (conflicting ports, invalid paths, body-size bounds), route matching and root mapping, status
  code generation (400/403/404/405/413/500/504…), multipart parsing, sessions, CGI output parsing.
* **End-to-end tests** (`cargo test --test integration`): a real server on real sockets – static files, error pages,
  keep-alive & pipelining, virtual hosts, multi-port, uploads, DELETE, chunked bodies arriving in pieces,
  `Expect: 100-continue`, sessions, CGI (GET/POST/chunked, status, crash, timeout), slow clients, 300 concurrent connections, aborted clients.
* `tests/stress.sh` – `siege -b` (must stay ≥ 99.5 % available) and curl checks. `tests/load.py` is a dependency-free load generator.

## Audit cheat-sheet

* *How does the server work?* `epoll_wait` → for each ready fd: listener → `accept` all pending; client → one `read`
  (parse, route, build response) or one `write`; CGI pipe → one `read`/`write`. Nothing ever blocks.
* *Why one `epoll_wait` per communication?* A request/response cycle is driven by readiness events only; there is no
  polling loop and no `sleep` anywhere on the hot path.
* *How are CGI scripts run?* `fork/exec` via `std::process::Command` with `current_dir = script directory`,
  script as `argv[1]` of the interpreter, CGI environment variables (`REQUEST_METHOD`, `QUERY_STRING`, `PATH_INFO`,
  `CONTENT_LENGTH`, `HTTP_*` …). The (already de-chunked) body is written to the child's stdin through epoll and stdin is
  then closed (EOF = end of body). Output is read until EOF, `Status:` / headers are parsed, `Content-Length` is computed.
* *Memory leaks?* Every connection, session, CGI job and zombie is bounded and reaped (see the load numbers in the
  development notes: RSS stays flat across runs, fd count returns to baseline). Verify with
  `valgrind --leak-check=full target/debug/localhost config/server.conf` while running `tests/stress.sh`.
* *Compare with NGINX*: same status codes/headers for 301 directory redirects, 403 on directories without index,
  405 + `Allow`, 413, 400 for malformed requests.

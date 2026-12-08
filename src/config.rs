//! Configuration file parsing and validation.
//!
//! ```text
//! timeout 15                       # global: request timeout in seconds
//! cgi_timeout 10                   # global: CGI execution timeout in seconds
//!
//! server {
//!     server_address 127.0.0.1
//!     ports 8080 8081
//!     server_name localhost example.test
//!     client_max_body_size 1M
//!     error_page 404 www/errors/404.html
//!
//!     route / {
//!         methods GET
//!         root www
//!         index index.html
//!         autoindex off
//!     }
//!     route /old   { redirect 301 /new }
//!     route /cgi-bin { root www/cgi-bin   cgi .py /usr/bin/python3   methods GET POST }
//! }
//! ```
//! One directive per line; blocks are opened with `{` on the same line and closed with `}`.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::Path;

pub const SUPPORTED_METHODS: [&str; 4] = ["GET", "HEAD", "POST", "DELETE"];
pub const MAX_BODY_LIMIT: usize = 1 << 30; // 1 GiB

#[derive(Debug, Clone)]
pub struct Config {
    pub servers: Vec<ServerConfig>,
    pub timeout: u64,
    pub cgi_timeout: u64,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub ports: Vec<u16>,
    pub names: Vec<String>,
    pub max_body: usize,
    pub error_pages: HashMap<u16, String>,
    pub routes: Vec<Route>,
}

#[derive(Debug, Clone, Default)]
pub struct Route {
    pub path: String,
    pub methods: Vec<String>,
    pub redirect: Option<(u16, String)>,
    pub root: Option<String>,
    pub index: Option<String>,
    pub autoindex: bool,
    /// (extension, interpreter)
    pub cgi: Vec<(String, String)>,
    pub upload_dir: Option<String>,
    pub session: bool,
    pub handler: Option<String>,
}

impl ServerConfig {
    fn new() -> Self {
        ServerConfig {
            host: "127.0.0.1".into(),
            ports: Vec::new(),
            names: Vec::new(),
            max_body: 1 << 20,
            error_pages: HashMap::new(),
            routes: Vec::new(),
        }
    }

    pub fn ip(&self) -> Result<IpAddr, String> {
        parse_host(&self.host)
    }
}

pub fn parse_host(h: &str) -> Result<IpAddr, String> {
    if h == "localhost" {
        return Ok(IpAddr::from([127, 0, 0, 1]));
    }
    h.parse::<IpAddr>().map_err(|_| format!("invalid server_address '{}'", h))
}

fn parse_size(s: &str) -> Result<usize, String> {
    let (num, mul) = match s.chars().last() {
        Some('k') | Some('K') => (&s[..s.len() - 1], 1usize << 10),
        Some('m') | Some('M') => (&s[..s.len() - 1], 1usize << 20),
        Some('g') | Some('G') => (&s[..s.len() - 1], 1usize << 30),
        _ => (s, 1),
    };
    let n: usize = num.parse().map_err(|_| format!("invalid size '{}'", s))?;
    n.checked_mul(mul).ok_or_else(|| format!("size '{}' overflows", s))
}

fn on_off(s: &str) -> Result<bool, String> {
    match s {
        "on" | "true" | "yes" => Ok(true),
        "off" | "false" | "no" => Ok(false),
        _ => Err(format!("expected on/off, got '{}'", s)),
    }
}

impl Config {
    pub fn load(path: &str) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read '{}': {}", path, e))?;
        Config::parse(&text)
    }

    /// Strict parse: any syntax or semantic problem is an error (used by tests/tools).
    pub fn parse(text: &str) -> Result<Config, String> {
        let cfg = Config::parse_structure(text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Lenient load used by the real server: servers that fail validation are skipped
    /// (with a warning each) so one broken block cannot take the others down.
    pub fn load_lenient(path: &str) -> Result<(Config, Vec<String>), String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read '{}': {}", path, e))?;
        Config::parse_lenient(&text)
    }

    pub fn parse_lenient(text: &str) -> Result<(Config, Vec<String>), String> {
        let mut cfg = Config::parse_structure(text)?; // syntax errors stay fatal
        let all = std::mem::take(&mut cfg.servers);
        let mut warnings = Vec::new();
        let mut kept: Vec<ServerConfig> = Vec::new();
        for (si, s) in all.into_iter().enumerate() {
            if let Err(e) = validate_server(&s, si) {
                warnings.push(format!("{}; server #{} is skipped", e, si + 1));
                continue;
            }
            if let Some(e) = kept.iter().find_map(|k| servers_conflict(k, &s)) {
                warnings.push(format!("{}; server #{} is skipped", e, si + 1));
                continue;
            }
            kept.push(s);
        }
        if kept.is_empty() {
            return Err(format!("no valid server left:\n  {}", warnings.join("\n  ")));
        }
        cfg.servers = kept;
        Ok((cfg, warnings))
    }

    fn parse_structure(text: &str) -> Result<Config, String> {
        let mut cfg = Config { servers: Vec::new(), timeout: 15, cgi_timeout: 10 };
        let mut server: Option<ServerConfig> = None;
        let mut route: Option<Route> = None;

        for (i, raw) in text.lines().enumerate() {
            let ln = i + 1;
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let t: Vec<&str> = line.split_whitespace().collect();
            let err = |m: String| format!("line {}: {}", ln, m);

            match t[0] {
                "server" => {
                    if server.is_some() || t.len() != 2 || t[1] != "{" {
                        return Err(err("expected 'server {' outside of any block".into()));
                    }
                    server = Some(ServerConfig::new());
                }
                "route" if server.is_some() && route.is_none() => {
                    if t.len() != 3 || t[2] != "{" || !t[1].starts_with('/') {
                        return Err(err("expected 'route /path {'".into()));
                    }
                    let mut p = t[1].to_string();
                    while p.len() > 1 && p.ends_with('/') {
                        p.pop();
                    }
                    route = Some(Route { path: p, ..Default::default() });
                }
                "}" => {
                    if t.len() != 1 {
                        return Err(err("unexpected tokens after '}'".into()));
                    }
                    if let Some(r) = route.take() {
                        server.as_mut().unwrap().routes.push(r);
                    } else if let Some(s) = server.take() {
                        cfg.servers.push(s);
                    } else {
                        return Err(err("unmatched '}'".into()));
                    }
                }
                _ => {
                    if let Some(r) = route.as_mut() {
                        route_directive(r, &t).map_err(err)?;
                    } else if let Some(s) = server.as_mut() {
                        server_directive(s, &t).map_err(err)?;
                    } else {
                        match t[0] {
                            "timeout" | "cgi_timeout" if t.len() == 2 => {
                                let v: u64 = t[1].parse().map_err(|_| err(format!("invalid number '{}'", t[1])))?;
                                if v == 0 || v > 3600 {
                                    return Err(err(format!("{} must be between 1 and 3600", t[0])));
                                }
                                if t[0] == "timeout" {
                                    cfg.timeout = v
                                } else {
                                    cfg.cgi_timeout = v
                                }
                            }
                            other => return Err(err(format!("unknown global directive '{}'", other))),
                        }
                    }
                }
            }
        }
        if server.is_some() || route.is_some() {
            return Err("unexpected end of file: unclosed block".into());
        }
        Ok(cfg)
    }

    /// Semantic validation: ports, paths, limits, route conflicts.
    pub fn validate(&self) -> Result<(), String> {
        if self.servers.is_empty() {
            return Err("no server defined".into());
        }
        for (si, s) in self.servers.iter().enumerate() {
            validate_server(s, si)?;
        }
        // Two servers may share host:port (virtual hosts) only if their names differ.
        for (i, a) in self.servers.iter().enumerate() {
            for b in self.servers.iter().skip(i + 1) {
                if let Some(e) = servers_conflict(a, b) {
                    return Err(e);
                }
            }
        }
        Ok(())
    }
}

fn validate_server(s: &ServerConfig, si: usize) -> Result<(), String> {
    let tag = format!("server #{}", si + 1);
    s.ip().map_err(|e| format!("{}: {}", tag, e))?;
    if s.ports.is_empty() {
        return Err(format!("{}: no port defined", tag));
    }
    let mut seen = HashSet::new();
    for &p in &s.ports {
        if p == 0 {
            return Err(format!("{}: port 0 is invalid", tag));
        }
        if !seen.insert(p) {
            return Err(format!("{}: port {} is listed twice", tag, p));
        }
    }
    if s.max_body == 0 || s.max_body > MAX_BODY_LIMIT {
        return Err(format!(
            "{}: client_max_body_size must be between 1 byte and {} bytes",
            tag, MAX_BODY_LIMIT
        ));
    }
    for (code, path) in &s.error_pages {
        if !Path::new(path).is_file() {
            return Err(format!("{}: error page for {} not found: '{}'", tag, code, path));
        }
    }
    if s.routes.is_empty() {
        return Err(format!("{}: no route defined", tag));
    }
    let mut paths = HashSet::new();
    for r in &s.routes {
        if !paths.insert(r.path.clone()) {
            return Err(format!("{}: duplicate route '{}'", tag, r.path));
        }
        validate_route(r).map_err(|e| format!("{}, route '{}': {}", tag, r.path, e))?;
    }
    Ok(())
}

/// Same host and a shared port with an overlapping server_name (or both unnamed).
fn servers_conflict(a: &ServerConfig, b: &ServerConfig) -> Option<String> {
    if a.host != b.host || !a.ports.iter().any(|p| b.ports.contains(p)) {
        return None;
    }
    let an: Vec<&str> = if a.names.is_empty() { vec![""] } else { a.names.iter().map(|s| s.as_str()).collect() };
    let bn: Vec<&str> = if b.names.is_empty() { vec![""] } else { b.names.iter().map(|s| s.as_str()).collect() };
    if an.iter().any(|n| bn.contains(n)) {
        Some(format!(
            "conflicting servers: {}:{:?} is declared twice with the same server_name",
            a.host, a.ports
        ))
    } else {
        None
    }
}

fn validate_route(r: &Route) -> Result<(), String> {
    for m in &r.methods {
        if !SUPPORTED_METHODS.contains(&m.as_str()) {
            return Err(format!("unsupported method '{}'", m));
        }
    }
    // Redirects apply to every method, so they need no `methods` line.
    if r.redirect.is_none() && r.methods.is_empty() {
        return Err("no methods (add e.g. 'methods GET')".into());
    }
    if let Some((code, loc)) = &r.redirect {
        if ![301, 302, 303, 307, 308].contains(code) {
            return Err(format!("invalid redirect status {}", code));
        }
        if loc.is_empty() {
            return Err("empty redirect target".into());
        }
        return Ok(());
    }
    if r.handler.is_some() {
        match r.handler.as_deref() {
            Some("session") => return Ok(()),
            Some(h) => return Err(format!("unknown handler '{}'", h)),
            None => {}
        }
    }
    let root = r.root.as_ref().ok_or("route needs 'root', 'redirect' or 'handler'")?;
    if !Path::new(root).is_dir() {
        return Err(format!("root '{}' is not an existing directory", root));
    }
    if let Some(idx) = &r.index {
        if idx.contains('/') || idx.is_empty() {
            return Err(format!("invalid index file '{}'", idx));
        }
    }
    if let Some(u) = &r.upload_dir {
        if !Path::new(u).is_dir() {
            return Err(format!("upload_dir '{}' is not an existing directory", u));
        }
    }
    for (ext, interp) in &r.cgi {
        if !ext.starts_with('.') || ext.len() < 2 {
            return Err(format!("invalid CGI extension '{}'", ext));
        }
        if !Path::new(interp).is_file() {
            return Err(format!("CGI interpreter '{}' not found", interp));
        }
    }
    Ok(())
}

fn server_directive(s: &mut ServerConfig, t: &[&str]) -> Result<(), String> {
    match t[0] {
        "server_address" | "host" if t.len() == 2 => s.host = t[1].to_string(),
        "ports" | "port" | "listen" if t.len() >= 2 => {
            for p in &t[1..] {
                s.ports.push(p.parse::<u16>().map_err(|_| format!("invalid port '{}'", p))?);
            }
        }
        "server_name" if t.len() >= 2 => s.names.extend(t[1..].iter().map(|n| n.to_ascii_lowercase())),
        "client_max_body_size" if t.len() == 2 => s.max_body = parse_size(t[1])?,
        "error_page" if t.len() == 3 => {
            let code: u16 = t[1].parse().map_err(|_| format!("invalid status code '{}'", t[1]))?;
            if !(400..=599).contains(&code) {
                return Err(format!("error_page code {} out of range", code));
            }
            s.error_pages.insert(code, t[2].to_string());
        }
        other => return Err(format!("unknown or malformed server directive '{}'", other)),
    }
    Ok(())
}

fn route_directive(r: &mut Route, t: &[&str]) -> Result<(), String> {
    match t[0] {
        "methods" if t.len() >= 2 => {
            r.methods = t[1..].iter().map(|m| m.to_ascii_uppercase()).collect();
        }
        "redirect" if t.len() == 3 => {
            let code: u16 = t[1].parse().map_err(|_| format!("invalid redirect code '{}'", t[1]))?;
            r.redirect = Some((code, t[2].to_string()));
        }
        "root" if t.len() == 2 => r.root = Some(t[1].to_string()),
        "index" | "default_file" if t.len() == 2 => r.index = Some(t[1].to_string()),
        "autoindex" | "directory_listing" if t.len() == 2 => r.autoindex = on_off(t[1])?,
        "cgi" if t.len() == 3 => r.cgi.push((t[1].to_string(), t[2].to_string())),
        "upload_dir" if t.len() == 2 => r.upload_dir = Some(t[1].to_string()),
        "session" if t.len() == 2 => r.session = on_off(t[1])?,
        "handler" if t.len() == 2 => r.handler = Some(t[1].to_string()),
        other => return Err(format!("unknown or malformed route directive '{}'", other)),
    }
    if r.methods.is_empty() {
        // default applied lazily so that "methods" can appear anywhere in the block
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("localhost-cfg-{}-{}", std::process::id(), name));
        std::fs::create_dir_all(&d).unwrap();
        d.to_string_lossy().into_owned()
    }

    fn base(root: &str, extra: &str) -> String {
        format!(
            "server {{\n server_address 127.0.0.1\n ports 18080\n {extra}\n route / {{\n methods GET\n root {root}\n }}\n}}\n"
        )
    }

    #[test]
    fn parses_valid_config() {
        let root = tmp("valid");
        let text = format!(
            "timeout 5\ncgi_timeout 3\n\
             server {{\n server_address 127.0.0.1\n ports 18080 18081\n server_name A.test b.test\n \
             client_max_body_size 2M\n\
             route / {{\n methods GET POST\n root {root}\n index index.html\n autoindex on\n }}\n\
             route /old/ {{\n methods GET\n redirect 301 /new\n }}\n}}\n"
        );
        let c = Config::parse(&text).unwrap();
        assert_eq!((c.timeout, c.cgi_timeout), (5, 3));
        let s = &c.servers[0];
        assert_eq!(s.ports, vec![18080, 18081]);
        assert_eq!(s.names, vec!["a.test", "b.test"]);
        assert_eq!(s.max_body, 2 << 20);
        assert_eq!(s.routes[1].path, "/old"); // trailing slash normalised
        assert_eq!(s.routes[1].redirect, Some((301, "/new".to_string())));
        assert!(s.routes[0].autoindex);
    }

    #[test]
    fn rejects_duplicate_port_in_one_server() {
        let root = tmp("dupport");
        let text = base(&root, "ports 18080");
        let e = Config::parse(&text).unwrap_err();
        assert!(e.contains("listed twice"), "{}", e);
    }

    #[test]
    fn rejects_conflicting_servers() {
        let root = tmp("conflict");
        let one = base(&root, "");
        let text = format!("{one}{one}");
        let e = Config::parse(&text).unwrap_err();
        assert!(e.contains("conflicting servers"), "{}", e);
        // same port but different server_name is fine (virtual hosts)
        let a = base(&root, "server_name a.test");
        let b = base(&root, "server_name b.test");
        assert!(Config::parse(&format!("{a}{b}")).is_ok());
    }

    #[test]
    fn rejects_invalid_paths() {
        let e = Config::parse(&base("/definitely/not/here", "")).unwrap_err();
        assert!(e.contains("not an existing directory"), "{}", e);
        let root = tmp("errpage");
        let e = Config::parse(&base(&root, "error_page 404 /no/such/file.html")).unwrap_err();
        assert!(e.contains("error page"), "{}", e);
    }

    #[test]
    fn rejects_out_of_bounds_body_size() {
        let root = tmp("size");
        assert!(Config::parse(&base(&root, "client_max_body_size 0")).is_err());
        assert!(Config::parse(&base(&root, "client_max_body_size 2G")).is_err());
        assert!(Config::parse(&base(&root, "client_max_body_size abc")).is_err());
        assert!(Config::parse(&base(&root, "client_max_body_size 1G")).is_ok());
    }

    #[test]
    fn rejects_bad_syntax() {
        let root = tmp("syntax");
        assert!(Config::parse("").is_err());
        assert!(Config::parse("server {\n ports 80\n").unwrap_err().contains("unclosed"));
        assert!(Config::parse("}\n").is_err());
        assert!(Config::parse(&base(&root, "bogus directive")).is_err());
        assert!(Config::parse(&base(&root, "ports 99999")).is_err());
        assert!(Config::parse(&base(&root, "ports 0")).is_err());
        let bad_method = format!("server {{\n ports 1\n route / {{\n methods PUT\n root {root}\n }}\n}}\n");
        assert!(Config::parse(&bad_method).is_err());
        let bad_redirect = "server {\n ports 1\n route / {\n methods GET\n redirect 200 /x\n }\n}\n";
        assert!(Config::parse(bad_redirect).is_err());
    }

    #[test]
    fn redirect_route_needs_no_methods_but_others_do() {
        let root = tmp("nomethods");
        let ok = "server {\n ports 1\n route / {\n redirect 301 /x\n }\n}\n";
        assert!(Config::parse(ok).is_ok());
        let bad = format!("server {{\n ports 1\n route / {{\n root {root}\n }}\n}}\n");
        assert!(Config::parse(&bad).unwrap_err().contains("no methods"));
    }

    #[test]
    fn lenient_skips_bad_servers_and_keeps_good_ones() {
        let root = tmp("lenient");
        let good = base(&root, "");
        let dup = format!("server {{\n ports 18081 18081\n route / {{\n methods GET\n root {root}\n }}\n}}\n");
        let badroot = "server {\n ports 18082\n route / {\n methods GET\n root /no/such/dir\n }\n}\n";
        let (cfg, w) = Config::parse_lenient(&format!("{good}{dup}{badroot}")).unwrap();
        assert_eq!(cfg.servers.len(), 1);
        assert_eq!(w.len(), 2);
        assert!(w[0].contains("listed twice"), "{:?}", w);
        assert!(w[1].contains("not an existing directory"), "{:?}", w);
        // the same host:port declared twice with the same name: the later one is dropped
        let (cfg, w) = Config::parse_lenient(&format!("{good}{good}")).unwrap();
        assert_eq!(cfg.servers.len(), 1);
        assert!(w[0].contains("conflicting servers"), "{:?}", w);
        // nothing valid left -> startup error; syntax errors stay fatal
        assert!(Config::parse_lenient(&format!("{dup}{badroot}")).is_err());
        assert!(Config::parse_lenient("server {\n bogus\n}\n").is_err());
    }

    #[test]
    fn rejects_missing_cgi_interpreter() {
        let root = tmp("cgi");
        let text = format!(
            "server {{\n ports 18080\n route / {{\n methods GET\n root {root}\n cgi .py /no/such/python\n }}\n}}\n"
        );
        assert!(Config::parse(&text).unwrap_err().contains("interpreter"));
    }
}

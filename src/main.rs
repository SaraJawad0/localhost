use localhost::config::Config;
use localhost::server::Server;

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| "config/server.conf".to_string());
    let cfg = match Config::load_lenient(&path) {
        Ok((c, warnings)) => {
            for w in warnings {
                eprintln!("error in configuration: {}", w);
            }
            c
        }
        Err(e) => {
            eprintln!("configuration error: {}", e);
            std::process::exit(1);
        }
    };
    let mut server = match Server::new(cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("startup error: {}", e);
            std::process::exit(1);
        }
    };
    for a in server.local_addrs() {
        println!("listening on http://{}", a);
    }
    if let Err(e) = server.run() {
        eprintln!("fatal: {}", e);
        std::process::exit(1);
    }
}

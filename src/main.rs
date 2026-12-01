use catshtm_server::{build_router, build_state, load_config};

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let config_path = match (args.next(), args.next()) {
        (Some(flag), Some(path)) if flag == "--config" => path,
        _ => {
            eprintln!("usage: catshtm_server --config <path.toml>");
            std::process::exit(2);
        }
    };
    let cfg = match load_config(std::path::Path::new(&config_path)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config error: {e}");
            std::process::exit(2);
        }
    };
    let listen = cfg.service.listen.clone();
    let state = match build_state(cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("startup error: {e}");
            std::process::exit(2);
        }
    };
    let app = build_router(state);
    let listener = match tokio::net::TcpListener::bind(&listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("bind {listen}: {e}");
            std::process::exit(2);
        }
    };
    println!("catshtm_server listening on {listen}");
    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("serve error: {e}");
        std::process::exit(1);
    }
}

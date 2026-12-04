use catshtm_server::{build_router, build_state, load_config};

#[tokio::main]
async fn main() {
    // The canonical invocation is bare: `./catshtm_server` — server.toml is
    // a fixed convention in the working directory (also: optionally
    // `--config <path>` for non-default deployments).
    let config_path = {
        let mut args = std::env::args().skip(1);
        match (args.next(), args.next()) {
            (None, _) => "server.toml".to_string(),
            (Some(flag), Some(path)) if flag == "--config" => path,
            _ => {
                eprintln!("usage: ./catshtm_server  (or ./catshtm_server --config <path.toml>)");
                std::process::exit(2);
            }
        }
    };
    if !std::path::Path::new(&config_path).exists() {
        eprintln!("startup error: config file not found: {config_path}");
        std::process::exit(2);
    }
    // The fixed companion spec file always lives next to server.toml.
    let vizier_path = std::path::Path::new(&config_path)
        .parent()
        .expect("config path has a parent")
        .join("vizier.toml");
    if !vizier_path.exists() {
        eprintln!(
            "startup error: companion spec file not found: {}",
            vizier_path.display()
        );
        std::process::exit(2);
    }
    let cfg = match load_config(std::path::Path::new(&config_path)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config error: {e}");
            std::process::exit(2);
        }
    };
    let listen = cfg.service.listen.clone();
    let state = match build_state(cfg, Some(&vizier_path)) {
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

//! GoNuts self-hosted panel binary.
//!
//! Loads configuration, opens the state store (optionally mirrored to
//! PostgreSQL), starts the relay hub and Axum server, and shuts both down
//! cleanly on Ctrl-C or SIGTERM.

use std::error::Error;
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::Notify;

use gonuts_panel::config::Config;
use gonuts_panel::crypto;
use gonuts_panel::postgres::PostgresSink;
use gonuts_panel::relay::{Options, RelayHub};
use gonuts_panel::store::Store;
use gonuts_panel::web::Server;

#[tokio::main]
async fn main() {
    if let Some(password) = hash_password_argument() {
        match crypto::pbkdf2_hash(&password, 0) {
            Ok(hash) => {
                println!("{hash}");
                return;
            }
            Err(error) => {
                eprintln!("gonuts-panel: {error}");
                std::process::exit(1);
            }
        }
    }
    if let Err(error) = run().await {
        eprintln!("gonuts-panel: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let cfg = Config::load_from_env()?;
    if !cfg.local_password_hash.is_empty() && !crypto::valid_password_hash(&cfg.local_password_hash)
    {
        return Err(
            "GONUTS_LOCAL_PASSWORD_HASH is malformed; regenerate it with -hash-password".into(),
        );
    }

    let store = if cfg.remote_state_url.is_empty() {
        Arc::new(Store::open(&cfg.data_dir)?)
    } else {
        let sink = PostgresSink::connect(&cfg.remote_state_url).await?;
        Arc::new(
            Store::open_with_sink(&cfg.data_dir, Arc::new(sink))
                .await
                .map_err(|error| std::io::Error::other(error.to_string()))?,
        )
    };

    let relay = Arc::new(RelayHub::new(
        Arc::clone(&store),
        Options {
            ranking_salt: cfg.ranking_salt.clone(),
            ..Options::default()
        },
    ));
    relay.start();
    let server = Server::new(cfg, Arc::clone(&store), Arc::clone(&relay))?;
    let listen = listen_address(&server.cfg.addr);
    let router = Server::router(server);
    let listener = TcpListener::bind(&listen).await?;
    eprintln!("gonuts-panel listening on {listen}");

    let shutdown = Arc::new(Notify::new());
    let signal_hub = Arc::clone(&relay);
    let signal_notify = Arc::clone(&shutdown);
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        signal_hub.stop().await;
        signal_notify.notify_one();
    });
    let graceful = {
        let notify = Arc::clone(&shutdown);
        async move {
            notify.notified().await;
        }
    };
    let result = axum::serve(listener, router)
        .with_graceful_shutdown(graceful)
        .await;
    relay.stop().await;
    store
        .close_async()
        .await
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    result?;
    Ok(())
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn hash_password_argument() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        if argument == "-hash-password" || argument == "--hash-password" {
            return args.next();
        }
        if let Some(value) = argument
            .strip_prefix("-hash-password=")
            .or_else(|| argument.strip_prefix("--hash-password="))
        {
            return Some(value.to_owned());
        }
    }
    None
}

fn listen_address(addr: &str) -> String {
    if let Some(port) = addr.strip_prefix(':') {
        format!("0.0.0.0:{port}")
    } else if !addr.contains(':') {
        format!("0.0.0.0:{addr}")
    } else {
        addr.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_only_addresses_bind_every_interface() {
        assert_eq!(listen_address(":8080"), "0.0.0.0:8080");
        assert_eq!(listen_address("8080"), "0.0.0.0:8080");
        assert_eq!(listen_address("127.0.0.1:9000"), "127.0.0.1:9000");
    }
}

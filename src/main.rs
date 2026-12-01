//! Runs the wall. `DATABASE_URL` names the Postgres, `TESSERA_LISTEN` where to serve and `TESSERA_COOLDOWN_MS` the
//! wait between two paints.

use std::time::Duration;

use tessera::Settings;

/// The database `nix run .#postgres` starts.
const LOCAL_DATABASE: &str = "postgresql://postgres@127.0.0.1:54330/tessera";

#[tokio::main]
async fn main() {
    let env = |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_owned());
    let listen = env("TESSERA_LISTEN", "127.0.0.1:8040");
    let settings = Settings {
        database_url: env("DATABASE_URL", LOCAL_DATABASE),
        cooldown: match env("TESSERA_COOLDOWN_MS", "3000").parse() {
            Ok(ms) => Duration::from_millis(ms),
            Err(_) => fail("TESSERA_COOLDOWN_MS must be a number of milliseconds".to_owned()),
        },
    };
    let served = match tokio::net::TcpListener::bind(&listen).await {
        Ok(listener) => tessera::serve(settings, listener).await,
        Err(error) => Err(format!("listening on {listen}: {error}")),
    };
    if let Err(error) = served {
        fail(error);
    }
}

fn fail(error: String) -> ! {
    eprintln!("{error}");
    std::process::exit(1);
}

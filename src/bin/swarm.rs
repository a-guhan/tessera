//! Sends a swarm of painting and watching bots at a running wall.
//!
//! Usage: swarm [--url http://127.0.0.1:8040] [--painters 100] [--viewers 50] [--seconds N]

use std::time::Duration;

use tessera::swarm::{self, Options};

#[tokio::main]
async fn main() {
    let mut options =
        Options { url: "http://127.0.0.1:8040".to_owned(), painters: 100, viewers: 50, duration: None, verbose: true };
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let value = args.next().unwrap_or_default();
        let number = || value.parse::<usize>().unwrap_or_else(|_| usage(&format!("{flag} needs a number")));
        match flag.as_str() {
            "--url" => options.url = value.trim_end_matches('/').to_owned(),
            "--painters" => options.painters = number(),
            "--viewers" => options.viewers = number(),
            "--seconds" => options.duration = Some(Duration::from_secs(number() as u64)),
            _ => usage(&format!("unknown flag {flag}")),
        }
    }
    println!("{} painters and {} viewers at {}; Ctrl-C stops", options.painters, options.viewers, options.url);
    match swarm::run(options).await {
        Ok(report) => println!("done: {report:?}"),
        Err(error) => usage(&error),
    }
}

fn usage(error: &str) -> ! {
    eprintln!("{error}\nusage: swarm [--url URL] [--painters N] [--viewers N] [--seconds N]");
    std::process::exit(2);
}

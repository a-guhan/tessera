//! The swarm: bots that paint snakes across the wall and bots that watch it, all over real HTTP.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::wall::{CHUNKS_PER_SIDE, COLORS, SIZE};

/// How big a swarm to send at which server.
#[derive(Debug, Clone)]
pub struct Options {
    pub url: String,
    pub painters: usize,
    pub viewers: usize,
    /// Stop after this long; `None` runs until Ctrl-C.
    pub duration: Option<Duration>,
    /// Print a line of progress every two seconds.
    pub verbose: bool,
}

/// What the swarm did.
#[derive(Debug, Default)]
pub struct Report {
    /// Paints the server took.
    pub paints: u64,
    /// Paints refused because the bot was still cooling down.
    pub waits: u64,
    /// Chunk and feed reads that came back fine.
    pub reads: u64,
    /// Requests that failed or came back with an unexpected status.
    pub errors: u64,
}

#[derive(Default)]
struct Counters {
    paints: AtomicU64,
    waits: AtomicU64,
    reads: AtomicU64,
    errors: AtomicU64,
}

impl Counters {
    fn report(&self) -> Report {
        Report {
            paints: self.paints.load(Relaxed),
            waits: self.waits.load(Relaxed),
            reads: self.reads.load(Relaxed),
            errors: self.errors.load(Relaxed),
        }
    }
}

/// Runs the swarm until its duration is up or Ctrl-C, and returns what it did.
pub async fn run(options: Options) -> Result<Report, String> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(256)
        .build()
        .map_err(|e| e.to_string())?;
    let config: Value = http
        .get(format!("{}/api/config", options.url))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("is the wall running at {}? {e}", options.url))?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let cooldown = Duration::from_millis(config["cooldown_ms"].as_u64().unwrap_or(3000));

    let counters = Arc::new(Counters::default());
    let mut bots = tokio::task::JoinSet::new();
    for n in 0..options.painters {
        bots.spawn(painter(n, http.clone(), options.url.clone(), cooldown, counters.clone()));
    }
    for n in 0..options.viewers {
        bots.spawn(viewer(n, http.clone(), options.url.clone(), counters.clone()));
    }

    let started = Instant::now();
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    let mut last = Report::default();
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = tokio::signal::ctrl_c() => break,
        }
        if options.verbose {
            let now = counters.report();
            println!(
                "paints {:>5}/s   reads {:>6}/s   waits {:>4}   errors {}",
                (now.paints - last.paints) / 2,
                (now.reads - last.reads) / 2,
                now.waits,
                now.errors
            );
            last = now;
        }
        if options.duration.is_some_and(|d| started.elapsed() >= d) {
            break;
        }
    }
    bots.abort_all();
    Ok(counters.report())
}

/// A bot that paints a snake: one step every cooldown, in its own color, turning now and then.
async fn painter(n: usize, http: reqwest::Client, url: String, cooldown: Duration, counters: Arc<Counters>) {
    let mut random = Random::new(n as u64);
    let name = format!("bot-{n}");
    // Color 0 is the wall's own white, so bots skip it.
    let color = 1 + (n as i32 % (COLORS - 1));
    let (mut x, mut y) = (random.below(SIZE), random.below(SIZE));
    let mut heading = random.below(4);
    tokio::time::sleep(Duration::from_millis(random.below(2000) as u64)).await;
    loop {
        if random.below(6) == 0 {
            heading = (heading + if random.below(2) == 0 { 1 } else { 3 }) % 4;
        }
        let (dx, dy) = [(1, 0), (0, 1), (-1, 0), (0, -1)][heading as usize];
        x = (x + dx).rem_euclid(SIZE);
        y = (y + dy).rem_euclid(SIZE);
        let sent = http
            .post(format!("{url}/api/paint"))
            .json(&json!({"name": name, "x": x, "y": y, "color": color}))
            .send()
            .await;
        let wait = match sent.map(|r| r.status().as_u16()) {
            Ok(200) => {
                counters.paints.fetch_add(1, Relaxed);
                cooldown
            }
            Ok(429) => {
                counters.waits.fetch_add(1, Relaxed);
                cooldown / 2
            }
            _ => {
                counters.errors.fetch_add(1, Relaxed);
                Duration::from_secs(1)
            }
        };
        tokio::time::sleep(wait + Duration::from_millis(random.below(200) as u64)).await;
    }
}

/// A bot that watches a 3×3 patch of chunks four times a second, and the side panels once a second.
async fn viewer(n: usize, http: reqwest::Client, url: String, counters: Arc<Counters>) {
    let mut random = Random::new(1_000_003 + n as u64);
    let (cx, cy) = (random.below(CHUNKS_PER_SIDE), random.below(CHUNKS_PER_SIDE));
    let mut versions: HashMap<i64, String> = HashMap::new();
    for dy in -1..=1 {
        for dx in -1..=1 {
            let id = (cy + dy).rem_euclid(CHUNKS_PER_SIDE) * CHUNKS_PER_SIDE + (cx + dx).rem_euclid(CHUNKS_PER_SIDE);
            versions.insert(i64::from(id), String::new());
        }
    }
    tokio::time::sleep(Duration::from_millis(random.below(1000) as u64)).await;
    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    let mut tick: u64 = 0;
    loop {
        ticker.tick().await;
        tick += 1;
        let ids: Vec<String> = versions.iter().map(|(id, version)| format!("{id}.{version}")).collect();
        let answer = get_json(&http, &format!("{url}/api/chunks?ids={}", ids.join(","))).await;
        match answer {
            Some(answer) => {
                counters.reads.fetch_add(1, Relaxed);
                for chunk in answer["chunks"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(version)) = (chunk["id"].as_i64(), chunk["version"].as_str()) {
                        versions.insert(id, version.to_owned());
                    }
                }
            }
            None => {
                counters.errors.fetch_add(1, Relaxed);
            }
        }
        if tick.is_multiple_of(4) {
            let counter = match get_json(&http, &format!("{url}/api/feed")).await {
                Some(_) => &counters.reads,
                None => &counters.errors,
            };
            counter.fetch_add(1, Relaxed);
        }
    }
}

async fn get_json(http: &reqwest::Client, url: &str) -> Option<Value> {
    http.get(url).send().await.ok()?.error_for_status().ok()?.json().await.ok()
}

/// A small xorshift generator, so each bot wanders its own way without a dependency.
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        let clock = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
        Random((seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ clock) | 1)
    }

    /// A number from 0 up to, not including, `bound`.
    fn below(&mut self, bound: i32) -> i32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as i32
    }
}

#[cfg(test)]
mod tests {
    use super::Random;

    /// The generator stays within its bound and does not repeat one number.
    #[test]
    fn random_numbers_stay_in_bounds() {
        let mut random = Random::new(7);
        let draws: Vec<i32> = (0..1000).map(|_| random.below(10)).collect();
        assert!(draws.iter().all(|n| (0..10).contains(n)));
        assert!(draws.iter().any(|n| *n != draws[0]));
    }
}

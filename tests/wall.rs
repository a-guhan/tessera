//! The wall over real HTTP against a live Postgres. Set `TESSERA_TEST_DSN` to a Postgres with `wal_level = logical`
//! whose user may create databases; each test makes its own database and drops it afterwards.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tessera::swarm::{self, Options};
use tessera::wall::{CHUNK_COUNT, index_in_chunk};
use tessera::{App, Settings};

/// A fresh database for one test, dropped when the test ends well.
struct Database {
    admin: tokio_postgres::Client,
    name: String,
    url: String,
}

impl Database {
    async fn create(name: &str) -> Option<Database> {
        let Ok(dsn) = std::env::var("TESSERA_TEST_DSN") else {
            eprintln!("TESSERA_TEST_DSN not set: skipped");
            return None;
        };
        let admin = connect(&dsn).await;
        // Slots a crashed earlier run left behind would block dropping its database.
        let stale =
            "SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE database = $1 AND NOT active";
        admin.execute(stale, &[&name]).await.expect("drop stale slots");
        admin.batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await.expect("drop");
        admin.batch_execute(&format!("CREATE DATABASE {name}")).await.expect("create");
        // The same server and user, this database.
        let base = dsn.split('?').next().unwrap_or(&dsn);
        let url = format!("{}/{name}", &base[..base.rfind('/').expect("a DSN with a database")]);
        Some(Database { admin, name: name.to_owned(), url })
    }

    /// Waits up to ten seconds for every replication slot on the database to go idle, then drops it.
    /// Returns the slots still active after the wait; the database is kept when there are any.
    async fn drop(self) -> Vec<String> {
        let slots = "SELECT slot_name FROM pg_replication_slots WHERE database = $1 AND active";
        let mut active = Vec::new();
        for _ in 0..100 {
            active = self.admin.query(slots, &[&self.name]).await.expect("slots").iter().map(|r| r.get(0)).collect();
            if active.is_empty() {
                let drop = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
                self.admin.batch_execute(&drop).await.expect("drop");
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        active
    }
}

async fn connect(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await.expect("connect");
    tokio::spawn(connection);
    client
}

/// The app serving on a free port, and an HTTP client for it.
struct Wall {
    app: App,
    base: String,
    http: reqwest::Client,
}

impl Wall {
    async fn start(url: &str, cooldown: Duration) -> Wall {
        let app = App::start(Settings { database_url: url.to_owned(), cooldown }).await.expect("the wall starts");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, app.clone().router()).into_future());
        Wall { app, base, http: reqwest::Client::new() }
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        let response = self.http.get(format!("{}{path}", self.base)).send().await.expect("the wall answers");
        (response.status().as_u16(), response.json().await.unwrap_or(Value::Null))
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let response =
            self.http.post(format!("{}{path}", self.base)).json(&body).send().await.expect("the wall answers");
        (response.status().as_u16(), response.json().await.unwrap_or(Value::Null))
    }

    async fn paint(&self, name: &str, x: i32, y: i32, color: i32) -> (u16, Value) {
        self.post("/api/paint", json!({"name": name, "x": x, "y": y, "color": color})).await
    }

    /// Every pixel of the wall as the app reads it, and how many chunks memory answered.
    async fn whole_wall(&self) -> (BTreeMap<(i32, i32), i64>, i64) {
        let ids: Vec<String> = (0..CHUNK_COUNT).map(|id| format!("{id}.")).collect();
        let (status, answer) = self.get(&format!("/api/chunks?ids={}", ids.join(","))).await;
        assert_eq!(status, 200, "{answer}");
        let mut pixels = BTreeMap::new();
        for chunk in answer["chunks"].as_array().unwrap() {
            let id = chunk["id"].as_i64().unwrap() as i32;
            for pixel in chunk["pixels"].as_array().unwrap() {
                let (index, color) = (pixel[0].as_i64().unwrap() as i32, pixel[1].as_i64().unwrap());
                pixels.insert((id, index), color);
            }
        }
        (pixels, answer["served"]["memory"].as_i64().unwrap())
    }
}

/// The color of pixel (x, y) in one `/api/chunks` answer, if it is painted.
fn color_in(answer: &Value, x: i32, y: i32) -> Option<i64> {
    let index = i64::from(index_in_chunk(x, y));
    answer["chunks"][0]["pixels"].as_array()?.iter().find(|p| p[0] == index).and_then(|p| p[1].as_i64())
}

/// Polls `check` until it gives a value, failing after `limit`.
async fn until<T>(what: &str, limit: Duration, mut check: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(value) = check().await {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The whole wall as Postgres has it, keyed like `Wall::whole_wall`.
async fn wall_in_postgres(client: &tokio_postgres::Client) -> BTreeMap<(i32, i32), i64> {
    let rows = client.query("SELECT chunk, x, y, color FROM pixels", &[]).await.expect("read pixels");
    rows.iter().map(|r| ((r.get(0), index_in_chunk(r.get(1), r.get(2))), i64::from(r.get::<_, i32>(3)))).collect()
}

/// Waits until every chunk is answered from memory and matches Postgres pixel for pixel.
async fn memory_matches_postgres(wall: &Wall, db: &tokio_postgres::Client) {
    until("memory to match Postgres", Duration::from_secs(20), async || {
        let expected = wall_in_postgres(db).await;
        let (pixels, from_memory) = wall.whole_wall().await;
        (from_memory == i64::from(CHUNK_COUNT) && pixels == expected).then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wall_over_http() {
    let Some(database) = Database::create("tessera_test_http").await else { return };
    let cooldown = Duration::from_millis(400);
    let wall = Wall::start(&database.url, cooldown).await;
    let db = connect(&database.url).await;

    // The page and the wall's shape.
    let page = wall.http.get(&wall.base).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("TESSERA"));
    let logo = wall.http.get(format!("{}/mark.svg", wall.base)).send().await.unwrap();
    assert_eq!(logo.headers()["content-type"], "image/svg+xml");
    assert!(logo.text().await.unwrap().starts_with("<svg"));
    let (_, config) = wall.get("/api/config").await;
    assert_eq!((config["size"].as_i64(), config["cooldown_ms"].as_i64()), (Some(256), Some(400)), "{config}");

    // A paint is taken; a second one inside the cooldown is refused with how long to wait.
    let (status, painted) = wall.paint("alice", 10, 10, 4).await;
    assert_eq!(status, 200, "{painted}");
    let (status, refused) = wall.paint("alice", 11, 10, 4).await;
    assert_eq!(status, 429, "{refused}");
    assert!((1..=400).contains(&refused["wait_ms"].as_i64().unwrap()), "{refused}");

    // The paint reaches memory through the change feed.
    let answer = until("the paint in memory", Duration::from_secs(10), async || {
        let (_, answer) = wall.get("/api/chunks?ids=0.").await;
        (answer["served"]["memory"] == 1 && color_in(&answer, 10, 10) == Some(4)).then_some(answer)
    })
    .await;
    assert_eq!(color_in(&answer, 11, 10), None, "the refused paint must not land");

    // A chunk the client already has at its current version is left out.
    let version = answer["chunks"][0]["version"].as_str().unwrap();
    let (_, same) = wall.get(&format!("/api/chunks?ids=0.{version}")).await;
    assert_eq!(same["chunks"], json!([]), "{same}");

    // Bad paints and bad chunk lists are refused.
    for (name, x, y, color) in [("bob", 256, 0, 1), ("bob", 0, 0, 16), ("b b", 0, 0, 1), ("", 0, 0, 1)] {
        assert_eq!(wall.paint(name, x, y, color).await.0, 400, "{name} {x} {y} {color}");
    }
    assert_eq!(wall.get(&format!("/api/chunks?ids={CHUNK_COUNT}.")).await.0, 400);
    assert_eq!(wall.get("/api/chunks?ids=nope").await.0, 400);

    // A write made outside the app, as with psql, shows up too: there is no cache to invalidate.
    db.batch_execute("UPDATE pixels SET color = 9 WHERE x = 10 AND y = 10").await.unwrap();
    until("the outside write in memory", Duration::from_secs(10), async || {
        let (_, answer) = wall.get("/api/chunks?ids=0.").await;
        (answer["served"]["memory"] == 1 && color_in(&answer, 10, 10) == Some(9)).then_some(())
    })
    .await;

    // The leaderboard, the latest paints and the total follow new paints.
    tokio::time::sleep(cooldown).await;
    assert_eq!(wall.paint("alice", 40, 10, 5).await.0, 200);
    assert_eq!(wall.paint("bob", 10, 11, 6).await.0, 200);
    let feed = until("the feed in memory", Duration::from_secs(10), async || {
        let (_, feed) = wall.get("/api/feed").await;
        (feed["served"]["memory"] == 3 && feed["total"] == 3).then_some(feed)
    })
    .await;
    assert_eq!(feed["leaders"], json!([{"name": "alice", "paints": 2}, {"name": "bob", "paints": 1}]), "{feed}");
    assert_eq!((feed["recent"][0]["painter"].as_str(), feed["recent"][0]["color"].as_i64()), (Some("bob"), Some(6)));
    assert_eq!(feed["recent"].as_array().unwrap().len(), 3);

    // Thirty painters at once; afterwards every chunk in memory matches Postgres pixel for pixel.
    let mut painters = tokio::task::JoinSet::new();
    for i in 0..30 {
        let (http, url) = (wall.http.clone(), format!("{}/api/paint", wall.base));
        let body = json!({"name": format!("p{i}"), "x": 100 + i, "y": 200, "color": i % 16});
        painters.spawn(async move { http.post(url).json(&body).send().await.map(|r| r.status().as_u16()).ok() });
    }
    let statuses = painters.join_all().await;
    assert!(statuses.iter().all(|s| *s == Some(200)), "{statuses:?}");
    memory_matches_postgres(&wall, &db).await;

    // With the bypass on, reads go straight to Postgres and give the same pixels.
    assert_eq!(wall.post("/api/bypass", json!({"on": true})).await.0, 200);
    let (_, direct) = wall.get("/api/chunks?ids=0.").await;
    assert_eq!((direct["served"]["direct"].as_i64(), color_in(&direct, 10, 10)), (Some(1), Some(9)), "{direct}");
    let (_, xray) = wall.get("/api/xray").await;
    assert!(xray["bypass"] == true && xray["reads"]["direct"].as_u64().unwrap() > 0, "{xray}");
    assert!(xray["reads"]["direct_us"]["p50"].is_number() && xray["postgres_transactions"].is_number(), "{xray}");
    wall.post("/api/bypass", json!({"on": false})).await;

    // Cutting the change feed: the engine reconnects and new paints reach memory again.
    let (status, cut) = wall.post("/api/chaos", json!({})).await;
    assert!(status == 200 && cut["cut"].as_i64().unwrap() >= 1, "{cut}");
    assert_eq!(wall.paint("carol", 70, 70, 7).await.0, 200);
    until("memory to recover after the cut", Duration::from_secs(30), async || {
        let id = tessera::wall::chunk_of(70, 70);
        let (_, answer) = wall.get(&format!("/api/chunks?ids={id}.")).await;
        (answer["served"]["memory"] == 1 && color_in(&answer, 70, 70) == Some(7)).then_some(())
    })
    .await;
    let (_, xray) = wall.get("/api/xray").await;
    assert_eq!(xray["engine"]["running"], true, "{xray}");
    memory_matches_postgres(&wall, &db).await;

    // Once Streamgres stops, reads still work: they go to Postgres.
    wall.app.shutdown().await;
    let (status, after) = wall.get("/api/chunks?ids=0.").await;
    assert_eq!(
        (status, after["served"]["postgres"].as_i64(), color_in(&after, 10, 10)),
        (200, Some(1), Some(9)),
        "{after}"
    );
    assert_eq!(wall.get("/api/xray").await.1["engine"]["running"], false);
    drop(db);
    let lingering = database.drop().await;
    assert!(lingering.is_empty(), "slots still active after shutdown: {lingering:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_swarm_against_the_wall() {
    let Some(database) = Database::create("tessera_test_swarm").await else { return };
    let wall = Wall::start(&database.url, Duration::from_millis(200)).await;
    let db = connect(&database.url).await;

    let options = Options {
        url: wall.base.clone(),
        painters: 40,
        viewers: 30,
        duration: Some(Duration::from_secs(4)),
        verbose: false,
    };
    let report = swarm::run(options).await.expect("the swarm runs");
    assert!(report.paints > 100 && report.reads > 100, "{report:?}");
    assert_eq!(report.errors, 0, "{report:?}");

    // After the storm, memory and Postgres agree on every pixel, and the counts add up.
    memory_matches_postgres(&wall, &db).await;
    let feed = until("the feed to settle", Duration::from_secs(10), async || {
        let total: i64 = db.query_one("SELECT count(*) FROM paints", &[]).await.ok()?.get(0);
        let (_, feed) = wall.get("/api/feed").await;
        (feed["total"] == total && feed["served"]["memory"] == 3).then_some(feed)
    })
    .await;
    assert!(feed["total"].as_u64().unwrap() >= report.paints, "{feed} {report:?}");
    let (_, xray) = wall.get("/api/xray").await;
    assert!(xray["reads"]["memory"].as_u64().unwrap() > xray["reads"]["postgres"].as_u64().unwrap(), "{xray}");

    wall.app.shutdown().await;
    drop(db);
    let lingering = database.drop().await;
    assert!(lingering.is_empty(), "slots still active after shutdown: {lingering:?}");
}

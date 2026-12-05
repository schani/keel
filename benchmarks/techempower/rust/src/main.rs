use axum::{
    extract::Query,
    http::{header, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    env,
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

static DB_PATH: OnceLock<String> = OnceLock::new();

fn db_path() -> &'static str {
    DB_PATH.get_or_init(|| env::var("TE_DB").unwrap_or_else(|_| "/tmp/techempower.db".to_string()))
}

thread_local! {
    static THREAD_DB: RefCell<Option<Connection>> = const { RefCell::new(None) };
    static CACHED_DATE: RefCell<(u64, HeaderValue)> = RefCell::new((0, HeaderValue::from_static("Sat, 05 Dec 2026 00:00:00 GMT")));
}

fn with_db<F, R>(f: F) -> rusqlite::Result<R>
where
    F: FnOnce(&Connection) -> rusqlite::Result<R>,
{
    THREAD_DB.with(|cell| {
        let mut opt = cell.borrow_mut();
        if opt.is_none() {
            let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let conn = Connection::open_with_flags(db_path(), flags)?;
            conn.busy_timeout(std::time::Duration::from_millis(5000))?;
            conn.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16000; PRAGMA mmap_size=67108864;",
            )?;
            *opt = Some(conn);
        }
        f(opt.as_ref().unwrap())
    })
}

fn date_header() -> HeaderValue {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    CACHED_DATE.with(|cell| {
        let mut entry = cell.borrow_mut();
        if entry.0 != secs {
            let formatted = httpdate::fmt_http_date(SystemTime::now());
            entry.0 = secs;
            entry.1 = HeaderValue::from_str(&formatted)
                .unwrap_or_else(|_| HeaderValue::from_static("Sat, 05 Dec 2026 00:00:00 GMT"));
        }
        entry.1.clone()
    })
}

fn with_te_headers(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(header::SERVER, HeaderValue::from_static("Axum"));
    headers.insert(header::DATE, date_header());
    resp
}

#[derive(Serialize)]
struct Message {
    message: &'static str,
}

#[derive(Serialize)]
struct World {
    id: i32,
    #[serde(rename = "randomNumber")]
    random_number: i32,
}

struct Fortune {
    id: i32,
    message: String,
}

#[derive(Deserialize)]
struct QueriesParam {
    queries: Option<String>,
}

fn parse_count(q: Option<String>) -> usize {
    let n = q
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(1);
    n.clamp(1, 500) as usize
}

async fn plaintext() -> Response {
    with_te_headers(
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "Hello, World!",
        )
            .into_response(),
    )
}

async fn json_handler() -> Response {
    with_te_headers(
        Json(Message {
            message: "Hello, World!",
        })
        .into_response(),
    )
}

async fn db_handler() -> Response {
    let id = fastrand::i32(1..=10000);
    match with_db(|conn| {
        let mut stmt =
            conn.prepare_cached("SELECT id, randomNumber FROM World WHERE id = ?1")?;
        stmt.query_row([id], |row| {
            Ok(World {
                id: row.get(0)?,
                random_number: row.get(1)?,
            })
        })
    }) {
        Ok(world) => with_te_headers(Json(world).into_response()),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn queries_handler(Query(params): Query<QueriesParam>) -> Response {
    let count = parse_count(params.queries);
    match with_db(|conn| {
        let mut stmt =
            conn.prepare_cached("SELECT id, randomNumber FROM World WHERE id = ?1")?;
        let mut worlds = Vec::with_capacity(count);
        for _ in 0..count {
            let id = fastrand::i32(1..=10000);
            let w = stmt.query_row([id], |row| {
                Ok(World {
                    id: row.get(0)?,
                    random_number: row.get(1)?,
                })
            })?;
            worlds.push(w);
        }
        Ok(worlds)
    }) {
        Ok(worlds) => with_te_headers(Json(worlds).into_response()),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn escape_html(out: &mut String, s: &str) {
    for b in s.chars() {
        match b {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
}

async fn fortunes_handler() -> Response {
    match with_db(|conn| {
        let mut stmt = conn.prepare_cached("SELECT id, message FROM Fortune")?;
        let rows = stmt.query_map([], |row| {
            Ok(Fortune {
                id: row.get(0)?,
                message: row.get(1)?,
            })
        })?;
        let mut fortunes = Vec::with_capacity(16);
        for r in rows {
            fortunes.push(r?);
        }
        fortunes.push(Fortune {
            id: 0,
            message: "Additional fortune added at request time.".to_string(),
        });
        fortunes.sort_by(|a, b| a.message.cmp(&b.message));
        Ok(fortunes)
    }) {
        Ok(fortunes) => {
            let mut html = String::with_capacity(2048);
            html.push_str("<!DOCTYPE html><html><head><title>Fortunes</title></head><body><table><tr><th>id</th><th>message</th></tr>");
            for f in fortunes {
                html.push_str("<tr><td>");
                html.push_str(&f.id.to_string());
                html.push_str("</td><td>");
                escape_html(&mut html, &f.message);
                html.push_str("</td></tr>");
            }
            html.push_str("</table></body></html>");
            with_te_headers(Html(html).into_response())
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn updates_handler(Query(params): Query<QueriesParam>) -> Response {
    let count = parse_count(params.queries);
    match with_db(|conn| {
        let mut sel =
            conn.prepare_cached("SELECT id, randomNumber FROM World WHERE id = ?1")?;
        let mut worlds = Vec::with_capacity(count);
        for _ in 0..count {
            let id = fastrand::i32(1..=10000);
            let mut w = sel.query_row([id], |row| {
                Ok(World {
                    id: row.get(0)?,
                    random_number: row.get(1)?,
                })
            })?;
            w.random_number = fastrand::i32(1..=10000);
            worlds.push(w);
        }
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> rusqlite::Result<()> {
            let mut upd = conn.prepare_cached(
                "UPDATE World SET randomNumber = ?1 WHERE id = ?2",
            )?;
            for w in &worlds {
                upd.execute([w.random_number, w.id])?;
            }
            conn.execute_batch("COMMIT")?;
            Ok(())
        })();
        if res.is_err() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        res?;
        Ok(worlds)
    }) {
        Ok(worlds) => with_te_headers(Json(worlds).into_response()),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[tokio::main]
async fn main() {
    let port: u16 = env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8081);

    let app = Router::new()
        .route("/plaintext", get(plaintext))
        .route("/json", get(json_handler))
        .route("/db", get(db_handler))
        .route("/queries", get(queries_handler))
        .route("/fortunes", get(fortunes_handler))
        .route("/updates", get(updates_handler));

    let addr = format!("127.0.0.1:{}", port);
    println!("Rust Axum TechEmpower R23 server listening on {}", addr);
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

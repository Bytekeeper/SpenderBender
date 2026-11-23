//! Receives receipt photos from the phone app. Reading a photo takes seconds, so an upload
//! returns at once and one background thread reads the photos in order.
//!
//! `POST /receipts` with the photo as body (image/jpeg or image/png) stores it and answers
//! with its ID. `GET /receipts/<id>` tells whether it is read yet and what was found.
//! Both need the header `Authorization: Bearer <SPENBEN_TOKEN>`.

use crate::data::{self, Dirs};
use crate::db;
use anyhow::{bail, Result};
use receipt::Ocr;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use warp::http::StatusCode;
use warp::hyper::body::Bytes;
use warp::reply::Response;
use warp::{Filter, Reply};

const MAX_PHOTO_BYTES: u64 = 30 * 1024 * 1024;
const MIN_TOKEN_LEN: usize = 32;

struct Server {
    dirs: Dirs,
    token: String,
    queue: mpsc::Sender<PathBuf>,
}

type Answer = (StatusCode, Value);

pub fn serve(dirs: Dirs, listen: SocketAddr) -> Result<()> {
    let token = std::env::var("SPENBEN_TOKEN").unwrap_or_default();
    if token.len() < MIN_TOKEN_LEN {
        bail!(
            "Set SPENBEN_TOKEN to a secret of at least {MIN_TOKEN_LEN} characters, \
             e.g. from `openssl rand -hex 32`"
        );
    }
    // Fail at start, not on the first photo, if the models are missing.
    let ocr = Ocr::load(&dirs.models)?;
    let (queue, jobs) = mpsc::channel();
    for path in data::unprocessed_photos(&dirs)? {
        queue.send(path)?;
    }
    let worker_dirs = dirs.clone();
    std::thread::spawn(move || read_photos(&worker_dirs, Some(ocr), jobs));
    let server = Arc::new(Server { dirs, token, queue });

    let auth = warp::header::optional::<String>("authorization");
    let upload = {
        let server = server.clone();
        warp::post()
            .and(warp::path!("receipts"))
            .and(auth)
            .and(warp::header::optional::<String>("content-type"))
            .and(warp::body::content_length_limit(MAX_PHOTO_BYTES))
            .and(warp::body::bytes())
            .map(move |auth, content_type, body: Bytes| {
                respond(upload(&server, auth, content_type, &body))
            })
    };
    let status = warp::get()
        .and(warp::path!("receipts" / String))
        .and(auth)
        .map(move |id: String, auth| respond(status(&server, auth, &id)));

    tokio::runtime::Runtime::new()?.block_on(async {
        let (addr, running) = warp::serve(upload.or(status)).try_bind_ephemeral(listen)?;
        println!("Listening on {addr}");
        running.await;
        Ok(())
    })
}

fn upload(
    server: &Server,
    auth: Option<String>,
    content_type: Option<String>,
    body: &[u8],
) -> Result<Answer> {
    if !authorized(server, auth) {
        return Ok(unauthorized());
    }
    let extension = match content_type.as_deref() {
        Some("image/jpeg") => "jpg",
        Some("image/png") => "png",
        _ => {
            return Ok((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                json!({"error": "Send the photo as image/jpeg or image/png"}),
            ))
        }
    };
    let path = data::store_photo(&server.dirs, body, extension)?;
    let answer = receipt_status(server, &path)?;
    if answer["status"] == "pending" {
        // A repeated upload of a pending photo queues it twice; the worker skips the second.
        server.queue.send(path)?;
        return Ok((StatusCode::ACCEPTED, answer));
    }
    Ok((StatusCode::OK, answer))
}

fn status(server: &Server, auth: Option<String>, id: &str) -> Result<Answer> {
    if !authorized(server, auth) {
        return Ok(unauthorized());
    }
    match data::find_photo(&server.dirs, id) {
        Some(path) => Ok((StatusCode::OK, receipt_status(server, &path)?)),
        None => Ok((StatusCode::NOT_FOUND, json!({"error": "Unknown receipt"}))),
    }
}

/// The ID is the photo's content hash, so the app can resend a photo without creating a copy.
fn receipt_status(server: &Server, path: &Path) -> Result<Value> {
    let id = path.file_stem().unwrap_or_default().to_string_lossy();
    let summary = db::receipt_summary(&data::open_db(&server.dirs)?, &data::file_name(path))?;
    Ok(match summary {
        Some(summary) => {
            let mut value = serde_json::to_value(summary)?;
            value["id"] = json!(id);
            value
        }
        None => json!({"id": id, "status": "pending"}),
    })
}

fn read_photos(dirs: &Dirs, mut ocr: Option<Ocr>, jobs: mpsc::Receiver<PathBuf>) {
    for path in jobs {
        let name = data::file_name(&path);
        let done = data::open_db(dirs).and_then(|conn| db::receipt_summary(&conn, &name));
        if matches!(done, Ok(Some(_))) {
            continue;
        }
        match data::process_photo(dirs, &mut ocr, &path) {
            Ok(stored) => match stored.parsed {
                Ok(r) => println!(
                    "{name}: {} {:?}, {} items, balanced: {}",
                    r.shop,
                    r.date,
                    r.items.len(),
                    r.is_balanced()
                ),
                Err(e) => println!("{name}: {e}"),
            },
            // The photo stays pending until the next server start.
            Err(e) => eprintln!("{name}: {e:#}"),
        }
    }
}

fn authorized(server: &Server, auth: Option<String>) -> bool {
    let expected = format!("Bearer {}", server.token);
    let given = auth.unwrap_or_default();
    // Look at every byte, so the response time doesn't tell how much of a guess was right.
    given.len() == expected.len()
        && given
            .bytes()
            .zip(expected.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

fn unauthorized() -> Answer {
    (StatusCode::UNAUTHORIZED, json!({"error": "Wrong or missing token"}))
}

fn respond(answer: Result<Answer>) -> Response {
    let (status, body) = answer.unwrap_or_else(|e| {
        eprintln!("Error: {e:#}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": e.to_string()}),
        )
    });
    warp::reply::with_status(warp::reply::json(&body), status).into_response()
}

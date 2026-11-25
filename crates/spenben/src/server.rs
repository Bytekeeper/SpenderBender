//! Receives receipt photos from the phone app. Reading a photo takes seconds, so an upload
//! returns at once and one background thread reads the photos in order.
//!
//! `POST /receipts` with the photo as body (image/jpeg or image/png) stores it and answers
//! with its ID. `GET /receipts/<id>` tells whether it is read yet and what was found.
//! Both need the header `Authorization: Bearer <SPENBEN_TOKEN>`.
//!
//! The server speaks HTTPS with its own certificate. Home servers rarely have a domain name,
//! so no certificate authority can sign it; the app pins the certificate's hash instead.

use crate::data::{self, Dirs};
use crate::db;
use anyhow::{bail, Result};
use qrcode::render::unicode::Dense1x2;
use receipt::Ocr;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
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

struct Certificate {
    pem: String,
    key_pem: String,
    /// SHA-256 of the certificate, in hex.
    pin: String,
}

fn token() -> Result<String> {
    let token = std::env::var("SPENBEN_TOKEN").unwrap_or_default();
    if token.len() < MIN_TOKEN_LEN {
        bail!(
            "Set SPENBEN_TOKEN to a secret of at least {MIN_TOKEN_LEN} characters, \
             e.g. from `openssl rand -hex 32`"
        );
    }
    Ok(token)
}

/// Loads the server's certificate, or creates one in the data folder on first use.
fn certificate(dirs: &Dirs) -> Result<Certificate> {
    let cert_path = dirs.data.join("server.crt");
    let key_path = dirs.data.join("server.key");
    if !cert_path.exists() {
        let key = rcgen::KeyPair::generate()?;
        let mut params = rcgen::CertificateParams::new(vec!["spenben".to_string()])?;
        // The app checks the pin, not the dates; a new certificate would mean pairing again.
        params.not_after = rcgen::date_time_ymd(2100, 1, 1);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "spenben");
        let cert = params.self_signed(&key)?;
        std::fs::create_dir_all(&dirs.data)?;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&key_path)?
            .write_all(key.serialize_pem().as_bytes())?;
        // Written last: an existing certificate means its key is complete.
        std::fs::write(&cert_path, cert.pem())?;
    }
    let pem = std::fs::read_to_string(&cert_path)?;
    let pin = Sha256::digest(pem::parse(&pem)?.contents())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(Certificate {
        pem,
        key_pem: std::fs::read_to_string(&key_path)?,
        pin,
    })
}

/// Prints a QR code for the app with the server's URL, token and certificate pin.
pub fn pair(dirs: &Dirs, url: &str) -> Result<()> {
    if !url.starts_with("https://") {
        bail!("The URL must start with https://");
    }
    let code = json!({"url": url, "token": token()?, "pin": certificate(dirs)?.pin});
    let qr = qrcode::QrCode::new(code.to_string())
        .map_err(|e| anyhow::anyhow!("QR code: {e}"))?
        .render::<Dense1x2>()
        // Inverted, because terminals mostly show light text on dark.
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .build();
    println!("{qr}");
    println!("In the app: Server > Scan QR code. The code holds the token, so don't share it.");
    Ok(())
}

pub fn serve(dirs: Dirs, listen: SocketAddr) -> Result<()> {
    let token = token()?;
    let cert = certificate(&dirs)?;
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
        let (addr, running) = warp::serve(upload.or(status))
            .tls()
            .cert(cert.pem)
            .key(cert.key_pem)
            .try_bind_with_graceful_shutdown(listen, std::future::pending())?;
        println!("Listening on https://{addr}, certificate pin {}", cert.pin);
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
    (
        StatusCode::UNAUTHORIZED,
        json!({"error": "Wrong or missing token"}),
    )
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

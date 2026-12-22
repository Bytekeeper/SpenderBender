//! HTTPS server for the phone app (`api`) and the browser (`web`). Handlers only translate
//! between HTTP and spenben-core; the logic lives there.
//!
//! The server has its own certificate. Home servers rarely have a domain name, so no
//! certificate authority can sign it; the app pins the certificate's hash instead, and a
//! browser asks once whether to trust it.

mod api;
mod paperless;
mod web;

use anyhow::{bail, Result};
use axum::Router;
use serde_json::json;
use sha2::{Digest, Sha256};

use paperless::Paperless;
use spenben_core::receipts::{self, Ocr};
use spenben_core::store;
use spenben_core::Dirs;
use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::SystemTime;

const MIN_TOKEN_LEN: usize = 32;

struct Server {
    dirs: Dirs,
    token: String,
    /// SHA-256 of the server's certificate, which the app checks.
    pin: String,
    /// Photos for the background thread that reads them.
    queue: Mutex<mpsc::Sender<PathBuf>>,
    /// Browser logins: session ID and when it expires.
    sessions: Mutex<HashMap<String, SystemTime>>,
    /// Where the invoices come from, if set up.
    paperless: Option<Paperless>,
}

type Shared = Arc<Server>;

struct Certificate {
    pem: String,
    key_pem: String,
    /// SHA-256 of the certificate, in hex.
    pin: String,
}

pub fn token() -> Result<String> {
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

/// What the app needs to connect, as JSON for a QR code: URL, token and certificate pin. The
/// pin is empty if the URL leads to a web server with a certificate from an authority.
pub fn pairing_code(dirs: &Dirs, url: &str, public_certificate: bool) -> Result<String> {
    let pin = if public_certificate {
        String::new()
    } else {
        certificate(dirs)?.pin
    };
    pairing_json(url, &token()?, &pin)
}

fn pairing_json(url: &str, token: &str, pin: &str) -> Result<String> {
    if !url.starts_with("https://") {
        bail!("The URL must start with https://");
    }
    Ok(json!({"url": url, "token": token, "pin": pin}).to_string())
}

/// With `plain_http`, a web server in front has to provide HTTPS: the browser only sends the
/// session cookie back over HTTPS.
pub fn serve(dirs: Dirs, listen: SocketAddr, plain_http: bool) -> Result<()> {
    let token = token()?;
    let paperless = Paperless::from_env()?;
    let cert = certificate(&dirs)?;
    // Fail at start, not on the first photo, if the models are missing.
    let ocr = receipts::load_ocr(&dirs)?;
    let (queue, jobs) = mpsc::channel();
    for path in receipts::unprocessed_photos(&dirs)? {
        queue.send(path)?;
    }
    let worker_dirs = dirs.clone();
    if let Some(paperless) = paperless.clone() {
        let dirs = dirs.clone();
        std::thread::spawn(move || paperless.keep_fetching(&dirs));
    }
    let server = Arc::new(Server {
        dirs,
        token,
        pin: cert.pin.clone(),
        queue: Mutex::new(queue),
        sessions: Mutex::new(HashMap::new()),
        paperless,
    });
    std::thread::spawn(move || read_photos(&worker_dirs, Some(ocr), jobs));
    let app: Router = api::routes().merge(web::routes()).with_state(server);

    let _ = rustls::crypto::ring::default_provider().install_default();
    tokio::runtime::Runtime::new()?.block_on(async {
        let handle = axum_server::Handle::new();
        let listening = handle.clone();
        let pin = cert.pin;
        tokio::spawn(async move {
            if let Some(addr) = listening.listening().await {
                if plain_http {
                    println!("Listening on http://{addr}, for a web server with HTTPS in front");
                } else {
                    println!("Listening on https://{addr}, certificate pin {pin}");
                }
            }
        });
        if plain_http {
            axum_server::bind(listen)
                .handle(handle)
                .serve(app.into_make_service())
                .await?;
            return Ok(());
        }
        let config = axum_server::tls_rustls::RustlsConfig::from_pem(
            cert.pem.into_bytes(),
            cert.key_pem.into_bytes(),
        )
        .await?;
        axum_server::bind_rustls(listen, config)
            .handle(handle)
            .serve(app.into_make_service())
            .await?;
        Ok(())
    })
}

/// Stores a photo and has the background thread read it, unless it was read before.
fn receive_photo(server: &Server, bytes: &[u8], extension: &str) -> Result<PathBuf> {
    let path = receipts::store_photo(&server.dirs, bytes, extension)?;
    if let receipts::ReceiptState::Pending = receipts::receipt_state(&server.dirs, &path)? {
        // A repeated upload of a pending photo queues it twice; the worker skips the second.
        server.queue.lock().unwrap().send(path.clone())?;
    }
    Ok(path)
}

fn read_photos(dirs: &Dirs, mut ocr: Option<Ocr>, jobs: mpsc::Receiver<PathBuf>) {
    for path in jobs {
        let name = store::file_name(&path);
        match receipts::process_if_new(dirs, &mut ocr, &path) {
            Ok(None) => {}
            Ok(Some(stored)) => match stored.parsed {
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

/// Compares every byte, so the response time doesn't tell how much of a guess was right.
fn same_secret(given: &str, expected: &str) -> bool {
    given.len() == expected.len()
        && given
            .bytes()
            .zip(expected.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

//! The phone app's endpoints. Reading a photo takes seconds, so an upload answers at once and
//! a background thread reads the photos in order.
//!
//! `POST /receipts` with the photo as body (image/jpeg or image/png) stores it and answers
//! with its ID. `GET /receipts/{id}` tells whether it is read yet and what was found.
//! Both need the header `Authorization: Bearer <SPENBEN_TOKEN>`.

use crate::{receive_photo, same_secret, Shared};
use anyhow::Result;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use spenben_core::receipts;
use spenben_core::receipts::ReceiptState;

const MAX_PHOTO_BYTES: usize = 30 * 1024 * 1024;

type Answer = (StatusCode, Value);

pub fn routes() -> Router<Shared> {
    Router::new()
        .route(
            "/receipts",
            post(upload).layer(DefaultBodyLimit::max(MAX_PHOTO_BYTES)),
        )
        .route("/receipts/{id}", get(status))
}

async fn upload(State(server): State<Shared>, request: Request) -> Response {
    // Before the body is read, so strangers can't fill the memory.
    if !authorized(&server, request.headers()) {
        return unauthorized();
    }
    let extension = match request
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|v| v.as_bytes())
    {
        Some(b"image/jpeg") => "jpg",
        Some(b"image/png") => "png",
        _ => {
            return answer(Ok((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                json!({"error": "Send the photo as image/jpeg or image/png"}),
            )))
        }
    };
    let body = match Bytes::from_request(request, &()).await {
        Ok(body) => body,
        Err(e) => return e.into_response(),
    };
    answer((|| {
        let path = receive_photo(&server, &body, extension)?;
        let (state, value) = receipt_status(&server, &path)?;
        let status = match state {
            ReceiptState::Pending => StatusCode::ACCEPTED,
            ReceiptState::Read(_) => StatusCode::OK,
        };
        Ok((status, value))
    })())
}

async fn status(
    State(server): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&server, &headers) {
        return unauthorized();
    }
    answer(match receipts::find_photo(&server.dirs, &id) {
        Some(path) => receipt_status(&server, &path).map(|(_, value)| (StatusCode::OK, value)),
        None => Ok((StatusCode::NOT_FOUND, json!({"error": "Unknown receipt"}))),
    })
}

/// The ID is the photo's content hash, so the app can resend a photo without creating a copy.
fn receipt_status(server: &Shared, path: &std::path::Path) -> Result<(ReceiptState, Value)> {
    let id = receipts::photo_id(path);
    let state = receipts::receipt_state(&server.dirs, path)?;
    let value = match &state {
        ReceiptState::Read(summary) => {
            let mut value = serde_json::to_value(summary)?;
            value["id"] = json!(id);
            value
        }
        ReceiptState::Pending => json!({"id": id, "status": "pending"}),
    };
    Ok((state, value))
}

fn authorized(server: &Shared, headers: &HeaderMap) -> bool {
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    same_secret(given, &format!("Bearer {}", server.token))
}

fn unauthorized() -> Response {
    answer(Ok((
        StatusCode::UNAUTHORIZED,
        json!({"error": "Wrong or missing token"}),
    )))
}

fn answer(answer: Result<Answer>) -> Response {
    let (status, body) = answer.unwrap_or_else(|e| {
        eprintln!("Error: {e:#}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": e.to_string()}),
        )
    });
    (status, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use std::sync::{mpsc, Arc, Mutex};
    use tower::ServiceExt;

    /// The server is reachable from the internet, so a stranger's upload must not be read.
    #[tokio::test]
    async fn checks_the_token_before_reading_the_photo() {
        let server = Arc::new(crate::Server {
            dirs: spenben_core::Dirs {
                data: "unused".into(),
                formats: "unused".into(),
                models: "unused".into(),
            },
            token: "right".into(),
            pin: String::new(),
            queue: Mutex::new(mpsc::channel().0),
            sessions: Default::default(),
            paperless: None,
        });
        let too_large = Request::post("/receipts")
            .header(header::AUTHORIZATION, "Bearer wrong")
            .header(header::CONTENT_TYPE, "image/jpeg")
            .body(Body::from(vec![0; MAX_PHOTO_BYTES + 1]))
            .unwrap();
        let answer = routes().with_state(server).oneshot(too_large).await;
        // Reading it would give 413.
        assert_eq!(answer.unwrap().status(), StatusCode::UNAUTHORIZED);
    }
}

//! Receipts: the list with an upload for photos, and one receipt with its photo, items and
//! the text it was read from, which can be corrected.

use super::{euro, logged_in, may_change};
use crate::{receive_photo, Shared};
use anyhow::{bail, Result};
use askama::Template;
use axum::extract::{Form, Multipart, Path, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use spenben_core::receipts::{self, Entry, Status};

#[derive(Template)]
#[template(path = "receipts.html")]
struct ListPage {
    receipts: Vec<EntryView>,
    message: Option<String>,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "receipt.html")]
struct DetailPage {
    receipt: EntryView,
    items: Vec<(String, String)>,
    items_total: String,
    text: String,
    corrected: bool,
    error: Option<String>,
    message: Option<String>,
}

struct EntryView {
    id: String,
    /// Enough of the ID to name the receipt in links.toml.
    short_id: String,
    /// Shop, or what is known instead.
    title: String,
    when: String,
    total: String,
    status: &'static str,
    pending: bool,
    payment: String,
    bank_line: Option<String>,
    /// The transactions of the day and account of the receipt's bank line.
    transactions: Option<String>,
    retaken: bool,
}

#[derive(Deserialize)]
pub struct Correction {
    text: String,
}

fn view(entry: &Entry) -> EntryView {
    let status = match entry.status {
        Status::Pending => "being read",
        Status::Ok => "ok",
        Status::Unbalanced => "items don't add up",
        Status::Unparsed => "not readable",
    };
    EntryView {
        id: entry.id.clone(),
        short_id: entry.id.chars().take(12).collect(),
        title: entry.shop.clone().unwrap_or_else(|| "unknown shop".into()),
        when: [entry.date.as_deref(), entry.time.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" "),
        total: entry
            .total_cents
            .map_or(String::new(), |c| euro(c as f64 / 100.0)),
        status,
        pending: entry.status == Status::Pending,
        payment: entry.payment.clone().unwrap_or_default(),
        bank_line: entry.bank_line.clone(),
        transactions: transactions_link(entry),
        retaken: entry.retaken,
    }
}

/// Only receipts matched to a bank line are among the transactions.
fn transactions_link(entry: &Entry) -> Option<String> {
    let date = entry.bank_date.as_ref()?;
    let account = entry.bank_account.as_ref()?;
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("from", date)
        .append_pair("to", date)
        .append_pair("account", account)
        .finish();
    Some(format!("/transactions?{query}"))
}

pub async fn list(State(server): State<Shared>, headers: HeaderMap) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    render_list(&server, Ok(None))
}

pub async fn upload(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    mut multipart: Multipart,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let done = async {
        let mut count = 0;
        while let Some(field) = multipart.next_field().await? {
            let extension = match field.content_type() {
                Some("image/jpeg") => "jpg",
                Some("image/png") => "png",
                // A form with no file chosen sends one empty field.
                _ if field.file_name() == Some("") => continue,
                other => bail!("Only JPEG and PNG photos, not {}", other.unwrap_or("this")),
            };
            let bytes = field.bytes().await?;
            receive_photo(&server, &bytes, extension)?;
            count += 1;
        }
        if count == 0 {
            bail!("Choose one or more photos");
        }
        Ok(Some(format!(
            "Received {count} photo(s). Reading takes a few seconds each; reload to see them."
        )))
    }
    .await;
    render_list(&server, done)
}

fn render_list(server: &Shared, done: Result<Option<String>>) -> Response {
    let (message, error, status) = outcome(done);
    match receipts::list(&server.dirs) {
        Ok(entries) => super::page(
            status,
            ListPage {
                receipts: entries.iter().map(view).collect(),
                message,
                error,
            },
        ),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response(),
    }
}

pub async fn detail(
    State(server): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    render_detail(&server, &id, Ok(None))
}

pub async fn correct(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<String>,
    Form(form): Form<Correction>,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let done = receipts::correct_text(&server.dirs, &id, &form.text)
        .map(|()| Some("Saved and read again.".to_string()));
    render_detail(&server, &id, done)
}

pub async fn read_again(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let done = receipts::forget_reading(&server.dirs, &id).and_then(|path| {
        server.queue.lock().unwrap().send(path)?;
        Ok(Some(
            "Reading the photo again; this takes a few seconds. Reload to see the result.".into(),
        ))
    });
    render_detail(&server, &id, done)
}

fn render_detail(server: &Shared, id: &str, done: Result<Option<String>>) -> Response {
    let (message, error, status) = outcome(done);
    let detail = match receipts::detail(&server.dirs, id) {
        Ok(Some(detail)) => detail,
        Ok(None) => return (StatusCode::NOT_FOUND, "Unknown receipt").into_response(),
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response()
        }
    };
    let items_cents = detail.entry.items_cents.unwrap_or_default();
    super::page(
        status,
        DetailPage {
            receipt: view(&detail.entry),
            items: detail
                .items
                .iter()
                .map(|i| (i.name.clone(), euro(i.cents as f64 / 100.0)))
                .collect(),
            items_total: euro(items_cents as f64 / 100.0),
            text: detail.text,
            corrected: detail.corrected,
            error: error.or(detail.error),
            message,
        },
    )
}

pub async fn photo(
    State(server): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !logged_in(&server, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match receipts::photo(&server.dirs, &id) {
        Ok(Some((bytes, media_type))) => {
            ([(header::CONTENT_TYPE, media_type)], bytes).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response(),
    }
}

/// A message, or the error that stopped the action, and the matching status code.
fn outcome(done: Result<Option<String>>) -> (Option<String>, Option<String>, StatusCode) {
    match done {
        Ok(message) => (message, None, StatusCode::OK),
        Err(e) => (
            None,
            Some(format!("{e:#}")),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    }
}

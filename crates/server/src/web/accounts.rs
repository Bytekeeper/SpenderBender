//! Bank accounts and their statement exports: create an account, upload and delete exports.

use super::{logged_in, may_change};
use crate::Shared;
use anyhow::{anyhow, Result};
use askama::Template;
use axum::extract::{Form, Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use spenben_core::statements;
use spenben_core::statements::StatementFile;

#[derive(Template)]
#[template(path = "accounts.html")]
struct AccountsPage {
    accounts: Vec<AccountView>,
    formats: Vec<String>,
    message: Option<String>,
    error: Option<String>,
}

struct AccountView {
    name: String,
    format: String,
    files: Vec<FileView>,
    /// Why the files can't be listed, e.g. one the format no longer reads.
    error: Option<String>,
}

struct FileView {
    name: String,
    lines: usize,
    period: String,
}

#[derive(Deserialize)]
pub struct NewAccount {
    name: String,
    format: String,
}

pub async fn page(State(server): State<Shared>, headers: HeaderMap) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    render(&server, Ok(None))
}

pub async fn create(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<NewAccount>,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let name = form.name.trim();
    let done = statements::create_account(&server.dirs, name, &form.format)
        .map(|()| Some(format!("Created the account \"{name}\".")));
    render(&server, done)
}

pub async fn upload(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    Path(account): Path<String>,
    mut multipart: Multipart,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let done = async {
        let field = multipart
            .next_field()
            .await?
            .ok_or_else(|| anyhow!("Choose a file to upload"))?;
        let bytes = field.bytes().await?;
        let file = statements::add_statement(&server.dirs, &account, &bytes)?;
        Ok(Some(format!(
            "Added {} lines ({}) to \"{account}\". Lines that were in an earlier export count once.",
            file.lines,
            period(&file)
        )))
    }
    .await;
    render(&server, done)
}

pub async fn delete(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    Path((account, file)): Path<(String, String)>,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let done = statements::delete_statement(&server.dirs, &account, &file)
        .map(|()| Some(format!("Deleted the export from \"{account}\".")));
    render(&server, done)
}

/// Shows the page with the outcome of an action: a message, or the error that stopped it.
fn render(server: &Shared, done: Result<Option<String>>) -> Response {
    let (message, error) = match done {
        Ok(message) => (message, None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    let status = if error.is_some() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    let page = (|| -> Result<AccountsPage> {
        let accounts = statements::accounts(&server.dirs)?
            .into_iter()
            .map(|account| {
                let (files, error) = match statements::statement_files(&server.dirs, &account.name)
                {
                    Ok(files) => (files.iter().map(file_view).collect(), None),
                    Err(e) => (Vec::new(), Some(format!("{e:#}"))),
                };
                AccountView {
                    name: account.name,
                    format: account.format,
                    files,
                    error,
                }
            })
            .collect();
        Ok(AccountsPage {
            accounts,
            formats: statements::bank_formats(&server.dirs)?,
            message,
            error,
        })
    })();
    match page {
        Ok(page) => super::page(status, page),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response(),
    }
}

fn file_view(file: &StatementFile) -> FileView {
    FileView {
        name: file.name.clone(),
        lines: file.lines,
        period: period(file),
    }
}

fn period(file: &StatementFile) -> String {
    match (file.first, file.last) {
        (Some(first), Some(last)) => {
            format!("{} – {}", first.format("%d.%m.%Y"), last.format("%d.%m.%Y"))
        }
        _ => "no lines".into(),
    }
}

//! The settings file `links.toml` as text.

use super::{logged_in, may_change};
use crate::Shared;
use anyhow::Result;
use askama::Template;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use spenben_core::settings;

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPage {
    links: String,
    message: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
pub struct Text {
    text: String,
}

pub async fn page(State(server): State<Shared>, headers: HeaderMap) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    render(&server, Ok(None), None)
}

pub async fn save(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<Text>,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let done = settings::save(&server.dirs, &form.text).map(|()| Some("Saved links.".to_string()));
    // A refused text stays in the form, so the typing isn't lost.
    let unsaved = done.is_err().then_some(form.text);
    render(&server, done, unsaved)
}

fn render(server: &Shared, done: Result<Option<String>>, unsaved: Option<String>) -> Response {
    let (message, error, status) = match done {
        Ok(message) => (message, None, StatusCode::OK),
        Err(e) => (
            None,
            Some(format!("{e:#}")),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    };
    let page = (|| -> Result<SettingsPage> {
        let links = match unsaved {
            Some(text) => text,
            None => settings::read(&server.dirs)?,
        };
        Ok(SettingsPage {
            links,
            message,
            error,
        })
    })();
    match page {
        Ok(page) => super::page(status, page),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response(),
    }
}

//! The settings files as text: groups and links. Parties and items without a group are
//! listed next to the groups, to help write the missing lines.

use super::{logged_in, may_change};
use crate::Shared;
use anyhow::Result;
use askama::Template;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use spenben_core::report::{self, Filter};
use spenben_core::settings::{self, File};
use spenben_core::store;

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPage {
    groups: String,
    links: String,
    parties_without_group: Vec<String>,
    items_without_group: Vec<String>,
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
    Path(name): Path<String>,
    Form(form): Form<Text>,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let file = match name.as_str() {
        "groups" => File::Groups,
        "links" => File::Links,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let done =
        settings::save(&server.dirs, file, &form.text).map(|()| Some(format!("Saved {name}.")));
    // A refused text stays in the form, so the typing isn't lost.
    let unsaved = done.is_err().then_some((file, form.text));
    render(&server, done, unsaved)
}

fn render(
    server: &Shared,
    done: Result<Option<String>>,
    unsaved: Option<(File, String)>,
) -> Response {
    let (message, error, status) = match done {
        Ok(message) => (message, None, StatusCode::OK),
        Err(e) => (
            None,
            Some(format!("{e:#}")),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    };
    let page = (|| -> Result<SettingsPage> {
        let mut groups = settings::read(&server.dirs, File::Groups)?;
        let mut links = settings::read(&server.dirs, File::Links)?;
        match unsaved {
            Some((File::Groups, text)) => groups = text,
            Some((File::Links, text)) => links = text,
            None => {}
        }
        let conn = store::open_db(&server.dirs)?;
        let all = report::spending(
            &conn,
            report::data_groups(&server.dirs)?,
            &Filter::default(),
        )?;
        let (parties, items) = all.map_or_else(Default::default, |a| {
            (a.parties_without_group, a.items_without_group)
        });
        Ok(SettingsPage {
            groups,
            links,
            parties_without_group: parties.into_iter().collect(),
            items_without_group: items.into_iter().collect(),
            message,
            error,
        })
    })();
    match page {
        Ok(page) => super::page(status, page),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response(),
    }
}

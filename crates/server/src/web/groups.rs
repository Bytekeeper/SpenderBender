//! Sorting payees into groups by clicking, and which groups are savings or left out.

use super::{euro, logged_in, may_change};
use crate::Shared;
use anyhow::Result;
use askama::Template;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use spenben_core::report::{self, SortedBy};
use spenben_core::sorting::{self, GroupType};

#[derive(Template)]
#[template(path = "groups.html")]
struct GroupsPage {
    unsorted: Vec<Row>,
    /// Heading, explanation and payees.
    sorted: Vec<(&'static str, &'static str, Vec<Row>)>,
    /// Group name and type: "", "saved" or "ignored".
    groups: Vec<(String, &'static str)>,
    message: Option<String>,
    error: Option<String>,
}

struct Row {
    name: String,
    /// Payees with a similar name that the same click sorts.
    similar: Vec<String>,
    payments: usize,
    amount: String,
    /// The current or the suggested group.
    group: String,
    suggested: bool,
    /// Whether the user's click can be taken back.
    removable: bool,
}

#[derive(Deserialize)]
pub struct PayeeForm {
    payee: String,
    group: String,
}

#[derive(Deserialize)]
pub struct TypeForm {
    group: String,
    #[serde(rename = "type")]
    group_type: String,
}

pub async fn page(State(server): State<Shared>, headers: HeaderMap) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    render(&server, Ok(None))
}

pub async fn sort_payee(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<PayeeForm>,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    render(&server, save_payee(&server, &form).map(Some))
}

fn save_payee(server: &Shared, form: &PayeeForm) -> Result<String> {
    let typed = form.group.trim();
    // "food" and "Food" are meant as one group.
    let group = report::payees(&server.dirs)?
        .groups
        .into_keys()
        .find(|g| g.to_lowercase() == typed.to_lowercase())
        .unwrap_or_else(|| typed.to_string());
    sorting::sort_payee(&server.dirs, &form.payee, &group)?;
    Ok(if group.is_empty() {
        format!("Took back the group of {}.", form.payee)
    } else {
        format!("{} is now in {group}.", form.payee)
    })
}

pub async fn set_type(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<TypeForm>,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let group_type = match form.group_type.as_str() {
        "" => None,
        "saved" => Some(GroupType::Saved),
        "ignored" => Some(GroupType::Ignored),
        _ => return StatusCode::UNPROCESSABLE_ENTITY.into_response(),
    };
    let done = sorting::set_type(&server.dirs, &form.group, group_type)
        .map(|()| Some(format!("Changed {}.", form.group)));
    render(&server, done)
}

fn render(server: &Shared, done: Result<Option<String>>) -> Response {
    let (message, error, status) = match done {
        Ok(message) => (message, None, StatusCode::OK),
        Err(e) => (
            None,
            Some(format!("{e:#}")),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    };
    match report::payees(&server.dirs) {
        Ok(payees) => super::page(status, groups_page(payees, message, error)),
        Err(e) => {
            eprintln!("Error: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response()
        }
    }
}

fn groups_page(
    payees: report::Payees,
    message: Option<String>,
    error: Option<String>,
) -> GroupsPage {
    let (mut unsorted, mut alike, mut user, mut rule) = (vec![], vec![], vec![], vec![]);
    for payee in payees.payees {
        let sorted_by = payee.group.as_ref().map(|(_, by)| *by);
        let mut names = payee.names.into_iter();
        let row = Row {
            name: names.next().unwrap_or_default(),
            similar: names.collect(),
            payments: payee.payments,
            amount: euro(payee.cents as f64 / 100.0),
            suggested: payee.suggestion.is_some(),
            group: payee
                .group
                .map(|(group, _)| group)
                .or(payee.suggestion)
                .unwrap_or_default(),
            removable: sorted_by == Some(SortedBy::User),
        };
        match sorted_by {
            None => unsorted.push(row),
            Some(SortedBy::Alike) => alike.push(row),
            Some(SortedBy::User) => user.push(row),
            Some(SortedBy::Rule) => rule.push(row),
        }
    }
    GroupsPage {
        unsorted,
        sorted: vec![
            (
                "Sorted automatically",
                "Their name starts with the same two words as a payee you sorted. If one is wrong, \
                 change its group; similar names then wait for you again.",
                alike,
            ),
            ("Sorted by you", "", user),
            (
                "Sorted by rules",
                "From the rules under Settings. A group you choose here wins over the rule.",
                rule,
            ),
        ],
        groups: payees
            .groups
            .into_iter()
            .map(|(name, group_type)| {
                let value = match group_type {
                    None => "",
                    Some(GroupType::Saved) => "saved",
                    Some(GroupType::Ignored) => "ignored",
                };
                (name, value)
            })
            .collect(),
        message,
        error,
    }
}

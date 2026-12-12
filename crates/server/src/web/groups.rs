//! Sorting payees into groups by clicking, and which groups are savings or left out.

use super::{euro, logged_in, may_change};
use crate::Shared;
use anyhow::Result;
use askama::Template;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use spenben_core::report::{self, Payee, SortedBy};
use spenben_core::sorting::{self, GroupType};
use std::collections::BTreeMap;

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

#[derive(Template)]
#[template(path = "payments.html")]
struct PaymentsPage {
    payee: String,
    rows: Vec<Row>,
    groups: Vec<(String, &'static str)>,
    message: Option<String>,
    error: Option<String>,
}

struct Row {
    payee: String,
    /// What the first column shows: the payee, or a payment's text.
    title: String,
    /// Payees with a similar name that the same click sorts.
    similar: Vec<String>,
    payments: usize,
    amount: String,
    /// The current or the suggested group.
    group: String,
    suggested: bool,
    /// Where an automatic or suggested group comes from.
    because: String,
    /// Keys of the payments to sort, one per line; empty for all of the payee.
    keys: String,
    /// Whether the user's click can be taken back.
    removable: bool,
    /// Whether the payee has payments to sort one by one.
    several: bool,
    /// Whether other payments of the payee have another group or none.
    split: bool,
}

#[derive(Deserialize)]
pub struct PayeeForm {
    payee: String,
    #[serde(default)]
    keys: String,
    group: String,
    /// Set on the page with one payee's payments, to come back there.
    #[serde(default)]
    single: bool,
}

#[derive(Deserialize)]
pub struct PayeeQuery {
    payee: String,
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

/// The payments of one payee, to sort them one by one.
pub async fn payments(
    State(server): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<PayeeQuery>,
) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    render_payments(&server, query.payee, Ok(None))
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
    let done = save_payee(&server, &form).map(Some);
    if form.single {
        render_payments(&server, form.payee, done)
    } else {
        render(&server, done)
    }
}

fn save_payee(server: &Shared, form: &PayeeForm) -> Result<String> {
    let typed = form.group.trim();
    // "food" and "Food" are meant as one group.
    let group = report::payees(&server.dirs)?
        .groups
        .into_keys()
        .find(|g| g.to_lowercase() == typed.to_lowercase())
        .unwrap_or_else(|| typed.to_string());
    let keys: Vec<&str> = form.keys.lines().collect();
    if keys.is_empty() {
        sorting::sort_payee(&server.dirs, &form.payee, &group)?;
    } else {
        sorting::sort_payments(&server.dirs, &form.payee, &keys, &group)?;
    }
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
    let (message, error, status) = outcome(done);
    match report::payees(&server.dirs) {
        Ok(payees) => super::page(status, groups_page(payees, message, error)),
        Err(e) => failed(&e),
    }
}

fn render_payments(server: &Shared, payee: String, done: Result<Option<String>>) -> Response {
    let (message, error, status) = outcome(done);
    match report::payee_payments(&server.dirs, &payee) {
        Ok(payments) => {
            let rows = payments.payees.into_iter().map(|payment| Row {
                title: payment.text.clone(),
                keys: joined_keys(&payment),
                several: false,
                split: false,
                // A click on the whole payee is taken back on the other page.
                removable: is_by(&payment, SortedBy::Payment),
                ..row(payment)
            });
            let page = PaymentsPage {
                payee,
                rows: rows.collect(),
                groups: group_types(payments.groups),
                message,
                error,
            };
            super::page(status, page)
        }
        Err(e) => failed(&e),
    }
}

fn outcome(done: Result<Option<String>>) -> (Option<String>, Option<String>, StatusCode) {
    match done {
        Ok(message) => (message, None, StatusCode::OK),
        Err(e) => {
            let error = Some(format!("{e:#}"));
            (None, error, StatusCode::UNPROCESSABLE_ENTITY)
        }
    }
}

fn failed(e: &anyhow::Error) -> Response {
    eprintln!("Error: {e:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response()
}

fn is_by(payee: &Payee, by: SortedBy) -> bool {
    payee.sorted.as_ref().is_some_and(|s| s.by == by)
}

fn joined_keys(payee: &Payee) -> String {
    let keys: Vec<&str> = payee.keys.iter().map(String::as_str).collect();
    keys.join("\n")
}

fn row(payee: Payee) -> Row {
    // A guess may fit only some of the payee's payments, so confirming it sorts only those.
    let guessed = is_by(&payee, SortedBy::Learned) || is_by(&payee, SortedBy::Suggested);
    let partly = is_by(&payee, SortedBy::Payment) || payee.split && guessed;
    let keys = if partly {
        joined_keys(&payee)
    } else {
        String::new()
    };
    let suggested = is_by(&payee, SortedBy::Suggested);
    let removable = is_by(&payee, SortedBy::User) || is_by(&payee, SortedBy::Payment);
    let (group, because) = payee
        .sorted
        .map(|s| (s.group, s.because))
        .unwrap_or_default();
    let mut names = payee.names.into_iter();
    let name = names.next().unwrap_or_default();
    Row {
        title: name.clone(),
        payee: name,
        similar: names.collect(),
        payments: payee.payments,
        amount: euro(payee.cents as f64 / 100.0),
        group,
        suggested,
        because,
        keys,
        removable,
        several: payee.split || payee.keys.len() > 1,
        split: payee.split,
    }
}

fn group_types(groups: BTreeMap<String, Option<GroupType>>) -> Vec<(String, &'static str)> {
    groups
        .into_iter()
        .map(|(name, group_type)| {
            let value = match group_type {
                None => "",
                Some(GroupType::Saved) => "saved",
                Some(GroupType::Ignored) => "ignored",
            };
            (name, value)
        })
        .collect()
}

fn groups_page(
    payees: report::Payees,
    message: Option<String>,
    error: Option<String>,
) -> GroupsPage {
    let (mut unsorted, mut learned, mut user, mut rule) = (vec![], vec![], vec![], vec![]);
    for payee in payees.payees {
        let rows = match payee.sorted.as_ref().map(|s| s.by) {
            None | Some(SortedBy::Suggested) => &mut unsorted,
            Some(SortedBy::Learned) => &mut learned,
            Some(SortedBy::User | SortedBy::Payment) => &mut user,
            Some(SortedBy::Rule) => &mut rule,
        };
        rows.push(row(payee));
    }
    GroupsPage {
        unsorted,
        sorted: vec![
            (
                "Sorted automatically",
                "From words they share with payments you or your rules sorted. If one is wrong, \
                 change its group.",
                learned,
            ),
            ("Sorted by you", "", user),
            (
                "Sorted by rules",
                "From the rules under Settings. A group you choose here wins over the rule.",
                rule,
            ),
        ],
        groups: group_types(payees.groups),
        message,
        error,
    }
}

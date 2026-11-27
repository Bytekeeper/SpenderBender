//! The bank lines and receipt items behind the spending report, to see where money went.

use super::spending::parse_filter;
use super::{euro, logged_in};
use crate::Shared;
use anyhow::Result;
use askama::Template;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use spenben_core::report;

#[derive(Template)]
#[template(path = "transactions.html")]
struct TransactionsPage {
    from: String,
    to: String,
    group: String,
    /// Account name and whether it is selected.
    accounts: Vec<(String, bool)>,
    lines: Vec<Line>,
    /// Sum of the lines; spending is negative.
    sum: String,
}

struct Line {
    date: String,
    account: String,
    party: String,
    text: String,
    amount: String,
    group: String,
    receipt: Option<String>,
}

pub async fn page(
    State(server): State<Shared>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    match transactions_page(&server, query.as_deref().unwrap_or("")) {
        Ok(page) => super::page(StatusCode::OK, page),
        Err(e) => {
            eprintln!("Error: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response()
        }
    }
}

fn transactions_page(server: &Shared, query: &str) -> Result<TransactionsPage> {
    let (filter, from, to) = parse_filter(query);
    let group = form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == "group")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    let (accounts, transactions) = report::accounts_and_transactions(
        &server.dirs,
        &filter,
        Some(group.as_str()).filter(|g| !g.is_empty()),
    )?;
    let sum: i64 = transactions.iter().map(|t| t.cents).sum();
    Ok(TransactionsPage {
        from,
        to,
        accounts: accounts
            .into_iter()
            .map(|a| {
                let selected = filter.accounts.contains(&a);
                (a, selected)
            })
            .collect(),
        lines: transactions
            .into_iter()
            .map(|t| Line {
                date: t.date.format("%d.%m.%Y").to_string(),
                account: t.account,
                party: t.party,
                text: t.text,
                amount: euro(t.cents as f64 / 100.0),
                group: t.group,
                receipt: t.receipt,
            })
            .collect(),
        sum: euro(sum as f64 / 100.0),
        group,
    })
}

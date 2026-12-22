//! The bank lines with their receipts, and the lines behind an amount of the spending page.

use super::spending::parse_filter;
use super::{euro, logged_in};
use crate::Shared;
use anyhow::Result;
use askama::Template;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Datelike;
use spenben_core::invoices::Rest;
use spenben_core::report;

#[derive(Template)]
#[template(path = "transactions.html")]
struct LinesPage {
    title: &'static str,
    /// Where the filter form leads, which is this page.
    path: &'static str,
    from: String,
    to: String,
    /// The group to show, empty for all; `None` on the page without groups.
    group: Option<String>,
    /// Account name and whether it is selected.
    accounts: Vec<(String, bool)>,
    lines: Vec<Line>,
    /// Sum of the lines; spending is negative.
    sum: String,
}

struct Line {
    /// The month, on its first line.
    month: Option<String>,
    date: String,
    account: String,
    party: String,
    text: String,
    amount: String,
    income: bool,
    group: String,
    receipt: Option<String>,
    /// Name and price of what was bought.
    items: Vec<(String, String)>,
    invoices: Vec<InvoiceView>,
    /// What the invoices leave of the amount.
    invoice_rest: Option<String>,
}

struct InvoiceView {
    title: String,
    /// To Paperless, or to the question if it is only a suggestion.
    link: String,
    paid: bool,
}

/// Every bank line once, linked to its receipt.
pub async fn bank(
    State(server): State<Shared>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    respond(&server, &headers, query, false)
}

/// The bank lines that add up to an amount of the spending page.
pub async fn spending(
    State(server): State<Shared>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    respond(&server, &headers, query, true)
}

fn respond(
    server: &Shared,
    headers: &HeaderMap,
    query: Option<String>,
    spending: bool,
) -> Response {
    if !logged_in(server, headers) {
        return Redirect::to("/login").into_response();
    }
    match lines_page(server, query.as_deref().unwrap_or(""), spending) {
        Ok(page) => super::page(StatusCode::OK, page),
        Err(e) => {
            eprintln!("Error: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response()
        }
    }
}

fn lines_page(server: &Shared, query: &str, spending: bool) -> Result<LinesPage> {
    let (filter, from, to) = parse_filter(query);
    let group = spending.then(|| {
        form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "group")
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default()
    });
    let (accounts, lines) = match &group {
        Some(group) => report::spending_lines(
            &server.dirs,
            &filter,
            Some(group.as_str()).filter(|g| !g.is_empty()),
        )?,
        None => report::bank_lines(&server.dirs, &filter)?,
    };
    let (title, path) = if spending {
        ("Spending lines", "/spending/lines")
    } else {
        ("Transactions", "/transactions")
    };
    let mut last_month = None;
    let sum: i64 = lines.iter().map(|l| l.cents).sum();
    Ok(LinesPage {
        title,
        path,
        from,
        to,
        accounts: accounts
            .into_iter()
            .map(|a| {
                let selected = filter.accounts.contains(&a);
                (a, selected)
            })
            .collect(),
        lines: lines
            .into_iter()
            // Newest first.
            .rev()
            .map(|t| Line {
                month: {
                    let month = Some((t.date.year(), t.date.month()));
                    let changed = std::mem::replace(&mut last_month, month) != month;
                    changed.then(|| t.date.format("%B %Y").to_string())
                },
                date: t.date.format("%d.%m.%Y").to_string(),
                account: t.account,
                party: t.party,
                text: t.text,
                amount: euro(t.cents as f64 / 100.0),
                income: t.cents > 0,
                group: t.group,
                receipt: t.receipt,
                invoice_rest: t.invoices.rest.map(|rest| match rest {
                    Rest::Fee(cents) => format!("fee {}", euro(cents as f64 / 100.0)),
                    Rest::WithoutInvoice(cents) => {
                        format!("{} without an invoice", euro(cents as f64 / 100.0))
                    }
                }),
                invoices: t
                    .invoices
                    .invoices
                    .into_iter()
                    .map(|i| InvoiceView {
                        link: match &server.paperless {
                            Some(paperless) if i.paid => paperless.document_link(i.id),
                            _ => format!("/invoices#invoice-{}", i.id),
                        },
                        paid: i.paid,
                        title: i.title,
                    })
                    .collect(),
                items: t
                    .items
                    .into_iter()
                    .map(|i| (i.name, euro(i.cents as f64 / 100.0)))
                    .collect(),
            })
            .collect(),
        sum: euro(sum as f64 / 100.0),
        group,
    })
}

//! The invoices from Paperless, with the question which payment belongs to each.

use super::{euro, logged_in, may_change};
use crate::Shared;
use anyhow::{Context, Result};
use askama::Template;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::NaiveDate;
use serde::Deserialize;
use spenben_core::invoices::{self, Invoice, Kind, Payment};

#[derive(Template)]
#[template(path = "invoices.html")]
struct InvoicesPage {
    /// Paperless is set up.
    connected: bool,
    /// The tag that marks invoices, if there is one.
    tag: Option<String>,
    to_confirm: Vec<InvoiceView>,
    without_payment: Vec<InvoiceView>,
    paid: Vec<InvoiceView>,
    message: Option<String>,
    error: Option<String>,
}

struct InvoiceView {
    id: u64,
    title: String,
    link: Option<String>,
    date: String,
    total: String,
    refused: usize,
    automatic: bool,
    payments: Vec<PaymentView>,
}

struct PaymentView {
    payment: Payment,
    date: String,
    amount: String,
    note: String,
}

#[derive(Deserialize)]
pub struct Answer {
    id: u64,
    account: String,
    date: NaiveDate,
    cents: i64,
    payee: String,
    answer: String,
}

#[derive(Deserialize)]
pub struct AskAgain {
    id: u64,
}

pub async fn page(State(server): State<Shared>, headers: HeaderMap) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    render(&server, Ok(None))
}

pub async fn answer(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<Answer>,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let payment = Payment {
        account: form.account,
        date: form.date,
        cents: form.cents,
        payee: form.payee,
    };
    let done = invoices::answer(&server.dirs, form.id, payment, form.answer == "yes");
    render(&server, done.map(|()| None))
}

pub async fn ask_again(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<AskAgain>,
) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let done = invoices::ask_again(&server.dirs, form.id);
    render(&server, done.map(|()| None))
}

pub async fn fetch(State(server): State<Shared>, headers: HeaderMap, uri: Uri) -> Response {
    if !may_change(&server, &headers, &uri) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let fetching = server.clone();
    let done = tokio::task::spawn_blocking(move || {
        let paperless = fetching.paperless.as_ref();
        let paperless = paperless.context("Paperless isn't set up")?;
        paperless.fetch(&fetching.dirs)
    })
    .await
    .map_err(anyhow::Error::from)
    .flatten();
    render(
        &server,
        done.map(|count| Some(format!("Read {count} documents from Paperless."))),
    )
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
    let invoices = match invoices::list(&server.dirs) {
        Ok(invoices) => invoices,
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response()
        }
    };
    let mut to_confirm: Vec<&Invoice> = invoices
        .iter()
        .filter(|i| !i.candidates.is_empty())
        .collect();
    to_confirm.sort_by_key(|i| std::cmp::Reverse(i.candidates.iter().map(|c| c.likelihood).max()));
    let views = |wanted: &dyn Fn(&Invoice) -> bool| {
        let wanted = invoices.iter().filter(|i| wanted(i));
        wanted.map(|i| view(server, i)).collect::<Vec<_>>()
    };
    super::page(
        status,
        InvoicesPage {
            connected: server.paperless.is_some(),
            tag: server.paperless.as_ref().and_then(|p| p.tag.clone()),
            to_confirm: to_confirm.into_iter().map(|i| view(server, i)).collect(),
            without_payment: views(&|i| i.candidates.is_empty() && i.paid_by.is_none()),
            paid: views(&|i| i.paid_by.is_some()),
            message,
            error,
        },
    )
}

fn view(server: &Shared, invoice: &Invoice) -> InvoiceView {
    let amount = |cents: i64| euro(cents as f64 / 100.0);
    let payment = |payment: &Payment, note: String| PaymentView {
        date: payment.date.format("%d.%m.%Y").to_string(),
        amount: amount(payment.cents),
        payment: payment.clone(),
        note,
    };
    let confirmed = invoice.paid_by.iter().map(|p| {
        let note = if p.cents > 0 { "refund" } else { "" };
        payment(p, note.into())
    });
    let candidates = invoice.candidates.iter().map(|c| {
        let note = match c.kind {
            Kind::Exact => String::new(),
            Kind::Refund => "Refund: this money came in".into(),
            Kind::Fee(fee) => format!("Possibly paid with a fee of {}", amount(fee)),
            Kind::AmountOnly => "Same amount, but the invoice doesn't name this payee".into(),
            Kind::Part { rest: 0, .. } => "The rest of a payment with another invoice".into(),
            Kind::Part { rest, shared: true } => {
                format!("Has another invoice; {} would be left", amount(rest))
            }
            Kind::Part { rest, .. } => format!("{} more than this invoice", amount(rest)),
        };
        payment(&c.payment, note)
    });
    InvoiceView {
        id: invoice.document.id,
        title: invoice.document.title.clone(),
        link: server
            .paperless
            .as_ref()
            .map(|p| p.document_link(invoice.document.id)),
        date: invoice.document.date.format("%d.%m.%Y").to_string(),
        total: invoice.total.map(amount).unwrap_or_default(),
        refused: invoice.refused,
        automatic: invoice.automatic,
        payments: confirmed.chain(candidates).collect(),
    }
}

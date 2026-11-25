//! The start page: spending per month and group, and the same as an Excel download.

use super::logged_in;
use crate::Shared;
use anyhow::Result;
use askama::Template;
use axum::extract::{RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::NaiveDate;
use spenben_core::report::{self, Aggregate, Filter, GroupRow, Overview};
use spenben_core::{data, export};

/// Groups beyond these are summed as "other" in the chart, which gets unreadable otherwise.
const CHART_GROUPS: usize = 8;

#[derive(Template)]
#[template(path = "spending.html")]
struct SpendingPage {
    /// The filter as URL query, for the Excel link.
    query: String,
    from: String,
    to: String,
    /// Account name and whether it is selected.
    accounts: Vec<(String, bool)>,
    months: Vec<String>,
    spending: Vec<Row>,
    income: Vec<Row>,
    total: Row,
    /// The chart's data as JSON, safe to put inside a script element.
    chart: String,
    message: Option<String>,
    ungrouped: usize,
}

struct Row {
    name: String,
    months: Vec<String>,
    total: String,
    per_month: String,
}

pub async fn page(
    State(server): State<Shared>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    match spending_page(&server, query.as_deref().unwrap_or("")) {
        Ok(spending) => super::page(StatusCode::OK, spending),
        Err(e) => {
            eprintln!("Error: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response()
        }
    }
}

/// The filter form's fields; also returns the dates as entered, to show them again.
fn parse_filter(query: &str) -> (Filter, String, String) {
    let mut filter = Filter::default();
    let (mut from, mut to) = (String::new(), String::new());
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        // Empty or broken dates mean no limit, like an empty field.
        let date = NaiveDate::parse_from_str(&value, "%Y-%m-%d").ok();
        match &*key {
            "from" => (filter.from, from) = (date, value.into_owned()),
            "to" => (filter.to, to) = (date, value.into_owned()),
            "account" => filter.accounts.push(value.into_owned()),
            _ => {}
        }
    }
    (filter, from, to)
}

pub async fn export(
    State(server): State<Shared>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    let (filter, _, _) = parse_filter(query.as_deref().unwrap_or(""));
    let workbook = (|| -> Result<Option<Vec<u8>>> {
        let conn = data::open_db(&server.dirs)?;
        let groups = report::data_groups(&server.dirs)?;
        report::spending(&conn, groups, &filter)?
            .map(|result| export::xlsx(&result))
            .transpose()
    })();
    match workbook {
        Ok(Some(bytes)) => (
            [
                (
                    header::CONTENT_TYPE,
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                ),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"spending.xlsx\"",
                ),
            ],
            bytes,
        )
            .into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "No spending for this selection.").into_response(),
        Err(e) => {
            eprintln!("Error: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response()
        }
    }
}

fn spending_page(server: &Shared, query: &str) -> Result<SpendingPage> {
    let (filter, from, to) = parse_filter(query);
    let conn = data::open_db(&server.dirs)?;
    let accounts = report::accounts(&conn)?
        .into_iter()
        .map(|a| {
            let selected = filter.accounts.contains(&a);
            (a, selected)
        })
        .collect();
    let groups = report::data_groups(&server.dirs)?;
    let mut page = SpendingPage {
        query: query.to_string(),
        from,
        to,
        accounts,
        months: Vec::new(),
        spending: Vec::new(),
        income: Vec::new(),
        total: Row {
            name: String::new(),
            months: Vec::new(),
            total: String::new(),
            per_month: String::new(),
        },
        chart: "{}".into(),
        message: None,
        ungrouped: 0,
    };
    let Some(result) = report::spending(&conn, groups, &filter)? else {
        page.message = Some("No spending for this selection.".into());
        return Ok(page);
    };
    fill(&mut page, &result)?;
    Ok(page)
}

fn fill(page: &mut SpendingPage, result: &Aggregate) -> Result<()> {
    let overview = Overview::new(result, CHART_GROUPS);
    page.months = overview
        .months
        .iter()
        .map(|m| format!("{:02}/{}", m.month, m.year))
        .collect();
    page.ungrouped = result.parties_without_group.len();
    let row = |r: &GroupRow| Row {
        name: r.name.clone(),
        months: r.months.iter().map(|v| euro(*v)).collect(),
        total: euro(r.total),
        per_month: euro(result.per_month(r.total)),
    };
    page.spending = overview.spending.iter().map(row).collect();
    page.income = overview.income.iter().map(row).collect();
    page.total = row(&overview.total);
    let chart = serde_json::json!({
        "months": page.months,
        "groups": overview.chart.iter().map(|r| {
            serde_json::json!({"name": r.name, "values": r.months})
        }).collect::<Vec<_>>(),
    });
    // "<" could end the script element early, e.g. in a party named "</script>".
    page.chart = serde_json::to_string(&chart)?.replace('<', "\\u003c");
    Ok(())
}

/// German number format, e.g. "1.234,56".
fn euro(amount: f64) -> String {
    let cents = (amount * 100.0).round() as i64;
    let digits = (cents.abs() / 100).to_string();
    let mut whole = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            whole.push('.');
        }
        whole.push(digit);
    }
    let sign = if cents < 0 { "-" } else { "" };
    format!("{sign}{whole},{:02}", cents.abs() % 100)
}

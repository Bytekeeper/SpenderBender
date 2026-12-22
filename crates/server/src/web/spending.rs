//! The start page: spending per month and group, and the same as an Excel download.

use super::{euro, logged_in};
use crate::Shared;
use anyhow::Result;
use askama::Template;
use axum::extract::{RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{Datelike, Days, Local, Months, NaiveDate};
use spenben_core::export;
use spenben_core::report::{self, Aggregate, Filter, GroupRow, Overview};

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
    periods: Vec<Period>,
    /// Label and amount of the sums at the top.
    figures: Vec<(&'static str, String)>,
    months: Vec<String>,
    spending: Vec<Row>,
    income: Vec<Row>,
    saved: Vec<Row>,
    /// Names of the groups left out.
    ignored: String,
    total: Row,
    /// The chart's data as JSON, safe to put inside a script element.
    chart: String,
    message: Option<String>,
    ungrouped: usize,
}

/// A button that shows everything since a date.
struct Period {
    label: &'static str,
    query: String,
    current: bool,
}

struct Row {
    name: String,
    /// Amount and a link to its lines, or an empty link.
    months: Vec<(String, String)>,
    total: (String, String),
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
pub(super) fn parse_filter(query: &str) -> (Filter, String, String) {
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
        report::spending(&server.dirs, None, &filter)?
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
    let (accounts, result) = report::accounts_and_spending(&server.dirs, &filter)?;
    let periods = period_starts(Local::now().date_naive())
        .into_iter()
        .map(|(label, start)| Period {
            label,
            query: period_query(start, &filter.accounts),
            current: filter.from == Some(start) && filter.to.is_none(),
        })
        .collect();
    let accounts = accounts
        .into_iter()
        .map(|a| {
            let selected = filter.accounts.contains(&a);
            (a, selected)
        })
        .collect();
    let mut page = SpendingPage {
        query: query.to_string(),
        from,
        to,
        accounts,
        periods,
        figures: Vec::new(),
        months: Vec::new(),
        spending: Vec::new(),
        income: Vec::new(),
        saved: Vec::new(),
        ignored: String::new(),
        total: Row {
            name: String::new(),
            months: Vec::new(),
            total: (String::new(), String::new()),
            per_month: String::new(),
        },
        chart: "{}".into(),
        message: None,
        ungrouped: 0,
    };
    let Some(result) = result else {
        page.message = Some("No spending for this selection.".into());
        return Ok(page);
    };
    fill(&mut page, &result, &filter)?;
    Ok(page)
}

/// "Last 3 months" is the current month and the two before it.
fn period_starts(today: NaiveDate) -> [(&'static str, NaiveDate); 3] {
    let month = today - Days::new(today.day0().into());
    [
        ("This month", month),
        ("Last 3 months", month - Months::new(2)),
        ("This year", month - Months::new(month.month0())),
    ]
}

fn period_query(from: NaiveDate, accounts: &[String]) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.append_pair("from", &from.to_string());
    for account in accounts {
        query.append_pair("account", account);
    }
    query.finish()
}

/// The page with the lines for one group and period, within the filter.
fn lines_link(
    group: &str,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    filter: &Filter,
) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.append_pair("group", group);
    if let Some(from) = from {
        query.append_pair("from", &from.to_string());
    }
    if let Some(to) = to {
        query.append_pair("to", &to.to_string());
    }
    for account in &filter.accounts {
        query.append_pair("account", account);
    }
    format!("/spending/lines?{}", query.finish())
}

fn fill(page: &mut SpendingPage, result: &Aggregate, filter: &Filter) -> Result<()> {
    let overview = Overview::new(result, CHART_GROUPS);
    page.months = overview
        .months
        .iter()
        .map(|m| format!("{:02}/{}", m.month, m.year))
        .collect();
    let sum = |rows: &[GroupRow]| euro(rows.iter().map(|r| r.total).sum());
    page.figures = vec![
        ("Spent", euro(overview.total.total)),
        (
            "Spent per month",
            euro(result.per_month(overview.total.total)),
        ),
        ("Income", sum(&overview.income)),
        ("Saved", sum(&overview.saved)),
    ];
    page.ungrouped = result.parties_without_group.len();
    // A month's lines, without the days the filter leaves out.
    let month_bounds: Vec<(Option<NaiveDate>, Option<NaiveDate>)> = overview
        .months
        .iter()
        .map(|m| {
            let first = NaiveDate::from_ymd_opt(m.year, m.month, 1);
            let last = first
                .and_then(|d| d.checked_add_months(chrono::Months::new(1)))
                .and_then(|d| d.pred_opt());
            (first.max(filter.from), last.min(filter.to).or(last))
        })
        .collect();
    let row = |r: &GroupRow, linked: bool| {
        let link = |from, to| {
            if linked {
                lines_link(&r.name, from, to, filter)
            } else {
                String::new()
            }
        };
        Row {
            name: r.name.clone(),
            months: r
                .months
                .iter()
                .zip(&month_bounds)
                .map(|(v, (from, to))| (euro(*v), link(*from, *to)))
                .collect(),
            total: (euro(r.total), link(filter.from, filter.to)),
            per_month: euro(result.per_month(r.total)),
        }
    };
    page.spending = overview.spending.iter().map(|r| row(r, true)).collect();
    page.income = overview.income.iter().map(|r| row(r, true)).collect();
    page.saved = overview.saved.iter().map(|r| row(r, true)).collect();
    let ignored: Vec<_> = result.ignored_groups.iter().cloned().collect();
    page.ignored = ignored.join(", ");
    // The total has no group to list.
    page.total = row(&overview.total, false);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_start_on_the_first_of_a_month() {
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let starts = |today| period_starts(today).map(|(_, start)| start);
        assert_eq!(
            starts(day(2026, 12, 31)),
            [day(2026, 12, 1), day(2026, 10, 1), day(2026, 1, 1)]
        );
        // The three months can reach into the year before.
        assert_eq!(
            starts(day(2027, 1, 1)),
            [day(2027, 1, 1), day(2026, 11, 1), day(2027, 1, 1)]
        );
    }
}

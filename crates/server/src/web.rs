//! Browser pages. Logging in with the server token gives a session cookie; the pages only
//! show what spenben-core computes.

use crate::{same_secret, Shared};
use anyhow::Result;
use askama::Template;
use axum::extract::{Form, Path, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::NaiveDate;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use spenben_core::data;
use spenben_core::report::{self, Aggregate, Filter, GroupRow, Overview};
use std::time::{Duration, SystemTime};

const SESSION_COOKIE: &str = "session";
const SESSION_DAYS: u64 = 30;
/// Groups beyond these are summed as "other" in the chart, which gets unreadable otherwise.
const CHART_GROUPS: usize = 8;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/", get(spending))
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/static/{file}", get(asset))
        // Browsers ask for it on every page; there is none.
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    error: Option<&'static str>,
}

#[derive(Deserialize)]
struct LoginForm {
    token: String,
}

async fn login_page() -> Response {
    page(StatusCode::OK, LoginPage { error: None })
}

async fn login(State(server): State<Shared>, Form(form): Form<LoginForm>) -> Response {
    if !same_secret(form.token.trim(), &server.token) {
        let error = Some("Wrong token.");
        return page(StatusCode::UNAUTHORIZED, LoginPage { error });
    }
    let mut bytes = [0u8; 32];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let now = SystemTime::now();
    let mut sessions = server.sessions.lock().unwrap();
    sessions.retain(|_, expires| *expires > now);
    sessions.insert(
        id.clone(),
        now + Duration::from_secs(SESSION_DAYS * 24 * 3600),
    );
    // Secure: HTTPS only. HttpOnly: no JavaScript access. SameSite=Strict: not sent along
    // with requests that other websites start, so they can't act in the user's name.
    let cookie = format!(
        "{SESSION_COOKIE}={id}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={}",
        SESSION_DAYS * 24 * 3600
    );
    ([(header::SET_COOKIE, cookie)], Redirect::to("/")).into_response()
}

async fn logout(State(server): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(id) = session_id(&headers) {
        server.sessions.lock().unwrap().remove(id);
    }
    let cookie = format!("{SESSION_COOKIE}=; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=0");
    ([(header::SET_COOKIE, cookie)], Redirect::to("/login")).into_response()
}

fn session_id(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(SESSION_COOKIE)?.strip_prefix('='))
}

fn logged_in(server: &Shared, headers: &HeaderMap) -> bool {
    let Some(id) = session_id(headers) else {
        return false;
    };
    let sessions = server.sessions.lock().unwrap();
    sessions
        .iter()
        .any(|(known, expires)| same_secret(id, known) && *expires > SystemTime::now())
}

#[derive(Template)]
#[template(path = "spending.html")]
struct SpendingPage {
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

async fn spending(
    State(server): State<Shared>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    match spending_page(&server, query.as_deref().unwrap_or("")) {
        Ok(spending) => page(StatusCode::OK, spending),
        Err(e) => {
            eprintln!("Error: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {e:#}")).into_response()
        }
    }
}

fn spending_page(server: &Shared, query: &str) -> Result<SpendingPage> {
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

/// Renders a page with headers that keep it from running scripts from elsewhere, inline
/// scripts included, and from being shown inside other sites' frames.
fn page(status: StatusCode, template: impl Template) -> Response {
    match template.render() {
        Ok(html) => (
            status,
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'self'; frame-ancestors 'none'",
                ),
            ],
            html,
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn asset(Path(file): Path<String>) -> Response {
    let (content_type, body) = match file.as_str() {
        "pure-min.css" => ("text/css", include_str!("../res/pure-min.css")),
        "chart.js" => ("text/javascript", include_str!("../res/chart.js")),
        "spending.js" => ("text/javascript", include_str!("../res/spending.js")),
        "style.css" => ("text/css", include_str!("../res/style.css")),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static(content_type))],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Server;
    use axum::body::Body;
    use axum::http::Request;
    use std::collections::HashMap;
    use std::sync::{mpsc, Arc, Mutex};
    use tower::ServiceExt;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[tokio::test]
    async fn pages_need_a_login() {
        let data = tempfile::tempdir().unwrap();
        let server = Arc::new(Server {
            dirs: spenben_core::Dirs {
                data: data.path().to_path_buf(),
                formats: "unused".into(),
                models: "unused".into(),
            },
            token: TOKEN.into(),
            queue: Mutex::new(mpsc::channel().0),
            sessions: Mutex::new(HashMap::new()),
        });
        let app = routes().with_state(server);
        let send = |request: Request<Body>| app.clone().oneshot(request);
        let get = |cookie: &str| {
            Request::get("/")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap()
        };
        let login = |token: &str| {
            Request::post("/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("token={token}")))
                .unwrap()
        };

        assert_eq!(send(get("")).await.unwrap().status(), StatusCode::SEE_OTHER);
        let wrong = send(login("wrong")).await.unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        assert!(wrong.headers().get(header::SET_COOKIE).is_none());

        let right = send(login(TOKEN)).await.unwrap();
        let cookie = right.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            cookie.contains("; Secure; HttpOnly; SameSite=Strict;"),
            "{cookie}"
        );
        let session = cookie.split(';').next().unwrap().to_string();
        let page = send(get(&session)).await.unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        assert!(page.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("default-src 'self'"));
        assert_eq!(
            send(get("session=guessed")).await.unwrap().status(),
            StatusCode::SEE_OTHER
        );

        let logout = Request::post("/logout")
            .header(header::COOKIE, &session)
            .body(Body::empty())
            .unwrap();
        send(logout).await.unwrap();
        assert_eq!(
            send(get(&session)).await.unwrap().status(),
            StatusCode::SEE_OTHER
        );
    }
}

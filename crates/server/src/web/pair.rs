//! A QR code that sets up the phone app: server URL, token and certificate pin.

use super::{host, logged_in};
use crate::{pairing_json, Shared};
use askama::Template;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use qrcode::render::svg;
use serde::Deserialize;

#[derive(Template)]
#[template(path = "pair.html")]
struct PairPage {
    url: String,
    /// The QR code as SVG markup.
    code: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
pub struct Params {
    url: Option<String>,
}

pub async fn page(
    State(server): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    Query(params): Query<Params>,
) -> Response {
    if !logged_in(&server, &headers) {
        return Redirect::to("/login").into_response();
    }
    // The address the browser used is a good guess, unless that was localhost.
    let url = params
        .url
        .unwrap_or_else(|| format!("https://{}", host(&headers, &uri).unwrap_or_default()));
    let code = pairing_json(&url, &server.token, &server.pin).and_then(|json| {
        let svg = qrcode::QrCode::new(json)
            .map_err(|e| anyhow::anyhow!("QR code: {e}"))?
            .render::<svg::Color>()
            .min_dimensions(280, 280)
            .build();
        // The XML declaration before <svg> doesn't belong inside an HTML page.
        Ok(svg[svg.find("<svg").unwrap_or(0)..].to_string())
    });
    let (status, code, error) = match code {
        Ok(code) => (StatusCode::OK, Some(code), None),
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            None,
            Some(format!("{e:#}")),
        ),
    };
    let mut response = super::page(status, PairPage { url, code, error });
    // The code holds the token.
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

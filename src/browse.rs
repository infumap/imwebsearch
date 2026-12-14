// Copyright (C) The Infumap Authors
// SPDX-License-Identifier: MIT
// See LICENSE.txt for the full license text.

//! `POST /browse`: run steps in one tab of the relay browser, for a program that drives a site through it.
//!
//! The steps can evaluate script and send requests from inside the user's browser profile, so unlike `/download`
//! this endpoint needs a bearer token, `browser_relay.browse_token`; without one it is disabled.
//!
//! Request: `{"steps": [...], "timeout_secs": 120}` as `application/json` with `Authorization: Bearer <token>`.
//! `timeout_secs` defaults to `browser_relay.timeout_secs`. Success: 200 with `{"url", "outputs", "responses"}`.
//! Failure: a 4xx or 5xx status and `{"error", "reason", "step", "status"}`; see extension/README.md.

use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Body;
use hyper::header::{ALLOW, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HeaderValue, ORIGIN};
use hyper::{Method, Request, Response, StatusCode};
use log::{info, warn};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::error::InfuError;
use crate::fetch::{self, RenderError};
use crate::protocol;

pub const PATH: &str = "/browse";
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_TIMEOUT_SECS: u64 = 3600;

#[derive(Deserialize)]
struct BrowseRequest {
  steps: Option<Value>,
  timeout_secs: Option<u64>,
}

pub async fn handle_http<B>(req: Request<B>) -> Response<Full<Bytes>>
where
  B: Body,
  B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
  let token = crate::config::file::current().map(|config| config.browser_relay.browse_token.as_str()).unwrap_or("");
  if token.is_empty() {
    return error(
      StatusCode::NOT_FOUND,
      "disabled",
      "The browse endpoint is disabled; set browser_relay.browse_token.",
    );
  }
  let origin_allowed = match req.headers().get(ORIGIN) {
    Some(origin) => origin.to_str().is_ok_and(|origin| protocol::origin_is_allowed(Some(origin))),
    None => true,
  };
  let cross_site = req.headers().get("sec-fetch-site").is_some_and(|value| value == "cross-site");
  if !origin_allowed || cross_site {
    return error(StatusCode::FORBIDDEN, "forbidden", "Cross-site requests are not allowed.");
  }
  if req.method() != Method::POST {
    let mut result = error(StatusCode::METHOD_NOT_ALLOWED, "invalid_request", "Use POST.");
    result.headers_mut().insert(ALLOW, HeaderValue::from_static("POST"));
    return result;
  }
  let offered = req
    .headers()
    .get(AUTHORIZATION)
    .and_then(|value| value.to_str().ok())
    .and_then(|value| value.strip_prefix("Bearer "))
    .unwrap_or("");
  if !constant_time_eq(offered.trim().as_bytes(), token.as_bytes()) {
    return error(StatusCode::UNAUTHORIZED, "unauthorized", "Send browser_relay.browse_token as a bearer token.");
  }
  let json_body = req
    .headers()
    .get(CONTENT_TYPE)
    .and_then(|value| value.to_str().ok())
    .and_then(|value| value.split(';').next())
    .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
  if !json_body {
    return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid_request", "Send the request as application/json.");
  }
  let body = match Limited::new(req.into_body(), MAX_REQUEST_BYTES).collect().await {
    Ok(body) => body.to_bytes(),
    Err(e) if e.is::<LengthLimitError>() => {
      return error(StatusCode::PAYLOAD_TOO_LARGE, "invalid_request", "The request is too large.");
    }
    Err(_) => return error(StatusCode::BAD_REQUEST, "invalid_request", "Could not read the request."),
  };
  let request: BrowseRequest = match serde_json::from_slice(&body) {
    Ok(request) => request,
    Err(e) => return error(StatusCode::BAD_REQUEST, "invalid_request", &format!("Could not parse the request: {e}")),
  };
  let Some(steps) = request.steps else {
    return error(StatusCode::BAD_REQUEST, "invalid_request", "'steps' is required.");
  };
  if let Err(reason) = fetch::check_steps(&steps) {
    return error(StatusCode::BAD_REQUEST, "invalid_request", &reason);
  }
  let budget = match request.timeout_secs {
    Some(secs) if (1..=MAX_TIMEOUT_SECS).contains(&secs) => Duration::from_secs(secs),
    Some(_) => {
      let message = format!("'timeout_secs' must be from 1 to {MAX_TIMEOUT_SECS}.");
      return error(StatusCode::BAD_REQUEST, "invalid_request", &message);
    }
    None => match fetch::relay_timeout() {
      Ok(timeout) => timeout,
      Err(e) => return error(StatusCode::SERVICE_UNAVAILABLE, "unavailable", &e.to_string()),
    },
  };

  // Only the step count is logged: steps may hold queries and form values.
  let count = steps.as_array().map_or(0, Vec::len);
  let started = std::time::Instant::now();
  let fetch_id = fetch::next_fetch_id();
  let result = fetch::browse_in_relay(&steps, Instant::now() + budget).await;
  let ms = started.elapsed().as_millis();
  match result {
    Ok(browsed) => {
      info!(
        "[fetch {fetch_id}] Browsed {count} steps ({} outputs, {} responses, {ms} ms)",
        browsed.outputs.len(),
        browsed.responses.len()
      );
      let body = json!({
        "url": browsed.url.as_ref().map(|url| url.as_str()),
        "outputs": browsed.outputs,
        "responses": browsed.responses,
      });
      respond(StatusCode::OK, &body)
    }
    Err(failure) => {
      let (status, reason, upstream) = match &failure.error {
        RenderError::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable", None),
        RenderError::Timeout(_) => (StatusCode::GATEWAY_TIMEOUT, "timeout", None),
        RenderError::Challenge => (StatusCode::SERVICE_UNAVAILABLE, "challenge", None),
        RenderError::Other(error) => (StatusCode::BAD_GATEWAY, "failed", error.http_status()),
      };
      let message = InfuError::from(failure.error).to_string();
      let step = failure.step.map_or(String::new(), |step| format!(" at step {step}"));
      warn!("[fetch {fetch_id}] Browse of {count} steps failed{step} ({ms} ms): {message}");
      let mut body = json!({ "error": message, "reason": reason });
      if let Some(step) = failure.step {
        body["step"] = json!(step);
      }
      if let Some(upstream) = upstream {
        body["status"] = json!(upstream);
      }
      respond(status, &body)
    }
  }
}

fn error(status: StatusCode, reason: &str, message: &str) -> Response<Full<Bytes>> {
  respond(status, &json!({ "error": message, "reason": reason }))
}

fn respond(status: StatusCode, body: &Value) -> Response<Full<Bytes>> {
  Response::builder()
    .status(status)
    .header(CONTENT_TYPE, "application/json")
    .header(CACHE_CONTROL, "no-store")
    .body(Full::new(Bytes::from(body.to_string())))
    .expect("Static response parts are valid")
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
  left.len() == right.len() && left.iter().zip(right).fold(0, |acc, (a, b)| acc | (a ^ b)) == 0
}

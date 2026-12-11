// Copyright (C) The Infumap Authors
// SPDX-License-Identifier: MIT
// See LICENSE.txt for the full license text.

//! `POST /download`: a page's whole text or original PDF, for a program that stores documents.
//!
//! A plain endpoint, not an MCP tool: the caller decides when to download and stores the result, so the document
//! never has to pass through a model, and a fixed request and response need none of MCP's sessions or tool lists.
//! Fetching is shared with `web_fetch`, including its page cache, so downloading a page a model has just read
//! doesn't fetch it again.
//!
//! Request: `{"url": "https://…"}` with `Content-Type: application/json` and optional `"format": "pdf"`.
//! Success: 200 with the text (Markdown for HTML and PDF) or original PDF as the body, its type in `Content-Type`,
//! and the URL after redirects in `X-Final-Url`. Failure: a 4xx or 5xx status and `{"error": "…"}`.

use bytes::Bytes;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Body;
use hyper::header::{ALLOW, CACHE_CONTROL, CONTENT_TYPE, HeaderValue, ORIGIN};
use hyper::{Method, Request, Response, StatusCode};
use log::{info, warn};
use serde::Deserialize;
use serde_json::json;

use crate::fetch::{self, FetchedPage};
use crate::protocol;

pub const PATH: &str = "/download";
pub const FINAL_URL_HEADER: &str = "x-final-url";
const MAX_REQUEST_BYTES: usize = 16 * 1024;

#[derive(Deserialize)]
struct DownloadRequest {
  url: Option<String>,
  format: Option<DownloadFormat>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum DownloadFormat {
  Pdf,
}

pub async fn handle_http<B>(req: Request<B>) -> Response<Full<Bytes>>
where
  B: Body,
  B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
  // As for the browser routes: another website must not make this server fetch for it. Requiring JSON also means
  // a cross-site form can't send a request without a preflight.
  let origin_allowed = match req.headers().get(ORIGIN) {
    Some(origin) => origin.to_str().is_ok_and(|origin| protocol::origin_is_allowed(Some(origin))),
    None => true,
  };
  let cross_site = req.headers().get("sec-fetch-site").is_some_and(|value| value == "cross-site");
  if !origin_allowed || cross_site {
    return error(StatusCode::FORBIDDEN, "Cross-site requests are not allowed.");
  }
  if req.method() != Method::POST {
    let mut result = error(StatusCode::METHOD_NOT_ALLOWED, "Use POST.");
    result.headers_mut().insert(ALLOW, HeaderValue::from_static("POST"));
    return result;
  }
  let json_body = req
    .headers()
    .get(CONTENT_TYPE)
    .and_then(|value| value.to_str().ok())
    .and_then(|value| value.split(';').next())
    .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
  if !json_body {
    return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Send the request as application/json.");
  }
  let body = match Limited::new(req.into_body(), MAX_REQUEST_BYTES).collect().await {
    Ok(body) => body.to_bytes(),
    Err(e) if e.is::<LengthLimitError>() => return error(StatusCode::PAYLOAD_TOO_LARGE, "The request is too large."),
    Err(_) => return error(StatusCode::BAD_REQUEST, "Could not read the request."),
  };
  let request: DownloadRequest = match serde_json::from_slice(&body) {
    Ok(request) => request,
    Err(e) => return error(StatusCode::BAD_REQUEST, &format!("Could not parse the request: {e}")),
  };
  let url = request.url.unwrap_or_default();
  if url.trim().is_empty() {
    return error(StatusCode::BAD_REQUEST, "'url' is required.");
  }

  let started = std::time::Instant::now();
  let fetch_id = fetch::next_fetch_id();
  let fetched = match request.format {
    Some(DownloadFormat::Pdf) => fetch::fetch_pdf(&url).await.and_then(|pdf| {
      let detail = format!("PDF via {}, {} bytes", pdf.transport, pdf.bytes.len());
      let response = download_response(pdf.final_url.as_str(), HeaderValue::from_static("application/pdf"), pdf.bytes)?;
      Ok((response, detail))
    }),
    None => fetch::fetch_url(&url, fetch_id).await.and_then(|(page, cached)| {
      let response = document(&page)?;
      let transport = if cached { "page cache" } else { page.transport };
      let detail = format!("{} via {transport}, {} chars", page.via, page.text.chars().count());
      Ok((response, detail))
    }),
  };
  let ms = started.elapsed().as_millis();
  match fetched {
    Ok((response, detail)) => {
      info!("[fetch {fetch_id}] Downloaded {} ({detail}, {ms} ms)", url.trim());
      response
    }
    Err(e) => {
      warn!("[fetch {fetch_id}] Download failed {} ({ms} ms): {e}", url.trim());
      error(StatusCode::BAD_GATEWAY, &e.to_string())
    }
  }
}

/// The response for a fetched page. An empty page is an error: a caller storing documents has nothing to store.
fn document(page: &FetchedPage) -> Result<Response<Full<Bytes>>, &'static str> {
  if page.text.trim().is_empty() {
    return Err("The page has no text.");
  }
  let content_type = HeaderValue::from_str(&format!("{}; charset=utf-8", fetch::text_mime_type(page)))
    .map_err(|_| "The page's content type can't be sent.")?;
  download_response(&page.final_url, content_type, Bytes::from(page.text.clone()))
}

fn download_response(
  final_url: &str,
  content_type: HeaderValue,
  bytes: Bytes,
) -> Result<Response<Full<Bytes>>, &'static str> {
  // A parsed URL serializes as ASCII (punycode, percent-encoding), so it is a valid header value.
  let final_url = HeaderValue::from_str(final_url).map_err(|_| "The page's final URL can't be sent.")?;
  Ok(
    Response::builder()
      .status(StatusCode::OK)
      .header(CONTENT_TYPE, content_type)
      .header(FINAL_URL_HEADER, final_url)
      .header(CACHE_CONTROL, "no-store")
      .body(Full::new(bytes))
      .expect("Static response parts are valid"),
  )
}

fn error(status: StatusCode, message: &str) -> Response<Full<Bytes>> {
  Response::builder()
    .status(status)
    .header(CONTENT_TYPE, "application/json")
    .header(CACHE_CONTROL, "no-store")
    .body(Full::new(Bytes::from(json!({ "error": message }).to_string())))
    .expect("Static response parts are valid")
}

#[cfg(test)]
mod tests {
  use super::*;

  fn page(content_type: &str, via: &'static str, text: &str) -> FetchedPage {
    FetchedPage {
      url: "https://example.com/news/1".to_owned(),
      final_url: "https://www.example.com/news/1".to_owned(),
      content_type: content_type.to_owned(),
      text: text.to_owned(),
      via,
      transport: "http",
    }
  }

  async fn body(response: Response<Full<Bytes>>) -> String {
    String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
  }

  fn request(method: Method, content_type: Option<&str>, body: &str) -> Request<Full<Bytes>> {
    let mut builder = Request::builder().method(method).uri(PATH);
    if let Some(content_type) = content_type {
      builder = builder.header(CONTENT_TYPE, content_type);
    }
    builder.body(Full::new(Bytes::from(body.to_owned()))).unwrap()
  }

  #[tokio::test]
  async fn returns_the_whole_text_with_its_type_and_final_url() {
    let text = "# Acme ships X\n\n".to_owned() + &"word ".repeat(20_000);
    let response = document(&page("text/html; charset=utf-8", "html", &text)).unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[CONTENT_TYPE], "text/markdown; charset=utf-8");
    assert_eq!(response.headers()[FINAL_URL_HEADER], "https://www.example.com/news/1");
    assert_eq!(body(response).await, text);
  }

  #[test]
  fn text_documents_keep_their_type() {
    let content_type = |served, via| document(&page(served, via, "x")).unwrap().headers()[CONTENT_TYPE].clone();
    assert_eq!(content_type("application/pdf", "pdf"), "text/markdown; charset=utf-8");
    assert_eq!(content_type("text/markdown", "text"), "text/markdown; charset=utf-8");
    assert_eq!(content_type("Application/JSON; charset=utf-8", "text"), "application/json; charset=utf-8");
    assert_eq!(content_type("", "text"), "text/plain; charset=utf-8");
  }

  #[test]
  fn an_empty_page_is_an_error() {
    assert!(document(&page("text/html", "html", " \n ")).is_err());
  }

  #[tokio::test]
  async fn rejects_bad_requests() {
    let status = |response: Response<Full<Bytes>>| response.status();
    assert_eq!(status(handle_http(request(Method::GET, None, "")).await), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
      status(handle_http(request(Method::POST, Some("text/plain"), r#"{"url":"https://example.com/"}"#)).await),
      StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(
      status(handle_http(request(Method::POST, Some("application/json"), "{")).await),
      StatusCode::BAD_REQUEST
    );
    let missing = handle_http(request(Method::POST, Some("application/json"), "{}")).await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    assert!(body(missing).await.contains("'url' is required"));
  }

  #[tokio::test]
  async fn rejects_cross_site_requests() {
    let mut req = request(Method::POST, Some("application/json"), r#"{"url":"https://example.com/"}"#);
    req.headers_mut().insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
    assert_eq!(handle_http(req).await.status(), StatusCode::FORBIDDEN);
    let mut req = request(Method::POST, Some("application/json"), r#"{"url":"https://example.com/"}"#);
    req.headers_mut().insert(ORIGIN, HeaderValue::from_static("https://evil.example"));
    assert_eq!(handle_http(req).await.status(), StatusCode::FORBIDDEN);
  }
}

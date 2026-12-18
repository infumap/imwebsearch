// Copyright (C) The Infumap Authors
// SPDX-License-Identifier: MIT
// See LICENSE.txt for the full license text.

mod bootstrap;
mod browse;
mod browser;
mod cache;
mod config;
mod http;
mod isolation;
mod markdown;
pub mod pages;
mod pdf;
mod policy;
mod proxy;
mod relay;
mod supervision;
mod wikipedia;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use log::{error, warn};
use reqwest::Url;
use serde::Serialize;
use tokio::time::{Instant, timeout_at};

use crate::error::InfuResult;
pub(crate) use browse::{browse_in_relay, check_steps};
use browser::BrowserRenderer;
use config::FetchConfig;
use http::{DocumentKind, DownloadedDocument, HttpDownloader, is_pdf};
use policy::{assert_public_destination, hosts_differ, normalize_url_scheme};
use relay::RenderMode;
pub(crate) use relay::{BrowseFailure, RenderError};

pub const DEFAULT_MAX_CHARS: usize = 8_000;
pub const MAX_CHARS_CAP: usize = 100_000;

pub fn run_browser_helper() -> Option<i32> {
  isolation::run_browser_helper()
}

pub async fn setup_browser(update: bool) -> InfuResult<std::path::PathBuf> {
  bootstrap::command(update).await
}

static FETCH_STATE: OnceLock<Result<FetchState, String>> = OnceLock::new();
static NEXT_FETCH_ID: AtomicU64 = AtomicU64::new(1);

struct FetchState {
  config: FetchConfig,
  http: HttpDownloader,
  browser: BrowserRenderer,
  relay: Arc<relay::Relay>,
  pdf: Arc<pdf::PdfService>,
}

enum FetchedDocument {
  Downloaded(DownloadedDocument),
  CachedPdf { final_url: Url, bytes: Bytes, markdown: String },
}

impl FetchState {
  fn from_file() -> Result<Self, String> {
    let config = FetchConfig::from_file()?;
    Ok(Self {
      http: HttpDownloader::new(config.clone()),
      browser: BrowserRenderer::new(config.clone()),
      relay: Arc::new(relay::Relay::new(&config)),
      pdf: Arc::new(pdf::PdfService::new(config.clone())),
      config,
    })
  }

  fn deadline(&self) -> Instant {
    // A connected relay browser renders every page, and its user may have to
    // complete a challenge first, so it has its own budget.
    let budget =
      if self.relay.connected() { self.config.timeout.max(self.relay.timeout()) } else { self.config.timeout };
    Instant::now() + budget
  }

  async fn fetch(&self, requested: Url) -> InfuResult<FetchedPage> {
    let deadline = self.deadline();
    timeout_at(deadline, async {
      assert_public_destination(&requested).await?;
      let _source_lock = self.lock_pdf_source(&requested, deadline).await;
      let mut document = match self.download_document(&requested, deadline, RenderMode::Page).await? {
        FetchedDocument::Downloaded(document) => document,
        FetchedDocument::CachedPdf { final_url, markdown, .. } => {
          return Ok(FetchedPage {
            url: requested.to_string(),
            final_url: final_url.to_string(),
            content_type: "application/pdf".to_owned(),
            text: markdown,
            via: "pdf",
            transport: "pdf cache",
          });
        }
      };
      let native_text = if document.kind() == DocumentKind::Pdf {
        let source = cache::Source {
          url: requested.to_string(),
          final_url: document.final_url.to_string(),
          validators: document.validators.clone(),
          content_hash: String::new(),
          checked_at: 0,
        };
        Some(self.pdf.extract(Bytes::from(std::mem::take(&mut document.body)), source, deadline).await?.markdown)
      } else {
        None
      };
      // Parsing a bounded but large DOM must not block the async search server
      // or prevent its overall fetch deadline from being observed.
      tokio::task::spawn_blocking(move || Self::finish(&requested, document, native_text))
        .await
        .map_err(|error| format!("Document extraction worker failed: {error}"))?
    })
    .await
    .map_err(|_| "Web fetch exceeded its overall deadline.")?
  }

  async fn lock_pdf_source(&self, requested: &Url, deadline: Instant) -> Option<cache::FileLock> {
    self.pdf.cache.lock("url", &cache::digest(requested.as_str().as_bytes()), deadline).await.unwrap_or(None)
  }

  async fn download_document(
    &self,
    requested: &Url,
    deadline: Instant,
    mode: RenderMode,
  ) -> InfuResult<FetchedDocument> {
    let mut revalidated = None;
    if let Some(cached) = self.pdf.cache.lookup(requested.as_str()).await.unwrap_or(None) {
      let final_url = Url::parse(&cached.source.final_url).map_err(|_| "Invalid cached PDF destination.")?;
      assert_public_destination(&final_url).await?;
      let unchanged = if cached.fresh {
        true
      } else {
        match self.http.download_conditional(&final_url, &cached.source.validators).await {
          Ok(http::DownloadOutcome::Unmodified) => true,
          Ok(http::DownloadOutcome::Document(document)) => {
            revalidated = Some(document);
            false
          }
          Err(_) => false, // A fresh browser context may be required by the site.
        }
      };
      if unchanged {
        if !cached.fresh {
          let _ =
            self.pdf.cache.publish(&cached.source.content_hash, cached.bytes.clone(), &cached.text, deadline).await;
          let _ = self.pdf.cache.remember(cached.source, deadline).await;
        }
        return Ok(FetchedDocument::CachedPdf { final_url, bytes: cached.bytes, markdown: cached.text.markdown });
      }
    }
    // Suffixes and a previously validated PDF are routing hints only.
    let direct = http::is_direct_text_url(requested);
    let document = if let Some(document) = revalidated {
      document
    } else if direct {
      self.http.download(requested).await?
    } else {
      return self.render(requested, deadline, mode).await.map(FetchedDocument::Downloaded);
    };
    let document =
      if document.kind() == DocumentKind::Html { self.render(requested, deadline, mode).await? } else { document };
    Ok(FetchedDocument::Downloaded(document))
  }

  /// Render in the relay browser when connected, otherwise in the owned headless browser.
  async fn render(&self, requested: &Url, deadline: Instant, mode: RenderMode) -> InfuResult<DownloadedDocument> {
    if !self.relay.connected() {
      return self.browser.render(requested, deadline).await;
    }
    self.relay.render(requested, deadline, mode).await.map_err(Into::into)
  }

  /// The whole extracted text; `pages::chunk` slices it for the response.
  fn finish(requested: &Url, document: DownloadedDocument, native_text: Option<String>) -> InfuResult<FetchedPage> {
    let (text, via) = if let Some(text) = native_text {
      (text, "pdf")
    } else {
      match document.kind() {
        DocumentKind::Pdf => return Err("Missing verified native PDF text.".into()),
        DocumentKind::Html => (markdown::html_to_markdown(&String::from_utf8_lossy(&document.body))?, "html"),
        DocumentKind::Text => (String::from_utf8_lossy(&document.body).trim().to_string(), "text"),
        DocumentKind::Unsupported => {
          return Err("Unsupported web document type; expected HTML, text, JSON or PDF.".into());
        }
      }
    };
    Ok(FetchedPage {
      url: requested.to_string(),
      final_url: document.final_url.to_string(),
      content_type: document.content_type,
      text,
      via,
      transport: document.transport,
    })
  }
}

/// Prepare fetch configuration once, independently of search providers. No browser is launched here.
pub fn initialize() -> InfuResult<()> {
  state().map(|_| ())
}

/// Read local configuration/last-observed state only: no network or browser probes.
pub fn readiness() -> serde_json::Value {
  match FETCH_STATE.get() {
    Some(Ok(state)) => serde_json::json!({
      "browser": state.browser.status(),
      "pdf": { "service": state.pdf.status(), "policy": "native_only", "policy_version": pdf::POLICY_VERSION,
        "ocr_allowed": false, "cache_enabled": state.config.cache_dir.is_some(),
        "refresh_requested": state.config.pdf_refresh, "cache_ttl_secs": state.config.cache_ttl.as_secs(),
        "cache_artifact_budget_bytes": config::PDF_CACHE_MAX_BYTES },
      "timeout_secs": state.config.timeout.as_secs(),
      "max_document_bytes": config::MAX_DOCUMENT_BYTES,
      "max_rendered_bytes": config::MAX_RENDERED_BYTES,
      "max_pdf_bytes": config::MAX_PDF_BYTES,
      "max_pdf_response_bytes": config::MAX_PDF_RESPONSE_BYTES,
      "html_dumps_enabled": state.config.html_dump_dir.is_some(),
      "browser_relay": state.relay.status(),
    }),
    _ => serde_json::json!({ "available": false, "reason": "not_initialized" }),
  }
}

/// Register a relay browser: a WebSocket upgrade on `/browser-relay`.
pub fn accept_relay<B>(req: hyper::Request<B>) -> hyper::Response<http_body_util::Full<bytes::Bytes>> {
  match state() {
    Ok(state) => state.relay.accept(req),
    Err(_) => hyper::Response::builder()
      .status(hyper::StatusCode::SERVICE_UNAVAILABLE)
      .body(http_body_util::Full::new(bytes::Bytes::from_static(b"Web fetch is unavailable.")))
      .expect("Static response is valid"),
  }
}

/// Whether a relay browser may connect, for search plugins to know up front.
pub fn relay_configured() -> bool {
  FETCH_STATE.get().is_some_and(|state| state.as_ref().is_ok_and(|state| state.relay.enabled()))
}

/// The configured time allowed for a relay job, used as the default budget of a browse request.
pub fn relay_timeout() -> InfuResult<std::time::Duration> {
  Ok(state()?.relay.timeout())
}

/// Render an http or https page in the relay browser for a search plugin, never
/// in the owned headless browser. Search engine pages are allowed. Returns the final URL and the captured HTML:
/// the page's DOM with links made absolute and consent banners removed.
pub(crate) async fn render_in_relay(requested: &Url, deadline: Instant) -> Result<(Url, String), RenderError> {
  let Some(Ok(state)) = FETCH_STATE.get() else { return Err(RenderError::Unavailable) };
  if !state.relay.connected() {
    return Err(RenderError::Unavailable);
  }
  policy::assert_public_address(requested).await?;
  let document = state.relay.render(requested, deadline, RenderMode::SearchEngine).await?;
  if document.kind() != DocumentKind::Html {
    return Err("The rendered page is not an HTML document.".into());
  }
  let html = String::from_utf8(document.body).map_err(|_| "The rendered page is not valid UTF-8.")?;
  Ok((document.final_url, html))
}

pub async fn shutdown() {
  if let Some(Ok(state)) = FETCH_STATE.get() {
    state.relay.shutdown();
    state.browser.shutdown().await;
    state.pdf.shutdown().await;
  }
}

fn state() -> InfuResult<&'static FetchState> {
  FETCH_STATE.get_or_init(FetchState::from_file).as_ref().map_err(|error| error.clone().into())
}

/// A page's whole extracted text, as cached; responses are chunks of it.
#[derive(Clone, Debug, Serialize)]
pub struct FetchedPage {
  pub url: String,
  pub final_url: String,
  pub content_type: String,
  pub text: String,
  /// How the text was read, for the server log: `html`, `text` or `pdf`.
  /// Not part of the model-facing response.
  pub via: &'static str,
  /// What retrieved it, for the server log: `http`, `headless`, `relay`,
  /// `pdf cache` or `wikipedia api`.
  pub transport: &'static str,
}

/// Explicit model-facing fields. `truncated` means more text follows this
/// chunk, at `nextOffset`; `outline` comes with the first chunk of such a page.
#[derive(Serialize)]
struct CompactFetchedPage<'a> {
  url: &'a str,
  #[serde(rename = "finalUrl")]
  final_url: &'a str,
  #[serde(rename = "hostChanged", skip_serializing_if = "is_false")]
  host_changed: bool,
  truncated: bool,
  #[serde(skip_serializing_if = "is_zero")]
  offset: usize,
  #[serde(rename = "totalChars")]
  total_chars: usize,
  #[serde(rename = "nextOffset", skip_serializing_if = "Option::is_none")]
  next_offset: Option<usize>,
  #[serde(skip_serializing_if = "Option::is_none")]
  outline: Option<&'a [pages::Heading]>,
  text: &'a str,
}

/// The response for one chunk of a page.
pub fn page_chunk_json(page: &FetchedPage, chunk: &pages::Chunk) -> InfuResult<String> {
  serde_json::to_string(&CompactFetchedPage {
    url: &page.url,
    final_url: &page.final_url,
    host_changed: hosts_differ(&page.url, &page.final_url),
    truncated: chunk.next_offset.is_some(),
    offset: chunk.offset,
    total_chars: chunk.total_chars,
    next_offset: chunk.next_offset,
    outline: chunk.outline.as_deref(),
    text: &chunk.text,
  })
  .map_err(|error| format!("Could not serialize fetched page: {error}").into())
}

/// The MIME type of a page's text: HTML and PDF are converted to Markdown, and other text keeps the type it was
/// served with.
pub fn text_mime_type(page: &FetchedPage) -> String {
  if page.via != "text" {
    return "text/markdown".to_owned();
  }
  match page.content_type.split(';').next().map(|mime| mime.trim().to_ascii_lowercase()) {
    Some(mime) if !mime.is_empty() => mime,
    _ => "text/plain".to_owned(),
  }
}

/// Process-local number tagging one fetch's log lines, like `[search N]`.
pub fn next_fetch_id() -> u64 {
  NEXT_FETCH_ID.fetch_add(1, Ordering::Relaxed)
}

pub struct FetchedPdf {
  pub final_url: Url,
  pub bytes: Bytes,
  pub transport: &'static str,
}

/// Return the original PDF from the fetch paths without invoking the text extractor.
pub async fn fetch_pdf(url: &str) -> InfuResult<FetchedPdf> {
  let requested = normalize_url_scheme(url.trim())?;
  let state = state()?;
  let deadline = state.deadline();
  timeout_at(deadline, async {
    assert_public_destination(&requested).await?;
    let _source_lock = state.lock_pdf_source(&requested, deadline).await;
    let (final_url, bytes, transport) = match state.download_document(&requested, deadline, RenderMode::RawPdf).await? {
      FetchedDocument::Downloaded(document) => (document.final_url, Bytes::from(document.body), document.transport),
      FetchedDocument::CachedPdf { final_url, bytes, .. } => (final_url, bytes, "pdf cache"),
    };
    if !is_pdf(&bytes) {
      return Err("The URL did not return a PDF.".into());
    }
    Ok(FetchedPdf { final_url, bytes, transport })
  })
  .await
  .map_err(|_| "Web fetch exceeded its overall deadline.")?
}

/// Fetch a page's whole text, or reuse it if fetched in the last ten minutes,
/// so reading a long page in chunks renders it once. Returns whether the
/// page came from the cache.
pub async fn fetch_url(url: &str, fetch_id: u64) -> InfuResult<(Arc<FetchedPage>, bool)> {
  let url = normalize_url_scheme(url.trim())?;
  if let Some(page) = pages::cached(url.as_str()) {
    return Ok((page, true));
  }
  let page = Arc::new(fetch_uncached(&url, fetch_id).await?);
  pages::remember(url.to_string(), page.clone());
  Ok((page, false))
}

async fn fetch_uncached(url: &Url, fetch_id: u64) -> InfuResult<FetchedPage> {
  if let Some(article) = wikipedia::article(url) {
    match wikipedia::fetch(&article, url).await {
      Ok(Some(page)) => return Ok(page),
      Ok(None) => {}
      Err(wikipedia::ExtractError::Rejected(error)) => error!(
        "[fetch {fetch_id}] Wikipedia API rejected this server ({error}); fetching the page instead. Every \
         Wikipedia fetch will take this slower path until the request is fixed."
      ),
      Err(wikipedia::ExtractError::Failed(error)) => {
        warn!("[fetch {fetch_id}] Wikipedia extract failed; fetching the page: {error}")
      }
    }
  }
  state()?.fetch(url.clone()).await
}

fn is_zero(value: &usize) -> bool {
  *value == 0
}

fn is_false(value: &bool) -> bool {
  !*value
}

#[cfg(test)]
pub(crate) fn init_blocked_fetch_test() {
  // Fetch state reads the server config before it can check the destination.
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("config.toml");
  std::fs::write(&path, "").unwrap();
  crate::config::file::initialize(Some(&path)).unwrap();
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn blocks_loopback_fetch() {
    init_blocked_fetch_test();
    let err = fetch_url("http://127.0.0.1/", 0).await.unwrap_err();
    assert!(err.to_string().contains("Blocked"), "{}", err);
  }

  #[tokio::test]
  async fn blocks_localhost_by_name() {
    init_blocked_fetch_test();
    let err = fetch_url("http://localhost/", 0).await.unwrap_err();
    assert!(err.to_string().contains("Blocked"), "{}", err);
  }

  #[tokio::test]
  async fn blocks_link_local_metadata_host() {
    init_blocked_fetch_test();
    let err = fetch_url("http://169.254.169.254/", 0).await.unwrap_err();
    assert!(err.to_string().contains("Blocked"), "{}", err);
  }
}

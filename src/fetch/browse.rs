// Copyright (C) The Infumap Authors
// SPDX-License-Identifier: MIT
// See LICENSE.txt for the full license text.

//! Browse jobs: a list of steps the relay extension runs in order in one tab,
//! such as navigating, clicking, capturing the page's network responses,
//! fetching from inside the page and evaluating script. Only callers trusted
//! with the relay browser reach this: search plugins and the `/browse`
//! endpoint, which is bound like the server's other endpoints. The actions are described in `extension/README.md`.

use reqwest::Url;
use serde_json::Value;
use tokio::time::Instant;

use super::policy::assert_public_address;
use super::relay::{BrowseFailure, Browsed, RenderError};

const MAX_STEPS: usize = 100;
const MAX_MS: u64 = 3_600_000;

#[derive(Clone, Copy)]
enum Kind {
  Text,
  Flag,
  /// An integer within inclusive bounds.
  Count(u64, u64),
  /// An object of string values, such as request headers.
  Strings,
}

/// The fields an action accepts, and whether each is required.
fn fields(action: &str) -> Option<&'static [(&'static str, Kind, bool)]> {
  use Kind::*;
  Some(match action {
    "goto" => &[("url", Text, true)],
    "wait" => &[
      ("selector", Text, false),
      ("text", Text, false),
      ("url", Text, false),
      ("response", Text, false),
      ("timeout_ms", Count(0, MAX_MS), false),
    ],
    "click" => &[
      ("selector", Text, false),
      ("text", Text, false),
      ("index", Count(0, 10_000), false),
      ("navigate", Flag, false),
      ("trusted", Flag, false),
    ],
    "fill" => &[("selector", Text, true), ("value", Text, true)],
    "scroll" => &[
      ("selector", Text, false),
      ("text", Text, false),
      ("times", Count(1, 100), false),
      ("pause_ms", Count(0, MAX_MS), false),
    ],
    "sleep" => &[("ms", Count(0, MAX_MS), true)],
    "capture" => &[("pattern", Text, true)],
    "fetch" => &[
      ("url", Text, true),
      ("method", Text, false),
      ("headers", Strings, false),
      ("body", Text, false),
      ("binary", Flag, false),
    ],
    "snapshot" => &[("format", Text, false)],
    "eval" => &[("expression", Text, true)],
    _ => return None,
  })
}

/// Check the steps' shape. Returns the absolute URLs they navigate to or fetch,
/// whose destinations the caller must still check.
pub(crate) fn check_steps(steps: &Value) -> Result<Vec<Url>, String> {
  let steps = steps.as_array().ok_or("'steps' must be an array.")?;
  if steps.is_empty() || steps.len() > MAX_STEPS {
    return Err(format!("'steps' must hold 1 to {MAX_STEPS} steps."));
  }
  let mut urls = Vec::new();
  for (index, step) in steps.iter().enumerate() {
    check_step(step, &mut urls).map_err(|reason| format!("Step {index}: {reason}"))?;
  }
  Ok(urls)
}

fn check_step(step: &Value, urls: &mut Vec<Url>) -> Result<(), String> {
  let step = step.as_object().ok_or("must be an object.")?;
  let action = step.get("action").and_then(Value::as_str).ok_or("'action' must be a string.")?;
  let allowed = fields(action).ok_or_else(|| format!("unknown action {action:?}."))?;
  for (name, value) in step {
    if name == "action" {
      continue;
    }
    let (_, kind, _) =
      allowed.iter().find(|(field, ..)| field == name).ok_or_else(|| format!("{action} has no field {name:?}."))?;
    let valid = match *kind {
      Kind::Text => value.is_string(),
      Kind::Flag => value.is_boolean(),
      Kind::Count(min, max) => value.as_u64().is_some_and(|count| (min..=max).contains(&count)),
      Kind::Strings => value.as_object().is_some_and(|object| object.values().all(Value::is_string)),
    };
    if !valid {
      let expected = match *kind {
        Kind::Text => "a string".to_owned(),
        Kind::Flag => "true or false".to_owned(),
        Kind::Count(min, max) => format!("an integer from {min} to {max}"),
        Kind::Strings => "an object of strings".to_owned(),
      };
      return Err(format!("{action}.{name} must be {expected}."));
    }
  }
  for (name, _, required) in allowed {
    if *required && !step.contains_key(*name) {
      return Err(format!("{action} needs {name:?}."));
    }
  }
  let text = |name: &str| step.get(name).and_then(Value::as_str);
  let any = |names: &[&str]| names.iter().any(|name| step.contains_key(*name));
  match action {
    "goto" => urls.push(http_url(text("url").unwrap_or_default())?),
    "fetch" => {
      // A relative URL resolves against the page, whose own address was checked.
      let url = text("url").unwrap_or_default();
      if Url::parse(url).is_ok() {
        urls.push(http_url(url)?);
      } else if Url::parse("https://relative.invalid/").and_then(|base| base.join(url)).is_err() {
        return Err("fetch.url is not a valid URL.".to_owned());
      }
      if let Some(method) = text("method")
        && (method.is_empty() || !method.bytes().all(|byte| byte.is_ascii_alphabetic()))
      {
        return Err("fetch.method must be an HTTP method such as GET or POST.".to_owned());
      }
    }
    "wait" if !any(&["selector", "text", "url", "response"]) => {
      return Err("wait needs selector, text, url or response.".to_owned());
    }
    "click" if !any(&["selector", "text"]) => return Err("click needs selector or text.".to_owned()),
    "snapshot" if !matches!(text("format"), None | Some("html" | "text")) => {
      return Err("snapshot.format must be \"html\" or \"text\".".to_owned());
    }
    _ => {}
  }
  Ok(())
}

fn http_url(value: &str) -> Result<Url, String> {
  Url::parse(value)
    .ok()
    .filter(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
    .ok_or_else(|| format!("{value:?} is not an absolute http or https URL."))
}

/// Run browse steps in the relay browser, never in the owned headless browser.
/// Search engine pages are allowed, as for plugin renders.
pub(crate) async fn browse_in_relay(steps: &Value, deadline: Instant) -> Result<Browsed, BrowseFailure> {
  let Some(Ok(state)) = super::FETCH_STATE.get() else { return Err(RenderError::Unavailable.into()) };
  if !state.relay.connected() {
    return Err(RenderError::Unavailable.into());
  }
  for url in check_steps(steps).map_err(|reason| BrowseFailure::from(reason.as_str()))? {
    assert_public_address(&url).await?;
  }
  state.relay.browse(steps, deadline).await
}

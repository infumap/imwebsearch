# Browser relay extension

A Chrome/Chromium extension (MV3, Chrome 116 or newer) that registers a desktop
browser with imwebsearch. While it is connected, imwebsearch renders every page
in this browser instead of its own headless browser. Bot protection such as
Cloudflare often challenges headless browsers; here the user can complete any
challenge that does not clear on its own. When no browser is connected,
fetches use the headless browser as before.

## Setup

1. Choose a secret of at least 32 characters, for example `openssl rand -hex 32`, and put
   it in the server's `config.toml`:

   ```toml
   [browser_relay]
   token = "<secret>"
   ```

   Restart the server. It logs the relay endpoint, `ws://<host>:<port>/browser-relay`.
2. Use a **dedicated browser profile** that is not signed in to anything.
   Relayed pages load with that profile's cookies, and what they return reaches
   the model. Clearance cookies such as `cf_clearance` build up in the profile, so
   fewer challenges appear over time.
3. Open `chrome://extensions`, enable Developer mode, choose **Load unpacked** and
   select this directory.
4. Open the extension's popup. Enter the server URL and token, tick **Connect**
   and save. The status changes to `connected`, and the server's status page shows
   `Browser relay: Connected`.

Upgrade the server and extension together: relay protocol version 3 requires
extension version 0.3.0 or newer. After updating, reload the extension at
`chrome://extensions`. The extension attaches the `debugger` only to temporary
tabs fetching likely or detected PDFs, so it can capture response bytes before
Chrome's viewer or download handler consumes them, and to browse jobs that
capture responses, evaluate script or click with `trusted`. Ordinary page
fetches do not attach it. Chrome shows a debugging notification while it is
attached. Opening DevTools in an attached tab interrupts the job.

The server binds `127.0.0.1` by default. For a browser on another machine, bind
the server to a private interface such as a WireGuard address and use that URL.
The token and pages travel over unencrypted `ws://`, so do not expose the port publicly.

## Behaviour

- While a browser is connected, every page that needs a browser is rendered
  there, and there is no headless fallback if it fails. URLs ending in a text
  suffix (`.txt`, `.json`, `.md`, `.markdown`, `.csv`, `.xml`) are still downloaded
  directly first, as without the relay. PDFs use the connected browser's cookies
  and completed verification challenges. Their original response bytes are sent
  to the server in bounded chunks, then processed by its native PDF extraction
  service and cache. PDF extraction requires `fetch.gpu_tools_url`.
- URLs whose path ends in `.pdf` (case-insensitive, including encoded filenames,
  with any query or fragment) enable PDF capture before navigating. If such a URL
  returns HTML, including a verification page, it renders normally with the
  debugger attached and does not require a second request. Other URLs start
  without the debugger. If response headers identify a PDF or octet-stream
  document, the extension stops that navigation, attaches the debugger, and
  retries the effective URL in the same tab with the same cookies and deadline.
  This extra request can break single-use URLs and can waste part or all of the
  first PDF download; the header observer cannot pause that response.
- Each relayed page opens as a new active tab in the browser's last focused
  window, and that window is brought to the front. The relay expects you to watch
  it. The extension waits for the text to settle, then captures it with the same
  script the headless browser uses (`capture.js`). It then closes the tab and
  returns you to the tab you were on.
- If the relay sees a challenge on two consecutive checks, it brings the tab and
  window to the front again and shows a notification. This typically takes about
  three seconds on a stable page with visible text. Complete verification in the tab
  to continue. **Click the notification to stop that fetch or browse job** and
  close its tab. Dismissing the notification leaves the job running.
- While a browser is connected, the larger of `browser_relay.timeout_secs` (default
  55) and `fetch.timeout_secs` bounds each fetch. Keep it below the MCP client's
  timeout (Infumap defaults to 60).
  If time runs out during a challenge, the tab stays open and the model is told to
  retry after the user completes it. Closing a relayed tab ends its fetch at once
  with an error, so close it if the page shows nothing to complete.
- One browser is registered at a time; a new connection replaces the old one.
  The server runs at most two relay fetches at once.

## Browse jobs

Besides rendering one page, the server can send a browse job: up to 100 steps
run in order in one new tab, which closes when they finish. Search plugins send
them with `imwebsearch/browse` (see [PLUGINS.md](../PLUGINS.md)); other programs
use `POST /browse` (see the [README](../README.md)). Steps can evaluate script
and send requests with the profile's cookies, which is one more reason to keep
it signed out of everything.

```json
{"steps": [
  {"action": "capture", "pattern": "/api/news\\?"},
  {"action": "goto", "url": "https://example.com/company/ACME/news"},
  {"action": "wait", "response": "/api/news\\?", "timeout_ms": 15000},
  {"action": "fetch", "url": "/api/news?symbol=ACME&from=2024-01-01&page=2"}
]}
```

Every step is an object with an `action` and that action's fields. Unknown
actions and fields are refused before the job starts.

| Action | Fields | Does |
| --- | --- | --- |
| `goto` | `url` (absolute http or https) | Navigate and wait for the document to settle, waiting on verification challenges as page fetches do. Fails on an HTTP error status or a file download. |
| `wait` | `selector`, `text`, `url`, `response`, optional `timeout_ms` | Wait until every given condition holds: an element matches the CSS `selector`, the page text contains `text` (case-insensitive), the page URL matches the regular expression `url`, a captured response's URL matches the regular expression `response`. Fails after `timeout_ms`, or at the job deadline. |
| `click` | `selector` and/or `text`, `index`, `navigate`, `trusted` | Click the `index`th (default first) element matching `selector`, or a link, button or similar control whose text contains `text`. With `navigate`, then wait for the navigation it starts and for the document to settle. With `trusted`, click through the debugger as a real mouse would, for pages that ignore script clicks. |
| `fill` | `selector`, `value` | Set an input, textarea or select's value and fire `input` and `change`. |
| `scroll` | `selector` and/or `text`, `times`, `pause_ms` | Scroll a matching element into view, or to the bottom of the page; repeat `times` with `pause_ms` (default 1000) between, for pages that load more as you scroll. |
| `sleep` | `ms` | Wait. |
| `capture` | `pattern` | From now on, record every network response whose URL matches the regular expression, with its body. Put it before the `goto` whose requests it should see. |
| `fetch` | `url`, `method`, `headers`, `body`, `binary` | Send a request from the page's own script context, with its cookies and any headers its scripts add, and return the response. `url` may be relative to the page. The page's content security policy applies. |
| `snapshot` | `format` (`html`, the default, or `text`) | Return the page as cleaned HTML, captured as page fetches are, or as its visible text. |
| `eval` | `expression` | Evaluate JavaScript in the page and return its JSON value, awaiting a promise. |

Steps that read or act on the page need an earlier `goto`. Regular expressions
use JavaScript syntax.

The result holds the tab's final URL, the steps' `outputs` and the captured
`responses`:

```json
{
  "url": "https://example.com/company/ACME/news",
  "outputs": [
    {"step": 3, "action": "fetch", "url": "https://…", "status": 200, "content_type": "application/json", "body": "{…}"}
  ],
  "responses": [
    {"url": "https://…", "status": 200, "mime_type": "application/json", "resource_type": "XHR", "body": "{…}"}
  ]
}
```

- `fetch` outputs carry `url`, `status`, `content_type` and either `body` (text)
  or, with `binary`, `base64`. A non-2xx status is returned, not an error.
- `snapshot` outputs carry `url` and `html` or `text`; `eval` outputs carry `value`.
- Captured responses carry `body` or `base64`, or `error` when the body could not
  be read. Bodies of responses that never finish loading are not included.
- Outputs and captured responses share a 16 MiB limit, and at most 500
  responses are captured. Exceeding either fails the job.
- A failure reports the zero-based `step` that failed. If the deadline passes
  during a verification challenge, the tab stays open for the user, as for
  page fetches.

## Limits

- Intercepted PDF responses, including PDFs served as `application/octet-stream`,
  are streamed without saving a download. An initially unrecognized PDF may
  reach Chrome's viewer or download handler before the retry; downloads observed
  by the extension are cancelled on a best-effort basis. Other file downloads
  are refused. Captured PDFs must fit the 128 MiB PDF size limit and the overall
  fetch deadline; no OCR is performed.
- Only challenge pages that `capture.js` recognizes wait for the user. Other bot
  walls arrive as HTTP errors or refusal pages and fail immediately.
- Requests from relay tabs to literal private addresses and to `localhost`,
  `.local`, `.internal`, `.lan` and `.home.arpa` names are blocked. DNS names that
  resolve to private addresses are not blocked; the server only checks the
  requested and final URLs. See [network policy](../NETWORK_POLICY.md).
- Firefox is not supported (it does not run MV3 service workers).

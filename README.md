# IMWebSearch

Locally hosted meta web-search / web-fetch.

Simple to configure. Simple to operate.

Each web-search request is handled by **a single** provider, with automatic failover and cooldown. This strategy makes the best use of scarce free web-search capacity.

Five tiers:

1. High-quality search with public access, no account/API key required (3 providers: [you](https://you.com), [exa](https://exa.ai), [parallel](https://parallel.ai))
2. High-quality search, free account / API key required, no credit card needed (5 providers: [exa](https://exa.ai), [diffbot](https://diffbot.com), [firecrawl](https://firecrawl.dev), [tavily](https://tavily.com), [context](https://www.context.dev))
3. High-quality search, free account / API key and credit card or phone number required for monthly free credits (3 providers: [parallel](https://parallel.ai), [brave](https://search.brave.com), [serpapi](https://serpapi.com))
4. Lower-quality search (1 provider: [purili](https://puri.li))
5. Fall back to narrow but reliable/high-volume sources (1 provider: [Hacker News](https://news.ycombinator.com)).

A search request is handled by the highest tier with available capacity.

Use it for:
- MCP (over HTTP) web search tool for your LLMs.
- Web search from your browser.
- Address bar web search.

Does not use any undocumented APIs or tricks to intentionally evade throttling/blocking.

MCP stdio plugin interface that allows you to add your own search provider(s).

Web-fetch extracts and returns page content as plain text (no HTML markup). Pages that fit within the character limit are returned in full without an outline. For longer pages, the first chunk includes an outline of headings with character offsets. The MCP function has optional offset/maxChars parameters. This strategy makes efficient use of valuable LLM context.

Includes a Chrome extension to fetch pages via a real browser with user take-over capability for captchas/login (similar to how OpenAI Operator and other automation tools work). Falls back to headless Chrome.

Connect to infumap's [PDF text extraction](https://github.com/infumap/infumap/tree/master/tools/gpu) tool to enable text extraction from PDFs.

## Running

Make sure you have [Rust installed](https://rust-lang.org/tools/install/).

Then `./run.sh`

This builds `imwebsearch`, downloads Chrome if needed, and starts the server with automatic restarts on failure. Run in `tmux`, or set it up as a service.

A default configuration is created at `~/.imwebsearch/config.toml` on first run. Edit it to suit your requirements, following the comments in the file.

### Chrome Extension

Optional - for fetching pages through your browser and manual handling of verification challenges:

1. Set `browser_relay.token` in `config.toml` to a random secret of at least 32 characters (`openssl rand -hex 32`). Restart the server.
2. In a dedicated Chrome profile, open `chrome://extensions`, enable **Developer mode**, click **Load unpacked** and select this repo's `extension/` directory.
3. Open the extension popup. Enter `ws://127.0.0.1:8791/browser-relay` and the same token, tick **Connect**, then **Save**.

For security, recommend using a sandboxed browser. [Omarchy](https://omarchy.org/), which comes with Chromium pre-installed, is a good option for this.

### GPU tools

Optional - for PDF text extraction:

1. Run infumap's [GPU tools](https://github.com/infumap/infumap/tree/master/tools/gpu) service.
2. Set `fetch.gpu_tools_url` in `config.toml`. Restart the server.

## Usage

Assuming default host and port config:

- Open `http://127.0.0.1:8791/` in your browser to search.
- Open `http://127.0.0.1:8791/web/status` in your browser for provider availability, quotas and browser relay status.
- To make it Chrome's default search engine: Settings → Search engine → Manage search engines and site search → Site search → Add, with URL `http://127.0.0.1:8791/search?q=%s`, then choose ⋮ → Make default.

MCP endpoints:

- Search and fetch together: `http://127.0.0.1:8791/mcp`
- Web search: `http://127.0.0.1:8791/mcp/search`
- Web fetch: `http://127.0.0.1:8791/mcp/fetch`

The `web_search` tool takes a `query` and returns up to 10 results. IMWebSearch ignores any
`maxResults` value sent by a client.

Download endpoint, for programs that store documents rather than read them (Infumap's `web_download_url`):

- `POST http://127.0.0.1:8791/download` with `{"url": "https://…"}` as `application/json`. Returns the page's whole text as the body (Markdown for HTML and PDF), its type in `Content-Type` and the URL it was read from, after redirects, in `X-Final-Url`. Errors return a 4xx or 5xx status and `{"error": "…"}`.
- Add `"format": "pdf"` to get the original PDF bytes as `application/pdf` with the same `X-Final-Url` header. This mode requires a PDF response and works without a PDF text extractor, including for scanned PDFs. The PDF download limit is 128 MiB.

Browse endpoint, for programs that drive a site through the relay browser (needs the browser relay):

- `POST http://127.0.0.1:8791/browse` with `{"steps": [...], "timeout_secs": 120}` as `application/json`. Like `/download` it is unauthenticated, but its steps can run script with the relay profile's cookies, so keep the server on a trusted interface and the relay profile signed out of everything. Runs the steps in one tab of the connected relay browser and returns `{"url", "outputs", "responses"}`. `timeout_secs` defaults to `browser_relay.timeout_secs`, at most 3600. Steps and results are described in [extension/README.md](extension/README.md#browse-jobs).
- Errors return `{"error", "reason", "step", "status"}`: `reason` is `invalid_request` (400), `unavailable` (503, no browser connected), `challenge` (503, a verification challenge is waiting in its tab), `timeout` (504) or `failed` (502, with the upstream HTTP `status` when there was one). `step` is the zero-based step that failed.

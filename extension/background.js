// Copyright (C) The Infumap Authors
// SPDX-License-Identifier: MIT
// See LICENSE.txt for the full license text.

// Holds a WebSocket to the imwebsearch server and renders the pages it asks
// for in active tabs of the user's current window, so the user can watch them
// and complete verification challenges. Besides rendering one page, the server
// can ask for a browse job: a list of steps (navigate, wait, click, capture
// network responses, fetch from the page, evaluate script) run in one tab.

importScripts('capture.js', 'browse.js');

const PROTOCOL_VERSION = 3;
const PDF_CHUNK_BYTES = 64 * 1024;
const PDF_SEND_BUFFER_BYTES = 256 * 1024;
const DEFAULT_SERVER_URL = 'ws://127.0.0.1:8791/browser-relay';
// WebSocket traffic keeps the service worker alive; the server drops silent connections.
const PING_MS = 20000;
// A refused attempt costs little, and the gap after a server restart is what the user notices.
// It also stays under the service worker's 30-second idle limit, so retries do not stop for the alarm.
const MAX_RETRY_MS = 4000;
const RESOURCE_TYPES = ['main_frame', 'sub_frame', 'stylesheet', 'script', 'image', 'font', 'object',
  'xmlhttprequest', 'ping', 'csp_report', 'media', 'websocket', 'webtransport', 'webbundle', 'other'];
// Defense in depth: the server checks the requested and final URLs, but
// redirects and subresources load here without its address checks.
const PRIVATE_ADDRESS = '^[a-z]+://([^/@]*@)?(127\\.|10\\.|0\\.|169\\.254\\.|192\\.168\\.|172\\.(1[6-9]|2[0-9]|3[01])\\.|100\\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\\.|\\[)';
const PRIVATE_DOMAINS = ['localhost', 'local', 'internal', 'lan', 'home.arpa'];

let socket = null;
// Set while connect() reads the settings, before it assigns `socket`.
let connecting = false;
// Bumped by a settings change, so a connect() still reading the old ones reads them again.
let settingsEpoch = 0;
let retryTimer = null;
let retryDelay = 2000;
let nextRuleId = 1;
const jobs = new Map();

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

async function settings() {
  return chrome.storage.local.get({serverUrl: DEFAULT_SERVER_URL, token: '', enabled: false});
}

async function setStatus(state, detail = '') {
  await chrome.storage.session.set({status: {state, detail, at: Date.now()}});
  updateBadge(state);
}

function updateBadge(state) {
  const waiting = [...jobs.values()].some(job => job.notificationId);
  const [text, color] = waiting ? ['?', '#d97706']
    : state === 'connected' || state === 'disabled' ? ['', '#000000'] : ['!', '#dc2626'];
  chrome.action.setBadgeText({text});
  chrome.action.setBadgeBackgroundColor({color});
}

function send(message) {
  if (socket?.readyState === WebSocket.OPEN) socket.send(JSON.stringify(message));
}

// The settings change's own connect() is skipped while another is reading
// them, so a change meanwhile makes this one read them again.
async function connectionSettings() {
  for (;;) {
    const epoch = settingsEpoch;
    const values = await settings();
    const {authFailed} = await chrome.storage.session.get({authFailed: false});
    if (epoch === settingsEpoch) return {...values, authFailed};
  }
}

async function connect() {
  // The startup connect() and the event that woke the worker, such as an
  // alarm, both arrive here before either has a socket.
  if (connecting || socket && socket.readyState <= WebSocket.OPEN) return;
  connecting = true;
  clearTimeout(retryTimer);
  let config;
  try {
    config = await connectionSettings();
  } finally {
    // Nothing below awaits before assigning `socket`.
    connecting = false;
  }
  const {serverUrl, token, enabled, authFailed} = config;
  if (!enabled || !token) return setStatus('disabled');
  if (authFailed) return;
  let ws;
  try {
    ws = new WebSocket(serverUrl);
  } catch (error) {
    await setStatus('error', String(error.message || error));
    return scheduleRetry();
  }
  socket = ws;
  let pingTimer = null;
  // Attach the handlers before awaiting anything: a refused local connection
  // can close before a storage write completes.
  ws.onopen = () => {
    ws.send(JSON.stringify({type: 'hello', token, version: PROTOCOL_VERSION, agent: navigator.userAgent}));
    pingTimer = setInterval(() => ws.send(JSON.stringify({type: 'ping'})), PING_MS);
  };
  ws.onmessage = event => {
    if (socket !== ws) return;
    let message;
    try { message = JSON.parse(event.data); } catch (_) { return; }
    handle(message);
  };
  ws.onclose = async event => {
    clearInterval(pingTimer);
    // A socket the settings replaced leaves the jobs, status and retries to its successor.
    if (socket !== ws) return;
    socket = null;
    for (const job of jobs.values()) job.cancelled = true;
    if (event.code === 4001 || event.code === 4002) {
      // Retrying cannot help until the settings or extension change.
      await chrome.storage.session.set({authFailed: true});
      return setStatus('error', event.reason || 'Refused by the server.');
    }
    await setStatus('disconnected', event.reason || `Connection closed (${event.code}).`);
    scheduleRetry();
  };
  await setStatus('connecting', serverUrl);
}

function scheduleRetry() {
  clearTimeout(retryTimer);
  retryTimer = setTimeout(connect, retryDelay);
  retryDelay = Math.min(retryDelay * 2, MAX_RETRY_MS);
}

function handle(message) {
  switch (message.type) {
    case 'ready':
      retryDelay = 2000;
      setStatus('connected');
      break;
    case 'fetch':
      runJob(message, 'render');
      break;
    case 'browse':
      runJob(message, 'browse');
      break;
    case 'cancel': {
      const job = jobs.get(message.id);
      if (job) job.cancelled = true;
      break;
    }
  }
}

async function runJob(request, kind) {
  const job = {id: request.id, kind, tabId: null, previousTabId: null, tabClosed: false, ruleIds: [], cancelled: false,
    challenged: false, notificationId: null,
    mainFrames: new Set(), status: null, contentType: null, navError: null, download: null,
    socket, finished: false, debuggerAttached: false, mainFrameId: null, capturingPdf: false, pdfResult: null,
    pdfCaptureStarted: false, pdfRetryUrl: null, pdfRetryStartedAt: null,
    captureError: null, pdfLimit: request.pdf_limit, deadline: Date.now() + request.timeout_ms,
    // Browse jobs only: the step running, navigations seen, and captured network responses.
    step: null, navigations: 0, limit: request.limit, outputBytes: 0, captures: [], pendingResponses: new Map(),
    responses: [], bodyReads: 0, networkEnabled: false};
  jobs.set(job.id, job);
  let result;
  try {
    result = kind === 'browse' ? await browse(request, job) : await render(request, job);
  } catch (error) {
    if (error instanceof PendingChallenge) result = {verification_pending: true};
    else if (error instanceof ErrorStatus) result = {status: error.status};
    else result = {error: String(error.message || error)};
  }
  await finishJob(job, result);
}

// A notification click can finish the job while the page is still being probed.
// Unlike a server cancellation, it needs to send a result to release the caller.
async function finishJob(job, result) {
  if (job.finished) return;
  job.finished = true;
  jobs.delete(job.id);
  clearChallenge(job);
  if (job.kind === 'browse' && job.step !== null) result.step = job.step;
  if (job.debuggerAttached) await chrome.debugger.detach({tabId: job.tabId}).catch(() => {});
  if (job.ruleIds.length) {
    await chrome.declarativeNetRequest.updateSessionRules({removeRuleIds: job.ruleIds}).catch(() => {});
  }
  // A pending challenge stays open so the user can still complete it.
  if (job.tabId !== null && !result.verification_pending) await closeTab(job);
  if (!job.cancelled && socket === job.socket && job.socket.readyState === WebSocket.OPEN) {
    job.socket.send(JSON.stringify({type: 'result', id: job.id, ...result}));
  }
}

async function openTab(job) {
  let windowId = null;
  try {
    windowId = (await chrome.windows.getLastFocused({windowTypes: ['normal']})).id;
  } catch (_) {}
  if (windowId === null) {
    const created = await chrome.windows.create({url: 'about:blank', focused: true, type: 'normal'});
    job.tabId = created.tabs[0].id;
    return created.tabs[0];
  }
  const [previous] = await chrome.tabs.query({active: true, windowId});
  job.previousTabId = previous?.id ?? null;
  const tab = await chrome.tabs.create({windowId, url: 'about:blank', active: true, openerTabId: previous?.id});
  job.tabId = tab.id;
  await chrome.windows.update(windowId, {focused: true}).catch(() => {});
  return tab;
}

// Close a finished job's tab, returning to the tab it was opened from if the
// user is still looking at the job's tab.
async function closeTab(job) {
  const tab = await chrome.tabs.get(job.tabId).catch(() => null);
  if (!tab) return;
  if (tab.active && job.previousTabId !== null) await chrome.tabs.update(job.previousTabId, {active: true}).catch(() => {});
  await chrome.tabs.remove(tab.id).catch(() => {});
}

async function blockPrivateAddresses(job) {
  const ids = [nextRuleId++, nextRuleId++];
  const condition = {tabIds: [job.tabId], resourceTypes: RESOURCE_TYPES};
  await chrome.declarativeNetRequest.updateSessionRules({addRules: [
    {id: ids[0], priority: 1, action: {type: 'block'}, condition: {...condition, regexFilter: PRIVATE_ADDRESS}},
    {id: ids[1], priority: 1, action: {type: 'block'}, condition: {...condition, requestDomains: PRIVATE_DOMAINS}},
  ]});
  job.ruleIds = ids;
}

async function inject(tabId, func, args = [], world = 'ISOLATED') {
  try {
    const [frame] = await chrome.scripting.executeScript({target: {tabId}, func, args, world});
    return frame?.result ?? null;
  } catch (_) {
    // The tab is navigating, showing an error page or a document scripts cannot reach.
    return null;
  }
}

function readText() {
  const type = document.contentType;
  const body = /xml/.test(type) ? new XMLSerializer().serializeToString(document) : document.body?.innerText || '';
  return {url: location.href, body};
}

function checkJob(job) {
  if (job.cancelled || job.finished) throw new Error('Cancelled.');
  if (Date.now() >= job.deadline) throw new Error('The document did not finish loading before the deadline.');
  if (socket !== job.socket || job.socket.readyState !== WebSocket.OPEN) throw new Error('Browser relay disconnected.');
}

function debuggerCommand(job, method, params = {}) {
  return chrome.debugger.sendCommand({tabId: job.tabId}, method, params);
}

function isPdfUrl(url) {
  let path = url.pathname;
  try { path = decodeURIComponent(path); } catch (_) {}
  return /\.pdf$/i.test(path);
}

function isPdfContentType(contentType) {
  const type = (contentType || '').split(';')[0].trim().toLowerCase();
  // Octet-stream PDFs are also captured; the server checks their PDF signature.
  return type === 'application/pdf' || type === 'application/octet-stream';
}

async function capturePdfResponses(job) {
  checkJob(job);
  job.pdfCaptureStarted = true;
  await chrome.debugger.attach({tabId: job.tabId}, '1.3');
  job.debuggerAttached = true;
  checkJob(job);
  const {frameTree} = await debuggerCommand(job, 'Page.getFrameTree');
  job.mainFrameId = frameTree.frame.id;
  // Pause document responses before Chrome's PDF viewer or download handler
  // consumes them. HTML continues normally, including verification challenges.
  await debuggerCommand(job, 'Fetch.enable', {
    patterns: [{resourceType: 'Document', requestStage: 'Response'}],
  });
}

async function retryPdf(job) {
  checkJob(job);
  // Leave the first response (and any PDF viewer) before attaching. The header
  // observer cannot pause it, so some bytes may already have been downloaded.
  await chrome.tabs.update(job.tabId, {url: 'about:blank'});
  for (;;) {
    checkJob(job);
    const tab = await chrome.tabs.get(job.tabId);
    if (tab.url === 'about:blank' && tab.status === 'complete') break;
    await sleep(25);
  }
  await capturePdfResponses(job);
  checkJob(job);
  job.status = null;
  job.contentType = null;
  job.navError = null;
  job.download = null;
  job.capturingPdf = false;
  job.pdfRetryStartedAt = Date.now();
  // Retry the effective PDF URL in the same tab/session, within the original
  // deadline. Interception is now ready before any response arrives.
  await chrome.tabs.update(job.tabId, {url: job.pdfRetryUrl});
}

async function sendPdfChunk(job, data) {
  checkJob(job);
  // Keep large PDFs from accumulating in the WebSocket's browser-side queue.
  while (job.socket.bufferedAmount > PDF_SEND_BUFFER_BYTES) {
    await sleep(25);
    checkJob(job);
  }
  job.socket.send(JSON.stringify({type: 'pdf_chunk', id: job.id, data}));
}

function encodeBytes(bytes) {
  let binary = '';
  for (let start = 0; start < bytes.length; start += 8192) {
    binary += String.fromCharCode(...bytes.subarray(start, start + 8192));
  }
  return btoa(binary);
}

async function streamPdf(job, requestId) {
  const {stream} = await debuggerCommand(job, 'Fetch.takeResponseBodyAsStream', {requestId});
  let size = 0;
  try {
    for (;;) {
      checkJob(job);
      const chunk = await debuggerCommand(job, 'IO.read', {handle: stream, size: PDF_CHUNK_BYTES});
      checkJob(job);
      const bytes = chunk.base64Encoded ? null : new TextEncoder().encode(chunk.data);
      const data = bytes ? encodeBytes(bytes) : chunk.data;
      const length = bytes ? bytes.length : atob(data).length;
      if (length > PDF_CHUNK_BYTES || length > job.pdfLimit - size) throw new Error('PDF exceeds its download byte limit.');
      size += length;
      if (length) await sendPdfChunk(job, data);
      if (chunk.eof) return size;
    }
  } finally {
    await debuggerCommand(job, 'IO.close', {handle: stream}).catch(() => {});
  }
}

async function captureResponse(job, response) {
  const {requestId, frameId, responseStatusCode: status} = response;
  if (job.cancelled || job.finished) {
    await debuggerCommand(job, 'Fetch.failRequest', {requestId, errorReason: 'Aborted'});
    return;
  }
  const headers = response.responseHeaders || [];
  const header = name => headers.find(entry => entry.name.toLowerCase() === name)?.value;
  const pdf = isPdfContentType(header('content-type'));
  if (frameId !== job.mainFrameId || !pdf || status >= 300 && status < 400) {
    await debuggerCommand(job, 'Fetch.continueRequest', {requestId});
    return;
  }
  job.capturingPdf = true;
  clearChallenge(job);
  const result = {url: response.request.url, content_type: 'application/pdf', pdf: true,
    etag: header('etag'), last_modified: header('last-modified')};
  let reply;
  try {
    if (status < 200 || status >= 300) {
      reply = {status};
    } else {
      if (job.pdfLimit > 0) result.pdf_size = await streamPdf(job, requestId);
      checkJob(job);
      reply = result;
    }
  } finally {
    // A streamed response cannot be continued. Abort only this navigation; the
    // original bytes have already been sent to the server for native extraction.
    await debuggerCommand(job, 'Fetch.failRequest', {requestId, errorReason: 'Aborted'}).catch(() => {});
  }
  checkJob(job);
  job.pdfResult = reply;
}

chrome.debugger.onEvent.addListener((source, method, params) => {
  if (source.sessionId) return;
  const job = jobForTab(source.tabId);
  if (!job?.debuggerAttached) return;
  if (method === 'Fetch.requestPaused') {
    captureResponse(job, params).catch(error => { job.captureError = String(error.message || error); });
  } else if (job.kind === 'browse' && method.startsWith('Network.')) {
    recordNetworkEvent(job, method, params);
  }
});

chrome.debugger.onDetach.addListener(source => {
  const job = jobForTab(source.tabId);
  if (job) {
    job.debuggerAttached = false;
    job.captureError = job.kind === 'browse'
      ? 'The debugger was detached from the tab; retry without opening DevTools in it.'
      : 'PDF response capture was detached; retry the fetch without opening DevTools in its tab.';
  }
});

async function pageSettled(job, page) {
  const probe = await inject(job.tabId, imwebsearchProbe);
  if (job.capturingPdf || job.finished) return false;
  if (!probe?.ready) {
    page.started = null;
    return false;
  }
  const now = Date.now();
  if (page.started == null) {
    page.started = now;
    page.nextCheck = now;
  }
  if (probe.signature !== page.signature) {
    page.signature = probe.signature;
    page.changed = now;
  }
  const elapsed = now - page.started;
  if (elapsed < 750) return false;
  if (elapsed >= 3000 || probe.meaningful && now - page.changed >= 400) return true;

  // A challenge inside an iframe can leave the main document's text empty.
  // Check for one while waiting for text, including frames added by scripts.
  if (!job.challenged && now >= page.nextCheck) {
    page.nextCheck = now + 500;
    const check = await inject(job.tabId, imwebsearchCapture, [{checkOnly: true}]);
    if (!job.capturingPdf && check?.blocked?.kind === 'challenge') await handleChallenge(job);
  }
  return false;
}

async function render(request, job) {
  const url = new URL(request.url);
  if (url.protocol !== 'http:' && url.protocol !== 'https:') throw new Error('Unsupported URL scheme.');
  if (!Number.isSafeInteger(job.pdfLimit) || job.pdfLimit < 0) throw new Error('Invalid PDF byte limit.');
  const tab = await openTab(job);
  await blockPrivateAddresses(job);
  if (isPdfUrl(url)) await capturePdfResponses(job);
  checkJob(job);
  await chrome.tabs.update(tab.id, {url: url.href});
  let page = {};
  for (;;) {
    await sleep(100);
    if (job.finished) return;
    if (job.tabClosed) throw new Error('The user closed the tab.');
    if (Date.now() >= job.deadline || job.cancelled) {
      if (job.challenged) return {verification_pending: true};
      throw new Error(job.cancelled ? 'Cancelled.' : 'The page did not finish loading before the deadline.');
    }
    if (job.captureError) throw new Error(job.captureError);
    if (job.pdfResult) return job.pdfResult;
    if (job.pdfRetryUrl && !job.pdfCaptureStarted) {
      await retryPdf(job);
      page = {};
      continue;
    }
    if (job.capturingPdf) continue;
    if (job.download) {
      // onCreated for the cancelled first response can arrive after the retry
      // starts. Its original start time distinguishes it from a new download.
      if (job.pdfRetryStartedAt !== null && job.download.startedAt < job.pdfRetryStartedAt) job.download = null;
      else throw new Error('The URL started a file download rather than opening a document.');
    }
    if (job.navError) throw new Error(`Navigation failed: ${job.navError}.`);
    if (!await pageSettled(job, page)) continue;
    const type = await inject(tab.id, () => document.contentType);
    if (job.capturingPdf) continue;
    if (type && !/html/i.test(type)) {
      clearChallenge(job);
      const text = await inject(tab.id, readText);
      if (job.capturingPdf) continue;
      if (!text) continue;
      if (job.status >= 400) return {status: job.status};
      return {url: text.url, content_type: type, body: text.body};
    }
    const snapshot = await inject(tab.id, imwebsearchCapture, [{limit: request.limit, dump: request.dump}]);
    if (job.capturingPdf) continue;
    if (!snapshot) continue;
    if (snapshot.oversized) throw new Error('Rendered document exceeds its byte or complexity limit.');
    if (snapshot.blocked?.kind === 'challenge') {
      await handleChallenge(job);
      // Settle again: completing the challenge navigates to the document.
      page.started = null;
      await sleep(900);
      continue;
    }
    if (job.status >= 400) return {status: job.status};
    if (snapshot.blocked) return {error: snapshot.blocked.message};
    return {url: snapshot.url, content_type: type || 'text/html', body: snapshot.html, raw: snapshot.raw};
  }
}

function clearChallenge(job) {
  job.challenged = false;
  if (!job.notificationId) return;
  chrome.notifications.clear(job.notificationId);
  job.notificationId = null;
  updateBadge(socket?.readyState === WebSocket.OPEN ? 'connected' : 'disconnected');
}

async function handleChallenge(job) {
  job.challenged = true;
  if (job.notificationId || job.finished || job.cancelled) return;
  const tab = await chrome.tabs.get(job.tabId);
  const url = new URL(tab.url);
  // The user may have moved away from the job's tab while it loaded.
  await chrome.tabs.update(job.tabId, {active: true}).catch(() => {});
  await chrome.windows.update(tab.windowId, {focused: true}).catch(() => {});
  if (!job.challenged || job.finished || job.cancelled) return;
  // A browse job can hit more than one challenge. A late click must only
  // apply to the challenge that displayed the notification.
  job.notificationId = crypto.randomUUID();
  send({type: 'waiting', id: job.id});
  updateBadge('connected');
  chrome.notifications.create(job.notificationId, {
    type: 'basic',
    iconUrl: 'icon.png',
    title: job.kind === 'browse' ? 'Click to stop this browse job' : 'Click to stop this fetch',
    message: `${url.host} may require verification. To continue, complete it in the browser tab.`,
    requireInteraction: true,
  });
}

function jobForTab(tabId) {
  for (const job of jobs.values()) if (job.tabId === tabId) return job;
  return null;
}

// Closing a job's tab abandons it, including a challenge the user cannot complete.
chrome.tabs.onRemoved.addListener(tabId => {
  const job = jobForTab(tabId);
  if (job) job.tabClosed = true;
});

chrome.webRequest.onBeforeRequest.addListener(details => {
  jobForTab(details.tabId)?.mainFrames.add(details.url);
}, {urls: ['<all_urls>'], types: ['main_frame']});

chrome.webRequest.onHeadersReceived.addListener(details => {
  const job = jobForTab(details.tabId);
  if (!job) return;
  job.status = details.statusCode;
  job.contentType = details.responseHeaders?.find(header => header.name.toLowerCase() === 'content-type')?.value || null;
  // A browse job reads files with fetch steps rather than by navigating to them.
  if (job.kind === 'render' && !job.pdfCaptureStarted && !job.pdfRetryUrl && isPdfContentType(job.contentType)
      && !(details.statusCode >= 300 && details.statusCode < 400)) {
    job.pdfRetryUrl = details.url;
    // Suppress DOM capture and download/navigation errors until the render loop
    // can restart this navigation with PDF response interception enabled.
    job.capturingPdf = true;
    clearChallenge(job);
  }
}, {urls: ['<all_urls>'], types: ['main_frame']}, ['responseHeaders']);

// Browse steps wait for the navigation they start, including same-document ones.
for (const event of ['onCommitted', 'onHistoryStateUpdated', 'onReferenceFragmentUpdated']) {
  chrome.webNavigation[event].addListener(details => {
    const job = jobForTab(details.tabId);
    if (job && details.frameId === 0) job.navigations++;
  });
}

chrome.webNavigation.onErrorOccurred.addListener(details => {
  const job = jobForTab(details.tabId);
  // Downloads and replaced navigations abort; neither is a failure to report here.
  if (job && details.frameId === 0 && details.error !== 'net::ERR_ABORTED') job.navError = details.error;
});

chrome.downloads.onCreated.addListener(item => {
  for (const job of jobs.values()) {
    if (job.mainFrames.has(item.url) || job.mainFrames.has(item.finalUrl)) {
      job.download = {startedAt: Date.parse(item.startTime)};
      chrome.downloads.cancel(item.id).then(() => chrome.downloads.erase({id: item.id})).catch(() => {});
    }
  }
});

chrome.notifications.onClicked.addListener(id => {
  const job = [...jobs.values()].find(job => job.notificationId === id);
  if (job) finishJob(job, {error: 'The user stopped the job during browser verification.'});
});

chrome.storage.onChanged.addListener(async (changes, area) => {
  if (area !== 'local') return;
  await chrome.storage.session.set({authFailed: false});
  settingsEpoch++;
  retryDelay = 2000;
  if (socket) {
    socket.close();
    socket = null;
    for (const job of jobs.values()) job.cancelled = true;
  }
  connect();
});

chrome.alarms.create('reconnect', {periodInMinutes: 1});
chrome.alarms.onAlarm.addListener(alarm => {
  if (alarm.name === 'reconnect') connect();
});

connect();

// Copyright (C) The Infumap Authors
// SPDX-License-Identifier: MIT
// See LICENSE.txt for the full license text.

// Browse jobs: a list of steps run in order in one relay tab. Loaded by
// background.js, whose helpers (openTab, inject, askUser, ...) it uses. The
// server validates the steps' shape; see the extension README for each action.

// Raised when the deadline passes while a verification challenge is showing.
class PendingChallenge extends Error {}

// Raised when a navigation ends on an HTTP error status.
class ErrorStatus extends Error {
  constructor(status) {
    super(`HTTP ${status}`);
    this.status = status;
  }
}

const MAX_CAPTURED_RESPONSES = 500;

async function browse(request, job) {
  const steps = request.steps;
  if (!Array.isArray(steps) || !steps.length) throw new Error('No steps.');
  if (!Number.isSafeInteger(job.limit) || job.limit <= 0) throw new Error('Invalid byte limit.');
  await openTab(job);
  await blockPrivateAddresses(job);
  const outputs = [];
  for (const [index, step] of steps.entries()) {
    job.step = index;
    checkBrowse(job);
    const output = await runStep(job, step);
    if (output !== undefined) {
      const entry = {step: index, action: step.action, ...output};
      account(job, entry);
      outputs.push(entry);
    }
  }
  // Response bodies still being read belong to the last step.
  while (job.bodyReads > 0) {
    checkBrowse(job);
    await sleep(25);
  }
  checkBrowse(job);
  job.step = null;
  const tab = await chrome.tabs.get(job.tabId);
  return {url: /^https?:/.test(tab.url) ? tab.url : null, outputs, responses: job.responses};
}

function checkBrowse(job) {
  if (job.tabClosed) throw new Error('The user closed the tab.');
  if (job.cancelled || job.finished) throw new Error('Cancelled.');
  if (Date.now() >= job.deadline) {
    if (job.challenged) throw new PendingChallenge();
    throw new Error('The deadline passed before the steps finished.');
  }
  if (socket !== job.socket || job.socket.readyState !== WebSocket.OPEN) throw new Error('Browser relay disconnected.');
  if (job.captureError) throw new Error(job.captureError);
}

// Outputs and captured responses share one byte budget, which keeps the result
// message within the server's WebSocket limit.
function account(job, value) {
  const size = new TextEncoder().encode(JSON.stringify(value)).length;
  if (size > job.limit - job.outputBytes) throw new Error('Browse outputs exceed their byte limit.');
  job.outputBytes += size;
}

async function runStep(job, step) {
  switch (step?.action) {
    case 'goto': {
      const before = job.navigations;
      job.status = null;
      job.navError = null;
      job.download = null;
      await chrome.tabs.update(job.tabId, {url: new URL(step.url).href});
      await settleAfterNavigation(job, before);
      return undefined;
    }
    case 'wait':
      await waitFor(job, step);
      return undefined;
    case 'click': {
      const before = job.navigations;
      job.status = null;
      job.navError = null;
      if (step.trusted) {
        // Attach first: Chrome's debugging banner can resize the viewport.
        await ensureDebugger(job);
        const point = await act(job, 'locate', step);
        const mouse = {x: point.x, y: point.y, button: 'left', clickCount: 1};
        await debuggerCommand(job, 'Input.dispatchMouseEvent', {type: 'mouseMoved', x: point.x, y: point.y});
        await debuggerCommand(job, 'Input.dispatchMouseEvent', {type: 'mousePressed', ...mouse});
        await debuggerCommand(job, 'Input.dispatchMouseEvent', {type: 'mouseReleased', ...mouse});
      } else {
        await act(job, 'click', step);
      }
      if (step.navigate) await settleAfterNavigation(job, before);
      return undefined;
    }
    case 'fill':
      await act(job, 'fill', step);
      return undefined;
    case 'scroll': {
      const times = step.times ?? 1;
      for (let index = 0; index < times; index++) {
        if (index) await pause(job, step.pause_ms ?? 1000);
        await act(job, 'scroll', step);
      }
      return undefined;
    }
    case 'sleep':
      await pause(job, step.ms);
      return undefined;
    case 'capture':
      await startCapture(job, step.pattern);
      return undefined;
    case 'fetch':
      return fetchInPage(job, step);
    case 'snapshot':
      return snapshot(job, step.format || 'html');
    case 'eval':
      return {value: await evaluate(job, step.expression)};
    default:
      throw new Error(`Unknown action ${JSON.stringify(step?.action)}.`);
  }
}

async function pause(job, ms) {
  const until = Math.min(job.deadline, Date.now() + ms);
  while (Date.now() < until) {
    checkBrowse(job);
    await sleep(Math.min(100, until - Date.now()));
  }
  checkBrowse(job);
}

// Wait for a navigation started after `before` to commit, then for its
// document to settle, waiting on any verification challenge as `render` does.
async function settleAfterNavigation(job, before) {
  for (;;) {
    checkBrowse(job);
    if (job.navError) throw new Error(`Navigation failed: ${job.navError}.`);
    if (job.download) throw new Error('The URL started a file download; read files with a fetch step instead.');
    if (job.navigations > before) break;
    await sleep(50);
  }
  let started = null;
  let changed = 0;
  let signature = '';
  let challengeSince = null;
  for (;;) {
    await sleep(100);
    checkBrowse(job);
    if (job.navError) throw new Error(`Navigation failed: ${job.navError}.`);
    if (job.download) throw new Error('The URL started a file download; read files with a fetch step instead.');
    const probe = await inject(job.tabId, imwebsearchProbe);
    if (!probe?.ready) {
      started = null;
      signature = '';
      continue;
    }
    const now = Date.now();
    started ??= now;
    if (probe.signature !== signature) {
      signature = probe.signature;
      changed = now;
    }
    const settled = now - started >= 750 && now - changed >= 400;
    if (!(settled && probe.meaningful || now - started >= 3000)) continue;
    const type = await inject(job.tabId, () => document.contentType);
    if (type && /html/i.test(type)) {
      const check = await inject(job.tabId, imwebsearchCapture, [{limit: job.limit, dump: false}]);
      if (!check) continue;
      if (check.blocked?.kind === 'challenge') {
        job.challenged = true;
        challengeSince ??= now;
        if (!job.notificationId && now - challengeSince >= AUTO_SOLVE_MS) {
          const tab = await chrome.tabs.get(job.tabId);
          await askUser(job, new URL(tab.url), tab.windowId);
        }
        // Settle again: completing the challenge navigates to the document.
        started = null;
        await sleep(900);
        continue;
      }
      if (check.blocked) throw new Error(check.blocked.message);
    }
    clearChallenge(job);
    if (job.status >= 400) throw new ErrorStatus(job.status);
    return;
  }
}

async function waitFor(job, step) {
  const until = step.timeout_ms === undefined ? job.deadline : Math.min(job.deadline, Date.now() + step.timeout_ms);
  const response = step.response === undefined ? null : new RegExp(step.response);
  if (response && !job.captures.length) throw new Error('Waiting for a response needs an earlier capture step.');
  for (;;) {
    checkBrowse(job);
    const pageReady = step.selector === undefined && step.text === undefined && step.url === undefined
      || await act(job, 'condition', step);
    if (pageReady && (!response || job.responses.some(entry => response.test(entry.url)))) return;
    if (Date.now() >= until) throw new Error('The wait condition was not met in time.');
    await sleep(100);
  }
}

// Steps that read or act on the page need one loaded by an earlier goto.
async function requirePage(job) {
  const tab = await chrome.tabs.get(job.tabId);
  if (!/^https?:/.test(tab.pendingUrl || tab.url)) throw new Error('This step needs a page; add a goto step before it.');
}

// Run one imwebsearchAct operation, retrying while the tab cannot be scripted,
// such as mid-navigation.
async function act(job, op, step) {
  await requirePage(job);
  for (;;) {
    checkBrowse(job);
    const reply = await inject(job.tabId, imwebsearchAct, [{...step, op}]);
    if (reply?.error) throw new Error(reply.error);
    if (reply) return reply.value;
    await sleep(100);
  }
}

async function ensureDebugger(job) {
  if (job.debuggerAttached) return;
  await chrome.debugger.attach({tabId: job.tabId}, '1.3');
  job.debuggerAttached = true;
}

async function startCapture(job, pattern) {
  const expression = new RegExp(pattern);
  await ensureDebugger(job);
  if (!job.networkEnabled) {
    await debuggerCommand(job, 'Network.enable', {});
    job.networkEnabled = true;
  }
  job.captures.push(expression);
}

// Responses whose URL matches a capture pattern are recorded with their bodies
// once they finish loading.
function recordNetworkEvent(job, method, params) {
  if (job.finished) return;
  if (method === 'Network.responseReceived') {
    const {requestId, response, type} = params;
    if (!job.captures.some(expression => expression.test(response.url))) return;
    job.pendingResponses.set(requestId, {url: response.url, status: response.status,
      mime_type: response.mimeType, resource_type: type});
  } else if (method === 'Network.loadingFinished' || method === 'Network.loadingFailed') {
    const entry = job.pendingResponses.get(params.requestId);
    if (!entry) return;
    job.pendingResponses.delete(params.requestId);
    if (method === 'Network.loadingFailed') return addResponse(job, {...entry, error: params.errorText});
    job.bodyReads++;
    debuggerCommand(job, 'Network.getResponseBody', {requestId: params.requestId})
      .then(({body, base64Encoded}) => addResponse(job, {...entry, [base64Encoded ? 'base64' : 'body']: body}))
      .catch(error => addResponse(job, {...entry, error: String(error.message || error)}))
      .finally(() => { job.bodyReads--; });
  }
}

function addResponse(job, entry) {
  if (job.finished || job.captureError) return;
  if (job.responses.length >= MAX_CAPTURED_RESPONSES) {
    job.captureError = `More than ${MAX_CAPTURED_RESPONSES} responses matched the capture patterns.`;
    return;
  }
  try {
    account(job, entry);
  } catch (error) {
    job.captureError = 'Captured responses exceed their byte limit.';
    return;
  }
  job.responses.push(entry);
}

async function fetchInPage(job, step) {
  await requirePage(job);
  const remaining = job.limit - job.outputBytes;
  for (;;) {
    checkBrowse(job);
    // The page's own world, so the request carries any headers its scripts add to fetch.
    const reply = await inject(job.tabId, imwebsearchFetch, [{url: step.url, method: step.method,
      headers: step.headers, body: step.body, binary: step.binary === true, limit: remaining}], 'MAIN');
    if (reply?.error) throw new Error(reply.error);
    if (reply) return reply;
    await sleep(100);
  }
}

async function snapshot(job, format) {
  await requirePage(job);
  for (;;) {
    checkBrowse(job);
    if (format === 'text') return act(job, 'text', {});
    const capture = await inject(job.tabId, imwebsearchCapture, [{limit: job.limit - job.outputBytes, dump: false}]);
    if (capture?.oversized) throw new Error('The page exceeds the byte or complexity limit.');
    if (capture) return {url: capture.url, html: capture.html};
    await sleep(100);
  }
}

async function evaluate(job, expression) {
  await requirePage(job);
  await ensureDebugger(job);
  checkBrowse(job);
  const {result, exceptionDetails} = await debuggerCommand(job, 'Runtime.evaluate',
    {expression, returnByValue: true, awaitPromise: true, userGesture: true});
  if (exceptionDetails) {
    throw new Error(`Script failed: ${exceptionDetails.exception?.description || exceptionDetails.text}`);
  }
  return result.value ?? null;
}

// Runs in the page, so it must not refer to anything outside its own body.
function imwebsearchAct(step) {
  const clickable = 'a,button,[role="button"],[role="link"],[role="tab"],[role="menuitem"],'
    + 'input[type="button"],input[type="submit"],summary,label,option';
  const find = () => {
    if (step.selector === undefined && step.text === undefined) throw new Error('Give a selector or text.');
    let nodes = [...document.querySelectorAll(step.selector ?? clickable)];
    if (step.text !== undefined) {
      const wanted = step.text.trim().toLowerCase();
      nodes = nodes.filter(node => (node.innerText || node.value || node.textContent || '').toLowerCase().includes(wanted));
    }
    const node = nodes[step.index ?? 0];
    if (!node) throw new Error(nodes.length ? `Only ${nodes.length} elements match.` : 'No element matches.');
    return node;
  };
  try {
    switch (step.op) {
      case 'condition': {
        if (step.url !== undefined && !new RegExp(step.url).test(location.href)) return {value: false};
        if (step.selector !== undefined && !document.querySelector(step.selector)) return {value: false};
        const text = (document.body?.innerText || '').toLowerCase();
        if (step.text !== undefined && !text.includes(step.text.trim().toLowerCase())) return {value: false};
        return {value: true};
      }
      case 'locate': {
        const node = find();
        node.scrollIntoView({block: 'center', inline: 'center'});
        const rect = node.getBoundingClientRect();
        return {value: {x: rect.left + rect.width / 2, y: rect.top + rect.height / 2}};
      }
      case 'click': {
        const node = find();
        node.scrollIntoView({block: 'center', inline: 'center'});
        node.click();
        return {value: null};
      }
      case 'fill': {
        const node = document.querySelector(step.selector);
        if (!node) throw new Error('No element matches.');
        node.focus();
        // The prototype's setter, so frameworks that track the value notice the change.
        const prototype = node instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype
          : node instanceof HTMLSelectElement ? HTMLSelectElement.prototype : HTMLInputElement.prototype;
        Object.getOwnPropertyDescriptor(prototype, 'value').set.call(node, step.value);
        node.dispatchEvent(new Event('input', {bubbles: true}));
        node.dispatchEvent(new Event('change', {bubbles: true}));
        return {value: null};
      }
      case 'scroll': {
        if (step.selector !== undefined || step.text !== undefined) find().scrollIntoView({block: 'end'});
        else window.scrollTo(0, document.documentElement.scrollHeight);
        return {value: null};
      }
      case 'text':
        return {value: {url: location.href, text: document.body?.innerText || ''}};
      default:
        throw new Error(`Unknown operation ${step.op}.`);
    }
  } catch (error) {
    return {error: String(error.message || error)};
  }
}

// Runs in the page's main world, so it must not refer to anything outside its own body.
async function imwebsearchFetch({url, method, headers, body, binary, limit}) {
  try {
    const response = await fetch(url, {method: method || 'GET', headers: headers || {}, body: body ?? undefined,
      credentials: 'include'});
    const result = {url: response.url, status: response.status, content_type: response.headers.get('content-type') || ''};
    const bytes = new Uint8Array(await response.arrayBuffer());
    if (bytes.length > limit) return {error: 'The fetched response exceeds the byte limit.'};
    if (binary) {
      let text = '';
      for (let start = 0; start < bytes.length; start += 8192) {
        text += String.fromCharCode(...bytes.subarray(start, start + 8192));
      }
      result.base64 = btoa(text);
    } else {
      result.body = new TextDecoder().decode(bytes);
    }
    return result;
  } catch (error) {
    return {error: `Fetch failed: ${String(error.message || error)}`};
  }
}

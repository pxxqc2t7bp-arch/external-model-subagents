'use strict';

// Layer 5: Embedded ADE workbench UI behavior against a real loopback daemon.
// Executes the actual script served by GET /ade inside node:vm with a minimal
// DOM/Fetch/AbortController host, and drives real HTTP requests to the daemon.

const assert = require('node:assert/strict');
const { execFileSync, spawn } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const vm = require('node:vm');

const BIN = path.resolve(__dirname, '..', 'target', 'debug', 'ext-models-mcp');
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

class NodeBase {
  constructor(nodeType) {
    this.nodeType = nodeType;
    this.parentNode = null;
    this.childNodes = [];
    this.listeners = new Map();
  }
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }
  removeEventListener(type, fn) {
    const list = this.listeners.get(type);
    if (!list) return;
    const index = list.indexOf(fn);
    if (index >= 0) list.splice(index, 1);
  }
}

class TextNode extends NodeBase {
  constructor(text) {
    super(3);
    this._text = String(text ?? '');
  }
  get textContent() {
    return this._text;
  }
  set textContent(value) {
    this._text = String(value ?? '');
  }
}

class DocumentFragment extends NodeBase {
  constructor() {
    super(11);
  }
  get children() {
    return this.childNodes.filter((node) => node.nodeType === 1);
  }
  get textContent() {
    return this.childNodes.map((node) => node.textContent).join('');
  }
  append(...nodes) {
    for (const node of nodes) this.appendChild(node);
  }
  appendChild(node) {
    const actual = typeof node === 'string' ? new TextNode(node) : node;
    if (actual.nodeType === 11) {
      for (const child of [...actual.childNodes]) this.appendChild(child);
      return actual;
    }
    if (actual.parentNode) actual.parentNode.removeChild(actual);
    actual.parentNode = this;
    this.childNodes.push(actual);
    return actual;
  }
  removeChild(node) {
    const index = this.childNodes.indexOf(node);
    if (index >= 0) {
      this.childNodes.splice(index, 1);
      node.parentNode = null;
    }
    return node;
  }
  replaceChildren(...nodes) {
    for (const child of this.childNodes) child.parentNode = null;
    this.childNodes = [];
    this.append(...nodes);
  }
}

class ClassList {
  constructor(element) {
    this.element = element;
  }
  _tokens() {
    return this.element._className.split(/\s+/).filter(Boolean);
  }
  _save(tokens) {
    this.element._className = tokens.join(' ');
  }
  contains(token) {
    return this._tokens().includes(token);
  }
  add(...tokens) {
    const set = new Set(this._tokens());
    for (const token of tokens) set.add(token);
    this._save([...set]);
  }
  remove(...tokens) {
    const set = new Set(this._tokens());
    for (const token of tokens) set.delete(token);
    this._save([...set]);
  }
  toggle(token, force) {
    const has = this.contains(token);
    const want = force === undefined ? !has : Boolean(force);
    if (want) this.add(token);
    else this.remove(token);
    return want;
  }
  toString() {
    return this.element._className;
  }
}

function matchesSelector(element, selector) {
  const match = /^\[([a-zA-Z0-9_-]+)(?:="([^"]*)")?\]$/.exec(selector);
  if (!match) return false;
  const name = match[1];
  const expected = match[2];
  let actual;
  if (name.startsWith('data-')) {
    const camel = name
      .slice(5)
      .replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
    actual = element.dataset[camel] !== undefined ? String(element.dataset[camel]) : undefined;
  } else {
    actual = element.attributes.has(name) ? element.attributes.get(name) : undefined;
  }
  if (actual === undefined) return false;
  return expected === undefined || actual === expected;
}

class Element extends NodeBase {
  constructor(tag, ownerDocument) {
    super(1);
    this.tagName = String(tag).toUpperCase();
    this.nodeName = this.tagName;
    this.ownerDocument = ownerDocument || null;
    this._className = '';
    this.attributes = new Map();
    this.dataset = {};
    this.style = {};
    this.hidden = false;
    this.disabled = false;
    this.checked = false;
    this.title = '';
    this.type = '';
    this._value = '';
    this._selectionStart = 0;
    this._selectionEnd = 0;
    this.scrollTop = 0;
    this.classList = new ClassList(this);
  }
  get id() {
    return this.attributes.get('id') || '';
  }
  set id(value) {
    this.attributes.set('id', String(value));
  }
  get className() {
    return this._className;
  }
  set className(value) {
    this._className = String(value ?? '');
  }
  get value() {
    return this._value;
  }
  set value(value) {
    this._value = String(value ?? '');
    this._selectionStart = this._value.length;
    this._selectionEnd = this._value.length;
  }
  get selectionStart() {
    return this._selectionStart;
  }
  set selectionStart(value) {
    this._selectionStart = Number(value);
  }
  get selectionEnd() {
    return this._selectionEnd;
  }
  set selectionEnd(value) {
    this._selectionEnd = Number(value);
  }
  setSelectionRange(start, end) {
    this._selectionStart = Number(start);
    this._selectionEnd = Number(end ?? start);
  }
  get textContent() {
    if (this.childNodes.length === 0) return '';
    return this.childNodes.map((node) => node.textContent).join('');
  }
  set textContent(value) {
    for (const child of this.childNodes) child.parentNode = null;
    this.childNodes = [];
    const text = value === undefined || value === null ? '' : String(value);
    if (text.length > 0) {
      const node = new TextNode(text);
      node.parentNode = this;
      this.childNodes.push(node);
    }
  }
  get children() {
    return this.childNodes.filter((node) => node.nodeType === 1);
  }
  get firstElementChild() {
    return this.childNodes.find((node) => node.nodeType === 1) || null;
  }
  get isConnected() {
    let current = this;
    while (current) {
      if (current.nodeType === 9) return true;
      current = current.parentNode;
    }
    return false;
  }
  append(...nodes) {
    for (const node of nodes) this.appendChild(node);
  }
  appendChild(node) {
    if (node === null || node === undefined) return node;
    const actual = typeof node === 'string' ? new TextNode(node) : node;
    if (actual.nodeType === 11) {
      for (const child of [...actual.childNodes]) this.appendChild(child);
      return actual;
    }
    if (actual.parentNode) actual.parentNode.removeChild(actual);
    actual.parentNode = this;
    this.childNodes.push(actual);
    return actual;
  }
  removeChild(node) {
    const index = this.childNodes.indexOf(node);
    if (index >= 0) {
      this.childNodes.splice(index, 1);
      node.parentNode = null;
    }
    return node;
  }
  replaceChildren(...nodes) {
    for (const child of this.childNodes) child.parentNode = null;
    this.childNodes = [];
    this.append(...nodes);
  }
  setAttribute(name, value) {
    const text = String(value ?? '');
    this.attributes.set(name, text);
    if (name === 'class') this._className = text;
    else if (name === 'hidden') this.hidden = true;
    else if (name === 'disabled') this.disabled = true;
    else if (name.startsWith('data-')) {
      const camel = name
        .slice(5)
        .replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
      this.dataset[camel] = text;
    }
  }
  getAttribute(name) {
    if (name === 'class') return this._className;
    return this.attributes.has(name) ? this.attributes.get(name) : null;
  }
  hasAttribute(name) {
    return this.attributes.has(name);
  }
  closest(selector) {
    let current = this;
    while (current && current.nodeType === 1) {
      if (matchesSelector(current, selector)) return current;
      current = current.parentNode;
    }
    return null;
  }
  focus() {
    if (this.ownerDocument) this.ownerDocument.activeElement = this;
  }
  remove() {
    if (this.parentNode) this.parentNode.removeChild(this);
  }
  cloneNode(deep) {
    const clone = new Element(this.tagName.toLowerCase(), this.ownerDocument);
    clone._className = this._className;
    clone.attributes = new Map(this.attributes);
    clone.dataset = { ...this.dataset };
    clone.hidden = this.hidden;
    clone.disabled = this.disabled;
    clone.checked = this.checked;
    clone.title = this.title;
    clone.type = this.type;
    clone._value = this._value;
    clone.scrollTop = this.scrollTop;
    if (deep) {
      for (const child of this.childNodes) {
        if (child.nodeType === 3) {
          const text = new TextNode(child.textContent);
          text.parentNode = clone;
          clone.childNodes.push(text);
        } else {
          clone.appendChild(child.cloneNode(true));
        }
      }
    }
    return clone;
  }
  click() {
    if (this.disabled) return;
    fire(this, 'click');
  }
  dispatchEvent(event) {
    fire(this, event.type, event);
  }
}

class Document extends NodeBase {
  constructor() {
    super(9);
    this.listeners = new Map();
    this.ids = new Map();
    this.documentElement = new Element('html', this);
    this.body = new Element('body', this);
    this.documentElement.appendChild(this.body);
    this.documentElement.parentNode = this;
    this.activeElement = this.body;
    this.hidden = false;
  }
  getElementById(id) {
    return this.ids.get(id) || null;
  }
  createElement(tag) {
    return new Element(tag, this);
  }
  createElementNS(_namespace, tag) {
    return new Element(tag, this);
  }
  createTextNode(text) {
    return new TextNode(text);
  }
  createDocumentFragment() {
    return new DocumentFragment();
  }
}

function fire(node, type, extra = {}) {
  const event = Object.assign(
    {
      type,
      target: node,
      currentTarget: null,
      defaultPrevented: false,
      _stopped: false,
      preventDefault() {
        this.defaultPrevented = true;
      },
      stopPropagation() {
        this._stopped = true;
      },
    },
    extra
  );
  const path = [];
  let current = node;
  while (current) {
    path.push(current);
    current = current.parentNode;
  }
  for (const target of path) {
    event.currentTarget = target;
    const listeners = target.listeners ? target.listeners.get(type) : null;
    if (!listeners) continue;
    for (const listener of [...listeners]) {
      listener.call(target, event);
    }
    if (event._stopped) break;
  }
  return event;
}

function findAll(root, predicate) {
  const out = [];
  (function walk(node) {
    if (node.nodeType === 1 && predicate(node)) out.push(node);
    for (const child of node.childNodes) walk(child);
  })(root);
  return out;
}

async function waitFor(predicate, timeoutMs, label) {
  const started = Date.now();
  for (;;) {
    const value = await predicate();
    if (value) return value;
    if (Date.now() - started >= timeoutMs) {
      throw new Error(`Timed out waiting for ${label} after ${timeoutMs}ms`);
    }
    await sleep(15);
  }
}

function makeTempRepo() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ade-lane-t-ui-'));
  const git = (args) =>
    execFileSync('git', ['-C', dir, '-c', 'user.name=ADE Test', '-c', 'user.email=ade@test.invalid', '-c', 'commit.gpgsign=false', ...args], {
      stdio: 'pipe',
    });
  git(['init', '--quiet']);
  fs.mkdirSync(path.join(dir, 'src'), { recursive: true });
  fs.writeFileSync(path.join(dir, 'src', 'lib.rs'), 'pub fn seed() {}\n');
  fs.writeFileSync(path.join(dir, '.gitignore'), '.build/\n');
  git(['add', '.']);
  git(['commit', '--quiet', '-m', 'seed']);
  return dir;
}

function startDaemon(cwd) {
  return new Promise((resolve, reject) => {
    const child = spawn(BIN, ['ui', '--ade-handshake', '--port', '0', '--cwd', cwd], {
      cwd,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let buffer = '';
    let stderr = '';
    const timer = setTimeout(() => reject(new Error(`daemon handshake timeout: ${stderr}`)), 10000);
    child.stdout.setEncoding('utf8');
    child.stderr.setEncoding('utf8');
    child.stderr.on('data', (chunk) => {
      stderr += chunk;
    });
    child.stdout.on('data', (chunk) => {
      buffer += chunk;
      const newline = buffer.indexOf('\n');
      if (newline === -1) return;
      clearTimeout(timer);
      const line = buffer.slice(0, newline).trim();
      try {
        const handshake = JSON.parse(line);
        if (!handshake.port || !handshake.token) {
          reject(new Error(`invalid handshake: ${line}`));
          return;
        }
        resolve({ child, port: handshake.port, token: handshake.token, url: handshake.url });
      } catch (err) {
        reject(new Error(`bad handshake line ${line}: ${err.message}`));
      }
    });
    child.on('error', (err) => {
      clearTimeout(timer);
      reject(err);
    });
    child.on('exit', (code) => {
      clearTimeout(timer);
      reject(new Error(`daemon exited early code=${code} stderr=${stderr}`));
    });
  });
}

async function fetchHtml(port, token) {
  const res = await fetch(`http://127.0.0.1:${port}/ade`, {
    headers: { Origin: `http://127.0.0.1:${port}` },
  });
  assert.equal(res.status, 200);
  const html = await res.text();
  assert.ok(html.includes(token), 'page should embed the bootstrap token');
  return { html, headers: res.headers };
}

function createDom(html) {
  const document = new Document();
  const tagRe = /<([a-zA-Z][a-zA-Z0-9-]*)\b([^>]*)>/g;
  let match;
  while ((match = tagRe.exec(html)) !== null) {
    const tag = match[1];
    const attrs = match[2];
    const idMatch = /\bid="([^"]+)"/.exec(attrs);
    if (!idMatch) continue;
    const id = idMatch[1];
    if (document.ids.has(id)) continue;
    const element = document.createElement(tag);
    const attrRe = /([a-zA-Z_:][-a-zA-Z0-9_:.]*)(?:\s*=\s*"([^"]*)")?/g;
    let attr;
    while ((attr = attrRe.exec(attrs)) !== null) {
      if (attr[1] === 'id') continue;
      element.setAttribute(attr[1], attr[2] !== undefined ? attr[2] : '');
    }
    document.ids.set(id, element);
    document.body.appendChild(element);
  }
  for (const id of ['completion-model-select', 'completion-mode-select', 'enhance-strategy-select']) {
    const select = document.getElementById(id);
    if (!select) continue;
    select.value = id === 'enhance-strategy-select' ? 'local_template' : '';
  }
  return document;
}

async function main() {
  const repo = makeTempRepo();
  let daemon;
  const cleanup = [];
  let failures = 0;

  try {
    daemon = await startDaemon(repo);
    const { port, token } = daemon;
    const origin = `http://127.0.0.1:${port}`;
    const htmlInfo = await fetchHtml(port, token);
    const document = createDom(htmlInfo.html);

    const requests = [];
    const timers = new Set();
    const intervals = new Set();
    cleanup.push(() => {
      for (const handle of timers) clearTimeout(handle);
      for (const handle of intervals) clearInterval(handle);
    });
    let activePageRequests = 0;
    let activeAi = 0;
    let maxActiveAi = 0;
    let aiDelay = { count: 0, ms: 0 };
    const windowListeners = new Map();

    const delayWithAbort = (ms, signal) =>
      new Promise((resolve, reject) => {
        if (signal && signal.aborted) {
          reject(new DOMException('Aborted', 'AbortError'));
          return;
        }
        let timer = null;
        const cleanupDelay = () => {
          if (timer) clearTimeout(timer);
          if (signal) signal.removeEventListener('abort', onAbort);
        };
        const onAbort = () => {
          cleanupDelay();
          reject(new DOMException('Aborted', 'AbortError'));
        };
        timer = setTimeout(() => {
          cleanupDelay();
          resolve();
        }, ms);
        if (signal) signal.addEventListener('abort', onAbort, { once: true });
      });

    const bridgeFetch = async (input, options = {}) => {
      const apiPath = typeof input === 'string' ? input : input.url;
      const method = String(options.method || 'GET').toUpperCase();
      const headers = { ...(options.headers || {}) };
      headers.Origin = origin;
      const body = options.body === undefined ? undefined : String(options.body);
      const record = {
        path: apiPath,
        method,
        headers,
        body,
        startedAt: Date.now(),
        endedAt: null,
        aborted: false,
        completed: false,
        status: null,
        isAiComplete: method === 'POST' && apiPath.split('?')[0] === '/api/ade/prompt/complete',
      };
      requests.push(record);
      activePageRequests += 1;
      let delayMs = 0;
      if (record.isAiComplete && aiDelay.count > 0) {
        aiDelay.count -= 1;
        delayMs = aiDelay.ms;
      }
      let markedActive = false;
      if (record.isAiComplete) {
        activeAi += 1;
        if (activeAi > maxActiveAi) maxActiveAi = activeAi;
        markedActive = true;
      }
      const release = () => {
        activePageRequests -= 1;
        if (markedActive) {
          activeAi -= 1;
          markedActive = false;
        }
      };
      const url = `${origin}${apiPath}`;
      const pageSignal = options.signal;
      let realPromise;
      if (delayMs > 0) {
        // Still issue the real daemon request, but hold the response to simulate a slow model.
        realPromise = fetch(url, { method, headers, body }).catch((err) => ({ __error: err }));
      } else {
        realPromise = fetch(url, { method, headers, body, signal: pageSignal });
      }
      try {
        if (delayMs > 0) {
          await delayWithAbort(delayMs, pageSignal);
          const res = await realPromise;
          if (res && res.__error) throw res.__error;
          record.status = res.status;
          record.completed = true;
          record.endedAt = Date.now();
          release();
          return res;
        }
        const res = await realPromise;
        record.status = res.status;
        record.completed = true;
        record.endedAt = Date.now();
        release();
        return res;
      } catch (err) {
        if (pageSignal && pageSignal.aborted) record.aborted = true;
        record.endedAt = Date.now();
        release();
        throw err;
      }
    };

    const sandbox = {
      document,
      console,
      fetch: bridgeFetch,
      AbortController,
      DOMException,
      URLSearchParams,
      CustomEvent: class CustomEvent {
        constructor(type, init) {
          this.type = type;
          this.detail = init && init.detail;
        }
      },
      Element,
      matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }),
      setTimeout: (fn, ms, ...args) => {
        const handle = setTimeout(() => {
          timers.delete(handle);
          fn(...args);
        }, ms);
        timers.add(handle);
        return handle;
      },
      clearTimeout: (handle) => {
        timers.delete(handle);
        clearTimeout(handle);
      },
      setInterval: (fn, ms, ...args) => {
        const handle = setInterval(fn, ms, ...args);
        handle.unref();
        intervals.add(handle);
        return handle;
      },
      clearInterval: (handle) => {
        intervals.delete(handle);
        clearInterval(handle);
      },
    };
    sandbox.window = sandbox;
    sandbox.self = sandbox;
    sandbox.globalThis = sandbox;
    sandbox.addEventListener = (type, fn) => {
      if (!windowListeners.has(type)) windowListeners.set(type, []);
      windowListeners.get(type).push(fn);
    };
    sandbox.removeEventListener = (type, fn) => {
      const list = windowListeners.get(type);
      if (!list) return;
      const index = list.indexOf(fn);
      if (index >= 0) list.splice(index, 1);
    };
    sandbox.dispatchEvent = (event) => {
      for (const listener of windowListeners.get(event.type) || []) listener.call(sandbox, event);
      return true;
    };

    const context = vm.createContext(sandbox);
    const scriptRe = /<script\b[^>]*>([\s\S]*?)<\/script>/gi;
    let scriptMatch;
    let scripts = 0;
    while ((scriptMatch = scriptRe.exec(htmlInfo.html)) !== null) {
      vm.runInContext(scriptMatch[1], context, { filename: `ade-page-script-${scripts}.js` });
      scripts += 1;
    }
    assert.ok(scripts >= 1, 'expected at least one executable script in /ade');
    const evalCtx = (code) => vm.runInContext(code, context);

    // Stop the background 3s poller from clobbering explicitly injected state.
    for (const handle of intervals) clearInterval(handle);
    intervals.clear();

    await waitFor(
      () => evalCtx('state.repoMap.length') > 0 && activePageRequests === 0,
      8000,
      'workbench bootstrap (bootstrap/state/map)'
    );
    await sleep(50);

    const aiReqsSince = (index) => requests.slice(index).filter((item) => item.isAiComplete);
    const typeText = (element, text) => {
      element.value = text;
      element.setSelectionRange(text.length, text.length);
      fire(element, 'input');
    };
    const daemonGet = async (apiPath) => {
      const res = await fetch(`${origin}${apiPath}`, { headers: { Origin: origin } });
      assert.equal(res.status, 200, `GET ${apiPath}`);
      return res.json();
    };
    const daemonPost = async (apiPath, payload) => {
      const res = await fetch(`${origin}${apiPath}`, {
        method: 'POST',
        headers: {
          Origin: origin,
          'Content-Type': 'application/json',
          'X-Ext-Models-Action': 'ade',
          'X-Ext-Models-Token': token,
        },
        body: JSON.stringify(payload),
      });
      const text = await res.text();
      assert.ok(res.status < 300, `POST ${apiPath} -> ${res.status}: ${text}`);
      return text ? JSON.parse(text) : null;
    };

    const runTest = async (name, fn) => {
      try {
        await fn();
        console.log(`ok - ${name}`);
      } catch (err) {
        failures += 1;
        console.log(`not ok - ${name}`);
        console.log(`  ${err && err.stack ? err.stack.split('\n').slice(0, 4).join('\n  ') : err}`);
      }
    };

    // 1. Mode A (default local) has zero hidden token tax.
    await runTest('mode A local completion sends zero /api/ade/prompt/complete requests', async () => {
      assert.equal(evalCtx('state.completionMode'), 'local');
      const startIndex = requests.length;
      const input = document.getElementById('composer-input');
      typeText(input, 'refactor @src');
      assert.ok(
        document.getElementById('ghost-preview').textContent.includes('lib.rs'),
        'local @ completion should propose repo file ghost text'
      );
      assert.equal(document.getElementById('ac-popup').hidden, false);
      await sleep(80);
      typeText(input, 'hello world plain prompt');
      await sleep(750);
      assert.equal(aiReqsSince(startIndex).length, 0, 'mode A must never call prompt/complete');
      assert.equal(
        requests.slice(startIndex).filter((r) => r.path.startsWith('/api/ade/prompt/complete')).length,
        0
      );
      assert.match(document.getElementById('completion-status-badge').textContent, /本地 0-Token 就绪/);
    });

    // 2. Mode B (ai_assist): 600ms debounce, AbortController cancellation, 1.5s timeout fallback.
    await runTest('mode B ai_assist debounces, aborts in-flight requests, and times out to local', async () => {
      const toggle = document.getElementById('completion-mode-toggle');
      fire(toggle, 'click');
      await waitFor(() => evalCtx('state.completionMode') === 'ai_assist', 2000, 'ai_assist state');
      await waitFor(async () => {
        const prefs = await daemonGet('/api/ade/preferences');
        return prefs.completion_mode === 'ai_assist';
      }, 3000, 'persisted ai_assist preference');
      assert.equal(toggle.getAttribute('aria-pressed'), 'true');

      // Keep the real daemon request path exercised while preventing an external LLM spawn
      // (the frontend state remains ai_assist and still issues /api/ade/prompt/complete).
      await daemonPost('/api/ade/preferences', { completion_mode: 'local' });

      evalCtx('abortInFlightAiCompletion()');
      const input = document.getElementById('composer-input');

      // 2a. Rapid 10 characters at 30ms interval -> exactly one request after 600ms idle.
      const debounceIndex = requests.length;
      input.value = '';
      const rapid = 'fix the bu';
      let lastKeyAt = 0;
      for (let index = 0; index < rapid.length; index += 1) {
        input.value = rapid.slice(0, index + 1);
        input.setSelectionRange(input.value.length, input.value.length);
        fire(input, 'input');
        lastKeyAt = Date.now();
        if (index < rapid.length - 1) await sleep(30);
      }
      await sleep(250);
      assert.equal(aiReqsSince(debounceIndex).length, 0, 'no request before 600ms debounce expires');
      await waitFor(() => aiReqsSince(debounceIndex).length >= 1, 1200, 'debounced ai_assist request');
      const debounced = aiReqsSince(debounceIndex);
      assert.equal(debounced.length, 1, 'rapid typing must coalesce into one request');
      const delta = debounced[0].startedAt - lastKeyAt;
      assert.ok(delta >= 550 && delta <= 1100, `debounce delay was ${delta}ms`);
      await waitFor(() => debounced[0].endedAt !== null, 4000, 'debounced request settle');
      assert.equal(aiReqsSince(debounceIndex).length, 1);

      // 2b. New keystroke aborts the old in-flight request; only one AI request is active at a time.
      evalCtx('abortInFlightAiCompletion()');
      const abortIndex = requests.length;
      maxActiveAi = 0;
      aiDelay = { count: 1, ms: 2500 };
      input.value = 'hello world';
      input.setSelectionRange(input.value.length, input.value.length);
      fire(input, 'input');
      await waitFor(() => aiReqsSince(abortIndex).length >= 1, 1400, 'delayed ai request start');
      const first = aiReqsSince(abortIndex)[0];
      assert.equal(first.aborted, false);
      assert.equal(first.completed, false);
      await sleep(100);
      input.value += '!';
      input.setSelectionRange(input.value.length, input.value.length);
      fire(input, 'input');
      await waitFor(() => first.aborted === true, 600, 'old in-flight request abort');
      assert.equal(first.completed, false);
      await waitFor(() => aiReqsSince(abortIndex).length >= 2, 1400, 'second ai request after new key');
      const second = aiReqsSince(abortIndex)[1];
      await waitFor(() => second.endedAt !== null, 4000, 'second ai request settle');
      assert.equal(second.aborted, false);
      assert.equal(second.completed, true);
      assert.equal(second.status, 200);
      assert.ok(second.startedAt >= first.endedAt, 'new request started after old was cancelled');
      assert.equal(maxActiveAi, 1, 'at most one AI completion request may be in flight');
      assert.equal(aiReqsSince(abortIndex).length, 2);

      // 2c. Slow response triggers the 1.5s timeout guard and falls back to local completion.
      evalCtx('abortInFlightAiCompletion()');
      const timeoutIndex = requests.length;
      aiDelay = { count: 1, ms: 3500 };
      input.value = 'fix parser now';
      input.setSelectionRange(input.value.length, input.value.length);
      fire(input, 'input');
      await waitFor(() => aiReqsSince(timeoutIndex).length >= 1, 1400, 'timeout request start');
      const slow = aiReqsSince(timeoutIndex)[0];
      await waitFor(() => slow.endedAt !== null, 3200, '1.5s timeout abort');
      assert.equal(slow.aborted, true);
      const duration = slow.endedAt - slow.startedAt;
      assert.ok(duration >= 1350 && duration <= 2300, `timeout fired after ${duration}ms`);
      await waitFor(
        () => /超时回退本地/.test(document.getElementById('completion-status-badge').textContent),
        800,
        'timeout fallback badge'
      );
      assert.ok(
        document.getElementById('ghost-preview').textContent.length > 0,
        'timeout fallback should surface local ghost text'
      );
      assert.equal(aiReqsSince(timeoutIndex).length, 1);
      evalCtx('abortInFlightAiCompletion()');
      aiDelay = { count: 0, ms: 0 };
    });

    // 3a. Quick/Plan mode switch and plan write gate.
    await runTest('Quick/Plan mode switch updates gate, send button, and persisted preference', async () => {
      const planBtn = document.getElementById('mode-plan-btn');
      const quickBtn = document.getElementById('mode-quick-btn');
      fire(planBtn, 'click');
      await waitFor(() => evalCtx('state.mode') === 'plan', 1000, 'plan mode');
      await waitFor(async () => (await daemonGet('/api/ade/preferences')).active_tier === 'plan', 3000, 'persisted plan tier');
      assert.equal(document.getElementById('plan-gate-banner').hidden, false);
      assert.equal(document.getElementById('btn-send').disabled, true);
      assert.equal(planBtn.getAttribute('aria-pressed'), 'true');

      const editor = document.getElementById('plan-editor');
      editor.value = 'edited plan without approval';
      fire(editor, 'input');
      assert.equal(evalCtx('state.plan.dirtyLocal'), true);
      assert.match(document.getElementById('plan-approval-badge').textContent, /审批已失效|编辑后审批已失效/);
      assert.match(document.getElementById('plan-gate-text').textContent, /原审批已失效|编辑后审批已失效/);

      fire(quickBtn, 'click');
      await waitFor(() => evalCtx('state.mode') === 'quick', 1000, 'quick mode');
      await waitFor(async () => (await daemonGet('/api/ade/preferences')).active_tier === 'quick', 3000, 'persisted quick tier');
      assert.equal(document.getElementById('plan-gate-banner').hidden, true);
      assert.equal(document.getElementById('btn-send').disabled, false);
    });

    // 3b. Five-element evidence card from real daemon state.
    await runTest('five-element evidence card renders from real daemon workflow state', async () => {
      const adeDir = path.join(repo, '.git', 'ade');
      fs.mkdirSync(adeDir, { recursive: true, mode: 0o700 });
      const envelope = {
        schema_version: 1,
        rev: 1,
        updated_at_ms: Date.now(),
        recent_request_ids: [],
        payload: {
          active_tier: 'quick',
          quick_tasks: [
            {
              id: 'quick-demo',
              title: 'Demo quick task',
              prompt: 'demo',
              scope: { allowed_paths: ['src'], protected_paths: [], enforce: true },
              verify_command: 'cargo test',
              status: 'done',
              worker_pid: null,
              session_id: null,
              patch_path: null,
              evidence: {
                todo_id: 'quick-demo',
                plan_rev: 0,
                base_tree_oid: 'tree-demo',
                changed_files_stat: [{ path: 'src/lib.rs', additions: 2, deletions: 1 }],
                executed_command: 'cargo test',
                exit_code: 0,
                output_tail: 'ok tail output',
                patch_sha256: 'deadbeef',
                open_risks_and_untested: ['boundary risk one', 'untested branch'],
                verified_at_ms: 123,
              },
              fix_attempts: 0,
              max_fix_attempts: 2,
              created_at_ms: 1,
              updated_at_ms: 2,
            },
          ],
          plan: null,
        },
      };
      const workflowPath = path.join(adeDir, 'workflow.json');
      fs.writeFileSync(workflowPath, JSON.stringify(envelope), { mode: 0o600 });
      fs.chmodSync(workflowPath, 0o600);

      await evalCtx('syncIncrementalState(true)');
      const body = document.body;
      const cards = findAll(body, (node) => node.dataset.testid === 'evidence-card');
      assert.equal(cards.length, 1, 'evidence card should render');
      const card = cards[0];
      assert.equal(card.dataset.taskId, 'quick-demo');

      const riskBanner = findAll(card, (node) => node.dataset.testid === 'open-risks-banner')[0];
      assert.ok(riskBanner, 'open-risks-banner must exist');
      assert.equal(card.firstElementChild, riskBanner, 'open-risks-banner must be pinned first');
      assert.match(riskBanner.textContent, /open_risks_and_untested/);
      assert.match(riskBanner.textContent, /boundary risk one/);
      assert.match(riskBanner.textContent, /untested branch/);

      const violations = [];
      const fileRows = findAll(card, (node) => node.classList.contains('file-diff-row'));
      if (
        !fileRows.some(
          (row) =>
            row.textContent.includes('src/lib.rs') &&
            row.textContent.includes('+2') &&
            row.textContent.includes('-1')
        )
      ) {
        violations.push(
          `element 1 changed files missing path/±stats; rows=${JSON.stringify(fileRows.map((r) => r.textContent))}`
        );
      }
      const commandRows = findAll(card, (node) => node.classList.contains('cmd-row'));
      if (!commandRows.some((row) => row.textContent.includes('cargo test'))) {
        violations.push(
          `element 2 executed command missing; rows=${JSON.stringify(commandRows.map((r) => r.textContent))}`
        );
      }
      const cardText = card.textContent;
      if (!/Exit 0/.test(cardText)) violations.push('element 3 exit code missing');
      if (!/ok tail output/.test(cardText)) violations.push('element 3 tail log missing');
      if (!/deadbeef/.test(cardText)) violations.push('element 4 patch sha missing');

      const blindBtn = findAll(card, (node) => node.dataset.testid === 'btn-blind-review')[0];
      if (!blindBtn) violations.push('btn-blind-review missing');
      else {
        if (blindBtn.disabled) violations.push('btn-blind-review must be enabled');
        if (blindBtn.dataset.taskId !== 'quick-demo') violations.push('btn-blind-review taskId mismatch');
        if (blindBtn.dataset.patchSha !== 'deadbeef') violations.push('btn-blind-review patchSha mismatch');
      }
      assert.equal(violations.length, 0, violations.join('; '));
    });

    // 4. Mermaid 400ms debounce and per-block fault isolation.
    await runTest('Mermaid renders after 400ms debounce and isolates a broken block', async () => {
      const messageContent = [
        'Hello normal paragraph.',
        '',
        '```mermaid',
        'flowchart TD',
        '  A[Start] --> B[End]',
        '```',
        '',
        'Middle intact text.',
        '',
        '```mermaid',
        'flowchart TD',
        '  A[Broken --> B',
        '```',
        '',
        'Tail normal text.',
      ].join('\n');
      evalCtx(
        `applyIncomingPayload(${JSON.stringify({
          room: {
            room_id: 'workspace',
            participants: [],
            messages: [
              {
                id: 'msg-mmd-1',
                root_message_id: 'msg-mmd-1',
                sender: 'lead',
                content: messageContent,
                timestamp_ms: 1,
              },
            ],
          },
        })})`
      );
      evalCtx('renderRoom()');
      const roomBox = document.getElementById('room-messages');
      const pendingNow = findAll(roomBox, (node) => node.classList.contains('mermaid-pending'));
      assert.equal(pendingNow.length, 2, 'both mermaid blocks start debounced/pending');
      assert.equal(
        findAll(roomBox, (node) => node.classList.contains('mermaid-svg')).length,
        0,
        'no diagram may render before the 400ms debounce'
      );

      await waitFor(
        () => findAll(roomBox, (node) => node.classList.contains('mermaid-pending')).length === 0,
        2000,
        'mermaid debounce settle'
      );
      const svgs = findAll(roomBox, (node) => node.classList.contains('mermaid-svg'));
      assert.equal(svgs.length, 1, 'valid mermaid block must render an SVG');
      assert.ok(svgs[0].textContent.includes('Start') && svgs[0].textContent.includes('End'));
      assert.ok(svgs[0].childNodes.length > 0);

      const fallbacks = findAll(roomBox, (node) => node.dataset.testid === 'mermaid-fallback');
      assert.equal(fallbacks.length, 1, 'broken mermaid block must render raw fallback');
      assert.match(fallbacks[0].textContent, /A\[Broken --> B/);
      assert.match(fallbacks[0].textContent, /flowchart TD/);

      const roomText = roomBox.textContent;
      assert.match(roomText, /Hello normal paragraph\./);
      assert.match(roomText, /Middle intact text\./);
      assert.match(roomText, /Tail normal text\./);
      assert.equal(findAll(roomBox, (node) => node.classList.contains('mermaid-block')).length, 2);
    });
  } finally {
    for (const handle of cleanup) {
      try {
        handle();
      } catch {
        /* best-effort teardown */
      }
    }
    if (daemon && daemon.child) {
      try {
        daemon.child.kill();
      } catch {
        /* ignore */
      }
    }
    try {
      fs.rmSync(repo, { recursive: true, force: true });
    } catch {
      /* ignore */
    }
  }
  console.log(failures === 0 ? 'ALL UI TESTS PASSED' : `UI TEST FAILURES: ${failures}`);
  process.exit(failures === 0 ? 0 : 1);
}

main().catch((err) => {
  console.error(err && err.stack ? err.stack : err);
  process.exit(1);
});

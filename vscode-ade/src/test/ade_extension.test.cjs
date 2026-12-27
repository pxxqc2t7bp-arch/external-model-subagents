'use strict';

const { test } = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const Module = require('node:module');

// --- Minimal vscode host mock (installed before requiring compiled extension modules) ---
const disposable = () => ({ dispose() {} });
const vscodeMock = {
  window: {
    activeTextEditor: undefined,
    onDidChangeActiveTextEditor: () => disposable(),
    showInformationMessage: async () => undefined,
    showErrorMessage: async () => undefined,
    showInputBox: async () => undefined,
    showTextDocument: async () => ({ revealRange() {} }),
  },
  workspace: {
    workspaceFolders: [],
    textDocuments: [],
    onDidSaveTextDocument: () => disposable(),
    onDidChangeTextDocument: () => disposable(),
    onDidRenameFiles: () => disposable(),
    onDidDeleteFiles: () => disposable(),
    createFileSystemWatcher: () => ({
      onDidChange() {},
      onDidCreate() {},
      dispose() {},
    }),
    getConfiguration: () => ({
      inspect: () => ({}),
      get: (_key, fallback) => fallback,
    }),
    openTextDocument: async (uri) => ({ uri, lineCount: 0 }),
  },
  commands: {
    executeCommand: async () => undefined,
  },
  Uri: {
    file: (fsPath) => ({
      scheme: 'file',
      fsPath,
      path: fsPath,
      toString: () => `file://${fsPath}`,
    }),
    from: (value) => ({
      ...value,
      toString: () => `${value.scheme}:${value.path}`,
    }),
  },
  EventEmitter: class EventEmitter {
    constructor() {
      this.event = () => disposable();
    }
    fire() {}
    dispose() {}
  },
  Range: class Range {
    constructor(start, end) {
      this.start = start;
      this.end = end;
    }
  },
  Position: class Position {
    constructor(line, character) {
      this.line = line;
      this.character = character;
    }
  },
  RelativePattern: class RelativePattern {
    constructor(folder, pattern) {
      this.folder = folder;
      this.pattern = pattern;
    }
  },
  ViewColumn: { One: 1 },
  TextEditorRevealType: { InCenter: 2 },
};

const originalLoad = Module._load;
Module._load = function patchedLoad(request, parent, isMain) {
  if (request === 'vscode') return vscodeMock;
  return originalLoad.call(this, request, parent, isMain);
};

const patchDiff = require('../../out/patchDiff.js');
const webviewHost = require('../../out/webviewHost.js');
const lspSync = require('../../out/lspSync.js');
const { DaemonClient } = require('../../out/daemonClient.js');

const REPO_ROOT = path.resolve(__dirname, '..', '..', '..');
const BIN_PATH = path.join(REPO_ROOT, 'target', 'debug', 'ext-models-mcp');

function git(dir, args) {
  return execFileSync(
    'git',
    [
      '-C',
      dir,
      '-c',
      'user.name=ADE Test',
      '-c',
      'user.email=ade@test.invalid',
      '-c',
      'commit.gpgsign=false',
      ...args,
    ],
    { encoding: 'utf8' }
  ).trim();
}

function makeTempRepo(prefix) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  git(dir, ['init', '--quiet']);
  fs.mkdirSync(path.join(dir, 'src'), { recursive: true });
  fs.writeFileSync(path.join(dir, 'src', 'lib.rs'), 'pub fn seed() {}\n');
  fs.writeFileSync(path.join(dir, '.gitignore'), '.build/\n');
  git(dir, ['add', '.']);
  git(dir, ['commit', '--quiet', '-m', 'seed']);
  return dir;
}

test('applyUnifiedDiffToContent: single-file line change', () => {
  const base = 'alpha\nbeta\ngamma\n';
  const patch = [
    '--- a/src/a.txt',
    '+++ b/src/a.txt',
    '@@ -1,3 +1,3 @@',
    ' alpha',
    '-beta',
    '+BETA',
    ' gamma',
    '',
  ].join('\n');
  assert.equal(
    patchDiff.applyUnifiedDiffToContent(base, patch, 'src/a.txt'),
    'alpha\nBETA\ngamma\n'
  );
  // Unrelated target path leaves content untouched.
  assert.equal(patchDiff.applyUnifiedDiffToContent(base, patch, 'src/other.txt'), base);
  // Normalized target path (leading ./ and backslashes) still resolves.
  assert.equal(
    patchDiff.applyUnifiedDiffToContent(base, patch, './src\\a.txt'),
    'alpha\nBETA\ngamma\n'
  );
  assert.equal(patchDiff.normalizeRelPath('./src\\nested/../file.txt'), 'src/nested/../file.txt');
});

test('applyUnifiedDiffToContent: multi-file patch filters by target path', () => {
  const patch = [
    'diff --git a/src/a.txt b/src/a.txt',
    '--- a/src/a.txt',
    '+++ b/src/a.txt',
    '@@ -1 +1 @@',
    '-old-a',
    '+new-a',
    'diff --git a/src/b.txt b/src/b.txt',
    '--- a/src/b.txt',
    '+++ b/src/b.txt',
    '@@ -1,2 +1,2 @@',
    ' keep',
    '-old-b',
    '+new-b',
    '',
  ].join('\n');
  assert.equal(
    patchDiff.applyUnifiedDiffToContent('old-a\n', patch, 'src/a.txt'),
    'new-a\n'
  );
  assert.equal(
    patchDiff.applyUnifiedDiffToContent('keep\nold-b\n', patch, 'src/b.txt'),
    'keep\nnew-b\n'
  );
  assert.equal(
    patchDiff.applyUnifiedDiffToContent('keep\nold-b\n', patch, 'src/c.txt'),
    'keep\nold-b\n'
  );
});

test('applyUnifiedDiffToContent: /dev/null creates a new file', () => {
  const patch = [
    'diff --git a/src/new.txt b/src/new.txt',
    'new file mode 100644',
    '--- /dev/null',
    '+++ b/src/new.txt',
    '@@ -0,0 +1,2 @@',
    '+hello',
    '+world',
    '',
  ].join('\n');
  assert.equal(
    patchDiff.applyUnifiedDiffToContent('', patch, 'src/new.txt'),
    'hello\nworld\n'
  );
  assert.equal(patchDiff.applyUnifiedDiffToContent('existing\n', patch, 'src/other.txt'), 'existing\n');
});

test('applyUnifiedDiffToContent: file deletion and line deletion', () => {
  const deleteFile = [
    'diff --git a/src/gone.txt b/src/gone.txt',
    'deleted file mode 100644',
    '--- a/src/gone.txt',
    '+++ /dev/null',
    '@@ -1 +0,0 @@',
    '-goodbye',
    '',
  ].join('\n');
  assert.equal(patchDiff.applyUnifiedDiffToContent('goodbye\n', deleteFile, 'src/gone.txt'), '');

  const deleteLine = [
    '--- a/src/keep.txt',
    '+++ b/src/keep.txt',
    '@@ -1,3 +1,2 @@',
    ' first',
    '-second',
    ' third',
    '',
  ].join('\n');
  assert.equal(
    patchDiff.applyUnifiedDiffToContent('first\nsecond\nthird\n', deleteLine, 'src/keep.txt'),
    'first\nthird\n'
  );
});

test('applyUnifiedDiffToContent: context mismatch throws', () => {
  const patch = [
    '--- a/src/a.txt',
    '+++ b/src/a.txt',
    '@@ -1,3 +1,3 @@',
    ' alpha',
    '-not-present',
    '+replacement',
    ' omega',
    '',
  ].join('\n');
  assert.throws(
    () => patchDiff.applyUnifiedDiffToContent('alpha\nbeta\nomega\n', patch, 'src/a.txt'),
    /Patch hunk mismatch/
  );
});

test('webviewHost: CSP nonce injection and vscode host mode', () => {
  const raw = [
    '<!doctype html><html><head>',
    '<meta http-equiv="Content-Security-Policy" content="default-src \'none\'; script-src \'unsafe-inline\'">',
    '<script nonce="old-nonce">window.one = 1;</script>',
    '<script>window.two = 2;</script>',
    '</head><body></body></html>',
  ].join('\n');
  const nonce = 'fresh-nonce-123';
  const out = webviewHost.transformAdeHtmlForWebview(raw, nonce);
  assert.ok(out.includes(`script-src 'nonce-${nonce}'`), 'CSP must bind script-src to the nonce');
  assert.ok(!out.includes("script-src 'unsafe-inline'"), 'CSP must not allow unsafe-inline scripts');
  assert.ok(out.includes(`<script nonce="${nonce}">window.__ADE_HOST_MODE__ = "vscode";</script>`));
  assert.ok(!out.includes('nonce="old-nonce"'), 'stale nonce must be stripped');
  assert.ok(!out.includes('<script>window.two'), 'un-nonced scripts must receive the nonce');
  assert.ok(out.includes(`<script nonce="${nonce}">window.one = 1;</script>`));
  const scripts = [...out.matchAll(/<script\b[^>]*>/gi)].map((m) => m[0]);
  assert.equal(scripts.length, 3);
  for (const tag of scripts) {
    assert.ok(tag.includes(`nonce="${nonce}"`), `script tag missing nonce: ${tag}`);
  }
  const headIdx = out.indexOf('<head>');
  const injectIdx = out.indexOf('window.__ADE_HOST_MODE__');
  assert.ok(injectIdx > headIdx, 'host mode injection must be placed inside head');

  assert.equal(webviewHost.isSensitiveCredentialPath('.env'), true);
  assert.equal(webviewHost.isSensitiveCredentialPath('config/.env.local'), true);
  assert.equal(webviewHost.isSensitiveCredentialPath('keys/id_rsa'), true);
  assert.equal(webviewHost.isSensitiveCredentialPath('.ssh/id_ed25519'), true);
  assert.equal(webviewHost.isSensitiveCredentialPath('tls/server.pem'), true);
  assert.equal(webviewHost.isSensitiveCredentialPath('src/credentials.json'), true);
  assert.equal(webviewHost.isSensitiveCredentialPath('src/environment.rs'), false);
});

test('webviewHost: active context selection is empty for sensitive paths', async () => {
  const workspaceRoot = path.resolve(os.tmpdir(), 'ade-vscode-mock-workspace');
  vscodeMock.workspace.workspaceFolders = [{ uri: { fsPath: workspaceRoot } }];
  vscodeMock.window.activeTextEditor = undefined;
  const daemonClient = { getWorkspaceRoot: () => workspaceRoot };
  const output = { appendLine() {} };
  const provider = new webviewHost.AdeWorkbenchViewProvider(
    daemonClient,
    { openPatchDiff: async () => {} },
    { syncHotspotReferences: async () => [] },
    output
  );
  const messages = [];
  const webview = {
    postMessage: async (msg) => {
      messages.push(msg);
      return true;
    },
  };
  const makeEditor = (relPath, text, version = 1) => {
    const fsPath = path.join(workspaceRoot, ...relPath.split('/'));
    const selection = { isEmpty: false, active: { line: 4, character: 2 } };
    return {
      selection,
      document: {
        uri: { scheme: 'file', fsPath },
        isClosed: false,
        version,
        getText: (range) => (range === selection ? text : ''),
      },
    };
  };

  try {
    for (const [relPath, secret, version] of [
      ['.env', 'API_KEY=secret-value', 3],
      ['keys/id_rsa', '-----BEGIN PRIVATE KEY-----', 7],
    ]) {
      messages.length = 0;
      vscodeMock.window.activeTextEditor = makeEditor(relPath, secret, version);
      await provider.handleGetActiveContext(webview, { reqId: `ctx-${relPath}` });
      assert.equal(messages.length, 1);
      const payload = messages[0];
      assert.equal(payload.type, 'ade:activeContext');
      assert.equal(payload.ok, true);
      assert.equal(payload.data.path, relPath);
      assert.equal(payload.data.selection, '', `${relPath} selection must be redacted to empty`);
      assert.equal(payload.data.redacted, true);
      assert.equal(payload.data.line, 5);
      assert.equal(payload.data.docVersion, version);
      assert.ok(!JSON.stringify(payload).includes(secret), 'secret text must not leak');
    }

    messages.length = 0;
    vscodeMock.window.activeTextEditor = makeEditor('src/lib.rs', 'pub fn seed() {}', 2);
    await provider.handleGetActiveContext(webview, { reqId: 'ctx-safe' });
    const safe = messages[0];
    assert.equal(safe.data.path, 'src/lib.rs');
    assert.equal(safe.data.selection, 'pub fn seed() {}');
    assert.equal(safe.data.redacted, false);
  } finally {
    provider.dispose();
  }
});

test('lspSync: flattens DocumentSymbol to 1-based tier lsp and syncs to daemon', async () => {
  const repo = makeTempRepo('ade-vscode-lsp-');
  const expectedHead = git(repo, ['rev-parse', 'HEAD']);
  const relPath = 'src/lib.rs';
  const content = 'class Outer {\n  inner() {\n    return 1;\n  }\n}\n';
  const lines = content.split('\n');
  const doc = {
    uri: { scheme: 'file', fsPath: path.join(repo, 'src', 'lib.rs'), toString: () => `file://${path.join(repo, 'src', 'lib.rs')}` },
    version: 3,
    isUntitled: false,
    isClosed: false,
    lineCount: lines.length,
    lineAt: (index) => ({ text: lines[index] || '' }),
    getText: () => content,
  };
  const symbols = [
    {
      name: 'Outer',
      kind: 4, // class
      detail: 'Outer detail',
      range: { start: { line: 0, character: 0 }, end: { line: 4, character: 1 } },
      selectionRange: { start: { line: 0, character: 6 }, end: { line: 0, character: 11 } },
      children: [
        {
          name: 'inner',
          kind: 5, // method
          detail: '',
          range: { start: { line: 1, character: 2 }, end: { line: 3, character: 3 } },
          selectionRange: { start: { line: 1, character: 2 }, end: { line: 1, character: 7 } },
          children: [],
        },
      ],
    },
  ];
  const requests = [];
  vscodeMock.workspace.workspaceFolders = [{ uri: { fsPath: repo } }];
  vscodeMock.workspace.textDocuments = [doc];
  vscodeMock.window.activeTextEditor = { document: doc };
  vscodeMock.commands.executeCommand = async (command, uri) => {
    assert.equal(command, 'vscode.executeDocumentSymbolProvider');
    assert.equal(uri, doc.uri);
    return symbols;
  };
  const daemonClient = {
    getWorkspaceRoot: () => repo,
    isRunning: () => true,
    request: async (method, apiPath, body) => {
      requests.push({ method, apiPath, body });
      return { ok: true, status: 200, data: {} };
    },
  };
  const manager = new lspSync.LspSyncManager(daemonClient, { appendLine() {} });
  try {
    const count = await manager.syncRepoMapCommand();
    assert.equal(count, 1);
    assert.equal(requests.length, 1);
    assert.equal(requests[0].method, 'POST');
    assert.equal(requests[0].apiPath, '/api/ade/map/lsp-sync');
    const payload = requests[0].body;
    assert.equal(payload.event, 'upsert');
    assert.equal(payload.head_oid, expectedHead);
    assert.equal(payload.path, relPath);
    assert.equal(payload.doc_version, 3);
    assert.equal(
      payload.content_sha256,
      crypto.createHash('sha256').update(content, 'utf8').digest('hex')
    );
    assert.deepEqual(payload.symbols, [
      {
        name: 'Outer',
        kind: 'class',
        path: relPath,
        line: 1,
        end_line: 5,
        signature: 'class Outer',
        tier: 'lsp',
      },
      {
        name: 'inner',
        kind: 'method',
        path: relPath,
        line: 2,
        end_line: 4,
        signature: 'inner()',
        tier: 'lsp',
      },
    ]);
  } finally {
    manager.dispose();
  }

  assert.equal(lspSync.resolveGitHeadOid(repo), expectedHead);
  git(repo, ['checkout', '--quiet', '--detach', 'HEAD']);
  assert.equal(lspSync.resolveGitHeadOid(repo), expectedHead);
  const nonGit = fs.mkdtempSync(path.join(os.tmpdir(), 'ade-vscode-nongit-'));
  try {
    assert.equal(lspSync.resolveGitHeadOid(nonGit), '');
  } finally {
    fs.rmSync(nonGit, { recursive: true, force: true });
  }
  fs.rmSync(repo, { recursive: true, force: true });
});

test('lspSync: symbolKindToString maps VS Code SymbolKind numbers', () => {
  assert.equal(lspSync.symbolKindToString(4), 'class');
  assert.equal(lspSync.symbolKindToString(5), 'method');
  assert.equal(lspSync.symbolKindToString(11), 'function');
  assert.equal(lspSync.symbolKindToString(13), 'constant');
  assert.equal(lspSync.symbolKindToString(9999), 'symbol');
});

test('daemonClient: spawns real handshake, fetches /ade, and proxies API requests', async () => {
  const repo = makeTempRepo('ade-vscode-daemon-');
  const previousBin = process.env.EXT_MODELS_BIN;
  process.env.EXT_MODELS_BIN = BIN_PATH;
  vscodeMock.workspace.workspaceFolders = [{ uri: { fsPath: repo } }];
  const client = new DaemonClient({ appendLine() {} });
  try {
    assert.equal(client.isRunning(), false);
    const handshake = await client.ensureStarted();
    assert.ok(Number.isInteger(handshake.port) && handshake.port > 0);
    assert.equal(handshake.token.length, 32);
    assert.equal(handshake.url, `http://127.0.0.1:${handshake.port}/ade`);
    assert.equal(client.isRunning(), true);
    const again = await client.ensureStarted();
    assert.equal(again.port, handshake.port);

    const page = await client.fetchHtml('/ade');
    assert.equal(page.port, handshake.port);
    assert.ok(page.html.includes(handshake.token));
    assert.ok(page.html.includes('Embedded ADE'));

    const prefs = await client.request('GET', 'api/ade/preferences');
    assert.equal(prefs.ok, true);
    assert.equal(prefs.status, 200);
    assert.equal(prefs.data.completion_mode, 'local');

    const saved = await client.request('POST', '/api/ade/preferences', {
      completion_mode: 'local',
      active_tier: 'quick',
    });
    assert.equal(saved.ok, true);
    assert.equal(saved.data.completion_mode, 'local');

    const completion = await client.request('POST', '/api/ade/prompt/complete', {
      draft: 'fix ',
      mode: 'local',
    });
    assert.equal(completion.ok, true);
    assert.equal(completion.data.llm_calls, 0);

    const missing = await client.request('POST', '/api/ade/prompt/complete', {
      draft: 'fix ',
      mode: 'local',
    });
    assert.equal(missing.status, 200);
  } finally {
    client.dispose();
    if (previousBin === undefined) delete process.env.EXT_MODELS_BIN;
    else process.env.EXT_MODELS_BIN = previousBin;
    await new Promise((resolve) => setTimeout(resolve, 120));
    fs.rmSync(repo, { recursive: true, force: true });
  }
});

test('package.json: workspace extension with zero runtime dependencies and ade-patch commands', () => {
  const pkgPath = path.join(REPO_ROOT, 'vscode-ade', 'package.json');
  const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
  assert.ok(Array.isArray(pkg.extensionKind), 'extensionKind must be an array');
  assert.ok(pkg.extensionKind.includes('workspace'), 'extensionKind must include workspace');
  assert.equal(
    Object.keys(pkg.dependencies || {}).length,
    0,
    'extension must ship zero runtime dependencies'
  );
  assert.equal(pkg.main, './out/extension.js');

  const commands = (pkg.contributes.commands || []).map((entry) => entry.command);
  for (const expected of [
    'embeddedAde.openPanel',
    'embeddedAde.openPatchDiff',
    'embeddedAde.applyPatch',
    'embeddedAde.rollbackPatch',
    'embeddedAde.syncRepoMap',
  ]) {
    assert.ok(commands.includes(expected), `missing command ${expected}`);
  }
  const editorTitle = (pkg.contributes.menus || {})['editor/title'] || [];
  const patchMenus = editorTitle.filter((entry) => entry.when === 'resourceScheme == ade-patch');
  assert.ok(
    patchMenus.some((entry) => entry.command === 'embeddedAde.applyPatch'),
    'applyPatch must be registered for ade-patch resources'
  );
  assert.ok(
    patchMenus.some((entry) => entry.command === 'embeddedAde.rollbackPatch'),
    'rollbackPatch must be registered for ade-patch resources'
  );

  const containers = pkg.contributes.viewsContainers.activitybar || [];
  assert.ok(containers.some((entry) => entry.id === 'embeddedAde'));
  const views = pkg.contributes.views.embeddedAde || [];
  assert.ok(
    views.some((entry) => entry.type === 'webview' && entry.id === 'embeddedAde.workbench'),
    'ADE workbench webview must be contributed'
  );
});

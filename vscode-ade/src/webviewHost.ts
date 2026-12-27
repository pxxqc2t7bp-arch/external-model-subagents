import * as crypto from 'node:crypto';
import * as path from 'node:path';
import type * as vscodeTypes from 'vscode';
import { DaemonClient } from './daemonClient';
import { LspSyncManager } from './lspSync';
import { AdePatchManager, normalizeRelPath } from './patchDiff';
import { getVscode } from './vscodeLoader';

async function postResult(
  webview: vscodeTypes.Webview,
  type: string,
  reqId: string | undefined,
  ok: boolean,
  extra?: Record<string, unknown>
): Promise<void> {
  if (!reqId) {
    return;
  }
  await webview.postMessage({ type, reqId, ok, ...(extra ?? {}) });
}

interface InboundWebviewMessage {
  type?: string;
  reqId?: string;
  method?: string;
  path?: string;
  body?: unknown;
  line?: number;
  column?: number;
  taskId?: string;
  task_id?: string;
  relPath?: string;
  rel_path?: string;
  patchSha?: string;
  patch_sha256?: string;
  patch_sha?: string;
  backupId?: string;
  backup_id?: string;
  patchText?: string;
  patch_text?: string;
}

const SENSITIVE_BASENAME_PATTERNS: readonly RegExp[] = [
  /^\.env(?:\..+)?$/i,
  /^\.(?:npmrc|pypirc|netrc|dockercfg)$/i,
  /^id_(?:rsa|dsa|ecdsa|ed25519)(?:\.pub)?$/i,
  /\.(?:pem|key|p12|pfx|jks|keystore)$/i,
  /(?:^|[._-])(?:credentials?|secrets?)\.(?:json|ya?ml|toml|ini|conf)$/i,
];

export function isSensitiveCredentialPath(relPath: string): boolean {
  const normalized = relPath.replace(/\\/g, '/').trim();
  if (!normalized) {
    return false;
  }
  const segments = normalized.split('/');
  const base = segments[segments.length - 1] ?? '';
  if (SENSITIVE_BASENAME_PATTERNS.some((re) => re.test(base))) {
    return true;
  }
  return segments.some((seg) => seg === '.ssh' || seg === '.aws' || seg === '.gnupg');
}

export function transformAdeHtmlForWebview(rawHtml: string, nonce: string): string {
  const cspContent = `default-src 'none'; style-src 'unsafe-inline'; script-src 'nonce-${nonce}'; img-src data:; font-src data:;`;
  const strippedCsp = rawHtml.replace(
    /<meta\b[^>]*http-equiv\s*=\s*["']Content-Security-Policy["'][^>]*>/gi,
    ''
  );

  const noncedScripts = strippedCsp.replace(/<script\b([^>]*)>/gi, (_full, attrs: string) => {
    const cleanedAttrs = attrs.replace(/\s*\bnonce\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+)/gi, '');
    return `<script nonce="${nonce}"${cleanedAttrs}>`;
  });

  const injection = [
    `<meta http-equiv="Content-Security-Policy" content="${cspContent}">`,
    `<script nonce="${nonce}">window.__ADE_HOST_MODE__ = "vscode";</script>`,
  ].join('\n');

  if (/<head\b[^>]*>/i.test(noncedScripts)) {
    return noncedScripts.replace(/<head\b[^>]*>/i, (headOpen) => `${headOpen}\n${injection}`);
  }
  return `${injection}\n${noncedScripts}`;
}

export class AdeWorkbenchViewProvider
  implements vscodeTypes.WebviewViewProvider, vscodeTypes.Disposable
{
  public static readonly viewType = 'embeddedAde.workbench';

  private sidebarView: vscodeTypes.WebviewView | null = null;
  private editorPanel: vscodeTypes.WebviewPanel | null = null;
  private lastActiveFileEditor: vscodeTypes.TextEditor | null = null;
  private readonly disposables: vscodeTypes.Disposable[] = [];

  constructor(
    private readonly daemonClient: DaemonClient,
    private readonly patchManager: AdePatchManager,
    private readonly lspSync: LspSyncManager,
    private readonly output: vscodeTypes.OutputChannel
  ) {
    const vscode = getVscode();
    if (vscode.window.activeTextEditor?.document.uri.scheme === 'file') {
      this.lastActiveFileEditor = vscode.window.activeTextEditor;
    }
    this.disposables.push(
      vscode.window.onDidChangeActiveTextEditor((editor) => {
        if (editor && editor.document.uri.scheme === 'file') {
          this.lastActiveFileEditor = editor;
        }
      })
    );
  }

  public resolveWebviewView(webviewView: vscodeTypes.WebviewView): void {
    this.sidebarView = webviewView;
    webviewView.webview.options = {
      enableScripts: true,
    };

    const msgSub = webviewView.webview.onDidReceiveMessage((raw: unknown) => {
      void this.handleWebviewMessage(webviewView.webview, raw);
    });
    webviewView.onDidDispose(() => {
      msgSub.dispose();
      if (this.sidebarView === webviewView) {
        this.sidebarView = null;
      }
    });

    void this.renderWorkbench(webviewView.webview);
  }

  public async openInEditorColumn(): Promise<void> {
    const vscode = getVscode();
    if (this.editorPanel) {
      this.editorPanel.reveal(vscode.ViewColumn.One);
      return;
    }

    const panel = vscode.window.createWebviewPanel(
      'embeddedAde.editorWorkbench',
      'Embedded ADE Workbench',
      vscode.ViewColumn.One,
      {
        enableScripts: true,
        retainContextWhenHidden: true,
      }
    );
    this.editorPanel = panel;

    const msgSub = panel.webview.onDidReceiveMessage((raw: unknown) => {
      void this.handleWebviewMessage(panel.webview, raw);
    });
    panel.onDidDispose(() => {
      msgSub.dispose();
      if (this.editorPanel === panel) {
        this.editorPanel = null;
      }
    });

    await this.renderWorkbench(panel.webview);
  }

  public dispose(): void {
    if (this.editorPanel) {
      this.editorPanel.dispose();
      this.editorPanel = null;
    }
    for (const d of this.disposables) {
      d.dispose();
    }
    this.disposables.length = 0;
  }

  private async renderWorkbench(webview: vscodeTypes.Webview): Promise<void> {
    const nonce = crypto.randomBytes(16).toString('base64url');
    try {
      const { html } = await this.daemonClient.fetchHtml('/ade');
      webview.html = transformAdeHtmlForWebview(html, nonce);
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      this.output.appendLine(`[webview] Failed to load /ade: ${message}`);
      webview.html = buildFallbackErrorHtml(message, nonce);
    }
  }

  private async handleWebviewMessage(webview: vscodeTypes.Webview, raw: unknown): Promise<void> {
    if (!raw || typeof raw !== 'object') {
      return;
    }
    const msg = raw as InboundWebviewMessage;
    switch (msg.type) {
      case 'ade:api':
        await this.handleApiProxy(webview, msg);
        return;
      case 'ade:openFile':
        await this.handleOpenFile(webview, msg);
        return;
      case 'ade:openPatchDiff':
        await this.handleOpenPatchDiff(webview, msg);
        return;
      case 'ade:applyPatch':
        await this.handleApplyPatch(webview, msg);
        return;
      case 'ade:rollbackPatch':
        await this.handleRollbackPatch(webview, msg);
        return;
      case 'ade:getActiveContext':
        await this.handleGetActiveContext(webview, msg);
        return;
      case 'ade:syncHotspotRefs':
        await this.handleSyncHotspotRefs(webview, msg);
        return;
      case 'ade:reload':
        await this.renderWorkbench(webview);
        return;
      default:
        return;
    }
  }

  private async handleApiProxy(webview: vscodeTypes.Webview, msg: InboundWebviewMessage): Promise<void> {
    const reqId = msg.reqId ?? '';
    const method = typeof msg.method === 'string' && msg.method.trim() ? msg.method : 'GET';
    const apiPath = typeof msg.path === 'string' ? msg.path : '/';

    try {
      const res = await this.daemonClient.request(method, apiPath, msg.body);
      await webview.postMessage({
        type: 'ade:apiResult',
        reqId,
        ok: res.ok,
        status: res.status,
        data: res.data,
        error: res.error,
      });
    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err);
      await webview.postMessage({
        type: 'ade:apiResult',
        reqId,
        ok: false,
        status: 502,
        data: null,
        error: errMsg,
      });
    }
  }

  private async handleOpenFile(webview: vscodeTypes.Webview, msg: InboundWebviewMessage): Promise<void> {
    const vscode = getVscode();
    const rawTarget = typeof msg.path === 'string' ? msg.path.trim() : '';
    if (!rawTarget) {
      return;
    }
    try {
      const workspaceRoot = path.resolve(this.daemonClient.getWorkspaceRoot());
      const resolved = path.isAbsolute(rawTarget)
        ? path.resolve(rawTarget)
        : path.resolve(workspaceRoot, normalizeRelPath(rawTarget));

      if (resolved !== workspaceRoot && !resolved.startsWith(`${workspaceRoot}${path.sep}`)) {
        throw new Error(`Refusing to open file outside workspace: ${rawTarget}`);
      }

      const doc = await vscode.workspace.openTextDocument(vscode.Uri.file(resolved));
      const hasLine = typeof msg.line === 'number' && Number.isFinite(msg.line);
      const lineIdx = hasLine
        ? Math.max(0, Math.min(Math.max(0, doc.lineCount - 1), Math.floor(msg.line!) - 1))
        : 0;
      const lineRange = doc.lineCount > 0 ? doc.lineAt(lineIdx).range : new vscode.Range(0, 0, 0, 0);

      let selection: vscodeTypes.Range;
      if (typeof msg.column === 'number' && Number.isFinite(msg.column)) {
        const colIdx = Math.max(0, Math.min(lineRange.end.character, Math.floor(msg.column) - 1));
        const pos = new vscode.Position(lineIdx, colIdx);
        selection = new vscode.Range(pos, pos);
      } else {
        selection = hasLine ? lineRange : new vscode.Range(0, 0, 0, 0);
      }

      const editor = await vscode.window.showTextDocument(doc, {
        viewColumn: vscode.ViewColumn.One,
        selection,
        preserveFocus: false,
      });
      if (hasLine) {
        editor.revealRange(lineRange, vscode.TextEditorRevealType.InCenter);
      }

      await postResult(webview, 'ade:openFileResult', msg.reqId, true);
    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err);
      this.output.appendLine(`[webview] ade:openFile error: ${errMsg}`);
      await postResult(webview, 'ade:openFileResult', msg.reqId, false, { error: errMsg });
    }
  }

  private async handleOpenPatchDiff(
    webview: vscodeTypes.Webview,
    msg: InboundWebviewMessage
  ): Promise<void> {
    const taskId = String(msg.taskId ?? msg.task_id ?? '').trim();
    const relPath = String(msg.relPath ?? msg.rel_path ?? msg.path ?? '').trim();
    const patchSha = String(msg.patchSha ?? msg.patch_sha256 ?? msg.patch_sha ?? '').trim();
    const patchText =
      typeof msg.patchText === 'string'
        ? msg.patchText
        : typeof msg.patch_text === 'string'
          ? msg.patch_text
          : undefined;

    try {
      if (!taskId || !relPath || !patchSha) {
        throw new Error('ade:openPatchDiff requires taskId, relPath, and patchSha');
      }
      await this.patchManager.openPatchDiff({ taskId, relPath, patchSha, patchText });
      await postResult(webview, 'ade:openPatchDiffResult', msg.reqId, true);
    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err);
      this.output.appendLine(`[webview] ade:openPatchDiff error: ${errMsg}`);
      await postResult(webview, 'ade:openPatchDiffResult', msg.reqId, false, { error: errMsg });
    }
  }

  private async handleApplyPatch(
    webview: vscodeTypes.Webview,
    msg: InboundWebviewMessage
  ): Promise<void> {
    const vscode = getVscode();
    const taskId = String(msg.taskId ?? msg.task_id ?? '').trim();
    const patchSha = String(msg.patchSha ?? msg.patch_sha256 ?? msg.patch_sha ?? '').trim();
    try {
      const res = (await vscode.commands.executeCommand(
        'embeddedAde.applyPatch',
        taskId,
        patchSha
      )) as { ok: boolean; status: number; data: unknown; error?: string };
      await webview.postMessage({
        type: 'ade:applyPatchResult',
        reqId: msg.reqId,
        taskId,
        patchSha,
        ok: res?.ok ?? false,
        status: res?.status ?? 500,
        data: res?.data ?? null,
        error: res?.error,
      });
    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err);
      await webview.postMessage({
        type: 'ade:applyPatchResult',
        reqId: msg.reqId,
        taskId,
        patchSha,
        ok: false,
        status: 500,
        data: null,
        error: errMsg,
      });
    }
  }

  private async handleRollbackPatch(
    webview: vscodeTypes.Webview,
    msg: InboundWebviewMessage
  ): Promise<void> {
    const taskId = String(msg.taskId ?? msg.task_id ?? '').trim();
    const patchSha = String(msg.patchSha ?? msg.patch_sha256 ?? msg.patch_sha ?? '').trim();
    const backupId = String(msg.backupId ?? msg.backup_id ?? '').trim();
    try {
      const res = await this.patchManager.rollbackPatch(taskId, patchSha, backupId);
      await webview.postMessage({
        type: 'ade:rollbackPatchResult',
        reqId: msg.reqId,
        taskId,
        patchSha,
        backupId,
        ok: res?.ok ?? false,
        status: res?.status ?? 500,
        data: res?.data ?? null,
        error: res?.error,
      });
    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err);
      await webview.postMessage({
        type: 'ade:rollbackPatchResult',
        reqId: msg.reqId,
        taskId,
        patchSha,
        backupId,
        ok: false,
        status: 500,
        data: null,
        error: errMsg,
      });
    }
  }

  private async handleGetActiveContext(
    webview: vscodeTypes.Webview,
    msg: InboundWebviewMessage
  ): Promise<void> {
    const directActive = getVscode().window.activeTextEditor;
    const editor =
      directActive && directActive.document.uri.scheme === 'file'
        ? directActive
        : this.lastActiveFileEditor && !this.lastActiveFileEditor.document.isClosed
          ? this.lastActiveFileEditor
          : null;

    if (!editor) {
      const emptyCtx = {
        path: null,
        selection: '',
        redacted: false,
        line: null,
        docVersion: null,
      };
      await webview.postMessage({
        type: 'ade:activeContext',
        reqId: msg.reqId,
        ok: true,
        ...emptyCtx,
        data: emptyCtx,
      });
      return;
    }

    const workspaceRoot = path.resolve(this.daemonClient.getWorkspaceRoot());
    const fileAbs = path.resolve(editor.document.uri.fsPath);
    const inWorkspace =
      fileAbs === workspaceRoot || fileAbs.startsWith(`${workspaceRoot}${path.sep}`);
    const relPath = inWorkspace
      ? path.relative(workspaceRoot, fileAbs).replace(/\\/g, '/')
      : path.basename(fileAbs);

    const redacted = !inWorkspace || isSensitiveCredentialPath(relPath);
    const selectionText =
      redacted || editor.selection.isEmpty ? '' : editor.document.getText(editor.selection);
    const cursorLine = editor.selection.active.line + 1;
    const docVersion = editor.document.version;

    const payload = {
      path: inWorkspace ? relPath : null,
      selection: selectionText,
      redacted,
      line: cursorLine,
      docVersion,
    };

    await webview.postMessage({
      type: 'ade:activeContext',
      reqId: msg.reqId,
      ok: true,
      ...payload,
      data: payload,
    });
  }

  private async handleSyncHotspotRefs(
    webview: vscodeTypes.Webview,
    msg: InboundWebviewMessage
  ): Promise<void> {
    const vscode = getVscode();
    const rawTarget = typeof msg.path === 'string' ? msg.path.trim() : '';
    const line1 = typeof msg.line === 'number' ? Math.max(1, Math.floor(msg.line)) : 1;
    const col1 = typeof msg.column === 'number' ? Math.max(1, Math.floor(msg.column)) : 1;
    try {
      const workspaceRoot = path.resolve(this.daemonClient.getWorkspaceRoot());
      const resolved = path.resolve(workspaceRoot, normalizeRelPath(rawTarget));
      if (!rawTarget || !resolved.startsWith(`${workspaceRoot}${path.sep}`)) {
        throw new Error('Invalid workspace-relative path for hotspot reference sync');
      }
      const edges = await this.lspSync.syncHotspotReferences(
        vscode.Uri.file(resolved),
        new vscode.Position(line1 - 1, col1 - 1)
      );
      await postResult(webview, 'ade:syncHotspotRefsResult', msg.reqId, true, { data: edges });
    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err);
      await postResult(webview, 'ade:syncHotspotRefsResult', msg.reqId, false, { error: errMsg });
    }
  }
}

function buildFallbackErrorHtml(errorMessage: string, nonce: string): string {
  const escaped = escapeHtml(errorMessage);
  const csp = `default-src 'none'; style-src 'unsafe-inline'; script-src 'nonce-${nonce}';`;
  return `<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta http-equiv="Content-Security-Policy" content="${csp}">
  <style>
    body {
      font-family: var(--vscode-font-family, sans-serif);
      color: var(--vscode-foreground);
      background: var(--vscode-sideBar-background, transparent);
      padding: 16px;
      line-height: 1.5;
    }
    .card {
      border: 1px solid var(--vscode-inputValidation-errorBorder, #be1100);
      border-radius: 6px;
      padding: 12px;
    }
    h3 { margin: 0 0 8px 0; font-size: 13px; }
    pre {
      white-space: pre-wrap;
      word-break: break-word;
      font-size: 12px;
      opacity: 0.9;
    }
    button {
      margin-top: 8px;
      padding: 6px 12px;
      cursor: pointer;
      color: var(--vscode-button-foreground);
      background: var(--vscode-button-background);
      border: none;
      border-radius: 4px;
    }
  </style>
</head>
<body>
  <div class="card">
    <h3>Embedded ADE Daemon Unavailable</h3>
    <pre>${escaped}</pre>
    <button id="retry-btn" type="button">Retry Connection</button>
  </div>
  <script nonce="${nonce}">
    window.__ADE_HOST_MODE__ = "vscode";
    const vscodeApi = acquireVsCodeApi();
    document.getElementById("retry-btn").addEventListener("click", () => {
      vscodeApi.postMessage({ type: "ade:reload" });
    });
  </script>
</body>
</html>`;
}

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

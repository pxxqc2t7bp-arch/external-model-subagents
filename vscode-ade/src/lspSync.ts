import * as crypto from 'node:crypto';
import * as fs from 'node:fs';
import * as path from 'node:path';
import type * as vscodeTypes from 'vscode';
import { DaemonClient } from './daemonClient';
import { getVscode } from './vscodeLoader';

export interface RepoSymbolPayload {
  name: string;
  kind: string;
  path: string;
  line: number;
  end_line: number;
  signature: string;
  tier: 'lsp';
}

export type LspSyncEventKind = 'upsert' | 'delete' | 'rename' | 'head_changed';

export interface LspSyncPayload {
  event: LspSyncEventKind;
  head_oid: string;
  path: string;
  old_path?: string;
  new_path?: string;
  doc_version: number;
  open_epoch?: number;
  unsaved?: boolean;
  content_sha256: string;
  symbols: RepoSymbolPayload[];
}

export interface HotspotReferenceEdge {
  path: string;
  line: number;
  column: number;
  from_path: string;
  from_line: number;
  to_path: string;
  to_line: number;
}

const CHANGE_DEBOUNCE_MS = 500;
const MAX_HOTSPOT_REFS = 32;
const IGNORED_PATH_SEGMENTS = new Set(['.git', 'node_modules', 'target', 'out', 'dist']);

const SYMBOL_KIND_NAMES: readonly string[] = [
  'file',
  'module',
  'namespace',
  'package',
  'class',
  'method',
  'property',
  'field',
  'constructor',
  'enum',
  'interface',
  'function',
  'variable',
  'constant',
  'string',
  'number',
  'boolean',
  'array',
  'object',
  'key',
  'null',
  'enum_member',
  'struct',
  'event',
  'operator',
  'type_parameter',
];

export class LspSyncManager implements vscodeTypes.Disposable {
  private readonly disposables: vscodeTypes.Disposable[] = [];
  private readonly debounceTimers = new Map<string, ReturnType<typeof setTimeout>>();
  private readonly openEpochs = new Map<string, number>();
  private fsHeadWatcher: fs.FSWatcher | null = null;
  private lastKnownHeadOid = '';

  constructor(
    private readonly daemonClient: DaemonClient,
    private readonly output: vscodeTypes.OutputChannel
  ) {
    this.lastKnownHeadOid = resolveGitHeadOid(this.daemonClient.getWorkspaceRoot());
    this.registerListeners();
  }

  public async syncRepoMapCommand(): Promise<number> {
    const vscode = getVscode();
    const docs = new Map<string, vscodeTypes.TextDocument>();
    const active = vscode.window.activeTextEditor?.document;
    if (active && this.isEligibleDocument(active)) {
      docs.set(active.uri.toString(), active);
    }
    for (const doc of vscode.workspace.textDocuments) {
      if (this.isEligibleDocument(doc)) {
        docs.set(doc.uri.toString(), doc);
      }
    }

    let syncedCount = 0;
    for (const doc of docs.values()) {
      const ok = await this.syncDocumentUpsert(doc, true);
      if (ok) {
        syncedCount++;
      }
    }

    void vscode.window.showInformationMessage(
      `Embedded ADE: Synced LSP symbols for ${syncedCount} open document(s).`
    );
    return syncedCount;
  }

  public async syncHotspotReferences(
    uri: vscodeTypes.Uri,
    position: vscodeTypes.Position
  ): Promise<HotspotReferenceEdge[]> {
    const vscode = getVscode();
    const relSource = this.toWorkspaceRelPath(uri);
    if (!relSource) {
      return [];
    }

    const locations = await vscode.commands.executeCommand<vscodeTypes.Location[]>(
      'vscode.executeReferenceProvider',
      uri,
      position
    );

    const edges: HotspotReferenceEdge[] = [];
    const seen = new Set<string>();
    const targetLine = position.line + 1;

    for (const loc of locations ?? []) {
      const refRel = this.toWorkspaceRelPath(loc.uri);
      if (!refRel || refRel === relSource) {
        continue;
      }
      const refLine = loc.range.start.line + 1;
      const refCol = loc.range.start.character + 1;
      const dedupeKey = `${refRel}:${refLine}`;
      if (seen.has(dedupeKey)) {
        continue;
      }
      seen.add(dedupeKey);
      edges.push({
        path: refRel,
        line: refLine,
        column: refCol,
        from_path: refRel,
        from_line: refLine,
        to_path: relSource,
        to_line: targetLine,
      });
      if (edges.length >= MAX_HOTSPOT_REFS) {
        break;
      }
    }

    const headOid = resolveGitHeadOid(this.daemonClient.getWorkspaceRoot());
    const synced = await this.postToDaemon(
      '/api/ade/map/lsp-refs',
      {
        head_oid: headOid,
        path: relSource,
        line: targetLine,
        character: position.character + 1,
        edges: edges.map((edge) => ({
          from_file: edge.from_path,
          to_file: edge.to_path,
          kind: 'lsp_ref',
        })),
      },
      true
    );
    if (!synced) {
      throw new Error('Failed to sync hotspot references with the ADE daemon');
    }

    return edges;
  }

  public dispose(): void {
    for (const timer of this.debounceTimers.values()) {
      clearTimeout(timer);
    }
    this.debounceTimers.clear();
    if (this.fsHeadWatcher) {
      this.fsHeadWatcher.close();
      this.fsHeadWatcher = null;
    }
    for (const d of this.disposables) {
      d.dispose();
    }
    this.disposables.length = 0;
  }

  private registerListeners(): void {
    const vscode = getVscode();
    const openDisposable = vscode.workspace.onDidOpenTextDocument?.((doc) => {
      const key = doc.uri.toString();
      this.openEpochs.set(key, (this.openEpochs.get(key) ?? 0) + 1);
    });
    if (openDisposable) {
      this.disposables.push(openDisposable);
    }
    this.disposables.push(
      vscode.window.onDidChangeActiveTextEditor((editor) => {
        if (editor && this.isEligibleDocument(editor.document) && this.daemonClient.isRunning()) {
          void this.syncDocumentUpsert(editor.document, false);
        }
      }),
      vscode.workspace.onDidSaveTextDocument((doc) => {
        if (this.isEligibleDocument(doc) && this.daemonClient.isRunning()) {
          this.clearDebounce(doc.uri.toString());
          void this.syncDocumentUpsert(doc, false);
        }
      }),
      vscode.workspace.onDidChangeTextDocument((event) => {
        if (
          event.contentChanges.length === 0 ||
          !this.isEligibleDocument(event.document) ||
          !this.daemonClient.isRunning()
        ) {
          return;
        }
        this.scheduleDebouncedUpsert(event.document);
      }),
      vscode.workspace.onDidRenameFiles((event) => {
        if (!this.daemonClient.isRunning()) {
          return;
        }
        for (const file of event.files) {
          void this.handleFileRename(file.oldUri, file.newUri);
        }
      }),
      vscode.workspace.onDidDeleteFiles((event) => {
        if (!this.daemonClient.isRunning()) {
          return;
        }
        for (const uri of event.files) {
          void this.handleFileDelete(uri);
        }
      })
    );

    this.registerGitHeadWatchers();
  }

  private registerGitHeadWatchers(): void {
    const vscode = getVscode();
    const folder = vscode.workspace.workspaceFolders?.[0];
    if (folder) {
      const pattern = new vscode.RelativePattern(folder, '.git/HEAD');
      const watcher = vscode.workspace.createFileSystemWatcher(pattern);
      watcher.onDidChange(() => void this.handleGitHeadChanged());
      watcher.onDidCreate(() => void this.handleGitHeadChanged());
      this.disposables.push(watcher);
    }

    const headFilePath = resolveGitHeadFilePath(this.daemonClient.getWorkspaceRoot());
    if (headFilePath && fs.existsSync(headFilePath)) {
      try {
        this.fsHeadWatcher = fs.watch(headFilePath, () => {
          void this.handleGitHeadChanged();
        });
      } catch {
        // Ignore OS watch limitations on external worktree gitdirs
      }
    }
  }

  private scheduleDebouncedUpsert(doc: vscodeTypes.TextDocument): void {
    const key = doc.uri.toString();
    this.clearDebounce(key);
    const timer = setTimeout(() => {
      this.debounceTimers.delete(key);
      if (!doc.isClosed && this.daemonClient.isRunning()) {
        void this.syncDocumentUpsert(doc, false);
      }
    }, CHANGE_DEBOUNCE_MS);
    this.debounceTimers.set(key, timer);
  }

  private clearDebounce(key: string): void {
    const existing = this.debounceTimers.get(key);
    if (existing !== undefined) {
      clearTimeout(existing);
      this.debounceTimers.delete(key);
    }
  }

  private async syncDocumentUpsert(
    doc: vscodeTypes.TextDocument,
    forceStartDaemon: boolean
  ): Promise<boolean> {
    if (!forceStartDaemon && !this.daemonClient.isRunning()) {
      return false;
    }
    const relPath = this.toWorkspaceRelPath(doc.uri);
    if (!relPath) {
      return false;
    }

    const docVersion = doc.version;
    const content = doc.getText();
    const contentSha = sha256Hex(content);
    const symbols = await collectFlattenedSymbols(doc, relPath);
    const headOid = resolveGitHeadOid(this.daemonClient.getWorkspaceRoot());
    this.lastKnownHeadOid = headOid;

    const payload: LspSyncPayload = {
      event: 'upsert',
      head_oid: headOid,
      path: relPath,
      doc_version: docVersion,
      open_epoch: this.openEpochs.get(doc.uri.toString()) ?? 0,
      unsaved: doc.isDirty,
      content_sha256: contentSha,
      symbols,
    };

    return this.postToDaemon('/api/ade/map/lsp-sync', payload, forceStartDaemon);
  }

  private async handleFileRename(oldUri: vscodeTypes.Uri, newUri: vscodeTypes.Uri): Promise<void> {
    const vscode = getVscode();
    this.clearDebounce(oldUri.toString());
    const oldRel = this.toWorkspaceRelPath(oldUri, true);
    const newRel = this.toWorkspaceRelPath(newUri);
    if (!oldRel && !newRel) {
      return;
    }
    if (oldRel && !newRel) {
      await this.handleFileDelete(oldUri);
      return;
    }
    if (!newRel) {
      return;
    }

    const headOid = resolveGitHeadOid(this.daemonClient.getWorkspaceRoot());
    let docVersion = 0;
    let contentSha = '';
    let symbols: RepoSymbolPayload[] = [];

    try {
      const doc = await vscode.workspace.openTextDocument(newUri);
      docVersion = doc.version;
      contentSha = sha256Hex(doc.getText());
      symbols = await collectFlattenedSymbols(doc, newRel);
    } catch {
      // Directory rename or non-text binary asset
    }

    const payload: LspSyncPayload = {
      event: 'rename',
      head_oid: headOid,
      path: newRel,
      old_path: oldRel ?? undefined,
      new_path: newRel,
      doc_version: docVersion,
      content_sha256: contentSha,
      symbols,
    };
    await this.postToDaemon('/api/ade/map/lsp-sync', payload, false);
  }

  private async handleFileDelete(uri: vscodeTypes.Uri): Promise<void> {
    this.clearDebounce(uri.toString());
    const relPath = this.toWorkspaceRelPath(uri, true);
    if (!relPath) {
      return;
    }
    const headOid = resolveGitHeadOid(this.daemonClient.getWorkspaceRoot());
    const payload: LspSyncPayload = {
      event: 'delete',
      head_oid: headOid,
      path: relPath,
      doc_version: 0,
      content_sha256: '',
      symbols: [],
    };
    await this.postToDaemon('/api/ade/map/lsp-sync', payload, false);
  }

  private async handleGitHeadChanged(): Promise<void> {
    if (!this.daemonClient.isRunning()) {
      return;
    }
    const nextHeadOid = resolveGitHeadOid(this.daemonClient.getWorkspaceRoot());
    if (nextHeadOid === this.lastKnownHeadOid) {
      return;
    }
    this.lastKnownHeadOid = nextHeadOid;

    const activeDoc = getVscode().window.activeTextEditor?.document;
    const activeRel =
      activeDoc && this.isEligibleDocument(activeDoc) ? this.toWorkspaceRelPath(activeDoc.uri) : null;

    const payload: LspSyncPayload = {
      event: 'head_changed',
      head_oid: nextHeadOid,
      path: activeRel ?? '',
      doc_version: activeDoc?.version ?? 0,
      content_sha256: activeDoc && activeRel ? sha256Hex(activeDoc.getText()) : '',
      symbols: [],
    };
    await this.postToDaemon('/api/ade/map/lsp-sync', payload, false);

    if (activeDoc && activeRel) {
      await this.syncDocumentUpsert(activeDoc, false);
    }
  }

  private async postToDaemon(
    endpoint: string,
    payload: unknown,
    forceStartDaemon: boolean
  ): Promise<boolean> {
    if (!forceStartDaemon && !this.daemonClient.isRunning()) {
      return false;
    }
    try {
      const res = await this.daemonClient.request('POST', endpoint, payload);
      if (!res.ok) {
        this.output.appendLine(`[lsp-sync] ${endpoint} rejected (${res.status}): ${res.error ?? ''}`);
      }
      return res.ok;
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.output.appendLine(`[lsp-sync] ${endpoint} failed: ${msg}`);
      return false;
    }
  }

  private isEligibleDocument(doc: vscodeTypes.TextDocument): boolean {
    if (doc.uri.scheme !== 'file' || doc.isUntitled) {
      return false;
    }
    return this.toWorkspaceRelPath(doc.uri) !== null;
  }

  private toWorkspaceRelPath(uri: vscodeTypes.Uri, allowIgnoredCheckBypass = false): string | null {
    if (uri.scheme !== 'file') {
      return null;
    }
    const workspaceRoot = path.resolve(this.daemonClient.getWorkspaceRoot());
    const targetPath = path.resolve(uri.fsPath);
    if (targetPath === workspaceRoot || !targetPath.startsWith(`${workspaceRoot}${path.sep}`)) {
      return null;
    }
    const rel = path.relative(workspaceRoot, targetPath).replace(/\\/g, '/');
    if (!allowIgnoredCheckBypass) {
      const segments = rel.split('/');
      if (segments.some((seg) => IGNORED_PATH_SEGMENTS.has(seg))) {
        return null;
      }
    }
    return rel;
  }
}

async function collectFlattenedSymbols(
  doc: vscodeTypes.TextDocument,
  relPath: string
): Promise<RepoSymbolPayload[]> {
  let rawSymbols: (vscodeTypes.DocumentSymbol | vscodeTypes.SymbolInformation)[] | undefined;
  try {
    rawSymbols = await getVscode().commands.executeCommand<
      (vscodeTypes.DocumentSymbol | vscodeTypes.SymbolInformation)[]
    >('vscode.executeDocumentSymbolProvider', doc.uri);
  } catch {
    return [];
  }

  if (!Array.isArray(rawSymbols) || rawSymbols.length === 0) {
    return [];
  }

  const out: RepoSymbolPayload[] = [];
  const visitDocumentSymbol = (sym: vscodeTypes.DocumentSymbol): void => {
    const cleanName = sym.name.trim();
    if (cleanName.length > 0) {
      const startLine0 = sym.selectionRange
        ? sym.selectionRange.start.line
        : sym.range.start.line;
      const line = Math.max(1, startLine0 + 1);
      const endLine = Math.max(line, sym.range.end.line + 1);
      out.push({
        name: cleanName,
        kind: symbolKindToString(sym.kind),
        path: relPath,
        line,
        end_line: endLine,
        signature: extractSymbolSignature(doc, startLine0, sym.detail, cleanName),
        tier: 'lsp',
      });
    }
    if (Array.isArray(sym.children)) {
      for (const child of sym.children) {
        visitDocumentSymbol(child);
      }
    }
  };

  for (const item of rawSymbols) {
    if (isDocumentSymbol(item)) {
      visitDocumentSymbol(item);
    } else if (item && item.location) {
      const cleanName = item.name.trim();
      if (cleanName.length === 0) {
        continue;
      }
      const startLine0 = item.location.range.start.line;
      const line = Math.max(1, startLine0 + 1);
      const endLine = Math.max(line, item.location.range.end.line + 1);
      out.push({
        name: cleanName,
        kind: symbolKindToString(item.kind),
        path: relPath,
        line,
        end_line: endLine,
        signature: extractSymbolSignature(doc, startLine0, item.containerName, cleanName),
        tier: 'lsp',
      });
    }
  }

  return out;
}

function isDocumentSymbol(
  item: vscodeTypes.DocumentSymbol | vscodeTypes.SymbolInformation
): item is vscodeTypes.DocumentSymbol {
  return 'range' in item && 'selectionRange' in item;
}

function extractSymbolSignature(
  doc: vscodeTypes.TextDocument,
  line0: number,
  detail: string | undefined,
  fallbackName: string
): string {
  let lineText = '';
  if (line0 >= 0 && line0 < doc.lineCount) {
    lineText = doc.lineAt(line0).text.trim();
  }
  if (!lineText) {
    return (detail?.trim() || fallbackName).slice(0, 200);
  }
  const cleanLine = lineText.replace(/\s*\{\s*$/, '').trim();
  return (cleanLine || detail?.trim() || fallbackName).slice(0, 200);
}

export function symbolKindToString(kind: number): string {
  return SYMBOL_KIND_NAMES[kind] ?? 'symbol';
}

function sha256Hex(content: string): string {
  return crypto.createHash('sha256').update(content, 'utf8').digest('hex');
}

function resolveGitDirs(workspaceRoot: string): { gitDir: string; commonDir: string } | null {
  const dotGitPath = path.join(workspaceRoot, '.git');
  try {
    const stat = fs.statSync(dotGitPath);
    if (stat.isDirectory()) {
      return { gitDir: dotGitPath, commonDir: dotGitPath };
    }
    if (stat.isFile()) {
      const content = fs.readFileSync(dotGitPath, 'utf8').trim();
      if (content.startsWith('gitdir:')) {
        const rawGitDir = content.slice('gitdir:'.length).trim();
        const gitDir = path.resolve(workspaceRoot, rawGitDir);
        const commonDirFile = path.join(gitDir, 'commondir');
        let commonDir = gitDir;
        if (fs.existsSync(commonDirFile)) {
          const relCommon = fs.readFileSync(commonDirFile, 'utf8').trim();
          if (relCommon) {
            commonDir = path.resolve(gitDir, relCommon);
          }
        }
        return { gitDir, commonDir };
      }
    }
  } catch {
    return null;
  }
  return null;
}

function resolveGitHeadFilePath(workspaceRoot: string): string | null {
  const dirs = resolveGitDirs(workspaceRoot);
  return dirs ? path.join(dirs.gitDir, 'HEAD') : null;
}

export function resolveGitHeadOid(workspaceRoot: string): string {
  const dirs = resolveGitDirs(workspaceRoot);
  if (!dirs) {
    return '';
  }
  try {
    const headRaw = fs.readFileSync(path.join(dirs.gitDir, 'HEAD'), 'utf8').trim();
    if (!headRaw) {
      return '';
    }
    if (!headRaw.startsWith('ref:')) {
      return headRaw;
    }
    const refName = headRaw.slice('ref:'.length).trim();
    for (const base of [dirs.gitDir, dirs.commonDir]) {
      const refFile = path.join(base, refName);
      if (fs.existsSync(refFile)) {
        return fs.readFileSync(refFile, 'utf8').trim();
      }
    }
    const packedRefsPath = path.join(dirs.commonDir, 'packed-refs');
    if (fs.existsSync(packedRefsPath)) {
      const packed = fs.readFileSync(packedRefsPath, 'utf8');
      for (const rawLine of packed.split(/\r?\n/)) {
        const line = rawLine.trim();
        if (!line || line.startsWith('#') || line.startsWith('^')) {
          continue;
        }
        const spaceIdx = line.indexOf(' ');
        if (spaceIdx > 0 && line.slice(spaceIdx + 1).trim() === refName) {
          return line.slice(0, spaceIdx).trim();
        }
      }
    }
  } catch {
    return '';
  }
  return '';
}

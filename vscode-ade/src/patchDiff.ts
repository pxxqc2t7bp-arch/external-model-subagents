import * as fs from 'node:fs/promises';
import * as path from 'node:path';
import type * as vscodeTypes from 'vscode';
import { DaemonClient } from './daemonClient';
import { getVscode } from './vscodeLoader';

export const ADE_PATCH_SCHEME = 'ade-patch';
const MAX_CACHED_PATCHES = 64;

export interface OpenPatchDiffParams {
  taskId: string;
  relPath: string;
  patchSha: string;
  patchText?: string;
}

interface ParsedHunk {
  oldStart: number;
  oldCount: number;
  newStart: number;
  newCount: number;
  ops: HunkOp[];
}

interface HunkOp {
  kind: ' ' | '-' | '+';
  text: string;
  noNewlineAfter: boolean;
}

const HUNK_HEADER_RE = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/;

/**
 * Pure unified-diff applier with zero external dependencies.
 * Supports multi-file diffs, single-file headerless hunks, additions, modifications,
 * line deletions, new file creation (`--- /dev/null`), and trailing newline semantics.
 */
export function applyUnifiedDiffToContent(
  baseContent: string,
  unifiedPatch: string,
  targetRelPath: string
): string {
  const normalizedTarget = normalizeRelPath(targetRelPath);
  const hunks = extractTargetHunks(unifiedPatch, normalizedTarget);
  if (hunks.totalMatchedBlocks === 0) {
    return baseContent;
  }
  if (hunks.renamedAwayTarget) {
    return '';
  }
  if (hunks.parsedHunks.length === 0) {
    return hunks.deletedTarget ? '' : baseContent;
  }

  const eol = baseContent.includes('\r\n') ? '\r\n' : '\n';
  const normalizedBase = baseContent.replace(/\r\n/g, '\n');

  let baseLines: string[];
  let hasTrailingNewline: boolean;
  if (normalizedBase.length === 0) {
    baseLines = [];
    hasTrailingNewline = false;
  } else if (normalizedBase.endsWith('\n')) {
    baseLines = normalizedBase.slice(0, -1).split('\n');
    hasTrailingNewline = true;
  } else {
    baseLines = normalizedBase.split('\n');
    hasTrailingNewline = false;
  }

  const outLines: string[] = [];
  let cursor = 0;
  let lastTouchedAtEndNoNewline: boolean | null = null;

  for (const hunk of hunks.parsedHunks) {
    const nominalIdx = hunk.oldCount === 0 ? hunk.oldStart : Math.max(0, hunk.oldStart - 1);
    const matchIdx = locateHunkStart(baseLines, cursor, nominalIdx, hunk);

    for (let i = cursor; i < matchIdx; i++) {
      outLines.push(baseLines[i]);
    }

    let oldIdx = matchIdx;
    let lastProducedOp: HunkOp | null = null;

    for (const op of hunk.ops) {
      if (op.kind === ' ') {
        const currentLine = oldIdx < baseLines.length ? baseLines[oldIdx] : op.text;
        outLines.push(currentLine);
        oldIdx++;
        lastProducedOp = op;
      } else if (op.kind === '-') {
        oldIdx++;
      } else if (op.kind === '+') {
        outLines.push(op.text);
        lastProducedOp = op;
      }
    }

    cursor = oldIdx;
    if (cursor >= baseLines.length) {
      lastTouchedAtEndNoNewline = lastProducedOp ? lastProducedOp.noNewlineAfter : false;
    } else {
      lastTouchedAtEndNoNewline = null;
    }
  }

  for (let i = cursor; i < baseLines.length; i++) {
    outLines.push(baseLines[i]);
  }

  if (outLines.length === 0) {
    return '';
  }

  let finalTrailingNewline = hasTrailingNewline;
  if (lastTouchedAtEndNoNewline !== null) {
    finalTrailingNewline = !lastTouchedAtEndNoNewline;
  } else if (normalizedBase.length === 0) {
    finalTrailingNewline = true;
  }

  const joined = outLines.join(eol);
  return finalTrailingNewline ? `${joined}${eol}` : joined;
}

function extractTargetHunks(
  unifiedPatch: string,
  normalizedTarget: string
): {
  parsedHunks: ParsedHunk[];
  totalMatchedBlocks: number;
  deletedTarget: boolean;
  renamedAwayTarget: boolean;
  renameSource: string | null;
} {
  const rawLines = unifiedPatch.replace(/\r\n/g, '\n').split('\n');
  const parsedHunks: ParsedHunk[] = [];
  let totalMatchedBlocks = 0;
  let deletedTarget = false;
  let renamedAwayTarget = false;
  let renameSource: string | null = null;

  let sawAnyFileHeader = false;
  let activeBlockMatches = false;
  let activeBlockCounted = false;
  let renameFrom: string | null | undefined;
  let renameTo: string | null | undefined;

  const markMatchedBlock = (): void => {
    if (!activeBlockCounted) {
      totalMatchedBlocks++;
      activeBlockCounted = true;
    }
  };

  const matchRenameBlock = (): void => {
    if (renameFrom === undefined || renameTo === undefined) {
      return;
    }
    const fromMatches = matchesTargetPath(renameFrom, normalizedTarget);
    const toMatches = matchesTargetPath(renameTo, normalizedTarget);
    activeBlockMatches = fromMatches || toMatches;
    if (!activeBlockMatches) {
      return;
    }
    markMatchedBlock();
    if (fromMatches && !toMatches) {
      renamedAwayTarget = true;
    }
    if (toMatches && renameFrom !== null) {
      renameSource = stripGitHeaderPrefix(renameFrom);
    }
  };

  let i = 0;
  while (i < rawLines.length) {
    const line = rawLines[i];

    if (line.startsWith('diff --git ')) {
      sawAnyFileHeader = true;
      activeBlockMatches = false;
      activeBlockCounted = false;
      renameFrom = undefined;
      renameTo = undefined;
      i++;
      continue;
    }

    if (line.startsWith('rename from ')) {
      renameFrom = parseHeaderPath(line.slice('rename from '.length));
      i++;
      continue;
    }

    if (line.startsWith('rename to ')) {
      renameTo = parseHeaderPath(line.slice('rename to '.length));
      matchRenameBlock();
      i++;
      continue;
    }

    if (line.startsWith('--- ') && i + 1 < rawLines.length && rawLines[i + 1].startsWith('+++ ')) {
      sawAnyFileHeader = true;
      const oldHeaderPath = parseHeaderPath(line.slice(4));
      const newHeaderPath = parseHeaderPath(rawLines[i + 1].slice(4));

      activeBlockMatches =
        activeBlockMatches ||
        matchesTargetPath(oldHeaderPath, normalizedTarget) ||
        matchesTargetPath(newHeaderPath, normalizedTarget);

      if (activeBlockMatches) {
        markMatchedBlock();
        if (newHeaderPath === null) {
          deletedTarget = true;
        }
      }
      i += 2;
      continue;
    }

    const headerMatch = HUNK_HEADER_RE.exec(line);
    if (headerMatch) {
      const shouldCollect = !sawAnyFileHeader || activeBlockMatches;
      if (!sawAnyFileHeader && totalMatchedBlocks === 0) {
        totalMatchedBlocks = 1;
      }

      const oldStart = Number.parseInt(headerMatch[1], 10);
      const oldCount = headerMatch[2] !== undefined ? Number.parseInt(headerMatch[2], 10) : 1;
      const newStart = Number.parseInt(headerMatch[3], 10);
      const newCount = headerMatch[4] !== undefined ? Number.parseInt(headerMatch[4], 10) : 1;

      const ops: HunkOp[] = [];
      let oldRemaining = oldCount;
      let newRemaining = newCount;
      i++;

      while (i < rawLines.length) {
        const hLine = rawLines[i];
        if (hLine.startsWith('\\')) {
          if (ops.length > 0) {
            ops[ops.length - 1].noNewlineAfter = true;
          }
          i++;
          continue;
        }

        if (oldRemaining <= 0 && newRemaining <= 0) {
          break;
        }

        const prefix = hLine[0];
        if (prefix === ' ' && oldRemaining > 0 && newRemaining > 0) {
          ops.push({ kind: ' ', text: hLine.slice(1), noNewlineAfter: false });
          oldRemaining--;
          newRemaining--;
          i++;
        } else if (prefix === '-' && oldRemaining > 0) {
          ops.push({ kind: '-', text: hLine.slice(1), noNewlineAfter: false });
          oldRemaining--;
          i++;
        } else if (prefix === '+' && newRemaining > 0) {
          ops.push({ kind: '+', text: hLine.slice(1), noNewlineAfter: false });
          newRemaining--;
          i++;
        } else if (hLine === '' && oldRemaining > 0 && newRemaining > 0) {
          // Tolerate whitespace-stripped blank context lines inside active hunks
          ops.push({ kind: ' ', text: '', noNewlineAfter: false });
          oldRemaining--;
          newRemaining--;
          i++;
        } else {
          break;
        }
      }

      if (shouldCollect) {
        if (oldRemaining !== 0 || newRemaining !== 0) {
          throw new Error(`Malformed patch hunk around line ${oldStart}: line counts do not match`);
        }
        parsedHunks.push({ oldStart, oldCount, newStart, newCount, ops });
      }
      continue;
    }

    i++;
  }

  return { parsedHunks, totalMatchedBlocks, deletedTarget, renamedAwayTarget, renameSource };
}

function locateHunkStart(
  baseLines: string[],
  minCursor: number,
  nominalIdx: number,
  hunk: ParsedHunk
): number {
  const expectedOldLines = hunk.ops
    .filter((op) => op.kind === ' ' || op.kind === '-')
    .map((op) => op.text);

  if (expectedOldLines.length === 0) {
    return Math.min(Math.max(minCursor, nominalIdx), baseLines.length);
  }

  const clampedNominal = Math.max(minCursor, Math.min(nominalIdx, baseLines.length));
  if (matchesAt(baseLines, clampedNominal, expectedOldLines)) {
    return clampedNominal;
  }

  const maxOffset = 50;
  for (let delta = 1; delta <= maxOffset; delta++) {
    const backward = clampedNominal - delta;
    if (backward >= minCursor && matchesAt(baseLines, backward, expectedOldLines)) {
      return backward;
    }
    const forward = clampedNominal + delta;
    if (forward + expectedOldLines.length <= baseLines.length && matchesAt(baseLines, forward, expectedOldLines)) {
      return forward;
    }
  }

  throw new Error(
    `Patch hunk mismatch around line ${hunk.oldStart} (expected "${expectedOldLines[0] ?? ''}")`
  );
}

function matchesAt(baseLines: string[], startIdx: number, expected: string[]): boolean {
  if (startIdx < 0 || startIdx + expected.length > baseLines.length) {
    return false;
  }
  for (let i = 0; i < expected.length; i++) {
    if (baseLines[startIdx + i] !== expected[i]) {
      return false;
    }
  }
  return true;
}

function parseHeaderPath(rawHeaderRest: string): string | null {
  const trimmed = rawHeaderRest.trim();
  const cleaned = trimmed.startsWith('"')
    ? decodeGitQuotedPath(trimmed)
    : trimmed.split('\t')[0].trim();
  if (cleaned === '/dev/null' || cleaned === 'dev/null') {
    return null;
  }
  return normalizeRelPath(cleaned);
}

function decodeGitQuotedPath(raw: string): string {
  const bytes: number[] = [];
  const escapes: Record<string, number> = {
    a: 0x07,
    b: 0x08,
    t: 0x09,
    n: 0x0a,
    v: 0x0b,
    f: 0x0c,
    r: 0x0d,
    '"': 0x22,
    '\\': 0x5c,
  };

  let i = 1;
  while (i < raw.length) {
    const char = raw[i];
    if (char === '"') {
      break;
    }
    if (char === '\\' && i + 1 < raw.length) {
      const escaped = raw[i + 1];
      if (/[0-7]/.test(escaped)) {
        let octal = escaped;
        let end = i + 2;
        while (end < raw.length && octal.length < 3 && /[0-7]/.test(raw[end])) {
          octal += raw[end];
          end++;
        }
        bytes.push(Number.parseInt(octal, 8));
        i = end;
        continue;
      }
      const decoded = escapes[escaped];
      if (decoded !== undefined) {
        bytes.push(decoded);
      } else {
        bytes.push(...Buffer.from(`\\${escaped}`, 'utf8'));
      }
      i += 2;
      continue;
    }

    const codePoint = raw.codePointAt(i)!;
    const unescaped = String.fromCodePoint(codePoint);
    bytes.push(...Buffer.from(unescaped, 'utf8'));
    i += unescaped.length;
  }
  return Buffer.from(bytes).toString('utf8');
}

function stripGitHeaderPrefix(headerPath: string): string {
  return headerPath.startsWith('a/') || headerPath.startsWith('b/')
    ? headerPath.slice(2)
    : headerPath;
}

function matchesTargetPath(headerPath: string | null, normalizedTarget: string): boolean {
  if (headerPath === null || !normalizedTarget) {
    return false;
  }
  if (headerPath === normalizedTarget) {
    return true;
  }
  if ((headerPath.startsWith('a/') || headerPath.startsWith('b/')) && headerPath.slice(2) === normalizedTarget) {
    return true;
  }
  return false;
}

export function normalizeRelPath(rawPath: string): string {
  return rawPath
    .replace(/\\/g, '/')
    .replace(/^(?:\.\/)+/, '')
    .replace(/^\/+/, '')
    .trim();
}

export class AdePatchContentProvider
  implements vscodeTypes.TextDocumentContentProvider, vscodeTypes.Disposable
{
  private readonly onDidChangeEmitter: vscodeTypes.EventEmitter<vscodeTypes.Uri>;
  public readonly onDidChange: vscodeTypes.Event<vscodeTypes.Uri>;
  private readonly patchCache = new Map<string, string>();

  constructor(
    private readonly daemonClient: DaemonClient,
    private readonly output: vscodeTypes.OutputChannel
  ) {
    const vscode = getVscode();
    this.onDidChangeEmitter = new vscode.EventEmitter<vscodeTypes.Uri>();
    this.onDidChange = this.onDidChangeEmitter.event;
  }

  public cachePatch(taskId: string, patchSha: string, patchText: string): void {
    const key = `${taskId}:${patchSha}`;
    if (!this.patchCache.has(key) && this.patchCache.size >= MAX_CACHED_PATCHES) {
      const oldestKey = this.patchCache.keys().next().value;
      if (oldestKey !== undefined) {
        this.patchCache.delete(oldestKey);
      }
    }
    this.patchCache.set(key, patchText);
  }

  public notifyChanged(uri: vscodeTypes.Uri): void {
    this.onDidChangeEmitter.fire(uri);
  }

  public async provideTextDocumentContent(uri: vscodeTypes.Uri): Promise<string> {
    const params = new URLSearchParams(uri.query);
    const side = params.get('side');
    const relPath = normalizeRelPath(uri.path);
    const taskId = (params.get('taskId') ?? '').trim();
    const patchSha = (params.get('patchSha') ?? '').trim();
    if (!taskId || !patchSha) {
      throw new Error('ade-patch URI requires both taskId and patchSha query parameters');
    }

    const unifiedPatch = await this.fetchOrGetPatchText(taskId, patchSha);
    const patchInfo = extractTargetHunks(unifiedPatch, relPath);
    const baselineRelPath = patchInfo.renameSource ?? relPath;
    const workspaceRoot = this.daemonClient.getWorkspaceRoot();
    const absPath = resolveSafeWorkspaceFile(workspaceRoot, baselineRelPath);
    const baseContent = await readBaselineFileOrEmpty(absPath);
    if (side === 'base') {
      return baseContent;
    }

    try {
      return applyUnifiedDiffToContent(baseContent, unifiedPatch, relPath);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.output.appendLine(`[patch-diff] Failed to apply preview diff for ${relPath}: ${msg}`);
      throw err;
    }
  }

  public dispose(): void {
    this.patchCache.clear();
    this.onDidChangeEmitter.dispose();
  }

  private async fetchOrGetPatchText(taskId: string, patchSha: string): Promise<string> {
    const key = `${taskId}:${patchSha}`;
    const cached = this.patchCache.get(key);
    if (cached !== undefined) {
      return cached;
    }

    const query = new URLSearchParams({
      task_id: taskId,
      patch_sha256: patchSha,
    }).toString();
    const res = await this.daemonClient.request<unknown>('GET', `/api/ade/patch/preview?${query}`);
    if (!res.ok) {
      throw new Error(res.error || `Failed to load patch preview (HTTP ${res.status})`);
    }

    const patchText = extractPatchTextFromResponse(res.data, res.rawText);
    this.cachePatch(taskId, patchSha, patchText);
    return patchText;
  }
}

export class AdePatchManager {
  private readonly backupIds = new Map<string, string>();

  constructor(
    private readonly daemonClient: DaemonClient,
    public readonly contentProvider: AdePatchContentProvider
  ) {}

  public async openPatchDiff(
    arg1?: OpenPatchDiffParams | string,
    arg2?: string,
    arg3?: string,
    arg4?: string
  ): Promise<void> {
    const vscode = getVscode();
    const parsed = normalizeOpenDiffArgs(arg1, arg2, arg3, arg4);
    if (!parsed) {
      const taskId = await vscode.window.showInputBox({ prompt: 'Enter ADE Task ID' });
      if (!taskId) {
        return;
      }
      const relPath = await vscode.window.showInputBox({ prompt: 'Enter workspace-relative file path' });
      if (!relPath) {
        return;
      }
      const patchSha = await vscode.window.showInputBox({ prompt: 'Enter Patch SHA-256' });
      if (!patchSha) {
        return;
      }
      return this.openPatchDiff({ taskId, relPath, patchSha });
    }

    const relPath = normalizeRelPath(parsed.relPath);
    const workspaceRoot = this.daemonClient.getWorkspaceRoot();
    const absPath = resolveSafeWorkspaceFile(workspaceRoot, relPath);

    if (typeof parsed.patchText === 'string' && parsed.patchText.length > 0) {
      this.contentProvider.cachePatch(parsed.taskId, parsed.patchSha, parsed.patchText);
    }

    const baseExists = await fileExists(absPath);
    const baseUri = baseExists
      ? vscode.Uri.file(absPath)
      : buildAdePatchUri(relPath, parsed.taskId, parsed.patchSha, 'base');
    const patchedUri = buildAdePatchUri(relPath, parsed.taskId, parsed.patchSha);

    this.contentProvider.notifyChanged(patchedUri);
    const shortSha = parsed.patchSha.slice(0, 8);
    const title = `${relPath} (ADE Patch ${shortSha})`;
    await vscode.commands.executeCommand('vscode.diff', baseUri, patchedUri, title);
  }

  public async applyPatch(
    arg1?:
      | string
      | vscodeTypes.Uri
      | { taskId?: string; task_id?: string; patchSha?: string; patch_sha256?: string },
    arg2?: string
  ): Promise<{ ok: boolean; status: number; data: unknown; error?: string }> {
    const vscode = getVscode();
    const resolved = await resolvePatchCommandTarget(arg1, arg2, true);
    if (!resolved || !resolved.patchSha) {
      return { ok: false, status: 400, data: null, error: 'Patch apply cancelled or missing parameters' };
    }

    const res = await this.daemonClient.request('POST', '/api/ade/patch/apply', {
      task_id: resolved.taskId,
      patch_sha256: resolved.patchSha,
    });

    if (res.ok) {
      if (res.data && typeof res.data === 'object') {
        const backupId = (res.data as Record<string, unknown>).backup_id;
        if (typeof backupId === 'string' && backupId.trim()) {
          this.backupIds.set(resolved.taskId, backupId.trim());
        }
      }
      void vscode.window.showInformationMessage(
        `Embedded ADE: Applied patch ${resolved.patchSha.slice(0, 8)} for task ${resolved.taskId}.`
      );
    } else {
      void vscode.window.showErrorMessage(
        `Embedded ADE: Failed to apply patch (${res.error ?? `HTTP ${res.status}`}).`
      );
    }
    return { ok: res.ok, status: res.status, data: res.data, error: res.error };
  }

  public async rollbackPatch(
    arg1?:
      | string
      | vscodeTypes.Uri
      | {
          taskId?: string;
          task_id?: string;
          patchSha?: string;
          patch_sha256?: string;
          backupId?: string;
          backup_id?: string;
        },
    arg2?: string,
    arg3?: string
  ): Promise<{ ok: boolean; status: number; data: unknown; error?: string }> {
    const vscode = getVscode();
    const resolved = await resolvePatchCommandTarget(arg1, arg2, false, arg3);
    if (!resolved) {
      return { ok: false, status: 400, data: null, error: 'Patch rollback cancelled or missing taskId' };
    }

    const body: Record<string, string> = { task_id: resolved.taskId };
    if (resolved.patchSha) {
      body.patch_sha256 = resolved.patchSha;
    }
    const backupId = resolved.backupId ?? this.backupIds.get(resolved.taskId);
    if (backupId) {
      body.backup_id = backupId;
    }
    const res = await this.daemonClient.request('POST', '/api/ade/patch/rollback', body);

    if (res.ok) {
      void vscode.window.showInformationMessage(
        `Embedded ADE: Rolled back patch for task ${resolved.taskId}.`
      );
    } else {
      void vscode.window.showErrorMessage(
        `Embedded ADE: Failed to roll back patch (${res.error ?? `HTTP ${res.status}`}).`
      );
    }
    return { ok: res.ok, status: res.status, data: res.data, error: res.error };
  }
}

export function buildAdePatchUri(
  relPath: string,
  taskId: string,
  patchSha: string,
  side?: 'base'
): vscodeTypes.Uri {
  const vscode = getVscode();
  const normalized = normalizeRelPath(relPath);
  const query = new URLSearchParams({ taskId, patchSha });
  if (side) {
    query.set('side', side);
  }
  return vscode.Uri.from({
    scheme: ADE_PATCH_SCHEME,
    path: `/${normalized}`,
    query: query.toString(),
  });
}

function resolveSafeWorkspaceFile(workspaceRoot: string, relPath: string): string {
  const rootResolved = path.resolve(workspaceRoot);
  const targetResolved = path.resolve(rootResolved, relPath);
  if (targetResolved !== rootResolved && !targetResolved.startsWith(`${rootResolved}${path.sep}`)) {
    throw new Error(`Path escapes workspace root: ${relPath}`);
  }
  return targetResolved;
}

async function readBaselineFileOrEmpty(absPath: string): Promise<string> {
  try {
    return await fs.readFile(absPath, 'utf8');
  } catch (err) {
    if ((err as NodeJS.ErrnoException)?.code === 'ENOENT') {
      return '';
    }
    throw err;
  }
}

async function fileExists(absPath: string): Promise<boolean> {
  try {
    const stat = await fs.stat(absPath);
    return stat.isFile();
  } catch {
    return false;
  }
}

function extractPatchTextFromResponse(data: unknown, rawText: string): string {
  if (typeof data === 'string') {
    return data;
  }
  if (data && typeof data === 'object') {
    const record = data as Record<string, unknown>;
    for (const key of ['patch', 'patch_text', 'unified_patch', 'diff', 'content']) {
      if (typeof record[key] === 'string') {
        return record[key] as string;
      }
    }
  }
  return rawText;
}

function normalizeOpenDiffArgs(
  arg1?: OpenPatchDiffParams | string,
  arg2?: string,
  arg3?: string,
  arg4?: string
): OpenPatchDiffParams | null {
  if (arg1 && typeof arg1 === 'object') {
    if (arg1.taskId && arg1.relPath && arg1.patchSha) {
      return arg1;
    }
    return null;
  }
  if (typeof arg1 === 'string' && typeof arg2 === 'string' && typeof arg3 === 'string') {
    return {
      taskId: arg1.trim(),
      relPath: arg2.trim(),
      patchSha: arg3.trim(),
      patchText: arg4,
    };
  }
  return null;
}

async function resolvePatchCommandTarget(
  arg1: unknown,
  arg2: string | undefined,
  requirePatchSha: boolean,
  arg3?: string
): Promise<{ taskId: string; patchSha?: string; backupId?: string } | null> {
  if (typeof arg1 === 'string' && arg1.trim().length > 0) {
    const taskId = arg1.trim();
    const patchSha = typeof arg2 === 'string' && arg2.trim().length > 0 ? arg2.trim() : undefined;
    const backupId = typeof arg3 === 'string' && arg3.trim().length > 0 ? arg3.trim() : undefined;
    if (!requirePatchSha || patchSha) {
      return { taskId, patchSha, backupId };
    }
  }

  if (isUriLike(arg1) && arg1.scheme === ADE_PATCH_SCHEME) {
    const parsed = parseParamsFromAdeUri(arg1);
    if (parsed && (!requirePatchSha || parsed.patchSha)) {
      return parsed;
    }
  }

  if (arg1 && typeof arg1 === 'object' && !isUriLike(arg1)) {
    const obj = arg1 as Record<string, unknown>;
    const taskId = String(obj.taskId ?? obj.task_id ?? '').trim();
    const patchSha = String(obj.patchSha ?? obj.patch_sha256 ?? '').trim() || undefined;
    const backupId = String(obj.backupId ?? obj.backup_id ?? '').trim() || undefined;
    if (taskId && (!requirePatchSha || patchSha)) {
      return { taskId, patchSha, backupId };
    }
  }

  const vscode = getVscode();
  const activeUri = vscode.window.activeTextEditor?.document.uri;
  if (activeUri && activeUri.scheme === ADE_PATCH_SCHEME) {
    const parsed = parseParamsFromAdeUri(activeUri);
    if (parsed && (!requirePatchSha || parsed.patchSha)) {
      return parsed;
    }
  }

  const inputTaskId = (await vscode.window.showInputBox({ prompt: 'Enter ADE Task ID' }))?.trim();
  if (!inputTaskId) {
    return null;
  }
  if (!requirePatchSha) {
    return { taskId: inputTaskId };
  }
  const inputSha = (await vscode.window.showInputBox({ prompt: 'Enter Patch SHA-256' }))?.trim();
  if (!inputSha) {
    return null;
  }
  return { taskId: inputTaskId, patchSha: inputSha };
}

function isUriLike(value: unknown): value is vscodeTypes.Uri {
  return Boolean(
    value &&
      typeof value === 'object' &&
      typeof (value as vscodeTypes.Uri).scheme === 'string' &&
      typeof (value as vscodeTypes.Uri).query === 'string' &&
      typeof (value as vscodeTypes.Uri).path === 'string'
  );
}

function parseParamsFromAdeUri(uri: vscodeTypes.Uri): { taskId: string; patchSha?: string } | null {
  const params = new URLSearchParams(uri.query);
  const taskId = (params.get('taskId') ?? '').trim();
  const patchSha = (params.get('patchSha') ?? '').trim() || undefined;
  return taskId ? { taskId, patchSha } : null;
}

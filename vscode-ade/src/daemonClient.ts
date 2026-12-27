import { ChildProcess, spawn } from 'node:child_process';
import * as http from 'node:http';
import type * as vscodeTypes from 'vscode';
import { getVscode } from './vscodeLoader';

export interface DaemonHandshake {
  port: number;
  token: string;
  url: string;
}

export interface DaemonResponse<T = unknown> {
  ok: boolean;
  status: number;
  data: T | null;
  rawText: string;
  error?: string;
}

export interface DaemonRequestOptions {
  idempotent?: boolean;
}

const HANDSHAKE_TIMEOUT_MS = 10_000;
const REQUEST_TIMEOUT_MS = 30_000;
const MAX_STDERR_LINES = 24;

export class DaemonClient implements vscodeTypes.Disposable {
  private child: ChildProcess | null = null;
  private session: DaemonHandshake | null = null;
  private handshakePromise: Promise<DaemonHandshake> | null = null;
  private disposed = false;

  constructor(private readonly output: vscodeTypes.OutputChannel) {}

  public getWorkspaceRoot(): string {
    const folder = getVscode().workspace.workspaceFolders?.[0];
    return folder ? folder.uri.fsPath : process.cwd();
  }

  public isRunning(): boolean {
    return this.session !== null && this.child !== null && this.child.exitCode === null;
  }

  public async ensureStarted(): Promise<DaemonHandshake> {
    if (this.disposed) {
      throw new Error('DaemonClient has been disposed');
    }
    if (this.session && this.child && this.child.exitCode === null) {
      return this.session;
    }
    if (this.handshakePromise) {
      return this.handshakePromise;
    }

    const promise = this.spawnAndHandshake();
    this.handshakePromise = promise;
    try {
      const handshake = await promise;
      return handshake;
    } finally {
      if (this.handshakePromise === promise) {
        this.handshakePromise = null;
      }
    }
  }

  public async request<T = unknown>(
    method: string,
    apiPath: string,
    body?: unknown,
    options: DaemonRequestOptions = {}
  ): Promise<DaemonResponse<T>> {
    const normalizedMethod = method.trim().toUpperCase() || 'GET';
    const safePath = normalizeRequestPath(apiPath);

    let handshake = await this.ensureStarted();
    try {
      return await this.sendHttpRequest<T>(handshake, normalizedMethod, safePath, body);
    } catch (err) {
      const code = (err as NodeJS.ErrnoException)?.code;
      const canRetry =
        normalizedMethod === 'GET' || normalizedMethod === 'HEAD' || options.idempotent === true;
      if (
        canRetry &&
        !this.disposed &&
        (code === 'ECONNREFUSED' || code === 'ECONNRESET')
      ) {
        this.output.appendLine(`[daemon] Connection lost (${code}), restarting workspace daemon...`);
        this.clearActiveProcess();
        handshake = await this.ensureStarted();
        return await this.sendHttpRequest<T>(handshake, normalizedMethod, safePath, body);
      }
      throw err;
    }
  }

  public async fetchHtml(htmlPath = '/ade'): Promise<{ html: string; port: number }> {
    const safePath = normalizeRequestPath(htmlPath);
    const res = await this.request<string>('GET', safePath);
    if (!res.ok) {
      throw new Error(res.error || `Failed to load ${safePath} (HTTP ${res.status})`);
    }
    return {
      html: res.rawText,
      port: this.session?.port ?? 0,
    };
  }

  public dispose(): void {
    this.disposed = true;
    this.clearActiveProcess();
  }

  private resolveBinaryPath(): string {
    const config = getVscode().workspace.getConfiguration('embeddedAde');
    const inspected = config.inspect<string>('binaryPath');
    const explicitSetting = (
      inspected?.workspaceFolderValue ??
      inspected?.workspaceValue ??
      inspected?.globalValue ??
      ''
    ).trim();

    if (explicitSetting.length > 0) {
      return explicitSetting;
    }

    const envBin = process.env.EXT_MODELS_BIN?.trim();
    if (envBin && envBin.length > 0) {
      return envBin;
    }

    const fallback = (config.get<string>('binaryPath') ?? 'ext-models-mcp').trim();
    return fallback || 'ext-models-mcp';
  }

  private resolveConfiguredPort(): number {
    const config = getVscode().workspace.getConfiguration('embeddedAde');
    const rawPort = config.get<number>('daemonPort', 0);
    if (typeof rawPort !== 'number' || !Number.isInteger(rawPort) || rawPort < 0 || rawPort > 65535) {
      return 0;
    }
    return rawPort;
  }

  private spawnAndHandshake(): Promise<DaemonHandshake> {
    const binPath = this.resolveBinaryPath();
    const port = this.resolveConfiguredPort();
    const workspaceRoot = this.getWorkspaceRoot();
    const args = ['ui', '--ade-handshake', '--cwd', workspaceRoot, '--port', String(port)];

    this.output.appendLine(`[daemon] Spawning: ${binPath} ${args.join(' ')}`);

    return new Promise<DaemonHandshake>((resolve, reject) => {
      let settled = false;
      let stdoutBuffer = '';
      const stderrTail: string[] = [];

      const proc = spawn(binPath, args, {
        cwd: workspaceRoot,
        stdio: ['ignore', 'pipe', 'pipe'],
        env: process.env,
      });
      this.child = proc;

      const fail = (message: string): void => {
        if (settled) {
          return;
        }
        settled = true;
        clearTimeout(timer);
        if (this.child === proc) {
          this.clearActiveProcess();
        } else {
          safeKill(proc);
        }
        const detail = stderrTail.length > 0 ? ` | stderr: ${stderrTail.join(' // ')}` : '';
        reject(new Error(`${message}${detail}`));
      };

      const timer = setTimeout(() => {
        fail(`ADE daemon handshake timed out after ${HANDSHAKE_TIMEOUT_MS}ms (${binPath})`);
      }, HANDSHAKE_TIMEOUT_MS);

      proc.stderr?.setEncoding('utf8');
      proc.stderr?.on('data', (chunk: string) => {
        for (const rawLine of chunk.split(/\r?\n/)) {
          const line = rawLine.trim();
          if (!line) {
            continue;
          }
          if (stderrTail.length >= MAX_STDERR_LINES) {
            stderrTail.shift();
          }
          stderrTail.push(line);
          this.output.appendLine(`[daemon:stderr] ${line}`);
        }
      });

      proc.stdout?.setEncoding('utf8');
      proc.stdout?.on('data', (chunk: string) => {
        if (settled) {
          return;
        }
        stdoutBuffer += chunk;
        let newlineIdx = stdoutBuffer.indexOf('\n');
        while (newlineIdx !== -1) {
          const line = stdoutBuffer.slice(0, newlineIdx).trim();
          stdoutBuffer = stdoutBuffer.slice(newlineIdx + 1);
          if (line.startsWith('{') && line.endsWith('}')) {
            const parsed = tryParseHandshakeLine(line);
            if (parsed) {
              settled = true;
              stdoutBuffer = '';
              clearTimeout(timer);
              this.session = parsed;
              this.output.appendLine(`[daemon] Handshake ready on 127.0.0.1:${parsed.port}`);
              resolve(parsed);
              return;
            }
          }
          newlineIdx = stdoutBuffer.indexOf('\n');
        }
      });

      proc.on('error', (err: NodeJS.ErrnoException) => {
        const hint =
          err.code === 'ENOENT'
            ? ` (configure "embeddedAde.binaryPath" or set EXT_MODELS_BIN)`
            : '';
        fail(`Failed to start ADE daemon "${binPath}": ${err.message}${hint}`);
      });

      proc.on('exit', (code, signal) => {
        this.output.appendLine(
          `[daemon] Process exited (code=${code ?? 'null'}, signal=${signal ?? 'null'})`
        );
        if (this.child === proc) {
          this.child = null;
          this.session = null;
        }
        if (!settled) {
          fail(`ADE daemon exited before handshake (code=${code ?? 'null'}, signal=${signal ?? 'null'})`);
        }
      });
    });
  }

  private sendHttpRequest<T>(
    handshake: DaemonHandshake,
    method: string,
    requestPath: string,
    body?: unknown
  ): Promise<DaemonResponse<T>> {
    const origin = `http://127.0.0.1:${handshake.port}`;
    const isWrite = method !== 'GET' && method !== 'HEAD';
    const headers: Record<string, string> = {
      'X-Ext-Models-Token': handshake.token,
      Origin: origin,
      Accept: 'application/json, text/html;q=0.9, */*;q=0.8',
    };
    if (isWrite) {
      headers['X-Ext-Models-Action'] = 'ade';
    }

    let payloadBuffer: Buffer | null = null;
    if (body !== undefined && body !== null && method !== 'GET' && method !== 'HEAD') {
      const serialized = typeof body === 'string' ? body : JSON.stringify(body);
      payloadBuffer = Buffer.from(serialized, 'utf8');
      headers['Content-Type'] = 'application/json; charset=utf-8';
      headers['Content-Length'] = String(payloadBuffer.byteLength);
    }

    return new Promise<DaemonResponse<T>>((resolve, reject) => {
      const req = http.request(
        {
          protocol: 'http:',
          hostname: '127.0.0.1',
          port: handshake.port,
          method,
          path: requestPath,
          headers,
          timeout: REQUEST_TIMEOUT_MS,
        },
        (res) => {
          const chunks: Buffer[] = [];
          res.on('data', (chunk: Buffer) => chunks.push(chunk));
          res.on('end', () => {
            const rawText = Buffer.concat(chunks).toString('utf8');
            const status = res.statusCode ?? 500;
            const ok = status >= 200 && status < 300;
            const contentType = String(res.headers['content-type'] ?? '');
            const parsedData = parseResponseBody<T>(rawText, contentType);
            const error = ok ? undefined : extractErrorMessage(parsedData, rawText, status);
            resolve({
              ok,
              status,
              data: parsedData,
              rawText,
              error,
            });
          });
        }
      );

      req.on('timeout', () => {
        req.destroy(new Error(`ADE daemon request timed out (${method} ${requestPath})`));
      });

      req.on('error', (err) => {
        reject(err);
      });

      if (payloadBuffer) {
        req.write(payloadBuffer);
      }
      req.end();
    });
  }

  private clearActiveProcess(): void {
    const proc = this.child;
    this.child = null;
    this.session = null;
    this.handshakePromise = null;
    if (proc) {
      safeKill(proc);
    }
  }
}

function normalizeRequestPath(apiPath: string): string {
  const trimmed = apiPath.trim();
  if (!trimmed) {
    return '/';
  }
  if (trimmed.startsWith('http://') || trimmed.startsWith('https://')) {
    const parsed = new URL(trimmed);
    return `${parsed.pathname}${parsed.search}`;
  }
  return trimmed.startsWith('/') ? trimmed : `/${trimmed}`;
}

function tryParseHandshakeLine(line: string): DaemonHandshake | null {
  try {
    const obj = JSON.parse(line) as Record<string, unknown>;
    const port = obj.port;
    const token = obj.token;
    if (
      typeof port !== 'number' ||
      !Number.isInteger(port) ||
      port <= 0 ||
      port > 65535 ||
      typeof token !== 'string' ||
      token.trim().length === 0
    ) {
      return null;
    }
    const url =
      typeof obj.url === 'string' && obj.url.trim().length > 0
        ? obj.url.trim()
        : `http://127.0.0.1:${port}/ade`;
    return { port, token: token.trim(), url };
  } catch {
    return null;
  }
}

function parseResponseBody<T>(rawText: string, contentType: string): T | null {
  if (!rawText) {
    return null;
  }
  const trimmed = rawText.trim();
  if (contentType.includes('application/json') || trimmed.startsWith('{') || trimmed.startsWith('[')) {
    try {
      return JSON.parse(rawText) as T;
    } catch {
      // Fall through to raw string when non-JSON content starts with brace
    }
  }
  return rawText as unknown as T;
}

function extractErrorMessage(parsed: unknown, rawText: string, status: number): string {
  if (parsed && typeof parsed === 'object') {
    const record = parsed as Record<string, unknown>;
    if (record.error && typeof record.error === 'object') {
      const errObj = record.error as Record<string, unknown>;
      if (typeof errObj.message === 'string' && errObj.message.trim()) {
        return errObj.message.trim();
      }
    }
    if (typeof record.error === 'string' && record.error.trim()) {
      return record.error.trim();
    }
    if (typeof record.message === 'string' && record.message.trim()) {
      return record.message.trim();
    }
  }
  const compact = rawText.trim();
  return compact.length > 0 ? compact.slice(0, 300) : `HTTP ${status}`;
}

function safeKill(proc: ChildProcess): void {
  if (proc.exitCode !== null || proc.killed) {
    return;
  }
  try {
    proc.kill('SIGTERM');
  } catch {
    // Ignore errors if the process already exited
  }
}

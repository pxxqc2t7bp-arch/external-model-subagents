import * as vscode from 'vscode';
import { DaemonClient } from './daemonClient';
import { LspSyncManager } from './lspSync';
import { ADE_PATCH_SCHEME, AdePatchContentProvider, AdePatchManager } from './patchDiff';
import { AdeWorkbenchViewProvider } from './webviewHost';

export function activate(context: vscode.ExtensionContext): void {
  const outputChannel = vscode.window.createOutputChannel('Embedded ADE');
  const daemonClient = new DaemonClient(outputChannel);
  const patchProvider = new AdePatchContentProvider(daemonClient, outputChannel);
  const patchManager = new AdePatchManager(daemonClient, patchProvider);
  const lspSync = new LspSyncManager(daemonClient, outputChannel);
  const viewProvider = new AdeWorkbenchViewProvider(
    daemonClient,
    patchManager,
    lspSync,
    outputChannel
  );

  context.subscriptions.push(
    outputChannel,
    daemonClient,
    patchProvider,
    lspSync,
    viewProvider,
    vscode.workspace.registerTextDocumentContentProvider(ADE_PATCH_SCHEME, patchProvider),
    vscode.window.registerWebviewViewProvider(AdeWorkbenchViewProvider.viewType, viewProvider, {
      webviewOptions: {
        retainContextWhenHidden: true,
      },
    }),
    vscode.commands.registerCommand('embeddedAde.openPanel', () =>
      viewProvider.openInEditorColumn()
    ),
    vscode.commands.registerCommand(
      'embeddedAde.openPatchDiff',
      (arg1?: unknown, arg2?: string, arg3?: string, arg4?: string) =>
        patchManager.openPatchDiff(arg1 as never, arg2, arg3, arg4)
    ),
    vscode.commands.registerCommand('embeddedAde.applyPatch', (arg1?: unknown, arg2?: string) =>
      patchManager.applyPatch(arg1 as never, arg2)
    ),
    vscode.commands.registerCommand('embeddedAde.rollbackPatch', (arg1?: unknown) =>
      patchManager.rollbackPatch(arg1 as never)
    ),
    vscode.commands.registerCommand('embeddedAde.syncRepoMap', () =>
      lspSync.syncRepoMapCommand()
    )
  );
}

export function deactivate(): void {
  // All resources are cleaned up via context.subscriptions
}

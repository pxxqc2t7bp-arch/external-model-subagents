import type * as vscodeTypes from 'vscode';

let cachedVscode: typeof vscodeTypes | undefined;

export function getVscode(): typeof vscodeTypes {
  if (!cachedVscode) {
    // eslint-disable-next-line @typescript-eslint/no-require-imports
    cachedVscode = require('vscode') as typeof vscodeTypes;
  }
  return cachedVscode;
}

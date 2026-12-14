#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
dest="${EXT_MODELS_PLUGIN_DIR:-$HOME/.gemini/config/plugins/external-model-subagents}"
plugin/bin/ext-models-mcp --version
mkdir -p "$dest/bin"
# Replace the executable by rename even when an old server is still running.
tmp=$(mktemp "$dest/bin/.ext-models-mcp.XXXXXXXX")
trap 'rm -f "$tmp"' EXIT
cp plugin/bin/ext-models-mcp "$tmp"
chmod 755 "$tmp"
for path in plugin/*; do
  [[ "$path" == plugin/bin ]] || cp -R "$path" "$dest/"
done
mv -f "$tmp" "$dest/bin/ext-models-mcp"
ln -sfn ext-models-mcp "$dest/bin/ext-models"
"$dest/bin/ext-models-mcp" --version
printf 'Installed in %s. Restart Antigravity to load the plugin.\n' "$dest"

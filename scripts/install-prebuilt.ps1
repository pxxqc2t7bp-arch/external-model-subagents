$ErrorActionPreference = 'Stop'
$dest = $env:EXT_MODELS_PLUGIN_DIR
if (-not $dest) {
    $dest = Join-Path $HOME '.gemini\config\plugins\external-model-subagents'
}
$source = Join-Path $PSScriptRoot 'plugin'
$bin = Join-Path $dest 'bin\ext-models-mcp.exe'
& (Join-Path $source 'bin\ext-models-mcp.exe') --version
if ($LASTEXITCODE -ne 0) { throw 'Cannot start the packaged executable.' }

New-Item -ItemType Directory -Path $dest -Force | Out-Null
Copy-Item -Path (Join-Path $source '*') -Destination $dest -Recurse -Force
# The plugin host launches the native executable directly, even for paths with spaces.
foreach ($name in 'mcp_config.json', 'sidecars\run-view\sidecar.json') {
    $path = Join-Path $dest $name
    $config = Get-Content -LiteralPath $path -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($name -eq 'mcp_config.json') {
        $config.mcpServers.hub.command = $bin
        $config.mcpServers.hub.args = @('mcp')
    } else {
        $config.command = $bin
        $config.args = @('ui')
    }
    [IO.File]::WriteAllText($path, ($config | ConvertTo-Json -Depth 16))
}
& $bin --version
if ($LASTEXITCODE -ne 0) { throw 'Installed executable failed verification.' }
Write-Host "Installed in $dest. Restart Antigravity to load the plugin."

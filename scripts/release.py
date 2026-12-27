"""Package a native plugin, smoke test the archive, or prepare the release assets."""

import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DIST = ROOT / "dist"
VERSION = json.loads((ROOT / "plugin.json").read_text(encoding="utf-8"))["version"]
TAG = "v" + VERSION
NAME = "external-model-subagents-" + TAG
PLATFORMS = {
    ("Darwin", "arm64"): "macos-arm64.tar.gz",
    ("Linux", "x86_64"): "linux-x64.tar.gz",
    ("Windows", "amd64"): "windows-x64.zip",
}
FILES = (
    "plugin.json", "mcp_config.json", "sidecars/run-view/sidecar.json",
    "skills/external-model-subagents/SKILL.md", "skills/ade-workspace/SKILL.md",
    "harnesses.example.json",
    "models.example.json", "http-harnesses.example.json", "README.md",
    "README.zh-CN.md", "ARCHITECTURE.md", "CHANGELOG.md", "LICENSE",
)


def smoke(archive, folder, windows):
    # Test the actual download in an isolated home, including a path with spaces.
    with tempfile.TemporaryDirectory() as work:
        home = Path(work) / "test home"
        dest = home / ".gemini/config/plugins/external-model-subagents"
        dest.mkdir(parents=True)
        sentinel = dest / "models.json"
        sentinel.write_text("{}", encoding="utf-8")
        env = dict(os.environ, HOME=str(home), USERPROFILE=str(home),
                   EXT_MODELS_PLUGIN_DIR=str(dest), EXT_MODELS_MCP_UI="0")
        env.pop("EXT_MODELS_BIN", None)
        shutil.unpack_archive(archive, work)
        install = (["powershell.exe", "-NoProfile", "-NonInteractive", "-File", "install.ps1"]
                   if windows else ["./install.sh"])
        subprocess.run(install, cwd=Path(work) / folder, env=env, check=True, timeout=60)
        if sentinel.read_text(encoding="utf-8") != "{}":
            raise RuntimeError("Installer overwrote a user configuration file")
        for path in FILES:
            if not (dest / path).is_file():
                raise RuntimeError(f"Missing installed file: {path}")
        hub = json.loads((dest / "mcp_config.json").read_text(encoding="utf-8"))["mcpServers"]["hub"]
        sidecar = json.loads((dest / "sidecars/run-view/sidecar.json").read_text(encoding="utf-8"))
        if windows and (sidecar["command"] != hub["command"] or sidecar["args"] != ["ui"]):
            raise RuntimeError("Wrong Windows sidecar command")
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize",
             "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                        "clientInfo": {"name": "release-test", "version": VERSION}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
        ]
        out = subprocess.run(
            [hub["command"], *hub["args"]], env={**env, **hub["env"]}, cwd=work,
            input="".join(json.dumps(req) + "\n" for req in requests),
            stdout=subprocess.PIPE, text=True, check=True, timeout=30,
        )
        results = {r["id"]: r["result"] for r in map(json.loads, out.stdout.splitlines())}
        tools = [t["name"] for t in results[2]["tools"]]
        if results[1]["serverInfo"]["version"] != VERSION or tools != ["dispatch", "status"]:
            raise RuntimeError("Installed server failed the version or MCP tools check")
        print(f"Verified {archive.name} installation, config preservation and MCP handshake")


def check_binary_size(size):
    mib = 1024 * 1024
    if size > 5 * mib:
        raise RuntimeError(f"Release binary exceeds 5 MiB ({size} bytes)")
    if size > mib:
        print(f"::warning::Release binary exceeds 1 MiB ({size} bytes). Maximum allowed is 5 MiB.")


def package(binary):
    suffix = PLATFORMS[platform.system(), platform.machine().lower()]
    windows = suffix.endswith(".zip")
    extension = "zip" if windows else "tar.gz"
    folder = NAME + "-" + suffix.removesuffix("." + extension)
    installer = "install.ps1" if windows else "install.sh"
    expected = "ext-models-mcp " + VERSION
    if subprocess.check_output([binary, "--version"], text=True).strip() != expected:
        raise RuntimeError("Cargo and plugin versions differ")
    size = binary.stat().st_size
    print(f"Release binary bytes: {size}")
    check_binary_size(size)
    DIST.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory() as work:
        folder_path = Path(work) / folder
        plugin = folder_path / "plugin"
        (plugin / "bin").mkdir(parents=True)
        for rel in FILES:
            (plugin / rel).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / rel, plugin / rel)
        shutil.copy2(binary, plugin / "bin" / binary.name)
        script = "install-prebuilt" + Path(installer).suffix
        shutil.copy2(ROOT / "scripts" / script, folder_path / installer)
        archive = shutil.make_archive(str(DIST / folder), "zip" if windows else "gztar",
                                      root_dir=work, base_dir=folder)
    smoke(Path(archive), folder, windows)


def prepare():
    files = sorted(NAME + "-" + suffix for suffix in PLATFORMS.values())
    if sorted(p.name for p in DIST.iterdir() if p.name != "SHA256SUMS") != files:
        raise RuntimeError(f"Expected exactly these release assets: {files}")
    with (DIST / "SHA256SUMS").open("w", encoding="ascii", newline="\n") as sums:
        for name in files:
            digest = hashlib.sha256((DIST / name).read_bytes()).hexdigest()
            print(f"{digest}  {name}", file=sums)
    changelog = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
    entry = changelog.partition(f"## [{VERSION}]")[2].partition("\n## [")[0]
    print(entry.partition("\n")[2].strip())
    print("""
### 下载安装 / Installation

- macOS Apple Silicon → `macos-arm64.tar.gz`
- Linux x86-64 (glibc) → `linux-x64.tar.gz`
- Windows x64 → `windows-x64.zip`

下载对应的压缩包，用 `SHA256SUMS` 校验，解压后在目录中运行 `./install.sh`，Windows 请在 PowerShell 中运行 `.\\install.ps1`。重启 Antigravity。无需安装 Rust。模型 CLI 和登录凭据需自行配置。

Verify the archive against `SHA256SUMS`, extract it and run `./install.sh` or `.\\install.ps1` in PowerShell. Restart Antigravity. Rust is not required. Configure your model CLIs separately.
""")


if __name__ == "__main__":
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", TAG):
        raise SystemExit(f"Invalid release version: {TAG}")
    if os.environ.get("GITHUB_REF_TYPE") == "tag" and os.environ.get("GITHUB_REF_NAME") != TAG:
        raise SystemExit(f"Tag must match plugin version {TAG}")
    if sys.argv[1:] == ["prepare"]:
        prepare()
    elif len(sys.argv) == 3 and sys.argv[1] == "package":
        package(Path(sys.argv[2]).resolve(strict=True))
    else:
        raise SystemExit("Usage: release.py package BINARY | prepare")

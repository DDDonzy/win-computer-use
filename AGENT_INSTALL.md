# Agent Installation Guide (`win-computer-use`)

This file is designed for AI coding agents (Antigravity, Claude Code, Codex CLI, OMP, Cursor, Windsurf, VS Code Copilot, Gemini CLI) to install and verify `win-computer-use` on Windows x64 in a single pass with zero Python/Node dependencies.

## One-Command PowerShell Installer

Run from a repository checkout, or download `scripts/install.ps1`:

```powershell
# Download latest GitHub Release binary into ~\mcp\win-computer-use\win-computer-use.exe
# and auto-configure detected MCP clients (use -WhatIf first to preview changes):
powershell -ExecutionPolicy Bypass -File .\scripts\install.ps1 -Client auto

# Configure specific client(s):
powershell -ExecutionPolicy Bypass -File .\scripts\install.ps1 -Client agy,omp,codex

# Build from local source checkout instead of downloading a release:
powershell -ExecutionPolicy Bypass -File .\scripts\install.ps1 -FromSource -Client auto

# Install using an already-downloaded binary:
powershell -ExecutionPolicy Bypass -File .\scripts\install.ps1 -BinaryPath C:\path\to\win-computer-use.exe -Client cursor
```

Supported `-Client` values: `auto`, `agy`, `omp`, `codex`, `claude-code`, `claude-desktop`, `cursor`, `windsurf`, `vscode`, `none` (install binary only).

## Manual Binary Download (Windows x64)

1. Download the latest release binary from:
   `https://github.com/DDDonzy/win-computer-use/releases/latest/download/win-computer-use.exe`
2. Place it at a stable path such as:
   `%USERPROFILE%\mcp\win-computer-use\win-computer-use.exe`
3. Verify the executable runs cleanly:
   ```powershell
   & "$env:USERPROFILE\mcp\win-computer-use\win-computer-use.exe" --version
   ```

## Client Configuration Locations

Generate an exact config snippet for any client with `--print-config`:

```powershell
$exe = "$env:USERPROFILE\mcp\win-computer-use\win-computer-use.exe"
& $exe --print-config generic   # AGY / OMP / Claude Desktop / Cursor / Windsurf / Gemini CLI
& $exe --print-config codex     # Codex CLI (~/.codex/config.toml)
& $exe --print-config vscode    # VS Code (.vscode/mcp.json)
```

| Client | Config Path | Key / Format |
|---|---|---|
| **Antigravity (AGY)** | `%USERPROFILE%\.gemini\config\mcp_config.json` | `mcpServers["win-computer-use"]` (JSON) |
| **OMP (Oh My Pi)** | `%USERPROFILE%\.omp\agent\mcp.json` | `mcpServers["win-computer-use"]` (JSON) |
| **Claude Code CLI** | `claude mcp add win-computer-use -- <exe>` | CLI command |
| **Claude Desktop** | `%APPDATA%\Claude\claude_desktop_config.json` | `mcpServers["win-computer-use"]` (JSON) |
| **Codex CLI** | `%USERPROFILE%\.codex\config.toml` | `[mcp_servers.win-computer-use]` (TOML) |
| **Cursor** | `%USERPROFILE%\.cursor\mcp.json` | `mcpServers["win-computer-use"]` (JSON) |
| **Windsurf** | `%USERPROFILE%\.codeium\windsurf\mcp_config.json` | `mcpServers["win-computer-use"]` (JSON) |
| **VS Code** | `<workspace>\.vscode\mcp.json` | `servers["win-computer-use"]` (JSON, `"type": "stdio"`) |

## Smoke Verification (Stdio MCP Handshake)

Verify zero-stderr MCP startup and tool discovery:

```powershell
$exe = "$env:USERPROFILE\mcp\win-computer-use\win-computer-use.exe"
@(
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"verify","version":"1.0"}}}'
  '{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}'
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
) -join "`n" | & $exe
```

Expected: 2 JSON-RPC responses (`initialize` with `serverInfo.name = "win-computer-use"` and `tools/list` exposing `computer_capabilities` and `computer_exec`), exit code `0`, empty stderr.

## Notes

- Standalone MCP only — do not install legacy duplicate plugin copies alongside the MCP server.
- All tool guidance is embedded in `initialize.instructions`, `tools/list`, MCP resource `computer-use://guide`, and in-script `help()`. No external skill file is required.

# win-computer-use

A universal, single-binary **Windows Computer Use MCP Server** written in pure Rust.  
Works with **any MCP-compatible AI Agent** — Claude Code, OpenAI Codex CLI, Cursor, Windsurf, VS Code Copilot, Claude Desktop, Gemini CLI, OMP, Antigravity (AGY), and custom MCP clients — with **zero Python/Node runtime dependencies**.

## Highlights

- **Code-Mode MCP (Strictly 2 Tools)**:
  - `computer_capabilities` (read-only): DPI awareness, monitors, `WinSta0\Default`, foreground IME, WinRT OCR languages, tiers, limits, and session state.
  - `computer_exec`: persistent in-process RustPython sandbox exposing **28 host functions** (`img_id`, `view_id`, and variables persist across calls; `import time; time.sleep(s)` is cancellable).
- **Non-Intrusive Background-First 3-Tier Input**:
  - **Tier 1 (COM UIA)**: streaming BFS `ui_tree` (returns partial results cleanly on soft timeout, cached batch COM traversal with safe `RuntimeId` fallback), `ui_invoke`, `ui_set_value` — `AutoSetFocus=false`, focus-free and IME-immune.
  - **Tier 2 (Win32 Background — Default)**: `win_click` (with `WM_*BUTTONDBLCLK` double-click and optional `modifiers`), `click_text` (1-step OCR locate + click), `win_mouse` (`move`/`down`/`up` with turn-end auto-release), `win_drag` (with optional `modifiers`), `win_scroll`, `win_type` (physical VK+scancode for ASCII in Tier 3, `KEYEVENTF_UNICODE`/`WM_CHAR` for non-ASCII, or atomic private clipboard `paste=True` hidden from `Win+V` history), and `win_press` (including numpad & X11 aliases) work behind covering windows without stealing foreground focus; optional `verify_region` (accepting `view=p` preview coords) verifies effect and auto-escalates to Tier 3 only when needed.
  - **Tier 3 (Adaptive & Sticky Foreground & Global Screen Scope)**: dynamic per-HWND foreground learning for any window that escalated via `verify_region` (zero hardcoded app/class allowlists or blocklists), explicit `scope="window" | "screen"` toggle for full-monitor capture (`snap`/`win_capture`), global screen coordinates (`hwnd=None`), unclamped out-of-window dragging, and seamless cross-window drag-and-drop without stealing focus mid-drag; sticky foreground focus across turns (`win_focus(hwnd, sticky=True)`), cross-process Windows named mutex (`Local\win-computer-use-tier3-input`, crash-safe `WAIT_ABANDONED` recovery), user focus-switch detection (`foreground_lost`), staged chord pacing, smart focus/IME restore, and LIFO `InputReleaseGuard`.
- **In-Memory 1:1 DPI Vision & Offline OCR**:
  - PerMonitorV2 HDR-aware `WGC (FP16 scRGB + SDRWhiteLevel restoration)` / `PrintWindow` → `WGC` → `BitBlt` background capture chain, noise-filtered `popups` tracking (`snap` & input actions), UIPI elevation (`elevated`) and popup ownership (`owner_hwnd`) metadata, local pixel/diff/color-cluster analysis, offline Windows WinRT OCR with CJK whitespace cleanup + phrase-level `find_text` (multi-word & CJK) + `wait_for_change(stable_ms=...)`, compact JPEG previews via `snap()` / `img_for_ai()` with default-on outer bottom+right PS/AI-style coordinate rulers (`ruler=True`) and toggleable interior dashed grids (`grid=True`, matching `view=p` coords 1:1 without obscuring window edges or altering stored 1:1 pixels), same-turn duplicate dedup, and automatic `view=` inverse coordinate mapping.
- **Stateless `Esc` Emergency Stop & Multi-Monitor Per-DPI Status Overlay**:
  - Physical `Esc` during active execution immediately aborts, cancels active drags, releases held inputs, restores focus/IME, cancels queued calls, and returns `user_aborted` with zero modal popups and zero sticky locks; click-through capture-excluded (`WDA_EXCLUDEFROMCAPTURE`) status borders and capsules render across every active monitor at its native DPI (`--preview-overlay [SECS]`).
- **Self-Contained Universal MCP Protocol**:
  - Supports MCP protocol versions `2024-11-05`, `2025-03-26`, `2025-06-18`, and `2025-11-25` (both newline-delimited and `Content-Length` stdio framing).
  - Ships self-contained `initialize.instructions`, standard MCP tool `annotations` (`readOnlyHint` / `destructiveHint`), embedded guide resource (`computer-use://guide` via `resources/list` & `resources/read`), `prompts/list`, and in-sandbox `help()` / `help("fn")`.

---

## Installation

### Option 1: One-Click Cross-Host Installer (Recommended)

Downloads the latest GitHub Release binary into `%USERPROFILE%\mcp\win-computer-use\win-computer-use.exe`, verifies MCP handshake, and configures detected agents (AGY, OMP, Codex CLI, Claude Code, Claude Desktop, Cursor, Windsurf, VS Code):

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\install.ps1 -Client auto
# Or build locally from source:
powershell -ExecutionPolicy Bypass -File .\scripts\install.ps1 -FromSource -Client auto
```

For agent-driven installation instructions, see [`AGENT_INSTALL.md`](AGENT_INSTALL.md).

### Option 2: Download Prebuilt Binary (Windows x64)

Download `win-computer-use.exe` directly from [GitHub Releases](https://github.com/DDDonzy/win-computer-use/releases/latest) and place it in any folder (e.g., `C:\Tools\win-computer-use\win-computer-use.exe`).

### Option 3: Build from Source

Requires Rust `1.98+` on Windows:

```powershell
git clone https://github.com/DDDonzy/win-computer-use.git
cd win-computer-use
cargo build --release --locked
# Output: target\release\win-computer-use.exe
```

---

## Quick Setup for Any Agent

Generate a ready-to-paste config pointing to your binary path automatically:

```powershell
.\win-computer-use.exe --print-config generic   # Claude Desktop / Cursor / Windsurf / Gemini CLI / OMP
.\win-computer-use.exe --print-config codex     # OpenAI Codex CLI (TOML)
.\win-computer-use.exe --print-config vscode    # VS Code Copilot (.vscode/mcp.json)
```

### Standard MCP JSON (Claude Desktop, Cursor, Windsurf, Gemini CLI, OMP, AGY)

```json
{
  "mcpServers": {
    "win-computer-use": {
      "command": "C:\\path\\to\\win-computer-use.exe",
      "args": []
    }
  }
}
```

### Claude Code CLI

```powershell
claude mcp add win-computer-use -- C:\path\to\win-computer-use.exe
```

### OpenAI Codex CLI (`~/.codex/config.toml`)

```toml
[mcp_servers.win-computer-use]
command = "C:\\path\\to\\win-computer-use.exe"
args = []
```

### VS Code (`.vscode/mcp.json`)

```json
{
  "servers": {
    "win-computer-use": {
      "type": "stdio",
      "command": "C:\\path\\to\\win-computer-use.exe",
      "args": []
    }
  }
}
```

### Optional Agent Skill (Open Agent Skills Standard)

Any client supporting `.agents/skills/` can optionally copy [`plugin/skills/computer-use/SKILL.md`](plugin/skills/computer-use/SKILL.md) into `.agents/skills/computer-use/SKILL.md`. Even without any external skill file, MCP clients automatically receive the core rules via `initialize.instructions`, the full guide via MCP resource `computer-use://guide`, and interactive specs via `help()` inside `computer_exec`.

---

## Sandbox Host Functions (28 Total)

| Group | Functions |
|---|---|
| **Window & Launch** | `win_list`, `win_info`, `win_children`, `win_focus`, `wait_for_window`, `app_launch` |
| **Capture & Vision** | `snap`, `win_capture`, `img_save`, `img_for_ai`, `img_pixel`, `img_diff`, `img_find_color`, `img_ocr`, `find_text`, `wait_for_change` |
| **UIA (Tier 1)** | `ui_tree`, `ui_invoke`, `ui_set_value` |
| **Input (Tier 2 / 3)** | `win_click`, `click_text`, `win_mouse`, `win_drag`, `win_scroll`, `win_press`, `win_type` |
| **System** | `sys_paths`, `help` |

---

## CLI Options

```text
win-computer-use [OPTIONS]

  --read-only               Reject side-effecting desktop actions
  --no-foreground           Reject Tier 3 foreground focus/takeover actions
  --no-screen-fallback      Disable screen_bitblt capture fallback
  --max-turn-ms <MS>        Clamp per-turn compute cap (100..=300000, default 2000)
  --export-dir <PATH>       Allow explicit PNG exports inside <PATH> (repeatable)
  --print-config [CLIENT]   Print ready-to-use MCP config (generic|claude|codex|cursor|vscode|omp)
  --preview-overlay [SECS]  Display the desktop status overlay banner live (default 3s per state)
  -h, --help                Print help information
  -V, --version             Print version information
```

## Development & Verification

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## License

[MIT](LICENSE)

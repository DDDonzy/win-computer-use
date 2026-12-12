# Win Computer Use Rules

Use the `computer-use` MCP server (`computer_capabilities`, `computer_exec`) when inspecting or automating Windows desktop GUI applications.

- **Workflows & reference**: Read the `computer-use` skill (`SKILL.md`) or MCP resource `computer-use://guide` for full workflows and the 25-function reference; `help()` and `help("fn")` are also available inside `computer_exec`.
- **Background first**: Try UIA (`ui_invoke`, `ui_set_value`) or default background mode (`mode="auto"`, optionally with `verify_region`) first—background input and `PrintWindow` work even behind other windows; switch to `mode="foreground"` or `win_focus` only after confirming background input had no effect or when an app requires focus.
- **Keep scripts short and images off by default**: Use `snap(hwnd)` for one-step capture+preview and `wait_ms=` on actions instead of `time.sleep`; omit unnecessary comments/default args/prints, leave `return_image=false` unless visually inspecting a preview, and click/drag directly via `view=p` preview coordinates when visible.

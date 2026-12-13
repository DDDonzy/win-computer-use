# Win Computer Use Rules

Use the `computer-use` MCP server (`computer_capabilities`, `computer_exec`) when inspecting or automating Windows desktop GUI applications.

- **Orchestration only (no imports)**: Write short Python scripts using only the 25 built-in host functions and plain Python syntax—no imports needed (do not import `os`, `pathlib`, or file/network modules; use `wait_ms=` instead of `time.sleep`). Read `SKILL.md` / `computer-use://guide` or call `help("fn")` for full details.
- **Background only by default**: Use UIA (`ui_invoke`, `ui_set_value`) or default `mode="auto"` (background messages—never moves the user's cursor). Do NOT pass `mode="foreground"` or call `win_focus` upfront; only fall back after verifying background input had no effect (via `verify_region` or `snap`), or if the window is minimized.
- **Keep scripts short and attach previews directly**: Use `snap(hwnd)` for one-step capture+preview and `wait_ms=` on actions; omit unnecessary comments/default args/prints, pass `return_image=true` whenever calling `snap()`/`img_for_ai()` to visually inspect a preview (avoid separate file reads on preview paths; leave `false` for non-visual scripts), and click/drag directly via `view=p` preview coordinates when visible.

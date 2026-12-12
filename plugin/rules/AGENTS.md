# Win Computer Use Rules

Use the `computer-use` MCP server (`computer_capabilities`, `computer_exec`) when inspecting, launching onto the visible desktop (`WinSta0\Default`), or automating Windows desktop GUI applications.

- **Workflows & reference**: Read the `computer-use` skill (`SKILL.md`) for workflows and the 24-function reference. Inside `computer_exec`, `help()` and `help("fn_name")` are also available on demand.
- **Stay non-intrusive (background first)**: Default to Tier 1 UIA (`ui_invoke`, `ui_set_value`) or Tier 2 background (`mode="auto"`, optionally with `verify_region`). Never call `win_focus` or `mode="foreground"` upfront—even if `win_info` reports `occluded=True` (Tier 2 background input and `PrintWindow` work behind covering windows); escalate to foreground only if background has no effect or a modifier hotkey requires it.
- **Keep images off by default**: Leave `return_image=False` unless visual inspection is needed; prefer programmatic checks (`ui_tree`, `img_ocr`, `img_find_color`, `verify_region`) before returning screenshots.
- **Always pass `view=view_id` for preview coordinates**: Whenever calling `win_click`, `win_drag`, or `win_scroll` with coordinates read from an `img_for_ai` preview, pass `view=preview["view_id"]` so the host validates freshness, bounds, and coordinate mapping.
- **Respect `Esc` user stop**: If `computer_exec` returns `user_aborted`, the user pressed `Esc` to terminate this run—stop immediately, do NOT retry, report what completed, and wait for the user's next instruction.

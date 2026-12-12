# Win Computer Use Rules

Use the `computer-use` MCP server (`computer_capabilities`, `computer_exec`) when inspecting or automating Windows desktop GUI applications.

- **Workflows & reference**: Read the `computer-use` skill (`SKILL.md`) or MCP resource `computer-use://guide` for full workflows and the 24-function reference; `help()` and `help("fn")` are also available inside `computer_exec`.
- **Prefer non-intrusive background control**: Use UIA (`ui_invoke`, `ui_set_value`) or default background mode (`mode="auto"`, optionally with `verify_region`) first—background input and `PrintWindow` work even behind other windows; use `mode="foreground"` or `win_focus` when an app ignores background input or needs focus.
- **Keep images off by default**: Leave `return_image=false` unless visual inspection is needed; prefer programmatic checks (`ui_tree`, `img_ocr`, `img_find_color`, `verify_region`) before returning screenshots.
- **Pass `view=preview` for preview coordinates**: When clicking, dragging, or scrolling with coordinates from an `img_for_ai` preview, pass `view=preview` (or `view=preview["view_id"]`) so scaling and crop offsets map automatically.

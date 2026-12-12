Windows desktop automation via two MCP tools:

- `computer_capabilities`: inspect Windows displays/DPI, OCR languages, and session status (read-only; never captures pixels).
- `computer_exec`: run Python code to inspect and automate Windows desktop apps (variables and image handles persist across calls until `reset_session=true`; `time.sleep` is cancellable).

Guidance:
- Prefer UIA (`ui_invoke`, `ui_set_value`) or default background mode (`mode="auto"`, optionally with `verify_region`) to avoid disrupting the user—background input and `PrintWindow` work even behind other windows; use `mode="foreground"` or `win_focus` when an app ignores background input or needs focus.
- Keep `return_image=false` unless you need to visually inspect an `img_for_ai` preview. Batch multi-step logic in one call and keep stdout concise.
- Shapes: `rect={x,y,w,h}`; `region=[x,y,w,h]`; `ui_tree` returns a flat list of node dicts. Pass `view=preview` when acting on preview coordinates (auto-maps scale/crop); capture and window dicts also work directly for `img_id` and `hwnd`.

Functions (24):
- Window & Launch: `win_list`, `win_info`, `win_children`, `win_focus`, `wait_for_window`, `app_launch`
- Capture & Vision: `win_capture`, `img_save`, `img_for_ai`, `img_pixel`, `img_diff`, `img_find_color`, `img_ocr`, `wait_for_change`
- UIA, Input & System: `ui_tree`, `ui_invoke`, `ui_set_value`, `win_click`, `win_drag`, `win_scroll`, `win_press`, `win_type`, `sys_paths`, `help`

Read MCP resource `computer-use://guide` or call `help()` / `help("fn")` inside `computer_exec` for full signatures and workflows.

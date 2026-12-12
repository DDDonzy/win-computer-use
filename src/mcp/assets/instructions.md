Windows desktop automation via two MCP tools:

- `computer_capabilities`: inspect Windows displays/DPI, OCR languages, and session status (read-only; never captures pixels).
- `computer_exec`: run Python code to inspect and automate Windows desktop apps (variables and image handles persist across calls until `reset_session=true`; `time.sleep` is cancellable).

Guidance:
- Background first: try UIA (`ui_invoke`, `ui_set_value`) or default background mode (`mode="auto"`, optionally with `verify_region`) first—background input and `PrintWindow` work even behind other windows; switch to `mode="foreground"` or `win_focus` only after confirming background input had no effect or when an app requires focus.
- Keep scripts short and batch steps in one call: use `snap(hwnd)` for one-step capture+preview, `wait_ms=` on actions instead of `time.sleep`, omit comments/default args/extra prints, and click/drag directly via `view=p` preview coords when visible (reserve `img_find_color` for precision). Keep `return_image=false` unless you need to visually inspect a preview.
- Shapes: `rect={x,y,w,h}`; `region=[x,y,w,h]`; `ui_tree` returns a flat list of node dicts. Capture/preview/window dicts work directly for `img_id`, `view`, and `hwnd`.

Functions (25):
- Window & Launch: `win_list`, `win_info`, `win_children`, `win_focus`, `wait_for_window`, `app_launch`
- Capture & Vision: `snap`, `win_capture`, `img_save`, `img_for_ai`, `img_pixel`, `img_diff`, `img_find_color`, `img_ocr`, `wait_for_change`
- UIA, Input & System: `ui_tree`, `ui_invoke`, `ui_set_value`, `win_click`, `win_drag`, `win_scroll`, `win_press`, `win_type`, `sys_paths`, `help`

Read MCP resource `computer-use://guide` or call `help()` / `help("fn")` inside `computer_exec` for full signatures and workflows.

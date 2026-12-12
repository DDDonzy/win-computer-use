Windows desktop GUI perception, capture, local vision/OCR, COM UIA, and 3-tier input automation via two MCP tools:

- `computer_capabilities`: read-only check of DPI awareness, monitors, `WinSta0\Default`, foreground IME, WinRT OCR languages, tiers, runtime limits, and session status (never captures pixels).
- `computer_exec`: persistent Python-syntax sandbox (`img_id`, `view_id`, and variables persist until `reset_session=True`; `import time; time.sleep(s)` is cancellable).

Key rules:
1. Stay non-intrusive (background first): prefer Tier 1 UIA (`ui_invoke`, `ui_set_value`) or Tier 2 background (`mode="auto"`, optionally with `verify_region` for automatic fallback). Never call `win_focus` or `mode="foreground"` upfront—even when `win_info` reports `occluded=True` (`PrintWindow` and Tier 2 background input work behind covering windows). Escalate to foreground only if background has no effect or for modifier hotkeys.
2. Keep `return_image=False` by default: prefer programmatic checks (`ui_tree`, `img_ocr`, `img_find_color`, `verify_region`) and batch multi-step logic in one script; keep stdout concise (6 KB cap).
3. Always pass `view=preview["view_id"]` on `win_click`, `win_drag`, or `win_scroll` when using coordinates from `img_for_ai`.
4. Respect `Esc` user stop: if `computer_exec` returns `user_aborted`, the user pressed `Esc` to abort this run—stop immediately, do NOT retry, report what ran, and wait for the user's next instruction.

24 host functions inside `computer_exec`:
- Window & Launch: `win_list`, `win_info`, `win_children`, `win_focus`, `wait_for_window`, `app_launch`
- Capture & Vision: `win_capture`, `img_save`, `img_for_ai`, `img_pixel`, `img_diff`, `img_find_color`, `img_ocr`, `wait_for_change`
- UIA & Input & System: `ui_tree`, `ui_invoke`, `ui_set_value`, `win_click`, `win_drag`, `win_scroll`, `win_press`, `win_type`, `sys_paths`, `help`

Call `help()` or `help("fn_name")` inside `computer_exec`, or read MCP resource `computer-use://guide`, for complete signatures, defaults, and workflows.

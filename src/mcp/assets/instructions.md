Windows desktop automation via two MCP tools:

- `computer_capabilities`: inspect Windows displays/DPI, OCR languages, and session status (read-only; never captures pixels).
- `computer_exec`: run short Python orchestration scripts using ONLY the built-in functions below and plain Python syntax—no imports needed (do not import `os`, `pathlib`, or file/network modules; variables and image handles persist across calls until `reset_session=true`).

Guidance:
- Background-first with adaptive foreground: use UIA (`ui_invoke`, `ui_set_value`) or default `mode="auto"` (background messages—never moves the user's cursor on standard apps). `mode="auto"` automatically routes known custom GPU/OpenGL/Vulkan windows—and any window where `verify_region` escalated from background to foreground—to sticky foreground focus across turns (never yanking focus back between turns); use `win_focus(hwnd, sticky=False)` to release sticky focus.
- Keep scripts short and batch steps in one call: `snap()`/`img_for_ai()` include an outer bottom+right coordinate ruler (`ruler=True`) and subtle interior dashed grid (`grid=True`) by default without obscuring window edges or altering stored 1:1 pixels (pass `grid=False` for clean interior pixels with outer ruler only, or `ruler=False` to omit the ruler; exported `width`/`height` include the ruler and `view=p` maps back 1:1). Use `click_text()`/`find_text()` for text labels/menus when UIA is sparse, `wait_ms=` on actions instead of `time.sleep`, omit comments/default args/extra prints, and pass `view=p` directly (works on clicks, drags, `verify_region`, and zoomed `snap`/`img_for_ai`). Pass `return_image=true` whenever calling `snap()`/`img_for_ai()` to inspect a preview; leave `false` for non-visual scripts.
- Shapes: `rect={x,y,w,h}`; `region=[x,y,w,h]`; `snap`/`win_click`/`click_text`/`win_press` include `popups:[{hwnd,hwnd_hex,title,class_name,rect,kind}]` when menus/dialogs appear; `find_text` returns `{matches:[{text,bbox,center}],coord_space:"window_physical",timed_out?}`; `ui_tree` returns a flat list of node dicts (use `.get()` on optional fields). Capture/preview/window dicts work directly for `img_id`, `view`, `target`, and `hwnd`.

Functions (28):
- `win_list(title=None, class_name=None, process=None, visible_only=True, pid=None, minimal=False)`
- `win_info(hwnd)` | `win_children(hwnd, max_depth=4, visible_only=True, min_size=10)` | `win_focus(hwnd, sticky=True)`
- `wait_for_window(title=None, class_name=None, process=None, pid=None, exclude_hwnd=None, gone=False, timeout_ms=5000)`
- `app_launch(target, args=None, cwd=None, wait_window=True, title_hint=None, timeout_ms=10000)`
- `snap(hwnd, region=None, max_dim=960, path=None, overwrite=False, view=None, grid=True, ruler=True)`
- `win_capture(hwnd, region=None, client_only=False, method="auto")` | `img_save(img_id, path=None, region=None, overwrite=False)`
- `img_for_ai(img_id, region=None, max_dim=960, path=None, summary=None, overwrite=False, view=None, grid=True, ruler=True)` | `img_pixel(img_id, x, y)`
- `img_diff(img_a, img_b, region=None, threshold=12)` | `img_ocr(img_id, region=None, lang=None)`
- `find_text(target, text, region=None, lang=None, exact=False, timeout_ms=0, view=None)` (`window_physical` coords)
- `img_find_color(img_id, rgb, tolerance=15, region=None, min_pixels=1, max_clusters=10, merge_distance=0)` (`rgb=[r,g,b]` or `"#RRGGBB"`)
- `wait_for_change(hwnd, base_img_id=None, region=None, threshold=12, min_pixels=20, timeout_ms=2000, stable_ms=0)`
- `ui_tree(hwnd, max_depth=16, max_nodes=300, filter=None, interactive_only=False, control_types=None, timeout_ms=3500)`
- `ui_invoke(hwnd, ref_id=None, name=None, automation_id=None, control_type=None, wait_ms=0)`
- `ui_set_value(hwnd, text, ref_id=None, name=None, automation_id=None, control_type=None, wait_ms=0)`
- `win_click(hwnd, x, y, button="left", clicks=1, mode="auto", view=None, verify_region=None, wait_ms=0, modifiers=None)`
- `click_text(hwnd, text, region=None, button="left", clicks=1, index=0, mode="auto", modifiers=None, timeout_ms=0, wait_ms=0, view=None)`
- `win_mouse(hwnd, x, y, action="move", button="left", mode="auto", view=None, modifiers=None, wait_ms=0)` (`move|down|up`, turn-scoped)
- `win_drag(hwnd, x1, y1, x2, y2, button="left", steps=20, step_delay_ms=8, mode="auto", view=None, verify_region=None, wait_ms=0, modifiers=None)`
- `win_scroll(hwnd, x, y, delta_y=-120, delta_x=0, mode="auto", view=None, wait_ms=0)`
- `win_press(hwnd, keys, mode="auto", verify_region=None, wait_ms=0)` | `win_type(hwnd, text, mode="auto", wait_ms=0, paste=False)`
- `sys_paths()` | `help(name=None)`

Read MCP resource `computer-use://guide` or call `help("fn")` inside `computer_exec` for full details.

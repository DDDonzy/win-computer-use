# Win Computer Use Rules

Use the `computer-use` MCP server (`computer_capabilities`, `computer_exec`) when inspecting or automating Windows desktop GUI applications.

- **Orchestration only (no imports)**: Write short Python scripts using only the 28 built-in host functions and plain Python syntax—no imports needed (do not import `os`, `pathlib`, or file/network modules; use `wait_ms=` instead of `time.sleep`). Read `SKILL.md` / `computer-use://guide` or call `help("fn")` for full details.
- **Background-first with adaptive foreground**: Use UIA (`ui_invoke`, `ui_set_value`) or default `mode="auto"` (background messages—never moves the user's cursor on standard apps). `mode="auto"` automatically adapts to sticky foreground focus for known custom GPU/OpenGL/Vulkan windows or after `verify_region` escalates from background to foreground.
- **Keep scripts short, use coordinate grids for precision clicks**: Use `snap(hwnd, grid=True)` when clicking precise UI targets visually (overlays a subtle ruler matching `view=p` coords without altering the stored 1:1 image), `wait_ms=` on actions, omit unnecessary comments/default args/prints, and pass `return_image=true` whenever inspecting a preview (leave `false` for non-visual scripts).

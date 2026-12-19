use serde_json::{Value, json};

pub const MCP_INSTRUCTIONS: &str = include_str!("assets/instructions.md");
pub const GUIDE_RESOURCE_URI: &str = "computer-use://guide";
pub const EMBEDDED_GUIDE_MD: &str = include_str!("../../plugin/skills/computer-use/SKILL.md");

pub fn initialize_payload(negotiated_proto: &str) -> Value {
    json!({
        "protocolVersion": negotiated_proto,
        "capabilities": {
            "tools": {
                "listChanged": false
            },
            "resources": {
                "subscribe": false,
                "listChanged": false
            },
            "prompts": {
                "listChanged": false
            }
        },
        "serverInfo": {
            "name": env!("CARGO_PKG_NAME"),
            "version": env!("CARGO_PKG_VERSION")
        },
        "instructions": MCP_INSTRUCTIONS.trim()
    })
}

pub fn tools_list_payload() -> Value {
    json!({
        "tools": [
            {
                "name": "computer_capabilities",
                "description": "Inspect Windows displays/DPI, OCR languages, and session status (read-only; never captures pixels).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "include_monitors": { "type": "boolean", "default": true },
                        "include_ocr_languages": { "type": "boolean", "default": true }
                    }
                },
                "annotations": {
                    "title": "Inspect Windows Desktop Capabilities",
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                }
            },
            {
                "name": "computer_exec",
                "description": "Run short Python orchestration scripts to inspect and automate Windows desktop apps using ONLY the built-in functions below and plain Python syntax—no imports needed (do not import os, pathlib, or file/network modules; variables and image handles persist across calls until reset_session=true).\n\n- Background-first with adaptive foreground & explicit window/screen scope: use UIA (ui_invoke, ui_set_value) or default mode=\"auto\" with scope=\"window\" (background messages—never moves the user's cursor on standard apps). Any window where verify_region escalates to foreground adapts dynamically to sticky foreground focus across turns; pass win_focus(hwnd, sticky=False) to release sticky focus. Pass scope=\"screen\" on snap/win_capture to capture a full monitor (hosting hwnd, or primary monitor if hwnd=None), or on win_click/click_text/win_mouse/win_drag/win_scroll for global screen coords (hwnd=None), out-of-window dragging/extrapolation, and cross-window drag-and-drop.\n- Keep scripts short and batch steps in one call: snap()/img_for_ai() include an outer bottom+right coordinate ruler (ruler=True) and subtle interior dashed grid (grid=True) by default without obscuring window edges or modifying stored 1:1 pixels (pass grid=False for clean interior pixels with outer ruler only, or ruler=False to omit the ruler; exported width/height include the ruler and view=p maps back 1:1). Use click_text()/find_text() for text labels/menus when UIA is sparse, wait_ms= on actions instead of time.sleep, omit comments/default args/extra prints, and pass view=p directly (works on clicks, drags, verify_region, and zoomed snap/img_for_ai). Pass return_image=true whenever calling snap()/img_for_ai() to inspect a preview; leave false for non-visual scripts.\n- Shapes: rect={x,y,w,h}; region=[x,y,w,h]; snap/win_click/click_text/win_press include popups:[{hwnd,hwnd_hex,title,class_name,rect,kind}] when menus/dialogs appear; find_text returns {matches:[{text,bbox,center}],coord_space:\"window_physical\"|\"screen_physical\",timed_out?}; ui_tree returns a flat list of node dicts (use .get() on optional fields). Capture/preview/window dicts work directly for img_id, view, target, and hwnd.\n\nFunctions (28):\n- win_list(title=None, class_name=None, process=None, visible_only=True, pid=None, minimal=False)\n- win_info(hwnd) | win_children(hwnd, max_depth=4, visible_only=True, min_size=10) | win_focus(hwnd, sticky=True)\n- wait_for_window(title=None, class_name=None, process=None, pid=None, exclude_hwnd=None, gone=False, timeout_ms=5000)\n- app_launch(target, args=None, cwd=None, wait_window=True, title_hint=None, timeout_ms=10000)\n- snap(hwnd=None, region=None, max_dim=960, path=None, overwrite=False, view=None, grid=True, ruler=True, scope=\"window\")\n- win_capture(hwnd=None, region=None, client_only=False, method=\"auto\", scope=\"window\") | img_save(img_id, path=None, region=None, overwrite=False)\n- img_for_ai(img_id, region=None, max_dim=960, path=None, summary=None, overwrite=False, view=None, grid=True, ruler=True) | img_pixel(img_id, x, y)\n- img_diff(img_a, img_b, region=None, threshold=12) | img_ocr(img_id, region=None, lang=None)\n- find_text(target, text, region=None, lang=None, exact=False, timeout_ms=0, view=None)  # window_physical or screen_physical coords\n- img_find_color(img_id, rgb, tolerance=15, region=None, min_pixels=1, max_clusters=10, merge_distance=0)  # rgb=[r,g,b] or \"#RRGGBB\"\n- wait_for_change(hwnd, base_img_id=None, region=None, threshold=12, min_pixels=20, timeout_ms=2000, stable_ms=0)\n- ui_tree(hwnd, max_depth=16, max_nodes=300, filter=None, interactive_only=False, control_types=None, timeout_ms=3500)\n- ui_invoke(hwnd, ref_id=None, name=None, automation_id=None, control_type=None, wait_ms=0)\n- ui_set_value(hwnd, text, ref_id=None, name=None, automation_id=None, control_type=None, wait_ms=0)\n- win_click(hwnd, x, y, button=\"left\", clicks=1, mode=\"auto\", view=None, verify_region=None, wait_ms=0, modifiers=None, scope=\"window\")\n- click_text(hwnd, text, region=None, button=\"left\", clicks=1, index=0, mode=\"auto\", modifiers=None, timeout_ms=0, wait_ms=0, view=None, scope=\"window\")\n- win_mouse(hwnd, x, y, action=\"move\", button=\"left\", mode=\"auto\", view=None, modifiers=None, wait_ms=0, scope=\"window\")  # move|down|up (turn-scoped)\n- win_drag(hwnd, x1, y1, x2, y2, button=\"left\", steps=20, step_delay_ms=8, mode=\"auto\", view=None, verify_region=None, wait_ms=0, modifiers=None, scope=\"window\")\n- win_scroll(hwnd, x, y, delta_y=-120, delta_x=0, mode=\"auto\", view=None, wait_ms=0, scope=\"window\")\n- win_press(hwnd, keys, mode=\"auto\", verify_region=None, wait_ms=0) | win_type(hwnd, text, mode=\"auto\", wait_ms=0, paste=False)\n- sys_paths() | help(name=None)\n\nRead MCP resource computer-use://guide or call help(\"fn\") for full details.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "code": { "type": "string", "description": "Python script to execute." },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 300000, "default": 30000 },
                        "return_image": { "type": "boolean", "default": false, "description": "Attach previews from snap()/img_for_ai() as inline MCP image blocks (set true whenever visually inspecting a preview)." },
                        "reset_session": { "type": "boolean", "default": false, "description": "Clear persisted Python variables and image handles before running." }
                    },
                    "required": ["code"]
                },
                "annotations": {
                    "title": "Run Windows Desktop Automation Script",
                    "readOnlyHint": false,
                    "destructiveHint": true,
                    "idempotentHint": false,
                    "openWorldHint": true
                }
            }
        ]
    })
}

pub fn resources_list_payload() -> Value {
    json!({
        "resources": [
            {
                "uri": GUIDE_RESOURCE_URI,
                "name": "Win Computer Use Guide",
                "description": "Complete workflows, background-first rules, and 28-function reference for computer_exec.",
                "mimeType": "text/markdown"
            }
        ]
    })
}

pub fn resource_templates_list_payload() -> Value {
    json!({
        "resourceTemplates": []
    })
}

pub fn resources_read_payload(uri: &str) -> Option<Value> {
    if uri == GUIDE_RESOURCE_URI {
        Some(json!({
            "contents": [
                {
                    "uri": GUIDE_RESOURCE_URI,
                    "mimeType": "text/markdown",
                    "text": EMBEDDED_GUIDE_MD
                }
            ]
        }))
    } else {
        None
    }
}

pub fn prompts_list_payload() -> Value {
    json!({
        "prompts": []
    })
}

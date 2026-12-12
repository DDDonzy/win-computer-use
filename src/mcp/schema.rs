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
                "description": "Run Python code to inspect and automate Windows desktop apps (variables and image handles persist across calls until reset_session=true; time.sleep is cancellable).\n\n- Prefer UIA (ui_invoke, ui_set_value) or default background mode (mode=\"auto\", optionally with verify_region) to avoid disrupting the user—background input and PrintWindow work even behind other windows; use mode=\"foreground\" or win_focus when an app ignores background input or needs focus.\n- Keep return_image=false unless you need to visually inspect an img_for_ai preview. Batch multi-step logic in one call and keep stdout concise.\n- Shapes: rect={x,y,w,h}; region=[x,y,w,h]; ui_tree returns a flat list of node dicts. Pass view=preview when acting on preview coordinates (auto-maps scale/crop); capture and window dicts also work directly for img_id and hwnd.\n\nFunctions (24):\n- Window & Launch: win_list, win_info, win_children, win_focus, wait_for_window, app_launch\n- Capture & Vision: win_capture, img_save, img_for_ai, img_pixel, img_diff, img_find_color, img_ocr, wait_for_change\n- UIA, Input & System: ui_tree, ui_invoke, ui_set_value, win_click, win_drag, win_scroll, win_press, win_type, sys_paths, help\n\nRead MCP resource computer-use://guide or call help() / help(\"fn\") for full signatures and workflows.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "code": { "type": "string", "description": "Python script to execute." },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 300000, "default": 30000 },
                        "return_image": { "type": "boolean", "default": false, "description": "Attach PNG previews from img_for_ai() as inline MCP image blocks in addition to disk paths." },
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
                "description": "Complete workflows, background-first rules, and 24-function reference for computer_exec.",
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

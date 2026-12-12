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
                "description": "Read-only self-check of DPI awareness, monitor topology, desktop session (WinSta0\\Default), foreground IME state, available WinRT OCR languages, supported input tiers, runtime limits, and current sandbox session state. Never captures or reads screen pixels.",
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
                "description": "Execute Python-syntax Windows desktop automation in a persistent in-process sandbox (variables, img_id, and view_id persist until reset_session=true; import time; time.sleep(s) is cancellable).\n\nRules:\n- Background first: prefer Tier 1 UIA (ui_invoke, ui_set_value) or Tier 2 background (mode=\"auto\", optionally with verify_region). Never call win_focus or mode=\"foreground\" upfront, even if win_info reports occluded=True (PrintWindow and Tier 2 background input work behind covering windows); escalate to foreground only if background has no effect or for modifier hotkeys.\n- Keep return_image=false by default: prefer programmatic checks (ui_tree, img_ocr, img_find_color, verify_region), batch multi-step logic in one script, and keep stdout concise (6 KB cap).\n- Always pass view=preview[\"view_id\"] on win_click/win_drag/win_scroll when using preview coordinates from img_for_ai.\n- On user_aborted (physical Esc pressed), stop immediately without retrying, report what ran, and wait for user instruction.\n\n24 host functions:\n- Window & Launch: win_list, win_info, win_children, win_focus, wait_for_window, app_launch\n- Capture & Vision: win_capture, img_save, img_for_ai, img_pixel, img_diff, img_find_color, img_ocr, wait_for_change\n- UIA & Input & System: ui_tree, ui_invoke, ui_set_value, win_click, win_drag, win_scroll, win_press, win_type, sys_paths, help\n\nRead MCP resource computer-use://guide for full workflows/signatures, or call help() / help(\"fn\") inside computer_exec.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "code": { "type": "string", "description": "Python-syntax script to execute in persistent session." },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 300000, "default": 30000 },
                        "return_image": { "type": "boolean", "default": false, "description": "Attach PNG previews from img_for_ai() as inline MCP image blocks in addition to disk paths." },
                        "reset_session": { "type": "boolean", "default": false, "description": "Clear persistent Python state and image/view registries before executing." }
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

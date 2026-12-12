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
                "description": "Execute Python-syntax Windows desktop automation code inside the persistent in-process sandbox (24 host functions covering windows, 1:1 capture, local vision/OCR, UIA, and background-first 3-tier input). Variables and in-memory image/view handles persist across calls. Call help() or help('fn') inside the sandbox for exact signatures and defaults.",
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

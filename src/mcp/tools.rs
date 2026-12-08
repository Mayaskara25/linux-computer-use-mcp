use std::sync::OnceLock;

use serde_json::{Map, Value, json};

/// Add the shared post-action observation arguments to a mutating tool's `properties`.
fn observed(mut props: Value) -> Value {
    let obj: &mut Map<String, Value> = props.as_object_mut().expect("properties object");
    obj.insert(
        "observe".into(),
        json!({ "type": "string", "enum": ["none", "diff", "full"], "description": "Snapshot after acting (default diff)." }),
    );
    obj.insert(
        "settle_ms".into(),
        json!({ "type": "integer", "description": "Wait before observing (default 150, max 5000)." }),
    );
    props
}

fn coord_space() -> Value {
    json!({ "type": "string", "enum": ["screen", "screenshot"], "description": "Space of x/y (default screen)." })
}

/// Return the cached MCP `tools/list` JSON schema definitions for all 13 desktop tools.
pub fn tool_definitions() -> &'static Value {
    static DEFS: OnceLock<Value> = OnceLock::new();
    DEFS.get_or_init(|| {
        json!([
        {
            "name": "desktop_snapshot",
            "description": "List interactive UI elements (stable IDs like e12) of a window; later calls return diffs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "description": "ID or class/title substring (default focused; 'all')." },
                    "mode": { "type": "string", "enum": ["auto", "full", "diff"] },
                    "root": { "type": "string", "description": "Only descendants of this element ID." },
                    "filter": { "type": "object", "properties": { "role": { "type": "string" }, "name": { "type": "string" } } },
                    "interactive_only": { "type": "boolean", "description": "Drop text/heading." },
                    "scope": { "type": "string", "enum": ["auto", "window"], "description": "window = no modal scoping." },
                    "denoise": { "type": "boolean", "description": "Drop noise (default true)." },
                    "max_tokens": { "type": "integer", "description": "List budget (default 1500)." },
                    "max_elements": { "type": "integer" },
                    "coords": { "type": "boolean", "description": "Add @x,y,wxh." },
                    "text_format": { "type": "string", "enum": ["compact", "verbose"] },
                    "include_screenshot": { "type": "boolean" },
                    "annotate_som": { "type": "boolean", "description": "Draw boxes (default true)." },
                    "max_width": { "type": "integer", "description": "Screenshot width (default 1280; 0 native)." },
                    "format": { "type": "string", "enum": ["jpeg", "png"] },
                    "quality": { "type": "integer" }
                }
            }
        },
        {
            "name": "desktop_get_text",
            "description": "Read an element's full name, text content and value.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "element_id": { "type": "string" },
                    "max_chars": { "type": "integer" }
                },
                "required": ["element_id"]
            }
        },
        {
            "name": "desktop_list_windows",
            "description": "List open windows (id, class, title, rect, focus, pid).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "desktop_focus",
            "description": "Focus a window by window_id.",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({ "window_id": { "type": "string" } })),
                "required": ["window_id"]
            }
        },
        {
            "name": "desktop_press",
            "description": "Click element_id or (x, y). GTK popups may eat the first click: repeat or press Return.",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "element_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "coord_space": coord_space()
                }))
            }
        },
        {
            "name": "desktop_double_click",
            "description": "Double-click an element_id or (x, y).",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "element_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "coord_space": coord_space()
                }))
            }
        },
        {
            "name": "desktop_long_press",
            "description": "Hold a mouse button on an element_id or (x, y).",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "element_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "duration_ms": { "type": "integer" },
                    "coord_space": coord_space()
                }))
            }
        },
        {
            "name": "desktop_drag",
            "description": "Drag from one element/point to another.",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "from_id": { "type": "string" },
                    "x1": { "type": "integer" },
                    "y1": { "type": "integer" },
                    "to_id": { "type": "string" },
                    "x2": { "type": "integer" },
                    "y2": { "type": "integer" },
                    "steps": { "type": "integer" },
                    "coord_space": coord_space()
                }))
            }
        },
        {
            "name": "desktop_scroll",
            "description": "Scroll the wheel (dy>0 up, dy<0 down), optionally at an element_id or (x, y).",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "element_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "dx": { "type": "integer" },
                    "dy": { "type": "integer" },
                    "coord_space": coord_space()
                }))
            }
        },
        {
            "name": "desktop_type",
            "description": "Type text (US keycodes; clipboard paste for Unicode or use_clipboard).",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "text": { "type": "string" },
                    "use_clipboard": { "type": "boolean" },
                    "restore_clipboard": { "type": "boolean" },
                    "paste_keys": { "type": "array", "items": { "type": "string" }, "description": "Override paste chord." }
                })),
                "required": ["text"]
            }
        },
        {
            "name": "desktop_hotkey",
            "description": "Press a key chord, e.g. ['ctrl','shift','p'].",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "keys": { "type": "array", "items": { "type": "string" }, "minItems": 1 }
                })),
                "required": ["keys"]
            }
        },
        {
            "name": "desktop_batch",
            "description": "Run up to 20 actions in order (stops on error), then observe once.",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "step_delay_ms": { "type": "integer", "description": "Pause between actions (default 60, 0-2000)." },
                    "actions": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 20,
                        "items": {
                            "type": "object",
                            "properties": { "tool": { "type": "string" }, "args": { "type": "object" } },
                            "required": ["tool"]
                        }
                    }
                })),
                "required": ["actions"]
            }
        },
        {
            "name": "desktop_wait",
            "description": "Sleep ms milliseconds.",
            "inputSchema": {
                "type": "object",
                "properties": { "ms": { "type": "integer" } },
                "required": ["ms"]
            }
        }
    ])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialized `tools/list` size before the token-reduction work (11 tools, verbose text).
    const BYTES_BEFORE: usize = 6924;

    #[test]
    fn tool_list_is_small_and_complete() {
        let defs = tool_definitions();
        let bytes = serde_json::to_string(&defs).unwrap().len();
        println!(
            "tools/list bytes: before={BYTES_BEFORE} after={bytes} (~{} tokens)",
            bytes / 4
        );
        let tools = defs.as_array().unwrap();
        assert_eq!(tools.len(), 13);
        for t in tools {
            let d = t["description"].as_str().unwrap();
            assert!(d.len() <= 100, "{} description too long: {d}", t["name"]);
        }
        // Two new tools and new args, yet smaller than before.
        assert!(bytes < BYTES_BEFORE, "{bytes}");
        for name in ["desktop_batch", "desktop_get_text"] {
            assert!(tools.iter().any(|t| t["name"] == name));
        }
        let press = tools.iter().find(|t| t["name"] == "desktop_press").unwrap();
        assert!(press["inputSchema"]["properties"]["observe"].is_object());
    }
}

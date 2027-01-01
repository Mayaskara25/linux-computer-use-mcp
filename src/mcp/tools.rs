use std::sync::OnceLock;

use serde_json::{Map, Value, json};

/// Add the shared post-action observation arguments to a mutating tool's `properties`.
fn observed(mut props: Value) -> Value {
    let obj: &mut Map<String, Value> = props.as_object_mut().expect("properties object");
    obj.insert(
        "observe".into(),
        json!({ "type": "string", "enum": ["none", "diff", "full"], "description": "Observe after acting (default diff)." }),
    );
    obj.insert(
        "settle".into(),
        json!({ "type": "string", "enum": ["fixed", "auto"] }),
    );
    obj.insert(
        "settle_ms".into(),
        json!({ "type": "integer", "description": "Wait/cap ms before observing (150; auto 1000)." }),
    );
    props
}

/// Name-target object accepted wherever an element id is (see `desktop_press`).
fn target_schema() -> Value {
    json!({
        "type": "object",
        "description": "By name (fresh walk, dialogs first); near = same-row text.",
        "properties": {
            "name": { "type": "string", "description": "Substring, any case." },
            "role": { "type": "string", "description": "btn, in, cmb, mi, tab, chk... or full role." },
            "nth": { "type": "integer", "description": "Match index." },
            "exact": { "type": "boolean" },
            "near": { "type": "string" },
            "timeout_ms": { "type": "integer", "description": "Retry ms (default 1500, max 10000)." }
        }
    })
}

/// Terse reference to the full [`target_schema`] (keeps `tools/list` small).
fn target_ref() -> Value {
    json!({ "type": "object", "description": "Name target {name, role, nth, exact}; see desktop_press." })
}

/// Shared `target` / `window` / `state` condition properties for `desktop_wait_for` and batch `expect`.
fn condition_props(timeout_desc: &str) -> Value {
    json!({
        "target": target_ref(),
        "window": { "type": "object", "properties": { "class": { "type": "string" }, "title": { "type": "string" } } },
        "state": { "type": "string", "enum": ["appears", "disappears", "enabled", "focused", "value"] },
        "value": { "type": "string", "description": "For state=value (substring)." },
        "timeout_ms": { "type": "integer", "description": timeout_desc }
    })
}

fn coord_space() -> Value {
    json!({ "type": "string", "enum": ["screen", "screenshot"], "description": "Space of x/y (default screen)." })
}

/// Return the cached MCP `tools/list` JSON schema definitions for all 27 desktop tools.
pub fn tool_definitions() -> &'static Value {
    static DEFS: OnceLock<Value> = OnceLock::new();
    DEFS.get_or_init(|| {
        json!([
        {
            "name": "desktop_snapshot",
            "description": "List a window's UI elements (IDs like e12); later calls diff. Act by target name over guessed IDs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "description": "ID or class/title substring (default focused; 'all')." },
                    "mode": { "type": "string", "enum": ["auto", "full", "diff"] },
                    "root": { "type": "string", "description": "Only descendants of this element ID." },
                    "filter": { "type": "object", "properties": { "role": { "type": "string" }, "name": { "type": "string" } } },
                    "query": { "type": "string", "description": "Search the last snapshot." },
                    "fresh": { "type": "boolean", "description": "query: re-read." },
                    "interactive_only": { "type": "boolean", "description": "Drop text/heading." },
                    "scope": { "type": "string", "enum": ["auto", "window"], "description": "window = no modal scoping." },
                    "denoise": { "type": "boolean", "description": "Default true." },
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
                    "target": target_ref(),
                    "max_chars": { "type": "integer" }
                }
            }
        },
        {
            "name": "desktop_review",
            "description": "After a task: your input actions, each target's state now, windows opened/closed. Text.",
            "inputSchema": { "type": "object", "properties": { "all": { "type": "boolean" } } }
        },
        {
            "name": "desktop_status",
            "description": "Tell the user, on screen, what you are doing; done:true when finished or stopping.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "note": { "type": "string", "description": "A few plain words: current step, or the result when done (max 80 chars)." },
                    "done": { "type": "boolean", "description": "Task over: ends your handover and refocuses the window the user was in." },
                    "stay": { "type": "boolean", "description": "With done: keep your window in front for the user to see." }
                }
            }
        },
        {
            "name": "desktop_cursor",
            "description": "Cursor position vs. where the agent last put it (user_moved = human took over).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "desktop_list_windows",
            "description": "List open windows (id, class, title, rect, focus, pid).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "desktop_focus",
            "description": "Focus a window (window_id) or an element (element_id/target).",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "window_id": { "type": "string" },
                    "element_id": { "type": "string" },
                    "target": target_ref(),
                    "pointer": { "type": "boolean", "description": "Omit: background, else focus + real. false: background only. true: real." },
                    "action_settle_ms": { "type": "integer", "description": "Background fixed wait ms." }
                }))
            }
        },
        {
            "name": "desktop_press",
            "description": "Click element_id, target or (x, y). GTK popups eat 1st click; before typing on web, expect focused.",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "element_id": { "type": "string" },
                    "target": target_schema(),
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "action": { "type": "string", "description": "AT-SPI action name (case-insensitive)." },
                    "pointer": { "type": "boolean", "description": "Omit: background, else focus + real. false: background only. true: real." },
                    "action_settle_ms": { "type": "integer", "description": "Background fixed wait ms." },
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
                    "target": target_ref(),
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
                    "target": target_ref(),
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
                    "from_target": target_ref(),
                    "x1": { "type": "integer" },
                    "y1": { "type": "integer" },
                    "to_id": { "type": "string" },
                    "to_target": target_ref(),
                    "x2": { "type": "integer" },
                    "y2": { "type": "integer" },
                    "steps": { "type": "integer" },
                    "coord_space": coord_space()
                }))
            }
        },
        {
            "name": "desktop_scroll",
            "description": "Scroll dy wheel notches (>0 up, max 10) at element_id or (x, y); reports px moved.",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "element_id": { "type": "string" },
                    "target": target_ref(),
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
            "description": "Type text: sets the value in background if it can, else keys (clipboard: Unicode).",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "text": { "type": "string" },
                    "element_id": { "type": "string", "description": "Focus this element first." },
                    "target": target_ref(),
                    "replace": { "type": "boolean", "description": "Replace the contents instead of inserting." },
                    "submit": { "type": "boolean", "description": "Then submit (form button or Enter)." },
                    "pointer": { "type": "boolean", "description": "Omit: background, else focus + real. false: background only. true: real." },
                    "action_settle_ms": { "type": "integer", "description": "Background fixed wait ms." },
                    "use_clipboard": { "type": "boolean" },
                    "restore_clipboard": { "type": "boolean" },
                    "paste_keys": { "type": "array", "items": { "type": "string" }, "description": "Override paste chord." }
                })),
                "required": ["text"]
            }
        },
        {
            "name": "desktop_fill",
            "description": "Fill many fields of one window at once, in the background; each is read back.",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "window_id": { "type": "string" },
                    "fields": {
                        "type": "array",
                        "maxItems": 30,
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string", "description": "Label; or near." },
                                "role": { "type": "string" },
                                "near": { "type": "string" },
                                "nth": { "type": "integer" },
                                "value": { "type": ["string", "boolean"], "description": "Text, option or checked." }
                            },
                            "required": ["value"]
                        }
                    },
                    "submit": { "type": "string", "description": "Button, pressed if all are ok." }
                })),
                "required": ["window_id", "fields"]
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
            "name": "desktop_window",
            "description": "Move/resize a window (no focus change); replies with its real rectangle.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" }
                },
                "required": ["window_id"]
            }
        },
        {
            "name": "desktop_batch",
            "description": "Run up to 100 actions in order, observe once. Prefer one desktop_batch with name targets and expect over several turns. E.g. [{tool:desktop_press,args:{target:{name:'Save As',role:'mi'}},expect:{window:{title:'Save As'}}},{tool:desktop_type,args:{text:'x.odt'}},{tool:desktop_press,args:{target:{name:'Save',role:'btn'}},expect:{window:{title:'Save As'},state:'disappears'}}].",
            "inputSchema": {
                "type": "object",
                "properties": observed(json!({
                    "step_delay_ms": { "type": "integer", "description": "Pause between actions (default 60, 0-2000)." },
                    "stop_on_error": { "type": "boolean", "description": "Stop at the first failed action or unmet expect (default true)." },
                    "actions": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 100,
                        "items": {
                            "type": "object",
                            "properties": {
                                "tool": { "type": "string" },
                                "args": { "type": "object" },
                                "expect": {
                                    "type": "object",
                                    "description": "Wait after the action; unmet = stop and report state.",
                                    "properties": condition_props("Default 1500.")
                                }
                            },
                            "required": ["tool"]
                        }
                    },
                    "lanes": {
                        "type": "array",
                        "items": { "type": "object" },
                        "description": "Or 2-6 parallel {window_id, actions}, background only."
                    }
                }))
            }
        },
        {
            "name": "desktop_wait_for",
            "description": "Wait until a target/window appears, disappears, is enabled/focused or has a value.",
            "inputSchema": {
                "type": "object",
                "properties": observed(condition_props("Default 5000, max 30000.")),
            }
        },
        {
            "name": "desktop_zoom",
            "description": "Zoom into a screen/screenshot region at native or 2x/3x scale. Keeps last screenshot coord_space.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" },
                    "coord_space": coord_space(),
                    "scale": { "type": "integer", "enum": [1, 2, 3], "description": "Nearest-neighbour scale (default 1)." },
                    "max_width": { "type": "integer", "description": "Downscale cap px (default 0 native)." },
                    "format": { "type": "string", "enum": ["jpeg", "png"] },
                    "quality": { "type": "integer" }
                },
                "required": ["x", "y", "width", "height"]
            }
        },
        {
            "name": "desktop_ocr",
            "description": "OCR visible text in a window or region via tesseract; returns screen rects. Reads visible pixels.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "description": "Window selector or 'all' (default focused window)." },
                    "region": {
                        "type": "object",
                        "properties": {
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "width": { "type": "integer" },
                            "height": { "type": "integer" }
                        },
                        "required": ["x", "y", "width", "height"]
                    },
                    "coord_space": coord_space(),
                    "min_conf": { "type": "number", "description": "Min word confidence 0-100 (default 60)." },
                    "max_tokens": { "type": "integer", "description": "Output budget (default 1500)." }
                }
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
        },
        {
            "name": "desktop_request_screen",
            "description": "Ask for a lease or handover; poll/update/end. Try background input once; if it does not take, use real input: a step request for a click or two, a handover for more.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "description": "Window ID or selector." },
                    "mode": { "type": "string", "enum": ["steps", "handover"], "description": "steps (default) or handover." },
                    "reason": { "type": "string", "description": "Shown to the user on the prompt." },
                    "estimate_s": { "type": "number", "description": "Estimated seconds for handover (1-1800); also enables Let it finish or updates active handover." },
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 10,
                        "description": "Real-input steps (press/double_click/type/hotkey/scroll/drag).",
                        "items": {
                            "type": "object",
                            "properties": {
                                "tool": { "type": "string" },
                                "args": { "type": "object" }
                            },
                            "required": ["tool"]
                        }
                    },
                    "deadline_s": { "type": "number", "description": "Optional auto-deny seconds for time-bound tasks." },
                    "wait_ms": { "type": "integer", "description": "Block up to ms for answer (default 0, max 30000)." },
                    "request_id": { "type": "string", "description": "Poll, update estimate, cancel, or end an earlier request." },
                    "cancel": { "type": "boolean", "description": "Cancel pending request_id." },
                    "done": { "type": "boolean", "description": "End active handover request_id and restore screen." }
                }
            }
        },
        {
            "name": "overlay_bubble",
            "description": "Show an on-screen agent bubble (streaming text, status, choices, Stop); non-input.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "text": { "type": "string" },
                    "streaming": { "type": "boolean" },
                    "status": { "type": "string", "enum": ["thinking", "speaking", "acting", "asking"] },
                    "anchor": { "description": "'corner', element_id, or {x,y}." },
                    "choices": { "type": "array", "items": { "type": "string" } },
                    "show_stop": { "type": "boolean" },
                    "wait": { "type": "boolean" },
                    "timeout_ms": { "type": "integer" },
                    "ttl_ms": { "type": "integer" }
                },
                "required": ["text"]
            }
        },
        {
            "name": "overlay_text",
            "description": "Display a floating markdown text card on screen (pinned or timed); non-input.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "text": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "coord_space": coord_space(),
                    "near_id": { "type": "string" },
                    "side": { "type": "string", "enum": ["above", "below", "left", "right"] },
                    "max_width": { "type": "integer" },
                    "pinned": { "type": "boolean" },
                    "ttl_ms": { "type": "integer" }
                },
                "required": ["text"]
            }
        },
        {
            "name": "overlay_image",
            "description": "Display a local PNG/JPEG image card on screen (<=20 MiB regular file); non-input.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "path": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "coord_space": coord_space(),
                    "max_width": { "type": "integer" },
                    "max_height": { "type": "integer" },
                    "caption": { "type": "string" },
                    "pinned": { "type": "boolean" },
                    "ttl_ms": { "type": "integer" }
                },
                "required": ["path", "x", "y"]
            }
        },
        {
            "name": "overlay_draw",
            "description": "Draw a click-through point, box, circle or arrow annotation on screen; non-input.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "kind": { "type": "string", "enum": ["point", "box", "circle", "arrow"] },
                    "element_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" },
                    "radius": { "type": "integer" },
                    "x1": { "type": "integer" },
                    "y1": { "type": "integer" },
                    "x2": { "type": "integer" },
                    "y2": { "type": "integer" },
                    "coord_space": coord_space(),
                    "label": { "type": "string" },
                    "color": { "type": "string" },
                    "ttl_ms": { "type": "integer" }
                },
                "required": ["kind"]
            }
        },
        {
            "name": "overlay_clear",
            "description": "Remove one of this session's canvas items by id, or all of them if omitted.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } }
            }
        }
    ])
    })
}

#[cfg(test)]
pub(crate) use super::tab::tool_definition as tab_tool_definition;

/// `desktop_launch`, listed only when the server has a virtual screen.
pub fn launch_tool_definition() -> Value {
    json!({
        "name": "desktop_launch",
        "description": "Start a program on your own virtual screen and wait for its window.",
        "inputSchema": {
            "type": "object",
            "properties": observed(json!({
                "argv": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Program and arguments, e.g. [\"gedit\", \"/home/me/a.txt\"]; no shell."
                },
                "wait_ms": { "type": "integer", "description": "Max wait for the window (10000)." }
            })),
            "required": ["argv"]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialized `tools/list` size before the token-reduction work (11 tools, verbose text).
    const BYTES_BEFORE: usize = 6924;

    /// Hard ceiling after the 0.3 additions (pointer:false, desktop_type targets, desktop_cursor),
    /// `desktop_review` (0.3.2), `desktop_request_screen` (0.4 WP1), `settle` (0.4 WP3),
    /// `overlay_bubble`/`overlay_clear` (0.4 WP5a), `overlay_text`/`overlay_image`/`overlay_draw` (WP5b),
    /// `desktop_status` (0.4.1), handover mode (`mode`, `estimate_s`, `done`, escalation sentence on `desktop_request_screen`),
    /// `desktop_fill` and `desktop_window` (0.7).
    const BYTES_BUDGET: usize = 19050;

    #[test]
    fn tool_list_is_small_and_complete() {
        let defs = tool_definitions();
        let bytes = serde_json::to_string(&defs).unwrap().len();
        println!(
            "tools/list bytes: before={BYTES_BEFORE} after={bytes} (~{} tokens)",
            bytes / 4
        );
        let tools = defs.as_array().unwrap();
        assert_eq!(tools.len(), 27);
        for t in tools {
            let d = t["description"].as_str().unwrap();
            let max = if t["name"] == "desktop_batch" {
                420
            } else if t["name"] == "desktop_request_screen" {
                180
            } else {
                100
            };
            assert!(d.len() <= max, "{} description too long: {d}", t["name"]);
        }
        // Keep tools/list compact as new tools are added.
        assert!(bytes < BYTES_BUDGET, "{bytes}");
        for name in [
            "desktop_batch",
            "desktop_get_text",
            "desktop_wait_for",
            "desktop_zoom",
            "desktop_ocr",
            "desktop_cursor",
            "desktop_review",
            "desktop_status",
            "desktop_request_screen",
            "overlay_bubble",
            "overlay_text",
            "overlay_image",
            "overlay_draw",
            "overlay_clear",
        ] {
            assert!(tools.iter().any(|t| t["name"] == name));
        }
        let press = tools.iter().find(|t| t["name"] == "desktop_press").unwrap();
        assert!(press["inputSchema"]["properties"]["observe"].is_object());
    }
}

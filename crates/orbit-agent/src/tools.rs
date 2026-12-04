//! The tools Orbit offers an agent, as MCP lists them.
//!
//! Each tool is also a method on the socket, by the same name and with the
//! same arguments, so `orbit mcp` passes calls through unchanged. The names
//! and the snapshot loop follow agent-browser's: take a snapshot, act on a
//! ref, take a new snapshot once the page has changed.

use std::time::Duration;

use serde_json::{json, Value};

/// One tool.
pub struct Tool {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    /// Its arguments, as a JSON Schema object.
    pub input: fn() -> Value,
    /// It only looks; it changes nothing in the browser.
    pub read_only: bool,
    /// It may wait for the person to answer a question, which takes as long
    /// as it takes.
    pub asks_the_person: bool,
}

impl Tool {
    /// The tool as MCP's `tools/list` gives it.
    pub fn to_mcp(&self) -> Value {
        json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": (self.input)(),
            "annotations": {
                "title": self.title,
                "readOnlyHint": self.read_only,
                "destructiveHint": false,
                "openWorldHint": true,
            },
        })
    }

    /// How long to wait for Orbit to answer a call of this tool.
    pub fn timeout(&self) -> Option<Duration> {
        if self.asks_the_person {
            // The person may be away; their answer is worth waiting for.
            None
        } else {
            Some(Duration::from_secs(120))
        }
    }
}

/// The tool called `name`.
pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|tool| tool.name == name)
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn tab() -> Value {
    json!({
        "type": "string",
        "description": "A tab id from `tabs` or `open`, such as \"t14\". Leave it out for your current tab: the one you opened or acted on last.",
    })
}

fn element() -> Value {
    json!({
        "type": "string",
        "description": "A ref from the latest `snapshot` of the tab, such as \"e12\".",
    })
}

/// What `orbit mcp` tells the agent when it connects, before any tool is
/// called.
pub const INSTRUCTIONS: &str = "\
Orbit is the person's web browser. These tools let you use it.

- You work in a window of your own, which Orbit opens the first time you call `open`. The person can watch it: a strip at its top says what you are doing, and a cursor shows where you click. Each tab you open shows in a row of tabs; the window follows you from tab to tab unless the person chooses to look at another, and they may close any of them. If they close the window while you work, those calls answer `stopped` from then on; if they close it after you `release`, your next `open` opens a new window.
- If the person presses Take over (or Esc) in your window, calls that use it answer `paused` until they press Hand back. Tell them what you were doing and wait; take a new snapshot when you go on.
- The loop: `snapshot` gives the page as a list of elements with refs such as e12. Act on a ref with `click`, `type`, `select`, `hover` or `scroll`, then take a new `snapshot` to see what changed. Refs from before a page changed answer `stale_ref`.
- `read` gives a page's text, for reading rather than acting. `screenshot` shows how it looks.
- You start in the Agents space, which is signed in nowhere. `spaces` lists the person's other spaces that you may use; `switch_space` takes you into one: the tabs you open from then on are signed in as the person is there. Your tabs so far stay open, in the spaces they were opened in, and keep working by id. A space marked `ask` asks the person first; if they allow it once, that lasts until you switch to another space.
- Call `release` when your task is finished.
- Orbit leaves password and card fields out of snapshots. Don't ask the person for passwords; ask them to sign in themselves in your window.";

/// Every tool, in the order MCP lists them.
pub static TOOLS: &[Tool] = &[
    Tool {
        name: "open",
        title: "Open a page",
        description: "Opens an address in your window, in a new tab unless new_tab is false: then in your current tab, if that is in the space your new tabs go in, and in a new tab otherwise. The first call opens your window. Answers with the tab's id.",
        input: || {
            object(
                json!({
                    "url": { "type": "string", "description": "The address, such as https://example.com." },
                    "new_tab": { "type": "boolean", "default": true, "description": "Open in a new tab, or in your current tab." },
                }),
                &["url"],
            )
        },
        read_only: false,
        asks_the_person: false,
    },
    Tool {
        name: "tabs",
        title: "List tabs",
        description: "The tabs in your window, from every space you have been in. Each has an id, the space it is in, a title, an address, whether it is loading, whether it is your current tab, and whether it is the one the person is looking at.",
        input: || object(json!({}), &[]),
        read_only: true,
        asks_the_person: false,
    },
    Tool {
        name: "navigate",
        title: "Go somewhere in a tab",
        description: "Goes to an address in a tab, or back, forward, or reloads. Answers with the address it got to.",
        input: || {
            object(
                json!({
                    "tab": tab(),
                    "url": { "type": "string", "description": "Where to go. Give this or action." },
                    "action": { "type": "string", "enum": ["back", "forward", "reload"] },
                }),
                &[],
            )
        },
        read_only: false,
        asks_the_person: false,
    },
    Tool {
        name: "close_tab",
        title: "Close a tab",
        description: "Closes one of your tabs.",
        input: || object(json!({ "tab": tab() }), &["tab"]),
        read_only: false,
        asks_the_person: false,
    },
    Tool {
        name: "snapshot",
        title: "Snapshot a page",
        description: "The page as a list of its elements, each with a ref to act on, such as `- button \"Sign in\" [ref=e34]`. Interactive elements only, unless interactive is false.",
        input: || {
            object(
                json!({
                    "tab": tab(),
                    "interactive": { "type": "boolean", "default": true, "description": "Only what can be clicked, typed in or chosen. False adds headings and text." },
                    "selector": { "type": "string", "description": "Only the parts of the page matching this CSS selector, every match, such as `fieldset` for each group of options in a form." },
                }),
                &[],
            )
        },
        read_only: true,
        asks_the_person: false,
    },
    Tool {
        name: "read",
        title: "Read a page",
        description: "The page's visible text, for reading.",
        input: || object(json!({ "tab": tab() }), &[]),
        read_only: true,
        asks_the_person: false,
    },
    Tool {
        name: "click",
        title: "Click",
        description: "Clicks an element. If something covers it, such as a cookie banner, nothing is clicked and the answer names the cover; deal with that first.",
        input: || {
            object(
                json!({
                    "ref": element(),
                    "double": { "type": "boolean", "default": false },
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                }),
                &["ref"],
            )
        },
        read_only: false,
        asks_the_person: false,
    },
    Tool {
        name: "type",
        title: "Type text",
        description: "Types text into a field, or into whatever has focus if no ref is given. The text is written as it is, tabs and line breaks included. With table, each tab presses Tab and each line break presses Enter instead, which fills a spreadsheet's cells across and down from the one selected, a whole table in one call: only for a spreadsheet, since elsewhere Tab and Enter move focus and send.",
        input: || {
            object(
                json!({
                    "ref": element(),
                    "text": { "type": "string" },
                    "clear": { "type": "boolean", "default": false, "description": "Empty the field first." },
                    "submit": { "type": "boolean", "default": false, "description": "Press Enter afterwards." },
                    "table": { "type": "boolean", "default": false, "description": "Type tab-separated lines as a table into a spreadsheet: Tab between cells, Enter between rows." },
                }),
                &["text"],
            )
        },
        read_only: false,
        asks_the_person: false,
    },
    Tool {
        name: "press",
        title: "Press a key",
        description: "Presses a key in the page, such as Enter, Escape, Tab, ArrowDown or a letter, with modifiers if given. Not the browser's shortcuts: Command is never sent, nor Control with Tab or a number.",
        input: || {
            object(
                json!({
                    "tab": tab(),
                    "key": { "type": "string" },
                    "modifiers": {
                        "type": "array",
                        "items": { "type": "string", "enum": ["shift", "control", "alt"] },
                    },
                }),
                &["key"],
            )
        },
        read_only: false,
        asks_the_person: false,
    },
    Tool {
        name: "scroll",
        title: "Scroll",
        description: "Scrolls an element into view, or scrolls the page by a number of pixels in a direction.",
        input: || {
            object(
                json!({
                    "tab": tab(),
                    "ref": element(),
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                    "amount": { "type": "integer", "minimum": 1, "default": 600, "description": "Pixels." },
                }),
                &[],
            )
        },
        read_only: false,
        asks_the_person: false,
    },
    Tool {
        name: "select",
        title: "Choose in a list",
        description: "Chooses options in a select element, by their values or labels.",
        input: || {
            object(
                json!({
                    "ref": element(),
                    "values": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                }),
                &["ref", "values"],
            )
        },
        read_only: false,
        asks_the_person: false,
    },
    Tool {
        name: "hover",
        title: "Hover",
        description: "Moves the pointer over an element, for menus that open on hover.",
        input: || object(json!({ "ref": element() }), &["ref"]),
        read_only: false,
        asks_the_person: false,
    },
    Tool {
        name: "wait",
        title: "Wait",
        description: "Waits until a tab has loaded, some text shows on the page, or the address contains something. Answers whether it happened in time.",
        input: || {
            object(
                json!({
                    "tab": tab(),
                    "for": { "type": "string", "enum": ["load", "text", "url"] },
                    "value": { "type": "string", "description": "The text, or the part of the address, to wait for." },
                    "timeout_ms": { "type": "integer", "minimum": 0, "maximum": 60000, "default": 10000 },
                }),
                &["for"],
            )
        },
        read_only: true,
        asks_the_person: false,
    },
    Tool {
        name: "screenshot",
        title: "Screenshot",
        description: "A picture of a tab as it looks now, of one element, or of the whole page.",
        input: || {
            object(
                json!({
                    "tab": tab(),
                    "ref": element(),
                    "full_page": { "type": "boolean", "default": false },
                }),
                &[],
            )
        },
        read_only: true,
        asks_the_person: false,
    },
    Tool {
        name: "spaces",
        title: "List spaces",
        description: "The person's spaces that you may use, each marked allowed or ask, and which one you are in: where the tabs you open go.",
        input: || object(json!({}), &[]),
        read_only: true,
        asks_the_person: false,
    },
    Tool {
        name: "switch_space",
        title: "Switch space",
        description: "Takes you into one of the person's spaces: the tabs you open from then on go there, signed in as they are. Your earlier tabs stay open in your window and keep working by id. A space marked ask asks them first, saying your reason; allowed once, it lasts until you switch to another space.",
        input: || {
            object(
                json!({
                    "space": { "type": "string", "description": "The space's name or id, from `spaces`." },
                    "reason": { "type": "string", "description": "Why, in a sentence the person will read." },
                }),
                &["space", "reason"],
            )
        },
        read_only: false,
        asks_the_person: true,
    },
    Tool {
        name: "release",
        title: "Finish",
        description: "Tells Orbit you are done. Call it when your task is finished. If the person asks for more afterwards, carry on: `open` opens a new window if they closed yours.",
        input: || {
            object(
                json!({
                    "summary": { "type": "string", "description": "What you did, in a sentence the person will read." },
                }),
                &[],
            )
        },
        read_only: false,
        asks_the_person: false,
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn names_are_unique_and_found() {
        let mut seen = HashSet::new();
        for tool in TOOLS {
            assert!(seen.insert(tool.name), "{} twice", tool.name);
            assert!(std::ptr::eq(find(tool.name).unwrap(), tool));
        }
        assert!(find("eval").is_none());
    }

    #[test]
    fn every_schema_is_a_closed_object_whose_required_fields_exist() {
        for tool in TOOLS {
            let schema = (tool.input)();
            assert_eq!(schema["type"], "object", "{}", tool.name);
            assert_eq!(schema["additionalProperties"], false, "{}", tool.name);
            for required in schema["required"].as_array().unwrap() {
                let name = required.as_str().unwrap();
                assert!(
                    schema["properties"].get(name).is_some(),
                    "{} requires {name}, which it doesn't describe",
                    tool.name
                );
            }
        }
    }

    #[test]
    fn only_questions_to_the_person_wait_forever() {
        for tool in TOOLS {
            assert_eq!(
                tool.timeout().is_none(),
                tool.asks_the_person,
                "{}",
                tool.name
            );
        }
    }

    #[test]
    fn the_instructions_name_only_tools_there_are() {
        // Answers and levels the instructions quote, which are not tools.
        let not_tools = ["stopped", "paused", "stale_ref", "ask"];
        for (index, quoted) in INSTRUCTIONS.split('`').enumerate() {
            if index % 2 == 1 && !not_tools.contains(&quoted) {
                assert!(find(quoted).is_some(), "the instructions name `{quoted}`");
            }
        }
    }

    #[test]
    fn taking_over_windows_is_not_offered_until_it_is_built() {
        assert!(find("take_over").is_none());
    }

    #[test]
    fn mcp_gets_names_schemas_and_hints() {
        let listed = find("snapshot").unwrap().to_mcp();
        assert_eq!(listed["name"], "snapshot");
        assert_eq!(listed["inputSchema"]["type"], "object");
        assert_eq!(listed["annotations"]["readOnlyHint"], true);
    }
}

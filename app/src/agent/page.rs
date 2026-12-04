//! Reading a page and acting in it for an agent, over the DevTools pipe.
//!
//! Everything here blocks until Chromium answers, so it runs off the main
//! thread. Each call attaches to the page, does its work and lets go: nothing
//! is held between an agent's calls but its refs, which `super` keeps.
//!
//! An agent cannot run script of its own in a page. The few functions run
//! here are fixed, and what an agent passes reaches them as arguments, never
//! as code.

use std::{
    collections::{HashMap, HashSet},
    thread,
    time::{Duration, Instant},
};

use gpui_cef::devtools::Session;
use serde_json::{json, Value};

use super::snapshot::{self, Options, Snapshot};

/// How long one DevTools command gets.
const ANSWER: Duration = Duration::from_secs(10);
/// How often `wait` looks again.
const LOOK_AGAIN: Duration = Duration::from_millis(150);
/// The most text `read` gives back, in characters.
const MAX_READ: usize = 60_000;

/// Why something did not happen, in a way an agent can act on.
#[derive(Debug, PartialEq)]
pub enum Trouble {
    /// The element is under something else, described here.
    Covered(String),
    /// The element is no longer in the page.
    Gone,
    /// The call was called off part way: see [`super::Live`].
    Ended,
    /// The person took over part way.
    TakenOver,
    /// Anything else.
    Failed(String),
}

impl From<String> for Trouble {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// A page, for the length of one of an agent's calls.
pub struct Page {
    session: Session,
}

impl Page {
    /// Attaches to the page with DevTools target `target`.
    pub fn attach(target: &str) -> Result<Self, String> {
        Ok(Self {
            session: Session::attach(target)?,
        })
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.session.call(method, params, ANSWER)
    }

    /// What names the document showing. It changes when the page goes
    /// somewhere else, which is when refs into it stop meaning anything.
    pub fn document(&self) -> Result<String, String> {
        let tree = self.call("Page.getFrameTree", json!({}))?;
        tree["frameTree"]["frame"]["loaderId"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "the page has no document".to_string())
    }

    /// The page as an agent reads it: all of it, or the parts under the
    /// elements matching `selector`, every one of them up to [`MATCHES`].
    pub fn snapshot(&self, interactive: bool, selector: Option<&str>) -> Result<Snapshot, String> {
        let tree = self.call("Accessibility.getFullAXTree", json!({}))?;
        let nodes = tree["nodes"].as_array().cloned().unwrap_or_default();
        let (nodes, matched) = match selector {
            Some(selector) => {
                let (elements, matched) = self.find_all(selector)?;
                (under(&nodes, &elements), matched)
            }
            None => (nodes, 0),
        };
        let options = Options {
            interactive,
            ..Options::default()
        };
        let secret = self.secret_fields().map_err(|error| {
            format!("The page's fields could not be checked for secrets: {error}")
        })?;
        let mut snapshot = snapshot::build(&nodes, &secret, options);
        if matched > MATCHES {
            snapshot.text.push_str(&format!(
                "(The first {MATCHES} of the {matched} elements matching the selector: \
                 a narrower selector shows the rest.)\n"
            ));
        }
        Ok(snapshot)
    }

    /// The elements matching a CSS selector, in the page's order, the first
    /// [`MATCHES`] of them.
    fn find_all(&self, selector: &str) -> Result<(Vec<i64>, usize), String> {
        let document = self.call("DOM.getDocument", json!({ "depth": 0 }))?;
        let root = document["root"]["nodeId"].as_i64().unwrap_or(0);
        let found = self.call(
            "DOM.querySelectorAll",
            json!({ "nodeId": root, "selector": selector }),
        )?;
        let matched = found["nodeIds"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut elements = Vec::new();
        for node in matched.iter().filter_map(Value::as_i64).take(MATCHES) {
            let described = self.call("DOM.describeNode", json!({ "nodeId": node }))?;
            if let Some(element) = described["node"]["backendNodeId"].as_i64() {
                elements.push(element);
            }
        }
        if elements.is_empty() {
            return Err(format!("Nothing on the page matches `{selector}`."));
        }
        Ok((elements, matched.len()))
    }

    /// The fields whose values an agent is never shown: passwords, cards and
    /// one-time codes, in the page and in the frames and shadow trees in it.
    ///
    /// A page whose elements cannot be listed fails here, and so has no
    /// snapshot: better none than one that may show a card number.
    fn secret_fields(&self) -> Result<HashSet<i64>, String> {
        // Listing elements needs this, and it is forgotten with the session.
        self.call("DOM.enable", json!({}))?;
        let listed = self.call(
            "DOM.getFlattenedDocument",
            json!({ "depth": -1, "pierce": true }),
        )?;
        let nodes = listed["nodes"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        Ok(nodes
            .iter()
            .filter(|node| is_secret_field(node))
            .filter_map(|node| node["backendNodeId"].as_i64())
            .collect())
    }

    /// The middle of an element, in the page's view, after bringing it into
    /// view.
    ///
    /// The page is scrolled here at once: first as little as shows the whole
    /// element in every list or panel it scrolls in, then, if it is still not
    /// whole in the window, to the window's middle (an element taller than
    /// the window, to its top). DevTools' own `DOM.scrollIntoViewIfNeeded`
    /// follows a page's smooth scrolling, so the element was measured on its
    /// way, and stops once any of it shows, which can leave its middle past
    /// the edge. Both sent clicks to nothing (apple.com's store).
    ///
    /// In a frame the frame's window says nothing of where the frame is in
    /// the page, so there DevTools scrolls, as before.
    fn middle_of(&self, node: i64) -> Result<(f64, f64), Trouble> {
        let element = self.object_of(node)?;
        let function = "function() {
            if (!this.isConnected) return 'gone';
            const element = this.nodeType === 1 ? this : this.parentElement;
            if (!element) return '';
            const view = element.ownerDocument.defaultView;
            if (view !== view.top) return 'frame';
            const instant = (block) =>
                element.scrollIntoView({ block, inline: 'nearest', behavior: 'instant' });
            instant('nearest');
            const box = element.getBoundingClientRect();
            const tall = box.height > view.innerHeight;
            const down = tall
                ? box.top < view.innerHeight && box.bottom > 0
                : box.top >= 0 && box.bottom <= view.innerHeight;
            const across = box.width > view.innerWidth
                ? box.left < view.innerWidth && box.right > 0
                : box.left >= 0 && box.right <= view.innerWidth;
            if (!down || !across) instant(tall ? 'start' : 'center');
            return '';
        }";
        match self.run_on(&element, function, &[])?.as_str() {
            Some("gone") => return Err(Trouble::Gone),
            Some("frame") => {
                self.call(
                    "DOM.scrollIntoViewIfNeeded",
                    json!({ "backendNodeId": node }),
                )
                .map_err(gone_or_failed)?;
            }
            _ => {}
        }
        let quads = self
            .call("DOM.getContentQuads", json!({ "backendNodeId": node }))
            .map_err(gone_or_failed)?;
        let quad = quads["quads"]
            .as_array()
            .and_then(|quads| quads.first())
            .and_then(Value::as_array)
            .filter(|quad| quad.len() == 8);
        let Some(quad) = quad else {
            return Err(Trouble::Failed(
                "The element takes up no room on the page, so there is nowhere to click it.".into(),
            ));
        };
        let at = |index: usize| quad[index].as_f64().unwrap_or(0.);
        let x = (at(0) + at(2) + at(4) + at(6)) / 4.;
        let y = (at(1) + at(3) + at(5) + at(7)) / 4.;
        Ok((x, y))
    }

    /// What is on top at a point, if it is not `node`, something inside it,
    /// something it is inside, or part of its label: the swatch a radio
    /// button sits invisibly over is the radio button, as far as a click goes.
    ///
    /// Asked of the page, with `document.elementFromPoint`, which is how the
    /// page finds what a click lands on. DevTools' `DOM.getNodeForLocation`
    /// was asked before, and named a sticky header over an option that was
    /// in plain view and took clicks (apple.com's store, 2026-11-30).
    fn cover_at(&self, node: i64, (x, y): (f64, f64)) -> Result<Option<String>, Trouble> {
        let target = self.object_of(node)?;
        let answer = self.run_on(
            &target,
            "function(x, y) {
                // This runs in the element's own frame, and the point is the
                // main page's: in a frame there is nothing to compare it
                // with, so let the click say.
                if (window !== window.top) return '';
                // Brought into view only in part, an element's middle can be
                // past the edge, where a click lands on nothing.
                if (x < 0 || y < 0 || x >= innerWidth || y >= innerHeight) return 'OUTSIDE';
                let hit = document.elementFromPoint(x, y);
                if (!hit) return 'OUTSIDE';
                // The page answers with the outermost shadow host: look in.
                while (hit.shadowRoot) {
                    const inner = hit.shadowRoot.elementFromPoint(x, y);
                    if (!inner || inner === hit) break;
                    hit = inner;
                }
                const inside = (outer, inner) => {
                    for (let node = inner; node; node = node.parentNode || node.host) {
                        if (node === outer) return true;
                    }
                    return false;
                };
                if (inside(this, hit) || inside(hit, this)) return '';
                const element = hit.nodeType === 1 ? hit : hit.parentElement;
                if (!element) return '';
                // An element that takes no clicks (`pointer-events: none`),
                // such as a result card's link laid over its own content,
                // is never what a click lands on: what is under it is. If
                // that is part of the same thing, the smallest box holding
                // both being about the element's own, the click works it.
                // A real cover, such as a banner or a sticky header, only
                // shares a much bigger box with it. Only an element that
                // says so itself: the value is inherited, and a page with a
                // modal open often sets it on the whole body behind it.
                // Not a control of its own in the way, either, which would
                // take the click for itself.
                const self = this.nodeType === 1 ? this : this.parentElement;
                const parent = self && self.parentElement;
                const none = el => getComputedStyle(el).pointerEvents === 'none';
                if (self && none(self) && !(parent && none(parent))) {
                    let shared = parent;
                    while (shared && !shared.contains(element)) shared = shared.parentElement;
                    const control = element.closest(
                        'a[href], button, input, select, textarea, summary, label, \
                         [role=button], [role=link], [role=checkbox], [role=radio], [role=tab], [role=menuitem], \
                         [onclick], [tabindex]:not([tabindex=\"-1\"])');
                    const own_control = control && shared && shared.contains(control)
                        && control !== shared && !control.contains(self);
                    if (shared && !own_control) {
                        const own = self.getBoundingClientRect();
                        const both = shared.getBoundingClientRect();
                        const hit_box = element.getBoundingClientRect();
                        const slack = 16;
                        const real = own.width > 0 && own.height > 0
                            && both.width > 0 && both.height > 0;
                        const within = hit_box.left >= own.left - slack
                            && hit_box.top >= own.top - slack
                            && hit_box.right <= own.right + slack
                            && hit_box.bottom <= own.bottom + slack;
                        if (real && within
                            && both.width <= own.width + slack
                            && both.height <= own.height + slack) return '';
                    }
                }
                // In the element's label a click works the element, unless
                // it lands on a link or another control of its own there.
                const labels = this.labels ? [...this.labels] : [];
                if (labels.some(label => inside(label, hit))) {
                    const control = element.closest(
                        'a[href], button, input, select, textarea, [role=button], [role=link]');
                    if (!control || control === this
                        || !labels.some(label => inside(label, control))) return '';
                }
                const text = (element.innerText || element.getAttribute('aria-label') || '')
                    .trim().replace(/\\s+/g, ' ').slice(0, 80);
                const name = element.tagName.toLowerCase()
                    + (element.id ? '#' + element.id : '');
                return text ? name + ' \"' + text + '\"' : name;
            }",
            &[json!({ "value": x }), json!({ "value": y })],
        )?;
        let answer = match answer.as_str() {
            Some("OUTSIDE") => json!(OUTSIDE),
            _ => answer,
        };
        Ok(answer
            .as_str()
            .filter(|cover| !cover.is_empty())
            .map(str::to_string))
    }

    /// The JavaScript object for an element, to run one of our functions on.
    fn object_of(&self, node: i64) -> Result<String, Trouble> {
        let resolved = self
            .call("DOM.resolveNode", json!({ "backendNodeId": node }))
            .map_err(gone_or_failed)?;
        resolved["object"]["objectId"]
            .as_str()
            .map(str::to_string)
            .ok_or(Trouble::Gone)
    }

    /// Runs one of the functions in this file with an element as `this`.
    fn run_on(&self, object: &str, function: &str, arguments: &[Value]) -> Result<Value, Trouble> {
        let answer = self.call(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object,
                "functionDeclaration": function,
                "arguments": arguments,
                "returnByValue": true,
            }),
        )?;
        if let Some(thrown) = answer.get("exceptionDetails") {
            let why = thrown["exception"]["description"]
                .as_str()
                .or(thrown["text"].as_str())
                .unwrap_or("the page refused");
            return Err(Trouble::Failed(why.to_string()));
        }
        Ok(answer["result"]["value"].clone())
    }

    fn mouse(&self, kind: &str, (x, y): (f64, f64), more: Value) -> Result<(), String> {
        let mut event = json!({ "type": kind, "x": x, "y": y });
        if let (Some(event), Some(more)) = (event.as_object_mut(), more.as_object()) {
            event.extend(more.clone());
        }
        self.call("Input.dispatchMouseEvent", event).map(|_| ())
    }

    /// Where to click an element: its middle, once it is in view. Fails if
    /// it is disabled, which a click would pass over without a word, or if
    /// something covers it there even with it in the middle of the view.
    pub fn aim(&self, node: i64) -> Result<(f64, f64), Trouble> {
        // A form often turns on its next step a moment after the one before
        // is chosen: give it that moment before saying no.
        let mut disabled = self.is_disabled(node)?;
        for _ in 0..ENABLE_TRIES {
            if !disabled {
                break;
            }
            thread::sleep(UNCOVER_WAIT);
            disabled = self.is_disabled(node)?;
        }
        if disabled {
            return Err(Trouble::Failed(
                "That element is disabled, so clicking it does nothing. The page may want \
                 something chosen before it first: take a new snapshot."
                    .into(),
            ));
        }
        let at = self.middle_of(node)?;
        if self.cover_at(node, at)?.is_none() {
            return Ok(at);
        }
        // Brought into view at an edge, an element is often under a header
        // or bar that stays on screen there. In the middle it is clear of
        // it, once a bar that slides away as the page scrolls has gone.
        self.to_middle(node)?;
        let mut cover = None;
        for tried in 0..UNCOVER_TRIES {
            if tried > 0 {
                thread::sleep(UNCOVER_WAIT);
            }
            let at = self.middle_of(node)?;
            cover = self.cover_at(node, at)?;
            if cover.is_none() {
                return Ok(at);
            }
        }
        Err(covered(cover.unwrap_or_default()))
    }

    /// Where an element [`Self::aim`] has found is now, with no waiting:
    /// for right before the press, after the cursor's glide, when the page
    /// may have moved it. Fails as `aim` would, without trying again.
    pub fn aim_now(&self, node: i64) -> Result<(f64, f64), Trouble> {
        let at = self.middle_of(node)?;
        match self.cover_at(node, at)? {
            None => Ok(at),
            Some(cover) => Err(covered(cover)),
        }
    }

    /// Scrolls the page until an element is in the middle of the view.
    fn to_middle(&self, node: i64) -> Result<(), Trouble> {
        let element = self.object_of(node)?;
        let function = "function() {
            const element = this.nodeType === 1 ? this : this.parentElement;
            if (!element) return;
            element.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'instant' });
        }";
        self.run_on(&element, function, &[]).map(|_| ())
    }

    /// Whether an element is disabled the way a browser keeps a click from
    /// it: itself, or by a disabled fieldset. Not `aria-disabled`, which
    /// pages put on buttons that do something when clicked anyway, such as
    /// pointing at the choice still missing.
    ///
    /// An element the page has taken out, as when it draws a part of a form
    /// again, is [`Trouble::Gone`]: its ref is stale, though the page is the
    /// same, and a new snapshot has the element that took its place.
    fn is_disabled(&self, node: i64) -> Result<bool, Trouble> {
        let element = self.object_of(node)?;
        let function = "function() {
            if (!this.isConnected) return 'gone';
            const element = this.nodeType === 1 ? this : this.parentElement;
            return !!element && element.matches(':disabled');
        }";
        match self.run_on(&element, function, &[])? {
            Value::String(gone) if gone == "gone" => Err(Trouble::Gone),
            answer => Ok(answer == json!(true)),
        }
    }

    /// The middle of an element, once it is in view, whatever is over it.
    pub fn middle(&self, node: i64) -> Result<(f64, f64), Trouble> {
        self.middle_of(node)
    }

    /// Clicks at a point of the page's view, as [`Self::aim`] gave it.
    pub fn click_at(&self, at: (f64, f64), button: &str, double: bool) -> Result<(), Trouble> {
        self.mouse("mouseMoved", at, json!({}))?;
        for count in 1..=if double { 2 } else { 1 } {
            let press = json!({ "button": button, "clickCount": count });
            self.mouse("mousePressed", at, press.clone())?;
            self.mouse("mouseReleased", at, press)?;
        }
        Ok(())
    }

    /// Moves the pointer to a point of the page's view.
    pub fn hover_at(&self, at: (f64, f64)) -> Result<(), Trouble> {
        Ok(self.mouse("mouseMoved", at, json!({}))?)
    }

    /// Brings an element into view.
    pub fn scroll_to(&self, node: i64) -> Result<(), Trouble> {
        self.middle_of(node).map(|_| ())
    }

    /// Scrolls the page by `(dx, dy)` pixels, as a wheel over its middle
    /// would.
    pub fn scroll_by(&self, dx: f64, dy: f64) -> Result<(), Trouble> {
        let metrics = self.call("Page.getLayoutMetrics", json!({}))?;
        let view = &metrics["cssVisualViewport"];
        let middle = (
            view["clientWidth"].as_f64().unwrap_or(800.) / 2.,
            view["clientHeight"].as_f64().unwrap_or(600.) / 2.,
        );
        Ok(self.mouse("mouseWheel", middle, json!({ "deltaX": dx, "deltaY": dy }))?)
    }

    /// Types into an element, or into whatever has the keyboard.
    pub fn type_text(
        &self,
        node: Option<i64>,
        text: &str,
        clear: bool,
        submit: bool,
        table: bool,
        go_on: impl Fn() -> Result<(), Trouble>,
    ) -> Result<(), Trouble> {
        go_on()?;
        if let Some(node) = node {
            self.middle_of(node)?;
            self.call("DOM.focus", json!({ "backendNodeId": node }))
                .map_err(|_| {
                    Trouble::Failed(
                        "That element can't be typed in: it doesn't take the keyboard.".into(),
                    )
                })?;
            if clear {
                let object = self.object_of(node)?;
                self.run_on(
                    &object,
                    "function() {
                        if (typeof this.select === 'function') this.select();
                        else document.execCommand('selectAll', false, null);
                    }",
                    &[],
                )?;
                // Clearing is the one thing here that takes something away.
                go_on()?;
                self.press("Backspace", &[])?;
            }
        }
        for piece in pieces(text, table) {
            // A table is many keys: stop between them if the call is called
            // off, as when the person turns agents off part way.
            go_on()?;
            match piece {
                // A cell of a table starts with a real key; other text goes
                // in at once, with no key a page could take as a shortcut.
                Piece::Text(text) if table => self.write(text)?,
                Piece::Text(text) => self.insert(text)?,
                Piece::Key(key) => self.press(key, &[])?,
            }
        }
        if submit {
            go_on()?;
            self.press("Enter", &[])?;
        }
        Ok(())
    }

    /// Puts text in where the keyboard is, all at once.
    fn insert(&self, text: &str) -> Result<(), Trouble> {
        if !text.is_empty() {
            self.call("Input.insertText", json!({ "text": text }))?;
        }
        Ok(())
    }

    /// Writes a table's cell where the keyboard is. The first character goes in as a
    /// key press of its own: a spreadsheet cell that is selected but not
    /// being edited starts editing on a real key, and would drop text
    /// inserted without one. The rest goes in at once.
    fn write(&self, text: &str) -> Result<(), Trouble> {
        let mut chars = text.chars();
        let Some(first) = chars.next() else {
            return Ok(());
        };
        let first = first.to_string();
        let mut event = json!({
            "type": "keyDown",
            "key": first,
            "text": first,
            "unmodifiedText": first,
        });
        self.call("Input.dispatchKeyEvent", event.clone())?;
        event["type"] = json!("keyUp");
        if let Some(event) = event.as_object_mut() {
            event.remove("text");
            event.remove("unmodifiedText");
        }
        self.call("Input.dispatchKeyEvent", event)?;
        let rest = chars.as_str();
        if !rest.is_empty() {
            self.call("Input.insertText", json!({ "text": rest }))?;
        }
        Ok(())
    }

    /// Presses a key, with modifiers held.
    pub fn press(&self, key: &str, modifiers: &[String]) -> Result<(), Trouble> {
        let Some(key) = Key::named(key) else {
            return Err(Trouble::Failed(format!(
                "There is no key called {key:?}. Use a name such as Enter, Escape, Tab, \
                 Backspace, ArrowDown, PageDown or Space, or a single character."
            )));
        };
        let mut held = 0;
        for modifier in modifiers {
            held |= match modifier.as_str() {
                "alt" => 1,
                "control" => 2,
                "meta" => 4,
                "shift" => 8,
                _ => 0,
            };
        }
        let mut event = json!({
            "key": key.key,
            "code": key.code,
            "windowsVirtualKeyCode": key.virtual_key,
            "nativeVirtualKeyCode": key.virtual_key,
            "modifiers": held,
        });
        // With Control, Option or Command held, a key is a shortcut and
        // writes nothing.
        let writes = key.text.filter(|_| held & 0b111 == 0);
        let down = match writes {
            Some(text) => {
                event["text"] = json!(text);
                "keyDown"
            }
            None => "rawKeyDown",
        };
        event["type"] = json!(down);
        self.call("Input.dispatchKeyEvent", event.clone())?;
        event["type"] = json!("keyUp");
        if let Some(event) = event.as_object_mut() {
            event.remove("text");
        }
        self.call("Input.dispatchKeyEvent", event)?;
        Ok(())
    }

    /// Chooses the options of a select element whose value or label is one
    /// of `wanted`, and says which were chosen.
    pub fn select(&self, node: i64, wanted: &[String]) -> Result<Vec<String>, Trouble> {
        let object = self.object_of(node)?;
        let chosen = self.run_on(
            &object,
            "function(wanted) {
                if (!(this instanceof HTMLSelectElement)) return null;
                const chosen = [];
                for (const option of this.options) {
                    const pick = wanted.includes(option.value) || wanted.includes(option.label.trim());
                    if (this.multiple) option.selected = pick;
                    else if (pick && chosen.length === 0) this.value = option.value;
                    if (pick) chosen.push(option.label.trim() || option.value);
                }
                if (chosen.length === 0) return [];
                this.dispatchEvent(new Event('input', { bubbles: true }));
                this.dispatchEvent(new Event('change', { bubbles: true }));
                return this.multiple ? chosen : chosen.slice(0, 1);
            }",
            &[json!({ "value": wanted })],
        )?;
        match chosen.as_array() {
            None => Err(Trouble::Failed(
                "That isn't a select element. Click it, and then click the choice it shows.".into(),
            )),
            Some(chosen) if chosen.is_empty() => Err(Trouble::Failed(
                "None of its options has such a value or label. Take a snapshot to see them."
                    .into(),
            )),
            Some(chosen) => Ok(chosen
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()),
        }
    }

    /// One of the fixed questions this file asks a page.
    fn ask(&self, expression: &str) -> Result<Value, String> {
        let answer = self.call(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true }),
        )?;
        Ok(answer["result"]["value"].clone())
    }

    /// The page's address.
    pub fn address(&self) -> Result<String, String> {
        let address = self.ask("location.href")?;
        Ok(address.as_str().unwrap_or_default().to_string())
    }

    /// Waits until the page has loaded, shows `value` somewhere in its text,
    /// or has `value` in its address. Says whether that came in time.
    pub fn wait(&self, what: Wait, value: &str, timeout: Duration) -> Result<bool, String> {
        // The value goes in as a string of JSON, which is one of JavaScript.
        let value = Value::from(value).to_string();
        let question = match what {
            Wait::Load => "document.readyState === 'complete'".to_string(),
            // A page that was just made is an empty one, complete at once,
            // until it starts for where it was sent.
            Wait::Arrival => {
                "location.href !== 'about:blank' && document.readyState === 'complete'".to_string()
            }
            Wait::Text => format!("!!document.body && document.body.innerText.includes({value})"),
            Wait::Url => format!("location.href.includes({value})"),
        };
        let until = Instant::now() + timeout;
        loop {
            // A page between two documents has nothing to ask yet.
            if self.ask(&question).ok().and_then(|answer| answer.as_bool()) == Some(true) {
                return Ok(true);
            }
            if Instant::now() >= until {
                return Ok(false);
            }
            thread::sleep(LOOK_AGAIN);
        }
    }

    /// The page's text, for reading, with its title and address.
    pub fn read(&self) -> Result<String, String> {
        let page = self.ask(
            "({ title: document.title, url: location.href, \
               text: document.body ? document.body.innerText : '' })",
        )?;
        let text = page["text"].as_str().unwrap_or_default().trim();
        let mut shown: String = text.chars().take(MAX_READ).collect();
        if shown.len() < text.len() {
            shown.push_str("\n… (the page goes on; this is the first part of it)");
        }
        Ok(format!(
            "{}\n{}\n\n{}",
            page["title"].as_str().unwrap_or_default(),
            page["url"].as_str().unwrap_or_default(),
            shown
        ))
    }

    /// A PNG of what the page shows, of the whole page, or of one element,
    /// as base64.
    pub fn screenshot(&self, node: Option<i64>, full_page: bool) -> Result<String, Trouble> {
        let mut params = json!({ "format": "png" });
        if let Some(node) = node {
            self.middle_of(node)?;
            let model = self
                .call("DOM.getBoxModel", json!({ "backendNodeId": node }))
                .map_err(gone_or_failed)?;
            let border = model["model"]["border"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let at = |index: usize| border.get(index).and_then(Value::as_f64).unwrap_or(0.);
            let metrics = self.call("Page.getLayoutMetrics", json!({}))?;
            let view = &metrics["cssVisualViewport"];
            let scrolled = |key: &str| view[key].as_f64().unwrap_or(0.);
            params["clip"] = json!({
                "x": at(0) + scrolled("pageX"),
                "y": at(1) + scrolled("pageY"),
                "width": (at(2) - at(0)).max(1.),
                "height": (at(5) - at(1)).max(1.),
                "scale": 1,
            });
        } else if full_page {
            params["captureBeyondViewport"] = json!(true);
        }
        let shot = self.call("Page.captureScreenshot", params)?;
        shot["data"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| Trouble::Failed("Chromium gave no picture".into()))
    }
}

/// What `wait` waits for.
#[derive(Clone, Copy)]
pub enum Wait {
    Load,
    /// Loaded, somewhere other than the empty page a tab starts on.
    Arrival,
    Text,
    Url,
}

/// A failure of a command that names an element: most often because the
/// element has gone from the page.
fn gone_or_failed(message: String) -> Trouble {
    let lost = [
        "No node with given id",
        "Could not find node",
        "does not belong to the document",
        "Node is detached from document",
    ];
    if lost.iter().any(|sign| message.contains(sign)) {
        Trouble::Gone
    } else {
        Trouble::Failed(message)
    }
}

/// Whether a DOM node, as `DOM.getFlattenedDocument` lists it, is a field
/// whose value is a secret: a password, a card's details, a one-time code.
fn is_secret_field(node: &Value) -> bool {
    if !node["nodeName"]
        .as_str()
        .is_some_and(|name| name.eq_ignore_ascii_case("input"))
    {
        return false;
    }
    // Attributes come as a flat list: name, value, name, value.
    let attributes: Vec<&str> = node["attributes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let attribute = |name: &str| {
        attributes
            .chunks(2)
            .find(|pair| pair[0].eq_ignore_ascii_case(name))
            .and_then(|pair| pair.get(1))
            .map(|value| value.to_ascii_lowercase())
    };
    if attribute("type").as_deref() == Some("password") {
        return true;
    }
    attribute("autocomplete").is_some_and(|fill| {
        fill.split_whitespace().any(|token| {
            token.starts_with("cc-")
                || matches!(token, "one-time-code" | "current-password" | "new-password")
        })
    })
}

/// How long a cover gets to move off an element brought to the middle of
/// the view, such as a bar that slides away when the page scrolls up: in
/// all, about half a second.
const UNCOVER_TRIES: usize = 5;
const UNCOVER_WAIT: Duration = Duration::from_millis(120);

/// Why an element could not be clicked, from what [`Page::cover_at`] found.
fn covered(cover: String) -> Trouble {
    match cover == OUTSIDE {
        true => Trouble::Failed(
            "Nothing was clicked: the element could not be brought into view.".into(),
        ),
        false => Trouble::Covered(cover),
    }
}

/// What [`Page::cover_at`] says when the point is outside the view, which
/// [`Page::aim`] treats as a cover: the element is brought to the middle.
const OUTSIDE: &str = "outside the view";

/// How long a disabled element gets to be turned on, in steps of
/// [`UNCOVER_WAIT`]: about a second.
const ENABLE_TRIES: usize = 8;

/// How many of the elements a selector matches a snapshot shows: enough
/// for every option in a form, few enough to stay a part of the page.
const MATCHES: usize = 50;

/// The accessibility nodes under those for the DOM nodes `roots`. One root
/// becomes the tree's root; several go under a root of their own that shows
/// nothing, in the order given, and one inside another is shown once.
fn under(nodes: &[Value], roots: &[i64]) -> Vec<Value> {
    let by_id: HashMap<&str, &Value> = nodes
        .iter()
        .filter_map(|node| Some((node["nodeId"].as_str()?, node)))
        .collect();
    let mut kept = Vec::new();
    let mut tops = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        let Some(top) = nodes
            .iter()
            .find(|node| node["backendDOMNodeId"].as_i64() == Some(*root))
        else {
            continue;
        };
        let top_id = top["nodeId"].as_str().unwrap_or_default();
        if seen.contains(top_id) {
            continue;
        }
        tops.push(top_id.to_string());
        let mut wanted = vec![top_id];
        let first = kept.len();
        while let Some(id) = wanted.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(node) = by_id.get(id) else {
                continue;
            };
            let children = node["childIds"].as_array().into_iter().flatten();
            // In reverse, so the first child comes off the stack first.
            let children: Vec<_> = children.filter_map(Value::as_str).collect();
            wanted.extend(children.into_iter().rev());
            kept.push((*node).clone());
        }
        if let Some(top) = kept.get_mut(first).and_then(Value::as_object_mut) {
            top.remove("parentId");
        }
    }
    if tops.len() > 1 {
        for node in kept.iter_mut() {
            let id = node["nodeId"].as_str().unwrap_or_default();
            if tops.iter().any(|top| top == id) {
                node["parentId"] = json!(MATCHES_ROOT);
            }
        }
        let root = json!({ "nodeId": MATCHES_ROOT, "ignored": true, "childIds": tops });
        kept.insert(0, root);
    }
    kept
}

/// The made-up node the matches of a selector go under.
const MATCHES_ROOT: &str = "orbit-matches";

/// A key as DevTools wants it described.
struct Key {
    key: String,
    code: String,
    virtual_key: u32,
    /// What it writes, if anything.
    text: Option<String>,
}

impl Key {
    fn named(name: &str) -> Option<Self> {
        let plain = |key: &str, code: &str, virtual_key: u32, text: Option<&str>| {
            Some(Self {
                key: key.to_string(),
                code: code.to_string(),
                virtual_key,
                text: text.map(str::to_string),
            })
        };
        match name {
            "Enter" | "Return" => plain("Enter", "Enter", 13, Some("\r")),
            "Tab" => plain("Tab", "Tab", 9, None),
            "Escape" | "Esc" => plain("Escape", "Escape", 27, None),
            "Backspace" => plain("Backspace", "Backspace", 8, None),
            "Delete" => plain("Delete", "Delete", 46, None),
            "Space" | " " => plain(" ", "Space", 32, Some(" ")),
            "ArrowLeft" => plain("ArrowLeft", "ArrowLeft", 37, None),
            "ArrowUp" => plain("ArrowUp", "ArrowUp", 38, None),
            "ArrowRight" => plain("ArrowRight", "ArrowRight", 39, None),
            "ArrowDown" => plain("ArrowDown", "ArrowDown", 40, None),
            "PageUp" => plain("PageUp", "PageUp", 33, None),
            "PageDown" => plain("PageDown", "PageDown", 34, None),
            "End" => plain("End", "End", 35, None),
            "Home" => plain("Home", "Home", 36, None),
            _ => {
                let mut characters = name.chars();
                let (Some(character), None) = (characters.next(), characters.next()) else {
                    return None;
                };
                if character.is_control() {
                    return None;
                }
                let upper = character.to_ascii_uppercase();
                let (code, virtual_key) = match upper {
                    'A'..='Z' => (format!("Key{upper}"), upper as u32),
                    '0'..='9' => (format!("Digit{upper}"), upper as u32),
                    _ => (String::new(), 0),
                };
                Some(Self {
                    key: character.to_string(),
                    code,
                    virtual_key,
                    text: Some(character.to_string()),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(attributes: &[&str]) -> Value {
        json!({ "nodeName": "INPUT", "backendNodeId": 7, "attributes": attributes })
    }

    #[test]
    fn passwords_cards_and_codes_are_secret() {
        assert!(is_secret_field(&input(&["type", "password"])));
        assert!(is_secret_field(&input(&[
            "type",
            "text",
            "autocomplete",
            "cc-number"
        ])));
        assert!(is_secret_field(&input(&[
            "autocomplete",
            "section-pay CC-CSC"
        ])));
        assert!(is_secret_field(&input(&["autocomplete", "one-time-code"])));
        assert!(is_secret_field(&input(&[
            "type",
            "text",
            "autocomplete",
            "new-password"
        ])));
    }

    #[test]
    fn other_fields_are_not() {
        assert!(!is_secret_field(&input(&[
            "type",
            "text",
            "autocomplete",
            "email"
        ])));
        assert!(!is_secret_field(&input(&[])));
        // Named like a card field, but not an input.
        let div = json!({ "nodeName": "DIV", "attributes": ["autocomplete", "cc-number"] });
        assert!(!is_secret_field(&div));
    }

    #[test]
    fn a_part_of_the_tree_keeps_only_what_is_under_it() {
        let nodes = vec![
            json!({ "nodeId": "1", "childIds": ["2", "5"], "backendDOMNodeId": 10 }),
            json!({ "nodeId": "2", "parentId": "1", "childIds": ["3"], "backendDOMNodeId": 20 }),
            json!({ "nodeId": "3", "parentId": "2", "childIds": [], "backendDOMNodeId": 30 }),
            json!({ "nodeId": "5", "parentId": "1", "childIds": [], "backendDOMNodeId": 50 }),
        ];
        let part = under(&nodes, &[20]);
        let ids: Vec<_> = part
            .iter()
            .map(|node| node["nodeId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["2", "3"]);
        assert!(part[0].get("parentId").is_none());
        assert!(under(&nodes, &[99]).is_empty());
    }

    #[test]
    fn several_matches_are_all_kept_under_a_root_that_shows_nothing() {
        let button = |id: &str, parent: &str, name: &str, backend: i64| {
            json!({ "nodeId": id, "parentId": parent, "childIds": [], "backendDOMNodeId": backend,
                    "role": { "value": "button" }, "name": { "value": name } })
        };
        let nodes = vec![
            json!({ "nodeId": "1", "childIds": ["2", "5"], "backendDOMNodeId": 10,
                    "role": { "value": "RootWebArea" } }),
            json!({ "nodeId": "2", "parentId": "1", "childIds": ["3"], "backendDOMNodeId": 20,
                    "role": { "value": "group" } }),
            button("3", "2", "Night Sky", 30),
            button("5", "1", "256GB", 50),
        ];
        // 30 is inside 20, so it is not shown twice.
        let part = under(&nodes, &[20, 50, 30]);
        let ids: Vec<_> = part
            .iter()
            .map(|node| node["nodeId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, [MATCHES_ROOT, "2", "3", "5"]);
        assert_eq!(part[0]["ignored"], true);
        assert_eq!(part[0]["childIds"], json!(["2", "5"]));
        // What the agent is shown: both matches, once each, in the page's
        // order, and nothing for the root.
        let snapshot = crate::agent::snapshot::build(&part, &HashSet::new(), Options::default());
        let text = &snapshot.text;
        assert_eq!(text.matches("Night Sky").count(), 1, "{text}");
        assert_eq!(text.matches("256GB").count(), 1, "{text}");
        assert!(text.find("Night Sky") < text.find("256GB"), "{text}");
        assert_eq!(snapshot.refs.len(), 2);
        assert!(!text.contains(MATCHES_ROOT));
        // A single match is the tree's root, with no made-up one.
        let one = under(&nodes, &[50]);
        assert_eq!(one.len(), 1);
        assert!(one[0].get("parentId").is_none());
    }

    #[test]
    fn keys_have_names_and_characters() {
        let enter = Key::named("Enter").unwrap();
        assert_eq!((enter.virtual_key, enter.text.as_deref()), (13, Some("\r")));
        let a = Key::named("a").unwrap();
        assert_eq!(
            (a.code.as_str(), a.virtual_key, a.text.as_deref()),
            ("KeyA", 65, Some("a"))
        );
        assert!(Key::named("ArrowDown").unwrap().text.is_none());
        assert!(Key::named("NoSuchKey").is_none());
        assert!(Key::named("").is_none());
    }

    #[test]
    fn an_element_that_has_gone_is_told_apart() {
        assert_eq!(
            gone_or_failed("No node with given id found".into()),
            Trouble::Gone
        );
        assert_eq!(
            gone_or_failed("Node is detached from document".into()),
            Trouble::Gone
        );
        assert_eq!(
            gone_or_failed("something else".into()),
            Trouble::Failed("something else".into())
        );
    }
}

/// A part of what `type` was given: text to write, or a key to press.
#[derive(Debug, PartialEq)]
enum Piece<'a> {
    Text(&'a str),
    Key(&'static str),
}

/// How text is typed. As a table, which the agent asks for, each tab
/// presses Tab and each line break presses Enter, so a spreadsheet fills its
/// cells across and down from the one selected. Otherwise it is written as
/// it is, tabs and line breaks and all, so that a message box that sends on
/// Enter is not sent half written, nor its Send button reached with Tab.
fn pieces(text: &str, table: bool) -> Vec<Piece<'_>> {
    if !table {
        return vec![Piece::Text(text)];
    }
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, char)) = chars.next() {
        let key = match char {
            '\t' => "Tab",
            '\n' => "Enter",
            // A line break written as \r\n is one Enter, and so is a lone \r.
            '\r' => {
                if chars.peek().is_some_and(|(_, next)| *next == '\n') {
                    if start < at {
                        pieces.push(Piece::Text(&text[start..at]));
                    }
                    start = at + 1;
                    continue;
                }
                "Enter"
            }
            _ => continue,
        };
        if start < at {
            pieces.push(Piece::Text(&text[start..at]));
        }
        pieces.push(Piece::Key(key));
        start = at + char.len_utf8();
    }
    if start < text.len() {
        pieces.push(Piece::Text(&text[start..]));
    }
    pieces
}

#[cfg(test)]
mod typing_tests {
    use super::{pieces, Piece};

    #[test]
    fn text_is_written_as_it_is_unless_typed_as_a_table() {
        assert_eq!(
            pieces("Hello\nthere", false),
            vec![Piece::Text("Hello\nthere")]
        );
        // Tabs too: in a message box, Tab would go to its Send button.
        assert_eq!(
            pieces("Name\tAge\nBob", false),
            vec![Piece::Text("Name\tAge\nBob")]
        );
    }

    #[test]
    fn a_lone_carriage_return_is_a_line_break_too() {
        assert_eq!(
            pieces("a\rb", true),
            vec![Piece::Text("a"), Piece::Key("Enter"), Piece::Text("b")]
        );
    }

    #[test]
    fn text_with_tabs_is_typed_as_a_table() {
        assert_eq!(
            pieces("Rank\tModel\r\n1\t\tSony\n", true),
            vec![
                Piece::Text("Rank"),
                Piece::Key("Tab"),
                Piece::Text("Model"),
                Piece::Key("Enter"),
                Piece::Text("1"),
                Piece::Key("Tab"),
                Piece::Key("Tab"),
                Piece::Text("Sony"),
                Piece::Key("Enter"),
            ]
        );
    }
}

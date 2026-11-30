//! A dropdown drawn by usine itself, in place of the native `<select>`.
//!
//! A native select's open list is an OS popup: on macOS it's AppKit's menu, on
//! Linux (WebKitGTK) a GTK popover in whatever GTK theme is active — light
//! Adwaita by default, a white slab in a dark app. Page CSS only reaches the
//! closed box. Owning the whole control makes it look the same everywhere and
//! lets the list match the card menu.
//!
//! The list renders inline (next to its trigger, so call-site closures just
//! work) but `position: fixed`, so no scroller's `overflow` can clip it. A
//! full-window backdrop under it closes it on an outside click and swallows
//! the wheel, so the page can't scroll away from an open list.
//!
//! Keyboard follows a native select: ↓/↑ (or Enter/Space via the button's own
//! click) open it; inside, ↑/↓, Home/End, typeahead, Enter/Space to pick,
//! Escape to close, Tab to close and move on. While open the list holds focus
//! and stops every key from bubbling, so a modal's own Escape doesn't fire —
//! and `shortcuts.rs` skips its global Escape while a `.dd-list` exists.

use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dioxus::prelude::*;

use super::icons::IconChevron;

/// One row of a [`Dropdown`]'s list.
#[derive(Clone, PartialEq, Debug)]
pub(crate) enum DropdownItem {
    /// A pickable option.
    Opt { value: String, label: String },
    /// A non-selectable header (the `optgroup` of a native select).
    Group(String),
}

impl DropdownItem {
    pub(crate) fn opt(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self::Opt {
            value: value.into(),
            label: label.into(),
        }
    }

    pub(crate) fn group(label: impl Into<String>) -> Self {
        Self::Group(label.into())
    }

    fn as_opt(&self) -> Option<(&str, &str)> {
        match self {
            Self::Opt { value, label } => Some((value, label)),
            Self::Group(_) => None,
        }
    }
}

/// Typeahead keystrokes further apart than this start a new search.
const TYPEAHEAD_RESET: Duration = Duration::from_millis(700);
/// The list's tallest size, before the room around the trigger caps it.
const LIST_MAX_HEIGHT: f64 = 320.0;
/// Below the trigger is preferred while at least this much room is left there.
const MIN_ROOM_BELOW: f64 = 200.0;
/// Gap between the trigger and the list.
const GAP: f64 = 4.0;
/// Room kept between the list and the window edge it grows towards.
const EDGE_MARGIN: f64 = 8.0;

/// Where the open list sits, in viewport pixels (`position: fixed`).
#[derive(Clone, Copy, PartialEq, Debug)]
struct Placement {
    /// `top` when opening downwards, otherwise `bottom`.
    top: Option<f64>,
    bottom: Option<f64>,
    /// `left` normally, `right` when the trigger sits in the window's right half.
    left: Option<f64>,
    right: Option<f64>,
    max_height: f64,
    min_width: f64,
    /// Room up to the window edge the list grows towards: long labels
    /// ellipsize instead of running off-screen.
    max_width: f64,
}

impl Placement {
    fn style(&self) -> String {
        let mut s = format!(
            "max-height:{}px;min-width:{}px;max-width:{}px;",
            self.max_height, self.min_width, self.max_width
        );
        for (prop, v) in [
            ("top", self.top),
            ("bottom", self.bottom),
            ("left", self.left),
            ("right", self.right),
        ] {
            if let Some(v) = v {
                s.push_str(&format!("{prop}:{v}px;"));
            }
        }
        s
    }
}

/// Places the list for a trigger at `[left, top, right, bottom]` in a
/// `vw`×`vh` viewport: below when there's room (or more room than above),
/// otherwise above; anchored by its right edge in the right half of the window
/// so it can't run off it.
fn place(rect: [f64; 4], vw: f64, vh: f64) -> Placement {
    let [left, top, right, bottom] = rect;
    let below = vh - bottom - GAP;
    let above = top - GAP;
    let down = below >= MIN_ROOM_BELOW || below >= above;
    let room = if down { below } else { above };
    let (top_px, bottom_px) = if down {
        (Some(bottom + GAP), None)
    } else {
        (None, Some(vh - top + GAP))
    };
    let (left_px, right_px) = if (left + right) / 2.0 > vw / 2.0 {
        (None, Some((vw - right).max(0.0)))
    } else {
        (Some(left.max(0.0)), None)
    };
    // From the anchored edge to the opposite window edge, less a margin.
    let max_width = match (left_px, right_px) {
        (Some(l), _) => vw - l - EDGE_MARGIN,
        (_, Some(r)) => vw - r - EDGE_MARGIN,
        _ => vw - EDGE_MARGIN,
    }
    .max(120.0);
    Placement {
        top: top_px,
        bottom: bottom_px,
        left: left_px,
        right: right_px,
        max_height: LIST_MAX_HEIGHT.min(room - 8.0).max(80.0),
        min_width: (right - left).min(max_width),
        max_width,
    }
}

/// The label shown for `value`, if an option carries it.
fn label_for<'a>(items: &'a [DropdownItem], value: &str) -> Option<&'a str> {
    items
        .iter()
        .filter_map(DropdownItem::as_opt)
        .find(|(v, _)| *v == value)
        .map(|(_, l)| l)
}

/// Index of the option carrying `value`.
fn index_of(items: &[DropdownItem], value: &str) -> Option<usize> {
    items
        .iter()
        .position(|i| i.as_opt().is_some_and(|(v, _)| v == value))
}

/// The option `delta` options away from `from`, skipping group headers and
/// clamping at either end. From nothing, ↓ lands on the first option and ↑ on
/// the last.
fn step(items: &[DropdownItem], from: Option<usize>, delta: isize) -> Option<usize> {
    let opts: Vec<usize> = (0..items.len())
        .filter(|&i| items[i].as_opt().is_some())
        .collect();
    if opts.is_empty() {
        return None;
    }
    let Some(from) = from else {
        return Some(if delta >= 0 {
            opts[0]
        } else {
            opts[opts.len() - 1]
        });
    };
    // Where `from` sits among the options (or the option just past it, if it
    // was a header).
    let pos = opts.iter().position(|&i| i >= from).unwrap_or(opts.len());
    let on_opt = opts.get(pos) == Some(&from);
    // Off an option, `pos` is already one step down: ↓ counts from just above.
    let base = if delta > 0 && !on_opt {
        pos as isize - 1
    } else {
        pos as isize
    };
    let target = base + delta;
    let clamped = target.clamp(0, opts.len() as isize - 1) as usize;
    Some(opts[clamped])
}

/// The first option from `from` onwards (wrapping) whose label starts with
/// `prefix`, case-insensitively. A single repeated letter cycles through the
/// options starting with it, as a native select does.
fn typeahead(items: &[DropdownItem], from: Option<usize>, prefix: &str) -> Option<usize> {
    if prefix.is_empty() || items.is_empty() {
        return None;
    }
    let prefix = prefix.to_lowercase();
    let mut chars = prefix.chars();
    let first = chars.next()?;
    let repeated = chars.all(|c| c == first);
    let matches = |i: usize, p: &str| {
        items[i]
            .as_opt()
            .is_some_and(|(_, l)| l.to_lowercase().starts_with(p))
    };
    let n = items.len();
    // A fresh search (or a cycling letter) starts past the highlight; a longer
    // prefix refines the current match, so it may stay put.
    let start = from.map_or(0, |f| {
        if prefix.chars().count() == 1 || repeated {
            f + 1
        } else {
            f
        }
    });
    let found = (0..n)
        .map(|k| (start + k) % n)
        .find(|&i| matches(i, &prefix));
    if found.is_some() || !repeated {
        return found;
    }
    let single = first.to_string();
    (0..n)
        .map(|k| (start + k) % n)
        .find(|&i| matches(i, &single))
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

#[component]
pub(crate) fn Dropdown(
    value: String,
    items: Vec<DropdownItem>,
    on_change: EventHandler<String>,
    /// DOM id of the trigger, so a `label { r#for }` can point at it.
    #[props(default)]
    id: Option<String>,
    /// Extra classes on the trigger (e.g. `"sev sev-high"`).
    #[props(default)]
    class: Option<String>,
    /// Shown when no option carries `value`.
    #[props(default)]
    placeholder: Option<String>,
    #[props(default)] title: Option<String>,
    #[props(default)] aria_label: Option<String>,
) -> Element {
    let auto_id = use_hook(|| format!("dd-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed)));
    let dom_id = id.clone().unwrap_or(auto_id);
    let mut open = use_signal(|| None::<Placement>);
    let mut highlight = use_signal(|| None::<usize>);
    let mut typed = use_signal(|| (String::new(), Instant::now()));
    let mut trigger = use_signal(|| None::<Rc<MountedData>>);
    // Last pointer position seen over the list. WebKit fires a synthetic
    // mousemove/mouseenter after a keyboard scroll moves a row under a resting
    // pointer; only a position change is a real move worth highlighting for.
    let mut pointer = use_signal(|| None::<(f64, f64)>);

    // Keep the highlighted row in view as it moves (keyboard or opening).
    {
        let dom_id = dom_id.clone();
        use_effect(move || {
            if open.read().is_none() {
                return;
            }
            if let Some(i) = *highlight.read() {
                dioxus::document::eval(&format!(
                    "requestAnimationFrame(function(){{var el=document.getElementById('{dom_id}-opt-{i}');\
                     if(el)el.scrollIntoView({{block:'nearest'}});}});"
                ));
            }
        });
    }

    // No match keeps the raw value visible (a model removed since the card was
    // configured shows its id) rather than a blank box.
    let shown = label_for(&items, &value)
        .map(str::to_string)
        .or_else(|| placeholder.clone())
        .unwrap_or_else(|| value.clone());

    let open_list = {
        let dom_id = dom_id.clone();
        let items = items.clone();
        let value = value.clone();
        move || {
            let dom_id = dom_id.clone();
            let start = index_of(&items, &value);
            spawn(async move {
                let js = format!(
                    "var el=document.getElementById('{dom_id}');\
                     if(!el){{dioxus.send(null);}}else{{var r=el.getBoundingClientRect();\
                     dioxus.send([r.left,r.top,r.right,r.bottom,window.innerWidth,window.innerHeight]);}}"
                );
                let Ok(Some(m)) = dioxus::document::eval(&js).recv::<Option<Vec<f64>>>().await
                else {
                    return;
                };
                let [l, t, r, b, vw, vh] = m[..] else { return };
                highlight.set(start);
                pointer.set(None);
                typed.set((String::new(), Instant::now()));
                open.set(Some(place([l, t, r, b], vw, vh)));
            });
        }
    };

    let refocus = move || {
        if let Some(m) = trigger.peek().clone() {
            spawn(async move {
                let _ = m.set_focus(true).await;
            });
        }
    };

    let pick = {
        let value = value.clone();
        move |v: String| {
            // A copy, so the closure stays `Fn` (rows and keys share it).
            let mut open = open;
            open.set(None);
            if v != value {
                on_change.call(v);
            }
            refocus();
        }
    };

    let trigger_class = match &class {
        Some(c) if !c.is_empty() => format!("dd-trigger {c}"),
        _ => "dd-trigger".to_string(),
    };
    let trigger_class = if open.read().is_some() {
        format!("{trigger_class} open")
    } else {
        trigger_class
    };
    let is_open = open.read().is_some();
    let list_style = open
        .read()
        .as_ref()
        .map(Placement::style)
        .unwrap_or_default();
    let hl = *highlight.read();
    // Nothing to pick (e.g. every contributor already added): the trigger
    // shows its placeholder and stays shut, like a select with only a
    // disabled placeholder option, rather than opening an empty box.
    let pickable = items.iter().any(|i| i.as_opt().is_some());

    rsx! {
        div { class: "dd",
            button {
                r#type: "button",
                id: "{dom_id}",
                class: "{trigger_class}",
                title: title.clone(),
                "aria-label": aria_label.clone(),
                "aria-haspopup": "listbox",
                "aria-expanded": if is_open { "true" } else { "false" },
                disabled: !pickable,
                onmounted: move |e: MountedEvent| trigger.set(Some(e.data())),
                onclick: {
                    let open_list = open_list.clone();
                    // Bubbles like a native select's click (callers inside a
                    // `summary` rely on it to cancel the toggle).
                    move |_: MouseEvent| {
                        if open.peek().is_none() {
                            open_list();
                        }
                    }
                },
                onkeydown: {
                    let open_list = open_list.clone();
                    move |e: KeyboardEvent| {
                        if matches!(e.key(), Key::ArrowDown | Key::ArrowUp) && open.peek().is_none() {
                            e.prevent_default();
                            open_list();
                        }
                    }
                },
                span { class: "dd-label", "{shown}" }
                span { class: "dd-chevron", IconChevron {} }
            }
            if is_open {
                div {
                    class: "dd-backdrop",
                    onclick: move |e: MouseEvent| {
                        e.stop_propagation();
                        e.prevent_default();
                        open.set(None);
                    },
                }
                div {
                    class: "dd-list",
                    id: "{dom_id}-list",
                    role: "listbox",
                    tabindex: "-1",
                    style: "{list_style}",
                    onmounted: move |e: MountedEvent| async move {
                        let _ = e.data().set_focus(true).await;
                    },
                    onfocusout: move |_| open.set(None),
                    // Clicks in the list belong to it alone, as in a native
                    // popup. `prevent_default` too: the list can sit inside a
                    // `summary`, whose default action would fold its `details`.
                    onclick: move |e: MouseEvent| {
                        e.stop_propagation();
                        e.prevent_default();
                    },
                    onkeydown: {
                        let items = items.clone();
                        let pick = pick.clone();
                        move |e: KeyboardEvent| {
                            e.stop_propagation();
                            let mods = e.modifiers();
                            let cur = *highlight.peek();
                            let mut move_to = |i: Option<usize>| {
                                if i.is_some() {
                                    highlight.set(i);
                                }
                            };
                            match e.key() {
                                Key::ArrowDown => {
                                    e.prevent_default();
                                    move_to(step(&items, cur, 1));
                                }
                                Key::ArrowUp => {
                                    e.prevent_default();
                                    move_to(step(&items, cur, -1));
                                }
                                Key::Home | Key::PageUp => {
                                    e.prevent_default();
                                    move_to(step(&items, None, 1));
                                }
                                Key::End | Key::PageDown => {
                                    e.prevent_default();
                                    move_to(step(&items, None, -1));
                                }
                                Key::Enter => {
                                    // ⌘/Ctrl+↩ is the form's submit shortcut:
                                    // let it through to the document listener.
                                    if mods.meta() || mods.ctrl() {
                                        return;
                                    }
                                    e.prevent_default();
                                    pick_highlighted(&items, cur, &pick, &mut open, refocus);
                                }
                                Key::Escape => {
                                    e.prevent_default();
                                    open.set(None);
                                    refocus();
                                }
                                Key::Tab => open.set(None),
                                Key::Character(c)
                                    if !mods.meta() && !mods.ctrl() && !mods.alt() =>
                                {
                                    e.prevent_default();
                                    let (mut buf, at) = typed.peek().clone();
                                    if at.elapsed() > TYPEAHEAD_RESET {
                                        buf.clear();
                                    }
                                    // Space picks, unless it continues a search
                                    // ("pull re…").
                                    if c == " " && buf.is_empty() {
                                        pick_highlighted(&items, cur, &pick, &mut open, refocus);
                                        return;
                                    }
                                    buf.push_str(&c);
                                    move_to(typeahead(&items, cur, &buf));
                                    typed.set((buf, Instant::now()));
                                }
                                _ => {}
                            }
                        }
                    },
                    for (i, item) in items.iter().enumerate() {
                        match item {
                            DropdownItem::Group(label) => rsx! {
                                div { key: "g{i}", class: "dd-group", role: "presentation", "{label}" }
                            },
                            DropdownItem::Opt { value: v, label } => {
                                let selected = *v == value;
                                let mut cls = String::from("dd-option");
                                if hl == Some(i) {
                                    cls.push_str(" hl");
                                }
                                if selected {
                                    cls.push_str(" selected");
                                }
                                let pick = pick.clone();
                                let v = v.clone();
                                rsx! {
                                    div {
                                        key: "o{i}",
                                        id: "{dom_id}-opt-{i}",
                                        class: "{cls}",
                                        role: "option",
                                        "aria-selected": if selected { "true" } else { "false" },
                                        title: "{label}",
                                        onmousemove: move |e: MouseEvent| {
                                            let c = e.client_coordinates();
                                            let at = Some((c.x, c.y));
                                            // The first event only records where the
                                            // pointer is: it may be a synthetic one.
                                            let moved = pointer.peek().is_some_and(|p| Some(p) != at);
                                            pointer.set(at);
                                            if moved && *highlight.peek() != Some(i) {
                                                highlight.set(Some(i));
                                            }
                                        },
                                        onclick: move |_| pick(v.clone()),
                                        "{label}"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Enter/Space: pick the highlighted option, or just close when nothing is.
fn pick_highlighted(
    items: &[DropdownItem],
    cur: Option<usize>,
    pick: &impl Fn(String),
    open: &mut Signal<Option<Placement>>,
    refocus: impl Fn(),
) {
    match cur
        .and_then(|i| items.get(i))
        .and_then(DropdownItem::as_opt)
    {
        Some((v, _)) => pick(v.to_string()),
        None => {
            open.set(None);
            refocus();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<DropdownItem> {
        vec![
            DropdownItem::opt("", "Pick…"),
            DropdownItem::group("Pull requests"),
            DropdownItem::opt("pr:1", "Pull one"),
            DropdownItem::opt("pr:2", "Push two"),
            DropdownItem::group("Branches"),
            DropdownItem::opt("main", "main"),
            DropdownItem::opt("misc", "misc"),
        ]
    }

    #[test]
    fn step_skips_groups_and_clamps() {
        let it = items();
        assert_eq!(step(&it, Some(0), 1), Some(2));
        assert_eq!(step(&it, Some(2), -1), Some(0));
        assert_eq!(step(&it, Some(3), 1), Some(5));
        assert_eq!(step(&it, Some(5), -1), Some(3));
        assert_eq!(step(&it, Some(6), 1), Some(6));
        assert_eq!(step(&it, Some(0), -1), Some(0));
        // From nothing: first / last option.
        assert_eq!(step(&it, None, 1), Some(0));
        assert_eq!(step(&it, None, -1), Some(6));
        // From a header: the neighbouring options.
        assert_eq!(step(&it, Some(1), 1), Some(2));
        assert_eq!(step(&it, Some(4), -1), Some(3));
        assert_eq!(step(&[DropdownItem::group("x")], None, 1), None);
    }

    #[test]
    fn typeahead_matches_prefixes_and_cycles_letters() {
        let it = items();
        assert_eq!(typeahead(&it, Some(0), "pu"), Some(2));
        assert_eq!(typeahead(&it, Some(2), "pus"), Some(3));
        assert_eq!(typeahead(&it, Some(2), "PULL"), Some(2));
        // A single letter moves past the highlight and wraps.
        assert_eq!(typeahead(&it, Some(5), "m"), Some(6));
        assert_eq!(typeahead(&it, Some(6), "m"), Some(5));
        // Repeating it keeps cycling.
        assert_eq!(typeahead(&it, Some(5), "mm"), Some(6));
        assert_eq!(typeahead(&it, Some(0), "zzz"), None);
        // Group headers never match.
        assert_eq!(typeahead(&it, None, "branches"), None);
    }

    #[test]
    fn label_falls_back_to_nothing_for_unknown_values() {
        let it = items();
        assert_eq!(label_for(&it, "pr:2"), Some("Push two"));
        assert_eq!(label_for(&it, "gone"), None);
        assert_eq!(label_for(&it, "Branches"), None);
    }

    #[test]
    fn placement_flips_up_and_anchors_right() {
        // Plenty of room below, left half: below, left-anchored.
        let p = place([10.0, 100.0, 210.0, 130.0], 1000.0, 800.0);
        assert_eq!(p.top, Some(134.0));
        assert_eq!(p.left, Some(10.0));
        assert_eq!(p.max_height, LIST_MAX_HEIGHT);
        assert_eq!(p.min_width, 200.0);
        assert_eq!(p.max_width, 1000.0 - 10.0 - EDGE_MARGIN);
        // Near the bottom-right: above, right-anchored.
        let p = place([800.0, 740.0, 900.0, 770.0], 1000.0, 800.0);
        assert_eq!(p.top, None);
        assert_eq!(p.bottom, Some(64.0));
        assert_eq!(p.right, Some(100.0));
        assert_eq!(p.left, None);
        // Right-anchored: grows leftwards up to the window's left edge.
        assert_eq!(p.max_width, 900.0 - EDGE_MARGIN);
    }
}

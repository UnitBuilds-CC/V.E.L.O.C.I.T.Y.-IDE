//! Native DOM API bridge.
//!
//! Rather than execute JavaScript to manipulate the DOM, the common DOM
//! surface (`getElementById`, `querySelector`, `setAttribute`, `getAttribute`,
//! `textContent`, ...) is modeled directly in Rust. This is faster, has no
//! interpreter overhead, and keeps the agent's model of the page authoritative
//! - in line with the "prefer Rust over JS" philosophy. The JS VM delegates
//! DOM-shaped expressions here before falling back to the expression evaluator.

use crate::dom::DomTree;
use crate::js::vm::JsValue;
use crate::parser::html::NodeType;
use std::collections::HashMap;

/// Split a script body into top-level statements on `;` that sit outside
/// strings, comments and brackets. Boundaries inside `(...)`/`[`/`{` stay
/// joined: `for (var i = 0; i < n; i++)` is one statement, not three, and the
/// body of an `if` belongs to its header.
///
/// Returns an empty vector when there is nothing to gain (a single statement)
/// or when the body is big enough that per-statement interpretation would cost
/// more than it finds.
pub fn split_top_level(src: &str) -> Vec<String> {
    const MAX_FRAGMENTS: usize = 400;
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut depth: i32 = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' || c == '\'' || c == '`' {
            let quote = c;
            cur.push(c);
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    cur.push(chars[i]);
                    cur.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                cur.push(chars[i]);
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                cur.push(chars[i]);
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            while i < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                cur.push(chars[i]);
                i += 1;
            }
            if i < chars.len() {
                cur.push('*');
                cur.push('/');
                i += 2;
            }
            continue;
        }
        match c {
            '(' | '[' | '{' => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' | '}' => {
                depth -= 1;
                cur.push(c);
            }
            ';' if depth <= 0 => {
                flush_fragment(&mut out, &mut cur);
            }
            _ => cur.push(c),
        }
        i += 1;
        if out.len() >= MAX_FRAGMENTS {
            return Vec::new();
        }
    }
    flush_fragment(&mut out, &mut cur);
    if out.len() < 2 {
        return Vec::new();
    }
    out
}

fn flush_fragment(out: &mut Vec<String>, cur: &mut String) {
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
    cur.clear();
}

/// Split `lhs = rhs` on the first top-level assignment `=`, ignoring
/// `==`, `===`, `!=`, `<=`, `>=` and anything nested in brackets or a literal.
pub fn split_assignment(stmt: &str) -> Option<(&str, &str)> {
    let bytes: Vec<char> = stmt.chars().collect();
    let mut depth: i32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == '"' || c == '\'' || c == '`' {
            let quote = c;
            i += 1;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            i += 1;
            continue;
        }
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            '=' if depth == 0 => {
                let prev = if i > 0 { bytes[i - 1] } else { ' ' };
                let next = bytes.get(i + 1).copied().unwrap_or(' ');
                if prev != '=' && prev != '!' && prev != '<' && prev != '>' && next != '=' {
                    return Some((&stmt[..i], &stmt[i + 1..]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// A setter's right-hand side is only modelled when it is a literal.
///
/// `textContent = name` must not write the word `name` into the document: that
/// reads as a successful render while showing the wrong thing. Unresolved
/// shapes stay unhandled so the caller can bind them or fall through.
fn literal_value(rhs: &str) -> Option<String> {
    let t = rhs.trim().trim_end_matches(';').trim();
    if t.starts_with('\'') || t.starts_with('"') || t.starts_with('`') {
        let inner = t
            .strip_prefix(t.chars().next().unwrap())
            .and_then(|s| s.strip_suffix(t.chars().next().unwrap()))?;
        return Some(inner.to_string());
    }
    if t.parse::<f64>().is_ok() || t == "true" || t == "false" {
        return Some(t.to_string());
    }
    None
}

/// Try to evaluate `expr` as a native DOM operation.
///
/// Returns `None` if the expression is not a recognized DOM access (so the
/// caller can fall through to the JS expression evaluator). Returns
/// `Some(Ok(..))`/`Some(Err(..))` when it *is* a DOM access.
pub fn eval_dom(tree: &mut DomTree, expr: &str) -> Option<Result<JsValue, String>> {
    eval_dom_scoped(tree, expr, &|_| None)
}

/// `resolve` looks up a bare identifier the script already bound, so a handle
/// made earlier (`var card = document.createElement('p')`) can be handed back
/// in (`app.appendChild(card)`, `card.textContent = ...`). Without it a node a
/// script builds lives only in the interpreter's arena, and the document the
/// agent reads never gains it.
pub fn eval_dom_scoped(
    tree: &mut DomTree,
    expr: &str,
    resolve: &dyn Fn(&str) -> Option<JsValue>,
) -> Option<Result<JsValue, String>> {
    let expr = expr.trim();
    // Callers hand over whole statements, terminator included. Every method arm
    // below matches on a closing paren, so `removeAttribute('x');` could never
    // resolve, and a setter kept the `;` inside the assigned text.
    let expr = expr.strip_suffix(';').map(str::trim_end).unwrap_or(expr);

    // document.title — read and written against the tree's <title> element, so
    // the value scripts see is the one the parser found and vice versa.
    if expr == "document.title" {
        return Some(Ok(JsValue::String(read_title(tree))));
    }
    if let Some(val) = expr
        .strip_prefix("document.title=")
        .or_else(|| expr.strip_prefix("document.title ="))
    {
        let value = literal_value(val)?;
        write_title(tree, &value);
        return Some(Ok(JsValue::Undefined));
    }

    // document.createElement('tag')
    if let Some(arg) = expr
        .strip_prefix("document.createElement(")
        .and_then(|s| s.strip_suffix(")"))
    {
        // Only a bare, single-argument call belongs here. A chained expression
        // like `document.createElement('canvas').getContext('2d')` still
        // carries parentheses in `arg` — hand it to the interpreter so the
        // canvas/context models (`canvas.rs`) resolve the whole chain.
        if !arg.contains('(') && !arg.contains(')') {
            let tag = unquote(arg);
            let id = tree.create_element(&tag);
            return Some(Ok(element_handle(id)));
        }
    }

    // document.createTextNode('text')
    if let Some(arg) = expr
        .strip_prefix("document.createTextNode(")
        .and_then(|s| s.strip_suffix(")"))
    {
        let text = unquote(arg);
        let id = tree.create_text_node(&text);
        return Some(Ok(element_handle(id)));
    }

    // document.querySelectorAll('sel')
    if let Some(arg) = expr
        .strip_prefix("document.querySelectorAll(")
        .and_then(|s| s.strip_suffix(")"))
    {
        let sel = unquote(arg);
        let ids = tree.query_selector_all(&sel);
        let arr: Vec<JsValue> = ids.into_iter().map(element_handle).collect();
        return Some(Ok(JsValue::Array(arr)));
    }

    let (node_id, rest) = parse_target(tree, expr)?;
    let rest = rest.trim();

    // Bare target: `document.getElementById('x')` returns an element handle
    // (or null). The handle carries the resolved node id for later use.
    if rest.is_empty() {
        return Some(Ok(match node_id {
            Some(id) => element_handle(id),
            None => JsValue::Null,
        }));
    }

    let Some(id) = node_id else {
        return Some(Ok(JsValue::Null));
    };

    // Method: setAttribute(name, value)
    if let Some(args) = rest
        .strip_prefix(".setAttribute(")
        .and_then(|s| s.strip_suffix(")"))
    {
        if let Some((attr, val)) = args.split_once(',') {
            let attr = unquote(attr);
            let val = unquote(val);
            if let Some(node) = tree.get_node_mut(id) {
                node.attributes.insert(attr.clone(), val.clone());
                return Some(Ok(JsValue::String(format!(
                    "Set attribute '{}'='{}'",
                    attr, val
                ))));
            }
        }
        return Some(Err("setAttribute: invalid arguments".to_string()));
    }

    // Method: getAttribute(name)
    if let Some(arg) = rest
        .strip_prefix(".getAttribute(")
        .and_then(|s| s.strip_suffix(")"))
    {
        let key = unquote(arg);
        return Some(Ok(tree
            .get_node(id)
            .and_then(|n| n.attributes.get(&key))
            .map(|v| JsValue::String(v.clone()))
            .unwrap_or(JsValue::Null)));
    }

    // Method: removeAttribute(name)
    if let Some(arg) = rest
        .strip_prefix(".removeAttribute(")
        .and_then(|s| s.strip_suffix(")"))
    {
        let key = unquote(arg);
        if let Some(node) = tree.get_node_mut(id) {
            node.attributes.remove(&key);
        }
        return Some(Ok(JsValue::Undefined));
    }

    // Method: hasAttribute(name)
    if let Some(arg) = rest
        .strip_prefix(".hasAttribute(")
        .and_then(|s| s.strip_suffix(")"))
    {
        let key = unquote(arg);
        return Some(Ok(JsValue::Boolean(
            tree.get_node(id)
                .map(|n| n.attributes.contains_key(&key))
                .unwrap_or(false),
        )));
    }

    // Method: appendChild(child_handle) — expects __node_id__ in call
    if let Some(arg) = rest
        .strip_prefix(".appendChild(")
        .and_then(|s| s.strip_suffix(")"))
    {
        if let Some(child_id) = resolve_node_arg(arg.trim(), resolve) {
            tree.append_child(id, child_id);
            return Some(Ok(element_handle(child_id)));
        }
    }

    // Method: removeChild(child_handle)
    if let Some(arg) = rest
        .strip_prefix(".removeChild(")
        .and_then(|s| s.strip_suffix(")"))
    {
        if let Some(child_id) = resolve_node_arg(arg.trim(), resolve) {
            tree.remove_child(id, child_id);
            return Some(Ok(element_handle(child_id)));
        }
    }

    // Method: insertAdjacentHTML(position, html)
    if let Some(args) = rest
        .strip_prefix(".insertAdjacentHTML(")
        .and_then(|s| s.strip_suffix(")"))
    {
        if let Some((pos_arg, html_arg)) = args.split_once(',') {
            let position = unquote(pos_arg).to_lowercase();
            let html = literal_value(html_arg)?;
            // `beforebegin`/`afterend` splice into the parent at an offset the
            // bridge has no notion of; leaving them unmodelled is honest, while
            // rendering them at the wrong place would not be.
            if !matches!(position.as_str(), "beforeend" | "afterbegin") {
                return None;
            }
            // Parse into a throwaway holder, then move the real nodes, so the
            // ids the script already holds stay valid.
            let holder = tree.create_element("div");
            tree.set_inner_html(holder, &html);
            let moved: Vec<usize> = tree
                .get_node(holder)
                .map(|n| n.children.clone())
                .unwrap_or_default();
            let existing: Vec<usize> = tree
                .get_node(id)
                .map(|n| n.children.clone())
                .unwrap_or_default();
            for &child in &moved {
                tree.append_child(id, child);
            }
            if position == "afterbegin" {
                if let Some(node) = tree.get_node_mut(id) {
                    let mut ordered = moved.clone();
                    ordered.extend(existing.into_iter().filter(|c| !moved.contains(c)));
                    node.children = ordered;
                }
            }
            return Some(Ok(JsValue::Undefined));
        }
        return Some(Err("insertAdjacentHTML: invalid arguments".to_string()));
    }

    // Method: insertBefore(new, ref)
    if let Some(args) = rest
        .strip_prefix(".insertBefore(")
        .and_then(|s| s.strip_suffix(")"))
    {
        if let Some((new_arg, ref_arg)) = args.split_once(',') {
            if let (Some(new_id), Some(ref_id)) = (
                resolve_node_arg(new_arg.trim(), resolve),
                resolve_node_arg(ref_arg.trim(), resolve),
            ) {
                tree.insert_before(id, new_id, ref_id);
                return Some(Ok(element_handle(new_id)));
            }
        }
    }

    // Method: remove() — self-removal
    if rest == ".remove()" {
        if let Some(parent_id) = tree.get_node(id).and_then(|n| n.parent) {
            tree.remove_child(parent_id, id);
        }
        return Some(Ok(JsValue::Undefined));
    }

    // Method: querySelectorAll('sel') on element
    if let Some(arg) = rest
        .strip_prefix(".querySelectorAll(")
        .and_then(|s| s.strip_suffix(")"))
    {
        let sel = unquote(arg);
        let all = tree.query_selector_all(&sel);
        // Filter to descendants of `id`
        let descendants: Vec<JsValue> = all
            .into_iter()
            .filter(|&nid| is_descendant_of(tree, nid, id))
            .map(element_handle)
            .collect();
        return Some(Ok(JsValue::Array(descendants)));
    }

    // Property: .innerHTML (getter)
    if rest == ".innerHTML" {
        return Some(Ok(JsValue::String(tree.get_inner_html(id))));
    }

    // Property: .children
    if rest == ".children" {
        let children = tree.element_children(id);
        return Some(Ok(JsValue::Array(
            children.into_iter().map(element_handle).collect(),
        )));
    }

    // Property: .childNodes
    if rest == ".childNodes" {
        let children = tree
            .get_node(id)
            .map(|n| n.children.clone())
            .unwrap_or_default();
        return Some(Ok(JsValue::Array(
            children.into_iter().map(element_handle).collect(),
        )));
    }

    // Property: .parentNode / .parentElement
    if rest == ".parentNode" || rest == ".parentElement" {
        return Some(Ok(tree
            .get_node(id)
            .and_then(|n| n.parent)
            .map(element_handle)
            .unwrap_or(JsValue::Null)));
    }

    // Property: .firstChild / .firstElementChild
    if rest == ".firstChild" || rest == ".firstElementChild" {
        return Some(Ok(tree
            .get_node(id)
            .and_then(|n| n.children.first().copied())
            .map(element_handle)
            .unwrap_or(JsValue::Null)));
    }

    // Property: .lastChild / .lastElementChild
    if rest == ".lastChild" || rest == ".lastElementChild" {
        return Some(Ok(tree
            .get_node(id)
            .and_then(|n| n.children.last().copied())
            .map(element_handle)
            .unwrap_or(JsValue::Null)));
    }

    // Property: .nextSibling / .nextElementSibling
    if rest == ".nextSibling" || rest == ".nextElementSibling" {
        return Some(Ok(get_sibling(tree, id, 1)
            .map(element_handle)
            .unwrap_or(JsValue::Null)));
    }

    // Property: .previousSibling / .previousElementSibling
    if rest == ".previousSibling" || rest == ".previousElementSibling" {
        return Some(Ok(get_sibling(tree, id, -1)
            .map(element_handle)
            .unwrap_or(JsValue::Null)));
    }

    // Properties (no parentheses).
    // Property setters: .innerHTML = '...'
    if let Some(val_part) = rest
        .strip_prefix(".innerHTML=")
        .or_else(|| rest.strip_prefix(".innerHTML ="))
    {
        let html = literal_value(val_part)?;
        tree.set_inner_html(id, &html);
        return Some(Ok(JsValue::Undefined));
    }

    // Property setter: .textContent / .innerText = '...'
    if let Some(val_part) = [
        ".textContent=",
        ".textContent =",
        ".innerText=",
        ".innerText =",
    ]
    .iter()
    .find_map(|p| rest.strip_prefix(p))
    {
        let text = literal_value(val_part)?;
        // Clear children and add text node
        if let Some(node) = tree.get_node_mut(id) {
            node.children.clear();
        }
        let text_id = tree.create_text_node(&text);
        tree.append_child(id, text_id);
        return Some(Ok(JsValue::Undefined));
    }

    // IDL property setters: `input.value = 'x'`, `box.checked = true`,
    // `el.hidden = false`. These are what a form-driving script writes, and every
    // one of them used to fall through to the arena - a filled-in form still read
    // to the agent as an empty one.
    for (prop, attr, is_flag) in [
        (".value", "value", false),
        (".href", "href", false),
        (".src", "src", false),
        (".alt", "alt", false),
        (".title", "title", false),
        (".placeholder", "placeholder", false),
        (".id", "id", false),
        (".checked", "checked", true),
        (".disabled", "disabled", true),
        (".hidden", "hidden", true),
        (".required", "required", true),
        (".readOnly", "readonly", true),
    ] {
        let eq = format!("{prop}=");
        let spaced = format!("{prop} =");
        if let Some(val_part) = rest
            .strip_prefix(&eq)
            .or_else(|| rest.strip_prefix(&spaced))
        {
            let raw = literal_value(val_part)?;
            let on = !(raw == "false" || raw == "0" || raw.is_empty());
            if let Some(node) = tree.get_node_mut(id) {
                if is_flag {
                    if on {
                        node.attributes.insert(attr.to_string(), "true".to_string());
                    } else {
                        node.attributes.remove(attr);
                    }
                } else {
                    node.attributes.insert(attr.to_string(), raw);
                }
            }
            return Some(Ok(JsValue::Undefined));
        }
    }

    // Method: append(nodeOrText, ...) — variadic mount at the end, accepting
    // strings as well as element handles the way the real method does.
    if let Some(args) = rest
        .strip_prefix(".append(")
        .and_then(|s| s.strip_suffix(")"))
    {
        let mut mounted: Vec<usize> = Vec::new();
        for arg in args.split(',') {
            let a = arg.trim();
            if let Some(cid) = resolve_node_arg(a, resolve) {
                tree.append_child(id, cid);
                mounted.push(cid);
            } else if let Some(lit) = literal_value(a) {
                let t = tree.create_text_node(&lit);
                tree.append_child(id, t);
                mounted.push(t);
            }
        }
        if mounted.is_empty() {
            return Some(Err("append: nothing to mount".to_string()));
        }
        return Some(Ok(element_handle(mounted[0])));
    }

    // Method: prepend(child) — mount at the front, not the back.
    if let Some(arg) = rest
        .strip_prefix(".prepend(")
        .and_then(|s| s.strip_suffix(")"))
    {
        if let Some(child_id) = resolve_node_arg(arg, resolve) {
            tree.append_child(id, child_id);
            if let Some(node) = tree.get_node_mut(id) {
                if let Some(pos) = node.children.iter().position(|&c| c == child_id) {
                    let moved = node.children.remove(pos);
                    node.children.insert(0, moved);
                }
            }
            return Some(Ok(element_handle(child_id)));
        }
    }

    // Method: replaceChildren(child, ...)
    if let Some(args) = rest
        .strip_prefix(".replaceChildren(")
        .and_then(|s| s.strip_suffix(")"))
    {
        let mut kids: Vec<usize> = Vec::new();
        for arg in args.split(',') {
            if let Some(cid) = resolve_node_arg(arg, resolve) {
                kids.push(cid);
            }
        }
        if kids.is_empty() {
            return Some(Err("replaceChildren: no resolvable children".to_string()));
        }
        for &k in &kids {
            tree.append_child(id, k);
        }
        // The replaced children stay in the arena of the tree but leave the
        // child list, so no readable surface can still reach them.
        if let Some(node) = tree.get_node_mut(id) {
            node.children = kids.clone();
        }
        return Some(Ok(JsValue::Undefined));
    }

    // classList methods: .classList.add('x'), .classList.remove('x'), .classList.toggle('x'), .classList.contains('x')
    if let Some(class_rest) = rest.strip_prefix(".classList.") {
        if let Some(arg) = class_rest
            .strip_prefix("add(")
            .and_then(|s| s.strip_suffix(")"))
        {
            let cls = unquote(arg);
            if let Some(node) = tree.get_node_mut(id) {
                let current = node.attributes.get("class").cloned().unwrap_or_default();
                if !current.split_whitespace().any(|c| c == cls) {
                    let new_class = if current.is_empty() {
                        cls
                    } else {
                        format!("{} {}", current, cls)
                    };
                    node.attributes.insert("class".to_string(), new_class);
                }
            }
            return Some(Ok(JsValue::Undefined));
        }
        if let Some(arg) = class_rest
            .strip_prefix("remove(")
            .and_then(|s| s.strip_suffix(")"))
        {
            let cls = unquote(arg);
            if let Some(node) = tree.get_node_mut(id) {
                let current = node.attributes.get("class").cloned().unwrap_or_default();
                let new_class: String = current
                    .split_whitespace()
                    .filter(|&c| c != cls)
                    .collect::<Vec<_>>()
                    .join(" ");
                node.attributes.insert("class".to_string(), new_class);
            }
            return Some(Ok(JsValue::Undefined));
        }
        if let Some(arg) = class_rest
            .strip_prefix("toggle(")
            .and_then(|s| s.strip_suffix(")"))
        {
            let cls = unquote(arg);
            if let Some(node) = tree.get_node_mut(id) {
                let current = node.attributes.get("class").cloned().unwrap_or_default();
                let has_it = current.split_whitespace().any(|c| c == cls);
                let new_class = if has_it {
                    current
                        .split_whitespace()
                        .filter(|&c| c != cls)
                        .collect::<Vec<_>>()
                        .join(" ")
                } else if current.is_empty() {
                    cls.clone()
                } else {
                    format!("{} {}", current, cls)
                };
                node.attributes.insert("class".to_string(), new_class);
                return Some(Ok(JsValue::Boolean(!has_it)));
            }
            return Some(Ok(JsValue::Boolean(false)));
        }
        if let Some(arg) = class_rest
            .strip_prefix("contains(")
            .and_then(|s| s.strip_suffix(")"))
        {
            let cls = unquote(arg);
            let has_it = tree
                .get_node(id)
                .and_then(|n| n.attributes.get("class"))
                .map(|c| c.split_whitespace().any(|x| x == cls))
                .unwrap_or(false);
            return Some(Ok(JsValue::Boolean(has_it)));
        }
    }

    // replaceChild(new, old)
    if let Some(args) = rest
        .strip_prefix(".replaceChild(")
        .and_then(|s| s.strip_suffix(")"))
    {
        if let Some((new_arg, old_arg)) = args.split_once(',') {
            if let (Some(new_id), Some(old_id)) = (
                resolve_node_arg(new_arg.trim(), resolve),
                resolve_node_arg(old_arg.trim(), resolve),
            ) {
                tree.replace_child(id, new_id, old_id);
                return Some(Ok(element_handle(old_id)));
            }
        }
    }

    match rest {
        ".textContent" | ".innerText" => Some(Ok(JsValue::String(text_content(tree, id)))),
        ".value" => Some(Ok(read_attr(tree, id, "value"))),
        ".id" => Some(Ok(read_attr(tree, id, "id"))),
        ".className" => Some(Ok(read_attr(tree, id, "class"))),
        // Reflection getters: a script that sets `el.hidden = true` (or a test
        // that asks what the page now says) must read back the same answer the
        // document holds, not `undefined` from a model that ignored the write.
        ".checked" => Some(Ok(JsValue::Boolean(has_attr(tree, id, "checked")))),
        ".disabled" => Some(Ok(JsValue::Boolean(has_attr(tree, id, "disabled")))),
        ".hidden" => Some(Ok(JsValue::Boolean(has_attr(tree, id, "hidden")))),
        ".required" => Some(Ok(JsValue::Boolean(has_attr(tree, id, "required")))),
        ".readOnly" => Some(Ok(JsValue::Boolean(has_attr(tree, id, "readonly")))),
        ".tagName" | ".nodeName" => Some(Ok(tree
            .get_node(id)
            .map(|n| JsValue::String(n.tag_name.to_uppercase()))
            .unwrap_or(JsValue::Null))),
        ".nodeType" => Some(Ok(JsValue::Number(1.0))), // ELEMENT_NODE
        ".outerHTML" => {
            let mut html = String::new();
            tree.serialize_node(id, &mut html);
            Some(Ok(JsValue::String(html)))
        }
        _ => None,
    }
}

/// Check if `child_id` is a descendant of `ancestor_id`.
fn is_descendant_of(tree: &DomTree, child_id: usize, ancestor_id: usize) -> bool {
    let mut current = tree.get_node(child_id).and_then(|n| n.parent);
    while let Some(pid) = current {
        if pid == ancestor_id {
            return true;
        }
        current = tree.get_node(pid).and_then(|n| n.parent);
    }
    false
}

/// Get next or previous sibling.
fn get_sibling(tree: &DomTree, node_id: usize, offset: i32) -> Option<usize> {
    let parent_id = tree.get_node(node_id)?.parent?;
    let parent = tree.get_node(parent_id)?;
    let pos = parent.children.iter().position(|&c| c == node_id)? as i32;
    let target = pos + offset;
    if target >= 0 && (target as usize) < parent.children.len() {
        Some(parent.children[target as usize])
    } else {
        None
    }
}

/// A node argument is either a numeric id or a binding the script made.
fn resolve_node_arg(s: &str, resolve: &dyn Fn(&str) -> Option<JsValue>) -> Option<usize> {
    if let Ok(id) = s.trim().parse::<usize>() {
        return Some(id);
    }
    match resolve(s.trim())? {
        JsValue::Object(fields) => match fields.get("__node_id__") {
            Some(JsValue::Number(n)) => Some(*n as usize),
            _ => None,
        },
        JsValue::Number(n) => Some(n as usize),
        _ => None,
    }
}

/// Resolve the leading `document.getElementById(..)` / `document.querySelector(..)`
/// call in `expr`, returning the matched node id (if any) and the remainder of
/// the expression after the call (e.g. `.textContent`).
fn parse_target<'a>(tree: &DomTree, expr: &'a str) -> Option<(Option<usize>, &'a str)> {
    // A handle the bridge resolved earlier, written `__node(12).textContent`.
    // Script variables are bound in the VM, so it substitutes the id here and
    // the tree stays the only place a node can live.
    if let Some(rest) = expr.strip_prefix("__node(") {
        let close = rest.find(')')?;
        let id = rest[..close].trim().parse::<usize>().ok();
        return Some((id, &rest[close + 1..]));
    }
    for method in ["getElementById", "querySelector"] {
        let prefix = format!("document.{}(", method);
        if let Some(rel) = expr.strip_prefix(&prefix) {
            let close = rel.find(')')?;
            let arg = unquote(&rel[..close]);
            let node_id = if method == "getElementById" {
                find_by_id(tree, &arg)
            } else {
                resolve_selector(tree, &arg)
            };
            return Some((node_id, &rel[close + 1..]));
        }
    }
    // The document's own structural nodes. A SPA mount is usually
    // `document.body.innerHTML = ...` or an appendChild on `#root`; without these
    // targets the statement leaves the Rust DOM model entirely and its effect
    // disappears from page_text, the AOM and layout.
    for (prefix, tag) in [
        ("document.body", "body"),
        ("document.head", "head"),
        ("document.documentElement", "html"),
    ] {
        if let Some(rel) = expr.strip_prefix(prefix) {
            if !(rel.is_empty() || rel.starts_with(['.', '=', ' '])) {
                continue;
            }
            let node_id = tree
                .nodes
                .iter()
                .find(|n| n.node_type == NodeType::Element && n.tag_name == tag)
                .map(|n| n.id);
            return Some((node_id, rel));
        }
    }
    None
}

/// The document's `<title>` element, if the tree carries one.
fn title_node(tree: &DomTree) -> Option<usize> {
    tree.nodes
        .iter()
        .find(|n| n.node_type == NodeType::Element && n.tag_name == "title")
        .map(|n| n.id)
}

fn read_title(tree: &DomTree) -> String {
    title_node(tree)
        .map(|id| text_content(tree, id))
        .unwrap_or_default()
}

/// Replace the document title, synthesizing `<title>` (and anchoring it under
/// `<head>`) when the markup never had one.
fn write_title(tree: &mut DomTree, value: &str) {
    if let Some(id) = title_node(tree) {
        if let Some(node) = tree.get_node_mut(id) {
            node.children.clear();
        }
        let text = tree.create_text_node(value);
        tree.append_child(id, text);
        return;
    }
    let title = tree.create_element("title");
    let text = tree.create_text_node(value);
    tree.append_child(title, text);
    let parent = head_node(tree).or_else(|| tree.nodes.first().map(|n| n.id));
    if let Some(parent) = parent {
        tree.append_child(parent, title);
    }
}

fn head_node(tree: &DomTree) -> Option<usize> {
    tree.nodes
        .iter()
        .find(|n| n.node_type == NodeType::Element && n.tag_name == "head")
        .map(|n| n.id)
}

fn find_by_id(tree: &DomTree, id: &str) -> Option<usize> {
    tree.nodes
        .iter()
        .find(|n| {
            n.node_type == NodeType::Element
                && n.attributes.get("id").map(|s| s.as_str()) == Some(id)
        })
        .map(|n| n.id)
}

/// Minimal selector support: `#id`, `.class`, or a bare tag name.
fn resolve_selector(tree: &DomTree, sel: &str) -> Option<usize> {
    let sel = sel.trim();
    if let Some(id) = sel.strip_prefix('#') {
        return find_by_id(tree, id);
    }
    if let Some(class) = sel.strip_prefix('.') {
        return tree
            .nodes
            .iter()
            .find(|n| {
                n.node_type == NodeType::Element
                    && n.attributes
                        .get("class")
                        .map(|c| c.split_whitespace().any(|x| x == class))
                        .unwrap_or(false)
            })
            .map(|n| n.id);
    }
    tree.nodes
        .iter()
        .find(|n| n.node_type == NodeType::Element && n.tag_name == sel)
        .map(|n| n.id)
}

/// Concatenated text of a node and all its descendants (like DOM textContent).
fn text_content(tree: &DomTree, id: usize) -> String {
    let mut out = String::new();
    collect_text(tree, id, &mut out);
    out
}

fn collect_text(tree: &DomTree, id: usize, out: &mut String) {
    if let Some(node) = tree.get_node(id) {
        if node.node_type == NodeType::Text {
            out.push_str(&node.text_content);
        }
        for &child in &node.children {
            collect_text(tree, child, out);
        }
    }
}

fn read_attr(tree: &DomTree, id: usize, key: &str) -> JsValue {
    tree.get_node(id)
        .and_then(|n| n.attributes.get(key))
        .map(|v| JsValue::String(v.clone()))
        .unwrap_or(JsValue::String(String::new()))
}

fn has_attr(tree: &DomTree, id: usize, key: &str) -> bool {
    tree.get_node(id)
        .map(|n| n.attributes.contains_key(key))
        .unwrap_or(false)
}

fn element_handle(id: usize) -> JsValue {
    let mut obj = HashMap::new();
    obj.insert("__node_id__".to_string(), JsValue::Number(id as f64));
    JsValue::Object(obj)
}

fn unquote(s: &str) -> String {
    s.trim().trim_matches('"').trim_matches('\'').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::html::HtmlParser;

    fn tree(html: &str) -> DomTree {
        DomTree::new(HtmlParser::parse_html5(html))
    }

    fn eval(t: &mut DomTree, s: &str) -> JsValue {
        eval_dom(t, s)
            .unwrap_or_else(|| panic!("not handled by the DOM bridge: {s}"))
            .unwrap_or_else(|e| panic!("DOM error for {s}: {e}"))
    }

    #[test]
    fn top_level_splitting_keeps_bracketed_semicolons_whole() {
        let parts = split_top_level("var n = 0; el.textContent = 'x'; document.title = 'T';");
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert_eq!(parts[0], "var n = 0");
        assert_eq!(parts[1], "el.textContent = 'x'");
        assert_eq!(parts[2], "document.title = 'T'");

        // The semicolons in a `for` header and in its body belong to the loop.
        // Splitting them would execute a half statement, which is worse than
        // not modelling the loop at all.
        let loop_only = split_top_level("for (var i = 0; i < 3; i++) { tick(i); }");
        assert!(loop_only.is_empty(), "loop split into {loop_only:?}");
    }

    #[test]
    fn splitting_ignores_semicolons_inside_strings_and_comments() {
        let parts = split_top_level("var a = 'x;y'; var b = /* ; */ 2;");
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert_eq!(parts[0], "var a = 'x;y'");
    }

    #[test]
    fn a_single_statement_body_is_not_split() {
        // Returning nothing means the caller keeps its one-shot path rather than
        // paying for a loop that can only run once.
        assert!(split_top_level("var a = 1;").is_empty());
    }

    #[test]
    fn an_unresolved_identifier_is_never_written_as_its_own_name() {
        let mut t = tree("<div id=\"app\">old</div>");
        assert!(
            eval_dom(
                &mut t,
                "document.getElementById('app').textContent = payload"
            )
            .is_none(),
            "a bare identifier must not be modelled as a literal"
        );
        let got = eval_dom(&mut t, "document.getElementById('app').textContent")
            .unwrap()
            .unwrap();
        assert!(
            matches!(&got, JsValue::String(s) if s == "old"),
            "the variable name landed in the document: {got:?}"
        );
    }

    #[test]
    fn a_script_body_splits_and_only_a_bound_write_reaches_the_tree() {
        let mut t = tree("<div id=\"app\"></div>");
        let parts = split_top_level(
            "var name = 'Rust Engineer'; document.getElementById('app').textContent = name;",
        );
        assert_eq!(parts.len(), 2, "{parts:?}");
        // The binding belongs to the interpreter; the DOM model has no scope.
        assert!(eval_dom(&mut t, &parts[0]).is_none());
        // Unresolved, the write must not land at all rather than land wrong.
        assert!(eval_dom(&mut t, &parts[1]).is_none());
        // Resolved by the caller into the script's own value, it does.
        assert!(eval_dom(
            &mut t,
            "document.getElementById('app').textContent = 'Rust Engineer'",
        )
        .is_some());
        let got = eval_dom(&mut t, "document.getElementById('app').textContent")
            .unwrap()
            .unwrap();
        assert!(
            matches!(&got, JsValue::String(s) if s == "Rust Engineer"),
            "the tree never got the script's value: {got:?}"
        );
    }

    #[test]
    fn document_title_reads_the_parsed_head() {
        let mut t = tree("<html><head><title>AnyIP Careers</title></head><body></body></html>");
        assert!(
            matches!(&eval(&mut t, "document.title"), JsValue::String(s) if s == "AnyIP Careers")
        );
    }

    #[test]
    fn document_title_writes_back_into_the_head() {
        let mut t = tree("<html><head><title>Old</title></head><body></body></html>");
        eval(&mut t, "document.title = 'Renamed';");
        assert!(matches!(&eval(&mut t, "document.title"), JsValue::String(s) if s == "Renamed"));
    }

    #[test]
    fn a_title_the_markup_never_had_is_synthesized_on_write() {
        let mut t = tree("<html><body><p>Hi</p></body></html>");
        assert!(matches!(&eval(&mut t, "document.title"), JsValue::String(s) if s.is_empty()));
        eval(&mut t, "document.title = 'Added by script'");
        assert!(
            matches!(&eval(&mut t, "document.title"), JsValue::String(s) if s == "Added by script")
        );
    }

    #[test]
    fn a_statement_terminator_never_leaks_into_assigned_text() {
        let mut t = tree("<div id=\"app\"></div>");
        eval(
            &mut t,
            "document.getElementById('app').textContent = 'Rendered by script';",
        );
        let got = eval(&mut t, "document.getElementById('app').textContent");
        assert!(
            matches!(&got, JsValue::String(s) if s == "Rendered by script"),
            "trailing semicolon survived: {got:?}"
        );
    }

    #[test]
    fn a_method_call_with_a_terminator_still_resolves_natively() {
        let mut t = tree("<button id=\"go\">Go</button>");
        eval(
            &mut t,
            "document.getElementById('go').setAttribute('disabled', 'true');",
        );
        let got = eval(
            &mut t,
            "document.getElementById('go').getAttribute('disabled')",
        );
        assert!(
            matches!(&got, JsValue::String(s) if s == "true"),
            "the `;` pushed this past the DOM bridge: {got:?}"
        );
    }

    #[test]
    fn writing_through_document_body_lands_in_the_tree() {
        let mut t = tree("<html><body></body></html>");
        eval(
            &mut t,
            "document.body.innerHTML = '<p>Mounted by script</p>'",
        );
        assert!(
            t.nodes.iter().any(|n| n.tag_name == "p"),
            "body.innerHTML never reached the tree"
        );
    }

    #[test]
    fn a_document_prefix_that_is_not_a_target_stays_unhandled() {
        // `document.bodyStyle` must not be mistaken for `document.body`, or a
        // plain global read resolves to a node the script never named.
        let mut t = tree("<html><body></body></html>");
        assert!(eval_dom(&mut t, "document.bodyStyle.color").is_none());
    }

    #[test]
    fn reads_text_content_by_id() {
        let mut t = tree("<div id=\"greeting\">Hello<b>world</b></div>");
        let res = eval_dom(&mut t, "document.getElementById('greeting').textContent").unwrap();
        assert_eq!(res.unwrap(), JsValue::String("Helloworld".to_string()));
    }

    #[test]
    fn set_and_get_attribute() {
        let mut t = tree("<input id=\"n\">");
        eval_dom(
            &mut t,
            "document.getElementById('n').setAttribute('value','42')",
        )
        .unwrap()
        .unwrap();
        let got = eval_dom(&mut t, "document.getElementById('n').getAttribute('value')")
            .unwrap()
            .unwrap();
        assert_eq!(got, JsValue::String("42".to_string()));
    }

    #[test]
    fn query_selector_by_class_and_tag() {
        let mut t = tree("<p class=\"lead\">Intro</p>");
        let by_class = eval_dom(&mut t, "document.querySelector('.lead').textContent")
            .unwrap()
            .unwrap();
        assert_eq!(by_class, JsValue::String("Intro".to_string()));
        let by_tag = eval_dom(&mut t, "document.querySelector('p').tagName")
            .unwrap()
            .unwrap();
        assert_eq!(by_tag, JsValue::String("P".to_string()));
    }

    #[test]
    fn missing_element_is_null() {
        let mut t = tree("<div></div>");
        let res = eval_dom(&mut t, "document.getElementById('nope').textContent")
            .unwrap()
            .unwrap();
        assert_eq!(res, JsValue::Null);
    }

    #[test]
    fn non_dom_expression_returns_none() {
        let mut t = tree("<div></div>");
        assert!(eval_dom(&mut t, "1 + 2").is_none());
    }

    #[test]
    fn create_element_returns_handle() {
        let mut t = tree("<div></div>");
        let res = eval_dom(&mut t, "document.createElement('span')")
            .unwrap()
            .unwrap();
        match res {
            JsValue::Object(ref obj) => {
                assert!(obj.contains_key("__node_id__"));
            }
            _ => panic!("expected object handle"),
        }
    }

    #[test]
    fn classlist_add_remove_toggle_contains() {
        let mut t = tree("<div id=\"el\" class=\"foo\"></div>");
        // add
        eval_dom(&mut t, "document.getElementById('el').classList.add('bar')")
            .unwrap()
            .unwrap();
        // contains
        let has = eval_dom(
            &mut t,
            "document.getElementById('el').classList.contains('bar')",
        )
        .unwrap()
        .unwrap();
        assert_eq!(has, JsValue::Boolean(true));
        // toggle (remove)
        let toggled = eval_dom(
            &mut t,
            "document.getElementById('el').classList.toggle('bar')",
        )
        .unwrap()
        .unwrap();
        assert_eq!(toggled, JsValue::Boolean(false));
        // contains after toggle-off
        let has2 = eval_dom(
            &mut t,
            "document.getElementById('el').classList.contains('bar')",
        )
        .unwrap()
        .unwrap();
        assert_eq!(has2, JsValue::Boolean(false));
        // remove foo
        eval_dom(
            &mut t,
            "document.getElementById('el').classList.remove('foo')",
        )
        .unwrap()
        .unwrap();
        let has3 = eval_dom(
            &mut t,
            "document.getElementById('el').classList.contains('foo')",
        )
        .unwrap()
        .unwrap();
        assert_eq!(has3, JsValue::Boolean(false));
    }

    #[test]
    fn has_and_remove_attribute() {
        let mut t = tree("<div id=\"x\" data-val=\"123\"></div>");
        let has = eval_dom(
            &mut t,
            "document.getElementById('x').hasAttribute('data-val')",
        )
        .unwrap()
        .unwrap();
        assert_eq!(has, JsValue::Boolean(true));
        eval_dom(
            &mut t,
            "document.getElementById('x').removeAttribute('data-val')",
        )
        .unwrap()
        .unwrap();
        let has2 = eval_dom(
            &mut t,
            "document.getElementById('x').hasAttribute('data-val')",
        )
        .unwrap()
        .unwrap();
        assert_eq!(has2, JsValue::Boolean(false));
    }

    #[test]
    fn innerhtml_getter_and_setter() {
        let mut t = tree("<div id=\"box\"><span>old</span></div>");
        let html = eval_dom(&mut t, "document.getElementById('box').innerHTML")
            .unwrap()
            .unwrap();
        assert!(matches!(html, JsValue::String(ref s) if s.contains("old")));
        eval_dom(
            &mut t,
            "document.getElementById('box').innerHTML='<b>new</b>'",
        )
        .unwrap()
        .unwrap();
        let html2 = eval_dom(&mut t, "document.getElementById('box').innerHTML")
            .unwrap()
            .unwrap();
        assert!(matches!(html2, JsValue::String(ref s) if s.contains("new")));
    }

    #[test]
    fn parent_and_children_properties() {
        let mut t = tree("<div id=\"parent\"><p id=\"child\">text</p></div>");
        let parent = eval_dom(&mut t, "document.getElementById('child').parentNode")
            .unwrap()
            .unwrap();
        assert!(matches!(parent, JsValue::Object(_)));
        let children = eval_dom(&mut t, "document.getElementById('parent').children")
            .unwrap()
            .unwrap();
        assert!(matches!(children, JsValue::Array(ref arr) if !arr.is_empty()));
    }

    #[test]
    fn tagname_and_classname_properties() {
        let mut t = tree("<div id=\"el\" class=\"active\"></div>");
        let tag = eval_dom(&mut t, "document.getElementById('el').tagName")
            .unwrap()
            .unwrap();
        assert_eq!(tag, JsValue::String("DIV".to_string()));
        let cls = eval_dom(&mut t, "document.getElementById('el').className")
            .unwrap()
            .unwrap();
        assert_eq!(cls, JsValue::String("active".to_string()));
    }
}

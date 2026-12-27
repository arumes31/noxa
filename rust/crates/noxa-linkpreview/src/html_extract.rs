//! Safe HTML metadata extraction, JSON-LD structured-data traversal, and X
//! oEmbed fragment plain-text extraction.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tokenizer::{
    BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use html5ever::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::{Attribute, ExpandedName, QualName, parse_document};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::providers::VideoPortalPreview;
use crate::url_guard::limit_preview_text;

const MAX_HTML_TOKEN_BUF: usize = 64 * 1024;
const MAX_JSON_LD_BYTES: usize = 32 * 1024;
const MAX_STRUCTURED_DATA_DEPTH: usize = 8;

/// Extracts OpenGraph, standard `<title>`/`<meta>`, and `application/ld+json`
/// metadata from bounded HTML bytes using the current UTC clock.
pub fn public_page_preview(html: &[u8]) -> VideoPortalPreview {
    public_page_preview_at(html, OffsetDateTime::now_utc())
}

/// Same as [`public_page_preview`], with an explicit clock for deterministic
/// broadcast live-state evaluation.
pub fn public_page_preview_at(html: &[u8], now: OffsetDateTime) -> VideoPortalPreview {
    let text = String::from_utf8_lossy(html);
    let sink = PageMetaSink {
        result: RefCell::new(VideoPortalPreview::default()),
        now,
        in_head: Cell::new(true),
        capture: RefCell::new(CaptureMode::None),
        aborted: Cell::new(false),
    };
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let buffer = BufferQueue::default();
    buffer.push_back(StrTendril::from(text.as_ref()));
    let _ = tokenizer.feed(&buffer);
    tokenizer.end();
    tokenizer.sink.result.into_inner()
}

#[derive(Default)]
enum CaptureMode {
    #[default]
    None,
    Title(String),
    JsonLd(String),
    SkipRaw(usize),
}

struct PageMetaSink {
    result: RefCell<VideoPortalPreview>,
    now: OffsetDateTime,
    in_head: Cell<bool>,
    capture: RefCell<CaptureMode>,
    aborted: Cell<bool>,
}

impl PageMetaSink {
    fn flush_capture(&self) {
        let mode = std::mem::take(&mut *self.capture.borrow_mut());
        match mode {
            CaptureMode::Title(text) => {
                if !text.is_empty() {
                    let mut result = self.result.borrow_mut();
                    if result.title.is_empty() {
                        result.title = text;
                    }
                }
            }
            CaptureMode::JsonLd(text) => {
                if text.len() <= MAX_JSON_LD_BYTES
                    && let Ok(val) = serde_json::from_str::<Value>(&text)
                {
                    let mut result = self.result.borrow_mut();
                    apply_portal_structured_data(&mut result, &val, self.now, 0);
                }
            }
            CaptureMode::None | CaptureMode::SkipRaw(_) => {}
        }
    }
}

impl TokenSink for PageMetaSink {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        if self.aborted.get() {
            return TokenSinkResult::Continue;
        }
        match token {
            Token::CharacterTokens(s) => {
                let mut mode = self.capture.borrow_mut();
                match &mut *mode {
                    CaptureMode::Title(buf) | CaptureMode::JsonLd(buf) => {
                        if buf.len().saturating_add(s.len()) > MAX_HTML_TOKEN_BUF {
                            self.aborted.set(true);
                            *mode = CaptureMode::None;
                        } else {
                            buf.push_str(&s);
                        }
                    }
                    CaptureMode::SkipRaw(len) => {
                        *len = len.saturating_add(s.len());
                        if *len > MAX_HTML_TOKEN_BUF {
                            self.aborted.set(true);
                            *mode = CaptureMode::None;
                        }
                    }
                    CaptureMode::None => {}
                }
                TokenSinkResult::Continue
            }
            Token::NullCharacterToken => {
                let mut mode = self.capture.borrow_mut();
                match &mut *mode {
                    CaptureMode::Title(buf) | CaptureMode::JsonLd(buf) => {
                        if buf.len().saturating_add(1) > MAX_HTML_TOKEN_BUF {
                            self.aborted.set(true);
                            *mode = CaptureMode::None;
                        } else {
                            buf.push('\0');
                        }
                    }
                    CaptureMode::SkipRaw(len) => {
                        *len = len.saturating_add(1);
                        if *len > MAX_HTML_TOKEN_BUF {
                            self.aborted.set(true);
                            *mode = CaptureMode::None;
                        }
                    }
                    CaptureMode::None => {}
                }
                TokenSinkResult::Continue
            }
            Token::TagToken(tag) => {
                self.flush_capture();
                let name = tag.name.as_ref();
                if tag.kind == TagKind::EndTag {
                    if name == "head" {
                        self.in_head.set(false);
                    }
                    return TokenSinkResult::Continue;
                }

                // Start tag (or self-closing start tag).
                if name == "title" {
                    if self.in_head.get() && self.result.borrow().title.is_empty() {
                        *self.capture.borrow_mut() = CaptureMode::Title(String::new());
                    } else {
                        *self.capture.borrow_mut() = CaptureMode::SkipRaw(0);
                    }
                    return TokenSinkResult::RawData(html5ever::tokenizer::states::Rcdata);
                }

                if name == "script" {
                    let is_json_ld = tag.attrs.iter().any(|a| {
                        &*a.name.local == "type"
                            && a.value.eq_ignore_ascii_case("application/ld+json")
                    });
                    if is_json_ld {
                        *self.capture.borrow_mut() = CaptureMode::JsonLd(String::new());
                    } else {
                        *self.capture.borrow_mut() = CaptureMode::SkipRaw(0);
                    }
                    return TokenSinkResult::RawData(html5ever::tokenizer::states::ScriptData);
                }

                if matches!(
                    name,
                    "style" | "xmp" | "iframe" | "noembed" | "noframes" | "noscript" | "textarea"
                ) {
                    *self.capture.borrow_mut() = CaptureMode::SkipRaw(0);
                    return TokenSinkResult::RawData(html5ever::tokenizer::states::Rawtext);
                }

                if !self.in_head.get() || name != "meta" {
                    return TokenSinkResult::Continue;
                }

                let mut property = "";
                let mut meta_name = "";
                let mut content = "";
                for attr in &tag.attrs {
                    match attr.name.local.as_ref() {
                        "property" => property = attr.value.as_ref(),
                        "name" => meta_name = attr.value.as_ref(),
                        "content" => content = attr.value.as_ref(),
                        _ => {}
                    }
                }
                let key = if !property.is_empty() {
                    property
                } else {
                    meta_name
                };
                let mut result = self.result.borrow_mut();
                match key {
                    "og:title" => result.title = content.to_owned(),
                    "og:description" | "description" => result.description = content.to_owned(),
                    "og:image" => result.thumbnail = content.to_owned(),
                    "og:profile:username" => result.author = content.to_owned(),
                    "video:tag" if result.category.is_empty() => {
                        result.category = content.to_owned();
                    }
                    _ => {}
                }
                TokenSinkResult::Continue
            }
            Token::EOFToken => {
                self.flush_capture();
                TokenSinkResult::Continue
            }
            _ => TokenSinkResult::Continue,
        }
    }
}

/// Applies bounded JSON-LD structured data (`VideoObject`, `Event`,
/// `BroadcastEvent`, `@graph`, and `publication`) to `result`.
pub fn apply_portal_structured_data(
    result: &mut VideoPortalPreview,
    value: &Value,
    now: OffsetDateTime,
    depth: usize,
) {
    if depth > MAX_STRUCTURED_DATA_DEPTH {
        return;
    }
    if let Some(list) = value.as_array() {
        for entry in list {
            apply_portal_structured_data(result, entry, now, depth + 1);
        }
        return;
    }
    let Some(data) = value.as_object() else {
        return;
    };
    let text = |key: &str| -> &str { data.get(key).and_then(Value::as_str).unwrap_or("") };
    let kind = text("@type");
    if matches!(kind, "VideoObject" | "Event" | "BroadcastEvent") {
        let title = text("name");
        if !title.is_empty() {
            result.title = title.to_owned();
        }
        if result.description.is_empty() {
            let desc = text("description");
            if !desc.is_empty() {
                result.description = desc.to_owned();
            }
        }
        if result.category.is_empty() {
            let genre = text("genre");
            if !genre.is_empty() {
                result.category = genre.to_owned();
            }
        }
        if result.thumbnail.is_empty() {
            let thumb = text("thumbnailUrl");
            if !thumb.is_empty() {
                result.thumbnail = thumb.to_owned();
            }
        }
        for key in ["author", "creator", "organizer"] {
            if result.author.is_empty()
                && let Some(name) = data
                    .get(key)
                    .and_then(Value::as_object)
                    .and_then(|obj| obj.get("name"))
                    .and_then(Value::as_str)
            {
                result.author = name.to_owned();
            }
        }
        if let Some(start) = parse_go_rfc3339(text("startDate")) {
            result.starts_at = format_go_rfc3339_utc(start);
            let end = parse_go_rfc3339(text("endDate"));
            if start > now {
                result.live_state = "scheduled".to_owned();
            } else if let Some(end_time) = end
                && end_time <= now
            {
                result.live_state = "offline".to_owned();
            } else if data
                .get("isLiveBroadcast")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                result.live_state = "live".to_owned();
            }
        }
        if kind == "VideoObject"
            && let Some(publication) = data.get("publication")
        {
            apply_portal_structured_data(result, publication, now, depth + 1);
        }
    }
    if let Some(graph) = data.get("@graph") {
        apply_portal_structured_data(result, graph, now, depth + 1);
    }
}

/// Parses an RFC 3339 timestamp matching Go's `time.Parse(time.RFC3339, s)`:
/// requires uppercase `'T'` separator and uppercase `'Z'` when UTC shorthand is used.
fn parse_go_rfc3339(s: &str) -> Option<OffsetDateTime> {
    if s.len() < 20 {
        return None;
    }
    // Go's RFC3339 layout is `"2006-01-02T15:04:05Z07:00"`: strict uppercase T and Z.
    if s.as_bytes().get(10) != Some(&b'T') {
        return None;
    }
    if s.ends_with('z') {
        return None;
    }
    OffsetDateTime::parse(s, &Rfc3339).ok()
}

/// Formats an instant in UTC matching Go's `t.UTC().Format(time.RFC3339)`
/// (second precision, no fractional seconds).
fn format_go_rfc3339_utc(dt: OffsetDateTime) -> String {
    let utc = dt.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second()
    )
}

/// Extracts plain text from the first `<p>` element of an X oEmbed HTML
/// fragment, dropping `<script>`, `<style>`, `<iframe>`, and `<object>`
/// subtrees, converting `<br>` to `\n`, and capping at 2000 Unicode scalar
/// values.
pub fn x_post_text(fragment: &str) -> String {
    let sink = DomSink::new();
    let doc = parse_document(sink, Default::default())
        .from_utf8()
        .one(fragment.as_bytes());
    let Some(p_node) = find_first_element(&doc, "p") else {
        return String::new();
    };
    let mut out = String::new();
    collect_text(&p_node, &mut out);
    limit_preview_text(&out, 2000)
}

// --- Lightweight Rc-based TreeSink for html5ever::parse_document ---

enum NodeKind {
    Document,
    Element { name: QualName },
    Text(RefCell<String>),
    Other,
}

struct DomNode {
    kind: NodeKind,
    parent: Cell<Option<Weak<DomNode>>>,
    children: RefCell<Vec<Rc<DomNode>>>,
}

impl DomNode {
    fn new(kind: NodeKind) -> Rc<Self> {
        Rc::new(Self {
            kind,
            parent: Cell::new(None),
            children: RefCell::new(Vec::new()),
        })
    }

    fn take_parent(&self) -> Option<Rc<Self>> {
        self.parent.take().and_then(|w| w.upgrade())
    }

    fn set_parent(&self, parent: Option<&Rc<Self>>) {
        self.parent.set(parent.map(Rc::downgrade));
    }
}

impl Drop for DomNode {
    fn drop(&mut self) {
        let mut stack: Vec<Rc<DomNode>> = std::mem::take(self.children.get_mut());
        while let Some(node) = stack.pop() {
            if let Ok(inner) = Rc::try_unwrap(node) {
                let mut inner = inner;
                stack.extend(std::mem::take(inner.children.get_mut()));
            }
        }
    }
}

fn find_first_element(root: &Rc<DomNode>, target: &str) -> Option<Rc<DomNode>> {
    let mut stack = vec![Rc::clone(root)];
    while let Some(node) = stack.pop() {
        if let NodeKind::Element { ref name } = node.kind
            && &*name.local == target
        {
            return Some(node);
        }
        let children = node.children.borrow();
        for child in children.iter().rev() {
            stack.push(Rc::clone(child));
        }
    }
    None
}

fn collect_text(root: &Rc<DomNode>, out: &mut String) {
    let mut stack = vec![Rc::clone(root)];
    while let Some(node) = stack.pop() {
        match &node.kind {
            NodeKind::Text(t) => out.push_str(&t.borrow()),
            NodeKind::Element { name } => match name.local.as_ref() {
                "script" | "style" | "iframe" | "object" => continue,
                "br" => out.push('\n'),
                _ => {}
            },
            NodeKind::Document | NodeKind::Other => {}
        }
        let children = node.children.borrow();
        for child in children.iter().rev() {
            stack.push(Rc::clone(child));
        }
    }
}

struct DomSink {
    document: Rc<DomNode>,
}

impl DomSink {
    fn new() -> Self {
        Self {
            document: DomNode::new(NodeKind::Document),
        }
    }
}

impl TreeSink for DomSink {
    type Handle = Rc<DomNode>;
    type Output = Rc<DomNode>;
    type ElemName<'a>
        = ExpandedName<'a>
    where
        Self: 'a;

    fn finish(self) -> Self::Output {
        self.document
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Self::Handle {
        Rc::clone(&self.document)
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        match &target.kind {
            NodeKind::Element { name } => name.expanded(),
            _ => panic!("elem_name called on non-element node"),
        }
    }

    fn create_element(
        &self,
        name: QualName,
        _attrs: Vec<Attribute>,
        _flags: ElementFlags,
    ) -> Self::Handle {
        DomNode::new(NodeKind::Element { name })
    }

    fn create_comment(&self, _text: StrTendril) -> Self::Handle {
        DomNode::new(NodeKind::Other)
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Self::Handle {
        DomNode::new(NodeKind::Other)
    }

    fn append(&self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        let mut children = parent.children.borrow_mut();
        match child {
            NodeOrText::AppendText(text) => {
                if let Some(last) = children.last()
                    && let NodeKind::Text(ref existing) = last.kind
                {
                    existing.borrow_mut().push_str(&text);
                    return;
                }
                let node = DomNode::new(NodeKind::Text(RefCell::new(text.to_string())));
                node.set_parent(Some(parent));
                children.push(node);
            }
            NodeOrText::AppendNode(node) => {
                if let Some(old_parent) = node.take_parent() {
                    old_parent
                        .children
                        .borrow_mut()
                        .retain(|c| !Rc::ptr_eq(c, &node));
                }
                node.set_parent(Some(parent));
                children.push(node);
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        let has_parent = {
            let p = element.parent.take();
            let has = p.as_ref().and_then(Weak::upgrade).is_some();
            element.parent.set(p);
            has
        };
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        Rc::clone(target)
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        Rc::ptr_eq(x, y)
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        let parent = {
            let p = sibling.parent.take();
            let upgraded = p.as_ref().and_then(Weak::upgrade);
            sibling.parent.set(p);
            upgraded
        };
        let Some(parent) = parent else {
            return;
        };
        let node = match new_node {
            NodeOrText::AppendNode(n) => {
                if let Some(old_parent) = n.take_parent() {
                    old_parent
                        .children
                        .borrow_mut()
                        .retain(|c| !Rc::ptr_eq(c, &n));
                }
                n
            }
            NodeOrText::AppendText(text) => {
                DomNode::new(NodeKind::Text(RefCell::new(text.to_string())))
            }
        };
        node.set_parent(Some(&parent));
        let mut children = parent.children.borrow_mut();
        let pos = children
            .iter()
            .position(|c| Rc::ptr_eq(c, sibling))
            .unwrap_or(children.len());
        children.insert(pos, node);
    }

    fn add_attrs_if_missing(&self, _target: &Self::Handle, _attrs: Vec<Attribute>) {}

    fn remove_from_parent(&self, target: &Self::Handle) {
        if let Some(parent) = target.take_parent() {
            parent
                .children
                .borrow_mut()
                .retain(|c| !Rc::ptr_eq(c, target));
        }
    }

    fn reparent_children(&self, node: &Self::Handle, new_parent: &Self::Handle) {
        let moved = std::mem::take(&mut *node.children.borrow_mut());
        for child in &moved {
            child.set_parent(Some(new_parent));
        }
        new_parent.children.borrow_mut().extend(moved);
    }
}

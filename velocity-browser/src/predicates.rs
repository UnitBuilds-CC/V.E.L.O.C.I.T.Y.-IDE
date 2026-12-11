//! Central registry of NDA predicate ids.
//!
//! Every fact emitted for agent consumption uses a predicate id from this
//! registry instead of a magic number sprinkled through the codebase. Ids are
//! grouped into stable per-subsystem ranges so new predicates can be added
//! without colliding, and so a decoder can tell at a glance which subsystem a
//! fact came from.
//!
//! Ranges (inclusive):
//! - 10..=39    Agentic Object Model (AOM)
//! - 40..=69    Canvas / drawing
//! - 70..=99    Layout / geometry
//! - 100..=129  Session / document
//! - 200..=249  Network
//! - 250..=279  OCR / opaque visual regions
//! - 280..=299  Learned experience (adaptive confidence)
//!
//! Numeric values of already-persisted predicates are preserved to stay
//! compatible with existing NDA streams and tests.

// ---------------------------------------------------------------------------
// Agentic Object Model (AOM): 10..=39
// ---------------------------------------------------------------------------
/// ARIA/computed role of a node ("button", "link", "textbox", ...).
pub const AOM_ROLE: u16 = 10;
/// Accessible name (aria-labelledby / aria-label / bound <label> / placeholder
/// / name / id / title, in HTML-AAM order).
pub const AOM_NAME: u16 = 11;
/// Current value of an input-like node.
pub const AOM_VALUE: u16 = 12;
/// Actionability score 0..=100 (how likely the agent wants to act on it).
pub const AOM_ACTIONABILITY: u16 = 13;
/// Node currently has focus.
pub const AOM_FOCUSED: u16 = 14;
/// Node is expanded (aria-expanded=true).
pub const AOM_EXPANDED: u16 = 15;
/// Unique CSS selector resolving to the node.
pub const AOM_SELECTOR: u16 = 16;
/// Node is disabled (disabled attr / aria-disabled=true).
pub const AOM_DISABLED: u16 = 17;
/// A checkbox/radio is currently checked. Without this predicate the whole
/// selected-state of a form was invisible to the fact base, so a check that
/// really landed still diffed as "no state change" (bug #52).
pub const AOM_CHECKED: u16 = 18;
/// Link target of an `<a>`. The AOM described *that* something was a link and
/// what it was called, but never where it went, so a page of job listings was
/// readable as a list of titles with no way to reach any of them.
///
/// There is deliberately no matching `src`: `<img>` and `<iframe>` are filtered
/// out of the AOM projection, so such a predicate could never be emitted.
pub const AOM_HREF: u16 = 19;

// ---------------------------------------------------------------------------
// Canvas / drawing: 40..=69
// ---------------------------------------------------------------------------
/// Canvas rendering context type ("2d", "webgl", ...).
pub const CANVAS_CONTEXT: u16 = 40;
/// Canvas dimensions, formatted "WxH".
pub const CANVAS_SIZE: u16 = 41;
/// Number of recorded draw calls.
pub const CANVAS_DRAW_CALLS: u16 = 42;
/// A text string drawn to the canvas (fillText/strokeText) - readable content.
pub const CANVAS_TEXT: u16 = 43;
/// A drawn shape command summary (rect/path/arc), formatted per extractor.
pub const CANVAS_SHAPE: u16 = 44;
/// An image drawn to the canvas (source reference + destination rect).
pub const CANVAS_IMAGE: u16 = 45;
/// A human-readable summary line describing the canvas contents.
pub const CANVAS_SUMMARY: u16 = 46;

// ---------------------------------------------------------------------------
// Layout / geometry: 70..=99
// ---------------------------------------------------------------------------
/// Bounding box of a node, formatted "x,y,w,h".
pub const LAYOUT_BOUNDS: u16 = 70;
/// Visibility ("visible" | "hidden").
pub const LAYOUT_VISIBILITY: u16 = 71;
/// Display mode ("block" | "inline" | "flex" | ...).
pub const LAYOUT_DISPLAY: u16 = 72;
/// Whether the node's box intersects the scrolled viewport ("true" | "false").
pub const LAYOUT_IN_VIEWPORT: u16 = 73;

// ---------------------------------------------------------------------------
// Session / document: 100..=129
// ---------------------------------------------------------------------------
/// Current URL of the session.
pub const SESSION_URL: u16 = 100;
/// Page title of the session.
pub const SESSION_TITLE: u16 = 101;
/// A cookie name -> value pair.
pub const SESSION_COOKIE: u16 = 102;
/// A local/session storage key -> value pair.
pub const SESSION_STORAGE: u16 = 103;
/// Number of links on the page.
pub const SESSION_LINK_COUNT: u16 = 104;
/// Number of forms on the page.
pub const SESSION_FORM_COUNT: u16 = 105;
/// Number of interactive elements on the page.
pub const SESSION_INTERACTIVE_COUNT: u16 = 106;
/// Total visible text length in characters.
pub const SESSION_TEXT_LENGTH: u16 = 107;
/// A heading on the page, formatted "h{depth}:{text}".
pub const SESSION_HEADING: u16 = 108;
/// Current scroll offset of the session viewport, formatted "x,y".
pub const SESSION_SCROLL: u16 = 109;
/// Distilled page content (readability markdown projection, boilerplate
/// stripped, capped) — the readable core of the page in one fact.
pub const SESSION_CONTENT: u16 = 110;

// ---------------------------------------------------------------------------
// Network: 200..=249
// ---------------------------------------------------------------------------
/// Request method for a URL.
pub const NET_METHOD: u16 = 200;
/// Response status for a URL.
pub const NET_STATUS: u16 = 201;

// ---------------------------------------------------------------------------
// OCR / opaque visual regions: 250..=279
// ---------------------------------------------------------------------------
/// A recognized-text region from real OCR (only emitted when genuinely read).
pub const OCR_TEXT: u16 = 252;
/// An opaque region the browser cannot interpret structurally.
/// Formatted "x,y,w,h". Confidence is intentionally 0 - never fabricated.
pub const OCR_OPAQUE_REGION: u16 = 253;

// ---------------------------------------------------------------------------
// Learned experience (adaptive confidence): 280..=299
// ---------------------------------------------------------------------------
/// Learned EMA confidence for a "role|action|domain" pattern, scaled by
/// 10_000 so the fact stays an integer literal (9000 => 0.9).
pub const LEARNED_CONFIDENCE: u16 = 280;
/// Observation count backing a learned confidence pattern.
pub const LEARNED_OBSERVATIONS: u16 = 281;
/// Session id that recorded a remembered page.
pub const MEMORY_SESSION: u16 = 282;
/// URL of a remembered page.
pub const MEMORY_URL: u16 = 283;
/// Indexed text of a remembered page (embeddings are rebuilt from this).
pub const MEMORY_TEXT: u16 = 284;
/// Content hash of a remembered page, stored as the bit-equal i64.
pub const MEMORY_TRIPLE_HASH: u16 = 285;
/// One categorical tag on a remembered page (repeated per tag).
pub const MEMORY_TAG: u16 = 286;
/// Outcome score of a remembered page, scaled by 10_000 (9000 => 0.9).
pub const MEMORY_OUTCOME: u16 = 287;
/// Action label of a recorded outcome ("click", "fill", ...).
pub const OUTCOME_ACTION: u16 = 288;
/// ARIA role of the target the action was taken on.
pub const OUTCOME_ROLE: u16 = 289;
/// Selector of the action target.
pub const OUTCOME_SELECTOR: u16 = 290;
/// Page URL where the action ran.
pub const OUTCOME_URL: u16 = 291;
/// Outcome score, scaled by 10_000 (9000 => 0.9).
pub const OUTCOME_SCORE: u16 = 292;
/// Observed signals packed as a bitmask: bit0 domChanged, bit1 urlChanged,
/// bit2 errorThrown, bit3 targetRemoved, bit4 contentAdded,
/// bit5 networkFired, bit6 completedInTime.
pub const OUTCOME_SIGNALS: u16 = 293;
/// Agent's own confidence signal, scaled by 10_000.
pub const OUTCOME_CONFIDENCE: u16 = 294;
/// Unix timestamp (ms) when the outcome was recorded.
pub const OUTCOME_TIMESTAMP: u16 = 295;
/// The document shipped scripts but produced no readable body: it did not
/// render, which is a different fact from "this page is short".
pub const SESSION_RENDER: u16 = 296;

/// Human-readable name for a predicate id — used when rendering NDA facts as
/// text for LLM consumption (names cost fewer reasoning tokens than raw ids).
pub fn predicate_name(id: u16) -> &'static str {
    match id {
        AOM_ROLE => "role",
        AOM_NAME => "name",
        AOM_VALUE => "value",
        AOM_ACTIONABILITY => "actionability",
        AOM_FOCUSED => "focused",
        AOM_EXPANDED => "expanded",
        AOM_SELECTOR => "selector",
        AOM_DISABLED => "disabled",
        AOM_CHECKED => "checked",
        AOM_HREF => "href",
        CANVAS_CONTEXT => "canvas.context",
        CANVAS_SIZE => "canvas.size",
        CANVAS_DRAW_CALLS => "canvas.drawCalls",
        CANVAS_TEXT => "canvas.text",
        CANVAS_SHAPE => "canvas.shape",
        CANVAS_IMAGE => "canvas.image",
        CANVAS_SUMMARY => "canvas.summary",
        LAYOUT_BOUNDS => "bounds",
        LAYOUT_VISIBILITY => "visibility",
        LAYOUT_DISPLAY => "display",
        LAYOUT_IN_VIEWPORT => "inViewport",
        SESSION_URL => "url",
        SESSION_TITLE => "title",
        SESSION_COOKIE => "cookie",
        SESSION_STORAGE => "storage",
        SESSION_LINK_COUNT => "links",
        SESSION_FORM_COUNT => "forms",
        SESSION_INTERACTIVE_COUNT => "interactive",
        SESSION_TEXT_LENGTH => "textLength",
        SESSION_HEADING => "heading",
        SESSION_SCROLL => "scroll",
        SESSION_CONTENT => "content",
        NET_METHOD => "net.method",
        NET_STATUS => "net.status",
        OCR_TEXT => "ocr.text",
        OCR_OPAQUE_REGION => "ocr.opaqueRegion",
        LEARNED_CONFIDENCE => "learned.confidence",
        LEARNED_OBSERVATIONS => "learned.observations",
        MEMORY_SESSION => "memory.session",
        MEMORY_URL => "memory.url",
        MEMORY_TEXT => "memory.text",
        MEMORY_TRIPLE_HASH => "memory.hash",
        MEMORY_TAG => "memory.tag",
        MEMORY_OUTCOME => "memory.outcome",
        OUTCOME_ACTION => "outcome.action",
        OUTCOME_ROLE => "outcome.role",
        OUTCOME_SELECTOR => "outcome.selector",
        OUTCOME_URL => "outcome.url",
        OUTCOME_SCORE => "outcome.score",
        OUTCOME_SIGNALS => "outcome.signals",
        OUTCOME_CONFIDENCE => "outcome.confidence",
        OUTCOME_TIMESTAMP => "outcome.timestamp",
        SESSION_RENDER => "session.render",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicate_ids_are_stable() {
        // These values are persisted in NDA streams; changing them breaks
        // decoding of previously captured state. Pin them explicitly.
        assert_eq!(AOM_ROLE, 10);
        assert_eq!(AOM_NAME, 11);
        assert_eq!(CANVAS_CONTEXT, 40);
        assert_eq!(LAYOUT_BOUNDS, 70);
        assert_eq!(SESSION_URL, 100);
        assert_eq!(NET_METHOD, 200);
        assert_eq!(OCR_TEXT, 252);
        assert_eq!(LEARNED_CONFIDENCE, 280);
        assert_eq!(OUTCOME_ACTION, 288);
    }

    #[test]
    fn predicate_ids_are_unique() {
        let ids = [
            AOM_ROLE,
            AOM_NAME,
            AOM_VALUE,
            AOM_ACTIONABILITY,
            AOM_FOCUSED,
            AOM_EXPANDED,
            AOM_SELECTOR,
            AOM_DISABLED,
            AOM_CHECKED,
            CANVAS_CONTEXT,
            CANVAS_SIZE,
            CANVAS_DRAW_CALLS,
            CANVAS_TEXT,
            CANVAS_SHAPE,
            CANVAS_IMAGE,
            CANVAS_SUMMARY,
            LAYOUT_BOUNDS,
            LAYOUT_VISIBILITY,
            LAYOUT_DISPLAY,
            LAYOUT_IN_VIEWPORT,
            SESSION_URL,
            SESSION_TITLE,
            SESSION_COOKIE,
            SESSION_STORAGE,
            SESSION_LINK_COUNT,
            SESSION_FORM_COUNT,
            SESSION_INTERACTIVE_COUNT,
            SESSION_TEXT_LENGTH,
            SESSION_HEADING,
            SESSION_SCROLL,
            SESSION_CONTENT,
            NET_METHOD,
            NET_STATUS,
            OCR_TEXT,
            OCR_OPAQUE_REGION,
            LEARNED_CONFIDENCE,
            LEARNED_OBSERVATIONS,
            MEMORY_SESSION,
            MEMORY_URL,
            MEMORY_TEXT,
            MEMORY_TRIPLE_HASH,
            MEMORY_TAG,
            MEMORY_OUTCOME,
            OUTCOME_ACTION,
            OUTCOME_ROLE,
            OUTCOME_SELECTOR,
            OUTCOME_URL,
            OUTCOME_SCORE,
            OUTCOME_SIGNALS,
            OUTCOME_CONFIDENCE,
            OUTCOME_TIMESTAMP,
        ];
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            assert!(seen.insert(id), "duplicate predicate id {id}");
        }
    }

    #[test]
    fn predicate_names_are_defined_and_unique() {
        let ids = [
            AOM_ROLE,
            AOM_NAME,
            AOM_VALUE,
            AOM_ACTIONABILITY,
            AOM_FOCUSED,
            AOM_EXPANDED,
            AOM_SELECTOR,
            AOM_DISABLED,
            AOM_CHECKED,
            CANVAS_CONTEXT,
            CANVAS_SIZE,
            CANVAS_DRAW_CALLS,
            CANVAS_TEXT,
            CANVAS_SHAPE,
            CANVAS_IMAGE,
            CANVAS_SUMMARY,
            LAYOUT_BOUNDS,
            LAYOUT_VISIBILITY,
            LAYOUT_DISPLAY,
            LAYOUT_IN_VIEWPORT,
            SESSION_URL,
            SESSION_TITLE,
            SESSION_COOKIE,
            SESSION_STORAGE,
            SESSION_LINK_COUNT,
            SESSION_FORM_COUNT,
            SESSION_INTERACTIVE_COUNT,
            SESSION_TEXT_LENGTH,
            SESSION_HEADING,
            SESSION_SCROLL,
            SESSION_CONTENT,
            NET_METHOD,
            NET_STATUS,
            OCR_TEXT,
            OCR_OPAQUE_REGION,
            LEARNED_CONFIDENCE,
            LEARNED_OBSERVATIONS,
            MEMORY_SESSION,
            MEMORY_URL,
            MEMORY_TEXT,
            MEMORY_TRIPLE_HASH,
            MEMORY_TAG,
            MEMORY_OUTCOME,
            OUTCOME_ACTION,
            OUTCOME_ROLE,
            OUTCOME_SELECTOR,
            OUTCOME_URL,
            OUTCOME_SCORE,
            OUTCOME_SIGNALS,
            OUTCOME_CONFIDENCE,
            OUTCOME_TIMESTAMP,
        ];
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            let name = predicate_name(id);
            assert_ne!(name, "unknown", "predicate {id} has no name");
            assert!(seen.insert(name), "duplicate predicate name {name}");
        }
        assert_eq!(predicate_name(9999), "unknown");
    }

    #[test]
    fn aom_predicates_in_10_to_39_range() {
        assert!((10..=39).contains(&AOM_ROLE));
        assert!((10..=39).contains(&AOM_NAME));
        assert!((10..=39).contains(&AOM_VALUE));
        assert!((10..=39).contains(&AOM_ACTIONABILITY));
        assert!((10..=39).contains(&AOM_FOCUSED));
        assert!((10..=39).contains(&AOM_EXPANDED));
        assert!((10..=39).contains(&AOM_SELECTOR));
        assert!((10..=39).contains(&AOM_DISABLED));
        assert!((10..=39).contains(&AOM_CHECKED));
    }

    #[test]
    fn checked_predicate_is_readable_as_the_word_checked() {
        // Delta lines and NDA exports render predicates through this name, so
        // `+ node_39 checked = checked` is what an agent sees after a toggle.
        assert_eq!(predicate_name(AOM_CHECKED), "checked");
    }

    #[test]
    fn canvas_predicates_in_40_to_69_range() {
        assert!((40..=69).contains(&CANVAS_CONTEXT));
        assert!((40..=69).contains(&CANVAS_SIZE));
        assert!((40..=69).contains(&CANVAS_DRAW_CALLS));
        assert!((40..=69).contains(&CANVAS_TEXT));
        assert!((40..=69).contains(&CANVAS_SHAPE));
        assert!((40..=69).contains(&CANVAS_IMAGE));
        assert!((40..=69).contains(&CANVAS_SUMMARY));
    }

    #[test]
    fn layout_predicates_in_70_to_99_range() {
        assert!((70..=99).contains(&LAYOUT_BOUNDS));
        assert!((70..=99).contains(&LAYOUT_VISIBILITY));
        assert!((70..=99).contains(&LAYOUT_DISPLAY));
        assert!((70..=99).contains(&LAYOUT_IN_VIEWPORT));
    }

    #[test]
    fn session_predicates_in_100_to_129_range() {
        assert!((100..=129).contains(&SESSION_URL));
        assert!((100..=129).contains(&SESSION_TITLE));
        assert!((100..=129).contains(&SESSION_COOKIE));
        assert!((100..=129).contains(&SESSION_STORAGE));
        assert!((100..=129).contains(&SESSION_CONTENT));
    }

    #[test]
    fn network_predicates_in_200_to_249_range() {
        assert!((200..=249).contains(&NET_METHOD));
        assert!((200..=249).contains(&NET_STATUS));
    }

    #[test]
    fn ocr_predicates_in_250_to_279_range() {
        assert!((250..=279).contains(&OCR_TEXT));
        assert!((250..=279).contains(&OCR_OPAQUE_REGION));
    }

    #[test]
    fn learned_and_memory_predicates_in_280_to_299_range() {
        assert!((280..=299).contains(&LEARNED_CONFIDENCE));
        assert!((280..=299).contains(&LEARNED_OBSERVATIONS));
        assert!((280..=299).contains(&MEMORY_SESSION));
        assert!((280..=299).contains(&MEMORY_URL));
        assert!((280..=299).contains(&OUTCOME_ACTION));
        assert!((280..=299).contains(&OUTCOME_TIMESTAMP));
    }

    #[test]
    fn predicate_name_returns_correct_strings() {
        assert_eq!(predicate_name(AOM_ROLE), "role");
        assert_eq!(predicate_name(CANVAS_CONTEXT), "canvas.context");
        assert_eq!(predicate_name(LAYOUT_BOUNDS), "bounds");
        assert_eq!(predicate_name(SESSION_URL), "url");
        assert_eq!(predicate_name(NET_METHOD), "net.method");
        assert_eq!(predicate_name(OCR_TEXT), "ocr.text");
        assert_eq!(predicate_name(LEARNED_CONFIDENCE), "learned.confidence");
        assert_eq!(predicate_name(OUTCOME_ACTION), "outcome.action");
    }
}

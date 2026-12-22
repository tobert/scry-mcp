//! What a drawing's parts measure, from the renderer's own layout: the boxes
//! behind `scry.inspect` and `scry.measure`, and the check that notes text
//! that doesn't fit.

use crate::board::html_escape;
use crate::error::ScryError;
use crate::render;
use usvg::tiny_skia_path::{PathSegment, Point};
use usvg::{Node, Rect, Transform};

/// One drawn element. Positions are on the canvas, after every transform.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// `text`, `shape` (rects, circles, lines, paths), `image`, or `group`
    /// (only groups with an id).
    pub kind: &'static str,
    /// Empty if it has none.
    pub id: String,
    pub text: Option<String>,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Item {
    fn new(kind: &'static str, id: &str, text: Option<String>, at: Rect) -> Self {
        let round = |v: f32| (v * 100.0).round() / 100.0;
        Self {
            kind,
            id: id.to_string(),
            text,
            x: round(at.x()),
            y: round(at.y()),
            width: round(at.width()),
            height: round(at.height()),
        }
    }
}

/// The size of a piece of text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Size {
    pub width: f32,
    pub height: f32,
    /// From the top to the first line's baseline, where SVG puts `y`.
    pub ascent: f32,
}

/// From one line's baseline to the next, in font sizes.
const LINE_HEIGHT: f32 = 1.2;

/// Every element that shows, in drawing order, a group before its contents.
/// Boxes leave out strokes and are not cut by clip paths or masks. Text boxes
/// are the font's line box, as wide as the text advances.
pub fn inspect(svg: &str) -> Result<Vec<Item>, ScryError> {
    let (tree, _) = render::parse(svg)?;
    let mut items = Vec::new();
    collect(tree.root(), &mut items);
    Ok(items)
}

fn shows(fill: Option<&usvg::Fill>, stroke: Option<&usvg::Stroke>) -> bool {
    fill.is_some_and(|f| f.opacity().get() > 0.0) || stroke.is_some_and(|s| s.opacity().get() > 0.0)
}

fn path_shows(path: &usvg::Path) -> bool {
    path.is_visible() && shows(path.fill(), path.stroke())
}

fn text_shows(text: &usvg::Text) -> bool {
    let mut spans = text.chunks().iter().flat_map(|c| c.spans());
    spans.any(|s| s.is_visible() && shows(s.fill(), s.stroke()))
}

fn collect(group: &usvg::Group, items: &mut Vec<Item>) {
    if group.opacity().get() == 0.0 {
        return;
    }
    for node in group.children() {
        match node {
            Node::Group(g) => {
                if g.opacity().get() > 0.0
                    && !g.id().is_empty()
                    && let Some(at) = g.abs_bounding_box()
                {
                    items.push(Item::new("group", g.id(), None, at));
                }
                collect(g, items);
            }
            Node::Path(p) if path_shows(p) => {
                if let Some(at) = node.abs_bounding_box() {
                    items.push(Item::new("shape", p.id(), None, at));
                }
            }
            Node::Path(_) => {}
            Node::Image(i) => {
                items.push(Item::new("image", i.id(), None, i.abs_bounding_box()));
            }
            Node::Text(t) if text_shows(t) => items.push(Item::new(
                "text",
                t.id(),
                Some(text_of(t)),
                t.abs_bounding_box(),
            )),
            Node::Text(_) => {}
        }
    }
}

/// Its text; parts placed separately (lines, usually) on lines of their own.
fn text_of(text: &usvg::Text) -> String {
    let parts: Vec<&str> = text.chunks().iter().map(|c| c.text()).collect();
    parts.join("\n")
}

/// How large `text` is when drawn; `\n` starts a line. `font` and `weight`
/// are as in SVG's `font-family` and `font-weight`.
pub fn measure(text: &str, size: f32, font: &str, weight: &str) -> Result<Size, String> {
    if !(size.is_finite() && size > 0.0) {
        return Err(format!("the font size must be above 0, not {size}"));
    }
    if !(matches!(weight, "normal" | "bold")
        || weight.parse().is_ok_and(|w: u16| (1..=1000).contains(&w)))
    {
        return Err(format!(
            "the weight must be 'normal', 'bold' or 1 to 1000, not {weight:?}"
        ));
    }
    if let Some(c) = text.chars().chain(font.chars()).find(|c| {
        (c.is_control() && !matches!(c, '\n' | '\t')) || matches!(c, '\u{fffe}' | '\u{ffff}')
    }) {
        return Err(format!(
            "text and font names can't hold the control character U+{:04X}",
            u32::from(c)
        ));
    }
    // An "x" first, for the line box of a line with nothing to draw.
    let lines: Vec<&str> = text.split('\n').collect();
    let texts: String = std::iter::once("x")
        .chain(lines.iter().copied())
        .enumerate()
        .map(|(i, line)| {
            format!(
                r#"<text id="{i}" xml:space="preserve">{}</text>"#,
                html_escape(line)
            )
        })
        .collect();
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1" font-size="{size}" font-weight="{weight}" font-family="{}">{texts}</svg>"#,
        html_escape(font)
    );
    let (tree, _) = render::parse(&svg).map_err(|e| e.to_string())?;
    let line_box = |i: usize| match tree.node_by_id(&i.to_string()) {
        Some(Node::Text(t)) => Some(t.bounding_box()),
        _ => None,
    };
    let first = line_box(1)
        .or_else(|| line_box(0))
        .ok_or("the text could not be laid out")?;
    let widths = (1..=lines.len()).filter_map(line_box).map(|b| b.width());
    Ok(Size {
        width: widths.fold(0.0, f32::max),
        height: first.height() + (lines.len() - 1) as f32 * LINE_HEIGHT * size,
        ascent: -first.y(),
    })
}

/// Text may pass an edge by this much before it is worth a note.
const SLACK: f32 = 2.0;
/// The share of the smaller label that must be covered to call it an overlap.
const OVERLAP: f32 = 0.25;
/// Most notes one drawing gets; the rest are counted.
const MAX_NOTES: usize = 5;
/// Labels are compared with every shape and each other, so only the first
/// ones are.
const MAX_LABELS: usize = 2000;
const MAX_SHAPES: usize = 5000;

/// A text element, by its ink.
struct Label {
    text: String,
    ink: Rect,
    /// Upright or turned by quarters, so its box is its real extent.
    square: bool,
    /// Placed in one piece, not in parts that may be far apart.
    whole: bool,
    /// In one piece, or in lines that start at the same x.
    column: bool,
    /// How many of the shapes found were drawn before it.
    behind: usize,
}

/// Something a label may be on.
struct Shape {
    at: Rect,
    /// Cut by a clip path or mask, so what shows of it isn't known.
    cut: bool,
}

/// Problems with text that a viewer would see, one sentence each: cut off by
/// the canvas, wider than the shape it labels, or over other text. A wrong
/// note costs more than a missed one, so doubtful cases are left out.
pub(crate) fn check(tree: &usvg::Tree) -> Vec<String> {
    let (mut labels, mut shapes) = (Vec::new(), Vec::new());
    find_labels(tree.root(), &mut labels, &mut shapes);
    let (w, h) = (tree.size().width(), tree.size().height());

    // Counted, but only written out while there is room.
    let (mut notes, mut found) = (Vec::new(), 0);
    let mut add = |note: &dyn Fn() -> String| {
        found += 1;
        if notes.len() < MAX_NOTES {
            notes.push(note());
        }
    };
    let mut inside = Vec::new();
    for label in labels {
        match past_canvas(&label, w, h) {
            Some(note) => add(&|| note.clone()),
            None => inside.push(label),
        }
    }
    inside.truncate(MAX_LABELS);
    // The canvas edges are already checked against a full-size background.
    let background = |s: &Shape| !s.cut && s.at.width() >= w * 0.98 && s.at.height() >= h * 0.98;
    for label in &inside {
        // Past the limit, the shape it is on may be one that was left out.
        if label.behind == MAX_SHAPES {
            continue;
        }
        let behind = shapes[..label.behind].iter().filter(|s| !background(s));
        if let Some(note) = past_shape(label, behind) {
            add(&|| note.clone());
        }
    }
    for (i, a) in inside.iter().enumerate() {
        for b in &inside[i + 1..] {
            if overlaps(a, b) {
                add(&|| {
                    let (a, b) = (quote(&a.text), quote(&b.text));
                    format!("Text {a} and text {b} overlap.")
                });
            }
        }
    }
    if found > MAX_NOTES {
        let more = found - MAX_NOTES;
        notes.push(format!("...and {more} more places where text doesn't fit."));
    }
    notes
}

fn find_labels(group: &usvg::Group, labels: &mut Vec<Label>, shapes: &mut Vec<Shape>) {
    if group.opacity().get() == 0.0 {
        return;
    }
    if group.clip_path().is_some() || group.mask().is_some() {
        if shapes.len() < MAX_SHAPES
            && let Some(at) = group.abs_bounding_box()
        {
            shapes.push(Shape { at, cut: true });
        }
        return;
    }
    for node in group.children() {
        match node {
            Node::Group(g) => find_labels(g, labels, shapes),
            Node::Path(p) => {
                if shapes.len() < MAX_SHAPES
                    && path_shows(p)
                    && is_square(p.abs_transform())
                    && holds_a_label(p.data())
                    && let Some(at) = p.abs_bounding_box()
                {
                    shapes.push(Shape { at, cut: false });
                }
            }
            Node::Text(t) => {
                if !text_shows(t) {
                    continue;
                }
                if let Some(ink) = t.flattened().abs_bounding_box() {
                    labels.push(Label {
                        text: text_of(t),
                        ink,
                        square: is_square(t.abs_transform())
                            && t.rotate().iter().all(|r| *r == 0.0),
                        whole: t.chunks().len() == 1,
                        column: t.chunks().windows(2).all(|c| c[0].x() == c[1].x()),
                        behind: shapes.len(),
                    });
                }
            }
            Node::Image(_) => {}
        }
    }
}

fn is_square(t: Transform) -> bool {
    let none = |a: f32, b: f32| a.abs() < 1e-3 && b.abs() < 1e-3;
    none(t.kx, t.ky) || none(t.sx, t.sy)
}

/// Whether a path is a box, ellipse, diamond or the like: its points all lie
/// on its bounds and mirror both ways. Wedges, curves and lines don't.
fn holds_a_label(path: &usvg::tiny_skia_path::Path) -> bool {
    let b = path.bounds();
    let (w, h) = (b.width(), b.height());
    if w <= 0.0 || h <= 0.0 || path.len() > 24 {
        return false;
    }
    let near = |a: f32, b: f32, of: f32| (a - b).abs() <= of * 0.01;
    let points: Vec<Point> = path
        .segments()
        .filter_map(|s| match s {
            PathSegment::MoveTo(p)
            | PathSegment::LineTo(p)
            | PathSegment::QuadTo(_, p)
            | PathSegment::CubicTo(_, _, p) => Some(p),
            PathSegment::Close => None,
        })
        .collect();
    let has = |x: f32, y: f32| points.iter().any(|p| near(p.x, x, w) && near(p.y, y, h));
    points.len() >= 4
        && points.iter().all(|p| {
            let on_x = near(p.x, b.left(), w) || near(p.x, b.right(), w);
            let on_y = near(p.y, b.top(), h) || near(p.y, b.bottom(), h);
            (on_x || on_y)
                && has(b.left() + b.right() - p.x, p.y)
                && has(p.x, b.top() + b.bottom() - p.y)
        })
}

/// The start of a label, for a note.
fn quote(text: &str) -> String {
    const MOST: usize = 40;
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= MOST {
        return format!("'{text}'");
    }
    let start: String = text.chars().take(MOST).collect();
    format!("'{start}...'")
}

fn past_canvas(label: &Label, w: f32, h: f32) -> Option<String> {
    let (ink, text) = (label.ink, quote(&label.text));
    if ink.right() <= 0.0 || ink.bottom() <= 0.0 || ink.left() >= w || ink.top() >= h {
        return Some(format!("Text {text} is outside the canvas."));
    }
    let (by, edge) = [
        (-ink.left(), "left"),
        (ink.right() - w, "right"),
        (-ink.top(), "top"),
        (ink.bottom() - h, "bottom"),
    ]
    .into_iter()
    .max_by(|a, b| a.0.total_cmp(&b.0))?;
    (by > SLACK).then(|| format!("Text {text} runs {by:.0}px past the {edge} edge of the canvas."))
}

/// Against the last shape drawn behind the label's middle that is big enough
/// to be meant for it, not a divider or a thin bar.
fn past_shape<'a>(label: &Label, behind: impl Iterator<Item = &'a Shape>) -> Option<String> {
    let ink = label.ink;
    if !(label.square && label.column) {
        return None;
    }
    let (x, y) = (ink.x() + ink.width() / 2.0, ink.y() + ink.height() / 2.0);
    let shape = behind
        .filter(|Shape { at, .. }| {
            at.left() < x && x < at.right() && at.top() < y && y < at.bottom()
        })
        .filter(|s| s.cut || (s.at.height() >= ink.height() && s.at.width() * 3.0 >= ink.width()))
        .last()?;
    if shape.cut {
        return None;
    }
    let shape = shape.at;
    let text = quote(&label.text);
    let wider = ink.width() - shape.width();
    let past = (shape.left() - ink.left()).max(ink.right() - shape.right());
    if wider > SLACK {
        Some(format!(
            "Text {text} is {wider:.0}px wider than the shape it is on."
        ))
    } else if past > SLACK {
        Some(format!(
            "Text {text} runs {past:.0}px past the side of the shape it is on."
        ))
    } else {
        None
    }
}

/// Not the same text twice, which is how shadows and outlines are drawn.
fn overlaps(a: &Label, b: &Label) -> bool {
    if !(a.square && b.square && a.whole && b.whole) {
        return false;
    }
    let w = a.ink.right().min(b.ink.right()) - a.ink.left().max(b.ink.left());
    let h = a.ink.bottom().min(b.ink.bottom()) - a.ink.top().max(b.ink.top());
    let area = |r: Rect| r.width() * r.height();
    w > 0.0 && h > 0.0 && w * h > OVERLAP * area(a.ink).min(area(b.ink)) && a.text != b.text
}

#[cfg(test)]
mod tests;

use super::*;

fn doc(body: &str) -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="400" height="200" font-family="sans-serif" font-size="16">{body}</svg>"#
    )
}

/// What the check says about a drawing, through the path every board takes.
fn notes(body: &str) -> Vec<String> {
    render::rasterize(&doc(body)).unwrap().notes
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.6
}

#[test]
fn inspect_gives_boxes_after_transforms_and_use() {
    let items = inspect(&doc(
        r##"<defs><rect id="r" width="10" height="20" fill="red"/></defs>
        <g id="moved" transform="translate(100 50) scale(2)"><rect id="box" x="5" y="5" width="30" height="10" fill="red"/></g>
        <use xlink:href="#r" x="200" y="100"/>
        <text id="t" x="20" y="180">a &lt; b</text>"##,
    ))
    .unwrap();
    let find = |kind: &str, id: &str| {
        items
            .iter()
            .find(|i| i.kind == kind && i.id == id)
            .unwrap_or_else(|| panic!("no {kind} {id:?} in {items:#?}"))
    };
    for item in [find("shape", "box"), find("group", "moved")] {
        assert_eq!(
            (item.x, item.y, item.width, item.height),
            (110.0, 60.0, 60.0, 20.0)
        );
    }
    assert!(
        items
            .iter()
            .any(|i| (i.x, i.y, i.width, i.height) == (200.0, 100.0, 10.0, 20.0)),
        "{items:#?}"
    );
    let t = find("text", "t");
    assert_eq!(t.text.as_deref(), Some("a < b"));
    assert!(
        near(t.x, 20.0) && t.y < 180.0 && t.y + t.height > 180.0,
        "{t:?}"
    );
}

#[test]
fn inspect_refuses_what_the_renderer_refuses() {
    assert!(inspect("<svg").is_err());
    let entity = r#"<!DOCTYPE svg [<!ENTITY a "b">]><svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#;
    assert!(inspect(entity).is_err());
}

#[test]
fn measure_agrees_with_what_is_drawn() {
    for (font, weight, text) in [
        ("sans-serif", "normal", "whiteboard_write"),
        ("Menlo, monospace", "bold", "x < y & \"z\""),
        ("'No Such Font'", "700", "fallback"),
    ] {
        let m = measure(text, 16.0, font, weight).unwrap();
        let items = inspect(&doc(&format!(
            r#"<text x="0" y="100" font-family="{}" font-weight="{weight}">{}</text>"#,
            crate::board::html_escape(font),
            crate::board::html_escape(text)
        )))
        .unwrap();
        assert!(m.width > 20.0, "{m:?}");
        assert!(near(m.width, items[0].width), "{m:?} {items:?}");
        assert!(near(m.ascent, 100.0 - items[0].y), "{m:?} {items:?}");
    }
}

#[test]
fn measure_scales_and_handles_lines_and_spaces() {
    let m = |text, size| measure(text, size, "sans-serif", "normal").unwrap();
    assert!(near(m("label", 32.0).width, 2.0 * m("label", 16.0).width));
    let (one, two) = (m("a longer line", 20.0), m("short\na longer line", 20.0));
    assert_eq!(two.width, one.width);
    assert_eq!(two.ascent, one.ascent);
    assert!(near(two.height, one.height + 24.0), "{one:?} {two:?}");
    assert!(m("a  b", 16.0).width > m("a b", 16.0).width + 2.0);
    assert_eq!(m("", 16.0).width, 0.0);
    assert!(m("", 16.0).height > 0.0, "an empty line still has a height");
}

#[test]
fn measure_rejects_bad_arguments() {
    for size in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        assert!(
            measure("a", size, "sans-serif", "normal").is_err(),
            "{size}"
        );
    }
    assert!(measure("a", 16.0, "sans-serif", "heavy-ish").is_err());
    let err = measure("a\u{1}", 16.0, "sans-serif", "normal").unwrap_err();
    assert!(err.to_string().contains("U+0001"), "{err}");
}

#[test]
fn text_past_the_canvas_is_noted() {
    let n = notes(r#"<text x="380" y="100">cut off here</text>"#);
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(
        n[0].contains("'cut off here'") && n[0].contains("right edge"),
        "{n:?}"
    );
    let n = notes(r#"<text x="20" y="5">over the top</text>"#);
    assert!(n[0].contains("top edge"), "{n:?}");
    let n = notes(r#"<text x="900" y="100">nowhere</text>"#);
    assert!(n[0].contains("outside the canvas"), "{n:?}");
}

#[test]
fn text_wider_than_its_box_is_noted() {
    for shape in [
        r#"<rect x="100" y="80" width="80" height="40" rx="8" fill="none" stroke="red"/>"#,
        r#"<circle cx="140" cy="100" r="40" fill="red"/>"#,
    ] {
        let n = notes(&format!(
            r#"{shape}<text x="140" y="105" text-anchor="middle">whiteboard_delete</text>"#
        ));
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(
            n[0].contains("'whiteboard_delete'") && n[0].contains("wider than"),
            "{n:?}"
        );
    }
}

#[test]
fn overlapping_labels_are_noted() {
    let n = notes(r#"<text x="50" y="100">first label</text><text x="80" y="104">second</text>"#);
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(
        n[0].contains("'first label'") && n[0].contains("'second'") && n[0].contains("overlap"),
        "{n:?}"
    );
}

/// Drawings that are fine must stay quiet, or the notes stop being read.
#[test]
fn ordinary_drawings_get_no_notes() {
    for (what, body) in [
        (
            "a label that fits",
            r#"<rect x="100" y="80" width="200" height="40" fill="red"/><text x="200" y="105" text-anchor="middle">fits fine</text>"#,
        ),
        (
            "text touching the edge",
            r#"<text x="0" y="198">edge</text><text x="0" y="13">Edge</text>"#,
        ),
        (
            "a label across a line",
            r#"<path d="M10 100H390" stroke="red"/><text x="200" y="105" text-anchor="middle">on the line</text>"#,
        ),
        (
            "a label over a wedge or curve",
            r#"<path d="M200 100 L230 80 A40 40 0 0 1 230 120 Z" fill="red"/><text x="215" y="105" text-anchor="middle">a wedge label</text>"#,
        ),
        (
            "a label beside a dot",
            r#"<circle cx="100" cy="100" r="4" fill="red"/><text x="100" y="104" text-anchor="middle">labelled dot</text>"#,
        ),
        (
            "a drop shadow",
            r#"<text x="51" y="101" fill="gray">title</text><text x="50" y="100">title</text>"#,
        ),
        (
            "lines of a paragraph",
            r#"<text x="50" y="100">one line</text><text x="50" y="117">jumpy qg</text><text x="50" y="134">Three</text>"#,
        ),
        (
            "a slanted label",
            r#"<rect x="100" y="60" width="30" height="100" fill="red"/><text transform="translate(115 110) rotate(-45)" text-anchor="middle">slanted words</text>"#,
        ),
        (
            "rotated to fit a tall box",
            r#"<rect x="100" y="20" width="30" height="160" fill="red"/><text transform="translate(120 100) rotate(-90)" text-anchor="middle">up the side</text>"#,
        ),
        (
            "one text placed in two spots",
            r##"<rect x="100" y="80" width="200" height="40" fill="#eee"/><text y="105"><tspan x="20">left</tspan><tspan x="320">right</tspan></text>"##,
        ),
        (
            "clipped text",
            r##"<clipPath id="c"><rect width="250" height="200"/></clipPath><g clip-path="url(#c)"><text x="200" y="100">a label that runs well past the clip</text></g>"##,
        ),
        (
            "transparent text and shapes",
            r#"<text x="380" y="40" fill-opacity="0">hidden</text><rect x="150" y="80" width="50" height="40" fill-opacity="0"/><text x="175" y="105" text-anchor="middle">over nothing</text>"#,
        ),
        (
            "a label across a divider",
            r##"<rect x="199" y="40" width="2" height="120" fill="#999"/><text x="200" y="100" text-anchor="middle">label</text>"##,
        ),
        (
            "a label on a clipped box over an older one",
            r##"<clipPath id="c"><rect width="400" height="200"/></clipPath><rect x="185" y="80" width="30" height="40" fill="red"/><g clip-path="url(#c)"><rect x="100" y="60" width="200" height="80" fill="#eee"/></g><text x="200" y="105" text-anchor="middle">on a box</text>"##,
        ),
        (
            "a shape hidden by the panel over it",
            r##"<rect x="180" y="80" width="40" height="40" fill="red"/><rect x="100" y="60" width="200" height="80" fill="#eee"/><text x="200" y="105" text-anchor="middle">on the panel</text>"##,
        ),
        (
            "invisible text",
            r#"<text x="390" y="100" fill="none">helper text</text><text x="390" y="100" opacity="0">helper text</text>"#,
        ),
    ] {
        assert_eq!(notes(body), Vec::<String>::new(), "{what}");
    }
}

#[test]
fn a_messy_drawing_gets_a_few_notes_and_a_count() {
    let body: String = (0..30)
        .map(|i| format!(r#"<text x="395" y="{}">label {i}</text>"#, 20 + i * 200))
        .collect();
    let svg = doc(&body).replace(r#"height="200""#, r#"height="8000""#);
    let n = render::rasterize(&svg).unwrap().notes;
    assert_eq!(n.len(), 6, "{n:?}");
    assert!(n[5].contains("25 more"), "{n:?}");
}

/// Lines of one label, the usual way to write several.
#[test]
fn a_label_of_several_lines_is_checked_against_its_box() {
    let n = notes(
        r#"<rect x="100" y="60" width="60" height="60" fill="none" stroke="red"/><text text-anchor="middle"><tspan x="130" y="85">two</tspan><tspan x="130" dy="19">wide lines here</tspan></text>"#,
    );
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(n[0].contains("wider than"), "{n:?}");
}

#[test]
fn inspect_lists_only_what_shows() {
    let items = inspect(&doc(
        r#"<text x="9" y="50" fill="none">a</text><g opacity="0" id="g"><rect width="9" height="9"/></g><rect width="9" height="9" fill-opacity="0"/><circle cx="50" cy="50" r="9"/>"#,
    ))
    .unwrap();
    assert_eq!(items.len(), 1, "{items:#?}");
}

/// Past the limit on shapes, what a label is on isn't known.
#[test]
fn labels_after_too_many_shapes_are_not_compared_with_old_ones() {
    let marks = r#"<rect x="1" y="1" width="2" height="2" fill="red"/>"#.repeat(MAX_SHAPES);
    let n = notes(&format!(
        r##"<rect x="185" y="80" width="30" height="40" fill="red"/>{marks}<rect x="100" y="60" width="200" height="80" fill="#eee"/><text x="200" y="105" text-anchor="middle">on a box</text>"##
    ));
    assert_eq!(n, Vec::<String>::new());
}

/// Every pair here overlaps: two million notes, if each were written out.
#[test]
fn a_pile_of_labels_is_counted_not_written_out() {
    let body: String = (0..2000)
        .map(|i| format!(r#"<text x="10" y="100">t{i}</text>"#))
        .collect();
    let (tree, _) = render::parse(&doc(&body)).unwrap();
    let start = std::time::Instant::now();
    let n = check(&tree);
    let took = start.elapsed();
    assert_eq!(n.len(), 6);
    assert!(n[5].contains(" more places"), "{n:?}");
    assert!(took < std::time::Duration::from_millis(500), "{took:?}");
}

/// Label checks are pairwise; a dense drawing must not stall the cell.
#[test]
fn a_dense_drawing_is_checked_quickly() {
    let body: String = (0..3000)
        .map(|i| {
            format!(
                r#"<rect x="{x}" y="{y}" width="7" height="4" fill="red"/><text x="{x}" y="{y}" font-size="2">{i}</text>"#,
                x = (i % 50) * 8,
                y = i / 50 * 3 + 5
            )
        })
        .collect();
    let options = usvg::Options::default();
    let fonts = usvg::FontdbResolver::new(render::embedded_fonts);
    let resolvers = usvg::Resolvers {
        font: &fonts,
        image_href: usvg::ImageHrefResolver::default(),
    };
    let tree = usvg::Tree::from_str(&doc(&body), &options, &resolvers).unwrap();
    let start = std::time::Instant::now();
    check(&tree);
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(2), "{took:?}");
}

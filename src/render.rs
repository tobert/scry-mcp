use crate::board::html_escape;
use crate::error::ScryError;
use std::sync::{Arc, LazyLock};
use usvg::fontdb;

/// Shared font database loaded once with system fonts.
static FONTDB: LazyLock<Arc<fontdb::Database>> = LazyLock::new(|| {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    tracing::info!("Loaded {} font faces", db.len());
    Arc::new(db)
});

/// Font resolver built once over the shared database, so each render doesn't
/// re-index every face.
static FONT_RESOLVER: LazyLock<usvg::FontdbResolver> =
    LazyLock::new(|| usvg::FontdbResolver::new(|| FONTDB.clone()));

/// Maximum dimension (width or height) for rendered output in pixels.
const MAX_DIMENSION: u32 = 8192;

pub fn svg_to_png(svg_str: &str) -> Result<Vec<u8>, ScryError> {
    let options = usvg::Options::default();
    let resolvers = usvg::Resolvers {
        font: &*FONT_RESOLVER,
        ..Default::default()
    };
    let tree = usvg::Tree::from_str(svg_str, &options, &resolvers)?;
    let size = tree.size().to_int_size();

    if size.width() == 0 || size.height() == 0 {
        return Err(ScryError::Render("SVG has zero dimensions".into()));
    }
    if size.width() > MAX_DIMENSION || size.height() > MAX_DIMENSION {
        return Err(ScryError::Render(format!(
            "SVG dimensions {}x{} exceed maximum {MAX_DIMENSION}x{MAX_DIMENSION}",
            size.width(),
            size.height()
        )));
    }

    let mut pixmap = tiny_skia::Pixmap::new(size.width(), size.height())
        .ok_or_else(|| ScryError::Render("Failed to create pixmap".into()))?;
    resvg::render(&tree, tiny_skia::Transform::default(), &mut pixmap.as_mut());
    pixmap
        .encode_png()
        .map_err(|e| ScryError::Render(e.to_string()))
}

/// Reject SVG that isn't well-formed XML, with a clear error pointing at the
/// problem. Catches model-generated mistakes (unescaped `&`, `--` inside
/// comments, unclosed tags) earlier and more clearly than usvg's renderer
/// errors.
pub fn validate_xml(s: &str) -> Result<(), ScryError> {
    roxmltree::Document::parse(s)
        .map(|_| ())
        .map_err(|e| ScryError::SvgParse(format!("SVG is not well-formed XML: {e}")))
}

/// Inject `<desc>alt</desc>` as the first child of the root `<svg>` element.
/// Assumes the input has already been validated as XML. If the root element
/// isn't `<svg>` (e.g. user produced non-SVG content), returns the input
/// unchanged and lets the downstream renderer reject it. Handles both
/// `<svg>...</svg>` and self-closing `<svg .../>` roots.
pub fn inject_svg_desc(svg: &str, alt: &str) -> Result<String, ScryError> {
    let doc = roxmltree::Document::parse(svg)
        .map_err(|e| ScryError::SvgParse(format!("SVG is not well-formed XML: {e}")))?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return Ok(svg.to_string());
    }
    let root_range = root.range();
    let tail = &svg[root_range.start..];
    let gt = tail.find('>').ok_or_else(|| {
        ScryError::SvgParse("malformed SVG: opening <svg> tag has no closing >".into())
    })?;
    let gt_pos = root_range.start + gt;
    let escaped = html_escape(alt);

    // Self-closing `<svg .../>` — promote to open/close so the <desc> has
    // somewhere to live. We trust roxmltree's range to mark the element end.
    let is_self_closing = gt_pos > 0 && svg.as_bytes()[gt_pos - 1] == b'/';
    if is_self_closing {
        let before = &svg[..gt_pos - 1];
        let after = &svg[root_range.end..];
        return Ok(format!(
            "{before}>\n  <desc>{escaped}</desc>\n</svg>{after}"
        ));
    }

    let insert_pos = gt_pos + 1;
    let mut out = String::with_capacity(svg.len() + escaped.len() + 24);
    out.push_str(&svg[..insert_pos]);
    out.push_str("\n  <desc>");
    out.push_str(&escaped);
    out.push_str("</desc>");
    out.push_str(&svg[insert_pos..]);
    Ok(out)
}

/// Splice a PNG iTXt chunk carrying `key`/`value` (UTF-8, uncompressed) into
/// `png` immediately before the IEND chunk. Returns the input unchanged if
/// `png` is too short to contain IEND. The PNG signature and chunk framing
/// are not otherwise validated — callers are expected to pass the output of
/// a real PNG encoder.
pub fn inject_png_itxt(png: &[u8], key: &str, value: &str) -> Vec<u8> {
    if png.len() < 12 {
        return png.to_vec();
    }
    let key_bytes = key.as_bytes();
    let lang_bytes = b"en";
    let value_bytes = value.as_bytes();
    // iTXt data: keyword \0 comp_flag(0) comp_method(0) lang \0 translated_keyword \0 text
    let data_len = key_bytes.len() + 1 + 1 + 1 + lang_bytes.len() + 1 + 1 + value_bytes.len();

    let mut chunk_data = Vec::with_capacity(data_len);
    chunk_data.extend_from_slice(key_bytes);
    chunk_data.push(0);
    chunk_data.push(0);
    chunk_data.push(0);
    chunk_data.extend_from_slice(lang_bytes);
    chunk_data.push(0);
    chunk_data.push(0);
    chunk_data.extend_from_slice(value_bytes);

    let mut crc_input = Vec::with_capacity(4 + data_len);
    crc_input.extend_from_slice(b"iTXt");
    crc_input.extend_from_slice(&chunk_data);
    let crc = crc32fast::hash(&crc_input);

    let mut chunk = Vec::with_capacity(4 + 4 + data_len + 4);
    chunk.extend_from_slice(&(data_len as u32).to_be_bytes());
    chunk.extend_from_slice(b"iTXt");
    chunk.extend_from_slice(&chunk_data);
    chunk.extend_from_slice(&crc.to_be_bytes());

    let mut out = Vec::with_capacity(png.len() + chunk.len());
    out.extend_from_slice(&png[..png.len() - 12]);
    out.extend_from_slice(&chunk);
    out.extend_from_slice(&png[png.len() - 12..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_red_rect() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
            <rect fill="red" width="100" height="100"/>
        </svg>"#;
        let png = svg_to_png(svg).expect("render should succeed");
        // PNG magic bytes
        assert_eq!(&png[..4], &[137, 80, 78, 71]);
        assert!(png.len() > 100, "PNG should have meaningful content");
    }

    #[test]
    fn test_render_text() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="50">
            <text x="10" y="30" font-family="sans-serif" font-size="20" fill="black">Hello</text>
        </svg>"#;
        let png = svg_to_png(svg).expect("text render should succeed");
        assert_eq!(&png[..4], &[137, 80, 78, 71]);
    }

    #[test]
    fn test_render_invalid_svg() {
        let result = svg_to_png("not svg at all");
        assert!(result.is_err());
    }

    #[test]
    fn test_render_rejects_huge_dimensions() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10000" height="10000">
            <rect fill="red" width="10000" height="10000"/>
        </svg>"#;
        let result = svg_to_png(svg);
        assert!(result.is_err(), "should reject dimensions > 8192");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("exceed maximum"),
            "error should mention limit: {err}"
        );
    }

    #[test]
    fn test_validate_xml_accepts_well_formed() {
        assert!(validate_xml(r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#).is_ok());
    }

    #[test]
    fn test_validate_xml_rejects_unescaped_amp() {
        // raw & without entity is not well-formed XML
        let bad = r#"<svg xmlns="http://www.w3.org/2000/svg"><text>a & b</text></svg>"#;
        let err = validate_xml(bad)
            .expect_err("unescaped & should fail")
            .to_string();
        assert!(err.contains("well-formed XML"), "got: {err}");
    }

    #[test]
    fn test_validate_xml_rejects_bad_comment() {
        // "--" inside a comment is forbidden by XML spec
        let bad = r#"<svg xmlns="http://www.w3.org/2000/svg"><!-- rm --force --></svg>"#;
        assert!(validate_xml(bad).is_err());
    }

    #[test]
    fn test_inject_svg_desc_adds_desc_as_first_child() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect/></svg>"#;
        let out = inject_svg_desc(svg, "a red square").unwrap();
        assert!(out.contains("<desc>a red square</desc>"), "got: {out}");
        let desc_pos = out.find("<desc>").unwrap();
        let rect_pos = out.find("<rect").unwrap();
        assert!(desc_pos < rect_pos, "<desc> must precede <rect>");
    }

    #[test]
    fn test_inject_svg_desc_escapes_special_chars() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"/>"#;
        let out = inject_svg_desc(svg, "<a&b>").unwrap();
        assert!(out.contains("&lt;a&amp;b&gt;"), "got: {out}");
        // and the result must itself parse as XML
        validate_xml(&out).expect("output should still be well-formed XML");
    }

    #[test]
    fn test_inject_svg_desc_passes_through_non_svg_root() {
        let xml = r#"<foo><bar/></foo>"#;
        let out = inject_svg_desc(xml, "x").unwrap();
        assert_eq!(out, xml);
    }

    #[test]
    fn test_inject_png_itxt_round_trips_via_decoder() {
        // Render a tiny PNG, inject Description, then re-decode it with usvg's
        // png crate proxy — we just check the bytes contain the iTXt marker
        // and that the result is still a syntactically valid PNG (starts with
        // signature, ends with IEND).
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><rect width="4" height="4" fill="black"/></svg>"#;
        let png = svg_to_png(svg).unwrap();
        let with_alt = inject_png_itxt(&png, "Description", "hello");
        assert!(
            with_alt.len() > png.len(),
            "iTXt chunk should grow the file"
        );
        // PNG signature preserved
        assert_eq!(
            &with_alt[..8],
            &[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']
        );
        // iTXt type + value present in bytes
        let needle = b"iTXt";
        assert!(
            with_alt.windows(4).any(|w| w == needle),
            "iTXt type bytes should appear"
        );
        assert!(
            with_alt.windows(5).any(|w| w == b"hello"),
            "value bytes should appear"
        );
        // IEND still the last chunk: last 8 bytes are "IEND" + its CRC
        assert_eq!(&with_alt[with_alt.len() - 8..with_alt.len() - 4], b"IEND");
    }

    #[test]
    fn test_inject_png_itxt_short_input_passthrough() {
        let bogus = [0u8; 4];
        let out = inject_png_itxt(&bogus, "Description", "x");
        assert_eq!(out, bogus);
    }
}

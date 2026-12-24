use crate::board::html_escape;
use crate::error::ScryError;
use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use usvg::{FontResolver, fontdb};

/// Compiled in, so a drawing looks the same on every machine and text never
/// disappears for want of a font. See `fonts/LICENSE`.
static EMBEDDED_FONTS: [&[u8]; 4] = [
    include_bytes!("../fonts/DejaVuSans.ttf"),
    include_bytes!("../fonts/DejaVuSans-Bold.ttf"),
    include_bytes!("../fonts/DejaVuSansMono.ttf"),
    include_bytes!("../fonts/DejaVuSansMono-Bold.ttf"),
];
const SANS: &str = "DejaVu Sans";
const MONO: &str = "DejaVu Sans Mono";
/// No serif is embedded: the first of these the system has, else [`SANS`].
const SERIFS: [&str; 4] = [
    "DejaVu Serif",
    "Liberation Serif",
    "Noto Serif",
    "Times New Roman",
];

/// Shared font database loaded once: the embedded fonts, then the system's.
static FONTDB: LazyLock<Arc<fontdb::Database>> = LazyLock::new(|| {
    let mut db = embedded_fonts();
    let embedded = db.len();
    db.load_system_fonts();
    tracing::info!(
        "Loaded {embedded} embedded and {} system font faces",
        db.len() - embedded
    );
    // After loading: fontdb sets the generics from the system's fontconfig,
    // whether or not the fonts it names are installed.
    set_generic_families(&mut db);
    Arc::new(db)
});

pub(crate) fn embedded_fonts() -> fontdb::Database {
    let mut db = fontdb::Database::new();
    for font in EMBEDDED_FONTS {
        db.load_font_source(fontdb::Source::Binary(Arc::new(font)));
    }
    set_generic_families(&mut db);
    db
}

/// The installed family called `name`, as the font spells it: CSS ignores
/// case, fontdb doesn't.
fn find_family<'a>(db: &'a fontdb::Database, name: &str) -> Option<&'a str> {
    let named = |same: &dyn Fn(&str) -> bool| {
        db.faces()
            .flat_map(|f| &f.families)
            .map(|(family, _)| family.as_str())
            .find(|family| same(family))
    };
    named(&|f| f == name).or_else(|| named(&|f| f.eq_ignore_ascii_case(name)))
}

fn set_generic_families(db: &mut fontdb::Database) {
    let serif = SERIFS.into_iter().find_map(|name| find_family(db, name));
    let serif = serif.unwrap_or(SANS).to_string();
    db.set_serif_family(serif);
    db.set_sans_serif_family(SANS);
    db.set_monospace_family(MONO);
    db.set_cursive_family(SANS);
    db.set_fantasy_family(SANS);
}

/// Font resolver built once over the shared database, so each render doesn't
/// re-index every face.
static FONT_RESOLVER: LazyLock<usvg::FontdbResolver> =
    LazyLock::new(|| usvg::FontdbResolver::new(|| FONTDB.clone()));

/// Resolvers that answer with one family whatever they are asked for, by
/// family name. Built on first use, for installed families only.
static STAND_INS: LazyLock<Mutex<HashMap<String, Arc<usvg::FontdbResolver>>>> =
    LazyLock::new(Mutex::default);

/// A resolver whose generic families are all `family`. [`usvg::Font`] can't be
/// built or changed outside usvg, but names that aren't installed fall
/// through to the generics. Its font keys are face positions, which a copy of
/// the database keeps, so [`FONT_RESOLVER`] can load what it picks.
fn stand_in_resolver(family: &str) -> Arc<usvg::FontdbResolver> {
    let mut all = STAND_INS.lock().unwrap_or_else(|e| e.into_inner());
    all.entry(family.to_string())
        .or_insert_with(|| {
            let mut db = (**FONTDB).clone();
            db.set_serif_family(family);
            db.set_sans_serif_family(family);
            db.set_monospace_family(family);
            db.set_cursive_family(family);
            db.set_fantasy_family(family);
            let db = Arc::new(db);
            Arc::new(usvg::FontdbResolver::new(move || db.clone()))
        })
        .clone()
}

/// The installed families behind the generics.
#[derive(Clone, Copy)]
struct Generics<'a> {
    serif: &'a str,
    sans: &'a str,
    mono: &'a str,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Serif,
    Sans,
    Mono,
}

/// What a well-known family is, and the ones with the same character widths
/// (so labels still fit). `None` for a name we don't recognize.
fn known_family(name: &str) -> Option<(Kind, &'static [&'static str])> {
    let name = name.to_lowercase();
    Some(match name.as_str() {
        "arial" | "helvetica" | "helvetica neue" => (Kind::Sans, &["Liberation Sans", "Arimo"]),
        "times" | "times new roman" => (Kind::Serif, &["Liberation Serif", "Tinos"]),
        "courier" | "courier new" => (Kind::Mono, &["Liberation Mono", "Cousine"]),
        "georgia" | "cambria" | "garamond" | "palatino" => (Kind::Serif, &[]),
        "consolas" | "menlo" | "monaco" => (Kind::Mono, &[]),
        n if n.contains("mono") || n.contains("code") => (Kind::Mono, &[]),
        n if n.contains("serif") && !n.contains("sans") => (Kind::Serif, &[]),
        _ => return None,
    })
}

#[derive(Debug, PartialEq)]
enum Choice<'a> {
    /// The list works as written.
    AsWritten,
    /// The font asked for, under the name fontdb knows it by.
    Spelled(&'a str),
    /// Nothing asked for is installed; draw in this family.
    StandIn(&'a str),
}

/// Choose the family for a `font-family` list. `find` looks up an installed
/// family, ignoring case. Names count up to the first generic, which says what
/// to do without them: a stand-in is used ahead of it only if it is the same
/// kind. With no generic, anything unrecognized is sans-serif, which suits
/// diagrams better than usvg's serif.
fn choose<'a>(
    families: &[usvg::FontFamily],
    find: &dyn Fn(&str) -> Option<&'a str>,
    generic: Generics<'a>,
) -> Choice<'a> {
    use usvg::FontFamily::{Monospace, Named, SansSerif, Serif};
    let mut names = Vec::new();
    let mut fallback = None;
    for family in families {
        match family {
            Named(name) => names.push(name.as_str()),
            other => {
                fallback = Some(other);
                break;
            }
        }
    }
    for name in &names {
        if let Some(found) = find(name) {
            return if found == *name {
                Choice::AsWritten
            } else {
                Choice::Spelled(found)
            };
        }
    }
    // The first same-width font for any of the names, of one kind if given.
    let known = || names.iter().filter_map(|name| known_family(name));
    let compatible = |wanted: Option<Kind>| {
        known()
            .filter(|(kind, _)| wanted.is_none_or(|w| w == *kind))
            .find_map(|(_, list)| list.iter().find_map(|name| find(name)))
    };
    if let Some(fallback) = fallback {
        let wanted = match fallback {
            Serif => Kind::Serif,
            SansSerif => Kind::Sans,
            Monospace => Kind::Mono,
            _ => return Choice::AsWritten,
        };
        return compatible(Some(wanted)).map_or(Choice::AsWritten, Choice::StandIn);
    }
    // Without a generic, the first name we recognize sets the kind.
    let kind = known().next().map(|(kind, _)| kind);
    Choice::StandIn(compatible(kind).unwrap_or(match kind {
        Some(Kind::Serif) => generic.serif,
        Some(Kind::Mono) => generic.mono,
        Some(Kind::Sans) | None => generic.sans,
    }))
}

/// The installed face with `c` closest to `font` in style and weight. usvg's
/// own choice is the first in file order, so Japanese came out in "Black".
/// Keys are face positions, as in [`usvg::FontdbResolver`].
fn nearest_fallback(
    db: &fontdb::Database,
    c: char,
    font: &usvg::Font,
    used: &[usvg::FontKey],
) -> Option<usvg::FontKey> {
    let mut faces: Vec<_> = db
        .faces()
        .enumerate()
        .map(|(i, face)| (usvg::FontKey(i as u64), face))
        .filter(|(key, _)| !used.contains(key))
        .collect();
    let (style, stretch) = (font.style().into(), font.stretch().into());
    // Stable, so equals stay in file order.
    faces.sort_by_key(|(_, face)| {
        (
            face.style != style,
            face.stretch != stretch,
            face.weight.0.abs_diff(font.weight()),
        )
    });
    let has_char = |id| {
        db.with_face_data(id, |data, index| {
            let font = skrifa::FontRef::from_index(data, index).ok()?;
            skrifa::charmap::Charmap::new(&font).map(c)
        })
        .flatten()
        .is_some()
    };
    faces
        .into_iter()
        .find(|(_, face)| has_char(face.id))
        .map(|(key, _)| key)
}

/// One render's font choices: the shared resolver, plus stand-ins for fonts
/// that aren't installed, recorded so the model can be told.
#[derive(Default)]
struct RenderFonts {
    notes: Mutex<BTreeSet<String>>,
    /// Characters no font has.
    missing: Mutex<BTreeSet<char>>,
}

impl RenderFonts {
    fn into_notes(self) -> Vec<String> {
        let notes = self.notes.into_inner().unwrap_or_else(|e| e.into_inner());
        let missing = self.missing.into_inner().unwrap_or_else(|e| e.into_inner());
        let mut notes: Vec<String> = notes.into_iter().collect();
        if !missing.is_empty() {
            let some: String = missing.iter().take(20).collect();
            notes.push(format!(
                "No font here has {} of the characters used, so they are not drawn properly: {some}",
                missing.len()
            ));
        }
        notes
    }
}

impl FontResolver for RenderFonts {
    fn select_font(&self, font: &usvg::Font) -> Option<usvg::FontKey> {
        let generic = Generics {
            serif: FONTDB.family_name(&fontdb::Family::Serif),
            sans: SANS,
            mono: MONO,
        };
        let find = |name: &str| find_family(&FONTDB, name);
        let family = match choose(font.families(), &find, generic) {
            Choice::AsWritten => return FONT_RESOLVER.select_font(font),
            Choice::Spelled(family) => return stand_in_resolver(family).select_font(font),
            Choice::StandIn(family) => family,
        };
        // A list with a generic already says what to do without the font.
        let names: Option<Vec<&str>> = font
            .families()
            .iter()
            .map(|f| match f {
                usvg::FontFamily::Named(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        if let Some(names) = names {
            self.notes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(format!(
                    "Font '{}' is not installed; its text is drawn in '{family}'.",
                    names.join(", ")
                ));
        }
        stand_in_resolver(family).select_font(font)
    }

    fn select_fallback(
        &self,
        c: char,
        font: &usvg::Font,
        used: &[usvg::FontKey],
    ) -> Option<usvg::FontKey> {
        let found = nearest_fallback(&FONTDB, c, font, used);
        if found.is_none() {
            let mut missing = self.missing.lock().unwrap_or_else(|e| e.into_inner());
            missing.insert(c);
        }
        found
    }

    fn load(&self, key: usvg::FontKey) -> Option<usvg::FontData> {
        FONT_RESOLVER.load(key)
    }
}

/// Maximum dimension (width or height) for rendered output in pixels.
const MAX_DIMENSION: u32 = 8192;

/// A rendered SVG.
#[derive(Debug)]
pub struct Raster {
    pub png: Vec<u8>,
    /// What was drawn differently than asked, and text that doesn't fit, one
    /// sentence each.
    pub notes: Vec<String>,
}

#[cfg(test)]
fn svg_to_png(svg: &str) -> Result<Vec<u8>, ScryError> {
    rasterize(svg).map(|r| r.png)
}

/// Parse and lay out `svg`, with everything rendering checks for except its
/// size. Also what was swapped or missing among its fonts, one sentence each.
pub(crate) fn parse(svg: &str) -> Result<(usvg::Tree, Vec<String>), ScryError> {
    refuse_entities(svg)?;
    // Used for text with no font-family at all.
    let options = usvg::Options {
        font_family: SANS.to_owned(),
        ..Default::default()
    };
    let refused = Arc::new(AtomicBool::new(false));
    let fonts = RenderFonts::default();
    let resolvers = usvg::Resolvers {
        font: &fonts,
        image_href: guarded_images(refused.clone()),
    };
    let tree = usvg::Tree::from_str(svg, &options, &resolvers)?;
    if refused.load(Ordering::Relaxed) {
        return Err(ScryError::SvgParse(
            "an embedded SVG image declares XML entities or is gzipped, which scry does not \
             load; embed plain SVG without <!ENTITY ...> declarations"
                .into(),
        ));
    }
    // They hold a borrow of `fonts`.
    drop(resolvers);
    Ok((tree, fonts.into_notes()))
}

pub fn rasterize(svg: &str) -> Result<Raster, ScryError> {
    let (tree, mut notes) = parse(svg)?;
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
    let png = pixmap
        .encode_png()
        .map_err(|e| ScryError::Render(e.to_string()))?;
    notes.extend(crate::inspect::check(&tree));
    Ok(Raster { png, notes })
}

/// usvg's image loading, except that an embedded SVG gets the entity check
/// [`parse_svg`] gives the outer one: usvg parses it itself, and would expand
/// them. usvg leaves out an image it can't load without saying so, so
/// `refused` is set for the caller to report.
fn guarded_images(refused: Arc<AtomicBool>) -> usvg::ImageHrefResolver<'static> {
    let load = Arc::new(usvg::ImageHrefResolver::default_data_resolver());
    // The types usvg's data resolver may parse as SVG.
    let check = move |mime: &str, data: &[u8]| {
        let bad = matches!(mime, "image/svg+xml" | "text/plain") && unsafe_embedded_svg(data);
        if bad {
            refused.store(true, Ordering::Relaxed);
        }
        !bad
    };
    let (load_file, check_file) = (load.clone(), check.clone());
    usvg::ImageHrefResolver {
        resolve_data: Box::new(move |mime, data, options, resolvers| {
            check(mime, &data).then(|| load(mime, data, options, resolvers))?
        }),
        // Read once, so what is checked is what is loaded. As text/plain,
        // usvg goes by the content.
        resolve_string: Box::new(move |href, options, resolvers| {
            let path = options.get_abs_path(Path::new(href));
            let data = read_image_file(&path)?;
            check_file("text/plain", &data)
                .then(|| load_file("text/plain", Arc::new(data), options, resolvers))?
        }),
    }
}

/// Largest image file an SVG can link to, in bytes.
const MAX_IMAGE_FILE: u64 = 64 << 20;

/// The contents of a linked image. `None` if it can't be read, is too large,
/// or isn't a regular file: a device or pipe may never end. What is checked is
/// the open file, so swapping the path changes nothing, and opening doesn't
/// wait for a pipe's writer.
fn read_image_file(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_IMAGE_FILE {
        return None;
    }
    let mut data = Vec::new();
    // It may still be growing.
    file.take(MAX_IMAGE_FILE + 1).read_to_end(&mut data).ok()?;
    (data.len() as u64 <= MAX_IMAGE_FILE).then_some(data)
}

/// Whether an embedded document declares entities, or is gzipped (SVGZ), so
/// that we can't tell without unpacking it.
fn unsafe_embedded_svg(data: &[u8]) -> bool {
    let has = |needle: &[u8]| data.windows(needle.len()).any(|w| w == needle);
    data.starts_with(&[0x1f, 0x8b]) || (has(b"<!DOCTYPE") && has(b"<!ENTITY"))
}

/// roxmltree and usvg limit how deeply entity references nest, not how much
/// text they expand to, so one large entity referenced many times can exhaust
/// memory. Declarations can't be written without the literal `<!ENTITY`, so
/// looking for it misses none (and refuses the odd comment that mentions one).
fn refuse_entities(s: &str) -> Result<(), ScryError> {
    if s.contains("<!DOCTYPE") && s.contains("<!ENTITY") {
        return Err(ScryError::SvgParse(
            "SVG declares XML entities (<!ENTITY ...>), which scry does not expand; \
             write the values in place and remove the declarations"
                .into(),
        ));
    }
    Ok(())
}

/// Parse SVG as XML. A DOCTYPE is fine (matplotlib writes one), but not one
/// that declares entities.
fn parse_svg(s: &str) -> Result<roxmltree::Document<'_>, ScryError> {
    refuse_entities(s)?;
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    roxmltree::Document::parse_with_options(s, options)
        .map_err(|e| ScryError::SvgParse(format!("SVG is not well-formed XML: {e}")))
}

/// Reject SVG that isn't well-formed XML, with a clear error pointing at the
/// problem. Catches model-generated mistakes (unescaped `&`, `--` inside
/// comments, unclosed tags) earlier and more clearly than usvg's renderer
/// errors.
pub fn validate_xml(s: &str) -> Result<(), ScryError> {
    parse_svg(s).map(|_| ())
}

/// Inject `<desc>alt</desc>` as the first child of the root `<svg>` element.
/// Assumes the input has already been validated as XML. If the root element
/// isn't `<svg>` (e.g. user produced non-SVG content), returns the input
/// unchanged and lets the downstream renderer reject it. Handles both
/// `<svg>...</svg>` and self-closing `<svg .../>` roots.
pub fn inject_svg_desc(svg: &str, alt: &str) -> Result<String, ScryError> {
    let doc = parse_svg(svg)?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return Ok(svg.to_string());
    }
    let root_range = root.range();
    let tail = &svg[root_range.start..];
    // The first `>` outside a quoted attribute value ends the tag.
    let mut quote = None;
    let end = tail.bytes().position(|b| match quote {
        Some(q) => {
            if b == q {
                quote = None;
            }
            false
        }
        None => {
            if matches!(b, b'"' | b'\'') {
                quote = Some(b);
            }
            b == b'>'
        }
    });
    let gt = end.ok_or_else(|| {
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
    use base64::{Engine, engine::general_purpose::STANDARD};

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

    /// Render `text` with the given `font-family` attribute (or none) on a
    /// transparent canvas and return the alpha channel.
    fn text_alpha(family: Option<&str>, text: &str) -> Vec<u8> {
        let attr = family.map_or(String::new(), |f| format!(r#"font-family="{f}""#));
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="50">
                <text x="10" y="35" {attr} font-size="24" fill="black">{text}</text>
            </svg>"#
        );
        let png = svg_to_png(&svg).expect("text render should succeed");
        let pixmap = tiny_skia::Pixmap::decode_png(&png).expect("decodable PNG");
        pixmap.pixels().iter().map(|p| p.alpha()).collect()
    }

    fn draws(family: Option<&str>) -> bool {
        text_alpha(family, "Hello").iter().any(|&a| a > 0)
    }

    #[test]
    fn test_render_text() {
        let blank: Vec<&str> = [
            "sans-serif",
            "serif",
            "monospace",
            "cursive",
            "fantasy",
            "Arial",
            "Noto Sans",
            "No Such Family",
            "No Such Family, Also Missing",
        ]
        .into_iter()
        .filter(|f| !draws(Some(f)))
        .collect();
        assert!(blank.is_empty(), "drew nothing for font-family {blank:?}");
        assert!(draws(None), "drew nothing with no font-family");
        assert!(draws(Some("")), "drew nothing with an empty font-family");
    }

    #[test]
    fn test_render_monospace_is_fixed_pitch() {
        let right_edge = |s: &str| {
            text_alpha(Some("monospace"), s)
                .iter()
                .enumerate()
                .filter(|&(_, &a)| a > 0)
                .map(|(i, _)| i % 400)
                .max()
                .expect("monospace text drew nothing")
        };
        // Same advance for every glyph, so only side bearings differ.
        let (narrow, wide) = (right_edge("iiiiiiiiii"), right_edge("MMMMMMMMMM"));
        assert!(
            narrow.abs_diff(wide) < 12,
            "not fixed pitch: i ends at {narrow}, M at {wide}"
        );
    }

    #[test]
    fn test_render_glyph_fallback_for_japanese() {
        let has_cjk = FONTDB
            .faces()
            .any(|f| f.families.iter().any(|(n, _)| n.contains("CJK")));
        if !has_cjk {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "SKIPPED: no CJK fonts");
            return;
        }
        // Missing-glyph boxes would look the same in either order.
        assert_ne!(
            text_alpha(Some("sans-serif"), "日本"),
            text_alpha(Some("sans-serif"), "本日")
        );
    }

    const GENERIC: Generics<'static> = Generics {
        serif: "Zed Serif",
        sans: "Zed Sans",
        mono: "Zed Code",
    };

    #[test]
    fn test_choose_family() {
        use Choice::{AsWritten, Spelled, StandIn};
        use usvg::FontFamily::{Cursive, Monospace, Named, SansSerif, Serif};
        let named = |n: &str| Named(n.to_string());
        let pick = |families: &[usvg::FontFamily], have: &[&'static str]| {
            let find = |n: &str| have.iter().find(|h| h.eq_ignore_ascii_case(n)).copied();
            choose(families, &find, GENERIC)
        };
        assert_eq!(pick(&[named("Foo"), named("Bar")], &["Bar"]), AsWritten);
        assert_eq!(pick(&[SansSerif], &[]), AsWritten);
        // Installed, in another case.
        assert_eq!(pick(&[named("arial")], &["Arial"]), Spelled("Arial"));
        assert_eq!(pick(&[SansSerif, named("arial")], &["Arial"]), AsWritten);
        // A generic decides, unless there is a same-width font of its kind.
        let have = &["Liberation Sans"];
        let lib = StandIn("Liberation Sans");
        assert_eq!(pick(&[named("Foo"), Monospace], have), AsWritten);
        assert_eq!(pick(&[named("Arial"), Serif], have), AsWritten);
        assert_eq!(pick(&[named("Arial"), Cursive], have), AsWritten);
        assert_eq!(pick(&[named("Menlo"), SansSerif], have), AsWritten);
        assert_eq!(pick(&[named("Arial"), SansSerif], have), lib);
        assert_eq!(pick(&[named("Arial"), SansSerif], &[]), AsWritten);
        // Any name in the list can bring the same-width font.
        assert_eq!(
            pick(&[named("Menlo"), named("Arial"), SansSerif], have),
            lib
        );
        assert_eq!(
            pick(&[named("Consolas"), named("Courier New")], &["Cousine"]),
            StandIn("Cousine")
        );
        // No generic: same widths, then the same kind, then sans-serif.
        for name in ["Arial", "arial", "Helvetica"] {
            assert_eq!(pick(&[named(name)], have), lib);
            assert_eq!(pick(&[named(name)], &[]), StandIn("Zed Sans"));
        }
        for name in ["Menlo", "Courier New", "Fira Code", "JetBrains Mono"] {
            assert_eq!(pick(&[named(name)], &[]), StandIn("Zed Code"), "{name}");
        }
        for name in ["Georgia", "Times New Roman", "Noto Serif"] {
            assert_eq!(pick(&[named(name)], &[]), StandIn("Zed Serif"), "{name}");
        }
        for name in ["Papyrus", "Noto Sans", "MS Sans Serif"] {
            assert_eq!(pick(&[named(name)], &[]), StandIn("Zed Sans"), "{name}");
        }
    }

    #[test]
    fn test_family_names_ignore_case() {
        let mono = text_alpha(Some("DejaVu Sans Mono"), "Hello");
        assert_eq!(text_alpha(Some("dejavu sans mono"), "Hello"), mono);
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="20"><text y="15" font-family="dejavu sans mono">x</text></svg>"#;
        assert_eq!(rasterize(svg).unwrap().notes, Vec::<String>::new());
    }

    #[test]
    fn test_unknown_font_draws_as_sans_serif_and_says_so() {
        let sans = text_alpha(Some("sans-serif"), "Hello");
        assert_eq!(text_alpha(Some("No Such Family"), "Hello"), sans);
        assert_eq!(text_alpha(None, "Hello"), sans);
        assert_eq!(
            text_alpha(Some("No Such Mono"), "Hello"),
            text_alpha(Some("monospace"), "Hello")
        );
        let notes = |family: &str| {
            let text = format!(r#"<text y="9" font-family="{family}">x</text>"#).repeat(2);
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9">{text}</svg>"#
            );
            rasterize(&svg).unwrap().notes
        };
        let told = notes("No Such Family");
        assert_eq!(told.len(), 1, "once per font: {told:?}");
        assert!(
            told[0].contains("'No Such Family' is not installed"),
            "{told:?}"
        );
        assert!(notes("sans-serif").is_empty());
        assert!(notes("").is_empty(), "{:?}", notes(""));
        assert!(notes("No Such Family, sans-serif").is_empty());
    }

    /// What a machine with no fonts of its own gets.
    #[test]
    fn test_embedded_fonts_stand_alone() {
        let db = embedded_fonts();
        for family in [
            fontdb::Family::Serif,
            fontdb::Family::SansSerif,
            fontdb::Family::Monospace,
            fontdb::Family::Cursive,
            fontdb::Family::Fantasy,
        ] {
            assert!(
                find_family(&db, db.family_name(&family)).is_some(),
                "{family:?}"
            );
        }
        let mono = db.faces().filter(|f| f.monospaced).count();
        assert_eq!((db.len(), mono), (4, 2));

        // Symbols diagrams use are all in the sans itself: usvg never has to
        // ask for a fallback.
        struct Only(usvg::FontdbResolver, Mutex<Vec<char>>);
        impl FontResolver for Only {
            fn select_font(&self, font: &usvg::Font) -> Option<usvg::FontKey> {
                self.0.select_font(font)
            }
            fn select_fallback(
                &self,
                c: char,
                _: &usvg::Font,
                _: &[usvg::FontKey],
            ) -> Option<usvg::FontKey> {
                self.1.lock().unwrap().push(c);
                None
            }
            fn load(&self, key: usvg::FontKey) -> Option<usvg::FontData> {
                self.0.load(key)
            }
        }
        let db = Arc::new(db);
        let only = Only(
            usvg::FontdbResolver::new(move || db.clone()),
            Mutex::default(),
        );
        let lacks = |text: &str| {
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9"><text font-family="sans-serif">{text}</text></svg>"#
            );
            let resolvers = usvg::Resolvers {
                font: &only,
                ..Default::default()
            };
            usvg::Tree::from_str(&svg, &usvg::Options::default(), &resolvers).unwrap();
            std::mem::take(&mut *only.1.lock().unwrap())
        };
        assert_eq!(lacks("→←↑↓↔⇒✓✗■▲●★─│┌≤≥≠≈∞∑√"), []);
        assert_eq!(lacks("日"), ['日'], "the check can fail");
    }

    /// usvg alone takes the first font file with the character, which for
    /// Noto CJK is "Black" whatever weight was asked for.
    #[test]
    fn a_fallback_font_is_the_nearest_weight() {
        let mut cjk: Vec<u16> = FONTDB
            .faces()
            .filter(|f| {
                f.families
                    .iter()
                    .any(|(name, _)| name == "Noto Sans CJK JP")
            })
            .map(|f| f.weight.0)
            .collect();
        cjk.sort_unstable();
        if !(cjk.contains(&400) && cjk.contains(&700) && cjk.contains(&900)) {
            eprintln!("SKIP: needs Noto Sans CJK JP in 400, 700 and 900");
            return;
        }
        let ink = |family: &str, weight: u16| -> u64 {
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="60"><text x="5" y="45" font-size="40" font-family="{family}" font-weight="{weight}">日本語</text></svg>"#
            );
            let png = svg_to_png(&svg).unwrap();
            let pixmap = tiny_skia::Pixmap::decode_png(&png).unwrap();
            pixmap.pixels().iter().map(|p| u64::from(p.alpha())).sum()
        };
        for weight in [400, 700, 900] {
            let (fallback, direct) = (ink("sans-serif", weight), ink("Noto Sans CJK JP", weight));
            assert!(
                fallback.abs_diff(direct) * 50 < direct,
                "weight {weight}: ink {fallback}, but {direct} when asked for by name"
            );
        }
    }

    #[test]
    fn test_a_character_no_font_has_is_reported() {
        // Private use, plane 16.
        let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\">\
                   <text y=\"15\">ok \u{10FFF0}</text></svg>";
        let notes = rasterize(svg).unwrap().notes;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("1 of the characters"), "{notes:?}");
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

    /// What matplotlib writes ahead of its root element.
    const DOCTYPE: &str = r#"<?xml version="1.0" encoding="utf-8" standalone="no"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN"
  "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
"#;

    #[test]
    fn a_doctype_is_accepted_and_alt_text_lands_inside_the_root() {
        for body in [
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"/>"#,
        ] {
            let svg = format!("{DOCTYPE}{body}");
            validate_xml(&svg).expect("a DOCTYPE is fine");
            let out = inject_svg_desc(&svg, "alt words").unwrap();
            assert!(out.starts_with(DOCTYPE), "{out}");
            validate_xml(&out).expect("still well-formed");
            let opt = roxmltree::ParsingOptions {
                allow_dtd: true,
                ..Default::default()
            };
            let doc = roxmltree::Document::parse_with_options(&out, opt).unwrap();
            let first = doc.root_element().first_element_child().unwrap();
            assert_eq!(first.tag_name().name(), "desc", "{out}");
            assert_eq!(first.text(), Some("alt words"));
            svg_to_png(&out).expect("renders");
        }
    }

    #[test]
    fn malformed_xml_after_a_doctype_names_line_and_column() {
        let svg = format!("{DOCTYPE}<svg xmlns=\"http://www.w3.org/2000/svg\">a & b</svg>");
        let err = validate_xml(&svg).unwrap_err().to_string();
        assert!(
            err.contains("well-formed XML") && err.contains("4:"),
            "{err}"
        );
    }

    /// roxmltree caps nesting (billion laughs) but not one large entity
    /// referenced many times, so entity declarations are refused outright.
    #[test]
    fn entity_declarations_are_refused_quickly() {
        let mut laughs = String::from("<!DOCTYPE svg [<!ENTITY a0 \"lol\">");
        for i in 1..10 {
            let refs = format!("&a{};", i - 1).repeat(10);
            laughs.push_str(&format!("<!ENTITY a{i} \"{refs}\">"));
        }
        laughs.push_str("]><svg xmlns=\"http://www.w3.org/2000/svg\">&a9;</svg>");
        // 1 MiB of text, 1000 times over: 1 GiB if expanded.
        let quadratic = format!(
            "<!DOCTYPE svg [<!ENTITY a \"{}\">]><svg xmlns=\"http://www.w3.org/2000/svg\">{}</svg>",
            "x".repeat(1 << 20),
            "&a;".repeat(1000)
        );
        for bomb in [laughs, quadratic] {
            let start = std::time::Instant::now();
            for err in [
                validate_xml(&bomb).unwrap_err().to_string(),
                inject_svg_desc(&bomb, "x").unwrap_err().to_string(),
            ] {
                assert!(err.contains("ENTITY"), "{err}");
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(1));
        }
    }

    #[test]
    fn an_embedded_svg_cannot_expand_entities() {
        let bomb = r#"<!DOCTYPE svg [<!ENTITY a "x">]><svg xmlns="http://www.w3.org/2000/svg" width="5" height="5"><desc>&a;</desc></svg>"#;
        let fine = format!(
            r#"{DOCTYPE}<svg xmlns="http://www.w3.org/2000/svg" width="5" height="5"><rect width="5" height="5"/></svg>"#
        );
        let embed = |href: &str| {
            svg_to_png(&format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><image width="5" height="5" href="{href}"/></svg>"#
            ))
        };
        let data =
            |mime: &str, bytes: &[u8]| format!("data:{mime};base64,{}", STANDARD.encode(bytes));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bomb.svg");
        std::fs::write(&file, bomb).unwrap();
        // An embedded SVG that itself embeds the bomb.
        let nested = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="5" height="5"><image width="5" height="5" href="{}"/></svg>"#,
            data("image/svg+xml", bomb.as_bytes())
        );
        for href in [
            data("image/svg+xml", bomb.as_bytes()),
            data("text/plain", bomb.as_bytes()),
            data("image/svg+xml", &[0x1f, 0x8b, 8, 0]),
            data("image/svg+xml", nested.as_bytes()),
            file.display().to_string(),
        ] {
            let err = embed(&href).expect_err("refused").to_string();
            assert!(err.contains("embedded SVG"), "{err}");
        }
        let png = embed(&data("image/svg+xml", fine.as_bytes())).expect("renders");
        let drawn = tiny_skia::Pixmap::decode_png(&png).unwrap();
        assert!(drawn.pixels().iter().any(|p| p.alpha() > 0), "not drawn");
    }

    #[test]
    fn rasterize_refuses_entities_without_validate_xml() {
        let svg = r#"<!DOCTYPE svg [<!ENTITY a "x">]><svg xmlns="http://www.w3.org/2000/svg" width="5" height="5"><desc>&a;</desc></svg>"#;
        let err = rasterize(svg).unwrap_err().to_string();
        assert!(err.contains("ENTITY"), "{err}");
    }

    #[test]
    fn alt_text_goes_after_a_root_tag_with_gt_in_an_attribute() {
        for (svg, attr) in [
            (
                r#"<svg xmlns="http://www.w3.org/2000/svg" data-a="x > y"><rect/></svg>"#,
                "x > y",
            ),
            (
                r#"<svg xmlns="http://www.w3.org/2000/svg" data-a='"/>'><rect/></svg>"#,
                "\"/>",
            ),
            (
                r#"<svg xmlns="http://www.w3.org/2000/svg" data-a="/>"/>"#,
                "/>",
            ),
        ] {
            let out = inject_svg_desc(svg, "alt words").unwrap();
            let doc = roxmltree::Document::parse(&out).expect(&out);
            let root = doc.root_element();
            assert_eq!(root.attribute("data-a"), Some(attr));
            assert_eq!(
                root.first_element_child().unwrap().text(),
                Some("alt words")
            );
        }
    }

    /// An endless, blocking or huge file must not hang the render or fill
    /// memory.
    #[test]
    fn image_hrefs_must_be_regular_files_of_a_sane_size() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        let huge = dir.path().join("huge");
        let file = std::fs::File::create(&huge).unwrap();
        file.set_len(MAX_IMAGE_FILE + 1).unwrap();
        for path in [Path::new("/dev/zero"), &fifo, &huge] {
            assert!(read_image_file(path).is_none(), "{}", path.display());
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9"><image width="9" height="9" href="{}"/></svg>"#,
                path.display()
            );
            let (sent, done) = std::sync::mpsc::channel();
            std::thread::spawn(move || sent.send(rasterize(&svg).is_ok()));
            assert_eq!(
                done.recv_timeout(std::time::Duration::from_secs(2)),
                Ok(true),
                "{} is left out",
                path.display()
            );
        }
        file.set_len(5).unwrap();
        assert_eq!(read_image_file(&huge), Some(vec![0; 5]));
    }

    #[test]
    fn image_files_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let inner = r#"<svg xmlns="http://www.w3.org/2000/svg" width="5" height="5"><rect width="5" height="5"/></svg>"#;
        std::fs::write(dir.path().join("i.svg"), inner).unwrap();
        std::fs::write(dir.path().join("i.png"), svg_to_png(inner).unwrap()).unwrap();
        std::fs::write(dir.path().join("doctype.svg"), format!("{DOCTYPE}{inner}")).unwrap();
        image::RgbImage::from_pixel(5, 5, image::Rgb([200, 0, 0]))
            .save(dir.path().join("i.jpg"))
            .unwrap();
        for file in ["i.svg", "doctype.svg", "i.png", "i.jpg"] {
            let href = dir.path().join(file);
            let png = svg_to_png(&format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9"><image width="5" height="5" href="{}"/></svg>"#,
                href.display()
            ))
            .unwrap();
            let drawn = tiny_skia::Pixmap::decode_png(&png).unwrap();
            assert!(
                drawn.pixels().iter().any(|p| p.alpha() > 0),
                "{file} not drawn"
            );
        }
    }
}

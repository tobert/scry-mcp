//! Display outputs, made ready for a tool result and the archive.
//!
//! A cell's worker sends what it displayed as [`DisplayItem`]s: one per
//! displayed object, with every representation (MIME type) it offered. Here,
//! in the server, each representation becomes an [`Output`]:
//!
//! - SVG is checked to be well-formed XML. An item that offers SVG but no
//!   PNG/JPEG gets a PNG rendering (scry's renderer, off the async threads).
//! - PNG and JPEG are decoded in full (within resource limits) and
//!   measured; one that doesn't decode is archived but never shown, and
//!   doesn't keep its item's SVG from being rendered instead.
//! - Every representation gets a file name in the notebook's archive
//!   (`<cell>-<k>.<ext>`; a rendering is `<cell>-<k>.svg.png`).
//! - At most one image per item is shown inline: the item's own PNG/JPEG,
//!   or the rendering of its SVG. Items without one show their best text
//!   (Markdown, then LaTeX, JSON, plain). HTML is kept, never shown.
//! - Inline images fit a budget ([`Budget`]): one over the per-image limit
//!   is downscaled until it fits, and images past the per-response limits
//!   are left out. Either way the output's note says what happened and where
//!   the full image is.

use crate::exec::{DisplayItem, DisplayKind};
use crate::render;
use std::io::Cursor;
use std::path::PathBuf;

/// Largest image (encoded bytes) a result carries inline. kaijutsu, and
/// other clients, refuse bigger ones.
pub const MAX_INLINE_IMAGE_BYTES: usize = 5 << 20;
/// Most image bytes one result carries inline, all images together.
pub const MAX_INLINE_TOTAL_BYTES: usize = 12 << 20;
/// Most images one result carries inline.
pub const MAX_INLINE_IMAGES: usize = 8;
/// Longest text output shown in a result (the archive has all of it).
pub const MAX_INLINE_TEXT: usize = 64 << 10;

/// Inline limits for one result.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub per_image: usize,
    pub total: usize,
    pub images: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            per_image: MAX_INLINE_IMAGE_BYTES,
            total: MAX_INLINE_TOTAL_BYTES,
            images: MAX_INLINE_IMAGES,
        }
    }
}

/// One representation of one displayed object.
#[derive(Debug, Clone)]
pub struct Output {
    /// Which displayed object (1-based, display order).
    pub index: usize,
    pub kind: DisplayKind,
    pub mime: String,
    /// The representation as sent (text as UTF-8).
    pub data: Vec<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// scry's PNG rendering of the item's SVG.
    pub rendered: bool,
    /// File name in the notebook's `outputs/` dir.
    pub file: String,
    /// Set once saved to the archive.
    pub archive_path: Option<PathBuf>,
    /// Shown in the result: as an image block, or as the item's text.
    pub inline: bool,
    /// What the result carries inline when it isn't `data` (a downscaled
    /// image).
    pub inline_data: Option<Vec<u8>>,
    pub note: Option<String>,
    /// A usable image (decoded) or well-formed SVG.
    valid: bool,
}

impl Output {
    /// A published board's PNG, for the inline budget.
    pub fn board_png(png: Vec<u8>, (w, h): (u32, u32), archive_path: Option<PathBuf>) -> Self {
        Self {
            index: 0,
            kind: DisplayKind::Display,
            mime: "image/png".into(),
            data: png,
            width: Some(w),
            height: Some(h),
            rendered: true,
            file: String::new(),
            archive_path,
            inline: true,
            inline_data: None,
            note: None,
            valid: true,
        }
    }

    pub fn is_image(&self) -> bool {
        matches!(self.mime.as_str(), "image/png" | "image/jpeg")
    }

    pub fn is_text(&self) -> bool {
        !self.is_image()
    }

    /// The text, for text types.
    pub fn text(&self) -> Option<&str> {
        if self.is_text() {
            std::str::from_utf8(&self.data).ok()
        } else {
            None
        }
    }

    /// What the result shows inline for an image.
    pub fn inline_bytes(&self) -> &[u8] {
        self.inline_data.as_deref().unwrap_or(&self.data)
    }

    fn add_note(&mut self, note: impl Into<String>) {
        let note = note.into();
        self.note = Some(match self.note.take() {
            Some(old) => format!("{old} {note}"),
            None => note,
        });
    }
}

fn extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/svg+xml" => "svg",
        "text/markdown" => "md",
        "text/latex" => "tex",
        "application/json" => "json",
        "text/html" => "html",
        _ => "txt",
    }
}

/// Text types in the order an item's text is chosen to show.
const TEXT_PREFERENCE: &[&str] = &[
    "text/markdown",
    "text/latex",
    "application/json",
    "text/plain",
];

pub fn image_dimensions(bytes: &[u8], mime: &str) -> Result<(u32, u32), String> {
    let format = match mime {
        "image/png" => image::ImageFormat::Png,
        _ => image::ImageFormat::Jpeg,
    };
    image::ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|e| e.to_string())
}

/// Largest width or height of a displayed raster scry decodes.
const MAX_DECODE_SIDE: u32 = 32768;

/// Decode a displayed PNG or JPEG fully (reading its header isn't enough:
/// the pixel data can be truncated or corrupt), within resource limits.
/// Returns its size.
pub fn decode_image(bytes: &[u8], mime: &str) -> Result<(u32, u32), String> {
    let format = match mime {
        "image/png" => image::ImageFormat::Png,
        _ => image::ImageFormat::Jpeg,
    };
    let mut limits = image::Limits::default(); // 512 MiB of allocations
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let img = reader.decode().map_err(|e| e.to_string())?;
    Ok((img.width(), img.height()))
}

/// Turn a cell's display items into outputs: validate, measure, render
/// SVG-only items, name files, and choose what each item shows. Blocking
/// (renders SVG): call from `spawn_blocking`.
pub fn prepare(cell: u64, items: Vec<DisplayItem>) -> Vec<Output> {
    let mut outputs = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        let index = i + 1;
        let first = outputs.len();
        // Every raster decoded once, here: an item with a usable one shows
        // that, and its SVG is only archived.
        let decoded: Vec<Option<Result<(u32, u32), String>>> = item
            .data
            .iter()
            .map(|d| {
                matches!(d.mime.as_str(), "image/png" | "image/jpeg").then(|| {
                    // The same bytes `data` gets below.
                    let bytes = match (&d.text, &d.bytes) {
                        (Some(t), _) => t.as_bytes(),
                        (None, Some(b)) => b.as_slice(),
                        (None, None) => &[],
                    };
                    decode_image(bytes, &d.mime)
                })
            })
            .collect();
        let has_raster = decoded.iter().any(|d| matches!(d, Some(Ok(_))));
        for (d, decoded) in item.data.into_iter().zip(decoded) {
            let data = match (d.text, d.bytes) {
                (Some(t), _) => t.into_bytes(),
                (None, Some(b)) => b,
                (None, None) => Vec::new(),
            };
            let mut out = Output {
                index,
                kind: item.kind,
                file: format!("{cell}-{index}.{}", extension(&d.mime)),
                mime: d.mime,
                data,
                width: None,
                height: None,
                rendered: false,
                archive_path: None,
                inline: false,
                inline_data: None,
                note: None,
                valid: true,
            };
            match out.mime.as_str() {
                "image/png" | "image/jpeg" => match decoded.expect("rasters were decoded") {
                    Ok((w, h)) => (out.width, out.height) = (Some(w), Some(h)),
                    Err(e) => {
                        out.valid = false;
                        out.add_note(format!("Not a valid {} ({e}); not shown.", out.mime));
                    }
                },
                "image/svg+xml" => {
                    let svg = String::from_utf8_lossy(&out.data).into_owned();
                    match render::validate_xml(&svg) {
                        Err(e) => {
                            out.valid = false;
                            out.add_note(format!("{e}; not rendered."));
                        }
                        Ok(()) if !has_raster => match render::rasterize(&svg) {
                            Ok(render::Raster { png, notes }) => {
                                let (w, h) = image_dimensions(&png, "image/png")
                                    .expect("our own renderer writes valid PNG");
                                out.add_note("Shown as its PNG rendering.");
                                for note in notes {
                                    out.add_note(note);
                                }
                                outputs.push(out);
                                outputs.push(Output {
                                    index,
                                    kind: item.kind,
                                    mime: "image/png".into(),
                                    file: format!("{cell}-{index}.svg.png"),
                                    data: png,
                                    width: Some(w),
                                    height: Some(h),
                                    rendered: true,
                                    archive_path: None,
                                    inline: false,
                                    inline_data: None,
                                    note: Some("scry's rendering of the SVG.".into()),
                                    valid: true,
                                });
                                continue;
                            }
                            Err(e) => {
                                out.valid = false;
                                out.add_note(format!("SVG render failed: {e}; not shown."));
                            }
                        },
                        Ok(()) => {}
                    }
                }
                _ if std::str::from_utf8(&out.data).is_err() => {
                    out.valid = false;
                    out.add_note(format!(
                        "Not valid UTF-8, so not shown as {} (the bytes are archived).",
                        out.mime
                    ));
                }
                _ => {}
            }
            outputs.push(out);
        }
        // What this item shows: one valid image, else its best text.
        let item_outputs = &mut outputs[first..];
        if let Some(img) = item_outputs.iter_mut().find(|o| o.is_image() && o.valid) {
            img.inline = true;
        } else {
            for mime in TEXT_PREFERENCE {
                if let Some(t) = item_outputs.iter_mut().find(|o| o.mime == *mime && o.valid) {
                    t.inline = true;
                    break;
                }
            }
        }
        for o in item_outputs.iter_mut() {
            if o.mime == "text/html" {
                o.add_note("HTML is archived, not shown.");
            }
        }
    }
    outputs
}

/// Downscale `bytes` (PNG or JPEG) until it encodes within `limit` bytes.
/// Returns the new image and its size.
fn downscale(bytes: &[u8], mime: &str, limit: usize) -> Result<(Vec<u8>, u32, u32), String> {
    let format = match mime {
        "image/png" => image::ImageFormat::Png,
        _ => image::ImageFormat::Jpeg,
    };
    let img = image::load_from_memory_with_format(bytes, format).map_err(|e| e.to_string())?;
    let (mut w, mut h) = (img.width(), img.height());
    // Bytes scale with area; aim a little under, and shrink further if a
    // pass still doesn't fit.
    let mut scale = ((limit as f64 / bytes.len() as f64).sqrt() * 0.9).min(0.95);
    for _ in 0..8 {
        w = ((img.width() as f64 * scale) as u32).max(1);
        h = ((img.height() as f64 * scale) as u32).max(1);
        // `resize` keeps the aspect ratio within w x h.
        let small = img.resize(w, h, image::imageops::FilterType::Triangle);
        (w, h) = (small.width(), small.height());
        let mut out = Cursor::new(Vec::new());
        match format {
            image::ImageFormat::Png => small
                .write_to(&mut out, image::ImageFormat::Png)
                .map_err(|e| e.to_string())?,
            _ => {
                let rgb = small.to_rgb8();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
                    .encode_image(&rgb)
                    .map_err(|e| e.to_string())?
            }
        }
        let out = out.into_inner();
        if out.len() <= limit {
            return Ok((out, w, h));
        }
        scale *= 0.7;
    }
    Err(format!("still over {limit} bytes at {w}x{h}"))
}

fn mib(bytes: usize) -> String {
    format!("{:.1} MiB", bytes as f64 / (1 << 20) as f64)
}

/// Where the full output is, for notes.
fn where_kept(path: Option<&PathBuf>) -> String {
    match path {
        Some(p) => format!("the full image is archived at {}", p.display()),
        None => "this instance has no archive, so the full image is not kept".into(),
    }
}

/// Fit the inline images in `outputs` into `budget`: downscale an image
/// over the per-image limit, and leave out images past the count or total.
/// Text outputs over [`MAX_INLINE_TEXT`] are noted (the result shows the
/// start). Call after archiving, so notes can name the files. Blocking.
pub fn apply_budget(outputs: &mut [Output], budget: Budget, used: &mut Usage) {
    for o in outputs.iter_mut() {
        if !o.inline {
            continue;
        }
        if o.is_text() {
            if o.data.len() > MAX_INLINE_TEXT {
                let kept = match &o.archive_path {
                    Some(p) => format!("the whole text is archived at {}", p.display()),
                    None => "this instance has no archive, so the rest is not kept".into(),
                };
                o.add_note(format!(
                    "Shown truncated to its first {} KiB of {} bytes; {kept}.",
                    MAX_INLINE_TEXT >> 10,
                    o.data.len()
                ));
            }
            continue;
        }
        fit_image(o, budget, used);
    }
}

/// Bytes and images already shown inline in one result.
#[derive(Debug, Default, Clone, Copy)]
pub struct Usage {
    pub bytes: usize,
    pub images: usize,
}

/// Fit one inline image into what's left of `budget`, or leave it out.
pub fn fit_image(o: &mut Output, budget: Budget, used: &mut Usage) {
    let note_before = o.note.clone();
    if used.images >= budget.images {
        o.inline = false;
        o.add_note(format!(
            "Not shown inline: a result shows at most {} images; {}.",
            budget.images,
            where_kept(o.archive_path.as_ref())
        ));
        return;
    }
    if o.data.len() > budget.per_image {
        let (w, h) = (o.width.unwrap_or(0), o.height.unwrap_or(0));
        match downscale(&o.data, &o.mime, budget.per_image) {
            Ok((small, sw, sh)) => {
                o.add_note(format!(
                    "Downscaled for the inline result from {w}x{h} ({}) to {sw}x{sh} ({}) to \
                     fit the {} per-image limit; {}.",
                    mib(o.data.len()),
                    mib(small.len()),
                    mib(budget.per_image),
                    where_kept(o.archive_path.as_ref())
                ));
                o.inline_data = Some(small);
            }
            Err(e) => {
                o.inline = false;
                o.add_note(format!(
                    "Not shown inline: {w}x{h} ({}) is over the {} per-image limit and \
                     could not be downscaled ({e}); {}.",
                    mib(o.data.len()),
                    mib(budget.per_image),
                    where_kept(o.archive_path.as_ref())
                ));
                return;
            }
        }
    }
    let size = o.inline_bytes().len();
    if used.bytes + size > budget.total {
        o.inline = false;
        o.inline_data = None;
        // Nothing is shown, so a note about downscaling it would mislead.
        o.note = note_before;
        o.add_note(format!(
            "Not shown inline: the result already carries {} of images (limit {}); {}.",
            mib(used.bytes),
            mib(budget.total),
            where_kept(o.archive_path.as_ref())
        ));
        return;
    }
    used.bytes += size;
    used.images += 1;
}

/// The first `max` bytes of `s`, on a char boundary.
pub fn truncate_text(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::MimeData;

    fn png(w: u32, h: u32, noisy: bool) -> Vec<u8> {
        let mut img = image::RgbImage::new(w, h);
        let mut seed: u32 = 12345;
        for p in img.pixels_mut() {
            if noisy {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let v = seed.to_le_bytes();
                *p = image::Rgb([v[0], v[1], v[2]]);
            } else {
                *p = image::Rgb([200, 30, 30]);
            }
        }
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn item(kind: DisplayKind, data: Vec<MimeData>) -> DisplayItem {
        DisplayItem { kind, data }
    }

    const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="20" height="10"/></svg>"#;

    #[test]
    fn svg_only_items_get_a_rendering_shown_inline() {
        let out = prepare(
            3,
            vec![item(
                DisplayKind::Display,
                vec![
                    MimeData::text("image/svg+xml", SVG),
                    MimeData::text("text/plain", "<Drawing>"),
                ],
            )],
        );
        let mimes: Vec<_> = out
            .iter()
            .map(|o| (o.mime.as_str(), o.file.as_str(), o.inline))
            .collect();
        assert_eq!(
            mimes,
            [
                ("image/svg+xml", "3-1.svg", false),
                ("image/png", "3-1.svg.png", true),
                ("text/plain", "3-1.txt", false),
            ]
        );
        assert_eq!((out[1].width, out[1].height), (Some(20), Some(10)));
        assert!(out[1].rendered);
    }

    #[test]
    fn native_raster_wins_and_svg_is_not_rendered() {
        let out = prepare(
            1,
            vec![item(
                DisplayKind::Result,
                vec![
                    MimeData::text("image/svg+xml", SVG),
                    MimeData::bytes("image/png", png(4, 3, false)),
                    MimeData::text("text/plain", "<Figure>"),
                ],
            )],
        );
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|o| !o.rendered));
        let shown: Vec<_> = out.iter().filter(|o| o.inline).map(|o| &o.mime).collect();
        assert_eq!(shown, ["image/png"]);
    }

    #[test]
    fn a_doctype_svg_beside_a_png_shows_the_png_without_a_note() {
        let svg = format!(
            "<!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \
             \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\">\n{SVG}"
        );
        let out = prepare(
            1,
            vec![item(
                DisplayKind::Result,
                vec![
                    MimeData::text("image/svg+xml", &svg),
                    MimeData::bytes("image/png", png(4, 3, false)),
                ],
            )],
        );
        assert!(
            out.iter().all(|o| o.note.is_none() && !o.rendered),
            "{out:#?}"
        );
        let shown: Vec<_> = out.iter().filter(|o| o.inline).map(|o| &o.mime).collect();
        assert_eq!(shown, ["image/png"]);
    }

    /// A PNG whose header is fine but whose pixel data is cut short: its
    /// size can be read, but it doesn't decode. It must not be shown, nor
    /// stop the item's SVG from being rendered and shown instead.
    #[test]
    fn a_raster_that_does_not_decode_falls_back_to_the_svg() {
        let good = png(64, 64, true);
        let cut = good[..good.len() / 2].to_vec();
        assert!(
            image_dimensions(&cut, "image/png").is_ok(),
            "the header survives"
        );
        let out = prepare(
            1,
            vec![item(
                DisplayKind::Result,
                vec![
                    MimeData::text("image/svg+xml", SVG),
                    MimeData::bytes("image/png", cut),
                ],
            )],
        );
        let shown: Vec<_> = out
            .iter()
            .filter(|o| o.inline)
            .map(|o| (o.mime.as_str(), o.rendered))
            .collect();
        assert_eq!(shown, [("image/png", true)], "{out:#?}");
        let bad = out
            .iter()
            .find(|o| o.mime == "image/png" && !o.rendered)
            .unwrap();
        assert!(!bad.inline);
        assert!(
            bad.note
                .as_deref()
                .unwrap()
                .contains("Not a valid image/png"),
            "{bad:?}"
        );
    }

    #[test]
    fn text_items_show_the_preferred_text_and_never_html() {
        let out = prepare(
            2,
            vec![item(
                DisplayKind::Result,
                vec![
                    MimeData::text("text/html", "<table></table>"),
                    MimeData::text("text/latex", "$x^2$"),
                    MimeData::text("text/plain", "x**2"),
                ],
            )],
        );
        let shown: Vec<_> = out.iter().filter(|o| o.inline).map(|o| &o.mime).collect();
        assert_eq!(shown, ["text/latex"]);
        assert!(out[0].note.as_deref().unwrap().contains("HTML is archived"));
        assert_eq!(out[0].file, "2-1.html");
    }

    #[test]
    fn invalid_images_and_svg_are_noted_not_shown() {
        let out = prepare(
            1,
            vec![
                item(
                    DisplayKind::Display,
                    vec![
                        MimeData::bytes("image/png", b"not a png".to_vec()),
                        MimeData::text("text/plain", "p"),
                    ],
                ),
                item(
                    DisplayKind::Display,
                    vec![
                        MimeData::text("image/svg+xml", "<svg><text>Q&A</text></svg>"),
                        MimeData::text("text/plain", "s"),
                    ],
                ),
            ],
        );
        assert!(
            out[0]
                .note
                .as_deref()
                .unwrap()
                .contains("Not a valid image/png")
        );
        assert!(!out[0].inline);
        assert!(out[1].inline, "falls back to its text");
        assert!(
            out[2].note.as_deref().unwrap().contains("well-formed"),
            "{:?}",
            out[2].note
        );
        assert!(out[3].inline);
    }

    #[test]
    fn an_invalid_raster_does_not_stop_the_svg_rendering() {
        let out = prepare(
            1,
            vec![item(
                DisplayKind::Display,
                vec![
                    MimeData::text("image/svg+xml", SVG),
                    MimeData::bytes("image/png", b"junk".to_vec()),
                ],
            )],
        );
        let shown: Vec<_> = out
            .iter()
            .filter(|o| o.inline)
            .map(|o| o.file.as_str())
            .collect();
        assert_eq!(shown, ["1-1.svg.png"], "{out:#?}");
    }

    #[test]
    fn text_that_is_not_utf8_is_noted_not_shown_empty() {
        let out = prepare(
            1,
            vec![item(
                DisplayKind::Display,
                vec![
                    MimeData::bytes("text/markdown", vec![0xff, 0xfe]),
                    MimeData::text("text/plain", "fallback"),
                ],
            )],
        );
        assert!(!out[0].inline);
        assert!(out[0].note.as_deref().unwrap().contains("Not valid UTF-8"));
        assert!(out[1].inline, "the next text is shown instead");
    }

    #[test]
    fn a_downscaled_image_left_out_for_the_total_has_no_downscale_note() {
        let mut out = prepare(
            1,
            vec![item(
                DisplayKind::Display,
                vec![MimeData::bytes("image/png", png(600, 600, true))],
            )],
        );
        let budget = Budget {
            per_image: 200_000,
            total: 1000,
            ..Budget::default()
        };
        apply_budget(&mut out, budget, &mut Usage::default());
        let note = out[0].note.as_deref().unwrap();
        assert!(!out[0].inline);
        assert!(!note.contains("Downscaled"), "{note}");
        assert!(note.contains("Not shown inline"), "{note}");
    }

    #[test]
    fn oversized_images_are_downscaled_with_a_note() {
        let big = png(600, 600, true);
        assert!(big.len() > 200_000, "{}", big.len());
        let mut out = prepare(
            1,
            vec![item(
                DisplayKind::Display,
                vec![MimeData::bytes("image/png", big.clone())],
            )],
        );
        let budget = Budget {
            per_image: 200_000,
            ..Budget::default()
        };
        let mut used = Usage::default();
        apply_budget(&mut out, budget, &mut used);
        let o = &out[0];
        assert!(o.inline);
        let small = o.inline_data.as_ref().expect("downscaled");
        assert!(small.len() <= 200_000, "{}", small.len());
        assert_eq!(o.data, big, "the archived original is untouched");
        let note = o.note.as_deref().unwrap();
        assert!(
            note.contains("Downscaled") && note.contains("600x600"),
            "{note}"
        );
        assert!(note.contains("no archive"), "{note}");
        let (w, h) = image_dimensions(small, "image/png").unwrap();
        assert!(w < 600 && w == h, "{w}x{h}");
    }

    #[test]
    fn images_past_the_count_or_total_are_omitted_with_a_note() {
        let items = (0..3)
            .map(|_| {
                item(
                    DisplayKind::Display,
                    vec![MimeData::bytes("image/png", png(8, 8, false))],
                )
            })
            .collect();
        let mut out = prepare(1, items);
        out[2].archive_path = Some(PathBuf::from("/state/notebooks/n/outputs/1-3.png"));
        let budget = Budget {
            images: 2,
            ..Budget::default()
        };
        let mut used = Usage::default();
        apply_budget(&mut out, budget, &mut used);
        assert!(out[0].inline && out[1].inline && !out[2].inline);
        let note = out[2].note.as_deref().unwrap();
        assert!(note.contains("at most 2 images"), "{note}");
        assert!(
            note.contains("/state/notebooks/n/outputs/1-3.png"),
            "{note}"
        );

        let mut out = prepare(
            1,
            vec![
                item(
                    DisplayKind::Display,
                    vec![MimeData::bytes("image/png", png(8, 8, false))],
                ),
                item(
                    DisplayKind::Display,
                    vec![MimeData::bytes("image/png", png(8, 8, false))],
                ),
            ],
        );
        let total = out[0].data.len() + out[1].data.len() - 1;
        let mut used = Usage::default();
        apply_budget(
            &mut out,
            Budget {
                total,
                ..Budget::default()
            },
            &mut used,
        );
        assert!(out[0].inline && !out[1].inline);
        assert!(out[1].note.as_deref().unwrap().contains("already carries"));
    }
}

//! Keeps a printed page clear of the edges.
//!
//! "Microsoft Print To PDF" has no border a printer cannot reach, so a program
//! may draw right up to the paper's edge, and browsers print a PDF at its actual
//! size. A real printer then cuts the outer few millimetres off. A page that
//! draws there is made a little smaller, as vectors, on the same paper; a page
//! with a border of its own is left exactly as it is.

use std::collections::BTreeMap;

use lopdf::content::Content;
use lopdf::{dictionary, Dictionary, Document, LoadOptions, Object, ObjectId, Stream};

/// What printers cannot reach, with a little to spare: 5 mm in points.
const BORDER: f32 = 14.17;
/// Larger documents are left as they are: working on one takes several times its
/// size.
pub const MAX_BYTES: usize = 32 * 1024 * 1024;
/// The most one page's drawing commands, or anything else packed, may unpack to.
const MAX_UNPACKED: usize = 4 * 1024 * 1024;

/// `pdf` with its pages inside the border, or `None` to use it as it is: it
/// already fits, or it is nothing this can safely change.
pub fn inside_border(pdf: &[u8]) -> Option<Vec<u8>> {
    if pdf.len() > MAX_BYTES {
        return None;
    }
    // A job that trips the reader up is still a job to print.
    std::panic::catch_unwind(|| fit(pdf)).ok().flatten()
}

fn fit(pdf: &[u8]) -> Option<Vec<u8>> {
    let mut doc = Document::load_mem_with_options(pdf, LoadOptions::with_max_decompressed_size(MAX_UNPACKED)).ok()?;
    if doc.is_encrypted() {
        return None;
    }
    let mut pages = Vec::new();
    let mut scale: f32 = 1.0;
    for (_, id) in doc.get_pages() {
        let paper = media_box(&doc, id)?;
        let Some(ink) = ink(&doc, id)? else { continue };
        // Only what is on the paper can be cut off.
        let ink = ink.within(paper);
        let room = paper.shrunk(BORDER);
        if ink.0 >= room.0 - 0.1 && ink.1 >= room.1 - 0.1 && ink.2 <= room.2 + 0.1 && ink.3 <= room.3 + 0.1 {
            continue;
        }
        scale = scale.min((room.2 - room.0) / (ink.2 - ink.0)).min((room.3 - room.1) / (ink.3 - ink.1));
        pages.push((id, paper, ink));
    }
    if pages.is_empty() || scale < 0.85 {
        return None;
    }
    for (id, paper, ink) in pages {
        // Shrunk about the middle of the paper, then moved only as far as needed.
        let (cx, cy) = ((paper.0 + paper.2) / 2.0, (paper.1 + paper.3) / 2.0);
        let (dx, dy) = (cx * (1.0 - scale), cy * (1.0 - scale));
        let room = paper.shrunk(BORDER);
        let nudge = |low: f32, high: f32, from: f32, to: f32| {
            if low < from {
                from - low
            } else if high > to {
                to - high
            } else {
                0.0
            }
        };
        let dx = dx + nudge(ink.0 * scale + dx, ink.2 * scale + dx, room.0, room.2);
        let dy = dy + nudge(ink.1 * scale + dy, ink.3 * scale + dy, room.1, room.3);
        let before = format!("q {scale:.5} 0 0 {scale:.5} {dx:.3} {dy:.3} cm\n");
        let before = doc.add_object(Stream::new(dictionary! {}, before.into_bytes()));
        let after = doc.add_object(Stream::new(dictionary! {}, b"\nQ\n".to_vec()));
        let mut contents = vec![Object::Reference(before)];
        contents.extend(doc.get_page_contents(id).into_iter().map(Object::Reference));
        contents.push(Object::Reference(after));
        doc.get_dictionary_mut(id).ok()?.set("Contents", contents);
    }
    let mut out = Vec::with_capacity(pdf.len() + 1024);
    doc.save_to(&mut out).ok()?;
    Some(out)
}

/// Left, bottom, right, top, in points.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area(f32, f32, f32, f32);

impl Area {
    fn shrunk(self, by: f32) -> Area {
        Area(self.0 + by, self.1 + by, self.2 - by, self.3 - by)
    }

    fn within(self, outer: Area) -> Area {
        Area(self.0.max(outer.0), self.1.max(outer.1), self.2.min(outer.2), self.3.min(outer.3))
    }
}

/// `[a b c d e f]`: x' = ax + cy + e, y' = bx + dy + f.
#[derive(Clone, Copy)]
struct Matrix([f32; 6]);

impl Matrix {
    const UNIT: Matrix = Matrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    /// This first, then `next`.
    fn then(self, next: Matrix) -> Matrix {
        let (m, n) = (self.0, next.0);
        Matrix([
            m[0] * n[0] + m[1] * n[2],
            m[0] * n[1] + m[1] * n[3],
            m[2] * n[0] + m[3] * n[2],
            m[2] * n[1] + m[3] * n[3],
            m[4] * n[0] + m[5] * n[2] + n[4],
            m[4] * n[1] + m[5] * n[3] + n[5],
        ])
    }

    fn at(self, x: f32, y: f32) -> (f32, f32) {
        let m = self.0;
        (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
    }
}

fn number(object: &Object) -> f32 {
    object.as_float().unwrap_or(0.0)
}

/// The paper, which a page may take from the pages above it.
fn media_box(doc: &Document, page: ObjectId) -> Option<Area> {
    let mut dict = doc.get_dictionary(page).ok()?;
    for _ in 0..16 {
        if let Ok(found) = dict.get(b"MediaBox") {
            let values: Vec<f32> = doc.dereference(found).ok()?.1.as_array().ok()?.iter().map(number).collect();
            let [a, b, c, d] = values[..] else { return None };
            return Some(Area(a.min(c), b.min(d), a.max(c), b.max(d)));
        }
        dict = doc.get_dictionary(dict.get(b"Parent").ok()?.as_reference().ok()?).ok()?;
    }
    None
}

/// How far a font's glyphs move on, in thousandths of the size.
struct Font {
    /// Two bytes to a glyph.
    wide: bool,
    widths: BTreeMap<u32, f32>,
    other: f32,
}

impl Font {
    fn read(doc: &Document, font: &Dictionary) -> Font {
        let get = |dict: &Dictionary, key: &[u8]| dict.get(key).ok().and_then(|o| doc.dereference(o).ok()).map(|(_, o)| o.clone());
        let wide = font.get(b"Subtype").ok().and_then(|s| s.as_name().ok()) == Some(b"Type0");
        let mut widths = BTreeMap::new();
        let mut other = if wide { 1000.0 } else { 600.0 };
        if wide {
            let below = get(font, b"DescendantFonts").and_then(|a| a.as_array().ok()?.first().cloned());
            if let Some(below) = below.and_then(|o| doc.dereference(&o).ok()?.1.as_dict().ok().cloned()) {
                other = get(&below, b"DW").map_or(other, |o| number(&o));
                let list = get(&below, b"W").and_then(|a| a.as_array().ok().cloned()).unwrap_or_default();
                // Either `first [width...]` or `first last width`.
                let mut i = 0;
                while i + 1 < list.len() {
                    let first = number(&list[i]) as u32;
                    match doc.dereference(&list[i + 1]).map(|(_, o)| o) {
                        Ok(Object::Array(each)) => {
                            widths.extend((first..).zip(each.iter().map(number)));
                            i += 2;
                        }
                        _ if i + 2 < list.len() => {
                            let last = (number(&list[i + 1]) as u32).min(0xffff);
                            widths.extend((first..=last).map(|g| (g, number(&list[i + 2]))));
                            i += 3;
                        }
                        _ => break,
                    }
                }
            }
        } else {
            let first = get(font, b"FirstChar").map_or(0, |o| number(&o) as u32);
            let list = get(font, b"Widths").and_then(|a| a.as_array().ok().cloned()).unwrap_or_default();
            widths.extend((first..).zip(list.iter().map(number)));
        }
        Font { wide, widths, other }
    }
}

#[derive(Clone, Copy)]
struct State {
    ctm: Matrix,
    fill_white: bool,
    line_white: bool,
}

/// Everything the page marks on the paper. `Some(None)` for a blank page, `None`
/// if the page cannot be read.
fn ink(doc: &Document, page: ObjectId) -> Option<Option<Area>> {
    let content = Content::decode(&doc.get_page_content_with_limit(page, MAX_UNPACKED).ok()?).ok()?;
    let fonts: BTreeMap<Vec<u8>, Font> =
        doc.get_page_fonts(page).ok()?.into_iter().map(|(name, font)| (name, Font::read(doc, font))).collect();

    let mut found: Option<Area> = None;
    let mut mark = |(x, y): (f32, f32)| {
        let a = found.get_or_insert(Area(x, y, x, y));
        *a = Area(a.0.min(x), a.1.min(y), a.2.max(x), a.3.max(y));
    };
    let mut state = State { ctm: Matrix::UNIT, fill_white: false, line_white: false };
    let mut saved = Vec::new();
    let mut path: Vec<(f32, f32)> = Vec::new();
    let (mut text, mut line) = (Matrix::UNIT, Matrix::UNIT);
    let (mut font, mut size, mut spacing, mut word, mut stretch, mut leading, mut rise) = (None, 0.0f32, 0.0f32, 0.0f32, 1.0f32, 0.0f32, 0.0f32);

    for op in &content.operations {
        let v: Vec<f32> = op.operands.iter().map(number).collect();
        let n = |i: usize| v.get(i).copied().unwrap_or(0.0);
        // Grey, red-green-blue or ink amounts: is it paper white?
        let white = |name: &str| match (name, v.len()) {
            ("k" | "K", _) | (_, 4) => v.iter().all(|c| *c < 0.01),
            (_, 1 | 3) => v.iter().all(|c| *c > 0.99),
            _ => false,
        };
        match op.operator.as_str() {
            "q" => saved.push(state),
            "Q" => state = saved.pop().unwrap_or(state),
            "cm" => state.ctm = Matrix([n(0), n(1), n(2), n(3), n(4), n(5)]).then(state.ctm),
            "g" | "rg" | "k" | "sc" | "scn" => state.fill_white = white(&op.operator),
            "G" | "RG" | "K" | "SC" | "SCN" => state.line_white = white(&op.operator),
            "m" | "l" => path.push(state.ctm.at(n(0), n(1))),
            "c" | "v" | "y" => path.extend(v.chunks_exact(2).map(|p| state.ctm.at(p[0], p[1]))),
            "re" => {
                let (x, y, w, h) = (n(0), n(1), n(2), n(3));
                path.extend([(x, y), (x + w, y), (x, y + h), (x + w, y + h)].map(|(x, y)| state.ctm.at(x, y)));
            }
            "f" | "F" | "f*" | "S" | "s" | "B" | "B*" | "b" | "b*" | "n" => {
                let fills = !matches!(op.operator.as_str(), "S" | "s" | "n") && !state.fill_white;
                let strokes = matches!(op.operator.as_str(), "S" | "s" | "B" | "B*" | "b" | "b*") && !state.line_white;
                if fills || strokes {
                    path.iter().copied().for_each(&mut mark);
                }
                path.clear();
            }
            "BT" => (text, line) = (Matrix::UNIT, Matrix::UNIT),
            "Tf" => {
                font = op.operands.first().and_then(|o| o.as_name().ok()).and_then(|name| fonts.get(name));
                size = n(1);
            }
            "Tc" => spacing = n(0),
            "Tw" => word = n(0),
            "Tz" => stretch = n(0) / 100.0,
            "TL" => leading = n(0),
            "Ts" => rise = n(0),
            "Tm" => {
                line = Matrix([n(0), n(1), n(2), n(3), n(4), n(5)]);
                text = line;
            }
            "Td" | "TD" | "T*" | "'" | "\"" => {
                let (x, y) = match op.operator.as_str() {
                    "Td" => (n(0), n(1)),
                    "TD" => {
                        leading = -n(1);
                        (n(0), n(1))
                    }
                    _ => (0.0, -leading),
                };
                if op.operator == "\"" {
                    (word, spacing) = (n(0), n(1));
                }
                line = Matrix([1.0, 0.0, 0.0, 1.0, x, y]).then(line);
                text = line;
            }
            _ => {}
        }
        match op.operator.as_str() {
            "Tj" | "TJ" | "'" | "\"" => {
                let font = font?;
                let pieces = match op.operands.last() {
                    Some(Object::Array(pieces)) => &pieces[..],
                    _ => op.operands.last().map(std::slice::from_ref).unwrap_or_default(),
                };
                for piece in pieces {
                    let Object::String(bytes, _) = piece else {
                        let back = -number(piece) / 1000.0 * size * stretch;
                        text = Matrix([1.0, 0.0, 0.0, 1.0, back, 0.0]).then(text);
                        continue;
                    };
                    for glyph in bytes.chunks(if font.wide { 2 } else { 1 }) {
                        let glyph = glyph.iter().fold(0u32, |g, b| g << 8 | *b as u32);
                        let width = font.widths.get(&glyph).copied().unwrap_or(font.other) / 1000.0 * size;
                        // Glyph 3 of a TrueType font, or a byte 32, is a space: no ink.
                        let blank = glyph == if font.wide { 3 } else { 32 };
                        if !blank && !state.fill_white {
                            let to_paper = text.then(state.ctm);
                            for (x, y) in [(0.0, -0.21), (1.0, -0.21), (0.0, 0.76), (1.0, 0.76)] {
                                mark(to_paper.at(x * width * stretch, y * size + rise));
                            }
                        }
                        let on = (width + spacing + if !font.wide && glyph == 32 { word } else { 0.0 }) * stretch;
                        text = Matrix([1.0, 0.0, 0.0, 1.0, on, 0.0]).then(text);
                    }
                }
            }
            // A picture fills the unit square. (A form is rare here, and
            // counts as one too.)
            "Do" => [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)].iter().for_each(|&(x, y)| mark(state.ctm.at(x, y))),
            _ => {}
        }
    }
    Some(found)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// An A4 page written the way Windows writes one: top-left origin in
    /// 96-per-inch units, a white sheet behind, then `marks`.
    pub fn page(marks: &str) -> Vec<u8> {
        let content = format!("0.75 0 0 -0.75 0 841.92 cm\nq 1 1 1 rg 0 0 m 793.76 0 l 793.76 1122.56 l 0 1122.56 l h f Q\n{marks}");
        let mut doc = Document::with_version("1.7");
        let pages = doc.new_object_id();
        let widths = vec![3.into(), Object::Array(vec![250.into()]), 36.into(), 40.into(), 600.into()];
        let descendant = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "CIDFontType2", "DW" => 1000, "W" => widths });
        let font = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type0", "DescendantFonts" => vec![descendant.into()] });
        let mut stream = Stream::new(dictionary! {}, content.into_bytes());
        stream.compress().unwrap();
        let contents = doc.add_object(stream);
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => contents,
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
        });
        doc.objects.insert(pages, dictionary! {
            "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), Object::Real(595.32), Object::Real(841.92)],
        }.into());
        let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", root);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    fn marked(pdf: &[u8]) -> Area {
        let doc = Document::load_mem(pdf).unwrap();
        let id = *doc.get_pages().values().next().unwrap();
        // With the fitting applied, as a reader of the file sees it.
        ink(&doc, id).unwrap().unwrap()
    }

    /// Text at the left and right edges and lines along the top and bottom.
    const TO_THE_EDGES: &str = "0 0 0 rg BT /F1 16 Tf 1 0 0 -1 1 14 Tm <00240025> Tj ET\n\
        BT /F1 16 Tf 1 0 0 -1 773 1120 Tm <00240025> Tj ET\n\
        0 0 0 RG 1 0 m 793 0 l S 1 1122 m 793 1122 l S";

    #[test]
    fn a_page_that_draws_to_the_edge_is_brought_inside() {
        let before = page(TO_THE_EDGES);
        let was = marked(&before);
        assert!(was.0 < 2.0 && was.2 > 593.0 && was.3 > 840.0 && was.1 < 1.0, "{was:?}");
        let after = inside_border(&before).expect("fitted");
        let now = marked(&after);
        let room = Area(0.0, 0.0, 595.32, 841.92).shrunk(BORDER - 0.2);
        assert!(now.0 >= room.0 && now.1 >= room.1 && now.2 <= room.2 && now.3 <= room.3, "{now:?}");
        assert!(now.2 - now.0 > 560.0, "no smaller than it has to be: {now:?}");
        // Same paper, and doing it again changes nothing.
        let doc = Document::load_mem(&after).unwrap();
        let id = *doc.get_pages().values().next().unwrap();
        assert_eq!(media_box(&doc, id).unwrap(), Area(0.0, 0.0, 595.32, 841.92));
        assert_eq!(inside_border(&after), None);
    }

    #[test]
    fn a_page_with_a_border_and_what_cannot_be_read_are_left_alone() {
        assert_eq!(inside_border(&page("0 0 0 rg BT /F1 16 Tf 1 0 0 -1 40 60 Tm <00240025> Tj ET")), None);
        // Only the white sheet, and trailing spaces that run off the edge.
        assert_eq!(inside_border(&page("")), None);
        assert_eq!(inside_border(&page("0 g BT /F1 16 Tf 1 0 0 -1 700 60 Tm <0024000300030003000300030003000300030003000300030003000300030003> Tj ET")), None);
        for broken in [&b"%PDF-1.7\nnot really\n%%EOF"[..], b"", &page(TO_THE_EDGES)[..200]] {
            assert_eq!(inside_border(broken), None);
        }
    }
}

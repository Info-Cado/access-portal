//! Keeps a printed page clear of the edges.
//!
//! "Microsoft Print To PDF" has no border a printer cannot reach, so a program
//! may draw right up to the paper's edge, and browsers print a PDF at its actual
//! size. A real printer then cuts the outer few millimetres off. A page that
//! draws there is made a little smaller, as vectors, on the same paper; a page
//! with a border of its own is left exactly as it is, and so is the whole
//! document when anything on any page is not fully understood.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::rc::Rc;
use std::time::{Duration, Instant};

use lopdf::content::Content;
use lopdf::{dictionary, Dictionary, Document, LoadOptions, Object, ObjectId, Stream};

/// What printers cannot reach, with a little to spare: 5 mm in points.
const BORDER: f32 = 14.17;

// A document over any of these is left as it is. They keep the worst job to
// about 150 MB and a few seconds.
pub const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_PAGES: usize = 500;
/// One page's drawing commands, and all pages' together, unpacked.
const MAX_PAGE: usize = 512 * 1024;
const MAX_DRAWING: usize = 16 * 1024 * 1024;
/// Words, numbers and brackets outside the streams. Each becomes an object.
const MAX_PARTS: usize = 300_000;
const MAX_TIME: Duration = Duration::from_secs(4);
/// What a byte of drawing commands takes once decoded.
const DECODED: usize = 270;

/// `pdf` with its pages inside the border, or `None` to use it as it is: it
/// already fits, or something in it is not fully understood. `reserve` is asked
/// for the memory before it is used.
pub fn inside_border(pdf: &[u8], reserve: &mut dyn FnMut(usize) -> bool) -> Option<Vec<u8>> {
    if pdf.len() > MAX_BYTES {
        return None;
    }
    // A job that trips the reader up is still a job to print.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fit(pdf, reserve))).ok().flatten()
}

thread_local! {
    static PACKED_OBJECTS: Cell<bool> = const { Cell::new(false) };
}

/// Objects packed into one stream unpack to any number of them while the file is
/// being read, and the Windows driver writes none.
fn unpacked_only(id: ObjectId, object: &mut Object) -> Option<(ObjectId, Object)> {
    if object.as_stream().is_ok_and(|s| s.dict.has_type(b"ObjStm")) {
        PACKED_OBJECTS.set(true);
        return None;
    }
    Some((id, Object::Null))
}

/// Strict: an object that cannot be read would be missing from the saved copy.
fn load(pdf: &[u8]) -> Option<Document> {
    PACKED_OBJECTS.set(false);
    let options = LoadOptions { strict: true, filter: Some(unpacked_only), max_decompressed_size: Some(MAX_PAGE), ..Default::default() };
    let doc = Document::load_mem_with_options(pdf, options).ok()?;
    (!PACKED_OBJECTS.get() && !doc.is_encrypted()).then_some(doc)
}

const BLANK: &[u8] = b" \t\r\n\x0c\0";

/// Where the objects and the tables of objects begin, as found by reading a file
/// from its start to its end.
#[derive(Default)]
struct Found {
    objects: Vec<usize>,
    tables: Vec<usize>,
}

/// Whether the PDF library can be given this file: it will read only what is
/// counted here, and that is little enough. It goes wherever the file's table of
/// objects sends it, also into the middle of a stream or a string, so every such
/// place must be the start of an object counted here. A file written any other
/// way than the usual one is refused: the two might not read it alike.
fn bounded(pdf: &[u8]) -> bool {
    let (Some(table), Some(found)) = (table_start(pdf), walk(pdf)) else { return false };
    pdf.starts_with(b"%PDF-")
        && found.tables.binary_search(&table).is_ok()
        && table_leads_to(pdf, table, &found.objects) == Some(true)
        && first_object_is_counted(pdf, &found.objects)
}

/// Where the end of the file says its table of objects is.
fn table_start(pdf: &[u8]) -> Option<usize> {
    let end = pdf.iter().rposition(|c| !BLANK.contains(c))? + 1;
    let line_end = |text: &[u8]| {
        let cut = if text.ends_with(b"\r\n") { 2 } else { usize::from(text.ends_with(b"\n") || text.ends_with(b"\r")) };
        (cut > 0).then(|| text.len() - cut)
    };
    let text = pdf[..end].strip_suffix(b"%%EOF")?;
    let text = &text[..line_end(text)?];
    let digits = text.iter().rev().take_while(|c| c.is_ascii_digit()).count();
    if !(1..=9).contains(&digits) {
        return None;
    }
    let (text, number) = text.split_at(text.len() - digits);
    text[..line_end(text)?].ends_with(b"startxref").then(|| std::str::from_utf8(number).ok()?.parse().ok())?
}

/// Reads the whole file word by word. `None` for more words than can be taken,
/// for anything the library could read further than this does, and for a file
/// that has been added to, is locked, or keeps its table of objects in a stream.
/// The data of a stream is skipped, by exactly the length the library will take.
fn walk(pdf: &[u8]) -> Option<Found> {
    let regular = |c: u8| !BLANK.contains(&c) && !b"()<>[]{}/%".contains(&c);
    let mut found = Found::default();
    // The brackets that are open.
    let mut open = Vec::new();
    // Where the two words before this one began, if they were whole numbers.
    let mut numbers = [None, None];
    // The length named by the outer dictionary, and how far into naming it.
    let (mut length, mut naming) = (None, 0);
    let (mut after_dictionary, mut in_trailer) = (false, false);
    let (mut i, mut parts) = (0, 0usize);
    while i < pdf.len() {
        let (at, c) = (i, pdf[i]);
        i += 1;
        if BLANK.contains(&c) {
            continue;
        }
        if c == b'%' {
            i += pdf[i..].iter().position(|c| matches!(c, b'\r' | b'\n')).unwrap_or(pdf.len() - i);
            continue;
        }
        parts += 1;
        if parts > MAX_PARTS {
            return None;
        }
        let (mut number, mut closes_dictionary) = (None, false);
        let outer = open == [b'<'];
        match c {
            b'(' => {
                let mut depth = 1;
                while depth > 0 {
                    match *pdf.get(i)? {
                        b'\\' => i += 1,
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    if depth > 32 {
                        return None;
                    }
                    i += 1;
                }
            }
            b'<' if pdf.get(i) == Some(&b'<') => {
                i += 1;
                if open.is_empty() {
                    (length, naming) = (None, 0);
                }
                open.push(b'<');
            }
            b'>' if pdf.get(i) == Some(&b'>') => {
                i += 1;
                if open.pop() != Some(b'<') {
                    return None;
                }
                closes_dictionary = open.is_empty();
                in_trailer &= !closes_dictionary;
            }
            b'<' => {
                i += pdf[i..].iter().position(|c| !c.is_ascii_hexdigit() && !BLANK.contains(c))?;
                if pdf[i] != b'>' {
                    return None;
                }
                i += 1;
            }
            b'[' => open.push(b'['),
            b']' => {
                if open.pop() != Some(b'[') {
                    return None;
                }
            }
            b'/' => {
                while i < pdf.len() && regular(pdf[i]) {
                    i += 1;
                }
                let name = plain_name(&pdf[at + 1..i])?;
                if in_trailer && matches!(&name[..], b"Prev" | b"XRefStm" | b"Encrypt") {
                    return None;
                }
                if outer {
                    // The name is a key, unless it is what `/Length` names.
                    naming = if naming != 1 && name == b"Length" { 1 } else { 0 };
                    if naming == 1 {
                        length = None;
                    }
                }
            }
            c if regular(c) => {
                while i < pdf.len() && regular(pdf[i]) {
                    i += 1;
                }
                let word = &pdf[at..i];
                if word.iter().all(u8::is_ascii_digit) {
                    number = Some(at);
                } else if !is_number(word) {
                    match word {
                        b"true" | b"false" | b"null" | b"R" | b"f" | b"n" | b"endobj" | b"endstream" | b"startxref" => {}
                        b"obj" => {
                            if let (true, [Some(header), Some(_)]) = (open.is_empty(), numbers) {
                                found.objects.push(header);
                            }
                        }
                        b"xref" if open.is_empty() => found.tables.push(at),
                        b"trailer" if open.is_empty() => in_trailer = true,
                        b"stream" if after_dictionary => i = stream_end(pdf, i, length?)?,
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
        // Only a plain number right after `/Length`, with a key or the end of
        // the dictionary after it, is a length: `5 0 R` is not.
        if outer && c != b'/' {
            match (naming, number) {
                (1, Some(at)) => (length, naming) = (std::str::from_utf8(&pdf[at..i]).ok()?.parse::<usize>().ok(), 2),
                _ => {
                    if naming == 2 && !(c == b'>' && closes_dictionary) {
                        length = None;
                    }
                    naming = 0;
                }
            }
        }
        numbers = [numbers[1], number];
        after_dictionary = closes_dictionary;
    }
    open.is_empty().then_some(found)
}

/// Where `endstream` follows `length` bytes of data, `at` being just past `stream`.
fn stream_end(pdf: &[u8], mut at: usize, length: usize) -> Option<usize> {
    while matches!(pdf.get(at), Some(b' ' | b'\t')) {
        at += 1;
    }
    at += match pdf.get(at..)? {
        [b'\r', b'\n', ..] => 2,
        [b'\r' | b'\n', ..] => 1,
        _ => return None,
    };
    let mut end = at.checked_add(length)?;
    end += match pdf.get(end..)? {
        [b'\r', b'\n', ..] => 2,
        [b'\r' | b'\n', ..] => 1,
        _ => 0,
    };
    pdf.get(end..)?.starts_with(b"endstream").then_some(end)
}

fn is_number(word: &[u8]) -> bool {
    let word = word.strip_prefix(b"+").or_else(|| word.strip_prefix(b"-")).unwrap_or(word);
    word.iter().any(u8::is_ascii_digit)
        && word.iter().all(|c| c.is_ascii_digit() || *c == b'.')
        && word.iter().filter(|c| **c == b'.').count() <= 1
}

/// What a name spells, `#41` standing for `A`.
fn plain_name(written: &[u8]) -> Option<Vec<u8>> {
    let mut parts = written.split(|c| *c == b'#');
    let mut name = parts.next()?.to_vec();
    for part in parts {
        let code = std::str::from_utf8(part.get(..2)?).ok()?;
        if !code.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        name.push(u8::from_str_radix(code, 16).ok()?);
        name.extend_from_slice(&part[2..]);
    }
    Some(name)
}

/// Whether every entry the table says is in use leads to an object that was
/// counted, and no two to the same one, which would be read once for each. The
/// table at `table` is read in the one exact form: `None` for any other.
fn table_leads_to(pdf: &[u8], table: usize, objects: &[usize]) -> Option<bool> {
    fn line_end(text: &[u8]) -> Option<&[u8]> {
        let text = text.strip_prefix(b" ").unwrap_or(text);
        text.strip_prefix(b"\r\n").or_else(|| text.strip_prefix(b"\n")).or_else(|| text.strip_prefix(b"\r"))
    }
    fn number(text: &[u8]) -> Option<(usize, &[u8])> {
        let digits = text.iter().take_while(|c| c.is_ascii_digit()).count();
        Some((std::str::from_utf8(&text[..digits]).ok()?.parse().ok()?, &text[digits..]))
    }
    // Windows points at the line end just before an object.
    let object_at = |at: usize| (at..=at + 2).find(|header| objects.binary_search(header).is_ok() && pdf.get(at..*header).is_some_and(|between| between.iter().all(|c| BLANK.contains(c))));
    let mut led_to = BTreeSet::new();
    let mut rest = line_end(pdf.get(table..)?.strip_prefix(b"xref")?)?;
    while !rest.starts_with(b"trailer") {
        let (first, after) = number(rest)?;
        let (count, after) = number(after.strip_prefix(b" ")?)?;
        if first > MAX_PARTS || count > MAX_PARTS {
            return None;
        }
        rest = line_end(after)?;
        for _ in 0..count {
            let entry = rest.get(..20)?;
            let digits = entry[..10].iter().chain(&entry[11..16]).all(u8::is_ascii_digit);
            if !digits || entry[10] != b' ' || entry[16] != b' ' || !matches!(&entry[18..], b" \r" | b" \n" | b"\r\n") {
                return None;
            }
            match entry[17] {
                b'n' if !object_at(number(entry)?.0).is_some_and(|header| led_to.insert(header)) => return Some(false),
                b'n' | b'f' => {}
                _ => return None,
            }
            rest = &rest[20..];
        }
    }
    Some(true)
}

/// The library also reads the first thing near the start of a file that looks
/// like the start of an object, whether or not the table names it.
fn first_object_is_counted(pdf: &[u8], objects: &[usize]) -> bool {
    let blank = |c: &u8| b" \t\r\n".contains(c);
    // Past one or more of what `is` takes.
    fn past(text: &[u8], is: impl Fn(&u8) -> bool) -> Option<&[u8]> {
        let count = text.iter().take_while(|c| is(c)).count();
        (count > 0).then(|| &text[count..])
    }
    let header = |text: &[u8]| {
        let text = past(past(text, u8::is_ascii_digit)?, blank)?;
        past(past(text, u8::is_ascii_digit)?, blank)?.starts_with(b"obj").then_some(())
    };
    (1..pdf.len().min(1024)).all(|at| !blank(&pdf[at - 1]) || header(&pdf[at..]).is_none() || objects.binary_search(&at).is_ok())
}

/// An entry of a page, which it may take from the pages above it.
fn inherited<'a>(doc: &'a Document, page: ObjectId, key: &[u8]) -> Option<&'a Object> {
    let mut dict = doc.get_dictionary(page).ok()?;
    for _ in 0..16 {
        if let Ok(found) = dict.get(key) {
            return Some(doc.dereference(found).ok()?.1);
        }
        dict = doc.get_dictionary(dict.get(b"Parent").ok()?.as_reference().ok()?).ok()?;
    }
    None
}

fn area(doc: &Document, value: &Object) -> Option<Area> {
    let values: Vec<f32> = value.as_array().ok()?.iter().filter_map(|o| doc.dereference(o).ok()?.1.as_float().ok()).collect();
    let [a, b, c, d] = values[..] else { return None };
    values.iter().all(|v| v.is_finite()).then(|| Area(a.min(c), b.min(d), a.max(c), b.max(d)))
}

/// The paper of a page that can be changed: `None` for one with something on it
/// that would not move with the rest, or that is shown cut down.
fn paper(doc: &Document, page: ObjectId) -> Option<Area> {
    let paper = area(doc, inherited(doc, page, b"MediaBox")?)?;
    if let Some(crop) = inherited(doc, page, b"CropBox") {
        let crop = area(doc, crop)?;
        if !crop.shrunk(0.5).inside(paper) || !paper.shrunk(0.5).inside(crop) {
            return None;
        }
    }
    let dict = doc.get_dictionary(page).ok()?;
    let annotated = dict.get(b"Annots").is_ok_and(|a| !doc.dereference(a).is_ok_and(|(_, a)| a.as_array().is_ok_and(Vec::is_empty)));
    (!annotated && dict.get(b"UserUnit").is_err()).then_some(paper)
}

/// A page's drawing commands, all of them or nothing.
fn drawing(doc: &Document, page: ObjectId) -> Option<Vec<u8>> {
    let dict = doc.get_dictionary(page).ok()?;
    let Ok(contents) = dict.get(b"Contents") else { return Some(Vec::new()) };
    let streams = match contents {
        Object::Array(each) => each.iter().collect(),
        one => match doc.dereference(one).ok()?.1 {
            Object::Array(each) => each.iter().collect(),
            _ => vec![one],
        },
    };
    let mut all = Vec::new();
    for stream in streams {
        let stream = doc.get_object(stream.as_reference().ok()?).ok()?.as_stream().ok()?;
        if stream.dict.get(b"DecodeParms").is_ok() {
            return None;
        }
        let filters = match stream.dict.get(b"Filter") {
            Ok(_) => stream.filters().ok()?,
            Err(_) => Vec::new(),
        };
        let room = (MAX_PAGE - all.len()) as u64 + 1;
        match filters[..] {
            [] => all.extend_from_slice(&stream.content),
            // The library hands back half of a broken stream; this does not.
            [b"FlateDecode"] => {
                flate2::read::ZlibDecoder::new(&stream.content[..]).take(room).read_to_end(&mut all).ok()?;
            }
            _ => return None,
        }
        all.push(b'\n');
        if all.len() > MAX_PAGE {
            return None;
        }
    }
    Some(all)
}

fn fit(pdf: &[u8], reserve: &mut dyn FnMut(usize) -> bool) -> Option<Vec<u8>> {
    let deadline = Instant::now() + MAX_TIME;
    // The document read in, and the copy written out.
    if !bounded(pdf) || !reserve(pdf.len() * 3) {
        return None;
    }
    let mut doc = load(pdf)?;
    let ids: Vec<ObjectId> = doc.page_iter().take(MAX_PAGES + 1).collect();
    // A page listed twice would be shrunk twice.
    if ids.is_empty() || ids.len() > MAX_PAGES || ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
        return None;
    }
    let mut fonts = Fonts::new();
    let (mut total, mut largest) = (0, 0);
    let mut measure = |doc: &Document, id: ObjectId, paper: Area, sheet: Area, fonts: &mut Fonts| {
        let drawing = drawing(doc, id)?;
        total += drawing.len();
        if total > 2 * MAX_DRAWING || Instant::now() > deadline {
            return None;
        }
        if drawing.len() > largest {
            if !reserve((drawing.len() - largest) * DECODED) {
                return None;
            }
            largest = drawing.len();
        }
        ink(doc, id, &drawing, paper, sheet, fonts, deadline)
    };

    let mut pages = Vec::new();
    let mut scale: f32 = 1.0;
    let mut sizes = 0;
    for &id in &ids {
        let paper = paper(&doc, id)?;
        sizes += drawing(&doc, id)?.len();
        if sizes > MAX_DRAWING {
            return None;
        }
        let seen = measure(&doc, id, paper, paper, &mut fonts)?;
        let Some(ink) = seen.area else { continue };
        let room = paper.shrunk(BORDER);
        if ink.inside(room.shrunk(-0.1)) {
            continue;
        }
        scale = scale.min((room.2 - room.0) / (ink.2 - ink.0)).min((room.3 - room.1) / (ink.3 - ink.1));
        pages.push((id, paper, ink, seen.marks));
    }
    if pages.is_empty() || !(0.85..=1.0).contains(&scale) {
        return None;
    }
    let mut changed = Vec::new();
    for (id, paper, ink, marks) in pages {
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
        // Cut at the old edge: what was off the paper stays off it.
        let (x, y, w, h) = (paper.0, paper.1, paper.2 - paper.0, paper.3 - paper.1);
        let before = format!("q {scale:.5} 0 0 {scale:.5} {dx:.3} {dy:.3} cm {x} {y} {w} {h} re W n\n");
        let before = doc.add_object(Stream::new(dictionary! {}, before.into_bytes()));
        let after = doc.add_object(Stream::new(dictionary! {}, b"\nQ\n".to_vec()));
        let mut contents = vec![Object::Reference(before)];
        contents.extend(doc.get_page_contents(id).into_iter().map(Object::Reference));
        contents.push(Object::Reference(after));
        doc.get_dictionary_mut(id).ok()?.set("Contents", contents);
        let moved = Area(paper.0 * scale + dx, paper.1 * scale + dy, paper.2 * scale + dx, paper.3 * scale + dy);
        changed.push((id, paper, moved, marks));
    }
    let mut out = Vec::with_capacity(pdf.len() + 64 * 1024);
    doc.save_to(&mut out).ok()?;
    drop(doc);

    // Looked at again as a reader of the file sees it: everything that was on
    // the paper still is, and all of it inside the border.
    let doc = load(&out)?;
    fonts.clear();
    for (id, paper, moved, marks) in changed {
        let seen = measure(&doc, id, paper, moved, &mut fonts)?;
        if seen.marks < marks || !seen.area.is_some_and(|ink| ink.inside(paper.shrunk(BORDER - 0.2))) {
            return None;
        }
    }
    Some(out)
}

/// Left, bottom, right, top, in points.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area(f32, f32, f32, f32);

impl Area {
    fn shrunk(self, by: f32) -> Area {
        Area(self.0 + by, self.1 + by, self.2 - by, self.3 - by)
    }

    fn inside(self, outer: Area) -> bool {
        self.0 >= outer.0 && self.1 >= outer.1 && self.2 <= outer.2 && self.3 <= outer.3
    }

    fn around(points: impl IntoIterator<Item = (f32, f32)>) -> Area {
        let empty = Area(f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        points.into_iter().fold(empty, |a, (x, y)| Area(a.0.min(x), a.1.min(y), a.2.max(x), a.3.max(y)))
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
    object.as_float().unwrap_or(f32::NAN)
}

/// How far a font's glyphs move on, in thousandths of the size.
struct Font {
    /// Two bytes to a glyph.
    wide: bool,
    /// Glyph 3 of a TrueType font is its space.
    true_type: bool,
    widths: BTreeMap<u32, f32>,
    other: f32,
}

type Fonts = HashMap<*const Dictionary, Rc<Font>>;

/// The most glyph widths one font may list.
const MAX_WIDTHS: usize = 70_000;

impl Font {
    /// `None` for a font whose glyphs cannot be measured.
    fn read(doc: &Document, font: &Dictionary) -> Option<Font> {
        let get = |dict: &Dictionary, key: &[u8]| dict.get(key).ok().and_then(|o| doc.dereference(o).ok()).map(|(_, o)| o.clone());
        let name = |dict: &Dictionary, key: &[u8]| get(dict, key).and_then(|o| o.as_name().ok().map(<[u8]>::to_vec));
        let mut widths = BTreeMap::new();
        match name(font, b"Subtype")?.as_slice() {
            b"Type0" => {
                // Two bytes to a glyph, written across the page.
                if name(font, b"Encoding")? != b"Identity-H" {
                    return None;
                }
                let below = get(font, b"DescendantFonts")?.as_array().ok()?.first().cloned()?;
                let below = doc.dereference(&below).ok()?.1.as_dict().ok()?.clone();
                let other = get(&below, b"DW").map_or(1000.0, |o| number(&o));
                let list = match get(&below, b"W") {
                    Some(list) => list.as_array().ok()?.clone(),
                    None => Vec::new(),
                };
                // Either `first [width...]` or `first last width`.
                let mut i = 0;
                let mut listed = 0;
                while i + 1 < list.len() {
                    let first = number(&list[i]) as u32;
                    match doc.dereference(&list[i + 1]).map(|(_, o)| o) {
                        Ok(Object::Array(each)) => {
                            listed += each.len();
                            if listed > MAX_WIDTHS {
                                return None;
                            }
                            widths.extend((first..).zip(each.iter().map(number)));
                            i += 2;
                        }
                        _ if i + 2 < list.len() => {
                            let last = (number(&list[i + 1]) as u32).min(0xffff);
                            listed += (last.saturating_sub(first) as usize) + 1;
                            if listed > MAX_WIDTHS {
                                return None;
                            }
                            widths.extend((first..=last).map(|g| (g, number(&list[i + 2]))));
                            i += 3;
                        }
                        _ => return None,
                    }
                }
                let true_type = name(&below, b"Subtype")? == b"CIDFontType2";
                Some(Font { wide: true, true_type, widths, other })
            }
            b"TrueType" | b"Type1" | b"MMType1" => {
                let first = number(&get(font, b"FirstChar")?) as u32;
                let list = get(font, b"Widths")?.as_array().ok()?.clone();
                if list.len() > 256 {
                    return None;
                }
                widths.extend((first..).zip(list.iter().map(number)));
                let other = widths.values().copied().fold(600.0, f32::max);
                Some(Font { wide: false, true_type: false, widths, other })
            }
            _ => None,
        }
    }
}

/// A named thing of a page's: a font, a picture.
fn resource<'a>(doc: &'a Document, page: ObjectId, kind: &[u8], name: &[u8]) -> Option<&'a Object> {
    let (direct, above) = doc.get_page_resources(page).ok()?;
    let above = above.into_iter().filter_map(|id| doc.get_dictionary(id).ok());
    direct.into_iter().chain(above).find_map(|resources| {
        let kind = doc.dereference(resources.get(kind).ok()?).ok()?.1.as_dict().ok()?;
        Some(doc.dereference(kind.get(name).ok()?).ok()?.1)
    })
}

#[derive(Clone)]
struct State {
    ctm: Matrix,
    /// Where marks can show.
    clip: Area,
    fill_white: bool,
    line_white: bool,
    /// Grey, red-green-blue or ink amounts, not a named colour.
    fill_plain: bool,
    line_plain: bool,
    line_width: f32,
    font: Option<Rc<Font>>,
    size: f32,
    spacing: f32,
    word: f32,
    stretch: f32,
    leading: f32,
    rise: f32,
    render: u8,
}

#[derive(Default)]
struct Seen {
    /// Around everything that shows on the paper; `None` for a blank page.
    area: Option<Area>,
    /// How many marks show on it.
    marks: usize,
}

impl Seen {
    /// Count what of `shape` lies on `paper`.
    fn mark(&mut self, shape: Area, paper: Area) {
        let shown = shape.within(paper);
        if shown.0 > shown.2 || shown.1 > shown.3 {
            return;
        }
        let a = self.area.get_or_insert(shown);
        *a = Area(a.0.min(shown.0), a.1.min(shown.1), a.2.max(shown.2), a.3.max(shown.3));
        self.marks += 1;
    }
}

/// Everything `drawing` marks on the paper, leaving out a background that covers
/// the whole `sheet`. `None` if any of it is not fully understood.
fn ink(doc: &Document, page: ObjectId, drawing: &[u8], paper: Area, sheet: Area, fonts: &mut Fonts, deadline: Instant) -> Option<Seen> {
    // Strict: a command that cannot be read must not be passed over.
    let content = Content::decode_strict(drawing).ok()?;
    let mut seen = Seen::default();
    // A picture over the whole page: a background if anything else shows.
    let mut picture_behind = None;
    // A background under everything: white marks show against it.
    let mut backed = false;
    let background = |shape: Area, clip: Area| sheet.shrunk(1.0).inside(shape.within(clip));
    let mut state = State {
        ctm: Matrix::UNIT,
        clip: paper.shrunk(-10_000.0),
        fill_white: false,
        line_white: false,
        fill_plain: true,
        line_plain: true,
        line_width: 1.0,
        font: None,
        size: 0.0,
        spacing: 0.0,
        word: 0.0,
        stretch: 1.0,
        leading: 0.0,
        rise: 0.0,
        render: 0,
    };
    let mut saved = Vec::new();
    // The path being built: its points, how many pieces, whether any curve.
    let (mut path, mut pieces, mut curved, mut clipping) = (Vec::<(f32, f32)>::new(), 0, false, false);
    let (mut text, mut line, mut writing) = (Matrix::UNIT, Matrix::UNIT, false);

    for (at, op) in content.operations.iter().enumerate() {
        if at % 4096 == 4095 && Instant::now() > deadline {
            return None;
        }
        let operator = op.operator.as_str();
        let v: Vec<f32> = op.operands.iter().map(number).collect();
        // The operands of an operator that takes only numbers.
        let need = match operator {
            "cm" | "c" | "Tm" => 6,
            "re" | "v" | "y" | "k" | "K" => 4,
            "rg" | "RG" | "\"" => 3,
            "m" | "l" | "Td" | "TD" => 2,
            "w" | "g" | "G" | "Tc" | "Tw" | "Tz" | "TL" | "Ts" | "Tr" => 1,
            _ => 0,
        };
        if need > 0 && (op.operands.len() != need || (operator != "\"" && !v.iter().all(|v| v.is_finite()))) {
            return None;
        }
        let n = |i: usize| v.get(i).copied().unwrap_or(0.0);
        let name = || op.operands.first().and_then(|o| o.as_name().ok());
        // Paper white?
        let white = |name: &str| match (name, v.len()) {
            ("k" | "K", _) | (_, 4) => v.iter().all(|c| *c < 0.01),
            (_, 1 | 3) => v.iter().all(|c| *c > 0.99),
            _ => false,
        };
        match operator {
            "q" if saved.len() < 256 => saved.push(state.clone()),
            "Q" => state = saved.pop()?,
            "cm" => state.ctm = Matrix([n(0), n(1), n(2), n(3), n(4), n(5)]).then(state.ctm),
            "w" => state.line_width = n(0),
            "J" | "j" | "M" | "d" | "ri" | "i" | "h" | "MP" | "DP" | "BMC" | "BDC" | "EMC" => {}
            "gs" => {
                let set = resource(doc, page, b"ExtGState", name()?)?.as_dict().ok()?;
                if set.get(b"Font").is_ok() {
                    return None;
                }
                if let Ok(width) = set.get(b"LW") {
                    state.line_width = width.as_float().ok()?;
                }
            }
            "g" | "rg" | "k" => (state.fill_plain, state.fill_white) = (true, white(operator)),
            "G" | "RG" | "K" => (state.line_plain, state.line_white) = (true, white(operator)),
            "cs" | "CS" => {
                let plain = matches!(name()?, b"DeviceGray" | b"DeviceRGB" | b"DeviceCMYK");
                if operator == "cs" {
                    (state.fill_plain, state.fill_white) = (plain, false);
                } else {
                    (state.line_plain, state.line_white) = (plain, false);
                }
            }
            "sc" | "scn" => state.fill_white = state.fill_plain && white(operator),
            "SC" | "SCN" => state.line_white = state.line_plain && white(operator),
            "m" => {
                path.push(state.ctm.at(n(0), n(1)));
                pieces += 1;
            }
            "l" => path.push(state.ctm.at(n(0), n(1))),
            "c" | "v" | "y" => {
                path.extend(v.chunks_exact(2).map(|p| state.ctm.at(p[0], p[1])));
                curved = true;
            }
            "re" => {
                let (x, y, w, h) = (n(0), n(1), n(2), n(3));
                path.extend([(x, y), (x + w, y), (x, y + h), (x + w, y + h)].map(|(x, y)| state.ctm.at(x, y)));
                pieces += 1;
            }
            "W" | "W*" => clipping = true,
            "f" | "F" | "f*" | "S" | "s" | "B" | "B*" | "b" | "b*" | "n" => {
                let shape = Area::around(path.iter().copied());
                // One plain upright rectangle.
                let upright = |p: &(f32, f32)| {
                    ((p.0 - shape.0).abs() < 0.1 || (p.0 - shape.2).abs() < 0.1) && ((p.1 - shape.1).abs() < 0.1 || (p.1 - shape.3).abs() < 0.1)
                };
                let rectangle = pieces == 1 && !curved && (4..=5).contains(&path.len()) && path.iter().all(upright);
                let fills = !matches!(operator, "S" | "s" | "n");
                let strokes = matches!(operator, "S" | "s" | "B" | "B*" | "b" | "b*") && (!state.line_white || backed);
                if !path.is_empty() {
                    if fills && rectangle && background(shape, state.clip) {
                        backed |= !state.fill_white;
                    } else if fills && (!state.fill_white || backed) {
                        seen.mark(shape.within(state.clip), paper);
                    }
                    if strokes {
                        let m = state.ctm.0;
                        let half = state.line_width.abs() / 2.0 * (m[0].abs() + m[2].abs()).max(m[1].abs() + m[3].abs());
                        seen.mark(shape.shrunk(-half).within(state.clip), paper);
                    }
                    // A clip of any other shape is taken as none: that only shrinks more.
                    if clipping && rectangle {
                        state.clip = state.clip.within(shape);
                    }
                }
                (pieces, curved, clipping) = (0, false, false);
                path.clear();
            }
            "BT" if !writing => (text, line, writing) = (Matrix::UNIT, Matrix::UNIT, true),
            "ET" if writing => writing = false,
            "Tf" => {
                let found = resource(doc, page, b"Font", name()?)?.as_dict().ok()?;
                let key = std::ptr::from_ref(found);
                let font = match fonts.get(&key) {
                    Some(font) => font.clone(),
                    None => {
                        let font = Rc::new(Font::read(doc, found)?);
                        fonts.insert(key, font.clone());
                        font
                    }
                };
                state.font = Some(font);
                state.size = op.operands.get(1).and_then(|o| o.as_float().ok()).filter(|s| s.is_finite())?;
            }
            "Tc" => state.spacing = n(0),
            "Tw" => state.word = n(0),
            "Tz" => state.stretch = n(0) / 100.0,
            "TL" => state.leading = n(0),
            "Ts" => state.rise = n(0),
            "Tr" => state.render = n(0) as u8,
            "Tm" => {
                line = Matrix([n(0), n(1), n(2), n(3), n(4), n(5)]);
                text = line;
            }
            "Td" | "TD" | "T*" | "'" | "\"" => {
                let (x, y) = match operator {
                    "Td" => (n(0), n(1)),
                    "TD" => {
                        state.leading = -n(1);
                        (n(0), n(1))
                    }
                    _ => (0.0, -state.leading),
                };
                if operator == "\"" {
                    (state.word, state.spacing) = (n(0), n(1));
                }
                line = Matrix([1.0, 0.0, 0.0, 1.0, x, y]).then(line);
                text = line;
            }
            "Tj" | "TJ" => {}
            "Do" => {
                let picture = resource(doc, page, b"XObject", name()?)?.as_stream().ok()?;
                // A form draws its own commands at its own places.
                if picture.dict.get(b"Subtype").and_then(Object::as_name).ok()? != b"Image" {
                    return None;
                }
                let shape = Area::around([(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)].map(|(x, y)| state.ctm.at(x, y)));
                if background(shape, state.clip) {
                    backed = true;
                    picture_behind = Some(shape.within(state.clip));
                } else {
                    seen.mark(shape.within(state.clip), paper);
                }
            }
            _ => return None,
        }
        if !matches!(operator, "Tj" | "TJ" | "'" | "\"") {
            continue;
        }
        let font = state.font.clone()?;
        let shown = match op.operands.last()? {
            Object::Array(shown) => &shown[..],
            one => std::slice::from_ref(one),
        };
        for piece in shown {
            let Object::String(bytes, _) = piece else {
                let back = -piece.as_float().ok()? / 1000.0 * state.size * state.stretch;
                text = Matrix([1.0, 0.0, 0.0, 1.0, back, 0.0]).then(text);
                continue;
            };
            for glyph in bytes.chunks(if font.wide { 2 } else { 1 }) {
                let glyph = glyph.iter().fold(0u32, |g, b| g << 8 | *b as u32);
                let width = font.widths.get(&glyph).copied().unwrap_or(font.other) / 1000.0 * state.size;
                let blank = if font.wide { font.true_type && glyph == 3 } else { glyph == 32 };
                // What cannot be seen (a text layer over a scan) takes no room.
                let visible = match state.render {
                    0 | 4 => !state.fill_white || backed,
                    1 | 5 => !state.line_white || backed,
                    2 | 6 => !state.fill_white || !state.line_white || backed,
                    _ => false,
                };
                if !blank && visible {
                    let to_paper = text.then(state.ctm);
                    let corners = [(0.0, -0.25), (1.0, -0.25), (0.0, 0.8), (1.0, 0.8)]
                        .map(|(x, y)| to_paper.at(x * width * state.stretch, y * state.size + state.rise));
                    seen.mark(Area::around(corners).within(state.clip), paper);
                }
                let on = (width + state.spacing + if !font.wide && glyph == 32 { state.word } else { 0.0 }) * state.stretch;
                text = Matrix([1.0, 0.0, 0.0, 1.0, on, 0.0]).then(text);
            }
        }
    }
    if let (0, Some(picture)) = (seen.marks, picture_behind) {
        seen.mark(picture, paper);
    }
    // Something left open would take in what is added around the page.
    (saved.is_empty() && !writing).then_some(seen)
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
        let font = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type0", "Encoding" => "Identity-H", "DescendantFonts" => vec![descendant.into()] });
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
        // As Windows does it: a plain table of objects, not one in a stream.
        doc.reference_table.cross_reference_type = lopdf::xref::XrefType::CrossReferenceTable;
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    fn fitted(pdf: &[u8]) -> Option<Vec<u8>> {
        inside_border(pdf, &mut |_| true)
    }

    fn marked(pdf: &[u8]) -> Area {
        let doc = load(pdf).unwrap();
        let id = doc.page_iter().next().unwrap();
        let paper = paper(&doc, id).unwrap();
        // With the fitting applied, as a reader of the file sees it.
        ink(&doc, id, &drawing(&doc, id).unwrap(), paper, paper, &mut Fonts::new(), Instant::now() + MAX_TIME).unwrap().area.unwrap()
    }

    /// `page`, changed as no page of the driver's is.
    fn changed(marks: &str, change: impl FnOnce(&mut Document, ObjectId)) -> Vec<u8> {
        let mut doc = Document::load_mem(&page(marks)).unwrap();
        let id = doc.page_iter().next().unwrap();
        change(&mut doc, id);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    fn set(doc: &mut Document, page: ObjectId, key: &str, value: impl Into<Object>) {
        doc.get_dictionary_mut(page).unwrap().set(key, value);
    }

    /// Gives the page a form and a picture to draw.
    fn things(doc: &mut Document, page: ObjectId) {
        let form = doc.add_object(Stream::new(dictionary! { "Type" => "XObject", "Subtype" => "Form" }, b"0 0 1 1 re f".to_vec()));
        let picture = doc.add_object(Stream::new(dictionary! { "Type" => "XObject", "Subtype" => "Image" }, vec![0]));
        let resources = doc.get_dictionary_mut(page).unwrap().get_mut(b"Resources").unwrap().as_dict_mut().unwrap();
        resources.set("XObject", dictionary! { "Fm" => form, "Im" => picture });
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
        let after = fitted(&before).expect("fitted");
        let now = marked(&after);
        let room = Area(0.0, 0.0, 595.32, 841.92).shrunk(BORDER - 0.2);
        assert!(now.0 >= room.0 && now.1 >= room.1 && now.2 <= room.2 && now.3 <= room.3, "{now:?}");
        assert!(now.2 - now.0 > 560.0, "no smaller than it has to be: {now:?}");
        // Same paper, and doing it again changes nothing.
        let doc = Document::load_mem(&after).unwrap();
        let id = *doc.get_pages().values().next().unwrap();
        assert_eq!(paper(&doc, id).unwrap(), Area(0.0, 0.0, 595.32, 841.92));
        assert_eq!(fitted(&after), None);
    }

    #[test]
    fn a_page_with_a_border_and_what_cannot_be_read_are_left_alone() {
        assert_eq!(fitted(&page("0 0 0 rg BT /F1 16 Tf 1 0 0 -1 40 60 Tm <00240025> Tj ET")), None);
        // Only the white sheet, and trailing spaces that run off the edge.
        assert_eq!(fitted(&page("")), None);
        assert_eq!(fitted(&page("0 g BT /F1 16 Tf 1 0 0 -1 700 60 Tm <0024000300030003000300030003000300030003000300030003000300030003> Tj ET")), None);
        for broken in [&b"%PDF-1.7\nnot really\n%%EOF"[..], b"", &page(TO_THE_EDGES)[..200]] {
            assert_eq!(fitted(broken), None);
        }
    }

    #[test]
    fn anything_not_fully_understood_leaves_the_document_alone() {
        // It is fitted as it stands, so each change below is what stops that.
        assert!(fitted(&changed(TO_THE_EDGES, things)).is_some());
        let commands = [
            "q 1 0 0 1 0 0 cm /Fm Do Q",
            "/Missing Do",
            "Q",
            "q",
            "BT",
            "/Sh sh",
            "BI /W 1 /H 1 /CS /G /BPC 8 ID x EI",
            "BX EX",
            "1 0 0 1 cm",
            "(unfinished",
            "BT /F2 16 Tf (a) Tj ET",
        ];
        for command in commands {
            let pdf = changed(&format!("{TO_THE_EDGES}\n{command}"), things);
            assert_eq!(fitted(&pdf), None, "{command}");
        }
        let note = |doc: &mut Document, page| set(doc, page, "Annots", vec![Object::Dictionary(dictionary! { "Subtype" => "Stamp" })]);
        let crop = |doc: &mut Document, page| set(doc, page, "CropBox", vec![0.into(), 0.into(), 500.into(), 700.into()]);
        let unit = |doc: &mut Document, page| set(doc, page, "UserUnit", 2);
        let twice = |doc: &mut Document, page: ObjectId| {
            let above = doc.get_dictionary(page).unwrap().get(b"Parent").unwrap().as_reference().unwrap();
            set(doc, above, "Kids", vec![page.into(), page.into()]);
            set(doc, above, "Count", 2);
        };
        assert_eq!(fitted(&changed(TO_THE_EDGES, note)), None);
        assert_eq!(fitted(&changed(TO_THE_EDGES, crop)), None);
        assert_eq!(fitted(&changed(TO_THE_EDGES, unit)), None);
        assert_eq!(fitted(&changed(TO_THE_EDGES, twice)), None);
        // Half of the drawing commands must not pass for all of them.
        let cut = changed(TO_THE_EDGES, |doc, page| {
            let id = doc.get_page_contents(page)[0];
            let stream = doc.get_object_mut(id).unwrap().as_stream_mut().unwrap();
            let short = stream.content[..stream.content.len() - 12].to_vec();
            stream.set_content(short);
        });
        assert_eq!(fitted(&cut), None);
    }

    #[test]
    fn what_does_not_need_room_moves_nothing() {
        let inside = "0 0 0 rg BT /F1 16 Tf 1 0 0 -1 40 60 Tm <00240025> Tj ET";
        let grey = "0.97 g 0 0 794 1123 re f";
        for marks in [
            // A text layer nobody sees, a light background, a picture behind.
            format!("{inside} BT 3 Tr /F1 16 Tf 1 0 0 -1 1 14 Tm <00240025> Tj ET"),
            format!("{grey}\n{inside}"),
            format!("q 794 0 0 1123 0 0 cm /Im Do Q\n{inside}"),
            // Held well inside by a clip.
            "q 100 100 400 400 re W n 0 g 0 0 794 1123 re f Q".to_owned(),
            // Wholly off the paper.
            format!("{inside} 0 g 900 900 20 20 re f"),
        ] {
            assert_eq!(fitted(&changed(&marks, things)), None, "{marks}");
        }
        // A picture with nothing on it is the page, not its background.
        assert!(fitted(&changed("q 794 0 0 1123 0 0 cm /Im Do Q", things)).is_some());
        // A background does not keep the rest from being fitted, and white
        // writing on a dark one is fitted with it.
        for marks in [format!("{grey}\n{TO_THE_EDGES}"), "0 g 0 0 794 1123 re f 1 g BT /F1 16 Tf 1 0 0 -1 1 14 Tm <00240025> Tj ET".to_owned()] {
            assert!(fitted(&page(&marks)).is_some(), "{marks}");
        }
    }

    /// A page that would be fitted, with `written` added ahead of its table of
    /// objects, and the table naming what begins at `999 0 obj` in it.
    fn with_object(written: &str) -> Vec<u8> {
        let pdf = page(TO_THE_EDGES);
        let table = pdf.windows(6).rposition(|w| w == b"\nxref\n").unwrap() + 1;
        let trailer = pdf.windows(7).rposition(|w| w == b"trailer").unwrap();
        let at = table + written.find("999 0 obj").unwrap();
        let mut out = [&pdf[..table], written.as_bytes()].concat();
        let start = out.len();
        out.extend_from_slice(&pdf[table..trailer]);
        out.extend(format!("999 1\n{at:010} 00000 n \n").bytes());
        out.extend_from_slice(&pdf[trailer..pdf.windows(9).rposition(|w| w == b"startxref").unwrap()]);
        out.extend(format!("startxref\n{start}\n%%EOF\n").bytes());
        out
    }

    fn replaced(pdf: &[u8], old: &str, new: &str) -> Vec<u8> {
        let at = pdf.windows(old.len()).rposition(|w| w == old.as_bytes()).expect(old);
        [&pdf[..at], new.as_bytes(), &pdf[at + old.len()..]].concat()
    }

    #[test]
    fn the_library_is_not_sent_to_what_was_not_counted() {
        const OBJECT: &str = "999 0 obj [ [] [] ] endobj\n";
        let honest = with_object(OBJECT);
        assert!(bounded(&honest) && fitted(&honest).is_some(), "the harness itself");
        let at = honest.windows(9).position(|w| w == b"999 0 obj").unwrap();
        assert!(bounded(&replaced(&honest, &format!("{at:010}"), &format!("{:010}", at - 1))), "as Windows points");
        let data = |length: usize| with_object(&format!("998 0 obj\n<</Length {length}>>\nstream\n{OBJECT}\nendstream\nendobj\n"));
        let mut refused = vec![
            ("in a stream", data(OBJECT.len())),
            ("in a string", with_object(&format!("998 0 obj ({OBJECT}) endobj\n"))),
            ("in a hex string", with_object(&format!("998 0 obj <{OBJECT}> endobj\n"))),
            ("in a comment", with_object(&format!("% {OBJECT}"))),
            ("length too short", data(OBJECT.len() - 9)),
            ("length too long", data(OBJECT.len() + 9)),
            ("length elsewhere", replaced(&data(OBJECT.len()), &format!("/Length {}", OBJECT.len()), "/Length 3 0 R")),
            ("words run together", with_object("999 0 obj [ truetruenullnull ] endobj\n")),
            ("numbers run together", with_object("999 0 obj [ 1-1-1-1 ] endobj\n")),
            ("added to", replaced(&honest, "trailer\n<<", "trailer\n<</Prev 9")),
            ("added to, spelled oddly", replaced(&honest, "trailer\n<<", "trailer\n<</Pr#65v 9")),
            ("a second kind of table", replaced(&honest, "trailer\n<<", "trailer\n<</XRefStm 9")),
            ("locked", replaced(&honest, "trailer\n<<", "trailer\n<</Encrypt 1 0 R")),
            ("two entries for one object", replaced(&honest, " 00000 n \n", &format!(" 00000 n \n1000 1\n{:010} 00000 n \n", honest.windows(9).position(|w| w == b"999 0 obj").unwrap()))),
            ("an entry well ahead of its object", {
                let pdf = with_object("          999 0 obj [] endobj\n");
                let at = pdf.windows(9).position(|w| w == b"999 0 obj").unwrap();
                replaced(&pdf, &format!("{at:010}"), &format!("{:010}", at - 8))
            }),
            ("an entry between objects", replaced(&honest, " 00000 n \n", " 00000 n \n1000 1\n0000000007 00000 n \n")),
        ];
        let table = honest.windows(6).rposition(|w| w == b"\nxref\n").unwrap() + 1;
        for off in [table - 1, table + 1, 9] {
            refused.push(("the end points elsewhere", replaced(&honest, &format!("startxref\n{table}"), &format!("startxref\n{off}"))));
        }
        for (what, pdf) in refused {
            assert!(!bounded(&pdf), "{what}");
            assert_eq!(fitted(&pdf), None, "{what}");
        }
        // The first object near the start is read without being in the table.
        assert!(!first_object_is_counted(b"%PDF-1.7\n(\n1 0 obj [", &[]));
        assert!(first_object_is_counted(b"%PDF-1.7\n1 0 obj [", &[9]));
    }

    /// `count` pages, each drawing `commands` after `page`'s own.
    fn long(count: usize, commands: &str) -> Vec<u8> {
        let mut doc = Document::load_mem(&page(commands)).unwrap();
        let first = doc.page_iter().next().unwrap();
        let dict = doc.get_dictionary(first).unwrap().clone();
        let above = dict.get(b"Parent").unwrap().as_reference().unwrap();
        let mut kids = vec![Object::Reference(first)];
        kids.extend((1..count).map(|_| Object::Reference(doc.add_object(dict.clone()))));
        set(&mut doc, above, "Count", kids.len() as i64);
        set(&mut doc, above, "Kids", kids);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    #[test]
    fn a_long_report_is_fitted_and_a_costly_document_is_left_alone() {
        let lines: String = (0..60).map(|i| format!("BT /F1 12 Tf 1 0 0 -1 20 {} Tm <002400250024002500240025> Tj ET\n", 40 + i * 17)).collect();
        let report = long(100, &format!("{TO_THE_EDGES}\n{lines}"));
        let started = Instant::now();
        assert!(fitted(&report).is_some());
        let heavy = "q Q ".repeat(500_000);
        for costly in [page(&format!("{TO_THE_EDGES}\n{heavy}")), long(400, &"q Q ".repeat(100_000)), long(501, TO_THE_EDGES)] {
            assert_eq!(fitted(&costly), None);
        }
        // Built without optimisation this takes several times as long as in use.
        assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    }
}

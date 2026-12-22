//! Plain-text print jobs made into A4 PDFs.
//!
//! Accounting programs have a dot-matrix mode (Miracle calls it "Dos Mode"):
//! they send the printer plain text in the DOS character set, with ESC/P codes
//! for bold, narrow or wide characters and line and page breaks, instead of a
//! drawn page. Windows passes those bytes through untouched, so they are laid
//! out here: a fixed-width font on A4, 80 or 132 columns, shrunk to fit.

/// The most memory a conversion holds, as a multiple of the job.
pub const TEXT_MEMORY: usize = 8;
/// A4 in points, and the margin kept clear.
const PAGE_W: f32 = 595.28;
const PAGE_H: f32 = 841.89;
const MARGIN: f32 = 18.0;
/// The printable area in inches.
const FIT_W: f32 = (PAGE_W - 2.0 * MARGIN) / 72.0;
const FIT_H: f32 = (PAGE_H - 2.0 * MARGIN) / 72.0;
/// Never narrower than 80 columns at 10 per inch, so a short note isn't blown up.
const MIN_W: f32 = 8.0;
/// A form this much taller than A4 (12-inch continuous paper) is shrunk onto
/// one page; a longer one is cut into pages.
const SHRINK_UP_TO: f32 = FIT_H * 1.15;
const LINE: f32 = 1.0 / 6.0;
/// More pages than this is not a document.
const MAX_PAGES: usize = 3000;
/// 3000 pages of 132 columns are about this much text; more is not text.
pub const MAX_TEXT_BYTES: usize = 32 * 1024 * 1024;
/// Characters kept for one page, overprinting included.
const MAX_MARKS: usize = 60_000;
/// The widest carriage, in inches: a line that goes on wraps.
const CARRIAGE: f32 = 14.0;
/// Lines of this many inches fit one A4 page at full size.
const PER_PAGE: f32 = (FIT_H / LINE) as u32 as f32 * LINE;

#[derive(Debug, PartialEq)]
pub enum Converted {
    Pdf(Vec<u8>),
    /// Only printer set-up codes: nothing to print.
    Empty,
    /// Not text: binary data, another printer language, or graphics only.
    Unreadable,
    /// Text in letters the built-in fonts can't draw (Gujarati, Hindi…).
    Script,
    /// More text than a document holds.
    TooLarge,
}

/// One character, or one box-drawing piece, placed in inches from the top left.
struct Mark {
    x: f32,
    y: f32,
    width: f32,
    bold: bool,
    underline: bool,
    what: What,
}

enum What {
    Text(u8),
    /// Arms of a line-drawing character: up, down, left, right
    /// (0 = none, 1 = single, 2 = double).
    Box([u8; 4]),
}

#[derive(Default)]
struct Style {
    pitch: f32,
    condensed: bool,
    wide: bool,
    wide_line: bool,
    bold: bool,
    strike: bool,
    underline: bool,
}

impl Style {
    fn start() -> Self {
        Self { pitch: 10.0, ..Self::default() }
    }
    /// Width of one character in inches.
    fn advance(&self) -> f32 {
        let pitch = match (self.condensed, self.pitch) {
            (true, p) if p == 10.0 => 120.0 / 7.0,
            (true, p) if p == 12.0 => 20.0,
            (_, p) => p,
        };
        (if self.wide || self.wide_line { 2.0 } else { 1.0 }) / pitch
    }
}

#[derive(Default)]
struct Sheet {
    marks: Vec<Mark>,
    x: f32,
    y: f32,
    pdf: Pdf,
    /// The form has proved longer than a page: cut it every `PER_PAGE`.
    long: bool,
    /// The page length the job set (ESC C), in inches.
    length: Option<f32>,
    /// The last page ended because it was full, not on a form feed.
    full: bool,
}

impl Sheet {
    fn page_break(&mut self) {
        // A form feed right after a full page is the same page break.
        if !(self.full && self.marks.is_empty() && self.y == 0.0) {
            let marks = std::mem::take(&mut self.marks);
            self.pdf.add(&marks);
        }
        (self.x, self.y, self.long, self.full) = (0.0, 0.0, false, false);
    }

    /// After the paper has moved: end pages that are full.
    fn advanced(&mut self) {
        if let Some(length) = self.length {
            if self.y >= length - 0.001 {
                self.page_break();
                self.full = true;
            }
            return;
        }
        while self.y + LINE > (if self.long { PER_PAGE } else { SHRINK_UP_TO }) + 0.001 && self.pdf.pages <= MAX_PAGES {
            let (page, mut rest): (Vec<Mark>, Vec<Mark>) =
                std::mem::take(&mut self.marks).into_iter().partition(|m| m.y + 0.001 < PER_PAGE);
            for mark in &mut rest {
                mark.y -= PER_PAGE;
            }
            self.pdf.add(&page);
            self.marks = rest;
            self.y -= PER_PAGE;
            self.long = true;
        }
    }
}

/// Code page 437, 0x80..=0xFF.
const CP437: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// Text that came as UTF-8 or UTF-16, turned into the printer's character set.
/// `Ok(None)`: it did not; it is the DOS character set already.
fn decode(data: &[u8]) -> Result<Option<Vec<u8>>, Converted> {
    let utf16 = |big: bool, data: &[u8]| {
        let units = data.chunks_exact(2).map(|c| {
            let pair = [c[0], c[1]];
            if big { u16::from_be_bytes(pair) } else { u16::from_le_bytes(pair) }
        });
        char::decode_utf16(units).map(|c| c.unwrap_or('\u{fffd}')).collect::<String>()
    };
    // Without a mark, UTF-16 shows itself by every other byte being zero.
    let start = &data[..data.len().min(4096)];
    let zeros = start.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
    let text: std::borrow::Cow<str> = if let Some(rest) = data.strip_prefix(b"\xff\xfe") {
        utf16(false, rest).into()
    } else if let Some(rest) = data.strip_prefix(b"\xfe\xff") {
        utf16(true, rest).into()
    } else if start.len() >= 8 && zeros * 10 > start.len() / 2 * 6 {
        utf16(false, data).into()
    } else if let Some(rest) = data.strip_prefix(b"\xef\xbb\xbf") {
        String::from_utf8_lossy(rest)
    } else {
        match std::str::from_utf8(data) {
            Ok(text) if !text.is_ascii() => text.into(),
            _ => return Ok(None),
        }
    };
    let mut out = Vec::with_capacity(text.len());
    for c in text.chars() {
        match c {
            c if c.is_ascii() => out.push(c as u8),
            '₹' => out.extend_from_slice(b"Rs."),
            '€' => out.extend_from_slice(b"EUR"),
            '‘' | '’' => out.push(b'\''),
            '“' | '”' => out.push(b'"'),
            '–' | '—' => out.push(b'-'),
            '…' => out.extend_from_slice(b"..."),
            '•' => out.push(b'*'),
            // Joiners and marks with nothing to draw.
            '\u{200b}'..='\u{200f}' | '\u{feff}' => {}
            c => match CP437.chars().position(|d| d == c) {
                Some(i) => out.push(0x80 + i as u8),
                None => return Err(Converted::Script),
            },
        }
    }
    Ok(Some(out))
}

pub fn to_pdf(data: &[u8]) -> Converted {
    if data.len() > MAX_TEXT_BYTES {
        return Converted::TooLarge;
    }
    // Laser printer languages (PCL, PJL) are not text.
    let other = [b"\x1b%-12345X".as_slice(), b"@PJL", b"\x1bE\x1b&", b"\x1bE\x1b*", b"\x1bE\x1b(", b"\x1b&l"];
    if other.iter().any(|start| data.starts_with(start)) {
        return Converted::Unreadable;
    }
    let decoded = match decode(data) {
        Ok(decoded) => decoded,
        Err(why) => return why,
    };
    let data = match &decoded {
        Some(decoded) => decoded,
        None => {
            // DOS text is mostly plain letters and line drawing.
            let high = data.iter().filter(|&&b| b >= 0x80 && !(0xb0..=0xdf).contains(&b)).count();
            if high > 3 + data.len() * 3 / 10 {
                return Converted::Unreadable;
            }
            data
        }
    };
    let mut sheet = Sheet::default();
    let mut style = Style::start();
    let mut spacing = LINE;
    let (mut unknown, mut graphics) = (0usize, false);
    let mut i = 0;
    // The next byte of a command, or 0 past the end.
    let at = |i: usize| data.get(i).copied().unwrap_or(0);
    while i < data.len() {
        if sheet.pdf.pages > MAX_PAGES {
            return Converted::TooLarge;
        }
        if sheet.marks.len() > MAX_MARKS {
            return Converted::Unreadable;
        }
        let b = data[i];
        i += 1;
        match b {
            b'\r' => sheet.x = 0.0,
            b'\n' => {
                sheet.x = 0.0;
                sheet.y += spacing;
                style.wide_line = false;
                sheet.advanced();
            }
            // Vertical tab: a line down, as without tab stops set.
            0x0b => {
                sheet.y += spacing;
                sheet.advanced();
            }
            0x0c => {
                sheet.page_break();
                style.wide_line = false;
            }
            b'\t' => {
                let step = style.advance() * 8.0;
                sheet.x = (sheet.x / step + 1.001).floor() * step;
            }
            0x08 => sheet.x = (sheet.x - style.advance()).max(0.0),
            0x0f => style.condensed = true,
            0x12 => style.condensed = false,
            0x0e => style.wide_line = true,
            0x14 => style.wide_line = false,
            // Padding, bell, flow control, cancel, end-of-file marker.
            0x00 | 0x07 | 0x11 | 0x13 | 0x18 | 0x1a | 0x7f => {}
            0x1b => {
                let command = at(i);
                i += 1;
                let n = at(i);
                let pair = usize::from(n) | usize::from(at(i + 1)) << 8;
                // How many more bytes belong to the command.
                i += match command {
                    b'@' => {
                        style = Style::start();
                        spacing = LINE;
                        0
                    }
                    b'E' | b'G' => {
                        *(if command == b'E' { &mut style.bold } else { &mut style.strike }) = true;
                        0
                    }
                    b'F' => {
                        style.bold = false;
                        0
                    }
                    b'H' => {
                        style.strike = false;
                        0
                    }
                    b'P' | b'M' | b'g' => {
                        style.pitch = match command {
                            b'P' => 10.0,
                            b'M' => 12.0,
                            _ => 15.0,
                        };
                        0
                    }
                    0x0f => {
                        style.condensed = true;
                        0
                    }
                    0x0e => {
                        style.wide_line = true;
                        0
                    }
                    b'0' => {
                        spacing = 1.0 / 8.0;
                        0
                    }
                    b'2' => {
                        spacing = LINE;
                        0
                    }
                    b'3' => {
                        spacing = f32::from(n) / 180.0;
                        1
                    }
                    b'A' => {
                        spacing = f32::from(n) / 60.0;
                        1
                    }
                    b'J' => {
                        sheet.y += f32::from(n) / 180.0;
                        sheet.advanced();
                        1
                    }
                    b'W' => {
                        style.wide = n & 1 == 1;
                        1
                    }
                    b'!' => {
                        style.pitch = if n & 1 != 0 { 12.0 } else { 10.0 };
                        style.condensed = n & 4 != 0;
                        style.bold = n & 8 != 0;
                        style.strike = n & 16 != 0;
                        style.wide = n & 32 != 0;
                        style.underline = n & 128 != 0;
                        1
                    }
                    b'-' => {
                        style.underline = n & 1 == 1;
                        1
                    }
                    b'$' => {
                        sheet.x = pair as f32 / 60.0;
                        2
                    }
                    b'\\' => {
                        sheet.x = (sheet.x + f32::from(pair as u16 as i16) / 120.0).max(0.0);
                        2
                    }
                    // Page length: in lines, or (after a zero) in inches.
                    b'C' => {
                        let length = if n == 0 { f32::from(at(i + 1)) } else { f32::from(n) * spacing };
                        sheet.length = (length >= 1.0 && length <= 22.0).then_some(length);
                        1 + usize::from(n == 0)
                    }
                    b'N' | b'Q' | b'R' | b'S' | b'U' | b'a' | b'i' | b'k' | b'l' | b'p' | b'r' | b's' | b't' | b'x' | b'j' | b' '
                    | b'%' | b'/' | b'w' => 1,
                    b'?' => 2,
                    b'D' | b'B' => data[i.min(data.len())..].iter().position(|&c| c == 0).map_or(data.len(), |p| p + 1),
                    b'K' | b'L' | b'Y' | b'Z' => {
                        graphics = true;
                        2 + pair
                    }
                    b'*' => {
                        graphics = true;
                        let count = usize::from(at(i + 1)) | usize::from(at(i + 2)) << 8;
                        3 + count * match n {
                            32..=40 => 3,
                            71..=73 => 6,
                            _ => 1,
                        }
                    }
                    b'(' => 3 + (usize::from(at(i + 1)) | usize::from(at(i + 2)) << 8),
                    b'1' | b'4' | b'5' | b'6' | b'7' | b'8' | b'9' | b'<' | b'=' | b'>' | b'O' | b'T' | b'e' | b'f' => 0,
                    _ => {
                        unknown += 1;
                        0
                    }
                };
            }
            1..=31 => unknown += 1,
            _ => {
                let width = style.advance();
                if sheet.x + width > CARRIAGE + 0.001 {
                    sheet.x = 0.0;
                    sheet.y += spacing;
                    sheet.advanced();
                }
                if b != b' ' || style.underline {
                    sheet.full = false;
                    sheet.marks.push(Mark {
                        x: sheet.x,
                        y: sheet.y,
                        width,
                        bold: style.bold || style.strike,
                        underline: style.underline,
                        what: match box_arms(b) {
                            Some(arms) => What::Box(arms),
                            None => What::Text(win_ansi(b)),
                        },
                    });
                }
                sheet.x += width;
            }
        }
    }
    if unknown > 3 + data.len() / 100 {
        return Converted::Unreadable;
    }
    sheet.page_break();
    if sheet.pdf.pages > MAX_PAGES {
        return Converted::TooLarge;
    }
    if sheet.pdf.printed == 0 {
        return if graphics { Converted::Unreadable } else { Converted::Empty };
    }
    Converted::Pdf(sheet.pdf.finish())
}

/// DOS (code page 437) line-drawing characters.
fn box_arms(b: u8) -> Option<[u8; 4]> {
    const ARMS: [&str; 40] = [
        "1100", "1110", "1120", "2210", "0210", "0120", "2220", "2200", "0220", "2020", "2010", "1020", "0110", "1001",
        "1011", "0111", "1101", "0011", "1111", "1102", "2201", "2002", "0202", "2022", "0222", "2202", "0022", "2222",
        "1022", "2011", "0122", "0211", "2001", "1002", "0102", "0201", "2211", "1122", "1010", "0101",
    ];
    let arms = ARMS.get(usize::from(b.checked_sub(0xb3)?))?.as_bytes();
    Some([0, 1, 2, 3].map(|i| arms[i] - b'0'))
}

/// The same character in the PDF's Western character set.
fn win_ansi(b: u8) -> u8 {
    // Code page 437, 0x80..=0xA8.
    const ACCENTED: &[u8] = b"\xc7\xfc\xe9\xe2\xe4\xe0\xe5\xe7\xea\xeb\xe8\xef\xee\xec\xc4\xc5\xc9\xe6\xc6\xf4\xf6\xf2\xfb\xf9\xff\xd6\xdc\xa2\xa3\xa5P\x83\xe1\xed\xf3\xfa\xf1\xd1\xaa\xba\xbf";
    match b {
        0x20..=0x7e => b,
        0x80..=0xa8 => ACCENTED[usize::from(b - 0x80)],
        0xb0..=0xb2 => b':',
        0xdb..=0xdf => b'#',
        0xe1 => 0xdf,
        0xe6 => 0xb5,
        0xf1 => 0xb1,
        0xf8 => 0xb0,
        0xfa | 0xf9 => 0xb7,
        0xfd => 0xb2,
        0xff => b' ',
        _ => b'?',
    }
}

/// The document, built a page at a time so that only one page's characters are
/// held at once.
#[derive(Default)]
struct Pdf {
    /// The page objects and their contents, from object 5 on.
    body: Vec<u8>,
    offsets: Vec<usize>,
    pages: usize,
    /// Pages up to the last one with something on it.
    printed: usize,
    /// Where the body ended and how many objects there were at that page.
    end: (usize, usize),
}

impl Pdf {
    fn object(&mut self, body: &[u8]) {
        self.offsets.push(self.body.len());
        self.body.extend_from_slice(format!("{} 0 obj\n", self.offsets.len() + 4).as_bytes());
        self.body.extend_from_slice(body);
        self.body.extend_from_slice(b"\nendobj\n");
    }

    fn add(&mut self, page: &[Mark]) {
        self.pages += 1;
        if self.pages > MAX_PAGES {
            return;
        }
        let width = page.iter().map(|m| m.x + m.width).fold(MIN_W, f32::max);
        let height = page.iter().map(|m| m.y + LINE).fold(0.0, f32::max);
        let content = draw(page, (FIT_W / width).min(FIT_H / height).min(1.0));
        let n = self.offsets.len() + 5;
        self.object(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {PAGE_W} {PAGE_H}] /Resources << /Font << /F1 3 0 R /F2 4 0 R >> >> /Contents {} 0 R >>",
                n + 1
            )
            .as_bytes(),
        );
        let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        stream.extend_from_slice(&content);
        stream.extend_from_slice(b"\nendstream");
        self.object(&stream);
        if !page.is_empty() {
            (self.printed, self.end) = (self.pages, (self.body.len(), self.offsets.len()));
        }
    }

    /// Blank pages at the end (a closing form feed) are left out.
    fn finish(mut self) -> Vec<u8> {
        self.body.truncate(self.end.0);
        self.offsets.truncate(self.end.1);
        let kids: String = (0..self.printed).map(|i| format!("{} 0 R ", 5 + 2 * i)).collect();
        let head = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            format!("<< /Type /Pages /Count {} /Kids [{kids}] >>", self.printed),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Courier /Encoding /WinAnsiEncoding >>".to_string(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Courier-Bold /Encoding /WinAnsiEncoding >>".to_string(),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(self.offsets.len() + 4);
        for (i, body) in head.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let base = out.len();
        offsets.extend(self.offsets.iter().map(|o| base + o));
        out.reserve(self.body.len() + 24 * offsets.len() + 200);
        out.append(&mut self.body);
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
        for o in &offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offsets.len() + 1).as_bytes());
        out
    }
}

fn draw(page: &[Mark], scale: f32) -> Vec<u8> {
    let px = |x: f32| MARGIN + x * 72.0 * scale;
    // Top of the line, in PDF coordinates (which count from the bottom).
    let py = |y: f32| PAGE_H - MARGIN - y * 72.0 * scale;
    let line_h = LINE * 72.0 * scale;
    let size = 12.0 * scale;
    let mut out = Vec::new();
    let mut i = 0;
    while i < page.len() {
        let first = &page[i];
        let base = py(first.y) - line_h * 0.78;
        match first.what {
            What::Box(arms) => {
                let (left, w) = (px(first.x), first.width * 72.0 * scale);
                let (cx, cy) = (left + w / 2.0, py(first.y) - line_h / 2.0);
                let ends = [(cx, py(first.y)), (cx, py(first.y) - line_h), (left, cy), (left + w, cy)];
                for (arm, (x, y)) in arms.into_iter().zip(ends) {
                    if arm > 0 {
                        let thick = if arm == 2 { 1.6 } else { 0.6 } * scale;
                        out.extend_from_slice(format!("{thick:.2} w {cx:.2} {cy:.2} m {x:.2} {y:.2} l S\n").as_bytes());
                    }
                }
                i += 1;
            }
            What::Text(_) => {
                // Characters that follow on in the same line and style.
                let mut run = Vec::new();
                let mut next_x = first.x;
                while let Some(m) = page.get(i) {
                    let What::Text(c) = m.what else { break };
                    if m.y != first.y || m.bold != first.bold || m.width != first.width || m.underline != first.underline {
                        break;
                    }
                    // Spaces are not stored: pad the gap, or start a new run.
                    let gap = ((m.x - next_x) / m.width).round();
                    if !run.is_empty() && !(0.0..=4.0).contains(&gap) {
                        break;
                    }
                    run.resize(run.len() + gap.max(0.0) as usize, b' ');
                    if matches!(c, b'(' | b')' | b'\\') {
                        run.push(b'\\');
                    }
                    run.push(c);
                    next_x = m.x + m.width;
                    i += 1;
                }
                let font = if first.bold { "F2" } else { "F1" };
                // Courier is 7.2 points wide at size 12: stretch to the pitch.
                let stretch = first.width * 72.0 / 7.2 * 100.0;
                let left = px(first.x);
                out.extend_from_slice(format!("BT /{font} {size:.2} Tf {stretch:.1} Tz {left:.2} {base:.2} Td (").as_bytes());
                out.extend_from_slice(&run);
                out.extend_from_slice(b") Tj ET\n");
                if first.underline {
                    let (right, under) = (px(next_x), base - 1.5 * scale);
                    out.extend_from_slice(format!("{:.2} w {left:.2} {under:.2} m {right:.2} {under:.2} l S\n", 0.6 * scale).as_bytes());
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pdf(data: &[u8]) -> String {
        match to_pdf(data) {
            Converted::Pdf(p) => String::from_utf8_lossy(&p).into_owned(),
            other => panic!("{other:?}"),
        }
    }

    fn pages(data: &[u8]) -> usize {
        pdf(data).matches("/Type /Page ").count()
    }

    #[test]
    fn text_keeps_lines_and_page_breaks() {
        let two = b"\x1b@\x1bEBill\x1bF\r\nline two\r\n\x0cpage two\r\n\x0c";
        let out = pdf(two);
        assert_eq!(pages(two), 2, "the closing form feed adds no page");
        assert!(out.contains("/F2") && out.contains("(Bill) Tj") && out.contains("(line two) Tj") && out.contains("(page two) Tj"));
        assert!(out.contains("/MediaBox [0 0 595.28 841.89]"));
        assert!(out.ends_with("%%EOF\n"));
    }

    #[test]
    fn eighty_and_132_columns_fit_the_width() {
        // Largest right edge of any text run, in points.
        let right_edge = |out: &str| {
            out.lines()
                .filter(|l| l.starts_with("BT "))
                .map(|l| {
                    let parts: Vec<&str> = l.split_whitespace().collect();
                    let (size, stretch, x): (f32, f32, f32) =
                        (parts[2].parse().unwrap(), parts[4].parse().unwrap(), parts[6].parse().unwrap());
                    let text = &l[l.find('(').unwrap() + 1..l.rfind(')').unwrap()];
                    x + text.len() as f32 * size * 0.6 * stretch / 100.0
                })
                .fold(0.0, f32::max)
        };
        let wide = [b"\x0f".as_slice(), &[b'9'; 132], b"\r\n"].concat();
        for data in [[b'8'; 80].to_vec(), wide, [b'7'; 132].to_vec()] {
            let edge = right_edge(&pdf(&data));
            assert!(edge <= PAGE_W - MARGIN + 0.5 && edge > 500.0, "{edge}");
        }
    }

    #[test]
    fn long_text_is_cut_into_pages_and_a_tall_form_is_not() {
        assert_eq!(pages("x\r\n".repeat(200).as_bytes()), 3);
        // 12-inch continuous forms: 72 lines each.
        let forms = format!("{}\x0c{}\x0c", "x\r\n".repeat(72), "y\r\n".repeat(72));
        assert_eq!(pages(forms.as_bytes()), 2);
    }

    #[test]
    fn box_lines_are_drawn_and_codes_are_not_printed() {
        let out = pdf(b"\x1b!\x04\x1b3\x18\xda\xc4\xbf\r\n\xb3A\xb3 (1)\r\n\x1b-\x01u\x1b-\x00");
        assert!(out.contains(" l S\n"));
        assert!(out.contains("(\\(1\\)) Tj") && out.contains("(A) Tj") && !out.contains('\u{1b}'));
    }

    #[test]
    fn what_is_not_text_is_not_printed_as_garbage() {
        assert_eq!(to_pdf(b"\x1b@\x1bP\x0c"), Converted::Empty);
        assert_eq!(to_pdf(b"\x1bK\x02\x00\xff\xff\r\n"), Converted::Unreadable);
        let binary: Vec<u8> = (0..4000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        assert_eq!(to_pdf(&binary), Converted::Unreadable);
    }

    #[test]
    fn other_encodings_are_read_and_other_scripts_are_refused() {
        let utf8 = "Total ₹ 1,234.00 – café\r\n┌──┐\r\n";
        let utf16: Vec<u8> = utf8.encode_utf16().flat_map(u16::to_le_bytes).collect();
        for data in [utf8.as_bytes().to_vec(), [b"\xef\xbb\xbf", utf8.as_bytes()].concat(), [b"\xff\xfe".as_slice(), &utf16].concat(), utf16.clone()] {
            let out = pdf(&data);
            assert!(out.contains("Total Rs. 1,234.00 - caf") && out.contains(" l S\n"), "{out}");
        }
        // DOS box drawing is not mistaken for UTF-8.
        assert!(pdf(b"\xda\xc4\xc4\xbf\r\nBill\r\n").contains("(Bill) Tj"));
        for text in ["કુલ 100", "कुल 100", "中文"] {
            assert_eq!(to_pdf(text.as_bytes()), Converted::Script, "{text}");
        }
    }

    #[test]
    fn a_long_line_shrinks_only_its_page_and_the_set_page_length_is_used() {
        let out = pdf(&[b"short\x0c".as_slice(), &[b'x'; 180], b"\r\n"].concat());
        let size = |out: &str| -> Vec<String> {
            out.lines().filter(|l| l.starts_with("BT ")).map(|l| l.split_whitespace().nth(2).unwrap().to_owned()).collect()
        };
        let (mixed, plain) = (size(&out), size(&pdf(b"short")));
        assert_eq!(mixed[0], plain[0], "the short page keeps its size");
        assert!(mixed[1].parse::<f32>().unwrap() < plain[0].parse().unwrap(), "{mixed:?}");
        // ESC C 72: forms of 72 lines with no form feed between them.
        let forms = format!("\x1bC\x48{}", "x\r\n".repeat(216));
        assert_eq!(pages(forms.as_bytes()), 3);
        let fed = format!("\x1bC\x02{}", "a\r\nb\r\n\x0c".repeat(3));
        assert_eq!(pages(fed.as_bytes()), 3, "a form feed on a full page adds no blank one");
    }

    #[test]
    fn too_much_is_an_error_and_takes_little_memory() {
        assert_eq!(to_pdf(&b"x\x0c".repeat(MAX_PAGES + 1)), Converted::TooLarge);
        assert_eq!(to_pdf(&b"x\r\n".repeat(67 * MAX_PAGES + 100)), Converted::TooLarge);
        assert_eq!(to_pdf(&vec![b' '; MAX_TEXT_BYTES + 1]), Converted::TooLarge);
        let pcl = [b"\x1bE\x1b&l26A".as_slice(), &vec![0xa5; 8 << 20]].concat();
        let binary = vec![0xf3u8; 8 << 20];
        let report = "Sample report line 0123456789 0123456789 0123456789\r\n".repeat(150_000).into_bytes();
        for (data, limit) in [(&pcl, 1 << 20), (&binary, 1 << 20), (&report, TEXT_MEMORY * report.len())] {
            let (result, peak) = peak(|| to_pdf(data));
            println!("{} bytes in: peak {peak} bytes", data.len());
            assert!(peak <= limit, "{peak} for {}", data.len());
            drop(result);
        }
    }

    /// The most memory `f` had allocated at once, on this thread.
    fn peak<T>(f: impl FnOnce() -> T) -> (T, usize) {
        NOW.set(0);
        PEAK.set(0);
        let result = f();
        (result, PEAK.get() as usize)
    }

    thread_local! {
        static NOW: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
        static PEAK: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    }

    /// Counts what each thread holds, for the test above.
    struct Counting;

    unsafe impl std::alloc::GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            let _ = NOW.try_with(|now| {
                now.set(now.get() + layout.size() as isize);
                PEAK.set(PEAK.get().max(now.get()));
            });
            std::alloc::System.alloc(layout)
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            let _ = NOW.try_with(|now| now.set(now.get() - layout.size() as isize));
            std::alloc::System.dealloc(ptr, layout)
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;
}

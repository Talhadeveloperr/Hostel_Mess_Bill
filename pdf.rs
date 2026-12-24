//! Draws the "MESS SERVICE INVOICE/BILL" page: three copies (bank, warden office,
//! depositor) side by side on one Letter page, like the original template.
//!
//! The PDF is written directly with `pdf-writer`: Droid Sans Mono (the template's
//! font) embedded as-is and compressed once at startup, and the logo JPEG passed
//! through untouched, so a bill is generated in well under a millisecond.

use std::sync::OnceLock;

use pdf_writer::types::{FontFlags, TextRenderingMode};
use pdf_writer::{Content, Filter, Finish, Name, Pdf, Rect, Ref, Str, TextStr};

use crate::messbill::Bill;

const LOGO_JPEG: &[u8] = include_bytes!("assets/logo.jpg");
/// Droid Sans Mono (Apache License 2.0), the font used by the original template.
const FONT_TTF: &[u8] = include_bytes!("assets/DroidSansMono.ttf");

/// The font file, zlib-compressed once and reused for every PDF.
fn font_compressed() -> &'static [u8] {
    static COMPRESSED: OnceLock<Vec<u8>> = OnceLock::new();
    COMPRESSED.get_or_init(|| miniz_oxide::deflate::compress_to_vec_zlib(FONT_TTF, 9))
}

// Fixed text of the form.
const ISSUER: &str = "UOG BOYS HOSTELS";
const OFFICE: &str = "Warden Office Boys Hostel";
const PAYABLE_TO: &str = "Payable to: UOG Hostel Mess Fund Boys";
const ACCOUNT: &str = "A/C Number: 6510031945600068";
const BRANCH: &str = "Branch: UOG Hafiz Hayat Campus (The Bank of Punjab)";
const COPIES: [&str; 3] = ["BANK COPY", "WARDEN OFFICE COPY", "DEPOSITOR COPY"];

// The three copies are laid out on the template's portrait Letter page
// (PAGE_W x PAGE_H). All layout numbers below are in "template pixels" (the
// template was designed on a 935 px wide page); SCALE converts them to points.
// `render` then scales that block up to fill a landscape Letter sheet.
const PAGE_W: f32 = 612.0;
const PAGE_H: f32 = 792.0;
const SCALE: f32 = PAGE_W / 935.0;

/// Output sheet: US Letter, landscape.
const SHEET_W: f32 = 792.0;
const SHEET_H: f32 = 612.0;
/// Blank border kept around the copies on the sheet (points).
const SHEET_MARGIN: f32 = 28.0;
const TICKET_W: f32 = 279.0;
const TICKET_H: f32 = 588.0;
const TICKET_X: [f32; 3] = [31.0, 328.0, 625.0]; // left edge of each copy
const TICKET_Y: f32 = 70.0; // top edge

type Rgb = (f32, f32, f32);

/// Diagonal background text printed on every copy.
const WATERMARK: [&str; 2] = ["MESS ATTENDANCE", "BOYS HOSTEL UOG APP"];
const WATERMARK_SIZE: f32 = 15.0;
const WATERMARK_ANGLE: f32 = 35.0; // degrees, rising to the right
/// Printed at the bottom of every copy so the source is clear even on a photocopy.
const SOURCE_LINE: &str = "Generated through UOG Boys Hostel Mess Attendance App";
const PALE_STAMP: Rgb = (0xf2 as f32 / 255.0, 0xf2 as f32 / 255.0, 0xf2 as f32 / 255.0); // #f2f2f2
const PALE_WATERMARK: Rgb = (0xe6 as f32 / 255.0, 0xe6 as f32 / 255.0, 0xe6 as f32 / 255.0); // #e6e6e6

/// Extra space between letters of the blue heading and the invoice title (points).
const TRACKING: f32 = 0.54;

// Droid Sans Mono: every glyph is 0.6001 em wide (1229 / 2048).
const GLYPH: f32 = 0.6001;

// Colours and font sizes below are read from the original template PDF.
const BLACK: Rgb = (0.0, 0.0, 0.0);
const INK: Rgb = BLACK; // all values / notes are pure #000000
const GRAY: Rgb = (0x44 as f32 / 255.0, 0x44 as f32 / 255.0, 0x44 as f32 / 255.0); // #444444
const STAMP_LABEL: Rgb = (0x34 as f32 / 255.0, 0x34 as f32 / 255.0, 0x34 as f32 / 255.0); // #343434
const BLUE: Rgb = (0x1a as f32 / 255.0, 0x73 as f32 / 255.0, 0xe8 as f32 / 255.0); // #1a73e8
const TABLE_HEAD: Rgb = (0xdd as f32 / 255.0, 0xdd as f32 / 255.0, 0xdd as f32 / 255.0); // #dddddd
const FOOTER_RULE: Rgb = (0xbb as f32 / 255.0, 0xbb as f32 / 255.0, 0xbb as f32 / 255.0); // #bbbbbb

#[derive(Clone, Copy)]
enum Font {
    Regular,
    Bold,
}

#[derive(Clone, Copy, PartialEq)]
enum Align {
    Left,
    Center,
    Right,
}

/// Encodes text for the standard fonts' WinAnsi encoding.
fn win_ansi(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| match c {
            ' '..='~' => c as u8,
            '\u{2013}' => 0x96, // en dash
            '\u{2014}' => 0x97, // em dash
            '\u{2018}' => 0x91,
            '\u{2019}' => 0x92,
            '\u{201C}' => 0x93,
            '\u{201D}' => 0x94,
            '\u{00A0}'..='\u{00FF}' => c as u32 as u8,
            _ => b'?',
        })
        .collect()
}

fn text_width(s: &str, size: f32) -> f32 {
    s.chars().count() as f32 * GLYPH * size
}

/// The font size that makes `s` fit in `max_w` points (never above `size`).
fn fit(s: &str, size: f32, max_w: f32) -> f32 {
    let n = s.chars().count().max(1) as f32;
    size.min(max_w / (GLYPH * n))
}

/// One copy of the bill, drawn at a given horizontal offset. Coordinates passed
/// to the drawing helpers are local to the copy, in template pixels, y down.
struct Ticket<'a> {
    c: &'a mut Content,
    ox: f32,
}

impl Ticket<'_> {
    fn x(&self, lx: f32) -> f32 {
        (self.ox + lx) * SCALE
    }
    fn y(&self, ly: f32) -> f32 {
        PAGE_H - (TICKET_Y + ly) * SCALE
    }

    fn fill(&mut self, (r, g, b): Rgb) {
        self.c.set_fill_rgb(r, g, b);
    }
    fn stroke_color(&mut self, (r, g, b): Rgb) {
        self.c.set_stroke_rgb(r, g, b);
    }

    /// Text with its vertical centre at `cy`. `x` is the left edge, centre or
    /// right edge depending on `align`.
    fn text(&mut self, font: Font, size: f32, align: Align, x: f32, cy: f32, color: Rgb, s: &str) {
        self.draw_text(font, size, align, x, cy, color, s, 0.0);
    }

    /// Like `text`, with extra space (in points) after every character.
    #[allow(clippy::too_many_arguments)]
    fn text_spaced(&mut self, font: Font, size: f32, align: Align, x: f32, cy: f32, color: Rgb, s: &str, spacing: f32) {
        self.draw_text(font, size, align, x, cy, color, s, spacing);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(&mut self, font: Font, size: f32, align: Align, x: f32, cy: f32, color: Rgb, s: &str, spacing: f32) {
        let w = text_width(s, size) + spacing * s.chars().count() as f32;
        let px = self.x(x);
        let left = match align {
            Align::Left => px,
            Align::Center => px - w / 2.0,
            Align::Right => px - w,
        };
        let baseline = self.y(cy) - 0.29 * size;
        self.fill(color);
        // Droid Sans Mono has no bold face; like the original template, fake it by
        // also stroking the glyph outlines (about size / 30 thick).
        let bold = matches!(font, Font::Bold);
        if bold {
            self.stroke_color(color);
            self.c.set_line_width(size / 30.0);
            self.c.set_text_rendering_mode(TextRenderingMode::FillStroke);
        }
        self.c.begin_text();
        self.c.set_font(Name(b"F1"), size);
        if spacing != 0.0 {
            self.c.set_char_spacing(spacing);
        }
        self.c.next_line(left, baseline);
        self.c.show(Str(&win_ansi(s)));
        if spacing != 0.0 {
            self.c.set_char_spacing(0.0);
        }
        self.c.end_text();
        if bold {
            self.c.set_text_rendering_mode(TextRenderingMode::Fill);
        }
    }

    fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, width: f32, color: Rgb) {
        self.stroke_color(color);
        self.c.set_line_width(width);
        self.c.move_to(self.x(x1), self.y(y1));
        self.c.line_to(self.x(x2), self.y(y2));
        self.c.stroke();
    }

    fn dashed_line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, width: f32, color: Rgb, dash: [f32; 2]) {
        self.c.save_state();
        self.c.set_dash_pattern(dash, 0.0);
        self.line(x1, y1, x2, y2, width, color);
        self.c.restore_state();
    }

    /// Rectangle with its top-left corner at (x, y), size in template pixels.
    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.c.rect(self.x(x), self.y(y + h), w * SCALE, h * SCALE);
    }

    fn rect_stroke(&mut self, x: f32, y: f32, w: f32, h: f32, width: f32, color: Rgb) {
        self.stroke_color(color);
        self.c.set_line_width(width);
        self.rect(x, y, w, h);
        self.c.stroke();
    }

    fn rect_fill(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgb) {
        self.fill(color);
        self.rect(x, y, w, h);
        self.c.fill_nonzero();
    }

    fn circle_stroke(&mut self, cx: f32, cy: f32, r_px: f32, width: f32) {
        const K: f32 = 0.552_284_75;
        let (cx, cy, r) = (self.x(cx), self.y(cy), r_px * SCALE);
        let k = K * r;
        self.stroke_color(BLACK);
        self.c.set_line_width(width);
        self.c.move_to(cx + r, cy);
        self.c.cubic_to(cx + r, cy + k, cx + k, cy + r, cx, cy + r);
        self.c.cubic_to(cx - k, cy + r, cx - r, cy + k, cx - r, cy);
        self.c.cubic_to(cx - r, cy - k, cx - k, cy - r, cx, cy - r);
        self.c.cubic_to(cx + k, cy - r, cx + r, cy - k, cx + r, cy);
        self.c.close_and_stroke();
    }

    /// Image whose top edge is at `top`, centred on `cx`, `h_px` tall.
    fn image(&mut self, name: Name, aspect: f32, cx: f32, top: f32, h_px: f32) {
        let h = h_px * SCALE;
        let w = h * aspect;
        self.c.save_state();
        self.c.transform([w, 0.0, 0.0, h, self.x(cx) - w / 2.0, self.y(top + h_px)]);
        self.c.x_object(name);
        self.c.restore_state();
    }

    /// A "label ........ value" row of the details block.
    fn field(&mut self, label: &str, label_cy: f32, value: &[(&str, f32)], bold: bool, size: f32, underline: f32) {
        const VALUE_X: f32 = 101.0;
        const RIGHT: f32 = 269.0;
        self.text(Font::Bold, 6.5454, Align::Left, 10.0, label_cy, BLACK, label);
        for &(v, cy) in value {
            let font = if bold { Font::Bold } else { Font::Regular };
            let size = fit(v, size, (RIGHT - VALUE_X) * SCALE);
            self.text(font, size, Align::Left, VALUE_X, cy, BLACK, v);
        }
        self.line(VALUE_X, underline, RIGHT, underline, 0.55, BLACK);
    }

    /// Pale tilted text (one or more centred lines) around (cx, cy), drawn bold.
    /// `angle` is counter-clockwise in degrees.
    fn stamp(&mut self, lines: &[&str], cx: f32, cy: f32, size: f32, angle: f32, color: Rgb) {
        let (sin, cos) = angle.to_radians().sin_cos();
        let (cx, cy) = (self.x(cx), self.y(cy));
        let gap = size * 1.35; // distance between lines

        self.fill(color);
        self.stroke_color(color);
        self.c.set_line_width(size / 30.0);
        self.c.set_text_rendering_mode(TextRenderingMode::FillStroke);
        for (i, line) in lines.iter().enumerate() {
            // Offset of this line's centre from (cx, cy), perpendicular to the baseline.
            let off = ((lines.len() - 1) as f32 / 2.0 - i as f32) * gap - 0.29 * size;
            let half = text_width(line, size) / 2.0;
            let (sx, sy) = (cx - sin * off - cos * half, cy + cos * off - sin * half);
            self.c.begin_text();
            self.c.set_font(Name(b"F1"), size);
            self.c.set_text_matrix([cos, sin, -sin, cos, sx, sy]);
            self.c.show(Str(&win_ansi(line)));
            self.c.end_text();
        }
        self.c.set_text_rendering_mode(TextRenderingMode::Fill);
    }

    fn draw(&mut self, copy: &str, bill: &Bill, logo_aspect: f32) {
        let (left, right, mid) = (10.0, 269.0, 139.5);

        // Background watermark: behind everything else on the copy.
        self.stamp(&WATERMARK, mid, 289.0, WATERMARK_SIZE, WATERMARK_ANGLE, PALE_WATERMARK);

        // Dashed outer border.
        self.c.save_state();
        self.c.set_dash_pattern([2.0, 2.0], 0.0);
        self.rect_stroke(0.0, 0.0, TICKET_W, TICKET_H, 0.55, BLACK);
        self.c.restore_state();

        // Copy label (boxed) and bill number (circled).
        let label_w = text_width(copy, 5.4545) + 9.0;
        self.rect_stroke(9.0, 10.0, label_w / SCALE, 12.0, 0.6, BLACK);
        self.text(Font::Bold, 5.4545, Align::Left, 9.0 + 4.5 / SCALE, 16.0, BLACK, copy);

        self.text(Font::Bold, 4.3636, Align::Center, 252.0, 12.0, BLACK, "BILL NO.");
        self.circle_stroke(252.0, 36.0, 18.0, 0.9);
        let no = bill.bill_no.to_string();
        self.text(Font::Bold, fit(&no, 8.7273, 17.0), Align::Center, 252.0, 36.0, BLACK, &no);

        // Heading and logo.
        self.text_spaced(Font::Bold, 7.0909, Align::Center, mid, 32.0, BLUE, ISSUER, TRACKING);
        self.text(Font::Bold, 5.4545, Align::Center, mid, 43.0, BLACK, OFFICE);
        self.image(Name(b"Logo"), logo_aspect, mid, 55.0, 38.0);

        self.text_spaced(Font::Bold, 7.6364, Align::Center, mid, 115.0, BLACK, "MESS SERVICE INVOICE/BILL:", TRACKING);
        self.text_spaced(Font::Bold, 7.6364, Align::Center, mid, 129.0, BLACK, &bill.month, TRACKING);

        self.text(Font::Regular, 4.9091, Align::Center, mid, 146.0, GRAY, PAYABLE_TO);
        self.text(Font::Bold, 4.9091, Align::Center, mid, 155.0, GRAY, ACCOUNT);
        self.text(Font::Regular, 4.9091, Align::Center, mid, 163.0, GRAY, BRANCH);

        self.line(left, 174.0, right, 174.0, 1.2, BLACK);

        // Student details.
        let (due1, due2) = bill.due_lines();
        self.field("Name", 190.0, &[(&bill.name, 190.0)], true, 6.5454, 199.0);
        self.field("Roll #", 210.0, &[(&bill.roll_no, 210.0)], true, 8.1818, 220.0);
        self.field("Allotment", 229.0, &[(&bill.allotment, 229.0)], false, 6.5454, 238.0);
        self.field("Due Date", 255.0, &[(&due1, 247.0), (&due2, 261.0)], false, 6.5454, 271.0);
        self.field("Fine/Day", 280.0, &[(&bill.fine_per_day_text(), 280.0)], false, 6.5454, 289.0);
        self.field("Max Fine", 299.0, &[(&bill.max_fine_text(), 299.0)], false, 6.5454, 307.0);
        self.field("Valid Upto", 316.0, &[(&bill.valid_upto_text(), 316.0)], false, 6.5454, 325.0);

        // Amount table: header + 3 rows + total row.
        let (top, col1, col2, bottom) = (333.0, 30.0, 153.0, 426.0);
        let rows = [350.0, 367.0, 384.0, 401.0]; // bottom edge of header and each row
        self.rect_fill(left, top, right - left, rows[0] - top, TABLE_HEAD);
        for y in rows {
            self.line(left, y, right, y, 0.6, BLACK);
        }
        self.line(col1, top, col1, rows[3], 0.6, BLACK);
        self.line(col2, top, col2, bottom, 0.6, BLACK);
        self.rect_stroke(left, top, right - left, bottom - top, 1.3, BLACK);

        let cell_right = right - 3.0;
        self.text(Font::Bold, 6.0, Align::Center, (left + col1) / 2.0, 341.5, BLACK, "Sr.");
        self.text(Font::Bold, 6.0, Align::Left, col1 + 3.0, 341.5, BLACK, "Particulars");
        self.text(Font::Bold, 6.0, Align::Right, cell_right, 341.5, BLACK, "Amount (Rs.)");

        let table = [
            ("1", "Units/Heads", bill.units_heads.to_string()),
            ("2", "Mess Bill", bill.mess_bill.to_string()),
            ("3", "Arrears", bill.arrears_text()),
        ];
        for (i, (sr, particulars, amount)) in table.iter().enumerate() {
            let cy = 358.5 + 17.0 * i as f32;
            self.text(Font::Regular, 6.0, Align::Center, (left + col1) / 2.0, cy, INK, sr);
            self.text(Font::Regular, 6.0, Align::Left, col1 + 3.0, cy, INK, particulars);
            self.text(Font::Regular, 6.0, Align::Right, cell_right, cy, INK, amount);
        }
        self.text(Font::Bold, 7.0909, Align::Center, (left + col2) / 2.0, 413.5, BLACK, "TOTAL PAYABLE");
        let total = bill.total_text();
        self.text(Font::Bold, fit(&total, 7.0909, (right - col2 - 6.0) * SCALE), Align::Right, cell_right, 413.5, BLACK, &total);

        // Amount in words.
        self.rect_fill(left, 430.0, 3.0, 10.0, BLACK);
        let words = format!("Rupees: {}", bill.total_in_words());
        let size = fit(&words, 5.4545, (right - left - 6.0) * SCALE);
        self.text(Font::Bold, size, Align::Left, left + 6.0, 435.0, BLACK, &words);

        // Notes.
        self.text(Font::Regular, 6.0, Align::Left, left, 454.0, INK, "1. Payable at BOP \u{2013} Hafiz Hayat Campus Branch.");
        self.text(Font::Regular, 6.0, Align::Left, left, 472.0, INK, "2. Keep the receipt secure for records.");
        let x_fine = left + text_width("3. ", 6.0) / SCALE;
        let x_rest = x_fine + text_width("Fine:", 6.0) / SCALE;
        self.text(Font::Regular, 6.0, Align::Left, left, 490.0, INK, "3. ");
        self.text(Font::Bold, 6.0, Align::Left, x_fine, 490.0, INK, "Fine:");
        let rest = format!(" {} Per Day after due date.", bill.fine_per_day_text());
        self.text(Font::Regular, 6.0, Align::Left, x_rest, 490.0, INK, &rest);

        // Bank stamp box.
        self.c.save_state();
        self.c.set_dash_pattern([3.0, 2.0], 0.0);
        self.rect_stroke(left, 501.0, right - left, 42.0, 1.1, BLACK);
        self.c.restore_state();
        self.text(Font::Bold, 4.3636, Align::Left, left + 2.0, 507.0, STAMP_LABEL, "OFFICIAL BANK STAMP & SIGNATURE");
        self.stamp(&["VERIFIED / PAID"], mid, 523.0, 10.909, 5.0, PALE_STAMP);

        // Footer.
        self.dashed_line(left, 548.0, right, 548.0, 0.5, FOOTER_RULE, [1.0, 1.0]);
        let generated = format!("Generated at: {}", bill.generated_at);
        self.text(Font::Regular, 4.3636, Align::Center, mid, 556.0, GRAY, &generated);
        self.text(Font::Bold, 4.9091, Align::Center, mid, 563.0, BLACK, "System Generated, requires no signature.");
        let size = fit(SOURCE_LINE, 6.0, (right - left) * SCALE);
        self.text(Font::Regular, size, Align::Center, mid, 573.0, GRAY, SOURCE_LINE);
    }
}

/// Width and height of a baseline/progressive JPEG, read from its SOF marker.
fn jpeg_size(data: &[u8]) -> Option<(i32, i32)> {
    let mut i = 2; // skip the SOI marker
    while i + 9 < data.len() {
        if data[i] != 0xFF {
            return None;
        }
        let marker = data[i + 1];
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        if (0xC0..=0xCF).contains(&marker) && ![0xC4, 0xC8, 0xCC].contains(&marker) {
            let h = u16::from_be_bytes([data[i + 5], data[i + 6]]) as i32;
            let w = u16::from_be_bytes([data[i + 7], data[i + 8]]) as i32;
            return Some((w, h));
        }
        i += 2 + len;
    }
    None
}

/// Compresses the embedded font now instead of during the first request.
pub fn warm_up() {
    font_compressed();
}

/// Renders the three-copy bill for one student and returns the PDF bytes.
pub fn render(bill: &Bill) -> Vec<u8> {
    let (logo_w, logo_h) = jpeg_size(LOGO_JPEG).expect("assets/logo.jpg is not a valid JPEG");

    let catalog_id = Ref::new(1);
    let page_tree_id = Ref::new(2);
    let page_id = Ref::new(3);
    let content_id = Ref::new(4);
    let font_id = Ref::new(5);
    let font_desc_id = Ref::new(6);
    let font_file_id = Ref::new(9);
    let logo_id = Ref::new(7);
    let info_id = Ref::new(8);

    // Bounding box of the three copies in design coordinates (y up, from page bottom).
    let (left, right) = (TICKET_X[0] * SCALE, (TICKET_X[2] + TICKET_W) * SCALE);
    let (top, bottom) = (PAGE_H - TICKET_Y * SCALE, PAGE_H - (TICKET_Y + TICKET_H) * SCALE);
    let (block_w, block_h) = (right - left, top - bottom);
    // Scale to the sheet width (limited by height too), centred vertically.
    let k = ((SHEET_W - 2.0 * SHEET_MARGIN) / block_w).min((SHEET_H - 2.0 * SHEET_MARGIN) / block_h);
    let tx = (SHEET_W - k * block_w) / 2.0 - k * left;
    let ty = (SHEET_H - k * block_h) / 2.0 - k * bottom;

    let mut content = Content::new();
    content.save_state();
    content.transform([k, 0.0, 0.0, k, tx, ty]);
    for (copy, ox) in COPIES.iter().zip(TICKET_X) {
        Ticket { c: &mut content, ox }.draw(copy, bill, logo_w as f32 / logo_h as f32);
    }
    content.restore_state();

    let mut pdf = Pdf::new();
    pdf.catalog(catalog_id).pages(page_tree_id);
    pdf.pages(page_tree_id).kids([page_id]).count(1);
    pdf.document_info(info_id)
        .title(TextStr(&format!("Mess bill {} - {}", bill.month, bill.roll_no)))
        .producer(TextStr("bill"));

    let mut page = pdf.page(page_id);
    page.media_box(Rect::new(0.0, 0.0, SHEET_W, SHEET_H));
    page.parent(page_tree_id);
    page.contents(content_id);
    let mut resources = page.resources();
    resources.fonts().pair(Name(b"F1"), font_id);
    resources.x_objects().pair(Name(b"Logo"), logo_id);
    resources.finish();
    page.finish();

    // Embedded TrueType font, addressed with WinAnsi codes (see `win_ansi`).
    let mut font = pdf.indirect(font_id).dict();
    font.pair(Name(b"Type"), Name(b"Font"));
    font.pair(Name(b"Subtype"), Name(b"TrueType"));
    font.pair(Name(b"BaseFont"), Name(b"DroidSansMono"));
    font.pair(Name(b"Encoding"), Name(b"WinAnsiEncoding"));
    font.pair(Name(b"FirstChar"), 32);
    font.pair(Name(b"LastChar"), 255);
    font.pair(Name(b"FontDescriptor"), font_desc_id);
    font.insert(Name(b"Widths")).array().items((32..=255).map(|_| 600.1_f32));
    font.finish();

    pdf.font_descriptor(font_desc_id)
        .name(Name(b"DroidSansMono"))
        .flags(FontFlags::FIXED_PITCH | FontFlags::NON_SYMBOLIC)
        .bbox(Rect::new(-152.0, -271.0, 642.0, 1056.0))
        .italic_angle(0.0)
        .ascent(928.0)
        .descent(-244.0)
        .cap_height(714.0)
        .stem_v(80.0)
        .font_file2(font_file_id);

    let mut font_file = pdf.stream(font_file_id, font_compressed());
    font_file.filter(Filter::FlateDecode);
    font_file.pair(Name(b"Length1"), FONT_TTF.len() as i32);
    font_file.finish();

    let mut logo = pdf.image_xobject(logo_id, LOGO_JPEG);
    logo.filter(Filter::DctDecode);
    logo.width(logo_w);
    logo.height(logo_h);
    logo.color_space().device_rgb();
    logo.bits_per_component(8);
    logo.finish();

    pdf.stream(content_id, &content.finish());
    pdf.finish()
}

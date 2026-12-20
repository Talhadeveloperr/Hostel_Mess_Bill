//! Mess bill data: the input file format, lookup, and all the text formatting
//! (dates, money, amount in words) used on the printed bill.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Input file format (bills.json)
// ---------------------------------------------------------------------------

/// The whole file: month label (e.g. "NOV_26") -> that month's bills.
pub type BillsFile = HashMap<String, MonthData>;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonthData {
    /// "YYYY-MM-DD"
    pub due_date: String,
    /// "YYYY-MM-DD". Defaults to the last day of the due-date month.
    pub valid_upto: Option<String>,
    #[serde(default = "default_fine_per_day")]
    pub fine_per_day: u32,
    #[serde(default = "default_max_fine")]
    pub max_fine: u32,
    /// Printed as-is, e.g. "09/12/2026 04:14 pm". Defaults to the current time.
    pub generated_at: Option<String>,
    /// Roll number -> bill.
    pub students: HashMap<String, StudentBill>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StudentBill {
    pub bill_no: u64,
    pub name: String,
    pub allotment: String,
    pub units_heads: i64,
    pub mess_bill: i64,
    #[serde(default)]
    pub arrears: i64,
}

fn default_fine_per_day() -> u32 {
    30
}
fn default_max_fine() -> u32 {
    600
}

// ---------------------------------------------------------------------------
// A resolved bill, ready to print
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct Bill {
    pub month: String,
    pub roll_no: String,
    pub bill_no: u64,
    pub name: String,
    pub allotment: String,
    pub due_date: Date,
    pub valid_upto: Date,
    pub fine_per_day: u32,
    pub max_fine: u32,
    pub units_heads: i64,
    pub mess_bill: i64,
    pub arrears: i64,
    pub generated_at: String,
}

#[derive(Debug)]
pub enum LookupError {
    /// Month or student not in the file -> 404
    NotFound(String),
    /// Data in the file is unusable (bad date, ...) -> 500
    Invalid(String),
}

impl Bill {
    /// Total payable = mess bill + arrears. ("Units/Heads" is the part of the
    /// mess bill shown for information, it is not added again.)
    pub fn total(&self) -> i64 {
        self.mess_bill + self.arrears
    }

    /// "Thursday 10 - December -" / "2026" (the sample wraps the year to a second line).
    pub fn due_lines(&self) -> (String, String) {
        let d = self.due_date;
        (
            format!("{} {} - {} -", d.weekday_name(), d.d, d.month_name()),
            d.y.to_string(),
        )
    }

    /// "31-December-2026"
    pub fn valid_upto_text(&self) -> String {
        let d = self.valid_upto;
        format!("{}-{}-{}", d.d, d.month_name(), d.y)
    }

    pub fn fine_per_day_text(&self) -> String {
        format!("Rs. {}/-", self.fine_per_day)
    }

    pub fn max_fine_text(&self) -> String {
        format!("Rs. {}/-", self.max_fine)
    }

    /// Arrears cell: "-" when there are none.
    pub fn arrears_text(&self) -> String {
        if self.arrears == 0 {
            "-".to_string()
        } else {
            self.arrears.to_string()
        }
    }

    /// "Rs. 8,070"
    pub fn total_text(&self) -> String {
        format!("Rs. {}", with_commas(self.total()))
    }

    /// "Eight Thousand And Seventy Only"
    pub fn total_in_words(&self) -> String {
        format!("{} Only", amount_in_words(self.total()))
    }

    /// File name for the PDF download.
    pub fn file_name(&self) -> String {
        let clean = |s: &str| -> String {
            s.chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .collect()
        };
        format!("messbill_{}_{}.pdf", clean(&self.month), clean(&self.roll_no))
    }

    /// JSON shown by the endpoint when `?pdf` is not given.
    pub fn to_json(&self) -> Value {
        json!({
            "month": self.month,
            "rollNo": self.roll_no,
            "billNo": self.bill_no,
            "name": self.name,
            "allotment": self.allotment,
            "dueDate": self.due_date.iso(),
            "validUpto": self.valid_upto.iso(),
            "finePerDay": self.fine_per_day,
            "maxFine": self.max_fine,
            "unitsHeads": self.units_heads,
            "messBill": self.mess_bill,
            "arrears": self.arrears,
            "total": self.total(),
            "totalInWords": self.total_in_words(),
            "generatedAt": self.generated_at,
        })
    }
}

/// Finds one student's bill. Month and roll number are matched case-insensitively.
pub fn find_bill(file: &BillsFile, month: &str, student: &str) -> Result<Bill, LookupError> {
    let (month_key, m) = file
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(month))
        .ok_or_else(|| LookupError::NotFound(format!("no bills for month \"{month}\"")))?;

    let (roll, s) = m
        .students
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(student))
        .ok_or_else(|| {
            LookupError::NotFound(format!("no bill for \"{student}\" in month \"{month_key}\""))
        })?;

    let invalid = |what: &str, e: String| {
        LookupError::Invalid(format!("{month_key}: bad {what}: {e}"))
    };
    let due_date = Date::parse(&m.due_date).map_err(|e| invalid("dueDate", e))?;
    let valid_upto = match &m.valid_upto {
        Some(v) => Date::parse(v).map_err(|e| invalid("validUpto", e))?,
        None => due_date.end_of_month(),
    };

    Ok(Bill {
        month: month_key.clone(),
        roll_no: roll.clone(),
        bill_no: s.bill_no,
        name: s.name.clone(),
        allotment: s.allotment.clone(),
        due_date,
        valid_upto,
        fine_per_day: m.fine_per_day,
        max_fine: m.max_fine,
        units_heads: s.units_heads,
        mess_bill: s.mess_bill,
        arrears: s.arrears,
        generated_at: m.generated_at.clone().unwrap_or_else(now_pkt),
    })
}

// ---------------------------------------------------------------------------
// Dates (no external crate needed)
// ---------------------------------------------------------------------------

const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September",
    "October", "November", "December",
];
const WEEKDAYS: [&str; 7] = [
    "Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday",
];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Date {
    pub y: i32,
    pub m: u32,
    pub d: u32,
}

impl Date {
    pub fn parse(s: &str) -> Result<Date, String> {
        let bad = || format!("\"{s}\" is not a date like 2026-12-10");
        let mut it = s.trim().split('-');
        let y: i32 = it.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let m: u32 = it.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let d: u32 = it.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        if it.next().is_some() || !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
            return Err(bad());
        }
        Ok(Date { y, m, d })
    }

    pub fn end_of_month(self) -> Date {
        Date { d: days_in_month(self.y, self.m), ..self }
    }

    pub fn month_name(self) -> &'static str {
        MONTHS[self.m as usize - 1]
    }

    pub fn weekday_name(self) -> &'static str {
        // 1970-01-01 was a Thursday (index 4, Sunday = 0).
        let days = days_from_civil(self.y, self.m, self.d);
        WEEKDAYS[(days + 4).rem_euclid(7) as usize]
    }

    pub fn iso(self) -> String {
        format!("{:04}-{:02}-{:02}", self.y, self.m, self.d)
    }
}

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
    }
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((y + if m <= 2 { 1 } else { 0 }) as i32, m, d)
}

/// "09/12/2026 04:14 pm" in Pakistan time (UTC+5, no DST).
fn now_pkt() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        + 5 * 3600;
    format_timestamp(secs)
}

fn format_timestamp(secs: i64) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(86400));
    let sod = secs.rem_euclid(86400);
    let (h24, min) = (sod / 3600, (sod % 3600) / 60);
    let suffix = if h24 < 12 { "am" } else { "pm" };
    let h12 = match h24 % 12 {
        0 => 12,
        h => h,
    };
    format!("{d:02}/{m:02}/{y:04} {h12:02}:{min:02} {suffix}")
}

// ---------------------------------------------------------------------------
// Money
// ---------------------------------------------------------------------------

/// 8070 -> "8,070"
pub fn with_commas(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

const ONES: [&str; 20] = [
    "", "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Nine", "Ten", "Eleven",
    "Twelve", "Thirteen", "Fourteen", "Fifteen", "Sixteen", "Seventeen", "Eighteen", "Nineteen",
];
const TENS: [&str; 10] = [
    "", "", "Twenty", "Thirty", "Forty", "Fifty", "Sixty", "Seventy", "Eighty", "Ninety",
];

fn below_100(n: u64) -> String {
    if n < 20 {
        ONES[n as usize].to_string()
    } else if n % 10 == 0 {
        TENS[(n / 10) as usize].to_string()
    } else {
        format!("{} {}", TENS[(n / 10) as usize], ONES[(n % 10) as usize])
    }
}

/// Words for a number that is a whole number of hundreds (or < 100), no "And".
fn hundreds_and_up(n: u64) -> String {
    const SCALES: [(u64, &str); 4] = [
        (1_000_000_000, "Billion"),
        (1_000_000, "Million"),
        (1_000, "Thousand"),
        (100, "Hundred"),
    ];
    let mut n = n;
    let mut parts: Vec<String> = Vec::new();
    for (size, name) in SCALES {
        if n >= size {
            let q = n / size;
            // "Hundred" is applied to a number < 10 here; the larger scales to < 1000.
            let q_words = if q < 100 { below_100(q) } else { hundreds_and_up(q) };
            parts.push(format!("{q_words} {name}"));
            n %= size;
        }
    }
    if n > 0 {
        parts.push(below_100(n));
    }
    parts.join(" ")
}

/// 8070 -> "Eight Thousand And Seventy"; 8170 -> "Eight Thousand One Hundred And Seventy".
pub fn amount_in_words(n: i64) -> String {
    if n == 0 {
        return "Zero".to_string();
    }
    let u = n.unsigned_abs();
    let (high, low) = (u - u % 100, u % 100);
    let mut words = String::new();
    if high > 0 {
        words.push_str(&hundreds_and_up(high));
    }
    if low > 0 {
        if !words.is_empty() {
            words.push_str(" And ");
        }
        words.push_str(&below_100(low));
    }
    if n < 0 {
        format!("Minus {words}")
    } else {
        words
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_match_the_sample_bill() {
        assert_eq!(amount_in_words(8070), "Eight Thousand And Seventy");
        assert_eq!(amount_in_words(8170), "Eight Thousand One Hundred And Seventy");
        assert_eq!(amount_in_words(8000), "Eight Thousand");
        assert_eq!(amount_in_words(8005), "Eight Thousand And Five");
        assert_eq!(amount_in_words(105), "One Hundred And Five");
        assert_eq!(amount_in_words(70), "Seventy");
        assert_eq!(amount_in_words(0), "Zero");
        assert_eq!(amount_in_words(123_456), "One Hundred Twenty Three Thousand Four Hundred And Fifty Six");
    }

    #[test]
    fn commas() {
        assert_eq!(with_commas(8070), "8,070");
        assert_eq!(with_commas(999), "999");
        assert_eq!(with_commas(1_234_567), "1,234,567");
    }

    #[test]
    fn dates() {
        let d = Date::parse("2026-12-10").unwrap();
        assert_eq!(d.weekday_name(), "Thursday"); // as on the sample bill
        assert_eq!(d.end_of_month().d, 31);
        assert_eq!(Date::parse("2024-02-10").unwrap().end_of_month().d, 29);
        assert!(Date::parse("2026-02-30").is_err());
        assert!(Date::parse("10-12-2026").is_err());
    }

    #[test]
    fn timestamp_format() {
        // 2026-12-09 11:14:00 UTC = 04:14 pm in Pakistan (+5)
        let secs = days_from_civil(2026, 12, 9) * 86400 + 11 * 3600 + 14 * 60 + 5 * 3600;
        assert_eq!(format_timestamp(secs), "09/12/2026 04:14 pm");
    }
}

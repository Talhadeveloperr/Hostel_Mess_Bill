//! A mess bill built from the fields posted to the API, plus all the text
//! formatting (dates, money, amount in words) used on the printed bill.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_FINE_PER_DAY: u32 = 30;
const DEFAULT_MAX_FINE: u32 = 600;
/// Longest accepted text field (name, allotment, ...).
const MAX_TEXT_LEN: usize = 100;
/// Largest accepted amount, as a sanity check against typos.
const MAX_AMOUNT: i64 = 100_000_000;

// ---------------------------------------------------------------------------
// A bill, ready to print
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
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

impl Bill {
    /// Builds a bill from form fields (`application/x-www-form-urlencoded`).
    ///
    /// | field        | required | example              |
    /// |--------------|----------|----------------------|
    /// | month        | yes      | NOV_26               |
    /// | rollNo       | yes      | 23021519-005         |
    /// | billNo       | yes      | 188                  |
    /// | name         | yes      | Muhammad Talha Khalid|
    /// | allotment    | yes      | B-13 (H1-ABH)        |
    /// | dueDate      | yes      | 2026-12-10           |
    /// | unitsHeads   | yes      | 7520                 |
    /// | messBill     | yes      | 8070                 |
    /// | arrears      | no (0)   | 0                    |
    /// | validUpto    | no       | 2026-12-31 (default: end of the due-date month) |
    /// | finePerDay   | no (30)  | 30                   |
    /// | maxFine      | no (600) | 600                  |
    ///
    /// Key names ignore case, `_`, `-` and spaces, so `bill_no` and `BillNo` work too.
    /// "Generated at" is always the server's current time; a posted value is ignored.
    ///
    /// On failure returns every problem found, one message per field.
    pub fn from_form(form: &HashMap<String, String>) -> Result<Bill, Vec<String>> {
        let fields: HashMap<String, &str> = form
            .iter()
            .map(|(k, v)| (normalize_key(k), v.trim()))
            .collect();
        let mut errors: Vec<String> = Vec::new();

        let get = |key: &str| fields.get(key).copied().filter(|v| !v.is_empty());

        let mut text = |key: &str, label: &str| -> String {
            match get(key) {
                None => {
                    errors.push(format!("{label} is required"));
                    String::new()
                }
                Some(v) if v.chars().count() > MAX_TEXT_LEN => {
                    errors.push(format!("{label} is longer than {MAX_TEXT_LEN} characters"));
                    String::new()
                }
                Some(v) => v.to_string(),
            }
        };
        let month = text("month", "month");
        let roll_no = text("rollno", "rollNo");
        let name = text("name", "name");
        let allotment = text("allotment", "allotment");

        fn number<T: std::str::FromStr>(
            errors: &mut Vec<String>,
            value: Option<&str>,
            label: &str,
            default: Option<T>,
        ) -> Option<T> {
            match value {
                None => {
                    if default.is_none() {
                        errors.push(format!("{label} is required"));
                    }
                    default
                }
                Some(v) => match v.parse::<T>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        errors.push(format!("{label} must be a whole number, got \"{v}\""));
                        None
                    }
                },
            }
        }
        let bill_no = number::<u64>(&mut errors, get("billno"), "billNo", None);
        let units_heads = number::<i64>(&mut errors, get("unitsheads"), "unitsHeads", None);
        let mess_bill = number::<i64>(&mut errors, get("messbill"), "messBill", None);
        let arrears = number::<i64>(&mut errors, get("arrears"), "arrears", Some(0));
        let fine_per_day = number::<u32>(&mut errors, get("fineperday"), "finePerDay", Some(DEFAULT_FINE_PER_DAY));
        let max_fine = number::<u32>(&mut errors, get("maxfine"), "maxFine", Some(DEFAULT_MAX_FINE));

        for (label, v) in [("unitsHeads", units_heads), ("messBill", mess_bill), ("arrears", arrears)] {
            if v.map_or(false, |v| v.abs() > MAX_AMOUNT) {
                errors.push(format!("{label} is out of range"));
            }
        }

        let mut date = |key: &str, label: &str| -> Option<Date> {
            match get(key) {
                None => {
                    if label != "validUpto" {
                        errors.push(format!("{label} is required"));
                    }
                    None
                }
                Some(v) => match Date::parse(v) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        errors.push(format!("{label}: {e}"));
                        None
                    }
                },
            }
        };
        let due_date = date("duedate", "dueDate");
        let valid_upto = date("validupto", "validUpto");

        if !errors.is_empty() {
            return Err(errors);
        }
        // No errors, so every required value is present.
        let due_date = due_date.unwrap();
        Ok(Bill {
            month,
            roll_no,
            bill_no: bill_no.unwrap(),
            name,
            allotment,
            due_date,
            valid_upto: valid_upto.unwrap_or_else(|| due_date.end_of_month()),
            fine_per_day: fine_per_day.unwrap(),
            max_fine: max_fine.unwrap(),
            units_heads: units_heads.unwrap(),
            mess_bill: mess_bill.unwrap(),
            arrears: arrears.unwrap(),
            generated_at: now_pkt(),
        })
    }

    /// Everything that is printed on the bill, as canonical JSON, except "generated at".
    /// Two bills with the same fingerprint are the same document.
    pub fn fingerprint(&self) -> String {
        let iso = |d: Date| format!("{:04}-{:02}-{:02}", d.y, d.m, d.d);
        serde_json::json!({
            "month": self.month,
            "rollNo": self.roll_no,
            "billNo": self.bill_no,
            "name": self.name,
            "allotment": self.allotment,
            "dueDate": iso(self.due_date),
            "validUpto": iso(self.valid_upto),
            "finePerDay": self.fine_per_day,
            "maxFine": self.max_fine,
            "unitsHeads": self.units_heads,
            "messBill": self.mess_bill,
            "arrears": self.arrears,
        })
        .to_string()
    }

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
}

/// "billNo", "bill_no" and "Bill-No" all become "billno".
fn normalize_key(k: &str) -> String {
    k.chars()
        .filter(|c| !matches!(c, '_' | '-' | ' '))
        .flat_map(char::to_lowercase)
        .collect()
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
        if it.next().is_some() || !(1900..=2200).contains(&y) || !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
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

/// Current UTC time as (year, month, day, hour, minute, second).
pub fn utc_now_parts() -> (i32, u32, u32, u32, u32, u32) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d) = civil_from_days(secs.div_euclid(86400));
    let sod = secs.rem_euclid(86400) as u32;
    (y, m, d, sod / 3600, (sod % 3600) / 60, sod % 60)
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

    fn form(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    const VALID: [(&str, &str); 9] = [
        ("month", "NOV_26"),
        ("rollNo", "23021519-005"),
        ("billNo", "188"),
        ("name", "Muhammad Talha Khalid"),
        ("allotment", "B-13 (H1-ABH)"),
        ("dueDate", "2026-12-10"),
        ("unitsHeads", "7520"),
        ("messBill", "8070"),
        ("generatedAt", "ignored"),
    ];

    #[test]
    fn form_builds_the_sample_bill() {
        let bill = Bill::from_form(&form(&VALID)).unwrap();
        assert_eq!(bill.total_text(), "Rs. 8,070");
        assert_eq!(bill.arrears_text(), "-");
        assert_eq!(bill.valid_upto_text(), "31-December-2026"); // default: end of month
        assert_eq!(bill.fine_per_day, 30);
        assert_eq!(bill.max_fine, 600);
        assert_ne!(bill.generated_at, "ignored"); // always generated by the server
    }

    #[test]
    fn form_key_names_are_forgiving() {
        let mut pairs = VALID.to_vec();
        pairs.retain(|(k, _)| *k != "rollNo" && *k != "billNo");
        pairs.push(("ROLL_NO", "23021519-005"));
        pairs.push(("bill-no", "188"));
        assert!(Bill::from_form(&form(&pairs)).is_ok());
    }

    #[test]
    fn form_reports_every_problem() {
        let errors = Bill::from_form(&form(&[("month", "NOV_26"), ("billNo", "abc"), ("dueDate", "10/12/2026")]))
            .unwrap_err();
        let all = errors.join("; ");
        for expected in ["rollNo is required", "name is required", "billNo must be", "dueDate:", "messBill is required"] {
            assert!(all.contains(expected), "{expected} not in: {all}");
        }
    }
}

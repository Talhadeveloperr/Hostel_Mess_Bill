//! SQLite storage: every API request, and every version of every bill.
//!
//! * `requests` - one row per call to POST /messbill (what was sent, what happened).
//! * `bills`    - one row per student per month per version, with the document's key/URL
//!                in the bucket. A new version is only added when the data changed.

use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};

use crate::messbill::utc_now_parts;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS bills (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    month          TEXT    NOT NULL,
    roll_no        TEXT    NOT NULL,
    version        INTEGER NOT NULL,
    data           TEXT    NOT NULL,  -- everything printed on the bill (JSON); compared to detect changes
    name           TEXT    NOT NULL,
    total          INTEGER NOT NULL,
    generated_at   TEXT    NOT NULL,  -- as printed on the bill
    status         TEXT    NOT NULL,  -- uploaded
    r2_key         TEXT    NOT NULL,
    url            TEXT    NOT NULL,
    url_expires_at INTEGER,           -- unix seconds; NULL for a permanent public URL
    created_at     TEXT    NOT NULL,  -- UTC
    UNIQUE (month, roll_no, version)
);
CREATE TABLE IF NOT EXISTS requests (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    received_at TEXT    NOT NULL,     -- UTC
    finished_at TEXT,
    month       TEXT,
    roll_no     TEXT,
    payload     TEXT    NOT NULL,     -- the form body exactly as received
    status      TEXT    NOT NULL,     -- processing | created | unchanged | invalid | failed
    http_status INTEGER,
    version     INTEGER,              -- bill version returned / created
    error       TEXT
);
CREATE INDEX IF NOT EXISTS requests_student ON requests (month, roll_no);
";

pub struct Db {
    conn: Mutex<Connection>,
}

/// One stored bill version.
pub struct StoredBill {
    pub version: u32,
    pub data: String,
    pub generated_at: String,
    pub key: String,
    pub url_expires_at: Option<i64>,
}

pub struct NewBill<'a> {
    pub month: &'a str,
    pub roll_no: &'a str,
    pub version: u32,
    pub data: &'a str,
    pub name: &'a str,
    pub total: i64,
    pub generated_at: &'a str,
    pub key: &'a str,
    pub url: &'a str,
    pub url_expires_at: Option<i64>,
}

fn e(err: rusqlite::Error) -> String {
    format!("database error: {err}")
}

impl Db {
    pub fn open(path: &Path) -> Result<Db, String> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
        }
        let conn = Connection::open(path).map_err(|err| format!("cannot open {}: {err}", path.display()))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 5000;")
            .map_err(e)?;
        conn.execute_batch(SCHEMA).map_err(e)?;
        Ok(Db { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        // A poisoned lock only means another request panicked; the connection is still fine.
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Records a request that has just arrived; returns its id.
    pub fn start_request(&self, payload: &str) -> Result<i64, String> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO requests (received_at, payload, status) VALUES (?1, ?2, 'processing')",
            params![now_iso(), payload],
        )
        .map_err(e)?;
        Ok(conn.last_insert_rowid())
    }

    /// Stores how the request ended.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_request(
        &self,
        id: i64,
        status: &str,
        http_status: u16,
        month: Option<&str>,
        roll_no: Option<&str>,
        version: Option<u32>,
        error: Option<&str>,
    ) -> Result<(), String> {
        self.conn()
            .execute(
                "UPDATE requests SET finished_at = ?2, status = ?3, http_status = ?4,
                     month = ?5, roll_no = ?6, version = ?7, error = ?8 WHERE id = ?1",
                params![id, now_iso(), status, http_status, month, roll_no, version, error],
            )
            .map(|_| ())
            .map_err(e)
    }

    /// The newest stored version of a student's bill for the month.
    pub fn latest_bill(&self, month: &str, roll_no: &str) -> Result<Option<StoredBill>, String> {
        self.conn()
            .query_row(
                "SELECT version, data, generated_at, r2_key, url_expires_at FROM bills
                 WHERE month = ?1 AND roll_no = ?2 ORDER BY version DESC LIMIT 1",
                params![month, roll_no],
                |r| {
                    Ok(StoredBill {
                        version: r.get(0)?,
                        data: r.get(1)?,
                        generated_at: r.get(2)?,
                        key: r.get(3)?,
                        url_expires_at: r.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(e)
    }

    pub fn insert_bill(&self, b: &NewBill) -> Result<(), String> {
        self.conn()
            .execute(
                "INSERT INTO bills (month, roll_no, version, data, name, total, generated_at, status,
                                    r2_key, url, url_expires_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'uploaded', ?8, ?9, ?10, ?11)",
                params![
                    b.month, b.roll_no, b.version, b.data, b.name, b.total, b.generated_at, b.key, b.url,
                    b.url_expires_at, now_iso()
                ],
            )
            .map(|_| ())
            .map_err(e)
    }

    /// Replaces an expired presigned link with a fresh one.
    pub fn update_url(&self, month: &str, roll_no: &str, version: u32, url: &str, expires_at: Option<i64>) -> Result<(), String> {
        self.conn()
            .execute(
                "UPDATE bills SET url = ?4, url_expires_at = ?5 WHERE month = ?1 AND roll_no = ?2 AND version = ?3",
                params![month, roll_no, version, url, expires_at],
            )
            .map(|_| ())
            .map_err(e)
    }
}

pub fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// `2026-12-26T04:27:26Z`
fn now_iso() -> String {
    let (y, mo, d, h, mi, s) = utc_now_parts();
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> (Db, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("bill-{name}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (Db::open(&path).unwrap(), path)
    }

    #[test]
    fn bills_and_requests_round_trip() {
        let (db, path) = temp_db("roundtrip");
        assert!(db.latest_bill("NOV_26", "1").unwrap().is_none());

        let bill = |version, data| NewBill {
            month: "NOV_26", roll_no: "1", version, data, name: "A", total: 10,
            generated_at: "now", key: "messbill/NOV_26/1v1.pdf", url: "u", url_expires_at: Some(5),
        };
        db.insert_bill(&bill(1, "{a}")).unwrap();
        db.insert_bill(&bill(2, "{b}")).unwrap();
        assert!(db.insert_bill(&bill(2, "{c}")).is_err()); // (month, roll, version) is unique

        let latest = db.latest_bill("NOV_26", "1").unwrap().unwrap();
        assert_eq!((latest.version, latest.data.as_str()), (2, "{b}"));
        assert!(db.latest_bill("DEC_26", "1").unwrap().is_none());

        db.update_url("NOV_26", "1", 2, "fresh", None).unwrap();
        let latest = db.latest_bill("NOV_26", "1").unwrap().unwrap();
        assert_eq!(latest.url_expires_at, None);

        let id = db.start_request("month=NOV_26").unwrap();
        db.finish_request(id, "created", 201, Some("NOV_26"), Some("1"), Some(2), None).unwrap();
        drop(db);
        let _ = std::fs::remove_file(&path);
    }
}

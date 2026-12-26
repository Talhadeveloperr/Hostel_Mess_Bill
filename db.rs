//! SQLite storage: every API request, and every version of every bill.
//!
//! * `requests` - one row per call to POST /messbill (what was sent, what happened).
//! * `bills`    - one row per student per month per version, with the document's key/URL
//!                in the bucket. A new version is only added when the data changed.
//! * `batches` / `batch_items` - bulk submissions (POST /messbill/batches): one row per
//!                batch and one per student, which is also the job queue the workers read.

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
CREATE TABLE IF NOT EXISTS batches (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    reference  TEXT    NOT NULL UNIQUE,  -- chosen by the caller; the same reference is the same batch
    total      INTEGER NOT NULL,
    created_at TEXT    NOT NULL          -- UTC
);
CREATE TABLE IF NOT EXISTS batch_items (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    batch_id    INTEGER NOT NULL REFERENCES batches (id),
    month       TEXT    NOT NULL,
    roll_no     TEXT    NOT NULL,
    name        TEXT    NOT NULL DEFAULT '',
    payload     TEXT    NOT NULL,         -- the bill's form fields (JSON object)
    status      TEXT    NOT NULL,         -- PENDING | PROCESSING | SUCCESS | FAILED
    attempts    INTEGER NOT NULL DEFAULT 0,
    lease_until INTEGER,                  -- unix seconds; a worker that dies leaves PROCESSING behind
    changed     INTEGER,                  -- 1 = new version created, 0 = unchanged
    version     INTEGER,
    bill_no     INTEGER,
    total       INTEGER,
    error       TEXT,
    retryable   INTEGER NOT NULL DEFAULT 0,
    started_at  TEXT,
    completed_at TEXT,
    UNIQUE (batch_id, month, roll_no)
);
CREATE INDEX IF NOT EXISTS batch_items_queue ON batch_items (status, id);
CREATE INDEX IF NOT EXISTS batch_items_batch ON batch_items (batch_id, status);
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

/// A student to put in a new batch.
pub struct NewItem {
    pub month: String,
    pub roll_no: String,
    pub name: String,
    pub payload: String,
    /// `PENDING`, or `FAILED` for data that is invalid already.
    pub status: &'static str,
    pub error: Option<String>,
}

/// A job taken by a worker.
pub struct Claimed {
    pub id: i64,
    pub payload: String,
}

pub struct BatchInfo {
    pub id: i64,
    pub reference: String,
    pub total: i64,
    pub created_at: String,
}

#[derive(Default)]
pub struct Counts {
    pub pending: i64,
    pub processing: i64,
    pub success: i64,
    pub failed: i64,
}

pub struct ItemResult {
    pub roll_no: String,
    pub name: String,
    pub status: String,
    pub changed: Option<bool>,
    pub version: Option<i64>,
    pub bill_no: Option<i64>,
    pub total: Option<i64>,
    pub attempts: i64,
    pub error: Option<String>,
    pub retryable: bool,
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

    // ---- batches -----------------------------------------------------------

    /// Stores a batch and all its students. A reference that exists already returns the
    /// existing batch (`true`) and stores nothing, so submitting twice cannot double the work.
    pub fn create_batch(&self, reference: &str, items: &[NewItem]) -> Result<(BatchInfo, bool), String> {
        let mut conn = self.conn();
        if let Some(found) = batch_where(&conn, "reference = ?1", params![reference])? {
            return Ok((found, true));
        }
        let tx = conn.transaction().map_err(e)?;
        let now = now_iso();
        tx.execute(
            "INSERT INTO batches (reference, total, created_at) VALUES (?1, ?2, ?3)",
            params![reference, items.len() as i64, now],
        )
        .map_err(e)?;
        let id = tx.last_insert_rowid();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO batch_items (batch_id, month, roll_no, name, payload, status, error, completed_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(e)?;
            for it in items {
                let done = (it.status == "FAILED").then(|| now.clone());
                insert
                    .execute(params![id, it.month, it.roll_no, it.name, it.payload, it.status, it.error, done])
                    .map_err(e)?;
            }
        }
        tx.commit().map_err(e)?;
        Ok((BatchInfo { id, reference: reference.to_string(), total: items.len() as i64, created_at: now }, false))
    }

    pub fn batch(&self, id: i64) -> Result<Option<BatchInfo>, String> {
        batch_where(&self.conn(), "id = ?1", params![id])
    }

    /// Takes the oldest waiting student for a worker. One statement, so two workers
    /// can never get the same one.
    pub fn claim_item(&self, lease_seconds: i64) -> Result<Option<Claimed>, String> {
        self.conn()
            .query_row(
                "UPDATE batch_items
                    SET status = 'PROCESSING', lease_until = ?1, started_at = COALESCE(started_at, ?2)
                  WHERE id = (SELECT id FROM batch_items WHERE status = 'PENDING' ORDER BY id LIMIT 1)
              RETURNING id, payload",
                params![now_unix() + lease_seconds, now_iso()],
                |r| Ok(Claimed { id: r.get(0)?, payload: r.get(1)? }),
            )
            .optional()
            .map_err(e)
    }

    /// Counts a new attempt and extends the lease; returns the attempt number.
    pub fn start_attempt(&self, id: i64, lease_seconds: i64) -> Result<i64, String> {
        self.conn()
            .query_row(
                "UPDATE batch_items SET attempts = attempts + 1, lease_until = ?2
                  WHERE id = ?1 AND status = 'PROCESSING' RETURNING attempts",
                params![id, now_unix() + lease_seconds],
                |r| r.get(0),
            )
            .map_err(e)
    }

    pub fn item_succeeded(&self, id: i64, changed: bool, version: u32, bill_no: u64, total: i64) -> Result<(), String> {
        self.conn()
            .execute(
                "UPDATE batch_items SET status = 'SUCCESS', changed = ?2, version = ?3, bill_no = ?4, total = ?5,
                        error = NULL, retryable = 0, lease_until = NULL, completed_at = ?6
                  WHERE id = ?1 AND status = 'PROCESSING'",
                params![id, changed, version, bill_no as i64, total, now_iso()],
            )
            .map(|_| ())
            .map_err(e)
    }

    pub fn item_failed(&self, id: i64, error: &str, retryable: bool) -> Result<(), String> {
        self.conn()
            .execute(
                "UPDATE batch_items SET status = 'FAILED', error = ?2, retryable = ?3, lease_until = NULL, completed_at = ?4
                  WHERE id = ?1 AND status = 'PROCESSING'",
                params![id, error, retryable, now_iso()],
            )
            .map(|_| ())
            .map_err(e)
    }

    /// Puts jobs whose worker vanished (lease over) back in the queue.
    /// `now` far in the future = every PROCESSING job (used once at start-up).
    pub fn requeue_stale(&self, now: i64) -> Result<usize, String> {
        self.conn()
            .execute(
                "UPDATE batch_items SET status = 'PENDING', lease_until = NULL
                  WHERE status = 'PROCESSING' AND (lease_until IS NULL OR lease_until < ?1)",
                params![now],
            )
            .map_err(e)
    }

    /// Failed students whose failure was temporary go back in the queue.
    pub fn retry_failed(&self, batch_id: i64) -> Result<usize, String> {
        self.conn()
            .execute(
                "UPDATE batch_items SET status = 'PENDING', attempts = 0, error = NULL, retryable = 0, completed_at = NULL
                  WHERE batch_id = ?1 AND status = 'FAILED' AND retryable = 1",
                params![batch_id],
            )
            .map_err(e)
    }

    /// Progress, counted from the students' own rows.
    pub fn counts(&self, batch_id: i64) -> Result<Counts, String> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT status, COUNT(*) FROM batch_items WHERE batch_id = ?1 GROUP BY status")
            .map_err(e)?;
        let rows = stmt
            .query_map(params![batch_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(e)?;
        let mut c = Counts::default();
        for row in rows {
            let (status, n) = row.map_err(e)?;
            match status.as_str() {
                "PENDING" => c.pending = n,
                "PROCESSING" => c.processing = n,
                "SUCCESS" => c.success = n,
                "FAILED" => c.failed = n,
                _ => {}
            }
        }
        Ok(c)
    }

    /// One page of students' results, in submission order. `status` filters (e.g. FAILED).
    pub fn results(&self, batch_id: i64, status: Option<&str>, offset: i64, limit: i64) -> Result<Vec<ItemResult>, String> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare(
                "SELECT roll_no, name, status, changed, version, bill_no, total, attempts, error, retryable
                   FROM batch_items WHERE batch_id = ?1 AND (?2 IS NULL OR status = ?2)
                  ORDER BY id LIMIT ?3 OFFSET ?4",
            )
            .map_err(e)?;
        let rows = stmt
            .query_map(params![batch_id, status, limit, offset], |r| {
                Ok(ItemResult {
                    roll_no: r.get(0)?,
                    name: r.get(1)?,
                    status: r.get(2)?,
                    changed: r.get::<_, Option<i64>>(3)?.map(|v| v != 0),
                    version: r.get(4)?,
                    bill_no: r.get(5)?,
                    total: r.get(6)?,
                    attempts: r.get(7)?,
                    error: r.get(8)?,
                    retryable: r.get::<_, i64>(9)? != 0,
                })
            })
            .map_err(e)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(e)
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

fn batch_where(conn: &Connection, filter: &str, args: impl rusqlite::Params) -> Result<Option<BatchInfo>, String> {
    conn.query_row(
        &format!("SELECT id, reference, total, created_at FROM batches WHERE {filter}"),
        args,
        |r| Ok(BatchInfo { id: r.get(0)?, reference: r.get(1)?, total: r.get(2)?, created_at: r.get(3)? }),
    )
    .optional()
    .map_err(e)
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

    fn item(roll: &str, status: &'static str) -> NewItem {
        NewItem {
            month: "DEC_26".into(), roll_no: roll.into(), name: roll.into(), payload: "{}".into(), status,
            error: (status == "FAILED").then(|| "bad data".to_string()),
        }
    }

    #[test]
    fn batch_queue_claims_each_student_once() {
        let (db, path) = temp_db("batch");
        let (b, existing) = db.create_batch("DEC_26-a", &[item("1", "PENDING"), item("2", "PENDING"), item("3", "FAILED")]).unwrap();
        assert!(!existing);
        // the same reference is the same batch, nothing is stored twice
        let (again, existing) = db.create_batch("DEC_26-a", &[item("9", "PENDING")]).unwrap();
        assert!(existing && again.id == b.id && again.total == 3);

        let c = db.counts(b.id).unwrap();
        assert_eq!((c.pending, c.failed), (2, 1));

        let first = db.claim_item(60).unwrap().unwrap();
        let second = db.claim_item(60).unwrap().unwrap();
        assert_ne!(first.id, second.id);
        assert!(db.claim_item(60).unwrap().is_none()); // the failed one is not a job

        assert_eq!(db.start_attempt(first.id, 60).unwrap(), 1);
        assert_eq!(db.start_attempt(first.id, 60).unwrap(), 2);
        db.item_succeeded(first.id, true, 1, 7, 100).unwrap();
        db.item_failed(second.id, "R2 timeout", true).unwrap();

        // a finished job cannot be changed by a late/stale worker
        db.item_failed(first.id, "late", true).unwrap();
        let c = db.counts(b.id).unwrap();
        assert_eq!((c.success, c.failed, c.processing), (1, 2, 0));

        // only the temporary failure is retried, not the invalid data
        assert_eq!(db.retry_failed(b.id).unwrap(), 1);
        let again = db.claim_item(60).unwrap().unwrap();
        assert_eq!(again.id, second.id);

        // a worker that vanished: its job comes back once the lease is over
        assert_eq!(db.requeue_stale(now_unix()).unwrap(), 0);
        assert_eq!(db.requeue_stale(now_unix() + 3600).unwrap(), 1);

        let rows = db.results(b.id, None, 0, 10).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].status, "SUCCESS");
        assert_eq!(db.results(b.id, Some("FAILED"), 0, 10).unwrap().len(), 1);
        assert_eq!(db.results(b.id, None, 1, 1).unwrap()[0].roll_no, "2");
        drop(db);
        let _ = std::fs::remove_file(&path);
    }
}

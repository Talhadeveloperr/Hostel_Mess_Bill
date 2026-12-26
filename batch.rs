//! Bulk billing: POST /messbill/batches takes a whole month's students at once,
//! stores them as jobs and answers straight away; a few background workers then make
//! each bill (PDF + R2 upload) one student at a time.
//!
//! * `POST /messbill/batches`              submit (202; the same `batchReference` again = 200, same batch)
//! * `GET  /messbill/batches/{id}`         progress
//! * `GET  /messbill/batches/{id}/results` one page of per-student results (`status`, `offset`, `limit`)
//! * `POST /messbill/batches/{id}/retry`   put the students that failed for a temporary reason back in the queue
//!
//! The queue is the `batch_items` table, so jobs survive a restart: on start-up every job
//! that was in progress goes back to waiting, and a job whose worker vanished is
//! recovered when its lease runs out.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Map, Value};

use crate::{db, messbill, r2, AppState};

/// A job is "owned" by a worker for this long; every attempt renews it.
const LEASE_SECONDS: i64 = 120;
/// Waits before the 2nd, 3rd and 4th attempt (plus up to a second of jitter).
const RETRY_WAITS: [u64; 3] = [2, 5, 15];
const DEFAULT_PAGE: i64 = 500;
const MAX_PAGE: i64 = 1000;

fn reply(code: StatusCode, body: Value) -> Response {
    (code, Json(body)).into_response()
}

fn bad_request(message: impl Into<String>) -> Response {
    reply(StatusCode::BAD_REQUEST, json!({ "success": false, "message": message.into() }))
}

fn db_error(e: String) -> Response {
    eprintln!("{e}");
    reply(StatusCode::INTERNAL_SERVER_ERROR, json!({ "success": false, "message": "database unavailable" }))
}

// ---------------------------------------------------------------------------
// Submit
// ---------------------------------------------------------------------------

/// POST /messbill/batches
///
/// ```json
/// { "batchReference": "DEC_26-3f9a1c",
///   "common":   { "month": "DEC_26", "dueDate": "2027-01-10", "validUpto": "2027-01-31",
///                 "finePerDay": 30, "maxFine": 600 },
///   "students": [ { "rollNo": "23021519-005", "billNo": 179, "name": "...", "allotment": "B-13 (H1-ABH)",
///                   "unitsHeads": 2290, "messBill": 3435, "arrears": 0 }, ... ] }
/// ```
///
/// `common` is optional and fills in any field a student does not have itself. The fields
/// are the same as for POST /messbill. A student whose data is invalid is stored as
/// FAILED (with the reasons) and does not stop the others.
pub async fn submit(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Result<Response, Response> {
    crate::authorize(&st, &headers)?;
    if st.r2.is_none() {
        return Err(reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "success": false, "message": "R2 is not configured on the server" }),
        ));
    }
    let doc: Value = serde_json::from_slice(&body).map_err(|e| bad_request(format!("the body must be JSON: {e}")))?;

    let reference = doc.get("batchReference").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if reference.is_empty()
        || reference.len() > 100
        || !reference.chars().all(|c| c.is_ascii_alphanumeric() || "_-.:".contains(c))
    {
        return Err(bad_request(
            "batchReference is required: up to 100 letters, digits and _ - . : (the same reference is the same batch)",
        ));
    }
    let students = doc
        .get("students")
        .and_then(Value::as_array)
        .ok_or_else(|| bad_request("students must be a list"))?;
    if students.is_empty() {
        return Err(bad_request("students is empty"));
    }
    if students.len() > st.batch_max {
        return Err(bad_request(format!("too many students: {} (the limit is {})", students.len(), st.batch_max)));
    }
    let common = match doc.get("common") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map),
        Some(_) => return Err(bad_request("common must be an object")),
    };

    let mut items = Vec::with_capacity(students.len());
    let mut seen = HashSet::new();
    let mut duplicates = Vec::new();
    let mut invalid = 0usize;
    for (index, student) in students.iter().enumerate() {
        let Some(student) = student.as_object() else {
            return Err(bad_request(format!("student {} is not an object", index + 1)));
        };
        let item = match form_of(common, student) {
            Err(problem) => failed_item(&HashMap::new(), index, problem),
            Ok(form) => match messbill::Bill::from_form(&form) {
                Ok(bill) => db::NewItem {
                    month: r2::safe_segment(&bill.month),
                    roll_no: r2::safe_segment(&bill.roll_no),
                    name: bill.name.clone(),
                    payload: serde_json::to_string(&form).unwrap_or_default(),
                    status: "PENDING",
                    error: None,
                },
                Err(errors) => failed_item(&form, index, errors.join("; ")),
            },
        };
        if item.status == "FAILED" {
            invalid += 1;
        }
        if !seen.insert((item.month.clone(), item.roll_no.clone())) {
            duplicates.push(item.roll_no.clone());
        }
        items.push(item);
    }
    if !duplicates.is_empty() {
        duplicates.truncate(5);
        return Err(bad_request(format!("the same student appears twice in the batch: {}", duplicates.join(", "))));
    }

    let (info, existing) = st.db.create_batch(reference, &items).map_err(db_error)?;
    if !existing {
        println!("batch {} accepted: {} students ({invalid} invalid)", info.reference, info.total);
        st.wake.notify_waiters();
    }
    let counts = st.db.counts(info.id).map_err(db_error)?;
    Ok(reply(
        if existing { StatusCode::OK } else { StatusCode::ACCEPTED },
        json!({
            "success": true,
            "batchId": public_id(&info),
            "reference": info.reference,
            "total": info.total,
            "invalid": invalid,
            "status": status_of(&counts),
            "existing": existing,
            "message": if existing { "This batch was already submitted" } else { "Batch accepted successfully" },
        }),
    ))
}

/// The bill's form fields: `common` first, then the student's own values on top.
fn form_of(common: Option<&Map<String, Value>>, student: &Map<String, Value>) -> Result<HashMap<String, String>, String> {
    let mut form = HashMap::new();
    for (key, value) in common.into_iter().flatten().chain(student.iter()) {
        match value {
            Value::Null => {}
            Value::String(text) => {
                form.insert(key.clone(), text.clone());
            }
            Value::Number(n) => {
                // 179.0 is sent as 179: bills only take whole numbers
                let text = match (n.as_i64(), n.as_f64()) {
                    (Some(i), _) => i.to_string(),
                    (None, Some(f)) if f.fract() == 0.0 && f.abs() < 1e15 => (f as i64).to_string(),
                    _ => n.to_string(),
                };
                form.insert(key.clone(), text);
            }
            _ => return Err(format!("{key} must be text or a number")),
        }
    }
    Ok(form)
}

fn raw_field(form: &HashMap<String, String>, wanted: &str) -> String {
    form.iter()
        .find(|(k, _)| k.chars().filter(|c| !matches!(c, '_' | '-' | ' ')).flat_map(char::to_lowercase).eq(wanted.chars()))
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_default()
}

/// A student whose data is invalid: stored as FAILED so the caller sees why.
fn failed_item(form: &HashMap<String, String>, index: usize, error: String) -> db::NewItem {
    let roll = raw_field(form, "rollno");
    db::NewItem {
        month: r2::safe_segment(&raw_field(form, "month")),
        roll_no: if roll.is_empty() { format!("#{}", index + 1) } else { r2::safe_segment(&roll) },
        name: raw_field(form, "name"),
        payload: serde_json::to_string(form).unwrap_or_default(),
        status: "FAILED",
        error: Some(error),
    }
}

// ---------------------------------------------------------------------------
// Progress and results
// ---------------------------------------------------------------------------

/// `batch_20261226_0007`
fn public_id(info: &db::BatchInfo) -> String {
    let day: String = info.created_at.chars().take(10).filter(|c| c.is_ascii_digit()).collect();
    format!("batch_{day}_{:04}", info.id)
}

fn parse_id(text: &str) -> Option<i64> {
    text.rsplit('_').next()?.parse().ok()
}

fn status_of(c: &db::Counts) -> &'static str {
    if c.pending + c.processing == 0 {
        "COMPLETED"
    } else if c.processing > 0 || c.success + c.failed > 0 {
        "RUNNING"
    } else {
        "QUEUED"
    }
}

fn progress_json(info: &db::BatchInfo, c: &db::Counts) -> Value {
    let processed = c.success + c.failed;
    let percent = if info.total > 0 { (processed as f64 * 10000.0 / info.total as f64).round() / 100.0 } else { 100.0 };
    json!({
        "batchId": public_id(info),
        "reference": info.reference,
        "status": status_of(c),
        "total": info.total,
        "pending": c.pending,
        "processing": c.processing,
        "processed": processed,
        "successful": c.success,
        "failed": c.failed,
        "progressPercent": percent,
        "createdAt": info.created_at,
    })
}

fn find_batch(st: &AppState, id: &str) -> Result<db::BatchInfo, Response> {
    let not_found = || reply(StatusCode::NOT_FOUND, json!({ "success": false, "message": "batch not found" }));
    let numeric = parse_id(id).ok_or_else(not_found)?;
    st.db.batch(numeric).map_err(db_error)?.ok_or_else(not_found)
}

/// GET /messbill/batches/{id}
pub async fn progress(State(st): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Result<Response, Response> {
    crate::authorize(&st, &headers)?;
    let info = find_batch(&st, &id)?;
    let counts = st.db.counts(info.id).map_err(db_error)?;
    Ok(reply(StatusCode::OK, progress_json(&info, &counts)))
}

/// GET /messbill/batches/{id}/results?status=FAILED&offset=0&limit=500
pub async fn results(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, Response> {
    crate::authorize(&st, &headers)?;
    let info = find_batch(&st, &id)?;

    let status = match query.get("status").map(|s| s.trim().to_ascii_uppercase()).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) if ["PENDING", "PROCESSING", "SUCCESS", "FAILED"].contains(&s.as_str()) => Some(s),
        Some(_) => return Err(bad_request("status must be PENDING, PROCESSING, SUCCESS or FAILED")),
    };
    let number = |key: &str, default: i64| query.get(key).and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(default);
    let offset = number("offset", 0).max(0);
    let limit = number("limit", DEFAULT_PAGE).clamp(1, MAX_PAGE);

    let counts = st.db.counts(info.id).map_err(db_error)?;
    let rows = st.db.results(info.id, status.as_deref(), offset, limit).map_err(db_error)?;
    let returned = rows.len() as i64;
    let rows: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "rollNo": r.roll_no,
                "name": r.name,
                "status": r.status,
                "changed": r.changed,
                "version": r.version,
                "billNo": r.bill_no,
                "total": r.total,
                "attempts": r.attempts,
                "error": r.error,
                "retryable": r.retryable,
            })
        })
        .collect();

    let mut body = progress_json(&info, &counts);
    let extra = body.as_object_mut().expect("object");
    extra.insert("offset".into(), json!(offset));
    extra.insert("limit".into(), json!(limit));
    extra.insert("returned".into(), json!(returned));
    extra.insert("hasMore".into(), json!(returned == limit));
    extra.insert("results".into(), Value::Array(rows));
    Ok(reply(StatusCode::OK, body))
}

/// POST /messbill/batches/{id}/retry - only students that failed for a temporary reason
/// (R2 or database trouble); successful ones are never processed again.
pub async fn retry(State(st): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Result<Response, Response> {
    crate::authorize(&st, &headers)?;
    let info = find_batch(&st, &id)?;
    let requeued = st.db.retry_failed(info.id).map_err(db_error)?;
    if requeued > 0 {
        st.wake.notify_waiters();
    }
    let counts = st.db.counts(info.id).map_err(db_error)?;
    let mut body = progress_json(&info, &counts);
    body.as_object_mut().expect("object").insert("requeued".into(), json!(requeued));
    Ok(reply(StatusCode::OK, body))
}

// ---------------------------------------------------------------------------
// Workers
// ---------------------------------------------------------------------------

/// Starts `count` workers (each does one student at a time) and the job that recovers
/// students whose worker vanished. Call once, inside the Tokio runtime.
pub fn start_workers(st: &AppState, count: usize) {
    // Nobody is working yet, so whatever is marked PROCESSING was cut off by a restart.
    match st.db.requeue_stale(i64::MAX) {
        Ok(0) => {}
        Ok(n) => println!("{n} unfinished student(s) from before the restart are back in the queue"),
        Err(e) => eprintln!("{e}"),
    }
    for number in 1..=count {
        tokio::spawn(worker(st.clone(), number));
    }
    let st = st.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            match st.db.requeue_stale(db::now_unix()) {
                Ok(0) => {}
                Ok(n) => {
                    println!("{n} student(s) whose worker stopped are back in the queue");
                    st.wake.notify_waiters();
                }
                Err(e) => eprintln!("{e}"),
            }
        }
    });
    println!("{count} batch worker(s) running");
}

async fn worker(st: AppState, number: usize) {
    loop {
        match st.db.claim_item(LEASE_SECONDS) {
            Ok(Some(job)) => process(&st, number, job).await,
            Ok(None) => {
                // nothing to do: sleep until a batch arrives (or look again in 2 s)
                tokio::select! {
                    _ = st.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
            Err(e) => {
                eprintln!("worker {number}: {e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

/// One student: up to 4 attempts, waiting 2 s, 5 s and 15 s in between, but only for
/// temporary problems. Bad data fails at once.
async fn process(st: &AppState, number: usize, job: db::Claimed) {
    let outcome = attempt_loop(st, number, &job).await;
    let saved = match outcome {
        Ok(done) => st.db.item_succeeded(job.id, done.created, done.version, done.bill_no, done.total),
        Err((error, retryable)) => {
            eprintln!("worker {number}: job {} failed: {error}", job.id);
            st.db.item_failed(job.id, &error.chars().take(300).collect::<String>(), retryable)
        }
    };
    if let Err(e) = saved {
        // the job stays PROCESSING and comes back when its lease runs out
        eprintln!("worker {number}: could not save the result of job {}: {e}", job.id);
    }
}

async fn attempt_loop(st: &AppState, number: usize, job: &db::Claimed) -> Result<crate::Done, (String, bool)> {
    let form: HashMap<String, String> =
        serde_json::from_str(&job.payload).map_err(|e| (format!("stored data is unreadable: {e}"), false))?;
    let r2 = st.r2.clone().ok_or_else(|| ("R2 is not configured on the server".to_string(), true))?;

    loop {
        let attempt = st.db.start_attempt(job.id, LEASE_SECONDS).map_err(|e| (e, true))?;
        match crate::make_bill(st, &r2, &form).await {
            Ok(done) => return Ok(done),
            Err(fail) => {
                let wait = RETRY_WAITS.get(attempt as usize - 1).copied();
                match wait {
                    Some(seconds) if fail.retryable => {
                        eprintln!("worker {number}: attempt {attempt} failed ({}), trying again in {seconds}s", fail.detail);
                        tokio::time::sleep(Duration::from_secs(seconds) + jitter()).await;
                    }
                    _ => return Err((fail.detail, fail.retryable)),
                }
            }
        }
    }
}

/// Up to one second, so retries from several workers do not all land together.
fn jitter() -> Duration {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    Duration::from_millis((nanos % 1000) as u64)
}

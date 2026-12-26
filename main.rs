mod batch;
mod db;
mod messbill;
mod pdf;
mod r2;

use std::collections::HashMap;
use std::sync::Arc;
use std::{env, fs};

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

type ApiError = (StatusCode, String);
type ApiResult = Result<Json<Value>, ApiError>;

#[derive(Clone)]
struct AppState {
    /// Attendance data (`data.json`) used by /totals, /summary, /students.
    data_file: String,
    /// Bearer token required by POST /messbill (`API_TOKEN` in .env). `None` = not configured.
    api_token: Option<String>,
    /// Where generated bills are stored. `None` = R2 not configured.
    r2: Option<Arc<r2::R2>>,
    /// Request log and bill versions.
    db: Arc<db::Db>,
    /// One lock per student and month, so two requests (or workers) for the same
    /// student cannot both pick the same version number. Different students run in parallel.
    student_locks: Arc<StudentLocks>,
    /// Wakes the batch workers when a batch is submitted.
    wake: Arc<tokio::sync::Notify>,
    /// Largest number of students accepted in one batch.
    batch_max: usize,
}

#[derive(Default)]
struct StudentLocks(std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl StudentLocks {
    fn get(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.0.lock().unwrap_or_else(|p| p.into_inner());
        map.entry(key.to_string()).or_default().clone()
    }
}

const MEALS: [&str; 3] = ["breakfast", "lunch", "dinner"];

/// Rust port of `sum_meal_units` from `api validation/main.py`:
/// adds up `student[meal_key].units` for every student whose meal is an
/// object with a numeric `units` field.
fn sum_meal_units(students: &[Value], meal_key: &str) -> f64 {
    students
        .iter()
        .filter_map(|s| s.get(meal_key))
        .filter_map(|meal| meal.as_object())
        .filter_map(|meal| meal.get("units"))
        .filter_map(|units| units.as_f64()) // as_f64 is None for bools / non-numbers
        .sum()
}

/// Whole numbers are rendered as integers (480, not 480.0).
fn num(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        json!(v as i64)
    } else {
        json!(v)
    }
}

fn students_of(data: &Value) -> &[Value] {
    data.get("students")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn totals_of(data: &Value) -> Value {
    let students = students_of(data);
    let mut units = serde_json::Map::new();
    for meal in MEALS {
        units.insert(meal.to_string(), num(sum_meal_units(students, meal)));
    }
    json!({
        "date": data.get("date").cloned().unwrap_or(Value::Null),
        "totalStudents": students.len(),
        "units": units,
    })
}

/// The data file is re-read on every request so edits show up without a restart.
fn load(path: &str) -> Result<Value, ApiError> {
    let text = fs::read_to_string(path).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("cannot read {path}: {e}"),
        )
    })?;
    serde_json::from_str(&text).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("invalid JSON in {path}: {e}"),
        )
    })
}

/// GET /health
async fn health() -> Json<Value> {
    Json(json!({ "status": "okay" }))
}

/// GET /totals — total units per meal from the data file.
async fn totals(State(st): State<AppState>) -> ApiResult {
    Ok(Json(totals_of(&load(&st.data_file)?)))
}

/// POST /totals — same calculation on a JSON body of the same shape as data.json.
async fn totals_post(Json(data): Json<Value>) -> ApiResult {
    if !data.get("students").map_or(false, Value::is_array) {
        return Err((
            StatusCode::BAD_REQUEST,
            "body must be an object with a \"students\" array".into(),
        ));
    }
    Ok(Json(totals_of(&data)))
}

/// GET /summary — the `summary` block of the data file.
async fn summary(State(st): State<AppState>) -> ApiResult {
    let data = load(&st.data_file)?;
    Ok(Json(json!({
        "date": data.get("date").cloned().unwrap_or(Value::Null),
        "totalStudents": data.get("totalStudents").cloned().unwrap_or(Value::Null),
        "summary": data.get("summary").cloned().unwrap_or(Value::Null),
    })))
}

/// GET /students — all student records.
async fn students(State(st): State<AppState>) -> ApiResult {
    let data = load(&st.data_file)?;
    Ok(Json(Value::Array(students_of(&data).to_vec())))
}

/// POST /messbill
///
/// Header:  `Authorization: Bearer <API_TOKEN>`
/// Body:    `application/x-www-form-urlencoded`, one key per bill field (see
///          `messbill::Bill::from_form`). "Generated at" is set by the server.
///
/// The bucket holds one PDF per student per month,
/// `messbill/<month>/UOG_Boys_Hostels_Mess_Attendance_<month>_<rollNo>.pdf`, always the
/// latest version. The version history (v1, v2, ...) is kept in the database.
///
/// * First request for a student and month: the PDF is created and uploaded, and
///   version 1 is stored in the database (201).
/// * Same data again: nothing is generated or uploaded, the current version is
///   returned (200, `"changed": false`).
/// * Changed data: the new PDF replaces the file in the bucket and the database gets
///   a new version, v2, v3, ... (201).
///
/// Response body (JSON): `changed`, `billNo`, `rollNo`, `total`, `generatedAt`, `version`.
/// The document's URL is stored in the database (`bills.url`), not returned.
///
/// Every request (and how it ended) is also recorded in the `requests` table.
async fn messbill_create(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Response> {
    authorize(&st, &headers)?;
    let Some(r2) = st.r2.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "R2 is not configured on the server (R2_ACCOUNT_ID, R2_ACCESS_KEY_ID, R2_SECRET_ACCESS_KEY, R2_REPORTS_BUCKET)",
        )
            .into_response());
    };

    // Log the request before doing anything with it (only authenticated requests are logged).
    let raw = String::from_utf8_lossy(&body);
    let payload: String = raw.chars().take(4000).collect();
    let request_id = st.db.start_request(&payload).map_err(|e| {
        eprintln!("{e}");
        (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable").into_response()
    })?;

    let outcome = process_bill(&st, &r2, &headers, &body).await;

    let (response, status, http, student, version, error) = match outcome {
        Ok(done) => {
            let code = if done.created { StatusCode::CREATED } else { StatusCode::OK };
            (
                (code, Json(done.body)).into_response(),
                if done.created { "created" } else { "unchanged" },
                code,
                Some((done.month, done.roll_no)),
                Some(done.version),
                None,
            )
        }
        Err(fail) => {
            eprintln!("request {request_id} {}: {}", fail.status, fail.detail);
            (
                (fail.http, fail.message).into_response(),
                fail.status,
                fail.http,
                fail.student,
                None,
                Some(fail.detail),
            )
        }
    };
    let (month, roll) = student.unzip();
    if let Err(e) = st.db.finish_request(request_id, status, http.as_u16(), month.as_deref(), roll.as_deref(), version, error.as_deref()) {
        eprintln!("could not update request {request_id}: {e}");
    }
    Ok(response)
}

/// A request that did not produce a bill.
struct Fail {
    http: StatusCode,
    /// Shown to the caller.
    message: String,
    /// Stored in the database and logged (may contain more detail).
    detail: String,
    /// `invalid` (the caller's fault) or `failed` (ours).
    status: &'static str,
    student: Option<(String, String)>,
    /// Worth trying again later (R2 or database trouble), as opposed to bad data.
    retryable: bool,
}

impl Fail {
    fn invalid(http: StatusCode, message: String) -> Fail {
        Fail { http, detail: message.clone(), message, status: "invalid", student: None, retryable: false }
    }
    fn server(message: &str, detail: String, student: &(String, String)) -> Fail {
        Fail {
            http: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.to_string(),
            detail,
            status: "failed",
            student: Some(student.clone()),
            retryable: true,
        }
    }
}

/// Timeouts, 408, 429 and 5xx from R2 are temporary; other 4xx answers (bad credentials, ...) are not.
fn r2_error_is_temporary(err: &str) -> bool {
    match err
        .strip_prefix("R2 answered ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|code| code.parse::<u16>().ok())
    {
        Some(code) => code == 408 || code == 429 || code >= 500,
        None => true, // the request itself failed (network, timeout)
    }
}

struct Done {
    created: bool,
    month: String,
    roll_no: String,
    version: u32,
    bill_no: u64,
    total: i64,
    body: Value,
}

async fn process_bill(st: &AppState, r2: &r2::R2, headers: &HeaderMap, body: &Bytes) -> Result<Done, Fail> {
    let is_form = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map_or(false, |v| {
            v.trim_start().to_ascii_lowercase().starts_with("application/x-www-form-urlencoded")
        });
    if !is_form {
        return Err(Fail::invalid(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "send the fields as application/x-www-form-urlencoded".to_string(),
        ));
    }
    let form: HashMap<String, String> = serde_urlencoded::from_bytes(body)
        .map_err(|e| Fail::invalid(StatusCode::BAD_REQUEST, format!("invalid form body: {e}")))?;
    make_bill(st, r2, &form).await
}

/// Makes (or finds) one student's bill from its form fields: the work behind both
/// POST /messbill and the batch workers.
async fn make_bill(st: &AppState, r2: &r2::R2, form: &HashMap<String, String>) -> Result<Done, Fail> {
    let bill = messbill::Bill::from_form(form)
        .map_err(|errors| Fail::invalid(StatusCode::BAD_REQUEST, errors.join("\n")))?;

    // Same cleaned names as used in the bucket's folder structure.
    let student = (r2::safe_segment(&bill.month), r2::safe_segment(&bill.roll_no));
    let (month, roll) = (student.0.as_str(), student.1.as_str());
    let data = bill.fingerprint();

    let student_lock = st.student_locks.get(&format!("{month}/{roll}"));
    let _one_at_a_time = student_lock.lock().await;
    let db_error = |e: String| Fail::server("database error", e, &student);

    let latest = st.db.latest_bill(month, roll).map_err(db_error)?;

    // Nothing changed since the last version: hand back the existing document.
    if let Some(last) = latest.as_ref().filter(|l| l.data == data) {
        // A stored presigned link that is (nearly) expired is replaced in the database;
        // computing it needs no request to R2.
        if last.url_expires_at.map_or(false, |t| t < db::now_unix() + 24 * 3600) {
            let (fresh, lifetime) = r2.url_for(&last.key);
            let expires_at = lifetime.map(|s| db::now_unix() + s as i64);
            st.db.update_url(month, roll, last.version, &fresh, expires_at).map_err(db_error)?;
        }
        return Ok(Done {
            created: false,
            month: student.0.clone(),
            roll_no: student.1.clone(),
            version: last.version,
            bill_no: bill.bill_no,
            total: bill.total(),
            body: json!({
                "changed": false,
                "billNo": bill.bill_no,
                "rollNo": bill.roll_no,
                "total": bill.total(),
                "generatedAt": last.generated_at,
                "version": last.version,
            }),
        });
    }

    // New student/month, or the data changed: make the next version.
    let version = latest.map_or(1, |l| l.version + 1);
    // CPU work: keep it off the async threads so other requests and workers keep moving.
    let for_pdf = bill.clone();
    let pdf = tokio::task::spawn_blocking(move || pdf::render(&for_pdf))
        .await
        .map_err(|e| Fail::server("could not create the PDF", e.to_string(), &student))?;
    let uploaded = r2
        .upload(&bill.month, &bill.roll_no, pdf)
        .await
        .map_err(|e| Fail {
            http: StatusCode::BAD_GATEWAY,
            message: "could not store the bill in R2".to_string(),
            retryable: r2_error_is_temporary(&e),
            detail: e,
            status: "failed",
            student: Some(student.clone()),
        })?;
    let expires_at = uploaded.url_expires_in.map(|s| db::now_unix() + s as i64);
    st.db
        .insert_bill(&db::NewBill {
            month,
            roll_no: roll,
            version,
            data: &data,
            name: &bill.name,
            total: bill.total(),
            generated_at: &bill.generated_at,
            key: &uploaded.key,
            url: &uploaded.url,
            url_expires_at: expires_at,
        })
        .map_err(|e| Fail::server("uploaded, but could not be saved in the database", e, &student))?;
    println!("stored {} as version {version} (1 request to R2)", uploaded.key);

    Ok(Done {
        created: true,
        month: student.0.clone(),
        roll_no: student.1.clone(),
        version,
        bill_no: bill.bill_no,
        total: bill.total(),
        body: json!({
            "changed": true,
            "billNo": bill.bill_no,
            "rollNo": bill.roll_no,
            "total": bill.total(),
            "generatedAt": bill.generated_at,
            "version": version,
        }),
    })
}

/// Checks `Authorization: Bearer <token>` against `API_TOKEN`.
fn authorize(st: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(expected) = st.api_token.as_deref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "API_TOKEN is not configured on the server",
        )
            .into_response());
    };
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let (scheme, token) = v.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(token.trim())
        });
    match given {
        Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => Ok(()),
        _ => Err((
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "missing or invalid bearer token",
        )
            .into_response()),
    }
}

/// Compares secrets without stopping at the first differing byte.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= (a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0)) as usize;
    }
    diff == 0
}

/// A whole number from the environment, kept between `min` and `max`.
fn env_number(name: &str, default: usize, min: usize, max: usize) -> usize {
    match env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok()) {
        Some(n) => n.clamp(min, max),
        None => default,
    }
}

#[tokio::main]
async fn main() {
    // Load .env (if there is one) before reading any settings.
    dotenvy::dotenv().ok();
    let data_file =
        env::var("DATA_FILE").unwrap_or_else(|_| "../api validation/data.json".to_string());
    let api_token = env::var("API_TOKEN").ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    if api_token.is_none() {
        eprintln!("WARNING: API_TOKEN is not set - POST /messbill will answer 503 until it is");
    }
    let r2 = match r2::R2::from_env() {
        Ok(Some(r2)) => {
            println!("R2 uploads enabled (bucket: {})", r2.bucket());
            Some(Arc::new(r2))
        }
        Ok(None) => {
            eprintln!("WARNING: R2_* settings not set - POST /messbill will answer 503 until they are");
            None
        }
        Err(e) => {
            eprintln!("WARNING: {e} - POST /messbill will answer 503 until it is fixed");
            None
        }
    };
    let database_file = env::var("DATABASE_FILE").unwrap_or_else(|_| "state/bill.db".to_string());
    let db = db::Db::open(std::path::Path::new(&database_file))
        .unwrap_or_else(|e| panic!("{e}"));
    println!("database: {database_file}");
    pdf::warm_up();
    let port = env::var("PORT").unwrap_or_else(|_| "3000".to_string());
    let workers = env_number("BATCH_WORKERS", 5, 1, 32);
    let state = AppState {
        data_file: data_file.clone(),
        api_token,
        r2,
        db: Arc::new(db),
        student_locks: Arc::new(StudentLocks::default()),
        wake: Arc::new(tokio::sync::Notify::new()),
        batch_max: env_number("BATCH_MAX", 2000, 1, 20_000),
    };

    let app = Router::new()
        .route("/health", get(health))
        .route("/totals", get(totals))
        .route("/totals", post(totals_post))
        .route("/summary", get(summary))
        .route("/students", get(students))
        .route(
            "/messbill",
            post(messbill_create).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/messbill/batches",
            post(batch::submit).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route("/messbill/batches/:id", get(batch::progress))
        .route("/messbill/batches/:id/results", get(batch::results))
        .route("/messbill/batches/:id/retry", post(batch::retry))
        .with_state(state.clone());

    batch::start_workers(&state, workers);

    let addr = format!("0.0.0.0:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("cannot bind {addr}: {e}"));
    println!("listening on http://{addr} (data file: {data_file})");
    axum::serve(listener, app).await.expect("server error");
}

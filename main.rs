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
/// Creates the bill PDF, uploads it to the R2 bucket as
/// `messbill/<month>/<rollNo>v<version>.pdf` (a new version on every call) and returns
/// the document's URL as JSON.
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

    let is_form = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map_or(false, |v| {
            v.trim_start().to_ascii_lowercase().starts_with("application/x-www-form-urlencoded")
        });
    if !is_form {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "send the fields as application/x-www-form-urlencoded".to_string(),
        )
            .into_response());
    }

    let form: HashMap<String, String> = serde_urlencoded::from_bytes(&body)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid form body: {e}")).into_response())?;
    let bill = messbill::Bill::from_form(&form)
        .map_err(|errors| (StatusCode::BAD_REQUEST, errors.join("\n")).into_response())?;

    let bytes = pdf::render(&bill);
    let uploaded = r2
        .upload_bill(&bill.month, &bill.roll_no, bytes)
        .await
        .map_err(|e| {
            eprintln!("upload failed for {} {}: {e}", bill.month, bill.roll_no);
            (StatusCode::BAD_GATEWAY, "could not store the bill in R2".to_string()).into_response()
        })?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "month": bill.month,
            "rollNo": bill.roll_no,
            "billNo": bill.bill_no,
            "total": bill.total(),
            "generatedAt": bill.generated_at,
            "version": uploaded.version,
            "bucket": uploaded.bucket,
            "key": uploaded.key,
            "url": uploaded.url,
            "urlExpiresInSeconds": uploaded.url_expires_in,
        })),
    )
        .into_response())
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
    pdf::warm_up();
    let port = env::var("PORT").unwrap_or_else(|_| "3000".to_string());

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
        .with_state(AppState {
            data_file: data_file.clone(),
            api_token,
            r2,
        });

    let addr = format!("0.0.0.0:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("cannot bind {addr}: {e}"));
    println!("listening on http://{addr} (data file: {data_file})");
    axum::serve(listener, app).await.expect("server error");
}

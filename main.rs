use std::{env, fs};

use axum::{
    extract::State,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

type ApiError = (StatusCode, String);
type ApiResult = Result<Json<Value>, ApiError>;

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
async fn totals(State(path): State<String>) -> ApiResult {
    Ok(Json(totals_of(&load(&path)?)))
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
async fn summary(State(path): State<String>) -> ApiResult {
    let data = load(&path)?;
    Ok(Json(json!({
        "date": data.get("date").cloned().unwrap_or(Value::Null),
        "totalStudents": data.get("totalStudents").cloned().unwrap_or(Value::Null),
        "summary": data.get("summary").cloned().unwrap_or(Value::Null),
    })))
}

/// GET /students — all student records.
async fn students(State(path): State<String>) -> ApiResult {
    let data = load(&path)?;
    Ok(Json(Value::Array(students_of(&data).to_vec())))
}

#[tokio::main]
async fn main() {
    let data_file =
        env::var("DATA_FILE").unwrap_or_else(|_| "../api validation/data.json".to_string());
    let port = env::var("PORT").unwrap_or_else(|_| "3000".to_string());

    let app = Router::new()
        .route("/health", get(health))
        .route("/totals", get(totals))
        .route("/totals", post(totals_post))
        .route("/summary", get(summary))
        .route("/students", get(students))
        .with_state(data_file.clone());

    let addr = format!("0.0.0.0:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("cannot bind {addr}: {e}"));
    println!("listening on http://{addr} (data file: {data_file})");
    axum::serve(listener, app).await.expect("server error");
}

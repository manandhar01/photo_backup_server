use crate::errors::extract::Json;
use serde_json::{Value, json};

pub async fn test() -> Json<Value> {
    Json(json!({"message": "Test successful"}))
}

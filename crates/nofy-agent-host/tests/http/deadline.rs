use super::*;

#[tokio::test]
#[should_panic(expected = "management action did not settle")]
async fn declared_action_deadline_never_accepts_unfinished_work() {
    let server = serve(Router::new().route(
        "/api/v1/runs/pending",
        axum::routing::get(
            |axum::extract::Query(params): axum::extract::Query<
                std::collections::HashMap<String, String>,
            >| async move {
                if params.contains_key("action_id") {
                    Json(json!({"finished":false,"action":{"run_id":"pending"}}))
                } else {
                    Json(json!({"job_status":"running","status":"running"}))
                }
            },
        ),
    ))
    .await;
    action_result_within(&server, "pending", "pending", Duration::from_millis(20)).await;
}

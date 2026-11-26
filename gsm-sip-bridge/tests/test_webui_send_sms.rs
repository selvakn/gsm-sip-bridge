// Sending an SMS from an IMS line through the web UI
// (`POST /api/lines/{id}/sms`). The agent side — queueing, retries,
// confirmation — is covered in `ims::agent::sms_outbound` and the agent's SMS
// tests; this checks what the HTTP layer refuses before any agent is asked.

mod common;

use common::Fixture;

const ROUTE: &str = "/api/lines/no-such-line/sms";

#[tokio::test]
async fn sending_requires_a_session() {
    let f = Fixture::start("").await;
    let response = f
        .client
        .post(f.url(ROUTE))
        .json(&serde_json::json!({ "to": "+919000000001", "text": "Hi" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
}

#[tokio::test]
async fn only_a_json_body_is_accepted() {
    // A cross-site form post cannot set `Content-Type: application/json`
    // without a preflight, so refusing anything else closes that door.
    let f = Fixture::start("").await;
    let cookie = f.login().await;
    let response = f
        .client
        .post(f.url(ROUTE))
        .header("cookie", &cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body("to=%2B919000000001&text=Hi")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 415);
}

#[tokio::test]
async fn an_empty_number_or_text_is_a_bad_request() {
    let f = Fixture::start("").await;
    let cookie = f.login().await;
    for body in [
        serde_json::json!({ "to": "", "text": "Hi" }),
        serde_json::json!({ "to": "+919000000001", "text": "" }),
    ] {
        let response = f
            .client
            .post(f.url(ROUTE))
            .header("cookie", &cookie)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{body}");
    }
}

#[tokio::test]
async fn a_line_that_is_not_an_ims_line_is_not_found() {
    let f = Fixture::start("").await;
    let cookie = f.login().await;
    let response = f
        .client
        .post(f.url(ROUTE))
        .header("cookie", &cookie)
        .json(&serde_json::json!({ "to": "+919000000001", "text": "Hi" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"], "not_an_ims_line");
}

#[tokio::test]
async fn reading_the_route_is_not_allowed() {
    let f = Fixture::start("").await;
    let cookie = f.login().await;
    let response = f
        .client
        .get(f.url(ROUTE))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 405);
}

/// `[sms].enabled = false` switches sending off: a direct request is refused
/// with a reason, before the body or the line is looked at.
#[tokio::test]
async fn sending_is_refused_while_sms_is_switched_off() {
    let f = Fixture::start_with_sms("", false).await;
    let cookie = f.login().await;
    for request in [
        f.client
            .post(f.url(ROUTE))
            .json(&serde_json::json!({ "to": "+919000000001", "text": "Hi" })),
        // Even a body that would otherwise be refused as malformed.
        f.client
            .post(f.url(ROUTE))
            .header("content-type", "application/x-www-form-urlencoded")
            .body("to=%2B919000000001&text=Hi"),
    ] {
        let response = request.header("cookie", &cookie).send().await.unwrap();
        assert_eq!(response.status(), 403);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"], "sms_disabled");
        assert!(
            body["detail"].as_str().unwrap().contains("[sms].enabled"),
            "{body}"
        );
    }
}

/// The overview tells the UI whether to offer the send box at all.
#[tokio::test]
async fn the_overview_says_whether_sms_can_be_sent() {
    for enabled in [true, false] {
        let f = Fixture::start_with_sms("[cs]\nenabled = false\n", enabled).await;
        let cookie = f.login().await;
        let overview: serde_json::Value = f
            .client
            .get(f.url("/api/overview"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(overview["bridge"]["sms_enabled"], enabled, "{overview}");
    }
}

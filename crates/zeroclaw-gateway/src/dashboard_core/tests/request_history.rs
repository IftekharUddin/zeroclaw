use super::*;
use zeroclaw_config::cost::{CostTracker, TokenUsage};

fn tracker(fixture: &Fixture) -> CostTracker {
    let mut recording = fixture.config.cost.clone();
    recording.enabled = true;
    recording.track_per_agent = false;
    CostTracker::new(recording, &fixture.config.data_dir).unwrap()
}

fn record(tracker: &CostTracker, id: Option<&str>, model: &str) {
    tracker
        .record_usage_attributed(
            TokenUsage::new(model, 2, 1, 0, 1.0, 1.0, 0.0),
            Some("support"),
            None,
            id.map(str::to_owned),
        )
        .unwrap();
}

fn path(id: &str) -> String {
    format!("/api/sessions/{id}/usage/requests")
}

#[tokio::test]
async fn scoped_history_is_bound_to_the_signed_in_conversation_on_every_page() {
    let fixture = Fixture::new().await;
    let router = fixture.router();
    let (alice_cookie, alice_session) = fixture.sign_in("alice").await;
    let (bob_cookie, bob_session) = fixture.sign_in("bob").await;
    let alice = Some((alice_cookie.as_str(), alice_session.as_ref()));
    let bob = Some((bob_cookie.as_str(), bob_session.as_ref()));
    let a = core_caller_for(&fixture, &alice_session)
        .open_chat("support", None, || true)
        .await
        .unwrap();
    let b = core_caller_for(&fixture, &bob_session)
        .open_chat("support", None, || true)
        .await
        .unwrap();
    let a_path = path(&a.core_id);
    let b_path = path(&b.core_id);
    let (status, body) = call(&router, "GET", &a_path, alice, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"requests": [], "next_cursor": null}));

    let ledger = tracker(&fixture);
    record(&ledger, Some(&a.core_id), "first");
    record(&ledger, Some(&b.core_id), "other");
    record(&ledger, None, "unattributed");
    record(&ledger, Some(&a.core_id), "second");
    let (status, body) = call(&router, "GET", &format!("{a_path}?limit=1"), alice, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["requests"].as_array().unwrap().len(), 1);
    assert_eq!(body["requests"][0]["model"], "second");
    let cursor = body["next_cursor"].as_str().unwrap();
    let next = format!("{a_path}?cursor={cursor}");
    assert_eq!(
        call(&router, "GET", &next, bob, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&router, "GET", &b_path, alice, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&router, "GET", &path("no-such-chat"), bob, None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &router,
            "GET",
            &format!("{b_path}?cursor={cursor}"),
            bob,
            None
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    record(&ledger, Some(&a.core_id), "after-snapshot");
    let (status, body) = call(&router, "GET", &next, alice, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["requests"].as_array().unwrap().len(), 1);
    assert_eq!(body["requests"][0]["model"], "first");
    assert!(body["next_cursor"].is_null());
    let (status, body) = call(&router, "GET", &b_path, bob, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["requests"].as_array().unwrap().len(), 1);
    assert_eq!(body["requests"][0]["model"], "other");

    b.close().await;
    assert_eq!(
        call(&router, "GET", &b_path, bob, None).await.0,
        StatusCode::NOT_FOUND
    );
    fixture.narrow_profile("chat-user", |profile| {
        without_session_verb(profile, Verb::Read)
    });
    assert_eq!(
        call(&router, "GET", &next, alice, None).await.0,
        StatusCode::FORBIDDEN
    );
    a.close().await;
}

#[tokio::test]
async fn operators_resolve_persisted_chat_keys_before_reading_the_ledger() {
    let mut fixture = Fixture::new().await;
    let backend =
        zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(&fixture.config.data_dir)
            .unwrap();
    for key in [
        "gw_one",
        "rpc_two",
        "gw_empty",
        "gw_collision",
        "rpc_gw_collision",
    ] {
        backend.set_session_agent_alias(key, "support").unwrap();
    }
    fixture.state.session_backend = Some(Arc::new(backend));
    let router = fixture.router();
    let (cookie, session) = fixture.sign_in("root").await;
    let admin = Some((cookie.as_str(), session.as_ref()));
    let ledger = tracker(&fixture);
    record(&ledger, Some("gw_one"), "web");
    record(&ledger, Some("two"), "rpc");
    record(&ledger, Some("gw_unlisted"), "deleted");
    for (id, model) in [("gw_one", "web"), ("one", "web"), ("rpc_two", "rpc")] {
        let (status, body) = call(&router, "GET", &path(id), admin, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["requests"].as_array().unwrap().len(), 1);
        assert_eq!(body["requests"][0]["model"], model);
    }
    assert_eq!(
        call(&router, "GET", &path("gw_empty"), admin, None).await,
        (StatusCode::OK, json!({"requests": [], "next_cursor": null}))
    );
    assert_eq!(
        call(&router, "GET", &path("gw_unlisted"), admin, None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&router, "GET", &path("gw_one"), None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    for id in ["gw_collision", "rpc_gw_collision"] {
        assert_eq!(
            call(&router, "GET", &path(id), admin, None).await.0,
            StatusCode::NOT_FOUND
        );
    }
    for (bearer, expected) in [
        ("zc_paired", StatusCode::OK),
        ("unpaired", StatusCode::UNAUTHORIZED),
    ] {
        let request = HttpRequest::builder()
            .uri(path("gw_one"))
            .header("authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::OK {
            assert_eq!(response.headers()["cache-control"], "private, no-store");
        }
    }
    assert_eq!(
        call(
            &router,
            "GET",
            &format!("{}?limit=0", path("one")),
            admin,
            None
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

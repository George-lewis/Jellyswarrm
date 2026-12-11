//! Plugin endpoints reached through the catch-all forwarder: plugin-owned
//! identifiers must survive untouched, while real item identities in the same
//! response are still translated.
use super::*;
use wiremock::{
    matchers::{method, path},
    Mock, ResponseTemplate,
};

contract_test!(
    enhanced_bootstrap_is_addressed_to_caller_and_keeps_component_group_ids,
    enhanced_bootstrap_contract
);

async fn enhanced_bootstrap_contract() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let original = f.original(0).await;
    let groups = json!([
        {"id": "tags", "after": ["core"], "modules": ["tags/tags.js"]},
        {"id": "arr-links", "after": ["tags"], "modules": ["arr/arr-links.js"]}
    ]);
    Mock::given(method("GET"))
        .and(path("/JellyfinEnhanced/bootstrap"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Version": "12.19.0.0",
            "UserId": "backend-user-0",
            "PublicConfig": {},
            "ComponentGroups": groups,
            "Prefetched": {"ActiveStreamSessions": [{"Id": original}]}
        })))
        .expect(1)
        .mount(&f.upstreams[0])
        .await;

    let response = f
        .request(
            reqwest::Method::GET,
            "/JellyfinEnhanced/bootstrap",
            &f.user,
            "web",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();

    // Enhanced discards the whole payload unless UserId is the caller's own
    // (virtual) ID ("Bootstrap response is for a different user").
    assert_eq!(body["UserId"], f.user.id.to_string());
    assert_eq!(body["ComponentGroups"], groups);
    assert_eq!(
        body["Prefetched"]["ActiveStreamSessions"][0]["Id"],
        f.items[0]
    );
    let minted: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_mappings WHERE original_media_id IN ('tags', 'arr-links')",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        minted, 0,
        "component group ids must not become media mappings"
    );
}

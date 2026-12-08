use super::*;

const MANAGERS: &[(&str, Option<&str>)] = &[
    ("online", Some("2024-01-20T14:22:00Z")),
    ("never_contacted", None),
];

fn graphql_manager_row(id: u64) -> serde_json::Value {
    let nodes: Vec<_> = test_runner(id, MANAGERS)
        .managers
        .into_iter()
        .map(|manager| {
            let mut node = serde_json::to_value(&manager).unwrap();
            node["id"] = format!("gid://gitlab/Ci::RunnerManager/{}", manager.id).into();
            node["status"] = manager.status.to_ascii_uppercase().into();
            node
        })
        .collect();
    serde_json::json!({
        "id": format!("gid://gitlab/Ci::Runner/{id}"),
        "managers": {"pageInfo": {"hasNextPage": false}, "nodes": nodes}
    })
}

#[tokio::test]
async fn graphql_cold_and_cached_refresh_preserve_full_runner_data() {
    let mut server = Server::new_async().await;
    let mut conductor = Conductor::new_with_mode(
        GitLabClient::new(server.url(), "fixture".into()).unwrap(),
        RunnerDiscoveryMode::ConfiguredTargets,
        vec![group_target("123")],
    );
    conductor.graphql_managers = true;
    let mut data = serde_json::Map::new();
    let mut summaries = Vec::new();
    let mut details = Vec::new();
    let mut rest_managers = Vec::new();
    for id in 1..=8 {
        data.insert(format!("r{id}"), graphql_manager_row(id));
        summaries.push(test_runner(id, &[]));
        details.push(
            server
                .mock("GET", format!("/api/v4/runners/{id}").as_str())
                .with_body(serde_json::to_vec(&test_runner(id, &[])).unwrap())
                .expect(2)
                .create_async()
                .await,
        );
        rest_managers.push(
            server
                .mock("GET", format!("/api/v4/runners/{id}/managers").as_str())
                .with_body(serde_json::to_vec(&test_runner(id, MANAGERS).managers).unwrap())
                .expect(1)
                .create_async()
                .await,
        );
    }
    let list = server
        .mock("GET", "/api/v4/groups/123/runners")
        .match_query(Matcher::Any)
        .with_body(serde_json::to_vec(&summaries).unwrap())
        .expect(3)
        .create_async()
        .await;
    let graphql = server
        .mock("POST", "/api/graphql")
        .match_header("private-token", "fixture")
        .match_request(|request| {
            let Ok(body) = request.utf8_lossy_body() else {
                return false;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) else {
                return false;
            };
            let Some(query) = value["query"].as_str() else {
                return false;
            };
            (1..=8).all(|id| {
                query.contains(&format!(
                    "r{id}:runner(id:\"gid://gitlab/Ci::Runner/{id}\")"
                ))
            }) && query.contains("pageInfo { hasNextPage }")
        })
        .with_body(serde_json::json!({"data":data}).to_string())
        .create_async()
        .await;
    let mut rest = conductor.clone();
    rest.graphql_managers = false;
    let baseline = rest
        .stream_runner_refresh(RunnerFilters::default(), Arc::default(), |_| async { true })
        .await
        .unwrap()
        .outcome;
    assert_eq!(baseline.metrics.request_counts.list_requests, 1);
    assert_eq!(baseline.metrics.request_counts.detail_requests, 8);
    assert_eq!(baseline.metrics.request_counts.manager_requests, 8);
    let cold = conductor
        .stream_runner_refresh(RunnerFilters::default(), Arc::default(), |_| async { true })
        .await
        .unwrap();
    assert_eq!(cold.outcome.runners, baseline.runners);
    assert_eq!(cold.outcome.metrics.request_counts.manager_requests, 1);
    assert_eq!(cold.outcome.metrics.request_counts.detail_requests, 8);
    assert_eq!(cold.outcome.metrics.request_counts.list_requests, 1);
    let warm = conductor
        .stream_runner_refresh(RunnerFilters::default(), Arc::new(cold.cache), |_| async {
            true
        })
        .await
        .unwrap();
    assert_eq!(warm.outcome.metrics.request_counts.manager_requests, 0);
    assert_eq!(warm.outcome.metrics.request_counts.detail_requests, 0);
    assert_eq!(warm.outcome.runners, cold.outcome.runners);
    for runner in warm.outcome.runners {
        assert_eq!(runner, test_runner(runner.id, MANAGERS));
    }
    graphql.assert_async().await;
    list.assert_async().await;
    for lookup in details.into_iter().chain(rest_managers) {
        lookup.assert_async().await;
    }
}

#[tokio::test]
async fn graphql_partial_data_uses_rest_only_for_affected_runners_including_truncated_lists() {
    let mut server = Server::new_async().await;
    let mut conductor = Conductor::new_with_mode(
        GitLabClient::new(server.url(), "fixture".into()).unwrap(),
        RunnerDiscoveryMode::VisibleRunners,
        Vec::new(),
    );
    conductor.graphql_managers = true;
    let mut truncated = graphql_manager_row(2);
    truncated["managers"]["pageInfo"]["hasNextPage"] = true.into();
    let graphql = server.mock("POST","/api/graphql").with_body(serde_json::json!({
            "data": {"r1": graphql_manager_row(1), "r2": truncated, "r3": graphql_manager_row(3), "r4": null},
            "errors":[{"message":"Forbidden","path":["r3","managers","nodes",0,"ip_address"]}]
        }).to_string()).create_async().await;
    let fallback = server
        .mock("GET", "/api/v4/runners/2/managers")
        .with_body(format!(
            "[{},{}]",
            manager_response_body(20, 2, "online"),
            manager_response_body(21, 2, "offline")
        ))
        .create_async()
        .await;
    let forbidden = server
        .mock("GET", "/api/v4/runners/3/managers")
        .with_body("[]")
        .create_async()
        .await;
    let missing = server
        .mock("GET", "/api/v4/runners/4/managers")
        .with_body("[]")
        .create_async()
        .await;
    let mut counts = QueryRequestCounts::default();
    let profile = QueryProfile::Managers.enrichment();
    let mut runners = conductor
        .enrich_runners(
            (1..=4).map(|id| test_runner(id, &[])).collect(),
            profile,
            profile,
            &mut counts,
        )
        .await
        .unwrap();
    runners.sort_by_key(|r| r.id);
    assert_eq!(runners[0], test_runner(1, MANAGERS));
    assert_eq!(
        runners[1].managers.iter().map(|m| m.id).collect::<Vec<_>>(),
        [20, 21]
    );
    assert!(runners[2].managers.is_empty());
    assert!(runners[3].managers.is_empty());
    assert_eq!(counts.manager_requests, 4);
    for mock in [graphql, fallback, forbidden, missing] {
        mock.assert_async().await;
    }
}

#[tokio::test]
async fn unavailable_graphql_endpoint_uses_rest_and_preserves_required_failures() {
    let mut server = Server::new_async().await;
    let config = AppConfig {
        graphql_managers: true,
        ..AppConfig::default()
    };
    let conductor = Conductor::from_config(
        GitLabClient::new(server.url(), "fixture".into()).unwrap(),
        &config,
    );
    let graphql = server
        .mock("POST", "/api/graphql")
        .with_status(404)
        .create_async()
        .await;
    let ok = server
        .mock("GET", "/api/v4/runners/1/managers")
        .with_body("[]")
        .create_async()
        .await;
    let unavailable = server
        .mock("GET", "/api/v4/runners/2/managers")
        .with_status(403)
        .create_async()
        .await;
    let profile = QueryProfile::Managers.enrichment();
    let result = conductor
        .enrich_runners(
            vec![test_runner(1, &[]), test_runner(2, &[])],
            profile,
            profile,
            &mut QueryRequestCounts::default(),
        )
        .await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("Required manager enrichment failed for runner 2"));
    graphql.assert_async().await;
    unavailable.assert_async().await;
    // Completion order is concurrent, so runner 1 may be cancelled on runner 2's error.
    drop(ok);
}

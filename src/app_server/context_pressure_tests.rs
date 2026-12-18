use super::rpc_harness::Rpc;
use crate::context::ContextRuntime;
use crate::context::exchange::{Message, MessageContent, Role, canonical_from_messages};
use crate::protocol;
use serde_json::{Value, json};
use std::path::PathBuf;

#[test]
fn legacy_context_wire_deserializes_without_guessing_calibration() {
    let old: crate::protocol::ContextStatus = serde_json::from_value(json!({
        "pressure":0.5,"zone":"normal","compression":"inactive"
    }))
    .unwrap();
    // an older kernel's pressure is another quantity: occupancy stays unknown
    assert!(old.occupancy.is_none());
    assert!(old.budget.is_none());
    assert!(old.calibration_status.is_none());
    assert!(old.prediction_status.is_none());
}

#[test]
fn desktop_cases_use_production_budget_and_usage_normalization() {
    use crate::context::request_budget::{BudgetConfig, BudgetState};
    let config = BudgetConfig {
        context_window: 110000,
        max_input_tokens: 100000,
        max_output_tokens: 10000,
    };
    let mut cases = serde_json::Map::new();
    for name in ["disabled", "pending", "calibrated"] {
        let mut state = BudgetState::default();
        state.configure("current".into(), name != "disabled", None);
        if name == "calibrated" {
            state.prepare_send("send");
            state.begin_attempt("send", "attempt");
            state.observe("attempt", 10000, 10000, 20000);
        }
        let budget = state.evaluate(&config, 20000, false).unwrap();
        let summary = crate::context::ContextStatusSummary {
            occupancy: Some(budget.occupancy),
            zone: Some(budget.zone.clone()),
            cache_read_ratio: None,
            prediction_status: "ready".into(),
            prediction_error: None,
            calibration_status: Some(state.calibration_status().into()),
            budget: Some(budget.clone()),
            limits: None,
            last_sent: None,
        };
        let raw = json!({"input_tokens":34,"cache_read_input_tokens":9996,"cache_creation_input_tokens":64,"output_tokens":1});
        let usage: crate::model::ModelUsage =
            serde_json::from_value::<crate::model::wire::anthropic::MessagesUsage>(raw)
                .unwrap()
                .into();
        assert_eq!(usage.complete_input_tokens, Some(10094));
        cases.insert(
            name.into(),
            json!({"status":super::convert::context_status(&summary),
            "manifest":{"model":"local", "total_estimate":20000,"budget":budget},
            "last":{"model":"local", "actual_input":usage.complete_input_tokens,
                "cached_read":usage.cached_tokens,"cached_created":usage.cache_write_tokens}}),
        );
    }
    if let Some(path) = std::env::var_os("RUAGENT_CONTEXT_UI_CASES") {
        std::fs::write(path, serde_json::to_vec_pretty(&cases).unwrap()).unwrap();
    }
}

async fn interaction(rpc: &mut Rpc, project: &str, session: &str) -> Result<Value, String> {
    rpc.request("initialize", json!({"clientInfo":{"name":"local-pressure-test","version":"1"},"protocolVersion":protocol::PROTOCOL_VERSION})).await?;
    rpc.request(
        "session/open",
        json!({"projectKey":project,"sessionId":session}),
    )
    .await?;
    let attached = rpc
        .request("session/attach", json!({"sessionId":session}))
        .await?;
    let first = rpc
        .request("context/report", json!({"sessionId":session}))
        .await?;
    let repeated = rpc
        .request("context/report", json!({"sessionId":session}))
        .await?;
    rpc.request(
        "model/switch",
        json!({"sessionId":session,"providerId":"local","modelId":"second","confirmed":true}),
    )
    .await?;
    let switched = rpc
        .request("session/attach", json!({"sessionId":session}))
        .await?;
    let after_switch = rpc
        .request("context/report", json!({"sessionId":session}))
        .await?;
    rpc.request("session/detach", json!({"sessionId":session}))
        .await?;
    let reattached = rpc
        .request("session/attach", json!({"sessionId":session}))
        .await?;
    rpc.request(
        "session/close",
        json!({"sessionId":session,"cancelWorkers":false}),
    )
    .await?;
    Ok(
        json!({"attached":attached,"first":first,"repeated":repeated,
        "switched":switched,"after_switch":after_switch,"reattached":reattached,"events":rpc.events}),
    )
}

#[tokio::test]
async fn in_process_rpc_attach_report_switch_uses_saved_local_history_without_model_requests() {
    run_in_process_rpc_fixture(false).await;
}

#[tokio::test]
async fn in_process_rpc_prediction_failures_preserve_open_switch_and_effort_with_explicit_status() {
    run_in_process_rpc_fixture(true).await;
}

async fn failure_interaction(
    rpc: &mut Rpc,
    project: &str,
    session: &str,
    home: &std::path::Path,
) -> Result<Value, String> {
    rpc.request("initialize", json!({"clientInfo":{"name":"prediction-failure-test","version":"1"},"protocolVersion":protocol::PROTOCOL_VERSION})).await?;
    rpc.request(
        "session/open",
        json!({"projectKey":project,"sessionId":session}),
    )
    .await?;
    let opened = rpc
        .request("session/attach", json!({"sessionId":session}))
        .await?;
    let initial_report_error = rpc
        .request("context/report", json!({"sessionId":session}))
        .await
        .err();
    let recovered_identity = rpc.request("model/switch", json!({"sessionId":session,"providerId":"anthropic","modelId":"first","confirmed":true})).await?;
    let recovered = rpc
        .request("session/attach", json!({"sessionId":session}))
        .await?;
    // The hot path scans rules and the wiki only — archived fact files
    // are never opened, so the injected disk error lands in user-rules.
    let rules = home.join("memory/user-rules");
    std::fs::create_dir_all(rules.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::write(&rules, "a real disk error: expected directory").map_err(|e| e.to_string())?;
    let switched_identity = rpc.request("model/switch", json!({"sessionId":session,"providerId":"anthropic","modelId":"second","confirmed":true})).await?;
    let switched = rpc
        .request("session/attach", json!({"sessionId":session}))
        .await?;
    let effort_identity = rpc
        .request(
            "model/setEffort",
            json!({"sessionId":session,"effort":"low"}),
        )
        .await?;
    let effort = rpc
        .request("session/attach", json!({"sessionId":session}))
        .await?;
    let invalid_switch_error = rpc.request("model/switch", json!({"sessionId":session,"providerId":"anthropic","modelId":"not-registered","confirmed":true})).await.err();
    std::fs::remove_file(rules).map_err(|e| e.to_string())?;
    let cached_error = rpc
        .request("context/report", json!({"sessionId":session}))
        .await
        .err();
    let repaired_report = rpc
        .request(
            "context/report",
            json!({"sessionId":session,"retryFailed":true}),
        )
        .await?;
    let repaired = rpc
        .request("session/attach", json!({"sessionId":session}))
        .await?;
    rpc.request(
        "session/close",
        json!({"sessionId":session,"cancelWorkers":false}),
    )
    .await?;
    Ok(
        json!({"opened":opened,"initial_report_error":initial_report_error,"recovered_identity":recovered_identity,
        "recovered":recovered,"switched_identity":switched_identity,"switched":switched,
        "effort_identity":effort_identity,"effort":effort,"invalid_switch_error":invalid_switch_error,
        "cached_error":cached_error,"repaired_report":repaired_report,"repaired":repaired,"events":rpc.events}),
    )
}

async fn run_in_process_rpc_fixture(failure_case: bool) {
    use std::os::unix::fs::PermissionsExt;
    let directory =
        PathBuf::from("/private/tmp").join(format!("ruagent-context-rpc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = directory.join("home");
    let project_root = directory.join("project");
    std::fs::create_dir(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir(&project_root).unwrap();
    let paths = crate::project::RuagentPaths::from_root_for_test(home.clone());
    let project =
        crate::project::ProjectIdentity::from_recorded_root(&project_root, false).unwrap();
    let (metadata, guard) = crate::session::create(
        &paths,
        &project,
        &project_root,
        "local/first",
        "Local pressure test",
        &uuid::Uuid::new_v4().to_string(),
        None,
    )
    .unwrap();
    let context_path = paths
        .session_dir(&project, &metadata.id)
        .join("context.json");
    let mut runtime = ContextRuntime::open(&context_path).unwrap();
    let records = canonical_from_messages(
        &[Message {
            role: Role::User,
            content: MessageContent::Text(
                "Saved by production ContextRuntime; no model execution".into(),
            ),
        }],
        0,
    )
    .unwrap();
    runtime.append_input_and_prepare(&records).unwrap();
    if failure_case {
        // Valid canonical Anthropic refusal, unsupported by the selected
        // Responses projection: failure occurs during preview, not config/load.
        let mut refusal = canonical_from_messages(
            &[Message {
                role: Role::Assistant,
                content: MessageContent::Text("recorded refusal".into()),
            }],
            0,
        )
        .unwrap();
        refusal[0].blocks = vec![crate::context::CanonicalBlock::Opaque {
            kind: "refusal".into(),
            payload: json!({"text":"recorded refusal"}),
        }];
        runtime.append_output(&refusal, None).unwrap();
    }
    let before: Value = serde_json::from_str(
        &crate::context::ContextState::load(&context_path)
            .unwrap()
            .persisted_projection_text()
            .unwrap(),
    )
    .unwrap();
    guard.stop().unwrap();
    let mut config = json!({"defaultProvider":"local","defaultModel":"first", "providers":{"local":{
        "baseUrl":"https://example.invalid/v1","api":"responses","apiKey":"local-no-network",
        "models":[{"id":"first","name":"First","contextWindow":110000,"maxInputTokens":100000,"maxOutputTokens":10000},
            {"id":"second","name":"Second","contextWindow":210000,"maxInputTokens":200000,"maxOutputTokens":10000}]
    }}});
    config["providers"]["anthropic"] = json!({
        "baseUrl":"https://example.invalid","api":"anthropic_messages","apiKey":"local-no-network",
        "models":[{"id":"first","name":"First","contextWindow":110000,"maxInputTokens":100000,"maxOutputTokens":10000},
            {"id":"second","name":"Second","contextWindow":210000,"maxInputTokens":200000,"maxOutputTokens":10000,"supportedEfforts":["low"]}]
    });
    std::fs::write(
        home.join("config.toml"),
        toml::to_string(&toml::Value::try_from(config).unwrap()).unwrap(),
    )
    .unwrap();
    std::fs::set_permissions(
        home.join("config.toml"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    // In-process app-server: the same `Server`/`Connection`/`serve_conn`
    // code as `ruagent app-server --listen stdio`, hosting the same session
    // files from disk. Serving in-process is the only way the server is
    // guaranteed to be this build (see the Rpc comment); the stdio byte
    // transport itself is covered by its own unit tests in stdio.rs.
    let server = std::sync::Arc::new(super::server::Server::new(paths.clone()));
    let mut rpc = Rpc::connect(server);
    let result = if failure_case {
        failure_interaction(&mut rpc, &project.key, &metadata.id, &home).await
    } else {
        interaction(&mut rpc, &project.key, &metadata.id).await
    };
    let closed = rpc.close_process().await;
    let after: Value = serde_json::from_str(
        &crate::context::ContextState::load(&context_path)
            .unwrap()
            .persisted_projection_text()
            .unwrap(),
    )
    .unwrap();
    std::fs::remove_dir_all(&directory).unwrap();
    let evidence = json!({"server":"in-process","teardown_clean":closed.is_ok(),"rpc_methods_sent":rpc.seq,
        "isolation_directory":directory,"isolated_home_removed":!directory.exists(),
        "result":result.as_ref().ok(),"error":result.as_ref().err()});
    // Optional evidence export outside the disposable home; contains no real credentials.
    let evidence_variable = if failure_case {
        "RUAGENT_CONTEXT_FAILURE_EVIDENCE"
    } else {
        "RUAGENT_CONTEXT_TEST_EVIDENCE"
    };
    if let Some(path) = std::env::var_os(evidence_variable) {
        std::fs::write(path, serde_json::to_vec_pretty(&evidence).unwrap()).unwrap();
    }
    println!(
        "in-process app-server; EOF teardown={}; isolated home removed={}",
        closed.is_ok(),
        !directory.exists()
    );
    closed.unwrap();
    let result = result.unwrap();
    if failure_case {
        assert!(
            result["initial_report_error"]
                .as_str()
                .unwrap()
                .contains("refusal")
        );
        assert_eq!(result["recovered"]["context"]["predictionStatus"], "ready");
        for name in ["opened", "switched", "effort"] {
            assert_eq!(result[name]["context"]["predictionStatus"], "failed");
            assert!(result[name]["context"]["occupancy"].is_null());
            assert!(result[name]["context"]["budget"].is_null());
            assert!(result[name]["context"]["predictionError"].is_string());
        }
        for (response, snapshot) in [
            ("recovered_identity", "recovered"),
            ("switched_identity", "switched"),
            ("effort_identity", "effort"),
        ] {
            assert_eq!(result[response]["identity"], result[snapshot]["model"]);
        }
        assert_eq!(result["effort"]["model"]["modelId"], "second");
        assert_eq!(result["effort"]["model"]["effort"], "low");
        assert!(result["invalid_switch_error"].is_string());
        assert!(result["cached_error"].is_string());
        assert_eq!(result["repaired"]["context"]["predictionStatus"], "ready");
        assert_eq!(result["repaired"]["model"], result["effort"]["model"]);
        let events = result["events"].as_array().unwrap();
        assert!(events.iter().any(|event| {
            event["params"]["kind"] == "host/notice"
                && event["params"]["payload"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("context status unavailable"))
        }));
        assert!(
            events
                .iter()
                .any(|event| event["params"]["kind"] == "context/status"
                    && event["params"]["payload"]["status"]["predictionStatus"] == "failed")
        );
        assert_eq!(before["messages"], after["messages"]);
        assert!(after["usage_records"].as_array().unwrap().is_empty());
        return;
    }
    for (snapshot, report) in [
        (&result["attached"], &result["first"]),
        (&result["switched"], &result["after_switch"]),
    ] {
        let context = &snapshot["context"];
        let budget = &report["next_preview"]["budget"];
        assert_eq!(context["predictionStatus"], "ready");
        // The fixture's providers are `api: "responses"`, whose estimate is
        // protocol-fixed at 35% of local and never usage-calibrated.
        assert_eq!(context["calibrationStatus"], "fixed");
        assert_eq!(context["occupancy"], budget["occupancy"]);
        for (wire, internal) in [
            ("localEstimate", "local_estimate"),
            ("estimate", "estimate"),
            ("capacity", "capacity"),
            ("safetyMargin", "safety_margin"),
            ("toolReserve", "tool_reserve"),
        ] {
            assert_eq!(context["budget"][wire], budget[internal]);
        }
        let mut old_snapshot = snapshot.clone();
        for key in [
            "budget",
            "predictionStatus",
            "predictionError",
            "calibrationStatus",
        ] {
            old_snapshot["context"].as_object_mut().unwrap().remove(key);
        }
        let old: crate::protocol::Snapshot = serde_json::from_value(old_snapshot).unwrap();
        assert!(old.context.unwrap().calibration_status.is_none());
    }
    assert_eq!(
        result["first"]["next_preview"],
        result["repeated"]["next_preview"]
    );
    assert_eq!(
        result["switched"]["context"],
        result["reattached"]["context"]
    );
    assert_eq!(result["after_switch"]["next_preview"]["model"], "second");
    assert_eq!(
        result["after_switch"]["next_preview"]["budget"]["capacity"],
        200000
    );
    let events = result["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|event| event["params"]["kind"] == "model/changed")
    );
    assert!(
        events
            .iter()
            .any(|event| event["params"]["kind"] == "context/status"
                && event["params"]["payload"]["status"] == result["switched"]["context"])
    );
    assert_eq!(
        before["messages"], after["messages"],
        "preview must not append history"
    );
    assert!(after["usage_records"].as_array().unwrap().is_empty());
}

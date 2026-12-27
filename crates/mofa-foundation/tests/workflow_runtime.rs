//! PostgreSQL integration tests for the durable workflow runtime.
//!
//! Requires `MOFA_TEST_DATABASE_URL`. Each test runs in an isolated schema and
//! drops it afterwards; when the variable is unset the tests are skipped.

#![cfg(feature = "workflow-runtime")]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use mofa_foundation::data::{
    MapSecretResolver, PostgresDataSourceService, PostgresDataSourceStore,
};
use mofa_foundation::workflow::{
    PostgresWorkflowRuntimeStore, ResumeRunOptions, StartRunOptions, TaskHandler,
    TaskHandlerFuture, WorkflowDefinition, WorkflowExecutionEngine, WorkflowNodeRun, WorkflowRun,
    WorkflowRuntime, WorkflowRuntimeStore,
};
use mofa_kernel::workflow::{NodeRunStatus, WorkflowRunStatus, WorkflowRuntimeError};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

async fn setup() -> Option<(String, Arc<PostgresWorkflowRuntimeStore>, WorkflowRuntime)> {
    let Ok(url) = std::env::var("MOFA_TEST_DATABASE_URL") else {
        return None;
    };
    if url.trim().is_empty() {
        return None;
    }
    let schema = format!("mofa_wf_test_{}", Uuid::now_v7().simple());
    let store = PostgresWorkflowRuntimeStore::connect_with_schema(&url, &schema)
        .await
        .expect("connect workflow store");
    store.run_migrations().await.expect("run migrations");
    let store = Arc::new(store);
    let runtime = WorkflowRuntime::new(store.clone() as Arc<dyn WorkflowRuntimeStore>);
    Some((schema, store, runtime))
}

async fn cleanup(url: &str, schema: &str, store: &PostgresWorkflowRuntimeStore) {
    store.pool().close().await;
    if let Ok(admin) = PgPoolOptions::new().max_connections(1).connect(url).await {
        let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .execute(&admin)
            .await;
        admin.close().await;
    }
}

fn definition(value: Value) -> WorkflowDefinition {
    serde_json::from_value(value).expect("valid workflow definition")
}

fn handler<F>(f: F) -> TaskHandler
where
    F: Fn(mofa_foundation::workflow::TaskCallContext) -> TaskHandlerFuture + Send + Sync + 'static,
{
    Arc::new(f)
}

#[tokio::test]
async fn durable_wait_resume_and_idempotency() {
    let Some((schema, store, runtime)) = setup().await else {
        return;
    };
    let url = std::env::var("MOFA_TEST_DATABASE_URL").unwrap();
    let engine = runtime.engine();
    engine
        .register_function(
            "prepare",
            handler(|ctx| {
                Box::pin(async move {
                    let amount = ctx.input.get("amount").and_then(Value::as_i64).unwrap_or(0);
                    let name = ctx
                        .input
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    Ok(json!({ "amount": amount * 2, "name": name, "key": ctx.idempotency_key }))
                })
            }),
        )
        .await;
    engine
        .register_function(
            "finalize",
            handler(|ctx| {
                Box::pin(async move {
                    Ok(json!({
                        "accepted": true,
                        "review": ctx.input.get("review").cloned().unwrap_or(Value::Null),
                        "decision": ctx.input.get("decision").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;

    let def = definition(json!({
        "metadata": { "id": "invoice-review", "name": "Invoice Review", "version": "1.0.0" },
        "config": {
            "input_schema": {
                "type": "object",
                "required": ["amount", "name"],
                "properties": { "amount": { "type": "integer" }, "name": { "type": "string" } }
            },
            "output_schema": {
                "type": "object",
                "required": ["accepted"]
            }
        },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "prepare", "name": "Prepare", "executor_type": "function", "function": "prepare",
              "config": { "output_schema": { "type": "object", "required": ["amount", "name"] } } },
            { "type": "condition", "id": "check", "name": "Amount check",
              "condition": { "condition_type": "expression", "expr": "input.amount >= 10" } },
            { "type": "task", "id": "reject", "name": "Reject", "executor_type": "none" },
            { "type": "wait", "id": "approve", "name": "Manager approval", "event_type": "manager.approval" },
            { "type": "task", "id": "finalize", "name": "Finalize", "executor_type": "function", "function": "finalize" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "prepare" },
            { "from": "prepare", "to": "check" },
            { "from": "check", "to": "approve", "condition": "true" },
            { "from": "check", "to": "reject", "condition": "false" },
            { "from": "reject", "to": "end" },
            { "from": "approve", "to": "finalize" },
            { "from": "finalize", "to": "end" }
        ]
    }));
    let tenant = Uuid::now_v7();
    let saved = runtime.save_definition(tenant, &def).await.expect("save");
    assert_eq!(saved.version, "1.0.0");

    // Input schema is enforced before a run is created.
    let invalid = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "invoice-review".into(),
            version: None,
            input: json!({ "amount": "oops" }),
            idempotency_key: None,
            created_by: None,
            wait: true,
        })
        .await;
    assert!(matches!(
        invalid,
        Err(WorkflowRuntimeError::InvalidInput(_))
    ));

    let options = StartRunOptions {
        tenant_id: tenant,
        workflow_id: "invoice-review".into(),
        version: None,
        input: json!({ "amount": 25, "name": "Acme" }),
        idempotency_key: Some("inv-100".into()),
        created_by: None,
        wait: true,
    };
    let started = runtime.start_run(options.clone()).await.expect("start");
    assert!(!started.replayed);
    assert_eq!(
        started.run.status,
        WorkflowRunStatus::Paused,
        "error: {:?}",
        started.run.error
    );
    assert_eq!(started.run.current_node_id.as_deref(), Some("approve"));

    // Same idempotency key + same input replays the paused run.
    let replay = runtime.start_run(options.clone()).await.expect("replay");
    assert!(replay.replayed);
    assert_eq!(replay.run.id, started.run.id);
    // Same key + different input is a conflict.
    let mut changed = options.clone();
    changed.input = json!({ "amount": 30, "name": "Acme" });
    assert!(matches!(
        runtime.start_run(changed).await,
        Err(WorkflowRuntimeError::Conflict(_))
    ));

    let node_runs = runtime
        .list_node_runs(tenant, started.run.id)
        .await
        .expect("nodes");
    let approve = node_runs
        .iter()
        .find(|n| n.node_id == "approve")
        .expect("approve node run");
    assert_eq!(approve.status, NodeRunStatus::Waiting);
    assert!(
        node_runs
            .iter()
            .filter(|n| n.node_id == "reject")
            .all(|n| n.status == NodeRunStatus::Skipped)
    );

    let checkpoint = runtime
        .get_checkpoint(tenant, started.run.id)
        .await
        .expect("checkpoint")
        .expect("some checkpoint");
    assert_eq!(checkpoint.waiting_node_id.as_deref(), Some("approve"));

    // Simulate a restart: a fresh runtime sharing the same durable store resumes.
    let restarted = WorkflowRuntime::new(store.clone() as Arc<dyn WorkflowRuntimeStore>);
    restarted
        .engine()
        .register_function(
            "finalize",
            handler(|ctx| {
                Box::pin(async move {
                    Ok(json!({
                        "accepted": true,
                        "review": ctx.input.get("review").cloned().unwrap_or(Value::Null),
                        "decision": ctx.input.get("decision").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;
    let resumed = restarted
        .resume_run(ResumeRunOptions {
            tenant_id: tenant,
            run_id: started.run.id,
            node_id: Some("approve".into()),
            input: json!({ "decision": "approved", "review": { "by": "manager" } }),
        })
        .await
        .expect("resume");
    assert_eq!(resumed.status, WorkflowRunStatus::Completed);
    let output = resumed.output.expect("output");
    assert_eq!(output["accepted"], json!(true));
    assert_eq!(output["decision"], json!("approved"));
    assert_eq!(output["review"]["by"], json!("manager"));
    assert_eq!(
        output["review"]["review"]["by"],
        Value::Null,
        "resume input is the wait node output, not merged into the original input"
    );

    let finished_nodes = restarted
        .list_node_runs(tenant, started.run.id)
        .await
        .expect("nodes");
    let approve_done = finished_nodes
        .iter()
        .find(|n| n.node_id == "approve")
        .unwrap();
    assert_eq!(approve_done.status, NodeRunStatus::Completed);
    assert!(
        finished_nodes
            .iter()
            .any(|n| n.node_id == "reject" && n.status == NodeRunStatus::Skipped)
    );

    let events = restarted
        .list_events(tenant, started.run.id, 0, 500)
        .await
        .expect("events");
    let types: Vec<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
    for expected in [
        "run_created",
        "run_started",
        "node_started",
        "node_completed",
        "node_waiting",
        "run_paused",
        "run_resumed",
        "run_completed",
    ] {
        assert!(
            types.contains(&expected),
            "missing event {expected}: {types:?}"
        );
    }
    assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));

    // Versioning: latest definition is picked when no version is specified.
    let v2 = definition(json!({
        "metadata": { "id": "invoice-review", "name": "Invoice Review v2", "version": "2.0.0" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "end", "id": "end" }
        ],
        "edges": [ { "from": "start", "to": "end" } ]
    }));
    restarted
        .save_definition(tenant, &v2)
        .await
        .expect("save v2");
    let latest = restarted
        .get_definition(tenant, "invoice-review", None)
        .await
        .expect("latest");
    assert_eq!(latest.version, "2.0.0");
    let old = restarted
        .get_definition(tenant, "invoice-review", Some("1.0.0"))
        .await
        .expect("old version");
    assert_eq!(old.version, "1.0.0");

    // Terminal runs cannot be cancelled and resumed.
    assert!(matches!(
        restarted
            .resume_run(ResumeRunOptions {
                tenant_id: tenant,
                run_id: started.run.id,
                node_id: None,
                input: json!({}),
            })
            .await,
        Err(WorkflowRuntimeError::Conflict(_))
    ));

    cleanup(&url, &schema, &store).await;
}

#[tokio::test]
async fn compensation_parallel_join_and_cancel() {
    let Some((schema, store, runtime)) = setup().await else {
        return;
    };
    let url = std::env::var("MOFA_TEST_DATABASE_URL").unwrap();
    let attempts = Arc::new(AtomicU32::new(0));
    let attempts_clone = attempts.clone();
    runtime
        .engine()
        .register_function(
            "flaky",
            handler(move |_ctx| {
                let attempts = attempts_clone.clone();
                Box::pin(async move {
                    let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    Err(format!("boom #{n}"))
                })
            }),
        )
        .await;
    runtime
        .engine()
        .register_function(
            "compensate",
            handler(|ctx| {
                Box::pin(async move {
                    Ok(json!({
                        "compensated": true,
                        "error_seen": ctx.input.get("error").cloned().unwrap_or(Value::Null),
                        "failed_node": ctx.input.get("node_id").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;
    runtime
        .engine()
        .register_function(
            "branch_a",
            handler(|_ctx| Box::pin(async move { Ok(json!({ "a": 1 })) })),
        )
        .await;
    runtime
        .engine()
        .register_function(
            "branch_b",
            handler(|_ctx| Box::pin(async move { Ok(json!({ "b": 2 })) })),
        )
        .await;

    let tenant = Uuid::now_v7();
    let compensation = definition(json!({
        "metadata": { "id": "compensating", "name": "Compensating" },
        "config": {
            "retry_policy": { "max_retries": 2, "retry_delay_ms": 1, "exponential_backoff": false, "max_delay_ms": 5 }
        },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "flaky", "name": "Flaky", "executor_type": "function", "function": "flaky",
              "config": { "on_error": "undo" } },
            { "type": "task", "id": "undo", "name": "Undo", "executor_type": "function", "function": "compensate" },
            { "type": "task", "id": "never", "name": "Never", "executor_type": "none" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "flaky" },
            { "from": "flaky", "to": "never" },
            { "from": "never", "to": "end" },
            { "from": "undo", "to": "end" }
        ]
    }));
    runtime
        .save_definition(tenant, &compensation)
        .await
        .expect("save");
    let run = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "compensating".into(),
            version: None,
            input: json!({}),
            idempotency_key: None,
            created_by: None,
            wait: true,
        })
        .await
        .expect("start");
    assert_eq!(run.run.status, WorkflowRunStatus::Completed);
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        3,
        "initial attempt + 2 retries"
    );
    let output = run.run.output.expect("output");
    assert_eq!(output["compensated"], json!(true));
    assert_eq!(output["failed_node"], json!("flaky"));
    assert!(output["error_seen"].as_str().unwrap().contains("boom"));
    let nodes = runtime.list_node_runs(tenant, run.run.id).await.unwrap();
    let flaky = nodes.iter().find(|n| n.node_id == "flaky").unwrap();
    assert_eq!(flaky.status, NodeRunStatus::Failed);
    assert_eq!(flaky.attempt, 3);
    assert!(
        nodes
            .iter()
            .any(|n| n.node_id == "never" && n.status == NodeRunStatus::Skipped)
    );

    // Parallel branches and join ordering.
    let parallel = definition(json!({
        "metadata": { "id": "parallel", "name": "Parallel" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "parallel", "id": "fan" , "name": "Fan out" },
            { "type": "task", "id": "a", "name": "A", "executor_type": "function", "function": "branch_a" },
            { "type": "task", "id": "b", "name": "B", "executor_type": "function", "function": "branch_b" },
            { "type": "join", "id": "join", "name": "Join", "wait_for": ["a", "b"] },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "fan" },
            { "from": "fan", "to": "a" },
            { "from": "fan", "to": "b" },
            { "from": "a", "to": "join" },
            { "from": "b", "to": "join" },
            { "from": "join", "to": "end" }
        ]
    }));
    runtime
        .save_definition(tenant, &parallel)
        .await
        .expect("save parallel");
    let run = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "parallel".into(),
            version: None,
            input: json!({ "seed": 1 }),
            idempotency_key: None,
            created_by: None,
            wait: true,
        })
        .await
        .expect("start parallel");
    assert_eq!(run.run.status, WorkflowRunStatus::Completed);
    let output = run.run.output.expect("output");
    assert_eq!(output["a"]["a"], json!(1));
    assert_eq!(output["b"]["b"], json!(2));

    // Cancel while waiting.
    let waiting = definition(json!({
        "metadata": { "id": "waiter", "name": "Waiter" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "wait", "id": "wait", "name": "Wait", "event_type": "manual" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "wait" },
            { "from": "wait", "to": "end" }
        ]
    }));
    runtime
        .save_definition(tenant, &waiting)
        .await
        .expect("save waiter");
    let paused = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "waiter".into(),
            version: None,
            input: json!({}),
            idempotency_key: Some("wait-1".into()),
            created_by: None,
            wait: true,
        })
        .await
        .expect("start waiter");
    assert_eq!(paused.run.status, WorkflowRunStatus::Paused);
    let cancelled = runtime
        .cancel_run(tenant, paused.run.id)
        .await
        .expect("cancel");
    assert_eq!(cancelled.status, WorkflowRunStatus::Cancelled);
    assert!(runtime.get_checkpoint(tenant, paused.run.id).await.is_ok());
    assert!(matches!(
        runtime
            .resume_run(ResumeRunOptions {
                tenant_id: tenant,
                run_id: paused.run.id,
                node_id: None,
                input: json!({})
            })
            .await,
        Err(WorkflowRuntimeError::Conflict(_))
    ));

    cleanup(&url, &schema, &store).await;
}

#[tokio::test]
async fn subworkflow_loop_and_recovery() {
    let Some((schema, store, runtime)) = setup().await else {
        return;
    };
    let url = std::env::var("MOFA_TEST_DATABASE_URL").unwrap();

    runtime
        .engine()
        .register_function(
            "increment",
            handler(|ctx| {
                Box::pin(async move {
                    let value = ctx.input.get("value").and_then(Value::as_i64).unwrap_or(0);
                    Ok(json!({ "value": value + 1 }))
                })
            }),
        )
        .await;
    runtime
        .engine()
        .register_function(
            "child_v1",
            handler(|ctx| {
                Box::pin(async move {
                    Ok(json!({
                        "version": "v1",
                        "iterations": ctx.input.get("iterations").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;
    runtime
        .engine()
        .register_function(
            "child_v2",
            handler(|ctx| {
                Box::pin(async move {
                    Ok(json!({
                        "version": "v2",
                        "iterations": ctx.input.get("iterations").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;

    let tenant = Uuid::now_v7();
    let child = |version: &str, function: &str| {
        definition(json!({
            "metadata": { "id": "child", "name": "Child", "version": version },
            "nodes": [
                { "type": "start", "id": "start" },
                { "type": "task", "id": "run", "name": "Run child", "executor_type": "function", "function": function },
                { "type": "end", "id": "end" }
            ],
            "edges": [
                { "from": "start", "to": "run" },
                { "from": "run", "to": "end" }
            ]
        }))
    };
    runtime
        .save_definition(tenant, &child("1.0.0", "child_v1"))
        .await
        .expect("save child v1");
    runtime
        .save_definition(tenant, &child("2.0.0", "child_v2"))
        .await
        .expect("save child v2");

    let parent = definition(json!({
        "metadata": { "id": "parent", "name": "Parent", "version": "1.0.0" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "loop", "id": "counter", "name": "Counter",
              "executor_type": "function", "function": "increment",
              "condition": { "condition_type": "count", "max": 3 } },
            { "type": "sub_workflow", "id": "child", "name": "Child", "workflow_id": "child" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "counter" },
            { "from": "counter", "to": "child" },
            { "from": "child", "to": "end" }
        ]
    }));
    runtime
        .save_definition(tenant, &parent)
        .await
        .expect("save parent");

    let started = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "parent".into(),
            version: None,
            input: json!({ "value": 1 }),
            idempotency_key: Some("parent-v2".into()),
            created_by: None,
            wait: true,
        })
        .await
        .expect("start parent");
    assert_eq!(
        started.run.status,
        WorkflowRunStatus::Completed,
        "error: {:?}",
        started.run.error
    );
    let output = started.run.output.expect("parent output");
    assert_eq!(output["version"], "v2");
    assert_eq!(output["iterations"], 3);

    // Sub-workflows resolve the active definition version.
    let active = runtime
        .activate_version(tenant, "child", "1.0.0")
        .await
        .expect("activate child v1");
    assert!(active.active);
    let started = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "parent".into(),
            version: None,
            input: json!({ "value": 1 }),
            idempotency_key: Some("parent-v1".into()),
            created_by: None,
            wait: true,
        })
        .await
        .expect("start parent with active child v1");
    assert_eq!(started.run.status, WorkflowRunStatus::Completed);
    assert_eq!(started.run.output.expect("parent output")["version"], "v1");

    // Recovery: a run interrupted after persisting completed node runs resumes
    // from the next node without re-executing prior work.
    let recovery = definition(json!({
        "metadata": { "id": "recover", "name": "Recover", "version": "1.0.0" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "prepare", "name": "Prepare", "executor_type": "function", "function": "prepare" },
            { "type": "task", "id": "finish", "name": "Finish", "executor_type": "function", "function": "finish" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "prepare" },
            { "from": "prepare", "to": "finish" },
            { "from": "finish", "to": "end" }
        ]
    }));
    runtime
        .save_definition(tenant, &recovery)
        .await
        .expect("save recovery");

    let now = chrono::Utc::now();
    let run_id = Uuid::now_v7();
    store
        .create_run(&WorkflowRun {
            id: run_id,
            tenant_id: tenant,
            workflow_id: "recover".into(),
            workflow_version: "1.0.0".into(),
            status: WorkflowRunStatus::Running,
            input: json!({ "value": 5 }),
            output: None,
            current_node_id: None,
            error: None,
            idempotency_key: Some("interrupted-1".into()),
            created_by: None,
            created_at: now,
            started_at: Some(now),
            completed_at: None,
            updated_at: now,
        })
        .await
        .expect("create interrupted run");
    for (node_id, node_type, input, output) in [
        (
            "start",
            "start",
            json!({ "value": 5 }),
            json!({ "value": 5 }),
        ),
        (
            "prepare",
            "task",
            json!({ "value": 5 }),
            json!({ "value": 6 }),
        ),
    ] {
        store
            .upsert_node_run(&WorkflowNodeRun {
                id: Uuid::now_v7(),
                run_id,
                node_id: node_id.to_string(),
                node_type: node_type.to_string(),
                status: NodeRunStatus::Completed,
                attempt: 1,
                input,
                output: Some(output),
                error: None,
                started_at: now,
                completed_at: Some(now),
                updated_at: now,
            })
            .await
            .expect("persist completed node");
    }

    // The fresh runtime intentionally lacks the `prepare` handler: recovery
    // must continue after the persisted nodes instead of re-running them.
    let recovered_runtime = WorkflowRuntime::new(store.clone() as Arc<dyn WorkflowRuntimeStore>);
    recovered_runtime
        .engine()
        .register_function(
            "finish",
            handler(|ctx| {
                Box::pin(async move {
                    let value = ctx.input.get("value").and_then(Value::as_i64).unwrap_or(0);
                    Ok(json!({ "finished": value * 2 }))
                })
            }),
        )
        .await;
    let recovered = recovered_runtime
        .recover_runs()
        .await
        .expect("recover runs");
    assert_eq!(recovered, vec![run_id]);
    let finished = recovered_runtime
        .get_run(tenant, run_id)
        .await
        .expect("finished run");
    assert_eq!(finished.status, WorkflowRunStatus::Completed);
    assert_eq!(finished.output.expect("output"), json!({ "finished": 12 }));

    cleanup(&url, &schema, &store).await;
}

#[tokio::test]
async fn sql_read_write_tasks_and_idempotency() {
    let Some((schema, store, runtime)) = setup().await else {
        return;
    };
    let url = std::env::var("MOFA_TEST_DATABASE_URL").unwrap();
    // Use the database's public schema for data source tables.
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("admin connect");
    let table = format!("mofa_sql_task_{}", Uuid::now_v7().simple());
    sqlx::query(&format!(
        "CREATE TABLE public.{table} (id SERIAL PRIMARY KEY, label TEXT NOT NULL, amount BIGINT NOT NULL)"
    ))
    .execute(&admin)
    .await
    .expect("create table");

    let (username, password, host, port, database) = parse_pg_url(&url).expect("parse db url");
    let ds_schema_table = table.clone();
    let ds_store = PostgresDataSourceStore::connect_with_schema(&url, &schema)
        .await
        .expect("connect data source store");
    ds_store.run_migrations().await.expect("ds migrations");
    let mut secrets = std::collections::HashMap::new();
    secrets.insert("test:db_password".to_string(), password.clone());
    let ds_service = PostgresDataSourceService::new(
        Arc::new(ds_store),
        Arc::new(MapSecretResolver::new(secrets)),
    );
    let tenant = Uuid::now_v7();
    let now = chrono::Utc::now();
    let data_source = ds_service
        .create_data_source(mofa_kernel::data::DataSourceRecord {
            id: Uuid::now_v7(),
            tenant_id: tenant,
            name: format!("ds-{table}"),
            kind: mofa_kernel::data::DataSourceKind::Postgres,
            host,
            port,
            database,
            username,
            credential_ref: "test:db_password".into(),
            ssl_mode: None,
            max_connections: 4,
            statement_timeout_ms: 5_000,
            max_rows: 50,
            allow_write: true,
            enabled: true,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("create data source");
    runtime
        .engine()
        .set_sql_executor(Arc::new(ds_service))
        .await;
    let data_source_id = data_source.id.to_string();
    let select_sql =
        format!("SELECT id, label, amount FROM public.{table} WHERE label = $1 ORDER BY id");
    let insert_sql =
        format!("INSERT INTO public.{table} (label, amount) VALUES ($1, $2) RETURNING id");
    let read_def = definition(json!({
        "metadata": { "id": "sql-flow", "name": "SQL flow" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "write", "name": "Insert", "executor_type": "sql",
              "data_source_id": data_source_id, "query": insert_sql, "params": ["{{ input.label }}", "{{ input.amount }}"],
              "mode": "write" },
            { "type": "task", "id": "read", "name": "Read", "executor_type": "sql",
              "data_source_id": data_source_id, "query": select_sql, "params": ["{{ run.input.label }}"],
              "mode": "read", "max_rows": 10 },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "write" },
            { "from": "write", "to": "read" },
            { "from": "read", "to": "end" }
        ]
    }));
    // Insert uses RETURNING id in a write request: bind_and_execute handles it.
    runtime
        .save_definition(tenant, &read_def)
        .await
        .expect("save sql flow");
    let run = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "sql-flow".into(),
            version: None,
            input: json!({ "label": "alpha", "amount": 42 }),
            idempotency_key: Some("sql-run-1".into()),
            created_by: None,
            wait: true,
        })
        .await
        .expect("start sql flow");
    assert_eq!(
        run.run.status,
        WorkflowRunStatus::Completed,
        "error: {:?}",
        run.run.error
    );
    let output = run.run.output.expect("output");
    let rows = output["rows"].as_array().expect("rows array");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["label"], json!("alpha"));
    assert_eq!(rows[0]["amount"], json!(42));

    // Direct SQL write idempotency: replaying the same key must not insert twice.
    let ds_service = PostgresDataSourceService::new(
        Arc::new(
            PostgresDataSourceStore::connect_with_schema(&url, &schema)
                .await
                .expect("reconnect ds store"),
        ),
        Arc::new(MapSecretResolver::new({
            let mut map = std::collections::HashMap::new();
            map.insert("test:db_password".to_string(), password);
            map
        })),
    );
    // Ensure ds migrations in same schema are applied already (they are).
    use mofa_kernel::data::{SqlExecutor, SqlMode, SqlRequest, SqlStatement};
    let write_req = |key: &str| SqlRequest {
        tenant_id: tenant,
        data_source_id: data_source.id,
        statement: SqlStatement {
            query: format!("INSERT INTO public.{table} (label, amount) VALUES ($1, $2)"),
            params: vec![json!("beta"), json!(7)],
        },
        mode: SqlMode::Write,
        max_rows: None,
        timeout_ms: None,
        idempotency_key: Some(key.to_string()),
    };
    let first = ds_service
        .execute(write_req("write-beta"))
        .await
        .expect("write 1");
    assert_eq!(first.affected_rows, Some(1));
    let replay = ds_service
        .execute(write_req("write-beta"))
        .await
        .expect("write replay");
    assert!(replay.replayed);
    let count: (i64,) = sqlx::query_as(&format!(
        "SELECT COUNT(*) FROM public.{table} WHERE label = 'beta'"
    ))
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(count.0, 1);

    let _ = sqlx::query(&format!("DROP TABLE IF EXISTS public.{table}"))
        .execute(&admin)
        .await;
    admin.close().await;
    cleanup(&url, &schema, &store).await;
}

fn parse_pg_url(url: &str) -> Option<(String, String, String, u16, String)> {
    let rest = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"))?;
    let (auth, hostpart) = rest.split_once('@')?;
    let (user, pass) = auth.split_once(':')?;
    let (hostport, database) = hostpart.split_once('/')?;
    let db = database.split('?').next().unwrap_or(database);
    let (host, port) = match hostport.split_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()?),
        None => (hostport.to_string(), 5432),
    };
    Some((
        user.to_string(),
        pass.to_string(),
        host,
        port,
        db.to_string(),
    ))
}

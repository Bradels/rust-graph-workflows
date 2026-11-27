//! The long-running server, for other services: a small JSON API and MCP over HTTP, on
//! 127.0.0.1 only. It also picks up review-form answers every few seconds, and serves a
//! read-only browser of the asset library at /library/ (and /apps/library/, for RIDGE).

use crate::engine::{Answer, Engine};
use crate::env::Environment;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::sync::Arc;

type Shared = Arc<Environment>;

fn reply(r: anyhow::Result<Value>, env: &Environment) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": env.scrub(&format!("{e:#}"))}))).into_response(),
    }
}

async fn blocking<F: FnOnce(&Environment) -> anyhow::Result<Value> + Send + 'static>(env: Shared, f: F) -> Response {
    let e2 = env.clone();
    match tokio::task::spawn_blocking(move || f(&e2)).await {
        Ok(r) => reply(r, &env),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

pub fn run(env: Environment, port: Option<u16>) -> anyhow::Result<()> {
    let port = port.unwrap_or(env.serve.port);
    let env: Shared = Arc::new(env);
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let poll_env = env.clone();
        tokio::spawn(async move {
            loop {
                let e = poll_env.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let eng = Engine::new(&e);
                    match crate::review::poll(&eng) {
                        Ok(done) => {
                            for d in done {
                                eprintln!("review answer applied: {}", d);
                            }
                        }
                        Err(err) => eprintln!("review poll: {err:#}"),
                    }
                })
                .await;
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        });

        let app = Router::new()
            .route("/", get(|State(env): State<Shared>| async move {
                let e = env.clone();
                let html = tokio::task::spawn_blocking(move || crate::view::page(&e)).await.unwrap_or_default();
                axum::response::Html(html)
            }))
            .route("/health", get(|| async { Json(json!({"ok": true, "tool": crate::library::tool_string()})) }))
            .route("/agents", get(|State(env): State<Shared>| async move { blocking(env, |e| crate::mcp::agents(e, None)).await }))
            .route("/agents/{name}", get(|State(env): State<Shared>, Path(name): Path<String>| async move {
                blocking(env, move |e| crate::mcp::agents(e, Some(&name))).await
            }))
            .route("/agents/{name}/runs", post(|State(env): State<Shared>, Path(name): Path<String>, Json(inputs): Json<Value>| async move {
                blocking(env, move |e| Engine::new(e).start(&name, &inputs.as_object().cloned().unwrap_or_default(), None)).await
            }))
            .route("/runs", get(|State(env): State<Shared>, Query(q): Query<std::collections::HashMap<String, String>>| async move {
                let waiting = q.get("waiting").map(|v| v == "true").unwrap_or(false);
                blocking(env, move |e| Ok(json!({"runs": Engine::new(e).list(50, waiting)?}))).await
            }))
            .route("/runs/{id}", get(|State(env): State<Shared>, Path(id): Path<String>| async move {
                blocking(env, move |e| Engine::new(e).status(&id)).await
            }))
            .route("/runs/{id}/resume", post(|State(env): State<Shared>, Path(id): Path<String>, Json(b): Json<Value>| async move {
                blocking(env, move |e| {
                    let s = |k: &str| b[k].as_str().map(String::from);
                    Engine::new(e).resume(&id, Answer { decision: s("decision").unwrap_or_default(), text: s("text"), pick: s("pick"), by: s("by").unwrap_or_else(|| e.asked_by.clone()) })
                }).await
            }))
            .route("/deliver", post(|State(env): State<Shared>, Json(b): Json<Value>| async move {
                blocking(env, move |e| crate::deliver::deliver(&Engine::new(e), b["asset"].as_str().unwrap_or(""), b["target"].as_str().unwrap_or(""), b["name"].as_str())).await
            }))
            .route("/batch", post(|State(env): State<Shared>, Json(b): Json<Value>| async move {
                blocking(env, move |e| crate::batch::run(&Engine::new(e), b["list"].as_str().unwrap_or(""))).await
            }))
            .route("/mcp", post(|State(env): State<Shared>, Json(msg): Json<Value>| async move {
                let e2 = env.clone();
                let r = tokio::task::spawn_blocking(move || crate::mcp::handle(&e2, &msg)).await.ok().flatten();
                match r {
                    Some(v) => Json(v).into_response(),
                    None => StatusCode::ACCEPTED.into_response(),
                }
            }))
            ;
        let app = crate::browse::add(app, "/library");
        let app = crate::browse::add(app, "/apps/library").with_state(env.clone());

        let addr = format!("127.0.0.1:{port}");
        let listener = tokio::net::TcpListener::bind(&addr).await?;
        eprintln!("{} serving on http://{addr} (environment '{}')", crate::library::tool_string(), env.name);
        axum::serve(listener, app).await?;
        Ok::<(), anyhow::Error>(())
    })
}

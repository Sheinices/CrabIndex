// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

use super::*;
use axum::body::Bytes;
use axum::http::{Method, StatusCode, Uri};
use axum::Router;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::net::TcpListener;

fn old_id() -> String {
    "a".repeat(64)
}

fn next_id() -> String {
    "b".repeat(64)
}

fn image_id() -> String {
    format!("sha256:{}", "c".repeat(64))
}

fn legacy() -> Value {
    json!({
        "Name": "/cffetch",
        "Id": old_id(),
        "Config": {
            "Image": "ghcr.io/fixture/cffetch:latest",
            "Labels": { "crabindex.managed": "1" },
            "Env": [
                "CFFETCH_BIND=127.0.0.1",
                "CFFETCH_PORT=8192",
                "CFFETCH_IMPERSONATE=chrome136",
                "CFFETCH_PROXY=http://user:secret@localhost",
                "OTHER_SECRET=unused"
            ]
        },
        "State": { "Running": true },
        "HostConfig": {
            "NetworkMode": "host",
            "RestartPolicy": { "Name": "unless-stopped" },
            "Memory": 536_870_912,
            "NanoCpus": 750_000_000
        }
    })
}

fn image() -> Value {
    json!({
        "Id": image_id(),
        "Config": { "Labels": {
            "org.opencontainers.image.version": TARGET,
            "org.opencontainers.image.source": "https://github.com/Sheinices/CrabIndex"
        }}
    })
}

fn candidate() -> Value {
    let mut info = legacy();
    info["Id"] = json!(next_id());
    info["Image"] = json!(image_id());
    info["Config"]["Image"] = json!(image_id());
    info["Config"]["Labels"]["crabindex.cffetch.version"] = json!(TARGET);
    info["Config"]["Labels"]["org.opencontainers.image.version"] = json!(TARGET);
    info
}

#[test]
fn status_exposes_no_proxy_secrets_and_distinguishes_first_install() {
    let idle = Job {
        stage: "idle",
        error: None,
    };
    let old = Container::parse(&legacy()).unwrap();
    let status = snapshot(idle, Ok(Some((old, true))));
    assert!(status["installed"].is_null());
    assert_eq!(status["canUpdate"], true);
    assert_eq!(status["canInstall"], false);
    assert!(!status.to_string().contains("secret"));

    let current = Container::parse(&candidate()).unwrap();
    assert_eq!(
        snapshot(idle, Ok(Some((current, true))))["canUpdate"],
        false
    );
    let absent = snapshot(idle, Ok(None));
    assert_eq!(absent["canInstall"], true);
    assert_eq!(absent["canUpdate"], false);
    assert_eq!(snapshot(idle, Err("missing"))["canInstall"], false);
}

#[test]
fn never_replaces_foreign_custom_stopped_or_newer_containers() {
    for (field, value, reason) in [
        ("/Config/Labels/crabindex.managed", json!("0"), "unmanaged"),
        (
            "/Config/Image",
            json!("registry.example/custom:latest"),
            "custom",
        ),
        ("/Config/Image", json!(format!("{IMAGE}:999.0.0")), "newer"),
        ("/Config/Env/0", json!("CFFETCH_BIND=0.0.0.0"), "custom"),
        ("/Config/Env/1", json!("CFFETCH_PORT=9000"), "custom"),
        ("/HostConfig/NetworkMode", json!("bridge"), "custom"),
        ("/State/Running", json!(false), "stopped"),
    ] {
        let mut info = legacy();
        *info.pointer_mut(field).unwrap() = value;
        assert_eq!(Container::parse(&info).err(), Some(reason), "{field}");
    }
    for key in ["com.docker.compose.project", "crabindex.cffetch.custom"] {
        let mut info = legacy();
        info["Config"]["Labels"][key] = json!("1");
        assert!(Container::parse(&info).is_err());
    }
    let mut info = candidate();
    info["Mounts"] = json!([{"Type":"bind"}]);
    assert_eq!(Container::parse(&info).err(), Some("custom"));
    let mut info = candidate();
    info["Config"]["Image"] = json!("another-image");
    assert_eq!(Container::parse(&info).err(), Some("custom"));
}

#[tokio::test]
async fn server_and_helper_are_mutually_exclusive() {
    let _guard = super::super::INSTALL_LOCK.lock().await;
    assert_eq!(apply(&format!("target={TARGET}")).await, Err("busy"));
    assert_eq!(
        apply(&format!("target={TARGET}&install=1")).await,
        Err("busy")
    );
}

// Script Docker 1.41 and the local health endpoint in a single loopback fixture.
// Checking the full operation order also rules out stopping a container on a failed pull.
type Step = (String, StatusCode, Value);

fn ok(route: impl Into<String>, body: Value) -> Step {
    (route.into(), StatusCode::OK, body)
}

fn action(route: impl Into<String>) -> Step {
    (route.into(), StatusCode::NO_CONTENT, Value::Null)
}

fn inspect_image() -> String {
    format!("GET /v1.41/images/{IMAGE}:{TARGET}/json")
}

fn pull() -> String {
    format!(
        "POST /v1.41/images/create?fromImage=ghcr.io%2Fsheinices%2Fcrabindex-cffetch&tag={TARGET}"
    )
}

const INSPECT: &str = "GET /v1.41/containers/cffetch/json";
const CREATE: &str = "POST /v1.41/containers/create";

async fn exercise(steps: Vec<Step>, expected: Result<()>) {
    let _guard = super::super::INSTALL_LOCK.lock().await;
    let plan = Arc::new(Mutex::new(VecDeque::from(steps)));
    plan.lock()
        .push_front(ok("GET /version", json!({"ApiVersion": "1.41"})));
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let requests = plan.clone();
    let app = Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
        let (route, status, reply) = requests.lock().pop_front().expect("unexpected request");
        assert_eq!(format!("{method} {uri}"), route);
        if route == CREATE {
            let config: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(config["Image"], image_id());
            assert_eq!(config["User"], "65532:65532");
            assert_eq!(config["HostConfig"]["Memory"], 536_870_912);
            assert_eq!(config["HostConfig"]["NanoCpus"], 750_000_000);
            assert_eq!(config["HostConfig"]["CapDrop"], json!(["ALL"]));
            assert_eq!(
                config["Env"].as_array().unwrap().as_slice(),
                &legacy()["Config"]["Env"].as_array().unwrap()[..4]
            );
            assert!(config.get("Cmd").is_none());
        }
        async move {
            let text = if reply.is_null() {
                String::new()
            } else {
                reply.to_string()
            };
            (status, text)
        }
    });
    let task = tokio::spawn(async move {
        axum::serve(server, app).await.unwrap();
    });
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let service = Service {
        docker: Docker::negotiate(client.clone(), &base).await.unwrap(),
        client,
        health: format!("{base}/health"),
    };
    let old = Container::parse(&legacy()).unwrap();
    let result = service.replace(Some(old)).await;
    task.abort();
    stage("idle");
    assert_eq!(result, expected);
    assert!(plan.lock().is_empty(), "unconsumed Docker requests");
}

fn switching() -> Vec<Step> {
    let old = old_id();
    let next = next_id();
    vec![
        ok(INSPECT, legacy()),
        ok(CREATE, json!({"Id": next})),
        action(format!(
            "POST /v1.41/containers/{old}/rename?name=cffetch-previous-{}",
            &old[..12]
        )),
        action(format!("POST /v1.41/containers/{old}/stop?t=10")),
        action(format!("POST /v1.41/containers/{next}/rename?name=cffetch")),
        action(format!("POST /v1.41/containers/{next}/start")),
        ok(INSPECT, candidate()),
    ]
}

#[tokio::test]
async fn retries_interrupted_pull_and_removes_old_only_after_versioned_health() {
    let mut plan = vec![
        (inspect_image(), StatusCode::NOT_FOUND, Value::Null),
        ok(
            pull(),
            json!({"errorDetail": {"message":"short read: unexpected EOF"}}),
        ),
        ok(pull(), json!({"status":"download complete"})),
        ok(inspect_image(), image()),
    ];
    plan.extend(switching());
    plan.extend([
        ok(
            "GET /health",
            json!({"ok":true, "service":"crabindex-cffetch", "version":TARGET}),
        ),
        action(format!("DELETE /v1.41/containers/{}?force=false", old_id())),
    ]);
    exercise(plan, Ok(())).await;
}

#[tokio::test]
async fn rename_conflict_never_stops_a_different_container() {
    let old = old_id();
    let backup = format!("cffetch-previous-{}", &old[..12]);
    let mut other = legacy();
    other["Name"] = json!(format!("/{backup}"));
    other["Id"] = json!("d".repeat(64));
    let plan = vec![
        ok(inspect_image(), image()),
        ok(INSPECT, legacy()),
        ok(CREATE, json!({"Id": next_id()})),
        (
            format!("POST /v1.41/containers/{old}/rename?name={backup}"),
            StatusCode::CONFLICT,
            Value::Null,
        ),
        ok(format!("GET /v1.41/containers/{backup}/json"), other),
        action(format!("DELETE /v1.41/containers/{}?force=true", next_id())),
    ];
    exercise(plan, Err("changed")).await;
}

#[tokio::test]
async fn failed_candidate_restores_the_original_id_and_verifies_health() {
    let old = old_id();
    let mut stopped = candidate();
    stopped["State"]["Running"] = json!(false);
    let mut plan = vec![ok(inspect_image(), image())];
    plan.extend(switching());
    plan.extend([
        ok(
            "GET /health",
            json!({"ok":true,"service":"crabindex-cffetch","version":"0.0.1"}),
        ),
        ok(INSPECT, stopped),
        action(format!("DELETE /v1.41/containers/{}?force=true", next_id())),
        action(format!("POST /v1.41/containers/{old}/rename?name=cffetch")),
        action(format!("POST /v1.41/containers/{old}/start")),
        ok(INSPECT, legacy()),
        ok("GET /health", json!({"ok":true})),
    ]);
    exercise(plan, Err("restored")).await;
}

#[tokio::test]
async fn refuses_registry_errors_wrong_images_and_changed_containers_before_switching() {
    let miss = (inspect_image(), StatusCode::NOT_FOUND, Value::Null);
    exercise(
        vec![
            miss.clone(),
            ok(pull(), json!({"error": "unauthorized: secret"})),
        ],
        Err("denied"),
    )
    .await;

    let mut wrong = image();
    wrong["Config"]["Labels"]["org.opencontainers.image.source"] = json!("https://example.com");
    exercise(
        vec![
            miss,
            ok(pull(), json!({"status":"complete"})),
            ok(inspect_image(), wrong),
        ],
        Err("image"),
    )
    .await;

    let mut changed = legacy();
    changed["HostConfig"]["Memory"] = json!(268_435_456);
    exercise(
        vec![ok(inspect_image(), image()), ok(INSPECT, changed)],
        Err("changed"),
    )
    .await;
}

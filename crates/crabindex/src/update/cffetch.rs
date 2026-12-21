// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Manage only the local cffetch from scripts/install.sh. The panel never
//! controls the image, Docker socket, or health URL, and never restarts CrabIndex.

mod docker;

#[cfg(test)]
mod tests;

use docker::Docker;
use parking_lot::Mutex;
use reqwest::{redirect, Client};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::{sleep, timeout};

use crab_core::log::{self, cat};

const TARGET: &str = env!("CARGO_PKG_VERSION");
const IMAGE: &str = "ghcr.io/sheinices/crabindex-cffetch";
const HEALTH: &str = "http://127.0.0.1:8192/health";
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy)]
struct Job {
    stage: &'static str,
    error: Option<&'static str>,
}

static JOB: Mutex<Job> = Mutex::new(Job {
    stage: "idle",
    error: None,
});

fn stage(name: &'static str) {
    *JOB.lock() = Job {
        stage: name,
        error: None,
    };
}

fn running(info: &Value) -> bool {
    let state = &info["State"];
    state["Running"] == true && state["Paused"] != true && state["Restarting"] != true
}

fn managed(info: &Value) -> bool {
    let labels = &info["Config"]["Labels"];
    labels["crabindex.managed"] == "1" && labels["com.docker.compose.project"].is_null()
}

fn local_env() -> Vec<String> {
    vec!["CFFETCH_BIND=127.0.0.1".into(), "CFFETCH_PORT=8192".into()]
}

// Kept private: env can contain proxy credentials. Never serialize or log this struct.
#[derive(PartialEq)]
struct Container {
    id: String,
    version: Option<String>,
    memory: u64,
    cpus: u64,
    env: Vec<String>,
}

impl Container {
    fn parse(info: &Value) -> Result<Self> {
        let config = &info["Config"];
        let labels = &config["Labels"];
        let host = &info["HostConfig"];
        if !managed(info) {
            return Err("unmanaged");
        }
        if !running(info) {
            return Err("stopped");
        }
        if labels["crabindex.cffetch.custom"] == "1"
            || host["NetworkMode"] != "host"
            || host["RestartPolicy"]["Name"] != "unless-stopped"
            || host["Privileged"] == true
            || host["AutoRemove"] == true
            || info["Mounts"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
            || ["CapAdd", "Devices", "Binds", "VolumesFrom"]
                .iter()
                .any(|key| host[*key].as_array().is_some_and(|items| !items.is_empty()))
        {
            return Err("custom");
        }

        let image = config["Image"].as_str().ok_or("custom")?;
        let version = if let Some(version) = labels["crabindex.cffetch.version"].as_str() {
            // The panel creates containers by immutable image ID, not by tag.
            if !image.strip_prefix("sha256:").is_some_and(docker::valid_id)
                || info["Image"] != image
                || labels["org.opencontainers.image.version"] != version
            {
                return Err("custom");
            }
            Some(version)
        } else if let Some((repo, tag)) = image.rsplit_once(':') {
            if repo == IMAGE && tag == "latest" {
                Some(
                    labels["org.opencontainers.image.version"]
                        .as_str()
                        .ok_or("custom")?,
                )
            } else if repo == IMAGE || repo == "crabindex-cffetch" {
                Some(tag)
            } else if repo.starts_with("ghcr.io/") && repo.ends_with("/cffetch") && tag == "latest"
            {
                // Original installer-managed containers have no version in /health.
                None
            } else {
                return Err("custom");
            }
        } else {
            return Err("custom");
        };
        if let Some(version) = version {
            if super::parse_version(version).is_none() {
                return Err("custom");
            }
            if super::is_newer(version, TARGET) {
                return Err("newer");
            }
        }

        let mut env = local_env();
        for entry in config["Env"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            match entry.split_once('=') {
                Some(("CFFETCH_PROXY" | "CFFETCH_IMPERSONATE", _)) => env.push(entry.to_owned()),
                Some(("CFFETCH_BIND", "127.0.0.1") | ("CFFETCH_PORT", "8192")) => {}
                Some((key, _)) if key.starts_with("CFFETCH_") => return Err("custom"),
                _ => {}
            }
        }
        Ok(Self {
            id: info["Id"].as_str().ok_or("docker")?.to_owned(),
            version: version.map(str::to_owned),
            memory: host["Memory"].as_u64().filter(|v| *v > 0).ok_or("custom")?,
            cpus: host["NanoCpus"]
                .as_u64()
                .filter(|v| *v > 0)
                .ok_or("custom")?,
            env,
        })
    }
}

struct Service {
    docker: Docker,
    client: Client,
    health: String,
}

impl Service {
    async fn local() -> Result<Self> {
        if super::asset_name().is_none()
            || std::env::var_os("INVOCATION_ID").is_none()
            || std::env::var_os("CRABINDEX_DOCKER").is_some()
            || std::path::Path::new("/.dockerenv").exists()
        {
            return Err("platform");
        }
        let conf = crab_core::conf();
        if !matches!(
            conf.cffetch.url.trim_end_matches('/'),
            "http://127.0.0.1:8192/fetch" | "http://localhost:8192/fetch"
        ) {
            return Err("remote");
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()
            .map_err(|_| "docker")?;
        Ok(Self {
            docker: Docker::connect().await?,
            client,
            health: HEALTH.to_owned(),
        })
    }

    async fn current(&self) -> Result<Option<Container>> {
        match self.docker.inspect("cffetch").await {
            Ok(info) => Container::parse(&info).map(Some),
            // An older installer could start FlareSolverr but fail to pull cffetch.
            // Only offer an explicit first install for that managed local setup.
            Err("missing") => {
                let browser = self.docker.inspect("flaresolverr").await?;
                if !managed(&browser) || !running(&browser) {
                    return Err("missing");
                }
                std::net::TcpListener::bind(("127.0.0.1", 8192)).map_err(|_| "occupied")?;
                Ok(None)
            }
            Err(code) => Err(code),
        }
    }

    async fn healthy(&self, version: Option<&str>) -> bool {
        let Ok(mut response) = self.client.get(&self.health).send().await else {
            return false;
        };
        if !response.status().is_success() {
            return false;
        }
        let mut buf = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if chunk.len() <= 4096 - buf.len() => buf.extend_from_slice(&chunk),
                Ok(None) => break,
                _ => return false,
            }
        }
        let Ok(body) = serde_json::from_slice::<Value>(&buf) else {
            return false;
        };
        body["ok"] == true
            && version
                .is_none_or(|v| body["service"] == "crabindex-cffetch" && body["version"] == v)
    }

    async fn ready(&self, id: &str, version: Option<&str>) -> bool {
        let poll = async {
            loop {
                let Ok(info) = self.docker.inspect("cffetch").await else {
                    return false;
                };
                if info["Id"] != id || !running(&info) {
                    return false;
                }
                if self.healthy(version).await {
                    return true;
                }
                sleep(Duration::from_millis(750)).await;
            }
        };
        timeout(Duration::from_secs(20), poll)
            .await
            .unwrap_or(false)
    }

    async fn switch(&self, old: Option<&Container>, next: &str) -> Result<()> {
        if let Some(old) = old {
            self.docker.stop(&old.id).await?;
        }
        self.docker.rename(next, "cffetch").await?;
        self.docker.start(next).await?;
        stage("checking");
        if !self.ready(next, Some(TARGET)).await {
            return Err("health");
        }
        Ok(())
    }

    async fn replace(&self, old: Option<Container>) -> Result<()> {
        let image = self.docker.prepare_image().await?;
        // The pull may take minutes. Don't touch a container changed outside the panel.
        if self.current().await? != old {
            return Err("changed");
        }
        let next = self.docker.create(old.as_ref(), &image).await?;
        stage("switching");
        let Some(old) = old else {
            if self.switch(None, &next).await.is_err() {
                self.docker
                    .remove(&next, true)
                    .await
                    .map_err(|_| "cleanup")?;
                return Err("install_failed");
            }
            return Ok(());
        };
        let backup = format!("cffetch-previous-{}", &old.id[..12]);
        if self.docker.rename(&old.id, &backup).await.is_err() {
            self.docker
                .remove(&next, true)
                .await
                .map_err(|_| "cleanup")?;
            return Err("changed");
        }
        if self.switch(Some(&old), &next).await.is_err() {
            stage("rollback");
            self.docker
                .remove(&next, true)
                .await
                .map_err(|_| "restore")?;
            self.docker
                .rename(&old.id, "cffetch")
                .await
                .map_err(|_| "restore")?;
            self.docker.start(&old.id).await.map_err(|_| "restore")?;
            if !self.ready(&old.id, old.version.as_deref()).await {
                return Err("restore");
            }
            return Err("restored");
        }
        self.docker
            .remove(&old.id, false)
            .await
            .map_err(|_| "cleanup")
    }
}

fn snapshot(job: Job, current: Result<Option<(Container, bool)>>) -> Value {
    let mut value = json!({
        "target": TARGET,
        "stage": job.stage,
        "error": job.error,
        "canUpdate": false,
        "canInstall": false,
    });
    match current {
        Ok(Some((old, healthy))) => {
            value["canUpdate"] = json!(old.version.as_deref() != Some(TARGET) || !healthy);
            value["installed"] = json!(old.version);
            value["healthy"] = json!(healthy);
        }
        Ok(None) => value["canInstall"] = json!(true),
        Err("busy") => {}
        Err(reason) => value["reason"] = json!(reason),
    }
    value
}

pub async fn status() -> Value {
    let job = *JOB.lock();
    if !matches!(job.stage, "idle" | "done" | "error") {
        return snapshot(job, Err("busy"));
    }
    let current = async {
        let service = Service::local().await?;
        let Some(old) = service.current().await? else {
            return Ok(None);
        };
        let healthy = service.healthy(old.version.as_deref()).await;
        Ok(Some((old, healthy)))
    };
    let current = timeout(Duration::from_secs(6), current)
        .await
        .unwrap_or(Err("docker"));
    let mut value = snapshot(job, current);
    value["enabled"] = json!(crab_core::conf().cffetch.enable);
    value
}

pub async fn apply(query: &str) -> Result<Value> {
    let install = query == format!("target={TARGET}&install=1");
    if !install && query != format!("target={TARGET}") {
        return Err("changed");
    }
    let guard = super::INSTALL_LOCK.try_lock().map_err(|_| "busy")?;
    if super::restart_requested() {
        return Err("busy");
    }
    let service = Service::local().await?;
    let old = service.current().await?;
    if install != old.is_none() {
        return Err("changed");
    }
    if old.as_ref().and_then(|item| item.version.as_deref()) == Some(TARGET)
        && service.healthy(Some(TARGET)).await
    {
        return Err("current");
    }
    stage("pulling");
    let starting = snapshot(*JOB.lock(), Err("busy"));
    log::warn(
        cat::HOST,
        format!("cffetch: updating to {TARGET} from the admin panel"),
    );
    tokio::spawn(async move {
        let _guard = guard;
        match service.replace(old).await {
            Ok(()) => {
                stage("done");
                log::warn(cat::HOST, format!("cffetch: installed {TARGET}"));
            }
            Err(code) => {
                *JOB.lock() = Job {
                    stage: "error",
                    error: Some(code),
                };
                log::error(cat::HOST, format!("cffetch: update failed ({code})"));
            }
        }
    });
    Ok(starting)
}

// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! A deliberately narrow Docker Engine client. No host from the environment,
//! shell, registry credentials, redirects, or user-supplied container options.

use std::time::Duration;

use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::{json, Value};

use super::{local_env, stage, Container, Result, IMAGE, TARGET};

const MAX_JSON: usize = 1024 * 1024;

pub(super) struct Docker {
    client: Client,
    base: String,
}

async fn read(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "docker")? {
        if chunk.len() > limit - buf.len() {
            return Err("docker");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn send(request: RequestBuilder) -> Result<Response> {
    let response = request.send().await.map_err(|_| "docker")?;
    match response.status() {
        StatusCode::NOT_FOUND => Err("missing"),
        status if status.is_success() => Ok(response),
        _ => Err("docker"),
    }
}

async fn json_body(request: RequestBuilder) -> Result<Value> {
    let bytes = read(send(request).await?, MAX_JSON).await?;
    serde_json::from_slice(&bytes).map_err(|_| "docker")
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

// Engine versions report registry failures either in the HTTP response or as
// a final JSON progress event. Classify them without exposing daemon messages.
fn pull_failure(message: &str) -> &'static str {
    let message = message.to_ascii_lowercase();
    if message.contains("denied") || message.contains("unauthorized") {
        "denied"
    } else if message.contains("manifest unknown") || message.contains("not found") {
        "unpublished"
    } else if [
        "unexpected eof",
        "connection reset",
        "timeout",
        "timed out",
        "short read",
    ]
    .iter()
    .any(|hint| message.contains(hint))
    {
        "interrupted"
    } else {
        "pull"
    }
}

impl Docker {
    #[cfg(unix)]
    pub(super) async fn connect() -> Result<Self> {
        let client = Client::builder()
            .unix_socket(crate::resources::DOCKER_SOCKET)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| "docker")?;
        Self::negotiate(client, "http://docker").await
    }

    #[cfg(not(unix))]
    pub(super) async fn connect() -> Result<Self> {
        Err("platform")
    }

    #[cfg(any(unix, test))]
    pub(super) async fn negotiate(client: Client, endpoint: &str) -> Result<Self> {
        let info = json_body(client.get(format!("{endpoint}/version"))).await?;
        let minor = info["ApiVersion"]
            .as_str()
            .and_then(|v| v.strip_prefix("1."))
            .and_then(|v| v.parse::<u16>().ok())
            .ok_or("docker")?;
        Ok(Self {
            client,
            base: format!("{endpoint}/v1.{minor}"),
        })
    }

    pub(super) async fn inspect(&self, name: &str) -> Result<Value> {
        let url = format!("{}/containers/{name}/json", self.base);
        let data = json_body(self.client.get(url)).await?;
        if !valid_id(data["Id"].as_str().unwrap_or_default()) || data["Name"] != format!("/{name}")
        {
            return Err("docker");
        }
        Ok(data)
    }

    async fn image_id(&self) -> Result<String> {
        let url = format!("{}/images/{IMAGE}:{TARGET}/json", self.base);
        let image = json_body(self.client.get(url)).await?;
        let labels = &image["Config"]["Labels"];
        let id = image["Id"].as_str().ok_or("image")?;
        if !id.strip_prefix("sha256:").is_some_and(valid_id)
            || labels["org.opencontainers.image.version"] != TARGET
            || !labels["org.opencontainers.image.source"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("https://github.com/Sheinices/CrabIndex"))
        {
            return Err("image");
        }
        Ok(id.to_owned())
    }

    pub(super) async fn prepare_image(&self) -> Result<String> {
        if let Ok(id) = self.image_id().await {
            return Ok(id);
        }
        for attempt in 1..=3 {
            match self.pull().await {
                Ok(()) => return self.image_id().await.map_err(|_| "image"),
                Err("interrupted") if attempt < 3 => {
                    stage("retrying");
                    tokio::time::sleep(Duration::from_secs(2 * attempt)).await;
                }
                Err("interrupted") => return Err("pull"),
                Err(code) => return Err(code),
            }
        }
        unreachable!("at most three image pulls")
    }

    async fn pull(&self) -> Result<()> {
        let request = self
            .client
            .post(format!("{}/images/create", self.base))
            .query(&[("fromImage", IMAGE), ("tag", TARGET)])
            .timeout(Duration::from_secs(180));
        let response = request.send().await.map_err(|_| "interrupted")?;
        let status = response.status();
        match status.as_u16() {
            401 | 403 => return Err("denied"),
            404 => return Err("unpublished"),
            429 => return Err("pull"),
            502..=504 => return Err("interrupted"),
            _ => {}
        }
        // Docker can report a failed pull in an HTTP 200 stream of JSON objects.
        let bytes = read(response, 8 * MAX_JSON)
            .await
            .map_err(|_| "interrupted")?;
        for entry in serde_json::Deserializer::from_slice(&bytes).into_iter::<Value>() {
            let item = entry.map_err(|e| if e.is_eof() { "interrupted" } else { "pull" })?;
            if !status.is_success()
                || item.get("error").is_some()
                || item.get("errorDetail").is_some()
            {
                let message = item["errorDetail"]["message"]
                    .as_str()
                    .or_else(|| item["error"].as_str())
                    .or_else(|| item["message"].as_str())
                    .unwrap_or_default();
                return Err(pull_failure(message));
            }
        }
        if !status.is_success() {
            return Err("pull");
        }
        Ok(())
    }

    pub(super) async fn create(&self, old: Option<&Container>, image_id: &str) -> Result<String> {
        // Reconstruct the installer profile. Never replay arbitrary HostConfig, commands,
        // binds, devices, capabilities or environment variables from an inspect response.
        let defaults = local_env();
        let (memory, cpus, env) = match old {
            Some(old) => (old.memory, old.cpus, &old.env),
            None => (256 * 1024 * 1024, 500_000_000, &defaults),
        };
        let options = json!({
            "Image": image_id,
            "User": "65532:65532",
            "Labels": { "crabindex.managed": "1", "crabindex.cffetch.version": TARGET },
            "Env": env,
            "HostConfig": {
                "NetworkMode": "host",
                "RestartPolicy": { "Name": "unless-stopped" },
                "Memory": memory,
                "NanoCpus": cpus,
                "CapDrop": ["ALL"],
                "SecurityOpt": ["no-new-privileges"]
            }
        });
        let url = format!("{}/containers/create", self.base);
        let result = json_body(self.client.post(url).json(&options))
            .await
            .map_err(|_| "create")?;
        result["Id"]
            .as_str()
            .filter(|id| valid_id(id))
            .map(str::to_owned)
            .ok_or("create")
    }

    pub(super) async fn rename(&self, id: &str, name: &str) -> Result<()> {
        let url = format!("{}/containers/{id}/rename", self.base);
        let result = send(self.client.post(url).query(&[("name", name)])).await;
        // The daemon may have completed the rename before we lost the reply.
        // Confirm by full ID before continuing. Never retry a rename by name.
        match result {
            Ok(_) => Ok(()),
            Err(error) => {
                if self.inspect(name).await.is_ok_and(|info| info["Id"] == id) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    pub(super) async fn stop(&self, id: &str) -> Result<()> {
        let url = format!("{}/containers/{id}/stop?t=10", self.base);
        send(self.client.post(url).timeout(Duration::from_secs(20))).await?;
        Ok(())
    }

    pub(super) async fn start(&self, id: &str) -> Result<()> {
        let url = format!("{}/containers/{id}/start", self.base);
        let response = self
            .client
            .post(url)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|_| "docker")?;
        match response.status() {
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED => Ok(()),
            _ => Err("docker"),
        }
    }

    pub(super) async fn remove(&self, id: &str, force: bool) -> Result<()> {
        let url = format!("{}/containers/{id}", self.base);
        let request = self.client.delete(url).query(&[("force", force)]);
        match send(request).await {
            Ok(_) | Err("missing") => Ok(()),
            Err(code) => Err(code),
        }
    }
}

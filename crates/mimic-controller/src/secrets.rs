//! The Secrets of the controller: the webhook certificates (spec §7.1), the TLS seed (§5) and the
//! mesh authority (§7.13). They hold private keys, and `kube` logs an answer that does not parse
//! (`Api::get`, `Api::replace`) and the answer of an error. This client logs nothing, and no error
//! holds a part of an answer.

use std::time::Duration;

use k8s_openapi::api::core::v1::Secret;
use kube::api::{GetParams, PostParams, Request};
use kube::client::Body;
use kube::{Client, Resource};

/// The longest time of one request to the API server.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The Secrets of one namespace.
pub(crate) struct Secrets {
    client: Client,
    namespace: String,
}

impl Secrets {
    pub fn new(client: Client, namespace: &str) -> Secrets {
        Secrets {
            client,
            namespace: namespace.to_string(),
        }
    }

    /// The Secret `name`, or `None` if it does not exist.
    pub async fn read(&self, name: &str) -> Result<Option<Secret>, String> {
        let request = self.request().get(name, &GetParams::default());
        match self.send("read", name, request).await? {
            (200, body) => serde_json::from_slice(&body)
                .map(Some)
                .map_err(|_| format!("read of the Secret {name}: the answer does not parse")),
            (404, _) => Ok(None),
            (status, _) => Err(format!("read of the Secret {name}: status {status}")),
        }
    }

    /// Replaces the Secret `name` with `secret`. `false`: another client won, the `resourceVersion`
    /// of `secret` is not the last one.
    pub async fn replace(&self, name: &str, secret: &Secret) -> Result<bool, String> {
        let body = serde_json::to_vec(secret)
            .map_err(|_| format!("write of the Secret {name}: it has no JSON form"))?;
        let request = self.request().replace(name, &PostParams::default(), body);
        match self.send("write", name, request).await? {
            (200, _) => Ok(true),
            (409, _) => Ok(false),
            (status, _) => Err(format!("write of the Secret {name}: status {status}")),
        }
    }

    fn request(&self) -> Request {
        Request::new(Secret::url_path(&(), Some(&self.namespace)))
    }

    /// The status and the body of the answer.
    async fn send(
        &self,
        action: &str,
        name: &str,
        request: Result<hyper::Request<Vec<u8>>, kube::core::request::Error>,
    ) -> Result<(u16, Vec<u8>), String> {
        let request =
            request.map_err(|_| format!("{action} of the Secret {name}: not a valid name"))?;
        let answer = async {
            let answer = self.client.send(request.map(Body::from)).await?;
            let status = answer.status().as_u16();
            let body = answer.into_body().collect_bytes().await?;
            Ok::<_, kube::Error>((status, body.to_vec()))
        };
        match tokio::time::timeout(REQUEST_TIMEOUT, answer).await {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(_)) => Err(format!("{action} of the Secret {name}: no valid answer")),
            Err(_) => Err(format!("{action} of the Secret {name}: no answer in 10 s")),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;

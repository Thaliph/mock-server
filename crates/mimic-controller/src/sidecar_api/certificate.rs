//! `POST /v1/mesh/certificate` (spec §7.13 "Route"): the certificate of the calling pod. The
//! claims of its token give the pod, and the pod cache gives the application. No field of the
//! request can change them.

use std::collections::BTreeSet;

use mimic_core::inject::excluded;
use mimic_core::mesh::certificate::{MAX_REQUEST, requested_key};
use mimic_core::mesh::identity::{Application, Identity as MeshIdentity, TrustDomain};

use super::*;
use crate::mesh::authority::{AuthoritySlot, SignError};
use crate::mesh::metrics::label;
use crate::mesh::{Hub, Pod};

pub(super) const ENDPOINT: &str = "/v1/mesh/certificate";

/// The controller holds no authority that signs.
const NOT_READY: Refusal = Refusal {
    retry: Some("30"),
    ..UNAVAILABLE
};

/// What the certificate route needs. Absent with `MIMIC_MESH=off`.
pub struct Certificates {
    pub hub: Arc<Hub>,
    pub authority: Arc<AuthoritySlot>,
    pub trust_domain: TrustDomain,
    /// The namespace of the controller, which the webhook excludes.
    pub controller_namespace: String,
    /// `MIMIC_GATEWAY_NAMESPACES`.
    pub gateway_namespaces: BTreeSet<String>,
    /// `mimic_mesh_certificates_total`.
    pub answers: Family<Labels, Counter>,
}

struct Certificate {
    leaf: String,
    roots: String,
}

impl Certificates {
    /// The identity of `pod`, a pod of the cache in `namespace`. `None`: it has no application.
    fn identity(&self, namespace: &str, pod: &Pod) -> Option<MeshIdentity> {
        let name = match &pod.application {
            // No policy checks the marks of these namespaces.
            Some(_) if excluded(namespace, &self.controller_namespace) => None,
            Some(name) => Some(name.as_str()),
            None if self.gateway_namespaces.contains(namespace) => pod.gateway_application(),
            None => None,
        }?;
        Some(MeshIdentity {
            trust_domain: self.trust_domain.clone(),
            application: Application::new(namespace, name)?,
        })
    }

    /// Counts an answer by the result of its log line.
    fn count(&self, result: &str) {
        let result = match result {
            "ok" | "forbidden" | "rate_limited" => result,
            "unauthenticated" => "unauthorized",
            "invalid" | "too_large" => "invalid",
            _ => "unavailable",
        };
        self.answers.get_or_create(&label("result", result)).inc();
    }
}

impl SidecarApi {
    pub(super) async fn certificate(
        &self,
        headers: &HeaderMap,
        peer: Option<std::net::IpAddr>,
        body: Body,
    ) -> Response {
        // Off: nothing is read or reviewed for the request.
        let Some(certificates) = &self.certificates else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let mut caller = Caller::default();
        let outcome = self
            .authorize_and_certify(certificates, headers, peer, body, &mut caller)
            .await;
        let result = outcome.as_ref().map_or_else(|r| r.result, |_| "ok");
        let reason = outcome.as_ref().err().and_then(|r| r.reason);
        certificates.count(result);
        self.record(ENDPOINT, &caller, result, reason);
        match outcome {
            Ok(Certificate { leaf, roots }) => {
                Json(json!({ "certificate": leaf, "roots": roots })).into_response()
            }
            Err(refusal) => refusal.into_response(),
        }
    }

    async fn authorize_and_certify(
        &self,
        certificates: &Certificates,
        headers: &HeaderMap,
        peer: Option<std::net::IpAddr>,
        body: Body,
        caller: &mut Caller,
    ) -> Result<Certificate, Refusal> {
        // The stub: the route does nothing.
        if peer.is_some() {
            return Err(FORBIDDEN);
        }
        self.admit(peer)?;
        let Identity {
            namespace,
            pod: Some(name),
            pod_uid: Some(uid),
            ..
        } = self.authenticate(headers, peer, caller).await?
        else {
            return Err(FORBIDDEN);
        };
        let body = read_body(body, MAX_REQUEST).await?;
        let public_key = requested_key(&body).map_err(invalid)?;

        // The name alone is not sufficient: a new pod can have the name of a deleted pod.
        let Some(pod) = certificates.hub.pod(&namespace, &name, &uid) else {
            caller.error = Some("the pod is not in the pod cache".to_string());
            return Err(UNAVAILABLE);
        };
        let identity = certificates.identity(&namespace, &pod).ok_or(FORBIDDEN)?;
        caller.application = Some(identity.application.name().to_string());
        let Some(authority) = certificates.authority.get() else {
            caller.error = Some("the mesh authority is not ready".to_string());
            return Err(NOT_READY);
        };
        // ECDSA is CPU work: not on the threads that serve the webhook.
        let signed = tokio::task::spawn_blocking(move || {
            let leaf = authority.sign(&public_key, &identity, SystemTime::now())?;
            Ok(Certificate {
                leaf: leaf.pem(),
                roots: authority.roots().to_string(),
            })
        });
        match signed.await {
            Ok(Ok(certificate)) => Ok(certificate),
            Ok(Err(SignError::Key)) => Err(invalid("public_key")),
            Ok(Err(SignError::Authority(error))) => {
                caller.error = Some(error.to_string());
                Err(NOT_READY)
            }
            // Never the panic payload.
            Err(_) => {
                caller.error = Some("the signing task stopped".to_string());
                Err(UNAVAILABLE)
            }
        }
    }
}

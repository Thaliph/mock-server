//! `POST /v1/mesh/certificate` (spec §7.13 "Route"): the certificate of the calling pod. The
//! claims of its token give the pod, and the pod cache gives the application. No field of the
//! request can change them.

use std::collections::BTreeSet;

use mimic_core::mesh::certificate::{Answer, MAX_REQUEST, requested_key};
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

/// The pod has no identity. It gets its mark only at its creation, so an earlier try is of no use.
const NO_IDENTITY: Refusal = Refusal {
    retry: Some("300"),
    ..FORBIDDEN
};

/// What the certificate route needs. Absent with `MIMIC_MESH=off`.
pub struct Certificates {
    pub hub: Arc<Hub>,
    pub authority: Arc<AuthoritySlot>,
    pub trust_domain: TrustDomain,
    pub controller_namespace: String,
    /// `MIMIC_GATEWAY_NAMESPACES`.
    pub gateway_namespaces: BTreeSet<String>,
    pub metrics: CertificateMetrics,
}

/// `mimic_mesh_certificates_total{result}`: the answers of the certificate routes.
#[derive(Clone)]
pub struct CertificateMetrics(Family<Labels, Counter>);

impl CertificateMetrics {
    /// The values of `result`.
    const RESULTS: [&str; 6] = [
        "ok",
        "invalid",
        "unauthorized",
        "forbidden",
        "unavailable",
        "rate_limited",
    ];

    pub fn register(registry: &mut Registry) -> CertificateMetrics {
        let answers = Family::default();
        // Each series exists from the start, so a rate has a first value.
        for result in CertificateMetrics::RESULTS {
            let _ = answers.get_or_create(&label("result", result));
        }
        registry.register(
            "mesh_certificates",
            "Answers of the certificate routes of the mesh, by result",
            answers.clone(),
        );
        CertificateMetrics(answers)
    }

    /// Counts a certificate (`None`) or a refusal.
    fn count(&self, refused: Option<Refused>) {
        let result = match refused {
            None => "ok",
            Some(Refused::Invalid | Refused::TooLarge) => "invalid",
            Some(Refused::Unauthenticated) => "unauthorized",
            Some(Refused::Forbidden) => "forbidden",
            Some(Refused::RateLimited) => "rate_limited",
            Some(Refused::Unavailable) => "unavailable",
            // No certificate route gives these results. A new one must have its place here.
            Some(
                Refused::NotFound
                | Refused::PushLimit
                | Refused::DeploymentLimit
                | Refused::EgressLimit
                | Refused::WatchLimit
                | Refused::Error,
            ) => "unavailable",
        };
        self.0.get_or_create(&label("result", result)).inc();
    }
}

impl Certificates {
    /// The identity of `pod`, a pod of the cache in `namespace`. `None`: it has no application.
    fn identity(&self, namespace: &str, pod: &Pod) -> Option<MeshIdentity> {
        let name = match &pod.application {
            Some(name) => Some(name.as_str()),
            None if self.gateway_namespaces.contains(namespace)
                && !mimic_core::inject::excluded(namespace, &self.controller_namespace) =>
            {
                pod.gateway_application()
            }
            None => None,
        }?;
        Some(MeshIdentity {
            trust_domain: self.trust_domain.clone(),
            application: Application::new(namespace, name)?,
        })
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
        let refused = outcome.as_ref().err().map(|r| r.result);
        let reason = outcome.as_ref().err().and_then(|r| r.reason);
        certificates.metrics.count(refused);
        self.record(
            ENDPOINT,
            &caller,
            refused.map_or("ok", Refused::label),
            reason,
        );
        match outcome {
            Ok(answer) => Json(answer).into_response(),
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
    ) -> Result<Answer, Refusal> {
        self.admit(peer)?;
        let Identity {
            namespace,
            pod: Some(name),
            pod_uid: Some(uid),
            ..
        } = self.authenticate(headers, peer, caller).await?
        else {
            return Err(NO_IDENTITY);
        };
        let body = read_body(body, MAX_REQUEST).await?;
        let public_key = requested_key(&body).map_err(invalid)?;

        // The name alone is not sufficient: a new pod can have the name of a deleted pod.
        let Some(pod) = certificates.hub.pod(&namespace, &name, &uid) else {
            caller.error = Some("the pod is not in the pod cache".to_string());
            return Err(UNAVAILABLE);
        };
        let identity = certificates.identity(&namespace, &pod).ok_or(NO_IDENTITY)?;
        caller.application = Some(identity.application.name().to_string());
        let Some(authority) = certificates.authority.get() else {
            caller.error = Some("the mesh authority is not ready".to_string());
            return Err(NOT_READY);
        };
        // ECDSA is CPU work: not on the threads that serve the webhook.
        let signed = tokio::task::spawn_blocking(move || {
            let leaf = authority.sign(&public_key, &identity, SystemTime::now())?;
            Ok(Answer {
                certificate: leaf.pem(),
                roots: authority.roots().to_string(),
            })
        });
        match signed.await {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(SignError::Key)) => Err(invalid("public_key")),
            Ok(Err(SignError::Authority(error))) => {
                caller.error = Some(error.to_string());
                Err(NOT_READY)
            }
            Err(error) => Err(stopped(caller, "signing", &error)),
        }
    }
}

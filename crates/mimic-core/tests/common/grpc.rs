//! Shared gRPC recording helpers for `grp_record`, `grp_stream` and `grp_names` (#461, #462, #464).

use mimic_core::discovery::observed::Observation;
use mimic_core::discovery::redact::Redactor;
use mimic_core::discovery::report::{Direction, Exchange, Limits, Report, Via};
use mimic_core::discovery::scope::ScopeKey;
use mimic_core::grpc::frame::encode_frame;
use mimic_core::grpc::record::Mark;
use mimic_core::grpc::schema::Schema;
use mimic_core::grpc::wire::Message;

pub fn limits() -> Limits {
    Limits {
        max_literals: 8,
        max_endpoints: 64,
        max_authorities: 16,
        sample_budget: 1 << 20,
    }
}

pub fn frame(m: &Message) -> Vec<u8> {
    encode_frame(false, &m.encode().expect("encodes")).expect("frames")
}

#[allow(clippy::too_many_arguments)]
pub fn record(
    report: &mut Report,
    direction: Direction,
    path: &str,
    request: &[u8],
    response: &[u8],
    req_headers: &[(&str, &str)],
    resp_headers: &[(&str, &str)],
    trailers: &[(&str, &str)],
    marks: &[Mark],
    redactor: &Redactor,
    grpc_schema: Option<&Schema>,
) {
    let exchange = Exchange {
        direction,
        port: 50051,
        method: "POST",
        path,
        status: 200,
        head_ms: 2,
        host: None,
        grpc: true,
        grpc_schema,
        observation: Observation {
            query: "",
            req_headers,
            req_body: Some(request),
            resp_headers,
            resp_body: Some(response),
            resp_trailers: trailers,
            resp_marks: marks,
        },
    };
    let via = Via {
        tls: false,
        sni: None,
        dst: None,
    };
    let scope = match direction {
        Direction::Inbound => ScopeKey::Port(50051),
        Direction::Outbound => ScopeKey::Authority("users.example:80".into()),
    };
    report.record_at(scope, &via, &limits(), redactor, &exchange);
}

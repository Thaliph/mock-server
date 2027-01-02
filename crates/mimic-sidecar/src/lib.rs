//! `mimic-sidecar` internals, split from the binary so that tests can drive them in process.

pub mod access;
pub mod connection;
pub mod discovery;
pub mod egress;
pub mod exchange;
mod files;
pub mod gateway;
pub mod h2;
pub mod hardening;
pub mod http1;
pub mod limits;
pub mod listen_fds;
pub mod listener;
pub mod load;
pub mod mesh;
pub mod missing;
pub mod mock;
pub mod mode;
pub mod opaque;
pub mod probes;
pub mod red;
pub mod refuse;
pub mod tcp_log;
pub mod tls;
pub mod transport;

//! The check of the certificates and the handshakes of the mesh connections (spec §7.13):
//! MTL-20, the seeds of the fuzz target of MTL-21, and the table of MTL-10 on the function that
//! checks the answer of the controller. The handshakes run in memory, with a fixed clock.

mod answer;
mod handshake;
mod peer;
mod pki;
mod seeds;

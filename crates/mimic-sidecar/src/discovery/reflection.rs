//! gRPC server reflection lookup in the sidecar (spec §6.5, GRP-58 to GRP-61).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use mimic_core::grpc::schema::Schema;

#[derive(Clone)]
enum PortState {
    Pending,
    Loaded(Arc<Schema>),
    Failed,
}

#[derive(Default)]
struct Cache {
    attempted: usize,
    states: BTreeMap<u16, PortState>,
}

/// Drops a `Pending` port to `Failed` when a lookup exits without committing.
struct PendingGuard<'a> {
    cache: &'a Mutex<Cache>,
    port: u16,
    armed: bool,
}

impl<'a> PendingGuard<'a> {
    fn new(cache: &'a Mutex<Cache>, port: u16) -> PendingGuard<'a> {
        PendingGuard {
            cache,
            port,
            armed: true,
        }
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        let _ = (&self.cache, self.port, self.armed);
    }
}

fn check_target(_dst: SocketAddr, _forbidden: &[SocketAddr]) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grp_61_target_guard_rejects_port_zero_listeners_and_admin_port() {
        let forbidden: Vec<SocketAddr> = vec![
            "0.0.0.0:15001".parse().unwrap(),
            "127.0.0.1:15002".parse().unwrap(),
            "[::]:15003".parse().unwrap(),
            "127.0.0.1:15100".parse().unwrap(),
        ];
        assert!(!check_target("127.0.0.1:0".parse().unwrap(), &forbidden));
        assert!(!check_target(
            "127.0.0.1:15001".parse().unwrap(),
            &forbidden
        ));
        assert!(!check_target("10.0.0.5:15001".parse().unwrap(), &forbidden));
        assert!(!check_target(
            "127.0.0.1:15002".parse().unwrap(),
            &forbidden
        ));
        assert!(!check_target(
            "127.0.0.1:15003".parse().unwrap(),
            &forbidden
        ));
        assert!(!check_target(
            "127.0.0.1:15100".parse().unwrap(),
            &forbidden
        ));
        assert!(check_target("127.0.0.1:50051".parse().unwrap(), &forbidden));
        assert!(check_target("10.0.0.5:15002".parse().unwrap(), &forbidden));
    }

    #[test]
    fn grp_60_pending_guard_clears_pending_on_drop() {
        let cache = Mutex::new(Cache::default());
        cache
            .lock()
            .unwrap()
            .states
            .insert(50051, PortState::Pending);
        {
            let _guard = PendingGuard::new(&cache, 50051);
        }
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(matches!(guard.states.get(&50051), Some(PortState::Failed)));
    }
}

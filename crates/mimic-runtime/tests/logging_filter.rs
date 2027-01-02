//! FND-04 (log part): the lines of the Kubernetes client that no filter shows. Not in `logging.rs`:
//! the drop counter of that test belongs to the first logger of the process.

use std::sync::{Arc, Mutex};

use mimic_runtime::logging;

#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Written {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn fnd_04_no_filter_shows_the_warnings_of_the_kubernetes_client() {
    for (filter, shown) in [
        ("info", vec!["ours", "failed"]),
        ("trace", vec!["ours", "other", "failed"]),
        ("info,kube_client::client=trace", vec!["ours", "failed"]),
        ("info,[{message}]=trace", vec!["ours", "other", "failed"]),
        ("off", vec![]),
    ] {
        let writer = Written::default();
        let (dispatch, mut handle) = logging::build(filter, writer.clone());
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::warn!("ours");
            tracing::debug!(target: "kube_runtime::watcher", "other");
            tracing::warn!(target: "kube_client::client", "body");
            tracing::debug!(target: "kube_client::client", "status");
            tracing::trace!(target: "kube_client::client::builder", "request");
            tracing::error!(target: "kube_client::client::builder", "failed");
        });
        drop(dispatch);
        handle.finish();
        let text = String::from_utf8(writer.0.lock().unwrap().clone()).unwrap();
        let messages: Vec<String> = text
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .map(|v| v["message"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(messages, shown, "MIMIC_LOG={filter}");
    }
}

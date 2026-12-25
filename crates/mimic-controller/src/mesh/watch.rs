//! The reflectors of the mesh (design §4.1): one watch per kind, on every replica, each event
//! converted at once into the input structs of the hub, so that only the fields the view uses
//! are kept in memory.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::{Stream, StreamExt};
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{Pod, Service};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::ResourceExt;
use kube::api::{Api, ApiResource, DynamicObject, GroupVersionKind, ListParams};
use kube::core::PartialObjectMeta;
use kube::runtime::WatchStreamExt;
use kube::runtime::watcher::{self, Event as Watched};
use mimic_core::mesh::input::GATEWAY_GROUP;

use super::convert::{self, Key};
use super::hub::{Event, Hub};
use super::pods;

/// How long to wait before a watch that ended is started again, and between two looks for the
/// `ReferenceGrant` CRD.
pub(crate) const RETRY: Duration = Duration::from_secs(10);

fn key_of<K: kube::Resource>(object: &K) -> Option<Key> {
    Some((object.namespace()?, object.name_any()))
}

/// Feeds the hub from a watch until it ends or the resource is gone (404). `convert` is `None`
/// for an object that is not (or no longer) one of ours: it is removed. `crd` is the API of a
/// kind served by a CRD: a watch on a deleted CRD fails with an error that is not a 404 (the
/// API server's 404 body is plain text, read as a broken event stream), so after any watch
/// error the resource is looked up and a 404 ends the watch. `failed` logs the other errors. A
/// refused list of a built-in kind ends the watch too: `kube` starts its backoff again at each new
/// list, so it would ask, and log, each second for as long as the ClusterRole has no rule.
pub(crate) async fn forward<K, T, S>(
    events: S,
    convert: impl Fn(&K) -> Option<(Key, T)>,
    feed: impl Fn(Event<T>),
    crd: Option<&Api<DynamicObject>>,
    failed: fn(&watcher::Error),
) where
    K: kube::Resource,
    S: Stream<Item = Result<Watched<K>, watcher::Error>>,
{
    let mut events = std::pin::pin!(events);
    while let Some(event) = events.next().await {
        match event {
            Ok(Watched::Init) => feed(Event::Init),
            Ok(Watched::InitApply(object)) => {
                if let Some((key, value)) = convert(&object) {
                    feed(Event::InitApply(key, value));
                }
            }
            Ok(Watched::InitDone) => feed(Event::InitDone),
            Ok(Watched::Apply(object)) => match convert(&object) {
                Some((key, value)) => feed(Event::Apply(key, value)),
                None => {
                    if let Some(key) = key_of(&object) {
                        feed(Event::Delete(key));
                    }
                }
            },
            Ok(Watched::Delete(object)) => {
                if let Some(key) = key_of(&object) {
                    feed(Event::Delete(key));
                }
            }
            Err(error) => {
                if gone(&error) {
                    return;
                }
                if let Some(api) = crd
                    && crd_missing(api).await
                {
                    return;
                }
                failed(&error);
                if crd.is_none() && refused(&error) {
                    return;
                }
            }
        }
    }
}

/// The log line of a failed mesh watch.
fn mesh_error(error: &watcher::Error) {
    tracing::warn!(error = %error, "mesh watch error");
}

/// A Gateway API resource (`gateway.networking.k8s.io`).
pub(crate) fn gateway_api(version: &str, kind: &str) -> ApiResource {
    ApiResource::from_gvk(&GroupVersionKind::gvk(GATEWAY_GROUP, version, kind))
}

/// Watches the resource of `api` for as long as its CRD is installed: a `list` with `limit=1`
/// every `look`; served, `present(true)`, the `watch`, then `present(false)` once it ends (a
/// deleted CRD); a 404, `present(false)`; any other error goes to `failed`.
pub(crate) async fn while_crd<F: Future<Output = ()>>(
    api: Api<DynamicObject>,
    look: Duration,
    present: impl Fn(bool),
    watch: impl Fn(Api<DynamicObject>) -> F,
    failed: impl Fn(&kube::Error),
) {
    loop {
        match api.list(&ListParams::default().limit(1)).await {
            Ok(_) => {
                present(true);
                watch(api.clone()).await;
                present(false);
            }
            Err(kube::Error::Api(status)) if status.code == 404 => present(false),
            Err(error) => failed(&error),
        }
        tokio::time::sleep(look).await;
    }
}

/// The API server says the resource does not exist (a CRD that is not installed).
pub(crate) fn gone(error: &watcher::Error) -> bool {
    matches!(
        error,
        watcher::Error::InitialListFailed(kube::Error::Api(status))
            | watcher::Error::WatchStartFailed(kube::Error::Api(status))
            | watcher::Error::WatchFailed(kube::Error::Api(status))
            if status.code == 404
    )
}

/// RBAC refuses the list.
fn refused(error: &watcher::Error) -> bool {
    matches!(
        error,
        watcher::Error::InitialListFailed(kube::Error::Api(status)) if status.code == 403
    )
}

/// The CRD of `api` is not installed: a list of it answers 404.
pub(crate) async fn crd_missing(api: &Api<DynamicObject>) -> bool {
    matches!(
        api.list(&ListParams::default().limit(1)).await,
        Err(kube::Error::Api(status)) if status.code == 404
    )
}

async fn services(client: kube::Client, hub: Arc<Hub>) {
    loop {
        let api = Api::<Service>::all(client.clone());
        let events = watcher::watcher(api, watcher::Config::default()).default_backoff();
        forward(
            events,
            convert::service,
            |e| hub.feed_services(e),
            None,
            mesh_error,
        )
        .await;
        tokio::time::sleep(RETRY).await;
    }
}

async fn slices(client: kube::Client, hub: Arc<Hub>) {
    loop {
        let api = Api::<EndpointSlice>::all(client.clone());
        let events = watcher::watcher(api, watcher::Config::default()).default_backoff();
        forward(
            events,
            convert::slice,
            |e| hub.feed_slices(e),
            None,
            mesh_error,
        )
        .await;
        tokio::time::sleep(RETRY).await;
    }
}

async fn deployments(client: kube::Client, hub: Arc<Hub>) {
    loop {
        // Metadata only: the view needs to know that a Deployment exists, nothing of its spec.
        let api = Api::<PartialObjectMeta<Deployment>>::all(client.clone());
        let events = watcher::watcher(api, watcher::Config::default()).default_backoff();
        forward(
            events,
            |o| key_of(o).map(|key| (key, ())),
            |e| hub.feed_deployments(e),
            None,
            mesh_error,
        )
        .await;
        tokio::time::sleep(RETRY).await;
    }
}

/// The pods that did not end, metadata only (spec §7.13 "Pod cache").
pub(super) async fn pods(client: kube::Client, hub: Arc<Hub>) {
    loop {
        let api = Api::<PartialObjectMeta<Pod>>::all(client.clone());
        let config = watcher::Config::default().fields(pods::RUNNING);
        let events = watcher::watcher(api, config).default_backoff();
        forward(
            events,
            |o| pods::convert(&o.metadata),
            |e| hub.feed_pods(e),
            None,
            mesh_error,
        )
        .await;
        tokio::time::sleep(RETRY).await;
    }
}

async fn configs(client: kube::Client, hub: Arc<Hub>) {
    let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
        "mimic.platform.io",
        "v1alpha1",
        "MimicConfig",
    ));
    loop {
        let api = Api::<DynamicObject>::all_with(client.clone(), &resource);
        let events = watcher::watcher(api, watcher::Config::default()).default_backoff();
        forward(
            events,
            convert::config,
            |e| hub.feed_configs(e),
            None,
            mesh_error,
        )
        .await;
        tokio::time::sleep(RETRY).await;
    }
}

/// `ReferenceGrant`s, when the Gateway API CRD exists: it may be installed after the controller
/// started (and removed), so it is looked for again every [`RETRY`].
async fn grants(client: kube::Client, hub: Arc<Hub>) {
    let api = Api::<DynamicObject>::all_with(client, &gateway_api("v1beta1", "ReferenceGrant"));
    let hub = &*hub;
    while_crd(
        api,
        RETRY,
        // Absent, or gone while watched: nobody consents until it is back. A list says present.
        |present| {
            if !present {
                hub.grants_absent();
            }
        },
        |api| async move {
            let events =
                watcher::watcher(api.clone(), watcher::Config::default()).default_backoff();
            forward(
                events,
                convert::grant,
                |e| hub.feed_grants(e),
                Some(&api),
                mesh_error,
            )
            .await;
        },
        |error| tracing::warn!(error = %error, "ReferenceGrant CRD lookup failed"),
    )
    .await;
}

/// How long to wait between two looks for the `HTTPRoute` CRD.
pub(crate) const CRD_LOOK: Duration = Duration::from_secs(30);

/// `HTTPRoute`s, when the Gateway API CRD exists: it may be installed after the controller
/// started (and removed), so it is looked for again every [`CRD_LOOK`] (RTE-18). The hub logs
/// the changes of presence.
pub(super) async fn routes(client: kube::Client, hub: Arc<Hub>) {
    let api = Api::<DynamicObject>::all_with(client, &gateway_api("v1", "HTTPRoute"));
    let hub = &*hub;
    while_crd(
        api,
        CRD_LOOK,
        // The first route event says present.
        |present| {
            if !present {
                hub.routes_absent();
            }
        },
        |api| async move {
            let events =
                watcher::watcher(api.clone(), watcher::Config::default()).default_backoff();
            forward(
                events,
                convert::route_and_status,
                |e| {
                    let (route, status) = e.split();
                    hub.feed_routes(route);
                    hub.feed_route_status(status);
                },
                Some(&api),
                mesh_error,
            )
            .await;
        },
        |error| tracing::warn!(error = %error, "HTTPRoute CRD lookup failed"),
    )
    .await;
}

/// Wakes the hub when the `MimicWorkload`s change what a sidecar's mode is.
async fn modes(mut changes: tokio::sync::watch::Receiver<u64>, hub: Arc<Hub>) {
    while changes.changed().await.is_ok() {
        hub.dirty();
    }
}

/// Starts the reflectors, the debouncer and the status writers.
pub fn spawn(
    client: kube::Client,
    hub: Arc<Hub>,
    mode_changes: tokio::sync::watch::Receiver<u64>,
    sink: Arc<dyn super::status::StatusSink>,
    route_sink: Arc<dyn super::status::RouteSink>,
) {
    tokio::spawn(services(client.clone(), hub.clone()));
    tokio::spawn(slices(client.clone(), hub.clone()));
    tokio::spawn(deployments(client.clone(), hub.clone()));
    tokio::spawn(pods(client.clone(), hub.clone()));
    tokio::spawn(configs(client.clone(), hub.clone()));
    tokio::spawn(grants(client.clone(), hub.clone()));
    tokio::spawn(routes(client, hub.clone()));
    tokio::spawn(modes(mode_changes, hub.clone()));
    tokio::spawn(hub.clone().run());
    tokio::spawn(super::status::run(hub.clone(), sink));
    tokio::spawn(super::status::run_routes(hub, route_sink));
}

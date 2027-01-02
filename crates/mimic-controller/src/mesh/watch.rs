//! The reflectors of the mesh (design §4.1): one watch per kind, on every replica, each event
//! converted at once into the input structs of the hub, so that only the fields the view uses
//! are kept in memory.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::{Stream, StreamExt};
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::Pod;
use kube::ResourceExt;
use kube::api::{Api, ApiResource, DynamicObject, GroupVersionKind, ListParams};
use kube::core::PartialObjectMeta;
use kube::runtime::watcher::{self, Config, Event as Watched};
use mimic_core::mesh::input::GATEWAY_GROUP;
use serde::de::DeserializeOwned;

use super::convert::{self, Key};
use super::hub::{Event, Hub};
use super::pods;
use crate::lenient::{self, Lenient};

/// How long to wait before a watch that ended is started again, and between two looks for the
/// `ReferenceGrant` CRD.
pub(crate) const RETRY: Duration = Duration::from_secs(10);

/// The key of an object that ends. An object of the cluster, as a `GatewayClass`, has the empty
/// namespace.
fn key_of<K: kube::Resource>(object: &K) -> Key {
    (object.namespace().unwrap_or_default(), object.name_any())
}

/// Feeds the hub from a watch until it ends or the resource is gone (404). `convert` is `None`
/// for an object that is not (or no longer) one of ours: it is removed. `crd` is the API of a
/// kind served by a CRD: a watch on a deleted CRD fails with an error that is not a 404 (the
/// API server's 404 body is plain text, read as a broken event stream), so after any watch
/// error the resource is looked up and a 404 ends the watch. `failed` logs the other errors.
///
/// A watch with no CRD look ends also when RBAC refuses the list: [`keep`] then waits. `kube`
/// starts its backoff again at each new list, so it would ask, and log, each second for as long
/// as the ClusterRole has no rule. Only a 403 waits, because it is not transient. A watch with a
/// CRD look keeps the backoff of `kube`: its end says that the CRD is absent.
pub(crate) async fn forward<K, T, S>(
    events: S,
    convert: impl Fn(&K) -> Option<(Key, T)>,
    feed: impl Fn(Event<T>),
    crd: Option<&Api<Lenient<DynamicObject>>>,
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
                None => feed(Event::Delete(key_of(&object))),
            },
            Ok(Watched::Delete(object)) => feed(Event::Delete(key_of(&object))),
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

/// Keeps a watch of a kind that needs no CRD look, for ever: it starts again [`RETRY`] after its
/// end.
pub(crate) async fn keep<K, T>(
    client: kube::Client,
    kind: K::DynamicType,
    config: Config,
    convert: impl Fn(&K) -> Option<(Key, T)>,
    feed: impl Fn(Event<T>),
    failed: fn(&watcher::Error),
) where
    K: kube::Resource + Clone + DeserializeOwned + std::fmt::Debug + Send + 'static,
{
    loop {
        let events = lenient::watch::<K>(client.clone(), &kind, config.clone());
        forward(events, &convert, &feed, None, failed).await;
        tokio::time::sleep(RETRY).await;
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
    api: Api<Lenient<DynamicObject>>,
    look: Duration,
    present: impl Fn(bool),
    watch: impl Fn(Api<Lenient<DynamicObject>>) -> F,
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
pub(crate) async fn crd_missing(api: &Api<Lenient<DynamicObject>>) -> bool {
    matches!(
        api.list(&ListParams::default().limit(1)).await,
        Err(kube::Error::Api(status)) if status.code == 404
    )
}

async fn services(client: kube::Client, hub: Arc<Hub>) {
    let feed = |e| hub.feed_services(e);
    let config = Config::default();
    keep(client, (), config, convert::service, feed, mesh_error).await;
}

async fn slices(client: kube::Client, hub: Arc<Hub>) {
    let feed = |e| hub.feed_slices(e);
    let config = Config::default();
    keep(client, (), config, convert::slice, feed, mesh_error).await;
}

async fn deployments(client: kube::Client, hub: Arc<Hub>) {
    // Metadata only: the view needs to know that a Deployment exists, nothing of its spec.
    let convert = |o: &PartialObjectMeta<Deployment>| Some((key_of(o), ()));
    let feed = |e| hub.feed_deployments(e);
    keep(client, (), Config::default(), convert, feed, mesh_error).await;
}

/// The pods that did not end, metadata only (spec §7.13 "Pod cache").
pub(super) async fn pods(client: kube::Client, hub: Arc<Hub>, controller_namespace: String) {
    let config = Config::default()
        .fields(pods::RUNNING)
        .page_size(pods::PAGE);
    let convert = |o: &PartialObjectMeta<Pod>| pods::convert(&o.metadata, &controller_namespace);
    let feed = |e| hub.feed_pods(e);
    keep(client, (), config, convert, feed, mesh_error).await;
}

async fn configs(client: kube::Client, hub: Arc<Hub>) {
    let kind = GroupVersionKind::gvk("mimic.platform.io", "v1alpha1", "MimicConfig");
    let kind = ApiResource::from_gvk(&kind);
    let feed = |e: Event<_>| {
        let (config, status) = e.split();
        hub.feed_configs(config);
        hub.feed_config_status(status);
    };
    let config = Config::default();
    keep(
        client,
        kind,
        config,
        convert::config_and_status,
        feed,
        mesh_error,
    )
    .await;
}

/// `ReferenceGrant`s, when the Gateway API CRD exists: it may be installed after the controller
/// started (and removed), so it is looked for again every [`RETRY`].
async fn grants(client: kube::Client, hub: Arc<Hub>) {
    let kind = &gateway_api("v1beta1", "ReferenceGrant");
    let api = Api::all_with(client.clone(), kind);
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
        |api| {
            let events = lenient::watch(client.clone(), kind, Config::default());
            async move {
                forward(
                    events,
                    convert::grant,
                    |e| hub.feed_grants(e),
                    Some(&api),
                    mesh_error,
                )
                .await;
            }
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
    let kind = &gateway_api("v1", "HTTPRoute");
    let api = Api::all_with(client.clone(), kind);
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
        |api| {
            let events = lenient::watch(client.clone(), kind, Config::default());
            async move {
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
            }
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
    controller_namespace: String,
    mode_changes: tokio::sync::watch::Receiver<u64>,
    sink: Arc<dyn super::status::StatusSink>,
    route_sink: Arc<dyn super::status::RouteSink>,
) {
    tokio::spawn(services(client.clone(), hub.clone()));
    tokio::spawn(slices(client.clone(), hub.clone()));
    tokio::spawn(deployments(client.clone(), hub.clone()));
    tokio::spawn(pods(client.clone(), hub.clone(), controller_namespace));
    tokio::spawn(configs(client.clone(), hub.clone()));
    tokio::spawn(grants(client.clone(), hub.clone()));
    tokio::spawn(routes(client, hub.clone()));
    tokio::spawn(modes(mode_changes, hub.clone()));
    tokio::spawn(hub.clone().run());
    tokio::spawn(super::status::run(hub.clone(), sink));
    tokio::spawn(super::status::run_routes(hub, route_sink));
}

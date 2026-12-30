//! MSH-18: the mesh variables of the controller (spec §10.2).

use std::time::Duration;

use mimic_core::mesh::view::Limits;
use mimic_runtime::config::Env;

use super::MeshConfig;

fn parse(pairs: &[(&str, &str)]) -> Result<MeshConfig, String> {
    let env = Env::from_pairs(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    MeshConfig::from_env(&env).map_err(|e| e.to_string())
}

#[test]
fn msh_18_unset_variables_give_the_defaults() {
    let c = parse(&[]).expect("defaults");
    assert!(c.enabled);
    assert_eq!(c.cluster, "local");
    assert_eq!(c.watch_timeout, Duration::from_secs(30));
    assert_eq!(c.debounce, Duration::from_millis(100));
    assert_eq!(c.cache_bytes, 64 << 20);
    assert_eq!(c.max_watches, 10_000);
    assert_eq!(c.limits, Limits::default());
}

#[test]
fn msh_18_valid_values_are_read() {
    let c = parse(&[
        ("MIMIC_MESH", "off"),
        ("MIMIC_CLUSTER_NAME", "prod-eu1"),
        ("MIMIC_MESH_WATCH_TIMEOUT", "400ms"),
        ("MIMIC_MESH_DEBOUNCE", "50ms"),
        ("MIMIC_MESH_VIEW_CACHE_BYTES", "8Mi"),
        ("MIMIC_SIDECAR_API_MAX_WATCHES", "2"),
        ("MIMIC_MESH_MAX_SERVICES", "7"),
        ("MIMIC_MESH_MAX_ENDPOINTS", "9"),
        ("MIMIC_MESH_MAX_VIEW_BYTES", "64Ki"),
    ])
    .expect("valid");
    assert!(!c.enabled);
    assert_eq!(c.cluster, "prod-eu1");
    assert_eq!(c.watch_timeout, Duration::from_millis(400));
    assert_eq!(c.debounce, Duration::from_millis(50));
    assert_eq!(c.cache_bytes, 8 << 20);
    assert_eq!(c.max_watches, 2);
    assert_eq!(
        c.limits,
        Limits {
            max_services: 7,
            max_endpoints: 9,
            max_view_bytes: 64 << 10
        }
    );
}

#[test]
fn msh_18_an_invalid_value_is_refused_naming_the_variable() {
    let long = "a".repeat(64);
    let refused: &[(&str, &str)] = &[
        ("MIMIC_MESH", "maybe"),
        ("MIMIC_MESH", "ON"),
        ("MIMIC_CLUSTER_NAME", &long),
        ("MIMIC_CLUSTER_NAME", "Prod"),
        ("MIMIC_CLUSTER_NAME", "a_b"),
        ("MIMIC_CLUSTER_NAME", "-a"),
        ("MIMIC_CLUSTER_NAME", "a-"),
        ("MIMIC_MESH_WATCH_TIMEOUT", "50ms"),
        ("MIMIC_MESH_WATCH_TIMEOUT", "11m"),
        ("MIMIC_MESH_WATCH_TIMEOUT", "abc"),
        ("MIMIC_MESH_DEBOUNCE", "5ms"),
        ("MIMIC_MESH_DEBOUNCE", "2s"),
        ("MIMIC_MESH_VIEW_CACHE_BYTES", "1Mi"),
        ("MIMIC_MESH_VIEW_CACHE_BYTES", "5Gi"),
        ("MIMIC_SIDECAR_API_MAX_WATCHES", "0"),
        ("MIMIC_SIDECAR_API_MAX_WATCHES", "1000001"),
        ("MIMIC_MESH_MAX_SERVICES", "0"),
        ("MIMIC_MESH_MAX_SERVICES", "100001"),
        ("MIMIC_MESH_MAX_ENDPOINTS", "0"),
        ("MIMIC_MESH_MAX_VIEW_BYTES", "1Ki"),
        ("MIMIC_MESH_MAX_VIEW_BYTES", "512Mi"),
    ];
    for (var, value) in refused {
        let error = parse(&[(var, value)]).expect_err(&format!("{var}={value} was accepted"));
        assert!(error.contains(var), "{var}={value}: {error}");
    }
}

#[test]
fn msh_18_the_view_cache_holds_a_view_of_the_largest_size_with_its_gzip_copy() {
    const CACHE: &str = "MIMIC_MESH_VIEW_CACHE_BYTES";
    const VIEW: &str = "MIMIC_MESH_MAX_VIEW_BYTES";
    // Never below two views of 4 MiB, the default limit, also when the views are smaller.
    let refused: [&[(&str, &str)]; 4] = [
        &[(CACHE, "8191Ki")],
        &[(CACHE, "8191Ki"), (VIEW, "64Ki")],
        &[(CACHE, "16383Ki"), (VIEW, "8Mi")],
        &[(CACHE, "64Mi"), (VIEW, "33Mi")],
    ];
    for env in refused {
        let error = parse(env).expect_err(&format!("{env:?} was accepted"));
        assert!(error.contains(CACHE), "{env:?}: {error}");
    }
    let bytes = |env| parse(env).expect("valid").cache_bytes;
    assert_eq!(bytes(&[(CACHE, "8Mi")]), 8 << 20);
    assert_eq!(bytes(&[(CACHE, "16Mi"), (VIEW, "8Mi")]), 16 << 20);
    // Not set: the default goes up with the largest view.
    assert_eq!(bytes(&[(VIEW, "32Mi")]), 64 << 20);
    assert_eq!(bytes(&[(VIEW, "256Mi")]), 512 << 20);
}

#[test]
fn mtl_49_the_trust_domain_has_a_default_and_bounds() {
    let read = |name: &str| parse(&[("MIMIC_MESH_TRUST_DOMAIN", name)]);
    assert_eq!(
        parse(&[]).unwrap().trust_domain.to_string(),
        "cluster.local"
    );
    let longest = "a".repeat(253);
    for name in ["prod-eu.mesh_1.example", "a", &longest] {
        assert_eq!(read(name).unwrap().trust_domain.to_string(), name);
    }
    // Also with the mesh off: a wrong value is found before the mesh is on.
    let off = [("MIMIC_MESH", "off"), ("MIMIC_MESH_TRUST_DOMAIN", "A")];
    assert!(parse(&off).is_err());
    let long = "a".repeat(254);
    for name in [&long, "Mesh", "a/b", "a:1", "a b", "spiffe://a", "a\n"] {
        let error = read(name).expect_err(name);
        assert!(error.contains("MIMIC_MESH_TRUST_DOMAIN"), "{error}");
    }
}

#[test]
fn msh_39_stale_after_and_startup_wait_for_the_sidecars() {
    let c = parse(&[]).expect("defaults");
    assert_eq!(c.stale_after, Duration::from_secs(60));
    assert_eq!(c.startup_wait, Duration::from_secs(2));
    let c = parse(&[
        ("MIMIC_MESH_STALE_AFTER", "1s"),
        ("MIMIC_MESH_STARTUP_WAIT", "0s"),
    ])
    .expect("lower bounds");
    assert_eq!(c.stale_after, Duration::from_secs(1));
    assert_eq!(c.startup_wait, Duration::ZERO);
    let c = parse(&[
        ("MIMIC_MESH_STALE_AFTER", "1h"),
        ("MIMIC_MESH_STARTUP_WAIT", "1m"),
    ])
    .expect("upper bounds");
    assert_eq!(c.stale_after, Duration::from_secs(3600));
    assert_eq!(c.startup_wait, Duration::from_secs(60));
    for (var, value) in [
        ("MIMIC_MESH_STALE_AFTER", "999ms"),
        ("MIMIC_MESH_STALE_AFTER", "3601s"),
        ("MIMIC_MESH_STARTUP_WAIT", "61s"),
    ] {
        let error = parse(&[(var, value)]).expect_err(var);
        assert!(error.contains(var), "{error}");
    }
}

#[test]
fn msh_83_the_watch_isolation_variables_have_defaults_and_bounds() {
    let c = parse(&[]).expect("defaults");
    assert_eq!(c.max_watches_per_pod, 2);
    assert_eq!(c.watch_namespace_percent, 25);
    let c = parse(&[
        ("MIMIC_SIDECAR_API_MAX_WATCHES_PER_POD", "100"),
        ("MIMIC_SIDECAR_API_WATCH_NAMESPACE_PERCENT", "1"),
    ])
    .expect("bounds");
    assert_eq!((c.max_watches_per_pod, c.watch_namespace_percent), (100, 1));
    for (var, value) in [
        ("MIMIC_SIDECAR_API_MAX_WATCHES_PER_POD", "0"),
        ("MIMIC_SIDECAR_API_MAX_WATCHES_PER_POD", "101"),
        ("MIMIC_SIDECAR_API_WATCH_NAMESPACE_PERCENT", "0"),
        ("MIMIC_SIDECAR_API_WATCH_NAMESPACE_PERCENT", "101"),
    ] {
        let error = parse(&[(var, value)]).expect_err(&format!("{var}={value} was accepted"));
        assert!(error.contains(var), "{var}={value}: {error}");
    }
}

#[test]
fn mtl_49_a_mode_that_is_not_delivered_is_refused() {
    let mode = |value| parse(&[("MIMIC_MESH_TLS", value)]).map(|c| c.enabled);
    assert_eq!(mode("off"), Ok(true));
    for value in ["permissive", "strict"] {
        assert_eq!(
            mode(value).unwrap_err(),
            format!("MIMIC_MESH_TLS={value:?}: not delivered yet, expected off")
        );
    }
    for value in ["on", "OFF", "false", " off"] {
        assert_eq!(
            mode(value).unwrap_err(),
            format!("MIMIC_MESH_TLS={value:?}: expected off")
        );
    }
    // Also with the mesh off.
    let off = parse(&[("MIMIC_MESH", "off"), ("MIMIC_MESH_TLS", "strict")]);
    assert!(off.unwrap_err().contains("not delivered yet"));
}

//! MTL-01: the SPIFFE ID of an application, made and parsed.

use proptest::prelude::*;

use super::identity::{Application, Identity, TrustDomain};

const ID: &str = "spiffe://cluster.local/ns/shop/app/cart";

fn identity(domain: &str, namespace: &str, application: &str) -> Identity {
    Identity {
        trust_domain: TrustDomain::new(domain).unwrap(),
        application: Application::new(namespace, application).unwrap(),
    }
}

#[test]
fn mtl_01_an_identity_has_one_text_form() {
    let id = identity("cluster.local", "shop", "cart");
    assert_eq!(id.to_string(), ID);
    assert_eq!(Identity::parse(ID), Some(id.clone()));
    assert_eq!(id.trust_domain.to_string(), "cluster.local");
    assert_eq!(id.application.to_string(), "shop/cart");
    assert_eq!(id.application.namespace(), "shop");
    assert_eq!(id.application.name(), "cart");
}

#[test]
fn mtl_01_the_longest_names_agree() {
    let label = "a".repeat(63);
    let subdomain = format!("{label}.{label}.{label}.{}", "a".repeat(61));
    assert_eq!(subdomain.len(), 253);
    let id = identity(&"d".repeat(253), &label, &subdomain);
    // The bound that the parser documents.
    assert_eq!(id.to_string().len(), 587);
    assert_eq!(Identity::parse(&id.to_string()), Some(id));
}

#[test]
fn mtl_01_the_reserved_name_of_the_load_generators_has_its_own_constructor() {
    let load = Application::load_generator("shop").unwrap();
    assert_eq!((load.namespace(), load.name()), ("shop", "mimic_load"));
    let id = Identity {
        trust_domain: TrustDomain::new("cluster.local").unwrap(),
        application: load,
    };
    let text = "spiffe://cluster.local/ns/shop/app/mimic_load";
    assert_eq!(id.to_string(), text);
    assert_eq!(Identity::parse(text), Some(id));
    // The name of a workload cannot give it.
    assert_eq!(Application::new("shop", "mimic_load"), None);
    // The rule of the namespace stays.
    for namespace in ["", "Shop", "a.b", "a/b", "mimic_load"] {
        assert_eq!(
            Application::load_generator(namespace),
            None,
            "{namespace:?}"
        );
    }
}

#[test]
fn mtl_01_the_parser_refuses_each_other_form() {
    let long = |n| "a".repeat(n);
    let cases = [
        // The scheme.
        "https://cluster.local/ns/shop/app/cart".to_string(),
        "SPIFFE://cluster.local/ns/shop/app/cart".into(),
        "spiffe:/cluster.local/ns/shop/app/cart".into(),
        "spiffe:///ns/shop/app/cart".into(),
        "cluster.local/ns/shop/app/cart".into(),
        // The trust domain, a port and a user.
        "spiffe://Cluster.local/ns/shop/app/cart".into(),
        "spiffe://cluster.local:443/ns/shop/app/cart".into(),
        "spiffe://user@cluster.local/ns/shop/app/cart".into(),
        // A query, a fragment and a percent sign, in each part.
        format!("{ID}?x=1"),
        format!("{ID}#x"),
        "spiffe://cluster.local?x/ns/shop/app/cart".into(),
        "spiffe://cluster.local/ns/shop%2f/app/cart".into(),
        "spiffe://cluster.local/ns/shop/app/c%61rt".into(),
        // Empty segments and `..`.
        format!("{ID}/"),
        "spiffe://cluster.local//ns/shop/app/cart".into(),
        "spiffe://cluster.local/ns//app/cart".into(),
        "spiffe://cluster.local/ns/shop/app/".into(),
        "spiffe://cluster.local/ns/../app/cart".into(),
        "spiffe://cluster.local/ns/shop/app/..".into(),
        "spiffe://cluster.local/../ns/shop/app/cart".into(),
        "spiffe://cluster.local/ns/shop/app/a..b".into(),
        // One segment more or less.
        format!("{ID}/x"),
        "spiffe://cluster.local/ns/shop/app".into(),
        "spiffe://cluster.local/ns/shop/cart".into(),
        "spiffe://cluster.local".into(),
        // Another word than `ns` or `app`.
        "spiffe://cluster.local/NS/shop/app/cart".into(),
        "spiffe://cluster.local/namespace/shop/app/cart".into(),
        "spiffe://cluster.local/ns/shop/sa/cart".into(),
        "spiffe://cluster.local/ns/shop/sa/mimic_load".into(),
        "spiffe://cluster.local/ns/shop/APP/cart".into(),
        "spiffe://cluster.local/ns/shop/application/cart".into(),
        "spiffe://cluster.local/app/shop/ns/cart".into(),
        // Names that Kubernetes does not permit.
        "spiffe://cluster.local/ns/Shop/app/cart".into(),
        "spiffe://cluster.local/ns/a.b/app/cart".into(),
        "spiffe://cluster.local/ns/shop/app/-cart".into(),
        "spiffe://cluster.local/ns/shop/app/c\u{e4}rt".into(),
        "spiffe://cluster.local/ns/shop/app/cart\0".into(),
        // The reserved name is the only one with a `_`, and it is a name of an application only.
        "spiffe://cluster.local/ns/shop/app/my_cart".into(),
        "spiffe://cluster.local/ns/shop/app/_".into(),
        "spiffe://cluster.local/ns/shop/app/mimic_loa".into(),
        "spiffe://cluster.local/ns/shop/app/mimic_loads".into(),
        "spiffe://cluster.local/ns/shop/app/mimic_load.a".into(),
        "spiffe://cluster.local/ns/shop/app/a.mimic_load".into(),
        "spiffe://cluster.local/ns/shop/app/Mimic_load".into(),
        "spiffe://cluster.local/ns/shop/app/mimic%5fload".into(),
        "spiffe://cluster.local/ns/Shop/app/mimic_load".into(),
        "spiffe://cluster.local/ns/mimic_load/app/cart".into(),
        format!(" {ID}"),
        format!("{ID}\n"),
        String::new(),
        // Too long: the ID (2048 bytes), then each part.
        format!("{ID}{}", long(2049 - ID.len())),
        format!("spiffe://{}/ns/shop/app/cart", long(254)),
        format!("spiffe://cluster.local/ns/{}/app/cart", long(64)),
        format!(
            "spiffe://cluster.local/ns/shop/app/{}.{}.{}.{}",
            long(63),
            long(63),
            long(63),
            long(62)
        ),
    ];
    for case in cases {
        assert_eq!(Identity::parse(&case), None, "{case:?}");
    }
    // The refusals above are of the case, not of the names around it.
    assert!(Identity::parse(ID).is_some());
}

#[test]
fn mtl_01_no_identity_is_made_of_a_bad_name() {
    for domain in ["", "A", "a/b", "a:1", "a@b", "a%", "\u{e4}"] {
        assert_eq!(TrustDomain::new(domain), None, "{domain:?}");
    }
    assert!(TrustDomain::new("a_b.c-1").is_some());
    for (namespace, application) in [
        ("", "a"),
        ("a", ""),
        ("a/app/b", "c"),
        ("a", "b/c"),
        ("a.b", "c"),
        ("a", "b_c"),
    ] {
        assert_eq!(
            Application::new(namespace, application),
            None,
            "{namespace:?} {application:?}"
        );
    }
    assert!(Application::new("a", "b.c-1").is_some());
}

proptest! {
    #[test]
    fn mtl_01_made_and_parsed_agree(
        domain in "[a-z0-9._-]{1,253}",
        namespace in "[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?",
        application in "[a-z0-9]([a-z0-9-]{0,30}[a-z0-9])?(\\.[a-z0-9]([a-z0-9-]{0,30}[a-z0-9])?){0,3}",
    ) {
        let id = identity(&domain, &namespace, &application);
        prop_assert_eq!(id.to_string(), format!("spiffe://{domain}/ns/{namespace}/app/{application}"));
        prop_assert_eq!(Identity::parse(&id.to_string()), Some(id));
    }

    #[test]
    fn mtl_01_an_accepted_name_gives_the_same_bytes(
        id in "spiffe://[a-z0-9._:]{1,3}/(ns|app|sa)/[a-z.%-]{1,2}/(ns|app|sa)/([a-z.?#/_-]{1,3}|mimic_load)",
    ) {
        if let Some(parsed) = Identity::parse(&id) {
            prop_assert_eq!(parsed.to_string(), id);
        }
    }
}

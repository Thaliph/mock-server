//! MTL-01: the SPIFFE ID of an account, made and parsed.

use proptest::prelude::*;

use super::identity::{Account, Identity, TrustDomain};

const ID: &str = "spiffe://cluster.local/ns/shop/sa/cart";

fn identity(domain: &str, namespace: &str, account: &str) -> Identity {
    Identity {
        trust_domain: TrustDomain::new(domain).unwrap(),
        account: Account::new(namespace, account).unwrap(),
    }
}

#[test]
fn mtl_01_an_identity_has_one_text_form() {
    let id = identity("cluster.local", "shop", "cart");
    assert_eq!(id.to_string(), ID);
    assert_eq!(Identity::parse(ID), Some(id.clone()));
    assert_eq!(id.trust_domain.to_string(), "cluster.local");
    assert_eq!(id.account.to_string(), "shop/cart");
    assert_eq!(id.account.namespace(), "shop");
    assert_eq!(id.account.service_account(), "cart");
}

#[test]
fn mtl_01_the_longest_names_agree() {
    let label = "a".repeat(63);
    let subdomain = format!("{label}.{label}.{label}.{}", "a".repeat(61));
    assert_eq!(subdomain.len(), 253);
    let id = identity(&"d".repeat(253), &label, &subdomain);
    assert_eq!(Identity::parse(&id.to_string()), Some(id));
}

#[test]
fn mtl_01_the_parser_refuses_each_other_form() {
    let long = |n| "a".repeat(n);
    let cases = [
        // The scheme.
        "https://cluster.local/ns/shop/sa/cart".to_string(),
        "SPIFFE://cluster.local/ns/shop/sa/cart".into(),
        "spiffe:/cluster.local/ns/shop/sa/cart".into(),
        "spiffe:///ns/shop/sa/cart".into(),
        "cluster.local/ns/shop/sa/cart".into(),
        // The trust domain, a port and a user.
        "spiffe://Cluster.local/ns/shop/sa/cart".into(),
        "spiffe://cluster.local:443/ns/shop/sa/cart".into(),
        "spiffe://user@cluster.local/ns/shop/sa/cart".into(),
        // A query, a fragment and a percent sign, in each part.
        format!("{ID}?x=1"),
        format!("{ID}#x"),
        "spiffe://cluster.local?x/ns/shop/sa/cart".into(),
        "spiffe://cluster.local/ns/shop%2f/sa/cart".into(),
        "spiffe://cluster.local/ns/shop/sa/c%61rt".into(),
        // Empty segments and `..`.
        format!("{ID}/"),
        "spiffe://cluster.local//ns/shop/sa/cart".into(),
        "spiffe://cluster.local/ns//sa/cart".into(),
        "spiffe://cluster.local/ns/shop/sa/".into(),
        "spiffe://cluster.local/ns/../sa/cart".into(),
        "spiffe://cluster.local/ns/shop/sa/..".into(),
        "spiffe://cluster.local/../ns/shop/sa/cart".into(),
        "spiffe://cluster.local/ns/shop/sa/a..b".into(),
        // One segment more or less.
        format!("{ID}/x"),
        "spiffe://cluster.local/ns/shop/sa".into(),
        "spiffe://cluster.local/ns/shop/cart".into(),
        "spiffe://cluster.local".into(),
        // Another word than `ns` or `sa`.
        "spiffe://cluster.local/NS/shop/sa/cart".into(),
        "spiffe://cluster.local/namespace/shop/sa/cart".into(),
        "spiffe://cluster.local/ns/shop/serviceaccount/cart".into(),
        "spiffe://cluster.local/sa/shop/ns/cart".into(),
        // Names that Kubernetes does not permit.
        "spiffe://cluster.local/ns/Shop/sa/cart".into(),
        "spiffe://cluster.local/ns/a.b/sa/cart".into(),
        "spiffe://cluster.local/ns/shop/sa/-cart".into(),
        "spiffe://cluster.local/ns/shop/sa/c\u{e4}rt".into(),
        "spiffe://cluster.local/ns/shop/sa/cart\0".into(),
        format!(" {ID}"),
        format!("{ID}\n"),
        String::new(),
        // Too long: the ID (2048 bytes), then each part.
        format!("{ID}{}", long(2049 - ID.len())),
        format!("spiffe://{}/ns/shop/sa/cart", long(254)),
        format!("spiffe://cluster.local/ns/{}/sa/cart", long(64)),
        format!(
            "spiffe://cluster.local/ns/shop/sa/{}.{}.{}.{}",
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
    for (namespace, account) in [
        ("", "a"),
        ("a", ""),
        ("a/sa/b", "c"),
        ("a", "b/c"),
        ("a.b", "c"),
    ] {
        assert_eq!(
            Account::new(namespace, account),
            None,
            "{namespace:?} {account:?}"
        );
    }
    assert!(Account::new("a", "b.c-1").is_some());
}

proptest! {
    #[test]
    fn mtl_01_made_and_parsed_agree(
        domain in "[a-z0-9._-]{1,253}",
        namespace in "[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?",
        account in "[a-z0-9]([a-z0-9-]{0,30}[a-z0-9])?(\\.[a-z0-9]([a-z0-9-]{0,30}[a-z0-9])?){0,3}",
    ) {
        let id = identity(&domain, &namespace, &account);
        prop_assert_eq!(id.to_string(), format!("spiffe://{domain}/ns/{namespace}/sa/{account}"));
        prop_assert_eq!(Identity::parse(&id.to_string()), Some(id));
    }

    #[test]
    fn mtl_01_an_accepted_name_gives_the_same_bytes(
        id in "spiffe://[a-z0-9._:]{1,3}/(ns|sa)/[a-z.%-]{1,2}/(ns|sa)/[a-z.?#/-]{1,3}",
    ) {
        if let Some(parsed) = Identity::parse(&id) {
            prop_assert_eq!(parsed.to_string(), id);
        }
    }
}

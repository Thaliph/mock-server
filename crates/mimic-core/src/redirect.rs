//! Transparent redirection rules (spec §4): the `iptables-restore` input that `mimic-init`
//! installs in the pod network namespace. Pure text generation.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// IP family of a rule set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Family {
    V4,
    V6,
}

impl Family {
    pub fn as_str(self) -> &'static str {
        match self {
            Family::V4 => "ipv4",
            Family::V6 => "ipv6",
        }
    }
}

/// What the rules redirect, and where (pod network namespace, `iptables-restore`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedirectConfig {
    pub inbound_port: u16,
    pub outbound_port: u16,
    /// UID whose outbound traffic is never redirected (the sidecar).
    pub proxy_uid: u32,
    /// Inbound ports never redirected.
    pub exclude_inbound_ports: BTreeSet<u16>,
}

/// Host redirection rules for a virtual machine (`MIMIC_REDIRECT_TARGET=host`, `nft -f -`,
/// spec §7.11, §10.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRedirectConfig {
    pub inbound_port: u16,
    pub outbound_port: u16,
    /// Inbound TCP ports redirected to `inbound_port`. Empty omits the inbound chain.
    pub inbound_ports: BTreeSet<u16>,
    /// Application UIDs whose outbound TCP is redirected to `outbound_port` and whose outbound
    /// UDP to port 443 is rejected.
    pub app_uids: BTreeSet<u32>,
}

/// Formats a non-empty ascending set of integers as an nftables scalar or anonymous set literal.
fn nft_set<T: std::fmt::Display>(items: &BTreeSet<T>) -> String {
    let mut it = items.iter();
    let Some(first) = it.next() else {
        return String::new();
    };
    if items.len() == 1 {
        return first.to_string();
    }
    let mut out = format!("{{ {first}");
    for item in it {
        out.push_str(", ");
        out.push_str(&item.to_string());
    }
    out.push_str(" }");
    out
}

/// Cloud metadata addresses outside the link-local ranges, as each provider documents them:
/// Alibaba Cloud, AWS, Google Cloud, Oracle Cloud (spec §7.11).
const METADATA_ADDRS: [IpAddr; 4] = [
    IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)),
    IpAddr::V6(Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0xc1, 0, 0, 0, 0, 0xa9fe, 0xa9fe)),
];

/// Atomic `nft -f -` transaction replacing only the `inet mimic` table for host redirection.
/// Declares the table before deleting it so one transaction succeeds whether or not the table
/// already exists.
pub fn host_rules(config: &HostRedirectConfig) -> String {
    let mut out = String::from("table inet mimic\ndelete table inet mimic\ntable inet mimic {\n");
    if !config.inbound_ports.is_empty() {
        let ports = nft_set(&config.inbound_ports);
        out.push_str(&format!(
            "    chain inbound {{\n        type nat hook prerouting priority dstnat; policy accept;\n        fib daddr type local tcp dport {ports} redirect to :{}\n    }}\n",
            config.inbound_port
        ));
    }
    out.push_str(
        "    chain outbound {\n        type nat hook output priority -100; policy accept;\n        oifname \"lo\" return\n        ip daddr 169.254.0.0/16 return\n        ip6 daddr fe80::/10 return\n",
    );
    for addr in METADATA_ADDRS {
        let family = if addr.is_ipv4() { "ip" } else { "ip6" };
        out.push_str(&format!("        {family} daddr {addr} return\n"));
    }
    if !config.app_uids.is_empty() {
        let uids = nft_set(&config.app_uids);
        out.push_str(&format!(
            "        meta skuid {uids} meta l4proto tcp redirect to :{}\n",
            config.outbound_port
        ));
    }
    out.push_str(
        "    }\n    chain filter {\n        type filter hook output priority filter; policy accept;\n",
    );
    if !config.app_uids.is_empty() {
        let uids = nft_set(&config.app_uids);
        out.push_str(&format!("        meta skuid {uids} udp dport 443 reject\n"));
    }
    out.push_str("    }\n}\n");
    out
}

/// `iptables-restore --noflush` input for `family`. Idempotent: the `MIMIC_*` chains are
/// re-declared (which empties them) and the built-in chains are flushed before their single
/// jump, so a second run, or a run after a partial failure, leaves one jump per chain.
pub fn rules(config: &RedirectConfig, family: Family) -> String {
    let reject = match family {
        Family::V4 => "icmp-port-unreachable",
        Family::V6 => "icmp6-port-unreachable",
    };
    let mut out = String::from(
        "*nat\n:MIMIC_INBOUND - [0:0]\n:MIMIC_OUTPUT - [0:0]\n\
         -F PREROUTING\n\
         -F OUTPUT\n\
         -A PREROUTING -p tcp -m addrtype --dst-type LOCAL -j MIMIC_INBOUND\n\
         -A OUTPUT -p tcp -j MIMIC_OUTPUT\n",
    );
    for port in &config.exclude_inbound_ports {
        out.push_str(&format!(
            "-A MIMIC_INBOUND -p tcp --dport {port} -j RETURN\n"
        ));
    }
    out.push_str(&format!(
        "-A MIMIC_INBOUND -p tcp -j REDIRECT --to-ports {}\n\
         -A MIMIC_OUTPUT -m owner --uid-owner {} -j RETURN\n\
         -A MIMIC_OUTPUT -o lo -j RETURN\n\
         -A MIMIC_OUTPUT -p tcp -j REDIRECT --to-ports {}\n\
         COMMIT\n\
         *filter\n:MIMIC_OUTPUT - [0:0]\n\
         -F OUTPUT\n\
         -A OUTPUT -p udp --dport 443 -j MIMIC_OUTPUT\n\
         -A MIMIC_OUTPUT -p udp --dport 443 -j REJECT --reject-with {reject}\n\
         COMMIT\n",
        config.inbound_port, config.proxy_uid, config.outbound_port
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(exclude: &[u16]) -> RedirectConfig {
        RedirectConfig {
            inbound_port: 15006,
            outbound_port: 15001,
            proxy_uid: 1337,
            exclude_inbound_ports: exclude.iter().copied().collect(),
        }
    }

    #[test]
    fn inj_05_nat_table_redirects_inbound_and_outbound_tcp() {
        let text = rules(&config(&[8081, 15100]), Family::V4);
        let l: Vec<&str> = text.lines().collect();
        let start = l.iter().position(|x| *x == "*nat").expect("nat table");
        let end = l[start..]
            .iter()
            .position(|x| *x == "COMMIT")
            .expect("commit")
            + start;
        assert_eq!(
            &l[start..=end],
            [
                "*nat",
                ":MIMIC_INBOUND - [0:0]",
                ":MIMIC_OUTPUT - [0:0]",
                "-F PREROUTING",
                "-F OUTPUT",
                "-A PREROUTING -p tcp -m addrtype --dst-type LOCAL -j MIMIC_INBOUND",
                "-A OUTPUT -p tcp -j MIMIC_OUTPUT",
                "-A MIMIC_INBOUND -p tcp --dport 8081 -j RETURN",
                "-A MIMIC_INBOUND -p tcp --dport 15100 -j RETURN",
                "-A MIMIC_INBOUND -p tcp -j REDIRECT --to-ports 15006",
                "-A MIMIC_OUTPUT -m owner --uid-owner 1337 -j RETURN",
                "-A MIMIC_OUTPUT -o lo -j RETURN",
                "-A MIMIC_OUTPUT -p tcp -j REDIRECT --to-ports 15001",
                "COMMIT",
            ]
        );
    }

    #[test]
    fn inj_05_filter_table_rejects_outbound_udp_443() {
        let text = rules(&config(&[]), Family::V4);
        let l: Vec<&str> = text.lines().collect();
        let start = l
            .iter()
            .position(|x| *x == "*filter")
            .expect("filter table");
        assert_eq!(
            &l[start..],
            [
                "*filter",
                ":MIMIC_OUTPUT - [0:0]",
                "-F OUTPUT",
                "-A OUTPUT -p udp --dport 443 -j MIMIC_OUTPUT",
                "-A MIMIC_OUTPUT -p udp --dport 443 -j REJECT --reject-with icmp-port-unreachable",
                "COMMIT",
            ]
        );
    }

    #[test]
    fn inj_05_ipv6_differs_only_by_the_reject_type() {
        let v4 = rules(&config(&[]), Family::V4);
        let v6 = rules(&config(&[]), Family::V6);
        assert!(v6.contains("-j REJECT --reject-with icmp6-port-unreachable"));
        assert!(!v6.contains(" icmp-port-unreachable"));
        assert_eq!(v4.replace("icmp-port", "icmp6-port"), v6);
    }

    #[test]
    fn inj_05_rules_are_deterministic_and_only_jump_from_built_in_chains() {
        let a = rules(&config(&[9000, 80, 80]), Family::V4);
        let b = rules(&config(&[80, 9000]), Family::V4);
        assert_eq!(a, b);
        assert!(a.find("--dport 80 ").unwrap() < a.find("--dport 9000 ").unwrap());
        for line in a.lines().filter(|l| l.starts_with("-A ")) {
            let chain = line.split_whitespace().nth(1).unwrap();
            if !chain.starts_with("MIMIC_") {
                assert!(
                    line.ends_with("-j MIMIC_INBOUND") || line.ends_with("-j MIMIC_OUTPUT"),
                    "built-in chain rule that is not a jump: {line}"
                );
            }
        }
        let count = |prefix: &str| a.lines().filter(|l| l.starts_with(prefix)).count();
        assert_eq!(count("-A PREROUTING "), 1);
        assert_eq!(count("-A OUTPUT "), 2, "one in nat, one in filter");
    }

    #[test]
    fn inj_22_built_in_chains_are_flushed_before_their_single_jump() {
        let text = rules(&config(&[80]), Family::V4);
        let l: Vec<&str> = text.lines().collect();
        let at = |x: &str| {
            l.iter()
                .position(|y| *y == x)
                .unwrap_or_else(|| panic!("{x}"))
        };
        assert!(
            at("-F PREROUTING")
                < at("-A PREROUTING -p tcp -m addrtype --dst-type LOCAL -j MIMIC_INBOUND")
        );
        assert!(at("-F OUTPUT") < at("-A OUTPUT -p tcp -j MIMIC_OUTPUT"));
        let filter = at("*filter");
        let flush = l.iter().rposition(|x| *x == "-F OUTPUT").unwrap();
        assert!(filter < flush && flush < at("-A OUTPUT -p udp --dport 443 -j MIMIC_OUTPUT"));
        assert_eq!(l.iter().filter(|x| x.starts_with("-F ")).count(), 3);
    }

    #[test]
    fn inj_05_ports_and_uid_come_from_the_config() {
        let c = RedirectConfig {
            inbound_port: 1111,
            outbound_port: 2222,
            proxy_uid: 4242,
            exclude_inbound_ports: BTreeSet::new(),
        };
        let text = rules(&c, Family::V4);
        assert!(text.contains("--to-ports 1111"));
        assert!(text.contains("--to-ports 2222"));
        assert!(text.contains("--uid-owner 4242"));
    }
}

#[cfg(test)]
mod tests_host {
    use proptest::prelude::*;

    use super::*;

    fn host_config(inbound_ports: &[u16], app_uids: &[u32]) -> HostRedirectConfig {
        HostRedirectConfig {
            inbound_port: 15006,
            outbound_port: 15001,
            inbound_ports: inbound_ports.iter().copied().collect(),
            app_uids: app_uids.iter().copied().collect(),
        }
    }

    fn chain_body<'a>(script: &'a str, name: &str) -> Option<Vec<&'a str>> {
        let header = format!("chain {name} {{");
        let lines: Vec<&str> = script.lines().collect();
        let start = lines.iter().position(|l| l.trim() == header)?;
        let end = lines[start + 1..].iter().position(|l| l.trim() == "}")? + start + 1;
        Some(lines[start + 1..end].iter().map(|l| l.trim()).collect())
    }

    fn extract_numbers_after(line: &str, prefix: &str) -> Vec<u64> {
        let rest = line.split_once(prefix).expect("prefix present").1.trim();
        let set_part = if let Some(inner) = rest.strip_prefix('{') {
            inner.split_once('}').expect("closing brace").0
        } else {
            rest.split_whitespace().next().expect("single value")
        };
        set_part
            .split(',')
            .map(|s| s.trim().parse::<u64>().expect("numeric item"))
            .collect()
    }

    #[test]
    fn vm_01_output_is_deterministic_with_ascending_uids_and_ports() {
        let a = host_rules(&host_config(&[9090, 8080, 9090], &[1001, 1000, 1001]));
        let b = host_rules(&host_config(&[8080, 9090], &[1000, 1001]));
        assert_eq!(a, b);
        assert_eq!(a, host_rules(&host_config(&[8080, 9090], &[1000, 1001])));

        let inbound = chain_body(&a, "inbound").expect("inbound chain");
        assert!(
            inbound
                .iter()
                .any(|l| l.contains("tcp dport { 8080, 9090 } redirect to :15006")),
            "inbound ports must be sorted ascending: {inbound:?}"
        );

        let outbound = chain_body(&a, "outbound").expect("outbound chain");
        assert!(
            outbound.iter().any(
                |l| l.contains("meta skuid { 1000, 1001 } meta l4proto tcp redirect to :15001")
            ),
            "app UIDs must be sorted ascending: {outbound:?}"
        );
    }

    #[test]
    fn vm_01_replaces_only_table_inet_mimic_atomically() {
        let script = host_rules(&host_config(&[8080], &[1000]));
        let lines: Vec<&str> = script.lines().collect();
        assert_eq!(lines.first().copied(), Some("table inet mimic"));
        assert_eq!(lines.get(1).copied(), Some("delete table inet mimic"));
        assert_eq!(lines.get(2).copied(), Some("table inet mimic {"));
        assert_eq!(lines.last().copied(), Some("}"));

        for line in &lines {
            let trimmed = line.trim();
            if trimmed.starts_with("table ") {
                assert!(
                    trimmed == "table inet mimic" || trimmed == "table inet mimic {",
                    "unexpected table declaration: {trimmed}"
                );
            }
            if trimmed.starts_with("delete table ") {
                assert_eq!(trimmed, "delete table inet mimic");
            }
        }
    }

    #[test]
    fn vm_01_inbound_chain_redirects_configured_ports_or_is_omitted() {
        let with_ports = host_rules(&host_config(&[8080, 9090], &[1000]));
        let inbound = chain_body(&with_ports, "inbound").expect("inbound chain");
        assert_eq!(
            inbound,
            vec![
                "type nat hook prerouting priority dstnat; policy accept;",
                "fib daddr type local tcp dport { 8080, 9090 } redirect to :15006",
            ]
        );

        let single = host_rules(&host_config(&[8080], &[1000]));
        let inbound_single = chain_body(&single, "inbound").expect("inbound chain");
        assert_eq!(
            inbound_single,
            vec![
                "type nat hook prerouting priority dstnat; policy accept;",
                "fib daddr type local tcp dport 8080 redirect to :15006",
            ]
        );

        let without_ports = host_rules(&host_config(&[], &[1000]));
        assert!(chain_body(&without_ports, "inbound").is_none());
        assert!(!without_ports.contains("prerouting"));
        assert!(!without_ports.contains(":15006"));
    }

    #[test]
    fn vm_01_outbound_chain_excludes_loopback_and_link_local_before_redirect() {
        let script = host_rules(&host_config(&[8080], &[1000, 1001]));
        let outbound = chain_body(&script, "outbound").expect("outbound chain");
        let idx = |needle: &str| {
            outbound
                .iter()
                .position(|l| *l == needle)
                .unwrap_or_else(|| panic!("missing outbound rule: {needle}"))
        };
        let lo = idx("oifname \"lo\" return");
        let v4_ll = idx("ip daddr 169.254.0.0/16 return");
        let v6_ll = idx("ip6 daddr fe80::/10 return");
        let redir = idx("meta skuid { 1000, 1001 } meta l4proto tcp redirect to :15001");
        assert!(lo < redir && v4_ll < redir && v6_ll < redir);
        assert_eq!(
            outbound.first().copied(),
            Some("type nat hook output priority -100; policy accept;")
        );
        // Only the configured app UIDs are matched; proxy UID (e.g. 1337) and others are untouched.
        assert!(!script.contains("1337"));
        assert_eq!(
            outbound.iter().filter(|l| l.contains("redirect")).count(),
            1
        );
    }

    #[test]
    fn vm_01_outbound_chain_excludes_the_metadata_addresses_outside_link_local() {
        let script = host_rules(&host_config(&[8080], &[1000]));
        let outbound = chain_body(&script, "outbound").expect("outbound chain");
        let redir = outbound
            .iter()
            .position(|l| l.contains("redirect"))
            .expect("redirect rule");
        // Every `return` before the redirect, exactly: a wider prefix or a fifth address fails.
        let returns: Vec<&str> = outbound[..redir]
            .iter()
            .copied()
            .filter(|l| l.ends_with(" return"))
            .collect();
        assert_eq!(
            returns,
            vec![
                "oifname \"lo\" return",
                "ip daddr 169.254.0.0/16 return",
                "ip6 daddr fe80::/10 return",
                "ip daddr 100.100.100.200 return",
                "ip6 daddr fd00:ec2::254 return",
                "ip6 daddr fd20:ce::254 return",
                "ip6 daddr fd00:c1::a9fe:a9fe return",
            ]
        );
    }

    #[test]
    fn vm_01_filter_chain_rejects_udp_443_from_app_uids_only() {
        let script = host_rules(&host_config(&[8080], &[1000, 1001]));
        let filter = chain_body(&script, "filter").expect("filter chain");
        assert_eq!(
            filter,
            vec![
                "type filter hook output priority filter; policy accept;",
                "meta skuid { 1000, 1001 } udp dport 443 reject",
            ]
        );
    }

    proptest! {
        #[test]
        fn vm_01_property_at_most_one_redirect_per_direction_and_only_mimic_table(
            inbound_port in 1u16..=65535,
            outbound_port in 1u16..=65535,
            inbound_ports in proptest::collection::btree_set(1u16..=65535, 0..=256),
            app_uids in proptest::collection::btree_set(1u32..=u32::MAX, 1..=16),
        ) {
            let cfg = HostRedirectConfig {
                inbound_port,
                outbound_port,
                inbound_ports: inbound_ports.clone(),
                app_uids: app_uids.clone(),
            };
            let script = host_rules(&cfg);
            let lines: Vec<&str> = script.lines().collect();

            // Atomic replacement preamble for table inet mimic only.
            prop_assert_eq!(lines.first().copied(), Some("table inet mimic"));
            prop_assert_eq!(lines.get(1).copied(), Some("delete table inet mimic"));
            prop_assert_eq!(lines.get(2).copied(), Some("table inet mimic {"));
            for line in &lines {
                let t = line.trim();
                if t.starts_with("table ") {
                    prop_assert!(
                        t == "table inet mimic" || t == "table inet mimic {",
                        "unexpected table declaration"
                    );
                }
                if t.starts_with("delete table ") {
                    prop_assert_eq!(t, "delete table inet mimic");
                }
            }

            // At most one redirect per direction.
            let inbound = chain_body(&script, "inbound");
            if inbound_ports.is_empty() {
                prop_assert!(inbound.is_none());
            } else {
                let body = inbound.expect("inbound chain present");
                let redirs: Vec<&&str> = body.iter().filter(|l| l.contains("redirect")).collect();
                prop_assert_eq!(redirs.len(), 1);
                let ports = extract_numbers_after(redirs[0], "tcp dport ");
                let want: Vec<u64> = inbound_ports.iter().copied().map(u64::from).collect();
                prop_assert_eq!(ports, want);
            }

            let outbound = chain_body(&script, "outbound").expect("outbound chain present");
            let out_redirs: Vec<&&str> = outbound.iter().filter(|l| l.contains("redirect")).collect();
            prop_assert_eq!(out_redirs.len(), 1);
            let uids = extract_numbers_after(out_redirs[0], "meta skuid ");
            let want_uids: Vec<u64> = app_uids.iter().copied().map(u64::from).collect();
            prop_assert_eq!(uids, want_uids.as_slice());

            let total_redirs = script.lines().filter(|l| l.contains("redirect")).count();
            prop_assert_eq!(total_redirs, if inbound_ports.is_empty() { 1 } else { 2 });

            let filter = chain_body(&script, "filter").expect("filter chain present");
            let rejects: Vec<&&str> = filter.iter().filter(|l| l.contains("reject")).collect();
            prop_assert_eq!(rejects.len(), 1);
            let filter_uids = extract_numbers_after(rejects[0], "meta skuid ");
            prop_assert_eq!(filter_uids, want_uids.as_slice());
        }
    }
}

//! Proposed acceptance contract. No network or dependencies. Rust 2024.
#![forbid(unsafe_code)]
use std::collections::BTreeSet;
#[derive(Debug, PartialEq, Eq)]
pub enum Attribution<'a> {
    Confirmed(&'a str),
    Inferred(&'a str),
    Ambiguous,
    Unknown,
}
pub fn identify<'a>(
    verified_owner_uid: Option<&'a str>,
    candidates: &BTreeSet<&'a str>,
    missing: bool,
) -> Attribution<'a> {
    // Only a correlated owner valid at event time authorizes confirmation.
    if let Some(uid) = verified_owner_uid.filter(|v| !v.is_empty()) {
        return Attribution::Confirmed(uid);
    }
    match (candidates.len(), missing) {
        (0, _) => Attribution::Unknown,
        (1, false) => Attribution::Inferred(candidates.first().expect("singleton")),
        _ => Attribution::Ambiguous,
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Failed,
    Unknown,
    Passed,
}
pub struct Evidence {
    pub unauthorized: u64,
    pub reconciled: bool,
    pub independent_egress_check: bool,
    pub eligible: u64,
    pub attempted: u64,
    pub complete_history: bool,
}
impl Evidence {
    pub fn isolation(&self) -> Verdict {
        if self.unauthorized > 0 {
            Verdict::Failed
        } else if self.eligible == 0
            || self.attempted == 0
            || !self.complete_history
            || !self.independent_egress_check
            || !self.reconciled
        {
            Verdict::Unknown
        } else {
            Verdict::Passed
        }
    }
}
pub fn kbit_s(octets: Option<u64>, milliseconds: u64, covered: bool) -> Option<f64> {
    if milliseconds == 0 || !covered {
        return None;
    }
    octets.map(|n| 8.0 * n as f64 / milliseconds as f64)
}
pub fn fail_fraction(errors: u64, total: u64, limit_bp: u16) -> Verdict {
    if errors > total || total == 0 || limit_bp > 10000 {
        return Verdict::Unknown;
    }
    if u128::from(errors) * 10000 > u128::from(total) * u128::from(limit_bp) {
        Verdict::Failed
    } else {
        Verdict::Passed
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn complete() -> Evidence {
        Evidence {
            unauthorized: 0,
            reconciled: true,
            independent_egress_check: true,
            eligible: 3,
            attempted: 100,
            complete_history: true,
        }
    }
    #[test]
    fn ambiguous_is_one_bucket() {
        let c = BTreeSet::from(["api", "cart"]);
        let rows = [(identify(None, &c, false), 100, 7)];
        assert_eq!(rows, [(Attribution::Ambiguous, 100, 7)]);
    }
    #[test]
    fn mixed() {
        assert_eq!(
            identify(None, &BTreeSet::from(["api"]), true),
            Attribution::Ambiguous
        );
    }
    #[test]
    fn no_homonym() {
        assert_eq!(
            identify(None, &BTreeSet::from(["svc/api"]), false),
            Attribution::Inferred("svc/api")
        );
    }
    #[test]
    fn empty() {
        assert_eq!(
            identify(None, &BTreeSet::new(), false),
            Attribution::Unknown
        );
    }
    #[test]
    fn verified() {
        assert_eq!(
            identify(Some("owner-1"), &BTreeSet::from(["svc/api"]), false),
            Attribution::Confirmed("owner-1")
        );
    }
    #[test]
    fn bytes() {
        assert_eq!(kbit_s(Some(960000), 60000, true), Some(128.0));
        assert_eq!(kbit_s(Some(6480000), 60000, true), Some(864.0));
    }
    #[test]
    fn no_data() {
        assert_eq!(kbit_s(None, 60000, true), None);
        assert_eq!(kbit_s(Some(0), 1000, false), None);
        assert_eq!(kbit_s(Some(0), 1000, true), Some(0.0));
    }
    #[test]
    fn no_duration() {
        assert_eq!(kbit_s(Some(10), 0, true), None);
    }
    #[test]
    fn partial() {
        assert_eq!(
            Evidence {
                reconciled: false,
                ..complete()
            }
            .isolation(),
            Verdict::Unknown
        );
    }
    #[test]
    fn fail_priority() {
        assert_eq!(
            Evidence {
                reconciled: false,
                unauthorized: 1,
                ..complete()
            }
            .isolation(),
            Verdict::Failed
        );
    }
    #[test]
    fn no_probe() {
        assert_eq!(
            Evidence {
                independent_egress_check: false,
                ..complete()
            }
            .isolation(),
            Verdict::Unknown
        );
    }
    #[test]
    fn no_traffic() {
        assert_eq!(
            Evidence {
                attempted: 0,
                ..complete()
            }
            .isolation(),
            Verdict::Unknown
        );
    }
    #[test]
    fn complete_run() {
        assert_eq!(complete().isolation(), Verdict::Passed);
    }
    #[test]
    fn refusal() {
        assert_eq!(fail_fraction(80, 100, 100), Verdict::Failed);
        assert_eq!(fail_fraction(1, 100, 100), Verdict::Passed);
    }
    #[test]
    fn invalid() {
        assert_eq!(fail_fraction(0, 0, 100), Verdict::Unknown);
        assert_eq!(fail_fraction(3, 2, 100), Verdict::Unknown);
    }
}

//! Which (node, storage) pairs a session may be placed on, and which one it is.
//!
//! THE UNIT OF SELECTION IS A PAIR, NOT A NODE. cal's shape, in cal's own
//! examples: "only ever bass"; "only the single-bay disks on mass"; "some disks
//! on bass and these two singletons on mass, pick the most appropriate". A node
//! chooser cannot express the second or the third, so the configuration
//! declares a SET OF PAIRS built from selectors that compose, and the chooser
//! picks within it.
//!
//! NO NODE NAME IS EVER IN THIS TOOL. A site names its own nodes and disks;
//! reaper discovers which storages are actually enabled on which nodes and
//! resolves the names against that. This module is the resolution half and is
//! deliberately pure: it takes the available pairs as an argument rather than
//! asking the hypervisor, so every rule below is testable without a cluster.
//!
//! AN UNKNOWN NAME REFUSES, IT DOES NOT SKIP. A selector naming a node or a
//! storage that the cluster does not offer is an operator's mistake, and the
//! expensive version of that mistake is a pool quietly smaller than the one
//! they wrote -- a chooser then places everything on the remaining pair and
//! nothing says why. Refusing names the typo; skipping hides it.

use std::collections::BTreeSet;
use std::fmt;

/// One place a session can go: a storage, on the node that offers it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pair {
    pub node: String,
    pub storage: String,
}

impl fmt::Display for Pair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.node, self.storage)
    }
}

/// One line of a site's `placement` list.
///
/// Both fields absent is not expressible: `from_parts` refuses it, because a
/// selector that names nothing selects everything and nobody writes that on
/// purpose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    /// Every storage this node offers.
    Node(String),
    /// This storage, on whichever node offers it -- possibly more than one.
    Storage(String),
    /// Exactly this pair.
    Pair(Pair),
}

impl Selector {
    /// Build from the two optional fields a config line carries.
    pub fn from_parts(node: Option<&str>, storage: Option<&str>) -> Result<Self, String> {
        let n = node.map(str::trim).filter(|s| !s.is_empty());
        let s = storage.map(str::trim).filter(|s| !s.is_empty());
        match (n, s) {
            (Some(n), Some(s)) => Ok(Selector::Pair(Pair {
                node: n.to_string(),
                storage: s.to_string(),
            })),
            (Some(n), None) => Ok(Selector::Node(n.to_string())),
            (None, Some(s)) => Ok(Selector::Storage(s.to_string())),
            (None, None) => Err(
                "a placement entry names neither a node nor a storage, so it selects \
                 everything the cluster offers -- say which you meant"
                    .to_string(),
            ),
        }
    }
}

/// Resolve selectors against the pairs the cluster actually offers.
///
/// `available` is what was discovered, not what was configured: a storage is a
/// pair on a node only where that node has it enabled and active.
pub fn resolve(selectors: &[Selector], available: &[Pair]) -> Result<Vec<Pair>, String> {
    if selectors.is_empty() {
        return Err("the placement list is empty, so no session could be placed anywhere".into());
    }
    // REFUSE A BLIND RESOLUTION. With nothing available every selector below
    // would report "names no pair" and the message would blame the operator's
    // config for the discovery's silence.
    if available.is_empty() {
        return Err(
            "no (node, storage) pair was discovered on this cluster, so the placement \
             list cannot be resolved against anything -- this is a discovery failure, \
             not a configuration one"
                .into(),
        );
    }

    let nodes: BTreeSet<&str> = available.iter().map(|p| p.node.as_str()).collect();
    let storages: BTreeSet<&str> = available.iter().map(|p| p.storage.as_str()).collect();
    let mut out: BTreeSet<Pair> = BTreeSet::new();

    for sel in selectors {
        match sel {
            Selector::Node(n) => {
                if !nodes.contains(n.as_str()) {
                    return Err(unknown("node", n, &nodes));
                }
                out.extend(available.iter().filter(|p| &p.node == n).cloned());
            }
            Selector::Storage(s) => {
                if !storages.contains(s.as_str()) {
                    return Err(unknown("storage", s, &storages));
                }
                out.extend(available.iter().filter(|p| &p.storage == s).cloned());
            }
            Selector::Pair(want) => {
                if !available.contains(want) {
                    // Say which half is wrong where it can be told, because
                    // "bass:single-bay1" is a different mistake from
                    // "bss:member-vms2" and the fix differs.
                    let hint = if !nodes.contains(want.node.as_str()) {
                        format!(" (no node {:?} either)", want.node)
                    } else if !storages.contains(want.storage.as_str()) {
                        format!(" (no storage {:?} anywhere)", want.storage)
                    } else {
                        format!(
                            " (node {:?} and storage {:?} both exist, but that storage is not \
                             enabled on that node)",
                            want.node, want.storage
                        )
                    };
                    return Err(format!(
                        "placement names the pair {want}, which this cluster does not \
                         offer{hint}"
                    ));
                }
                out.insert(want.clone());
            }
        }
    }
    Ok(out.into_iter().collect())
}

/// Takes the set rather than an iterator so the ordering in the message is the
/// set's own, guaranteed by its type, rather than a sort this function repeats
/// over an already-ordered sequence.
fn unknown(kind: &str, named: &str, have: &BTreeSet<&str>) -> String {
    let all: Vec<&str> = have.iter().copied().collect();
    format!(
        "placement names the {kind} {named:?}, which this cluster does not offer; it has {:?}",
        all
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a two-node cluster with three storages actually offers. Shaped like
    /// the real one: one storage per node plus a shared name on both, which is
    /// the case that makes a bare storage selector ambiguous and is therefore
    /// the one worth having in the fixture.
    fn available() -> Vec<Pair> {
        vec![
            pair("alpha", "bulk"),
            pair("alpha", "fast"),
            pair("beta", "bulk"),
            pair("beta", "spare"),
        ]
    }

    fn pair(n: &str, s: &str) -> Pair {
        Pair {
            node: n.to_string(),
            storage: s.to_string(),
        }
    }

    #[test]
    fn a_node_selector_takes_every_storage_that_node_offers() {
        let got = resolve(&[Selector::Node("alpha".into())], &available()).expect("resolves");
        assert_eq!(got, vec![pair("alpha", "bulk"), pair("alpha", "fast")]);
    }

    /// A BARE STORAGE NAME SPANS NODES, which is the whole reason a pair is the
    /// unit: "bulk" is two different places and selecting it selects both.
    #[test]
    fn a_storage_selector_takes_it_on_every_node_that_offers_it() {
        let got = resolve(&[Selector::Storage("bulk".into())], &available()).expect("resolves");
        assert_eq!(got, vec![pair("alpha", "bulk"), pair("beta", "bulk")]);
    }

    #[test]
    fn an_explicit_pair_takes_exactly_itself() {
        let got =
            resolve(&[Selector::Pair(pair("beta", "spare"))], &available()).expect("resolves");
        assert_eq!(got, vec![pair("beta", "spare")]);
    }

    /// cal's third example: some disks on one node and named singletons on
    /// another. The union is deduplicated and ordered, so a config listing the
    /// same place twice does not weight it twice in anything downstream.
    #[test]
    fn selectors_compose_and_the_union_is_deduplicated() {
        let got = resolve(
            &[
                Selector::Node("alpha".into()),
                Selector::Pair(pair("beta", "spare")),
                Selector::Storage("bulk".into()), // overlaps alpha:bulk
            ],
            &available(),
        )
        .expect("resolves");
        assert_eq!(
            got,
            vec![
                pair("alpha", "bulk"),
                pair("alpha", "fast"),
                pair("beta", "bulk"),
                pair("beta", "spare")
            ]
        );
    }

    /// AN UNKNOWN NAME REFUSES AND NAMES WHAT EXISTS. The expensive failure is
    /// a pool quietly smaller than the one the operator wrote: a chooser then
    /// places everything on the survivors and nothing says why. Each kind is
    /// driven separately so one refusal cannot stand in for another.
    #[test]
    fn an_unknown_name_is_refused_and_never_silently_skipped() {
        let e = resolve(&[Selector::Node("gamma".into())], &available()).expect_err("refuses");
        assert!(e.contains("gamma") && e.contains("alpha"), "{e}");

        let e = resolve(&[Selector::Storage("nvme".into())], &available()).expect_err("refuses");
        assert!(e.contains("nvme") && e.contains("bulk"), "{e}");

        // A pair whose halves both exist but whose combination does not: the
        // storage is not enabled on that node. A different mistake from a typo
        // and the message says so.
        let e =
            resolve(&[Selector::Pair(pair("alpha", "spare"))], &available()).expect_err("refuses");
        assert!(e.contains("not enabled on that node"), "{e}");

        // A pair with a bad node half, and one with a bad storage half.
        let e =
            resolve(&[Selector::Pair(pair("gamma", "bulk"))], &available()).expect_err("refuses");
        assert!(e.contains("no node"), "{e}");
        let e =
            resolve(&[Selector::Pair(pair("alpha", "nvme"))], &available()).expect_err("refuses");
        assert!(e.contains("no storage"), "{e}");

        // CONTROL: the same resolver accepts a valid set, or the five refusals
        // above prove only that it refuses everything.
        assert!(resolve(&[Selector::Node("beta".into())], &available()).is_ok());
    }

    /// TWO EMPTINESSES THAT ARE DIFFERENT FAULTS. An empty config is the
    /// operator's; an empty discovery is the cluster's or the credential's, and
    /// blaming the config for it sends someone to the wrong file.
    #[test]
    fn an_empty_selector_list_and_an_empty_cluster_are_told_apart() {
        let e = resolve(&[], &available()).expect_err("refuses");
        assert!(e.contains("placement list is empty"), "{e}");

        let e = resolve(&[Selector::Node("alpha".into())], &[]).expect_err("refuses");
        assert!(
            e.contains("discovery failure, not a configuration one"),
            "an empty cluster was blamed on the config: {e}"
        );
    }

    /// A SELECTOR THAT NAMES NOTHING IS REFUSED WHERE IT IS BUILT, not where it
    /// is resolved: by then it is indistinguishable from "everything".
    #[test]
    fn a_selector_naming_neither_half_is_refused_at_construction() {
        assert!(Selector::from_parts(None, None).is_err());
        assert!(Selector::from_parts(Some("  "), Some("")).is_err());
        // And the three good shapes build.
        assert_eq!(
            Selector::from_parts(Some("alpha"), None).expect("node"),
            Selector::Node("alpha".into())
        );
        assert_eq!(
            Selector::from_parts(None, Some("bulk")).expect("storage"),
            Selector::Storage("bulk".into())
        );
        assert_eq!(
            Selector::from_parts(Some("alpha"), Some("bulk")).expect("pair"),
            Selector::Pair(pair("alpha", "bulk"))
        );
    }
}

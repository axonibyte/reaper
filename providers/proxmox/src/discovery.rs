//! What (node, storage) pairs this cluster actually offers.
//!
//! The other half of `placement`: that module resolves a configured selector
//! set against the pairs that exist, and this one finds them. Pure for the
//! same reason -- it takes the cluster's own listing as a `Value` and returns
//! judgments, so every rule below drives without a hypervisor.
//!
//! # DISCOVERED, NOT CONFIGURED
//!
//! A storage is a pair on a node only where that node has it enabled, active,
//! and able to hold a VM image. None of those three is knowable from
//! configuration, and a pool built from what someone wrote down rather than
//! from what answers is a pool that silently includes a storage that went
//! offline last week.
//!
//! # WHY A SKIPPED CANDIDATE CARRIES ITS REASON
//!
//! An empty pool is the expensive failure: every later refusal says "no pair
//! was discovered" and nothing says why not. So a candidate that does not
//! qualify is recorded with the sentence that disqualified it, and the caller
//! can print them. This is the same decision as the disk gate naming every
//! losing pair's free space.

use crate::placement::Pair;
use serde_json::Value;

/// The cluster's storages, sorted into what can hold a session and what cannot.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Discovered {
    /// Pairs that are available and can hold a VM image.
    pub pairs: Vec<Pair>,
    /// Candidates passed over, each with the reason. `(what, why)`.
    pub skipped: Vec<(String, String)>,
}

impl Discovered {
    /// A sentence for a caller that found no pair, naming every candidate it
    /// passed over. Without this an empty pool is indistinguishable from a
    /// credential that cannot see storages.
    pub fn why_empty(&self) -> String {
        if self.skipped.is_empty() {
            return "the cluster listed no storage at all, which is a credential \
                    or connectivity fault rather than a configuration one"
                .to_string();
        }
        let reasons = self
            .skipped
            .iter()
            .map(|(what, why)| format!("{what} ({why})"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("no storage on this cluster can hold a session: {reasons}")
    }
}

/// Does this storage's `content` list admit a VM image?
///
/// THE ORDER VARIES AND IS NOT A PREFIX. Measured on this cluster, the same
/// pair of contents arrives as "images,rootdir" on one node and
/// "rootdir,images" on the other, so a `starts_with` or a substring test is
/// right by luck on one and wrong on the other. It is a set, and `images` is
/// the whole token -- `rootdir` must not satisfy a match for `dir`.
fn holds_images(content: &str) -> bool {
    content.split(',').any(|c| c.trim() == "images")
}

/// Read the pairs a cluster offers from `/cluster/resources?type=storage`.
///
/// Takes the `data` array. A reply that is not an array is refused rather
/// than read as an empty cluster: those are different faults and the second
/// sends someone to their configuration for a problem in their credential.
pub fn pairs_from(listing: &Value) -> Result<Discovered, String> {
    let rows = listing.as_array().ok_or_else(|| {
        format!(
            "the storage listing is {}, not an array of storages; this is a \
             reply this provider does not understand, not an empty cluster",
            kind_of(listing)
        )
    })?;

    let mut out = Discovered::default();
    for row in rows {
        let storage = row.get("storage").and_then(Value::as_str);
        let node = row.get("node").and_then(Value::as_str);
        let (Some(storage), Some(node)) = (storage, node) else {
            // A row without both halves cannot be a pair, and naming it by id
            // is more use than counting it.
            let id = row
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("a storage row");
            out.skipped.push((
                id.to_string(),
                "the listing gave it no node or no storage name".to_string(),
            ));
            continue;
        };
        let what = format!("{node}:{storage}");

        match row.get("status").and_then(Value::as_str) {
            Some("available") => {}
            Some(other) => {
                out.skipped.push((what, format!("status {other}")));
                continue;
            }
            None => {
                // NOT KNOWING IS NOT KNOWING IT IS AVAILABLE. A storage that
                // did not report a status is passed over and said so, rather
                // than admitted on the assumption that silence means health.
                out.skipped
                    .push((what, "it reported no status".to_string()));
                continue;
            }
        }

        let content = row.get("content").and_then(Value::as_str).unwrap_or("");
        if !holds_images(content) {
            out.skipped.push((
                what,
                format!("its content is {content:?}, which does not include images"),
            ));
            continue;
        }

        out.pairs.push(Pair {
            node: node.to_string(),
            storage: storage.to_string(),
        });
    }

    // Sorted and deduplicated, so a cluster that lists a shared storage once
    // per node does not weight it twice downstream.
    out.pairs.sort();
    out.pairs.dedup();
    Ok(out)
}

fn kind_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pair(n: &str, s: &str) -> Pair {
        Pair {
            node: n.to_string(),
            storage: s.to_string(),
        }
    }

    /// THE LIVE CLUSTER, as `/cluster/resources?type=storage` answered on
    /// 2026-12-29. The two rows spell `content` in OPPOSITE ORDERS, which is
    /// the whole reason this fixture is the real reply rather than a tidy one.
    fn live() -> serde_json::Value {
        json!([
            {"content":"images,rootdir","node":"mass","plugintype":"lvmthin",
             "status":"available","storage":"single-bay1","shared":0,
             "id":"storage/mass/single-bay1","maxdisk":237380829184u64,"disk":19987465817u64},
            {"content":"rootdir,images","node":"bass","plugintype":"lvm",
             "status":"available","storage":"member-vms2","shared":0,
             "id":"storage/bass/member-vms2","maxdisk":1000203091968u64,"disk":908385583104u64}
        ])
    }

    #[test]
    fn the_live_cluster_offers_both_pairs() {
        let d = pairs_from(&live()).expect("reads");
        assert_eq!(
            d.pairs,
            vec![pair("bass", "member-vms2"), pair("mass", "single-bay1")]
        );
        assert!(d.skipped.is_empty(), "{:?}", d.skipped);
    }

    /// CONTENT IS A SET AND ITS ORDER VARIES. Measured: the same pair of
    /// contents arrives as "images,rootdir" on mass and "rootdir,images" on
    /// bass. A `starts_with` would admit one node and refuse the other, and
    /// whichever node a developer tested on would look correct.
    #[test]
    fn content_is_read_as_a_set_in_either_order() {
        assert!(holds_images("images,rootdir"));
        assert!(holds_images("rootdir,images"));
        assert!(holds_images("backup,images,iso"));
        assert!(holds_images(" images , rootdir "));
        // And a whole token, so a storage that holds only directories is out.
        assert!(!holds_images("rootdir"));
        assert!(!holds_images("rootdir,iso,backup"));
        // CONTROL against a substring match: "images" must not be found
        // inside another word.
        assert!(!holds_images("vztmpl,imagesets"));
    }

    #[test]
    fn a_storage_that_cannot_hold_an_image_is_skipped_with_its_reason() {
        let d = pairs_from(&json!([
            {"node":"bass","storage":"backups","status":"available","content":"backup"}
        ]))
        .expect("reads");
        assert!(d.pairs.is_empty());
        assert_eq!(d.skipped.len(), 1);
        assert!(d.skipped[0].0.contains("bass:backups"), "{:?}", d.skipped);
        assert!(d.skipped[0].1.contains("images"), "{:?}", d.skipped);
    }

    /// NOT KNOWING IS NOT KNOWING IT IS AVAILABLE -- the same rule the disk
    /// gate keeps one layer up. A storage that reported no status is passed
    /// over and said so, never admitted because silence looked like health.
    #[test]
    fn a_storage_with_no_status_is_skipped_rather_than_assumed_healthy() {
        let d = pairs_from(&json!([
            {"node":"bass","storage":"quiet","content":"images"}
        ]))
        .expect("reads");
        assert!(d.pairs.is_empty());
        assert!(d.skipped[0].1.contains("no status"), "{:?}", d.skipped);

        let d = pairs_from(&json!([
            {"node":"bass","storage":"gone","content":"images","status":"unknown"}
        ]))
        .expect("reads");
        assert!(d.pairs.is_empty());
        assert!(d.skipped[0].1.contains("unknown"), "{:?}", d.skipped);
    }

    /// A REPLY THIS PROVIDER DOES NOT UNDERSTAND IS NOT AN EMPTY CLUSTER.
    /// Reading one as the other sends someone to their configuration for a
    /// fault in their credential.
    #[test]
    fn a_reply_that_is_not_an_array_is_refused_rather_than_read_as_empty() {
        let e = pairs_from(&json!({"message":"Permission check failed"})).expect_err("refuses");
        assert!(e.contains("an object"), "{e}");
        assert!(e.contains("not an empty cluster"), "{e}");
        // CONTROL: a real array still reads.
        assert!(pairs_from(&live()).is_ok());
    }

    #[test]
    fn an_empty_cluster_says_why_it_is_empty() {
        let d = pairs_from(&json!([])).expect("reads");
        assert!(
            d.why_empty().contains("listed no storage at all"),
            "{}",
            d.why_empty()
        );

        let d = pairs_from(&json!([
            {"node":"bass","storage":"backups","status":"available","content":"backup"}
        ]))
        .expect("reads");
        assert!(d.why_empty().contains("bass:backups"), "{}", d.why_empty());
    }

    /// A shared storage listed once per node must not weight itself twice in
    /// anything downstream.
    #[test]
    fn duplicate_rows_collapse_to_one_pair() {
        let row = json!({"node":"bass","storage":"shared","status":"available","content":"images"});
        let d = pairs_from(&json!([row, row])).expect("reads");
        assert_eq!(d.pairs, vec![pair("bass", "shared")]);
    }
}

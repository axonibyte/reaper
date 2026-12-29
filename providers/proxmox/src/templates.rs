//! Which VMID a template name has on each node.
//!
//! # A TEMPLATE IS A NAME, NOT A NUMBER
//!
//! Measured on this cluster, 2026-12-29: three templates exist on each of two
//! nodes, under the SAME names and with DIFFERENT identifiers -- 9001, 9004
//! and 9050 on the first node against 9011, 9014 and 9015 on the second.
//!
//! (The names themselves are deliberately not written here. Which operating
//! systems a site keeps templates for is the site's business and the guest
//! seam's: naming one in this file would make adding a system a code change,
//! which is the thing that seam exists to prevent. The shape is what matters,
//! and the shape is one name, two identifiers.)
//!
//! So a configured `template = "9001"` means something only on the node that
//! holds 9001. Cloning onto the other needs its copy, and nothing in a bare
//! VMID says which that is.
//!
//! # DERIVED, NOT DECLARED
//!
//! The map is read from the cluster's own listing rather than written into
//! configuration, because a per-node table maintained by hand is a table that
//! disagrees with the cluster the first time a template is rebuilt. The
//! configuration keeps naming ONE thing; this resolves it per node.
//!
//! # BOTH SPELLINGS ARE ACCEPTED, AND THE OLD ONE GAINS THE NEW BEHAVIOR
//!
//! A numeric `template` is a VMID: its name is looked up, and that NAME is
//! then resolved on whichever node the chooser picked. So a configuration
//! written for a single node keeps working and reaches the second node
//! without being rewritten. A non-numeric `template` is a name, resolved
//! directly -- which is what a reader of the configuration can actually
//! verify, and the spelling to prefer.

use serde_json::Value;
use std::collections::BTreeMap;

/// Every template the cluster offers, by name and node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Templates {
    by_name_node: BTreeMap<(String, String), u32>,
    name_of: BTreeMap<u32, String>,
}

impl Templates {
    /// Read from `/cluster/resources?type=vm`, taking the `data` array.
    ///
    /// Only rows marked as templates are kept: a running guest sharing a
    /// template's name would otherwise be cloneable by accident.
    pub fn from_listing(listing: &Value) -> Result<Self, String> {
        let rows = listing
            .as_array()
            .ok_or_else(|| "the guest listing is not an array of guests".to_string())?;
        let mut t = Templates::default();
        for row in rows {
            let is_template = match row.get("template") {
                Some(Value::Number(n)) => n.as_u64().unwrap_or(0) == 1,
                Some(Value::Bool(b)) => *b,
                _ => false,
            };
            if !is_template {
                continue;
            }
            let (Some(name), Some(node), Some(vmid)) = (
                row.get("name").and_then(Value::as_str),
                row.get("node").and_then(Value::as_str),
                row.get("vmid").and_then(Value::as_u64),
            ) else {
                continue;
            };
            let vmid = vmid as u32;
            t.by_name_node
                .insert((name.to_string(), node.to_string()), vmid);
            t.name_of.insert(vmid, name.to_string());
        }
        Ok(t)
    }

    /// The VMID to clone for `spec` on `node`.
    ///
    /// `spec` is a VMID or a template name; see the module note on why both.
    pub fn resolve(&self, spec: &str, node: &str) -> Result<u32, String> {
        let name = match spec.parse::<u32>() {
            Err(_) => spec.to_string(),
            Ok(vmid) => {
                // A VMID already on the target node needs no translation, and
                // taking it directly means a single-node site never depends on
                // the listing carrying a name.
                if self.by_name_node.values().any(|v| *v == vmid)
                    && self.name_of.get(&vmid).is_some_and(|n| {
                        self.by_name_node.get(&(n.clone(), node.to_string())) == Some(&vmid)
                    })
                {
                    return Ok(vmid);
                }
                match self.name_of.get(&vmid) {
                    Some(n) => n.clone(),
                    None => {
                        return Err(format!(
                            "the configured template {vmid} is not a template this \
                             cluster offers, so there is nothing to look up on \
                             {node:?}; it offers {}",
                            self.describe()
                        ))
                    }
                }
            }
        };

        match self.by_name_node.get(&(name.clone(), node.to_string())) {
            Some(v) => Ok(*v),
            None => {
                // SAY WHICH HALF IS MISSING. A name that exists on another
                // node is a template that has not been copied here, and that
                // is a different job from a name nobody has ever made.
                let elsewhere: Vec<&str> = self
                    .by_name_node
                    .keys()
                    .filter(|(n, _)| n == &name)
                    .map(|(_, nd)| nd.as_str())
                    .collect();
                if elsewhere.is_empty() {
                    Err(format!(
                        "no template named {name:?} exists anywhere on this \
                         cluster; it offers {}",
                        self.describe()
                    ))
                } else {
                    Err(format!(
                        "the template {name:?} exists on {} but not on {node:?}, \
                         so a session cannot be placed there until it is copied \
                         across",
                        elsewhere.join(" and ")
                    ))
                }
            }
        }
    }

    /// Every node a given template name exists on.
    pub fn nodes_offering(&self, name: &str) -> Vec<&str> {
        self.by_name_node
            .keys()
            .filter(|(n, _)| n == name)
            .map(|(_, nd)| nd.as_str())
            .collect()
    }

    fn describe(&self) -> String {
        if self.by_name_node.is_empty() {
            return "none".to_string();
        }
        self.by_name_node
            .iter()
            .map(|((name, node), vmid)| format!("{name} on {node} as {vmid}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// THE LIVE CLUSTER, from `/cluster/resources?type=vm` on 2026-12-29:
    /// three templates on each node, same names, different identifiers. The
    /// running guest is here on purpose -- a name match must not reach it.
    fn live() -> Value {
        json!([
            {"name":"tmpl-alpha","node":"node-one","vmid":9001,"template":1,"type":"qemu"},
            {"name":"tmpl-beta","node":"node-one","vmid":9004,"template":1,"type":"qemu"},
            {"name":"tmpl-gamma","node":"node-one","vmid":9050,"template":1,"type":"qemu"},
            {"name":"tmpl-alpha","node":"node-two","vmid":9011,"template":1,"type":"qemu"},
            {"name":"tmpl-beta","node":"node-two","vmid":9014,"template":1,"type":"qemu"},
            {"name":"tmpl-gamma","node":"node-two","vmid":9015,"template":1,"type":"qemu"},
            {"name":"flow-engine-backend-unit","node":"node-one","vmid":9009,"type":"qemu"}
        ])
    }

    fn map() -> Templates {
        Templates::from_listing(&live()).expect("reads")
    }

    /// THE WHOLE POINT: one configured name, a different identifier on each
    /// node. A bare VMID means something on exactly one node.
    #[test]
    fn one_name_resolves_to_a_different_id_on_each_node() {
        let m = map();
        assert_eq!(m.resolve("tmpl-alpha", "node-one").expect("node-one"), 9001);
        assert_eq!(m.resolve("tmpl-alpha", "node-two").expect("node-two"), 9011);
    }

    /// A CONFIGURATION WRITTEN FOR ONE NODE REACHES THE SECOND WITHOUT BEING
    /// REWRITTEN. `template = "9001"` names a template on the first node;
    /// asked for on the second, it resolves through the NAME to that node's
    /// copy.
    #[test]
    fn a_numeric_template_is_translated_through_its_name() {
        let m = map();
        assert_eq!(m.resolve("9001", "node-one").expect("its own node"), 9001);
        assert_eq!(m.resolve("9001", "node-two").expect("translated"), 9011);
        assert_eq!(m.resolve("9050", "node-two").expect("translated"), 9015);
    }

    /// A RUNNING GUEST IS NOT A TEMPLATE. Without the filter a name collision
    /// would let a clone copy a machine somebody is using.
    #[test]
    fn a_running_guest_is_never_resolved_as_a_template() {
        let m = map();
        let e = m
            .resolve("flow-engine-backend-unit", "node-one")
            .expect_err("not a template");
        assert!(e.contains("no template named"), "{e}");
        // CONTROL: a real template on the same node does resolve.
        assert!(m.resolve("tmpl-alpha", "node-one").is_ok());
    }

    /// SAY WHICH HALF IS MISSING. "Not copied to this node yet" is a
    /// different job from "nobody ever made this", and the fix differs.
    #[test]
    fn a_template_missing_only_on_one_node_says_so() {
        let m = Templates::from_listing(&json!([
            {"name":"tmpl-only-here","node":"node-one","vmid":9100,"template":1}
        ]))
        .expect("reads");
        let e = m
            .resolve("tmpl-only-here", "node-two")
            .expect_err("not there");
        assert!(e.contains("node-one"), "{e}");
        assert!(e.contains("copied across"), "{e}");

        let e = m.resolve("tmpl-nowhere", "node-two").expect_err("nowhere");
        assert!(e.contains("anywhere on this cluster"), "{e}");
    }

    #[test]
    fn an_unknown_numeric_template_names_what_the_cluster_does_offer() {
        let m = map();
        let e = m.resolve("9999", "node-one").expect_err("no such template");
        assert!(e.contains("9999"), "{e}");
        assert!(
            e.contains("tmpl-alpha"),
            "the refusal names what exists: {e}"
        );
    }

    #[test]
    fn nodes_offering_names_every_node_that_has_it() {
        let m = map();
        let mut n = m.nodes_offering("tmpl-gamma");
        n.sort_unstable();
        assert_eq!(n, vec!["node-one", "node-two"]);
        assert!(m.nodes_offering("nothing").is_empty());
    }

    #[test]
    fn a_listing_that_is_not_an_array_is_refused() {
        let e = Templates::from_listing(&json!({"message": "nope"})).expect_err("refuses");
        assert!(e.contains("not an array"), "{e}");
    }
}

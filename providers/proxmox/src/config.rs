//! This provider's slice of site configuration.
//!
//! The core hands over the `[proxmox]` table uninterpreted; everything Proxmox
//! needs to be told is read here and nowhere else.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use crate::placement::Selector;
use reaper_core::duration as dur;
use reaper_core::paths::expand_tilde;
use serde::Deserialize;

use crate::ids::IdRange;

/// How the server's certificate is checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tls {
    /// The system's ordinary public trust roots.
    Webpki,
    /// A specific certificate authority -- the right answer for a node whose
    /// certificate is issued by an internal CA, which is most of them.
    CaFile(PathBuf),
    /// No verification at all. Honest, loud, and never a default.
    Insecure,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub api: String,
    pub node: String,
    /// The (node, storage) pairs a session may be placed on, as selectors.
    ///
    /// DEFAULTS TO THE CONFIGURED NODE, so a site that has never heard of
    /// pooling behaves exactly as before: `[{node}]` selects every storage
    /// that node offers, which is the single-node pool it already had.
    ///
    /// NO NODE OR STORAGE NAME IS IN THIS TOOL. A site names its own; reaper
    /// discovers which of them the cluster actually offers and resolves these
    /// against that.
    pub placement: Vec<Selector>,
    pub pool: String,
    pub ids: IdRange,
    pub token_file: PathBuf,
    /// The default pair's storage when no `placement` is written: sessions go
    /// to the pair of `node` and this. The session disk is made on whichever
    /// pair is chosen, so this is not where the disk goes and gates nothing
    /// (#34); `None` with a `placement` is a complete configuration.
    pub data_storage: Option<String>,
    /// Where that disk hangs. The templates boot from `virtio0`, so the data
    /// disk goes on the next VirtIO slot unless a site says otherwise.
    pub data_bus: String,
    /// How much room to leave on a storage after a session has taken what it
    /// needs. A clone that fills a shared storage completely takes everything
    /// else on it down with it, and this is the cheapest way not to.
    pub min_free_gb: u32,
    pub tls: Tls,
    /// How long to wait for an asynchronous operation before giving up on
    /// knowing its outcome. Generous by default: a full-copy clone on storage
    /// without snapshots takes minutes.
    pub task_timeout: Duration,
    /// How long past its expiry a machine may linger before the doctor calls
    /// the sweeper absent. The sweeper's cadence is its own business (a cron
    /// on another machine); this is the observer's patience, and the default
    /// is generous next to any sane cron interval.
    pub sweep_within: Duration,
    pub request_timeout: Duration,
    /// The site's default for how a session is made from its template;
    /// a guest's own `clone = "full"` overrides `Auto` here, never the reverse.
    pub clone_mode: reaper_core::provider::CloneMode,
}

#[derive(Debug)]
pub struct ConfigError(String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSelector {
    node: Option<String>,
    storage: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    api: String,
    node: String,
    placement: Option<Vec<RawSelector>>,
    pool: String,
    id_range: [u32; 2],
    token_file: String,
    data_storage: Option<String>,
    data_bus: Option<String>,
    min_free_gb: Option<u32>,
    tls: String,
    ca_file: Option<String>,
    task_timeout: Option<String>,
    sweep_within: Option<String>,
    request_timeout: Option<String>,
    clone: Option<String>,
}

pub fn from_table(table: &toml::Value) -> Result<Config, ConfigError> {
    let err = |m: String| ConfigError(m);

    let raw: Raw = table
        .clone()
        .try_into()
        .map_err(|e| err(format!("[proxmox]: {e}")))?;

    let api = raw.api.trim_end_matches('/').to_string();
    check_endpoint(&api).map_err(err)?;

    // THE SELECTORS ARE VALIDATED AT LOAD, not at the first session. A
    // placement entry naming neither half selects everything the cluster
    // offers, which is never what someone meant to write, and finding that
    // out when a session is wanted is finding it out at the worst moment.
    let placement: Vec<Selector> = match raw.placement.as_deref() {
        // ABSENT MEANS EXACTLY WHERE SESSIONS ALREADY GO, which is the
        // configured node AND the configured session storage -- not every
        // storage that node offers.
        //
        // The difference is a silent regression and was nearly shipped as
        // one: with the pool widened to the whole node, the chooser ranks
        // every storage on it and a site that has always put sessions on one
        // storage would start getting them on another, with nothing in its
        // configuration changed. A pool is opt-in or it is a surprise.
        //
        // Where no session storage is set there is nothing to pin, so the
        // node's storages are the pool, which is also what that site already
        // had.
        None => match raw.data_storage.as_deref() {
            Some(storage) => vec![Selector::Pair(crate::placement::Pair {
                node: raw.node.clone(),
                storage: storage.to_string(),
            })],
            None => vec![Selector::Node(raw.node.clone())],
        },
        Some([]) => {
            return Err(err(
                "[proxmox].placement is an empty list, so no session could be \
                 placed anywhere. Remove the key to mean \"this node\", or name \
                 what you meant."
                    .into(),
            ))
        }
        Some(entries) => {
            let mut out = Vec::with_capacity(entries.len());
            for (i, e) in entries.iter().enumerate() {
                let sel = Selector::from_parts(e.node.as_deref(), e.storage.as_deref())
                    .map_err(|m| err(format!("[proxmox].placement entry {i}: {m}")))?;
                out.push(sel);
            }
            out
        }
    };

    if raw.node.trim().is_empty() {
        return Err(err("[proxmox].node is empty".into()));
    }

    // The token can allocate nowhere but this pool, so a create without it
    // fails with a permission error that reads like a bug in reaper. Refusing
    // here turns that into a sentence someone can act on.
    if raw.pool.trim().is_empty() {
        return Err(err(
            "[proxmox].pool is empty; every machine reaper creates must be placed \
             in a pool, and the credential is unlikely to be allowed to allocate \
             outside one"
                .into(),
        ));
    }

    let ids = IdRange::new(raw.id_range[0], raw.id_range[1])
        .map_err(|e| err(format!("[proxmox].id_range: {e}")))?;

    let tls = match raw.tls.as_str() {
        "webpki" => Tls::Webpki,
        "ca-file" => {
            let path = raw.ca_file.as_deref().ok_or_else(|| {
                err("[proxmox].tls is \"ca-file\" but no [proxmox].ca_file is set".into())
            })?;
            let path = expand_tilde(path);
            if !path.is_file() {
                return Err(err(format!(
                    "[proxmox].ca_file {} does not exist",
                    path.display()
                )));
            }
            Tls::CaFile(path)
        }
        "insecure" => Tls::Insecure,
        other => {
            return Err(err(format!(
                "[proxmox].tls is {other:?}; expected \"webpki\", \"ca-file\" or \"insecure\""
            )))
        }
    };

    // A ca_file that nothing reads is a person believing their traffic is
    // verified when it is not, which is the most expensive way to be wrong here.
    if raw.ca_file.is_some() && !matches!(tls, Tls::CaFile(_)) {
        return Err(err(
            "[proxmox].ca_file is set but [proxmox].tls does not use it; \
             one of the two is not what you meant"
                .into(),
        ));
    }

    let parse_dur = |name: &str, v: Option<&String>, default: &str| {
        dur::parse(v.map(String::as_str).unwrap_or(default))
            .map_err(|e| ConfigError(format!("[proxmox].{name}: {e}")))
    };

    Ok(Config {
        api,
        placement,
        node: raw.node,
        pool: raw.pool,
        ids,
        token_file: expand_tilde(&raw.token_file),
        data_storage: raw.data_storage,
        data_bus: raw.data_bus.unwrap_or_else(|| "virtio1".to_string()),
        min_free_gb: raw.min_free_gb.unwrap_or(10),
        tls,
        task_timeout: parse_dur("task_timeout", raw.task_timeout.as_ref(), "10m")?,
        sweep_within: parse_dur("sweep_within", raw.sweep_within.as_ref(), "15m")?,
        request_timeout: parse_dur("request_timeout", raw.request_timeout.as_ref(), "30s")?,
        clone_mode: match raw.clone.as_deref() {
            None => reaper_core::provider::CloneMode::Auto,
            Some(word) => reaper_core::provider::CloneMode::parse(word)
                .map_err(|e| err(format!("[proxmox] {e}")))?,
        },
    })
}

/// Plain HTTP is refused unless the host is loopback.
///
/// A credential travelling in a header over a plaintext link to another machine
/// is a credential you have given away. Loopback is exempt because nothing
/// leaves the machine -- which is also what lets the test suite drive the real
/// client against a local server rather than a stubbed-out one.
fn check_endpoint(api: &str) -> Result<(), String> {
    let Some((scheme, rest)) = api.split_once("://") else {
        return Err(format!("[proxmox].api {api:?} has no scheme"));
    };

    match scheme {
        "https" => Ok(()),
        "http" => {
            let host = host_of(rest);
            if is_loopback(host) {
                Ok(())
            } else {
                Err(format!(
                    "[proxmox].api {api:?} is plain HTTP to {host:?}; the API token \
                     would travel in clear text. Use https, or loopback for testing"
                ))
            }
        }
        other => Err(format!(
            "[proxmox].api has scheme {other:?}; expected http or https"
        )),
    }
}

/// The host out of an authority, IPv6 literals included.
///
/// Splitting on the first colon is the obvious approach and it is wrong: the
/// colons inside `[::1]` are part of the address, not a port separator.
fn host_of(rest: &str) -> &str {
    let authority = rest.split('/').next().unwrap_or("");
    match authority.strip_prefix('[') {
        Some(after) => after.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    }
}

fn is_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Read the API token.
///
/// The file holds the whole credential -- `user@realm!name=secret` -- so that
/// there is exactly one secret in exactly one place, rather than an identifier
/// in configuration that must be kept in step with a secret beside it.
pub fn read_token(path: &std::path::Path) -> Result<String, ConfigError> {
    let meta = std::fs::metadata(path)
        .map_err(|e| ConfigError(format!("token file {}: {e}", path.display())))?;

    check_permissions(&meta, path)?;

    let text = std::fs::read_to_string(path)
        .map_err(|e| ConfigError(format!("token file {}: {e}", path.display())))?;
    let token = text.trim().to_string();

    if token.is_empty() {
        return Err(ConfigError(format!(
            "token file {} is empty",
            path.display()
        )));
    }
    // Shape check only. Whether the credential is *accepted* is the server's
    // business, but a token missing its identifier will produce a 401 that
    // sends the reader hunting for a permissions problem they do not have.
    if !token.contains('!') || !token.contains('=') {
        return Err(ConfigError(format!(
            "token file {} does not look like `user@realm!name=secret`",
            path.display()
        )));
    }
    if token.contains(char::is_whitespace) {
        return Err(ConfigError(format!(
            "token file {} contains whitespace inside the credential",
            path.display()
        )));
    }

    Ok(token)
}

#[cfg(unix)]
fn check_permissions(meta: &std::fs::Metadata, path: &std::path::Path) -> Result<(), ConfigError> {
    use std::os::unix::fs::MetadataExt;
    // The same rule ssh applies to a private key, for the same reason: a
    // credential others can read is a credential others have.
    let mode = meta.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(ConfigError(format!(
            "token file {} is mode {:03o}; it is readable by others. \
             chmod 600 it rather than letting reaper use it",
            path.display(),
            mode
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_permissions(_: &std::fs::Metadata, _: &std::path::Path) -> Result<(), ConfigError> {
    Ok(())
}

#[cfg(test)]
mod placement_config_tests {
    use super::*;

    fn table(extra: &str) -> toml::Value {
        let base = format!(
            r#"
api = "https://pve.example:8006"
node = "bass"
pool = "cal/ephemeral"
id_range = [9100, 9199]
token_file = "/tmp/token"
tls = "insecure"
{extra}
"#
        );
        toml::from_str(&base).expect("the fixture itself parses")
    }

    /// A SITE THAT HAS NEVER HEARD OF POOLING KEEPS THE POOL IT HAD. Absent
    /// placement means the configured node, every storage on it -- which is
    /// the single-node behavior, expressed as a selector rather than as a
    /// special case downstream.
    #[test]
    fn an_absent_placement_defaults_to_the_configured_node() {
        let c = from_table(&table("")).expect("loads");
        assert_eq!(c.placement, vec![Selector::Node("bass".into())]);
    }

    /// cal's three examples, which are the reason a pair is the unit:
    /// a whole node, a named storage on a named node, a storage anywhere.
    #[test]
    fn the_three_shapes_of_selector_all_parse() {
        let c = from_table(&table(
            r#"placement = [
                 { node = "bass" },
                 { node = "mass", storage = "single-bay1" },
                 { storage = "member-vms2" },
               ]"#,
        ))
        .expect("loads");
        assert_eq!(
            c.placement,
            vec![
                Selector::Node("bass".into()),
                Selector::Pair(crate::placement::Pair {
                    node: "mass".into(),
                    storage: "single-bay1".into()
                }),
                Selector::Storage("member-vms2".into()),
            ]
        );
    }

    /// REFUSED AT LOAD, NOT AT THE FIRST SESSION. An entry naming neither
    /// half selects everything the cluster offers, which nobody means to
    /// write, and learning it when a session is wanted is the worst moment.
    #[test]
    fn an_entry_naming_neither_half_is_refused_when_the_config_loads() {
        let e = from_table(&table("placement = [ { } ]")).expect_err("refuses");
        assert!(e.to_string().contains("entry 0"), "names which entry: {e}");
        assert!(e.to_string().contains("neither"), "{e}");
    }

    /// An empty list is a different mistake from an absent key: one says
    /// "nowhere", the other says "here". They must not read alike.
    #[test]
    fn an_empty_placement_list_is_told_apart_from_an_absent_one() {
        let e = from_table(&table("placement = []")).expect_err("refuses");
        assert!(e.to_string().contains("empty list"), "{e}");
        assert!(e.to_string().contains("Remove the key"), "{e}");
        // CONTROL: absent loads, so the refusal above is about the empty list.
        assert!(from_table(&table("")).is_ok());
    }

    /// NO NODE OR STORAGE NAME IS IN THIS TOOL. A site names its own, so a
    /// configuration that mentions neither bass nor mass must work.
    #[test]
    fn a_site_may_name_nodes_this_tool_has_never_heard_of() {
        let c = from_table(&table(
            r#"placement = [ { node = "chamrox", storage = "nvme0" } ]"#,
        ))
        .expect("loads");
        assert_eq!(
            c.placement,
            vec![Selector::Pair(crate::placement::Pair {
                node: "chamrox".into(),
                storage: "nvme0".into()
            })]
        );
    }

    #[test]
    fn an_unknown_key_inside_a_placement_entry_is_refused() {
        let e = from_table(&table(r#"placement = [ { nodes = "bass" } ]"#)).expect_err("refuses");
        assert!(e.to_string().contains("placement"), "{e}");
    }
}

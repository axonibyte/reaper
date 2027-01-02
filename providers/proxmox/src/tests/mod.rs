//! Provider tests, driven against a stand-in API over loopback.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reaper_core::provider::{
    CloneMode, CreateRequest, MachineRef, Provider, ProviderError, Unwatched,
};
use serde_json::json;

use super::*;
use crate::config::{Config, Tls};
use crate::ids::IdRange;
use crate::mock::{MockPve, Vm};

const NODE: &str = "somenode";
const POOL: &str = "a/pool";

fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

fn provider_for(pve: &MockPve) -> Proxmox {
    let config = Config {
        api: pve.url(),
        node: NODE.to_string(),
        // What from_table builds when no placement is configured: the
        // configured pair, so the harness exercises the default a site gets.
        placement: vec![crate::placement::Selector::Pair(crate::placement::Pair {
            node: NODE.to_string(),
            storage: "some-storage".to_string(),
        })],
        pool: POOL.to_string(),
        ids: IdRange::new(9000, 9099).unwrap(),
        token_file: "/dev/null".into(),
        data_storage: Some("some-storage".to_string()),
        data_bus: "virtio1".to_string(),
        min_free_gb: 10,
        tls: Tls::Insecure,
        task_timeout: Duration::from_secs(2),
        sweep_within: Duration::from_secs(900),
        request_timeout: Duration::from_secs(5),
        clone_mode: CloneMode::Auto,
    };
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");
    p.set_poll_interval(Duration::from_millis(5));
    p
}

/// A mock holding one template, which is what a session is cloned from.
fn pve_with_template() -> MockPve {
    let pve = MockPve::start();
    pve.with_state(|s| {
        s.vms.insert(
            9000,
            Vm {
                name: "stub-template".into(),
                template: true,
                pool: POOL.into(),
                cores: Some(1),
                memory: Some(512),
                ..Vm::default()
            },
        );
    });
    pve
}

fn request(name: &str, expires: u64) -> CreateRequest {
    CreateRequest {
        name: name.to_string(),
        template: "9000".to_string(),
        cores: Some(4),
        ram_gb: Some(8),
        data_disk_gb: Some(64),
        expires_at: at(expires),
        clone_mode: CloneMode::Auto,
    }
}

// --- identifiers the listing cannot see ------------------------------------
//
// Found live, gating a release: an expired session was forgotten, and every
// later `up` for that project failed with
//
//     api error 500: /nodes/<node>/qemu/9001/clone:
//     unable to create VM 9000: config file already exists
//
// -- a configuration sitting on the node that `/cluster/resources` did not
// report, so `free_id` handed it out and the clone collided with it. The
// project's pre-deploy gate was unavailable until somebody intervened.

#[test]
fn an_identifier_the_listing_cannot_see_is_stepped_over_rather_than_fatal() {
    let pve = pve_with_template();
    // 9001 exists on the node and is missing from the listing, exactly as the
    // leftover was. It is the identifier free_id would otherwise choose first.
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "a-leftover".into(),
                pool: POOL.into(),
                ..Vm::default()
            },
        );
    });
    pve.hide_from_listing(9001);

    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("a leftover configuration must cost this session an identifier, not the session");

    assert_eq!(
        m.as_str(),
        "9002",
        "the collision should have moved allocation on to the next identifier"
    );
    assert!(
        pve.vm(9001).is_some(),
        "the leftover belongs to somebody: a failed clone must never license destroying it"
    );
    assert_eq!(
        pve.vm(9001).map(|v| v.name),
        Some("a-leftover".to_string()),
        "and it must be untouched, not merely present"
    );
}

#[test]
fn a_leftover_is_never_destroyed_on_the_strength_of_our_own_failed_clone() {
    // The sharp edge in the fix above. Before it, any clone failure ran the
    // cleanup path -- which for a collision means destroying a machine that
    // was already there and is not ours. The tags prove identity: a destroy
    // and re-clone would lose them.
    let pve = pve_with_template();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "somebody-elses".into(),
                tags: "expires-4102444800".into(),
                running: true,
                pool: "another/pool".into(),
                ..Vm::default()
            },
        );
    });
    pve.hide_from_listing(9001);

    let p = provider_for(&pve);
    p.create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");

    let leftover = pve.vm(9001).expect("the machine that was already there");
    assert_eq!(leftover.name, "somebody-elses");
    assert_eq!(leftover.tags, "expires-4102444800");
    assert!(leftover.running, "it was not even stopped");
    let calls = pve.calls();
    assert!(
        !calls
            .iter()
            .any(|(method, path)| method == "DELETE" && path.contains("/qemu/9001")),
        "nothing may delete 9001: {calls:?}"
    );
}

#[test]
fn a_range_full_of_leftovers_is_refused_with_the_identifiers_named() {
    // One or two are leftovers. A wall of them is something else allocating in
    // this range, and walking a hundred identifiers to discover that would be
    // slow and unreadable. The refusal has to name what it stepped over, or
    // the person who has to clear them has nothing to go on.
    let pve = pve_with_template();
    pve.with_state(|s| {
        for id in 9001..=9099 {
            s.vms.insert(
                id,
                Vm {
                    name: format!("leftover-{id}"),
                    pool: POOL.into(),
                    ..Vm::default()
                },
            );
            s.hidden_from_listing.push(id);
        }
    });

    let p = provider_for(&pve);
    let Err(e) = p.create(&request("a-session", 1_700_000_000), &Unwatched) else {
        panic!("a range that is entirely leftovers cannot produce a session");
    };
    let text = e.to_string();
    assert!(
        text.contains("9001"),
        "the identifiers must be named: {text}"
    );
    assert!(
        text.contains("9008"),
        "all of them, not just the first: {text}"
    );
}

#[test]
fn a_listing_that_cannot_be_read_is_not_an_empty_cluster() {
    // Read as "nothing exists", an unreadable listing hands out the lowest
    // identifier in the range -- which on a busy cluster is the one most
    // likely to be taken -- and reports every live machine gone.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    pve.listing_unreadable(true);

    let Err(e) = p.list() else {
        panic!("a listing that is not a list must not read as an empty cluster");
    };
    assert!(
        e.to_string().contains("not a list"),
        "and it must say what went wrong: {e}"
    );

    let Err(e) = p.create(&request("a-session", 1_700_000_000), &Unwatched) else {
        panic!("nothing may be allocated against a listing that could not be read");
    };
    assert!(e.to_string().contains("not a list"), "{e}");
    let calls = pve.calls();
    assert!(
        !calls
            .iter()
            .any(|(m, path)| m == "POST" && path.contains("/clone")),
        "and the refusal must come before the clone: {calls:?}"
    );
}

#[test]
fn an_unreadable_listing_is_never_proof_that_a_machine_is_gone() {
    // The severe one. A pool-scoped token answers a per-VM route for a machine
    // it cannot see with 403, not 404, so "gone" is only ever concluded by
    // consulting the listing. If that listing is unreadable and gets read as
    // empty, `down` reports "already gone; forgotten" and drops the session
    // record -- while the machine, if it is really there, is left with nobody
    // to destroy it.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    pve.listing_unreadable(true);

    match p.destroy(&MachineRef::new("9001")) {
        Err(ProviderError::NotFound(_)) => {
            panic!("a refusal plus an unreadable listing is not evidence of absence")
        }
        Err(e) => assert!(
            e.to_string().contains("not a list"),
            "and it must say why it could not tell: {e}"
        ),
        Ok(()) => panic!("nothing existed to destroy"),
    }
}

// --- creation --------------------------------------------------------------

#[test]
fn creating_clones_the_template_and_tags_it_with_an_expiry() {
    let pve = pve_with_template();
    let p = provider_for(&pve);

    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");
    let id: u32 = m.as_str().parse().expect("numeric identifier");
    assert!((9000..=9099).contains(&id));
    assert_ne!(id, 9000, "must not reuse the template's own identifier");

    let vm = pve.vm(id).expect("the machine exists");
    assert_eq!(tags::expiry_of(&vm.tags), Some(at(1_700_000_000)));
    assert_eq!(vm.pool, POOL, "must be placed in the pool");
    assert_eq!(vm.cores, Some(4));
    assert_eq!(vm.memory, Some(8 * 1024), "memory is set in megabytes");
}

#[test]
fn creating_tags_before_starting_and_does_not_start_at_all() {
    // The order is the invariant: a machine must never exist un-expiring, and
    // starting is somebody else's decision.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .unwrap();

    let calls = pve.calls();
    let clone_at = calls
        .iter()
        .position(|(_, p)| p.contains("/clone"))
        .expect("cloned");
    // The *write*, specifically. Reading the template's configuration to see
    // what a session will cost is also a /config request, and it happens first.
    let tagged_at = calls
        .iter()
        .position(|(m, p)| m == "PUT" && p.ends_with("/config"))
        .expect("tagged");
    assert!(clone_at < tagged_at, "tagged before cloning? {calls:?}");
    assert!(
        !calls.iter().any(|(_, p)| p.contains("/status/start")),
        "create must not start the machine: {calls:?}"
    );
    assert!(!pve.vm(m.as_str().parse().unwrap()).unwrap().running);
}

#[test]
fn a_machine_that_cannot_be_given_an_expiry_is_destroyed_rather_than_leaked() {
    // An untagged machine is the one state nothing will ever collect. We know
    // its identifier, so leaving it would be carelessness rather than caution.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    pve.with_state(|s| s.reject_config_writes = true);

    let e = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .unwrap_err();
    assert!(e.to_string().contains("has been destroyed"), "{e}");

    let leftovers: Vec<u32> =
        pve.with_state(|s| s.vms.keys().copied().filter(|id| *id != 9000).collect());
    assert!(leftovers.is_empty(), "leaked machines: {leftovers:?}");
}

#[test]
fn a_template_outside_the_permitted_range_is_refused_before_any_request() {
    let pve = MockPve::start();
    let p = provider_for(&pve);
    let mut req = request("a-session", 1);
    // The sweeper's own machine. Cloning from it would be as wrong as
    // destroying it.
    req.template = "8100".into();

    let e = p.create(&req, &Unwatched).unwrap_err();
    assert!(matches!(e, ProviderError::Refused(_)), "{e}");
    assert_eq!(pve.request_count(), 0, "refusal must precede the network");
}

#[test]
fn creating_when_every_identifier_is_taken_is_refused_clearly() {
    let pve = pve_with_template();
    pve.with_state(|s| {
        for id in 9001..=9099 {
            s.vms.insert(
                id,
                Vm {
                    name: format!("busy-{id}"),
                    pool: POOL.into(),
                    ..Vm::default()
                },
            );
        }
    });
    let p = provider_for(&pve);

    let e = p.create(&request("a-session", 1), &Unwatched).unwrap_err();
    assert!(e.to_string().contains("in use"), "{e}");
}

// --- the range guard -------------------------------------------------------

#[test]
fn every_operation_refuses_an_out_of_range_machine_before_the_network() {
    // The claim the guard makes is not "the API will say no" but "we never
    // ask". Asserting the request count is what proves it.
    let pve = MockPve::start();
    let p = provider_for(&pve);
    let outsider = MachineRef::new("8100");

    let outcomes: Vec<(&str, std::result::Result<(), ProviderError>)> = vec![
        ("set_expiry", p.set_expiry(&outsider, at(1))),
        ("start", p.start(&outsider)),
        ("stop", p.stop(&outsider)),
        ("destroy", p.destroy(&outsider)),
        ("address", p.address(&outsider).map(|_| ())),
    ];

    for (verb, outcome) in outcomes {
        let e = outcome.expect_err("{verb} should refuse");
        assert!(matches!(e, ProviderError::Refused(_)), "{verb}: {e}");
    }
    assert_eq!(pve.request_count(), 0, "no verb may contact the API first");
}

// --- expiry ----------------------------------------------------------------

#[test]
fn moving_an_expiry_preserves_tags_this_project_did_not_write() {
    // This is a shared cluster. Replacing the whole tag string would discard
    // somebody else's tags invisibly.
    let pve = MockPve::start();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "a-session".into(),
                tags: "somebody-elses;expires-1;ephemeral".into(),
                pool: POOL.into(),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);

    p.set_expiry(&MachineRef::new("9001"), at(1_700_000_000))
        .unwrap();

    let tags = tags::split(&pve.vm(9001).unwrap().tags)
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert!(tags.contains(&"somebody-elses".to_string()), "{tags:?}");
    assert!(tags.contains(&"ephemeral".to_string()), "{tags:?}");
    assert!(tags.contains(&"expires-1700000000".to_string()), "{tags:?}");
    assert!(
        !tags.contains(&"expires-1".to_string()),
        "stale expiry kept: {tags:?}"
    );
}

// --- listing ---------------------------------------------------------------

#[test]
fn listing_reports_only_this_providers_machines() {
    let pve = pve_with_template();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "mine".into(),
                tags: "expires-1700000000".into(),
                running: true,
                pool: POOL.into(),
                ..Vm::default()
            },
        );
        // In range but another pool: not ours.
        s.vms.insert(
            9002,
            Vm {
                name: "another-tenant".into(),
                pool: "someone/else".into(),
                ..Vm::default()
            },
        );
        // In our pool but outside the range: not ours either.
        s.vms.insert(
            8100,
            Vm {
                name: "the-sweeper".into(),
                pool: POOL.into(),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);

    let listed = p.list().unwrap();
    let names: Vec<&str> = listed.iter().map(|m| m.name.as_str()).collect();

    assert_eq!(names, vec!["mine"], "listed: {names:?}");
    assert_eq!(listed[0].expires_at, Some(at(1_700_000_000)));
    assert!(listed[0].running);
    // The template is what sessions are made from, not a session.
    assert!(!names.contains(&"stub-template"));
}

#[test]
fn a_machine_with_no_expiry_is_listed_with_none_rather_than_skipped() {
    // It is not a machine with plenty of time left; it is one nothing will
    // collect, and hiding it would hide the problem.
    let pve = MockPve::start();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "untagged".into(),
                pool: POOL.into(),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);

    let listed = p.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].expires_at, None);
}

// --- lifecycle -------------------------------------------------------------

#[test]
fn starting_stopping_and_destroying_do_what_they_say() {
    let pve = MockPve::start();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "a-session".into(),
                pool: POOL.into(),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);
    let m = MachineRef::new("9001");

    p.start(&m).unwrap();
    assert!(pve.vm(9001).unwrap().running);
    p.stop(&m).unwrap();
    assert!(!pve.vm(9001).unwrap().running);
    p.destroy(&m).unwrap();
    assert!(pve.vm(9001).is_none());
}

// --- tasks -----------------------------------------------------------------

#[test]
fn a_failed_task_is_reported_with_the_reason_the_api_gave() {
    let pve = pve_with_template();
    pve.with_state(|s| s.next_task_fails = Some("storage is full".into()));
    let p = provider_for(&pve);

    let e = p.create(&request("a-session", 1), &Unwatched).unwrap_err();
    assert!(e.to_string().contains("storage is full"), "{e}");
}

#[test]
fn a_task_that_never_finishes_times_out_and_destroys_nothing() {
    // A timeout means the outcome is unknown. Cleaning up on a guess is how
    // you destroy somebody else's machine; the expiry tag covers this instead.
    let pve = MockPve::start();
    pve.with_state(|s| {
        s.tasks_never_finish = true;
        s.vms.insert(
            9001,
            Vm {
                name: "a-session".into(),
                pool: POOL.into(),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);

    let e = p.start(&MachineRef::new("9001")).unwrap_err();
    assert!(matches!(e, ProviderError::OutcomeUnknown { .. }), "{e}");
    assert!(
        pve.vm(9001).is_some(),
        "a timeout must not destroy anything"
    );
    assert!(
        !pve.paths().iter().any(|p| p.starts_with("DELETE")),
        "nothing may be deleted on a timeout"
    );
}

// --- addresses -------------------------------------------------------------

#[test]
fn an_address_is_none_until_the_guest_agent_answers() {
    let pve = MockPve::start();
    pve.with_state(|s| {
        s.agent_unavailable = true;
        s.vms.insert(
            9001,
            Vm {
                name: "a-session".into(),
                pool: POOL.into(),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);

    // Not an error: this is the ordinary state of a machine that has only just
    // been started.
    assert_eq!(p.address(&MachineRef::new("9001")).unwrap(), None);
}

#[test]
fn loopback_and_link_local_addresses_are_skipped() {
    let pve = MockPve::start();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "a-session".into(),
                pool: POOL.into(),
                running: true,
                ..Vm::default()
            },
        );
        s.agent_interfaces = Some(json!([
            {"name": "lo", "ip-addresses": [
                {"ip-address": "127.0.0.1", "ip-address-type": "ipv4"},
                {"ip-address": "::1", "ip-address-type": "ipv6"}
            ]},
            {"name": "eth0", "ip-addresses": [
                {"ip-address": "169.254.3.4", "ip-address-type": "ipv4"},
                {"ip-address": "fe80::1", "ip-address-type": "ipv6"},
                {"ip-address": "192.0.2.25", "ip-address-type": "ipv4"}
            ]}
        ]));
    });
    let p = provider_for(&pve);

    // Every address here is one a machine really has; only one is reachable.
    assert_eq!(
        p.address(&MachineRef::new("9001")).unwrap(),
        Some("192.0.2.25".parse().unwrap())
    );
}

#[test]
fn an_ipv4_address_is_preferred_over_ipv6() {
    let pve = MockPve::start();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "a-session".into(),
                pool: POOL.into(),
                running: true,
                ..Vm::default()
            },
        );
        s.agent_interfaces = Some(json!([
            {"name": "eth0", "ip-addresses": [
                {"ip-address": "2001:db8::5", "ip-address-type": "ipv6"},
                {"ip-address": "192.0.2.25", "ip-address-type": "ipv4"}
            ]}
        ]));
    });
    let p = provider_for(&pve);
    assert_eq!(
        p.address(&MachineRef::new("9001")).unwrap(),
        Some("192.0.2.25".parse().unwrap())
    );
}

// --- authentication --------------------------------------------------------

#[test]
fn a_rejected_credential_says_so_rather_than_looking_like_a_bug() {
    let pve = MockPve::start();
    pve.with_state(|s| s.unauthorized = true);
    let p = provider_for(&pve);

    let e = p.list().unwrap_err();
    assert!(matches!(e, ProviderError::Unauthorized(_)), "{e}");
}

#[test]
fn the_token_is_sent_on_every_request() {
    // The mock answers 401 when the header is missing, so a green suite is
    // itself the assertion -- but say it out loud, because a change that
    // dropped the header would otherwise show up as a confusing 401 much later.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    p.list().expect("authorized");
    assert!(pve.request_count() > 0);
}

// --- names -----------------------------------------------------------------

#[test]
fn session_names_are_bent_into_something_the_api_accepts() {
    // Rather than reject a name a person chose.
    assert_eq!(
        sanitize_name("my-project/some-os 26.04"),
        "my-project-some-os-26-04"
    );
    assert_eq!(sanitize_name("UPPER_case"), "upper-case");
    assert_eq!(sanitize_name("---"), "reaper");
    assert_eq!(sanitize_name(""), "reaper");
    assert!(sanitize_name(&"x".repeat(200)).len() <= 63);
    assert!(!sanitize_name(&format!("{}-", "x".repeat(62))).ends_with('-'));
}

#[test]
fn identifier_allocation_avoids_machines_this_provider_cannot_see() {
    // Identifiers are cluster-wide. A template, and a machine belonging to
    // another pool, both occupy one -- and `list` hides both. Allocating from
    // the filtered view would collide with something already there.
    let pve = pve_with_template();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "another-tenant".into(),
                pool: "someone/else".into(),
                ..Vm::default()
            },
        );
        s.vms.insert(
            9002,
            Vm {
                name: "another-template".into(),
                template: true,
                pool: "someone/else".into(),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);

    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("create");
    let id: u32 = m.as_str().parse().unwrap();
    assert_eq!(
        id, 9003,
        "should skip 9000 (template), 9001 and 9002; got {id}"
    );
}

// --- configuration ---------------------------------------------------------

fn table(body: &str) -> toml::Value {
    toml::from_str(body).expect("test table parses")
}

const BASE: &str = r#"
node = "somenode"
pool = "a/pool"
id_range = [9000, 9099]
token_file = "/dev/null"
data_storage = "some-storage"
"#;

fn with(extra: &str) -> std::result::Result<Config, crate::config::ConfigError> {
    crate::config::from_table(&table(&format!("{BASE}{extra}")))
}

#[test]
fn https_endpoints_are_accepted() {
    assert!(with("api = \"https://node.example:8006\"\ntls = \"webpki\"\n").is_ok());
}

#[test]
fn plain_http_to_another_machine_is_refused() {
    // The token travels in a header. Over plaintext to another host that is
    // simply giving it away.
    for host in ["node.example", "192.0.2.10", "[2001:db8::1]"] {
        let e = with(&format!("api = \"http://{host}:8006\"\ntls = \"webpki\"\n"))
            .expect_err("{host} should be refused");
        assert!(e.to_string().contains("clear text"), "{host}: {e}");
    }
}

#[test]
fn plain_http_to_loopback_is_allowed() {
    // Nothing leaves the machine. This is also what lets the suite drive the
    // real client against a local server rather than a stub.
    for host in ["127.0.0.1", "localhost", "[::1]"] {
        assert!(
            with(&format!("api = \"http://{host}:8006\"\ntls = \"webpki\"\n")).is_ok(),
            "{host} should be allowed"
        );
    }
}

#[test]
fn a_missing_or_unknown_scheme_is_refused() {
    assert!(with("api = \"node.example:8006\"\ntls = \"webpki\"\n").is_err());
    assert!(with("api = \"ftp://node.example\"\ntls = \"webpki\"\n").is_err());
}

#[test]
fn ca_file_verification_needs_a_ca_file() {
    let e = with("api = \"https://n\"\ntls = \"ca-file\"\n").expect_err("should refuse");
    assert!(e.to_string().contains("no [proxmox].ca_file"), "{e}");
}

#[test]
fn a_ca_file_nothing_reads_is_refused() {
    // Otherwise a person believes their traffic is verified when it is not,
    // which is the most expensive way to be wrong here.
    let e = with("api = \"https://n\"\ntls = \"insecure\"\nca_file = \"/tmp/ca.pem\"\n")
        .expect_err("should refuse");
    assert!(e.to_string().contains("does not use it"), "{e}");
}

#[test]
fn an_unknown_tls_mode_is_refused_rather_than_defaulted() {
    // Silently falling back to either extreme would be wrong: to verification,
    // and nothing works; to none, and nothing is safe.
    let e = with("api = \"https://n\"\ntls = \"maybe\"\n").expect_err("should refuse");
    assert!(e.to_string().contains("webpki"), "{e}");
}

#[test]
fn an_empty_pool_is_refused_with_a_reason() {
    let t = table("api = \"https://n\"\nnode = \"n\"\npool = \"\"\nid_range = [9000, 9099]\ntoken_file = \"/dev/null\"\ndata_storage = \"s\"\ntls = \"webpki\"\n");
    let e = crate::config::from_table(&t).expect_err("should refuse");
    assert!(e.to_string().contains("must be placed"), "{e}");
}

#[test]
fn an_unknown_key_in_the_provider_table_is_refused() {
    let e = with("api = \"https://n\"\ntls = \"webpki\"\nnodee = \"typo\"\n")
        .expect_err("should refuse");
    assert!(e.to_string().contains("proxmox"), "{e}");
}

// --- the token file --------------------------------------------------------

/// A credential file that removes itself, however the test ends.
///
/// Deref so it stands in for a path at every call site. Drop rather than a
/// tidy-up at the end of a test, because a panicking test never reaches the
/// tidy-up -- which is how this suite came to leave hundreds of directories
/// in /tmp.
struct TokenFile(std::path::PathBuf);

impl std::ops::Deref for TokenFile {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl AsRef<std::path::Path> for TokenFile {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TokenFile {
    fn drop(&mut self) {
        if let Some(dir) = self.0.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn token_file(name: &str, contents: &str, mode: u32) -> TokenFile {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("reaper-token-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("token");
    std::fs::write(&path, contents).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    TokenFile(path)
}

#[test]
fn a_token_others_can_read_is_refused() {
    // The same rule ssh applies to a private key, for the same reason.
    for mode in [0o644, 0o640, 0o604, 0o666] {
        let p = token_file(&format!("mode{mode:o}"), "cal@pve!x=secret", mode);
        let e = crate::config::read_token(&p).expect_err("mode {mode:o} should be refused");
        assert!(
            e.to_string().contains("readable by others"),
            "{mode:o}: {e}"
        );
    }
}

#[test]
fn a_token_only_its_owner_can_read_is_accepted() {
    let p = token_file("ok", "cal@pve!harness=s3cret\n", 0o600);
    assert_eq!(
        crate::config::read_token(&p).unwrap(),
        "cal@pve!harness=s3cret"
    );
}

#[test]
fn a_token_that_is_not_shaped_like_a_credential_is_refused() {
    // A token missing its identifier produces a 401 that sends the reader
    // hunting for a permissions problem they do not have.
    for (label, body) in [
        ("empty", ""),
        ("blank", " \n"),
        ("no bang", "cal@pve=secret"),
        ("no equals", "cal@pve!harness"),
        ("internal space", "cal@pve!harness= secret"),
    ] {
        let p = token_file(label, body, 0o600);
        assert!(
            crate::config::read_token(&p).is_err(),
            "{label} should be refused"
        );
    }
}

// --- the session's disk ----------------------------------------------------

#[test]
fn a_blank_disk_is_attached_at_the_requested_size() {
    // Attached rather than carried by the template: where cloning is a
    // byte-for-byte copy, a template disk is copied in full every session.
    let pve = pve_with_template();
    let p = provider_for(&pve);

    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("create");
    let disks = pve.attached_disks(m.as_str());

    assert_eq!(
        disks.get("virtio1").map(String::as_str),
        Some("some-storage:64"),
        "attached: {disks:?}"
    );
}

#[test]
fn the_guards_are_written_first_and_the_disk_in_a_call_of_its_own() {
    // THE PREMISE THIS REPLACES WAS BACKWARDS. It read: "a separate call
    // would widen the window in which the machine exists without a tag", and
    // so the disk shared the guards' call. Sharing does not shorten that
    // window -- it makes the window's END depend on the disk succeeding.
    // Proxmox applies a config PUT atomically, so an allocation failure took
    // the tag and the cleared protection down with it. That is machine 9012.
    //
    // Split, the window ends on a call that touches no storage, which is
    // strictly sooner. Two writes is the correct count, and their ORDER is
    // the property.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    p.create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");

    // Writes only. Reading the template's configuration to price the session
    // is a /config request too, and it is not what this is counting.
    //
    // THREE WRITES SINCE #35, not two, and the order is still the property:
    // protection cleared ALONE, then the tag (with the resources), then the
    // disk. Protection travels first and alone because it is the flag that
    // makes any later failure unrecoverable -- machine 9005 was left
    // untagged AND protected when one combined write failed.
    let bodies = pve.config_bodies();
    assert_eq!(
        bodies.len(),
        3,
        "protection, then the tag, then the disk: {bodies:?}"
    );
    assert!(
        bodies[0].contains("protection") && !bodies[0].contains("tags"),
        "the first write clears protection and carries nothing else: {bodies:?}"
    );
    assert!(
        bodies[1].contains("tags") && !bodies[1].contains("protection"),
        "the second write carries the tag, not the protection flag: {bodies:?}"
    );
    assert!(
        !(bodies[1].contains("virtio") || bodies[1].contains("scsi")),
        "the disk must not ride with the guards: {bodies:?}"
    );
    assert!(
        bodies[2].contains("virtio") || bodies[2].contains("scsi"),
        "the third write carries the disk: {bodies:?}"
    );
}

/// ISSUE #35, SECOND SHAPE: a create that passed the clone and never got its
/// tag. Machine 9005, 2026-12-31 05:08Z. Under the old single PUT the tag and
/// the protection clear failed together, so the cleanup destroy met
/// "protection mode enabled", `down` met the same 500, and the sweeper could
/// not take an untagged machine. A human cleared it.
///
/// Now the protection clear lands first and alone, so when the tag write
/// fails the machine is UNPROTECTED and the cleanup destroy works.
#[test]
fn a_tag_write_that_fails_after_the_clone_leaves_no_protected_orphan() {
    let pve = pve_with_template();
    pve.protect("9000");
    pve.reject_tag_writes(true);
    let p = provider_for(&pve);
    let e = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect_err("the tag write is refused");
    assert!(
        e.to_string().contains("has been destroyed"),
        "the cleanup must succeed now that protection was cleared first: {e}"
    );
    let leftovers: Vec<u32> =
        pve.with_state(|s| s.vms.keys().copied().filter(|id| *id != 9000).collect());
    assert!(
        leftovers.is_empty(),
        "a protected orphan was left behind: {leftovers:?}"
    );
    assert!(
        pve.is_protected("9000"),
        "and the template keeps its protection"
    );
}

/// When even the protection clear is refused, the machine CANNOT be destroyed
/// by this program, and the error says so by name rather than reporting a
/// generic cleanup failure. That is the one crash state a human must undo.
#[test]
fn a_protection_clear_that_fails_names_the_hand_fix() {
    let pve = pve_with_template();
    pve.protect("9000");
    pve.with_state(|s| s.reject_config_writes = true);
    let p = provider_for(&pve);
    let e = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect_err("every config write is refused");
    let text = e.to_string();
    assert!(
        text.contains("PROTECTED") && text.contains("--protection 0"),
        "the operator has to be told the machine is protected and how to clear it: {text}"
    );
    assert!(
        pve.machine_named("a-session").is_some(),
        "and the machine is honestly still there, since nothing could destroy it"
    );
}

/// `destroy` CLEARS PROTECTION BEFORE DELETING. The other half of #35: `down`
/// on any of the three crash states -- untagged+protected, tagged+protected,
/// tagged+clear -- must finish the job, so the clear happens in destroy itself
/// and not only in create's happy path.
#[test]
fn destroy_clears_protection_before_it_deletes() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");
    // The machine ends up protected after the fact -- as 9005 and 9006 were.
    pve.protect(m.as_str());
    assert!(pve.is_protected(m.as_str()));

    let before = pve.calls().len();
    p.destroy(&m)
        .expect("a protected machine can be destroyed by this program now");
    let after: Vec<(String, String)> = pve.calls().into_iter().skip(before).collect();
    let clear = after
        .iter()
        .position(|(method, path)| method == "PUT" && path.contains("/config"))
        .expect("protection is cleared");
    let delete = after
        .iter()
        .position(|(method, _)| method == "DELETE")
        .expect("and then the machine is deleted");
    assert!(
        clear < delete,
        "the clear must precede the delete, or the delete meets the 500: {after:?}"
    );
    assert!(pve.machine_named("a-session").is_none(), "gone");
}

#[test]
fn a_template_that_carries_its_own_disk_gets_no_second_one() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let mut req = request("a-session", 1);
    req.data_disk_gb = None;

    let m = p.create(&req, &Unwatched).expect("create");
    assert!(
        pve.attached_disks(m.as_str()).is_empty(),
        "nothing should have been attached"
    );
}

#[test]
fn a_disk_with_no_data_storage_goes_on_the_chosen_pairs_storage() {
    // This test used to assert a refusal: "a session disk was requested but
    // data_storage is not set, so there is nowhere to put it". There was
    // always somewhere -- the disk is made on the pair the chooser picked,
    // beside the clone it serves -- and the gate demanded a value the disk
    // never used (#34). Under a node selector and no data_storage the disk
    // lands on whichever of the node's storages the clone went to.
    let pve = pve_with_template();
    let mut config = Config {
        placement: vec![crate::placement::Selector::Node(NODE.into())],
        api: pve.url(),
        node: NODE.to_string(),
        pool: POOL.to_string(),
        ids: IdRange::new(9000, 9099).unwrap(),
        token_file: "/dev/null".into(),
        data_storage: None,
        data_bus: "virtio1".to_string(),
        min_free_gb: 10,
        tls: Tls::Insecure,
        task_timeout: Duration::from_secs(2),
        sweep_within: Duration::from_secs(900),
        request_timeout: Duration::from_secs(5),
        clone_mode: CloneMode::Auto,
    };
    config.data_storage = None;
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).unwrap();
    p.set_poll_interval(Duration::from_millis(5));

    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("a node selector names every storage the node offers, so the disk has a place");
    let boot = pve
        .boot_storage(m.as_str())
        .expect("the clone was told its storage");
    let disks = pve.attached_disks(m.as_str());
    let spec = disks.get("virtio1").map(String::as_str).unwrap_or_default();
    assert!(
        spec.starts_with(&format!("{boot}:64")),
        "the session disk sits beside the clone on {boot}: {spec:?}"
    );
}

#[test]
fn the_disk_slot_is_configurable() {
    // Templates boot from virtio0 here, but a site whose templates differ
    // should not have to patch the provider.
    //
    // The storage is named "some-storage" rather than "s" because placement
    // now refuses a storage the cluster does not offer, and "s" was never a
    // real one. That refusal is the improvement -- a typo in data_storage
    // used to reach the hypervisor -- and this arm is about the BUS, so it
    // names a storage that exists and keeps its own subject.
    let pve = pve_with_template();
    let mut config = crate::config::from_table(&table(&format!(
        "{}\nnode = \"{NODE}\"\npool = \"{POOL}\"\nid_range = [9000, 9099]\n\
         token_file = \"/dev/null\"\ndata_storage = \"some-storage\"\ndata_bus = \"scsi3\"\ntls = \"insecure\"\n",
        format_args!("api = \"{}\"", pve.url())
    )))
    .expect("config");
    config.task_timeout = Duration::from_secs(2);
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).unwrap();
    p.set_poll_interval(Duration::from_millis(5));

    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("create");
    let disks = pve.attached_disks(m.as_str());
    assert_eq!(
        disks.get("scsi3").map(String::as_str),
        Some("some-storage:64"),
        "{disks:?}"
    );
}

#[test]
fn destroying_also_clears_disks_a_failed_create_could_have_left() {
    // Parity with the sweeper, which has always destroyed this way. The two
    // should not disagree about what destroying a machine means.
    let pve = MockPve::start();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "a-session".into(),
                pool: POOL.into(),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);

    p.destroy(&MachineRef::new("9001")).unwrap();

    let paths = pve.paths();
    let deletes: Vec<&String> = paths.iter().filter(|p| p.contains("/qemu/9001")).collect();
    assert!(
        deletes
            .iter()
            .any(|p| p.contains("destroy-unreferenced-disks=1")),
        "unreferenced disks must be cleared too: {deletes:?}"
    );
    assert!(pve.vm(9001).is_none(), "the machine should be gone");
}

// --- protection ------------------------------------------------------------

#[test]
fn a_session_is_destroyable_even_though_its_template_is_protected() {
    // Proxmox copies the protection flag to clones, and templates are rightly
    // protected. Left inherited, a session could never be destroyed -- not by
    // down, not by the sweeper. This is the whole design failing quietly.
    let pve = pve_with_template();
    pve.protect("9000");
    let p = provider_for(&pve);

    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("create");
    assert!(
        !pve.is_protected(m.as_str()),
        "the session inherited protection and could never be destroyed"
    );

    p.destroy(&m).expect("a session must always be destroyable");
    assert!(pve.vm(m.as_str().parse().unwrap()).is_none());
}

#[test]
fn protection_is_cleared_before_the_machine_is_ever_started() {
    // In the same call as the expiry: a window in which a session is both
    // running and undeletable is a window in which the sweeper is powerless.
    let pve = pve_with_template();
    pve.protect("9000");
    let p = provider_for(&pve);
    p.create(&request("a-session", 1), &Unwatched)
        .expect("create");

    let paths = pve.paths();
    let config_at = pve
        .calls()
        .iter()
        .position(|(m, p)| m == "PUT" && p.ends_with("/config"))
        .expect("configured");
    let started = paths.iter().position(|x| x.contains("/status/start"));
    assert!(
        started.is_none(),
        "create must not start the machine: {paths:?}"
    );
    // The guards go on in ONE call, and it is the FIRST config write. They
    // used to share that call with the session disk; see
    // `a_disk_that_cannot_be_allocated_leaves_a_collectable_machine` for the
    // machine that cost us.
    let configs: Vec<_> = pve
        .calls()
        .iter()
        .filter(|(m, p)| m == "PUT" && p.ends_with("/config"))
        .cloned()
        .collect();
    assert!(
        !configs.is_empty(),
        "the guards must be written at all: {paths:?}"
    );
    assert!(config_at > 0);
}

#[test]
fn a_disk_that_cannot_be_allocated_leaves_a_collectable_machine() {
    // MACHINE 9012, REPRODUCED. The session disk used to ride in the same
    // config PUT as the expiry tag and protection=0. Proxmox applies that PUT
    // atomically, so when lvcreate ran out of extents the tag and the cleared
    // protection went down with the disk -- leaving a machine that was
    // untagged, so the sweeper never reported it, and still protected, so the
    // cleanup destroy was refused. It had to be removed by hand.
    let pve = pve_with_template();
    pve.protect("9000");
    // The storage reports plenty of room and the allocation fails anyway,
    // which is what 9012 did: reaper's own pre-flight check passed on the
    // reported figure, and lvcreate then ran out of extents. A check is not
    // the operation.
    pve.disk_allocation_fails(true);
    let p = provider_for(&pve);

    let mut req = request("a-session", 1);
    req.data_disk_gb = Some(64);
    let err = p
        .create(&req, &Unwatched)
        .expect_err("the disk cannot be allocated");

    // The failure is reported as the disk's, not as a missing expiry: the
    // expiry went on fine, and sending someone to look at tagging would be
    // sending them to the wrong half.
    let text = err.to_string();
    assert!(
        text.contains("session disk") && text.contains("insufficient free space"),
        "the refusal must name the disk and the cause: {text}"
    );

    // AND THE MACHINE IS GONE, because the guards landed before the disk was
    // attempted: protection was already cleared, so the cleanup destroy
    // worked. Under the old ordering this destroy was refused.
    assert!(
        pve.machine_named("a-session").is_none(),
        "an unattachable disk must not leave a machine behind"
    );
}

#[test]
fn the_guards_are_written_before_the_disk_is_attempted() {
    // The ordering IS the fix, so it is asserted directly rather than only
    // through its consequence. Two config writes: the guards, then the disk.
    let pve = pve_with_template();
    pve.protect("9000");
    let p = provider_for(&pve);

    let mut req = request("a-session", 1);
    req.data_disk_gb = Some(8);
    p.create(&req, &Unwatched).expect("create");

    let bodies = pve.config_bodies();
    // Three writes now, not two: protection alone, then the tag, then the
    // disk. The protection clear is FIRST because it is the flag that makes a
    // later failure unrecoverable (#35); the tag is second; the disk last.
    let unprotect = bodies
        .iter()
        .position(|b| b.contains("protection"))
        .expect("protection is cleared");
    let guards = bodies
        .iter()
        .position(|b| b.contains("tags"))
        .expect("the tag is written");
    assert!(
        unprotect < guards,
        "protection must be cleared before the tag is written: {bodies:?}"
    );
    assert!(
        !bodies[unprotect].contains("tags"),
        "the protection clear must travel alone, so a tag failure cannot take it down: {bodies:?}"
    );
    let disk = bodies
        .iter()
        .position(|b| b.contains("virtio") || b.contains("scsi") || b.contains("sata"))
        .expect("the disk is written");
    assert!(
        guards < disk,
        "the guards must land before the disk is attempted: {bodies:?}"
    );
    assert_ne!(
        guards, disk,
        "the disk must not share the guards' call: {bodies:?}"
    );
}

#[test]
fn the_template_itself_is_never_unprotected() {
    // Clearing protection on the session must not reach back to the template.
    let pve = pve_with_template();
    pve.protect("9000");
    let p = provider_for(&pve);
    p.create(&request("a-session", 1), &Unwatched)
        .expect("create");
    assert!(pve.is_protected("9000"), "the template must stay protected");
}

#[test]
fn destroying_a_running_machine_stops_it_first() {
    // The API refuses to delete a running machine. Without this, `down` failed
    // on every live session -- which is the only kind that matters.
    let pve = MockPve::start();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "a-session".into(),
                running: true,
                pool: POOL.into(),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);

    p.destroy(&MachineRef::new("9001"))
        .expect("destroy must handle a running machine");
    assert!(pve.vm(9001).is_none(), "the machine should be gone");

    let paths = pve.paths();
    let stopped = paths
        .iter()
        .position(|x| x.contains("/status/stop"))
        .expect("asked it to stop");
    let deleted = paths
        .iter()
        .rposition(|x| x.contains("/qemu/9001?"))
        .expect("deleted");
    assert!(stopped < deleted, "stop must precede delete: {paths:?}");
}

#[test]
fn destroying_a_stopped_machine_does_not_bother_stopping_it() {
    let pve = MockPve::start();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "a-session".into(),
                running: false,
                pool: POOL.into(),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);
    p.destroy(&MachineRef::new("9001")).unwrap();
    assert!(
        !pve.paths().iter().any(|x| x.contains("/status/stop")),
        "no need to stop something already stopped"
    );
}

#[test]
fn destroying_a_machine_the_sweeper_already_took_reports_it_gone() {
    // The API answers 403 rather than 404 for a machine that no longer exists,
    // so a naive read of the refusal looks like a credential problem and the
    // session can never be cleared.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("create");
    pve.collect(m.as_str()); // as the sweeper would

    let e = p.destroy(&m).unwrap_err();
    assert!(
        matches!(e, ProviderError::NotFound(_)),
        "should be reported as gone, got: {e}"
    );
}

#[test]
fn a_genuine_credential_failure_is_not_mistaken_for_a_missing_machine() {
    // The dangerous inverse. Reporting a live machine as gone would drop the
    // session record that is the only convenient trace of it.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("create");
    pve.with_state(|s| s.unauthorized = true);

    let e = p.destroy(&m).unwrap_err();
    assert!(
        matches!(e, ProviderError::Unauthorized(_)),
        "a broken credential must not read as a missing machine, got: {e}"
    );
}

// ---------------------------------------------------------------------------
// Room on the storage
// ---------------------------------------------------------------------------

#[test]
fn a_session_that_would_fill_the_storage_is_refused_before_anything_is_made() {
    let pve = pve_with_template();
    let p = provider_for(&pve);

    // Room for the 64 GiB pool disk, but not for it plus the floor that must
    // be left behind.
    pve.storage_has(70 * 1024 * 1024 * 1024);

    let mut req = request("a-session", 1_700_000_000);
    req.data_disk_gb = Some(64);
    let err = p.create(&req, &Unwatched).expect_err("should have refused");

    let message = err.to_string();
    assert!(message.contains("free"), "{message}");
    assert!(
        message.contains("min_free_gb"),
        "should say how to override: {message}"
    );

    // And nothing was created on the way to finding out.
    assert!(
        !pve.paths().iter().any(|x| x.contains("/clone")),
        "refused after cloning: {:?}",
        pve.paths()
    );
}

#[test]
fn room_is_counted_per_storage_and_includes_the_template_being_copied() {
    let pve = pve_with_template();
    let p = provider_for(&pve);

    // No pool disk at all, so the only thing to weigh is the template's own
    // 8 GiB boot disk being copied. A check that priced only the disk it
    // attaches would find nothing to object to here.
    pve.storage_has(12 * 1024 * 1024 * 1024);

    let mut req = request("a-session", 1_700_000_000);
    req.data_disk_gb = None;
    assert!(
        p.create(&req, &Unwatched).is_err(),
        "the boot copy has to count too"
    );
}

#[test]
fn a_session_that_fits_is_created() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    pve.storage_has(500 * 1024 * 1024 * 1024);

    let mut req = request("a-session", 1_700_000_000);
    req.data_disk_gb = Some(64);
    assert!(p.create(&req, &Unwatched).is_ok());
}

#[test]
fn a_storage_that_will_not_say_how_full_it_is_does_not_stop_a_session() {
    // Not knowing is not the same as knowing there is no room. Refusing every
    // session because one storage will not report itself would be a worse
    // failure than the one being guarded against.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    pve.storage_has(0);

    let mut req = request("a-session", 1_700_000_000);
    req.data_disk_gb = Some(64);
    assert!(
        p.create(&req, &Unwatched).is_ok(),
        "an unreadable storage must not block a session"
    );
}

#[test]
fn a_disk_key_is_a_disk_key_and_not_merely_a_prefix() {
    // `virtiofs0` starts with a bus name and is not a disk. The stand-in
    // reports one precisely so a prefix match gets caught here.
    assert!(super::is_disk_key("virtio0"));
    assert!(super::is_disk_key("scsi12"));
    assert!(!super::is_disk_key("virtiofs0"));
    assert!(!super::is_disk_key("virtio"));
    assert!(!super::is_disk_key("net0"));
}

#[test]
fn disk_specs_are_read_the_way_proxmox_writes_them() {
    assert_eq!(
        super::disk_storage_and_size("some-storage:vm-9001-disk-0,iothread=1,size=8G"),
        Some(("some-storage".to_string(), 8 * 1024 * 1024 * 1024))
    );
    assert_eq!(
        super::disk_storage_and_size("s:vm-1-disk-0,size=512M"),
        Some(("s".to_string(), 512 * 1024 * 1024))
    );
    // A mounted image is not a disk that gets copied.
    assert_eq!(
        super::disk_storage_and_size("local:iso/x.iso,media=cdrom,size=900M"),
        None
    );
    // Nor is an entry with no size at all.
    assert_eq!(super::disk_storage_and_size("none,media=cdrom"), None);
}

// ---------------------------------------------------------------------------
// Hardening: defects found by adversarial review. Every test here was watched
// failing against the code as first written.
// ---------------------------------------------------------------------------

#[test]
fn a_refusal_before_the_clone_creates_nothing() {
    // A pure-configuration refusal must precede every request that makes
    // anything: a refusal that ran after the clone once leaked an untagged
    // machine, the one state nothing collects. The refusal this test used
    // to drive -- no data_storage -- no longer exists (#34; the disk follows
    // the pair), so it drives one that does: a placement naming a node the
    // cluster does not offer, refused by the resolver before any clone.
    let pve = pve_with_template();
    let config = Config {
        placement: vec![crate::placement::Selector::Node("pve".into())],
        api: pve.url(),
        node: NODE.to_string(),
        pool: POOL.to_string(),
        ids: IdRange::new(9000, 9099).unwrap(),
        token_file: "/dev/null".into(),
        data_storage: None,
        data_bus: "virtio1".to_string(),
        min_free_gb: 10,
        tls: Tls::Insecure,
        task_timeout: Duration::from_secs(2),
        sweep_within: Duration::from_secs(900),
        request_timeout: Duration::from_secs(5),
        clone_mode: CloneMode::Auto,
    };
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).unwrap();
    p.set_poll_interval(Duration::from_millis(5));

    let e = p.create(&request("a-session", 1), &Unwatched).unwrap_err();
    assert!(
        e.to_string().contains("pve"),
        "the refusal names the node: {e}"
    );
    assert!(
        pve.session_machines().is_empty(),
        "a refused create must leave nothing: {:?}",
        pve.session_machines()
    );
    assert!(
        !pve.paths().iter().any(|p| p.contains("/clone")),
        "the refusal must come before the network, not after the clone"
    );
}

#[test]
fn a_failed_clone_leaves_nothing_behind() {
    // The task reported failure, so the outcome is known -- which licenses
    // the cleanup a timeout does not. Whatever the hypervisor left of the
    // half-made machine is destroyed rather than abandoned untagged.
    let pve = pve_with_template();
    pve.with_state(|s| s.next_task_fails = Some("clone failed: no space".into()));
    let p = provider_for(&pve);

    let e = p.create(&request("a-session", 1), &Unwatched).unwrap_err();
    assert!(e.to_string().contains("no space"), "{e}");
    assert!(e.to_string().contains("nothing was left behind"), "{e}");
    assert!(
        pve.session_machines().is_empty(),
        "the leftover must be destroyed: {:?}",
        pve.session_machines()
    );
}

#[test]
fn a_clone_timeout_names_the_possible_orphan() {
    // A timeout's outcome is unknown, so nothing is destroyed -- but the
    // generic "the expiry tag means nothing is leaked" is FALSE for this one
    // path, because no tag has been applied yet. The message must say so
    // instead of reassuring.
    let pve = pve_with_template();
    pve.with_state(|s| s.tasks_never_finish = true);
    let p = provider_for(&pve);

    let e = p.create(&request("a-session", 1), &Unwatched).unwrap_err();
    assert!(
        e.to_string().contains("no expiry tag yet"),
        "the one untagged window must not be papered over: {e}"
    );
    assert!(e.to_string().contains("destroy"), "{e}");
}

#[test]
fn a_blinking_api_does_not_fail_a_running_task() {
    // One 502 on a status poll used to abort the whole wait, reporting an
    // operation as failed whose task was still running -- and, on create's
    // path, leaking the untagged clone.
    let pve = pve_with_template();
    pve.flake_next(2);
    let p = provider_for(&pve);

    p.create(&request("a-session", 1), &Unwatched)
        .expect("two blinks inside the deadline are absorbed");
}

#[test]
fn a_third_partys_expires_tag_is_not_ours_to_delete() {
    // with_expiry deleted anything starting "expires-", including forms
    // expiry_of() itself refuses to read. What this module cannot read it
    // may not delete.
    let out =
        crate::tags::with_expiry("expires-soon;owner-x;expires-1700000000", at(1_800_000_000));
    assert!(out.contains("expires-soon"), "{out}");
    assert!(out.contains("owner-x"), "{out}");
    assert!(out.contains("expires-1800000000"), "{out}");
    assert!(!out.contains("expires-1700000000"), "{out}");
}

#[test]
fn a_machine_destroyed_mid_wait_is_gone_not_pending() {
    // PVE answers the agent query for a missing machine with a 500 naming its
    // configuration file. Swallowing that as "agent not up yet" made a
    // destroyed machine look forever pending to anything polling for an
    // address.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let e = p
        .address(&reaper_core::MachineRef::new("9042"))
        .expect_err("a missing machine is an answer, not a wait");
    assert!(
        matches!(e, reaper_core::ProviderError::NotFound(_)),
        "wanted NotFound, got {e}"
    );
}

#[test]
fn room_is_checked_against_the_storage_that_is_actually_short() {
    // Each storage against its own figure. The mock used to answer one shared
    // number for every storage name, so an accounting bug that summed
    // everything against one figure would have passed.
    let pve = pve_with_template();
    // The template's own disk lives on STORAGE and has room; the data disk's
    // storage is nearly full.
    pve.storage_named_has("some-storage", 10 * 1024 * 1024 * 1024);
    let p = provider_for(&pve);

    let e = p.create(&request("a-session", 1), &Unwatched).unwrap_err();
    let msg = e.to_string();
    assert!(msg.contains("some-storage"), "{msg}");
    assert!(
        pve.session_machines().is_empty(),
        "refused before anything was made"
    );
}

#[test]
fn every_kind_of_disk_a_clone_copies_is_priced() {
    // efidisk, tpmstate and unused volumes ride along in a full clone.
    for key in ["efidisk0", "tpmstate0", "unused0", "virtio0", "scsi12"] {
        assert!(crate::is_disk_key(key), "{key} is copied, so it is priced");
    }
    for key in ["virtiofs0", "efidisk", "unused", "net0", "ide"] {
        assert!(!crate::is_disk_key(key), "{key} is not a disk");
    }
}

#[test]
fn fractional_sizes_count_instead_of_costing_zero() {
    // PVE writes `size=4.5G` without embarrassment. A disk whose size cannot
    // be parsed used to contribute zero bytes, silently, to a check whose
    // whole job is refusing sessions that do not fit.
    assert_eq!(
        crate::parse_size("4.5G"),
        Some((4.5 * (1u64 << 30) as f64) as u64)
    );
    assert_eq!(crate::parse_size("528K"), Some(528 * 1024));
    assert_eq!(crate::parse_size("8G"), Some(8 * (1u64 << 30)));
    // Unknown suffixes stay unknown -- and the caller now says so out loud
    // rather than counting the disk at nothing.
    assert_eq!(crate::parse_size("2P"), None);
    assert_eq!(crate::parse_size(""), None);
    // The absurd does not wrap into the tiny.
    assert_eq!(crate::parse_size("99999999999999999999T"), None);
}

#[test]
fn every_certificate_in_a_ca_bundle_is_loaded() {
    // ureq's from_pem takes the FIRST certificate and drops the rest, so a
    // bundle (a rotation, or intermediate-then-root) silently trusted less
    // than the operator configured. The blocks are split first now.
    let bundle = "\
-----BEGIN CERTIFICATE-----\naaa\n-----END CERTIFICATE-----\n\
# a comment between blocks\n\
-----BEGIN CERTIFICATE-----\nbbb\n-----END CERTIFICATE-----\n";
    let blocks = crate::http::pem_blocks(bundle);
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert!(blocks[0].contains("aaa"));
    assert!(blocks[1].contains("bbb"));
    assert!(crate::http::pem_blocks("not pem at all").is_empty());
}

#[test]
fn a_wrong_token_is_refused_by_the_stand_in() {
    // The stand-in used to authorize any request whose header merely
    // contained the scheme prefix, so a provider change that corrupted the
    // token value would have passed the whole suite.
    let pve = pve_with_template();
    let mut config = Config {
        placement: vec![crate::placement::Selector::Node("pve".into())],
        api: pve.url(),
        node: NODE.to_string(),
        pool: POOL.to_string(),
        ids: IdRange::new(9000, 9099).unwrap(),
        token_file: "/dev/null".into(),
        data_storage: Some("some-storage".to_string()),
        data_bus: "virtio1".to_string(),
        min_free_gb: 10,
        tls: Tls::Insecure,
        task_timeout: Duration::from_secs(2),
        sweep_within: Duration::from_secs(900),
        request_timeout: Duration::from_secs(5),
        clone_mode: CloneMode::Auto,
    };
    config.data_storage = Some("some-storage".to_string());
    let p = Proxmox::with_token(config, "someone@realm!test=WRONG".into()).unwrap();
    let e = p.list().unwrap_err();
    assert!(
        matches!(e, reaper_core::ProviderError::Unauthorized(_)),
        "{e}"
    );
}

// ---------------------------------------------------------------------------
// Fresh battery: branches the adversarial review found no test exercising.
// ---------------------------------------------------------------------------

#[test]
fn a_double_failure_names_the_machine_to_destroy_by_hand() {
    // Tags PUT fails AND the cleanup destroy fails: the machine is untagged
    // and cannot be removed, which is the one state a person must be told
    // about in so many words. The clone inherits protection from the
    // template, which is exactly how the cleanup comes to fail.
    let pve = pve_with_template();
    pve.with_state(|s| {
        s.vms.get_mut(&9000).unwrap().protection = true;
        s.reject_config_writes = true;
    });
    let p = provider_for(&pve);

    let e = p.create(&request("a-session", 1), &Unwatched).unwrap_err();
    let msg = e.to_string();
    assert!(msg.contains("by hand"), "{msg}");
    assert!(
        msg.contains("9001"),
        "name the machine, not just the problem: {msg}"
    );
}

#[test]
fn a_v6_only_guest_still_yields_its_address() {
    let pve = pve_with_template();
    pve.with_state(|s| {
        s.agent_interfaces = Some(serde_json::json!([
            {"name": "lo0", "ip-addresses": [{"ip-address": "::1"}]},
            {"name": "vtnet0", "ip-addresses": [
                {"ip-address": "fe80::1"},
                {"ip-address": "2001:db8::7"}
            ]}
        ]));
    });
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("create");
    p.start(&m).expect("start");
    let a = p.address(&m).expect("query").expect("an address");
    assert_eq!(
        a.to_string(),
        "2001:db8::7",
        "global v6 beats loopback and link-local"
    );
}

#[test]
fn every_address_the_guest_offers_is_kept_with_ipv4_first() {
    // A guest configures IPv6 by autoconfiguration in a second or two and
    // takes several more to get a DHCPv4 lease, so which family a session
    // lands on is decided by boot timing. Sessions have come up on both. The
    // pick is v4 where there is one -- but the *others* have to survive the
    // call, or nothing anywhere can say a choice was ever made.
    // Documentation ranges throughout, as everywhere else in this suite. The
    // v6 host parts are EUI-64 in shape -- derived from a MAC, so built by
    // autoconfiguration from a router advertisement rather than by any server
    // round-trip -- because that shape is what made the selection visible in
    // the field. The literals are not: they come from the reserved
    // documentation MAC block, not from anybody's network card.
    let both = serde_json::json!({"result": [
        {"name": "lo", "ip-addresses": [{"ip-address": "127.0.0.1"}]},
        {"name": "net0", "ip-addresses": [
            {"ip-address": "fe80::200:5eff:fe00:5313"},
            {"ip-address": "2001:db8:187f:8500:200:5eff:fe00:5313"},
            {"ip-address": "192.0.2.83"}
        ]}
    ]});
    let found: Vec<String> = crate::usable_addresses(&both)
        .iter()
        .map(|a| a.to_string())
        .collect();
    assert_eq!(
        found,
        vec![
            "192.0.2.83".to_string(),
            "2001:db8:187f:8500:200:5eff:fe00:5313".to_string()
        ],
        "IPv4 first, the global v6 kept, loopback and link-local dropped"
    );
}

#[test]
fn an_agent_reply_shaped_as_a_bare_array_still_parses() {
    // Older agents answer the array without the {"result": ...} wrapper; the
    // parser takes both shapes, and only the wrapped one had a test.
    let bare = serde_json::json!([
        {"name": "eth0", "ip-addresses": [{"ip-address": "192.0.2.9"}]}
    ]);
    assert_eq!(
        crate::usable_addresses(&bare)
            .first()
            .map(|a| a.to_string()),
        Some("192.0.2.9".to_string())
    );
}

#[test]
fn from_table_refuses_what_its_pieces_refuse() {
    // The composed entry point: a bad table and an unreadable token file must
    // both come back as Config errors, not panics or defaults.
    let bad = table("api = \"https://x:8006\"\n");
    let Err(e) = Proxmox::from_table(&bad) else {
        panic!("a table with no node, pool or range should be refused");
    };
    assert!(matches!(e, reaper_core::ProviderError::Config(_)), "{e}");
}

#[test]
fn a_stopped_machine_has_no_address_yet_rather_than_an_error() {
    // Observed live: PVE answers "VM <id> is not running" (no mention of the
    // agent) for a machine that exists but is stopped -- momentarily, during
    // a reboot, or because it crashed. Either way the honest answer to
    // "what is its address" is "none yet", not a raw API error that kills
    // the caller's wait loop.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("create");
    // Created and never started.
    assert_eq!(p.address(&m).expect("not an error"), None);
}

// ---------------------------------------------------------------------------
// Battery: the cluster changed underneath you. The 403-for-a-gone-machine
// trap was fixed in address() and destroy(); these hold every sibling to the
// same standard. Written before the fix and watched failing.
// ---------------------------------------------------------------------------

#[test]
fn renewing_a_gone_machine_says_gone_not_permission_denied() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("create");
    pve.collect(m.as_str());
    let e = p.set_expiry(&m, at(2_000_000_000)).unwrap_err();
    assert!(
        matches!(e, reaper_core::ProviderError::NotFound(_)),
        "a pool-scoped token gets 403 for a missing machine; the caller must \
         hear \"gone\", not \"permission denied\": {e}"
    );
}

#[test]
fn starting_or_stopping_a_gone_machine_says_gone() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("create");
    pve.collect(m.as_str());
    for (what, e) in [
        ("start", p.start(&m).unwrap_err()),
        ("stop", p.stop(&m).unwrap_err()),
    ] {
        assert!(
            matches!(e, reaper_core::ProviderError::NotFound(_)),
            "{what}: {e}"
        );
    }
}

#[test]
fn a_machine_that_exists_still_renews_and_starts() {
    // The disambiguation must not make the ordinary path slower to be wrong:
    // a real permission problem on an existing machine stays a permission
    // problem, and a healthy machine still works.
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1), &Unwatched)
        .expect("create");
    p.set_expiry(&m, at(2_000_000_000)).expect("renew works");
    p.start(&m).expect("start works");
    pve.with_state(|s| s.unauthorized = true);
    let e = p.set_expiry(&m, at(2_000_000_001)).unwrap_err();
    assert!(
        matches!(e, reaper_core::ProviderError::Unauthorized(_)),
        "a refusal for a machine that IS listed stays a refusal: {e}"
    );
}

// ---------------------------------------------------------------------------
// diagnose(): the site doctor's provider half. These tests may assert on the
// provider's own sentences -- they live inside the provider's crate, where
// its vocabulary is legal. The CLI's tests may not, and do not.
// ---------------------------------------------------------------------------

fn health_count(findings: &[Finding], h: Health) -> usize {
    findings.iter().filter(|f| f.health == h).count()
}

fn find<'a>(findings: &'a [Finding], label: &str) -> Vec<&'a Finding> {
    findings.iter().filter(|f| f.label == label).collect()
}

#[test]
fn a_healthy_site_diagnoses_clean_with_honest_warns() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let f = p.diagnose(&[RegisteredGuest {
        name: "a-guest".into(),
        template: "9000".into(),
    }]);
    assert_eq!(health_count(&f, Health::Fail), 0, "{f:?}");
    assert!(find(&f, "api")[0].health == Health::Ok);
    assert!(find(&f, "pool")[0].health == Health::Ok);
    assert!(find(&f, "template")[0].health == Health::Ok);
    // A clean pool is NO evidence the sweeper works, and tls is insecure in
    // this harness; both must be Warn, not a false Ok.
    assert!(find(&f, "sweeper")[0].health == Health::Warn, "{f:?}");
    assert!(find(&f, "sweeper")[0].detail.contains("no evidence"));
    assert!(find(&f, "tls")[0].health == Health::Warn);
}

#[test]
fn a_refused_credential_is_one_fail_not_a_pile() {
    // The ACL check precedes everything, so every downstream probe would
    // refuse identically. One Fail names the cause; the rest say skipped.
    let pve = pve_with_template();
    pve.with_state(|s| s.unauthorized = true);
    let p = provider_for(&pve);
    let f = p.diagnose(&[RegisteredGuest {
        name: "g".into(),
        template: "9000".into(),
    }]);
    assert_eq!(health_count(&f, Health::Fail), 1, "{f:?}");
    assert!(find(&f, "api")[0].detail.contains("refuses the credential"));
    assert!(
        f.iter()
            .filter(|x| x.detail.starts_with("skipped:"))
            .count()
            >= 3,
        "{f:?}"
    );
}

#[test]
fn an_unreachable_api_is_one_fail_not_a_pile() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    drop(pve);
    let f = p.diagnose(&[RegisteredGuest {
        name: "g".into(),
        template: "9000".into(),
    }]);
    assert_eq!(health_count(&f, Health::Fail), 1, "{f:?}");
    assert!(find(&f, "api")[0].detail.contains("did not answer"));
}

#[test]
fn a_missing_template_is_named_with_its_guests() {
    let pve = pve_with_template();
    pve.collect("9000");
    let p = provider_for(&pve);
    let f = p.diagnose(&[RegisteredGuest {
        name: "a-guest".into(),
        template: "9000".into(),
    }]);
    let t = find(&f, "template");
    assert_eq!(t[0].health, Health::Fail, "{f:?}");
    assert!(t[0].detail.contains("does not exist"));
    assert!(
        t[0].detail.contains("a-guest"),
        "the guest is named: {}",
        t[0].detail
    );
}

#[test]
fn a_machine_that_is_not_a_template_is_refused_as_one() {
    let pve = pve_with_template();
    pve.with_state(|s| {
        s.vms.get_mut(&9000).unwrap().template = false;
    });
    let p = provider_for(&pve);
    let f = p.diagnose(&[RegisteredGuest {
        name: "g".into(),
        template: "9000".into(),
    }]);
    assert!(
        find(&f, "template")[0].detail.contains("not a template"),
        "{f:?}"
    );
    assert_eq!(find(&f, "template")[0].health, Health::Fail);
}

#[test]
fn a_diskless_template_cannot_boot_a_clone_and_says_so() {
    let pve = pve_with_template();
    pve.with_state(|s| s.vms.get_mut(&9000).unwrap().diskless = true);
    let p = provider_for(&pve);
    let f = p.diagnose(&[RegisteredGuest {
        name: "g".into(),
        template: "9000".into(),
    }]);
    assert_eq!(find(&f, "template")[0].health, Health::Fail, "{f:?}");
    assert!(find(&f, "template")[0].detail.contains("no priceable disk"));
}

/// A storage name is not one storage, and the report is about where sessions
/// actually go.
///
/// `local-zfs` exists on every node of this cluster and each copy has its own
/// room -- measured 2026-12-29, 202.5 GiB free under that name on one node and
/// 85.5 on the other. Stage 4 priced the CONFIGURED node only, so a pool whose
/// other node sat below the floor diagnosed healthy and the operator found out
/// from an `up` that refused. `create` chooses across the pool; the report has
/// to price across the pool.
/// A POOL NODE THAT DOES NOT OFFER A STORAGE IS SAID, NOT SKIPPED.
///
/// fable's finding on PR 30: a mutant that drops this branch entirely survived
/// 424 green tests. The cell beside this one asserts that exactly one storage
/// FAILS and that the configured node still passes, and both of those hold
/// with the branch gone -- the node simply vanishes from the report. Silence
/// is the one answer a report must never give, and nothing was asserting
/// against it.
///
/// THE RULING THIS ENCODES (fable, reaper-pool/111): the Warn stands rather
/// than becoming a Fail, because the pool is built from offered pairs -- a
/// pair lacking its own storage cannot resolve in the first place -- so the
/// only case that reaches this branch is a storage OUTSIDE the pair, such as
/// the one a template's disk sits on. That is an observation about the
/// cluster, not a refusal reaper can support.
#[test]
fn a_pool_node_that_does_not_offer_a_storage_is_named_rather_than_skipped() {
    let pve = pve_with_template();
    pve.add_node_with_memory("othernode", "some-storage", 500 * GIB, 16 * GIB);
    pve.copy_template_to("9000", "othernode");

    let config = Config {
        placement: vec![crate::placement::Selector::Storage("some-storage".into())],
        api: pve.url(),
        node: NODE.to_string(),
        pool: POOL.to_string(),
        ids: IdRange::new(9000, 9099).unwrap(),
        token_file: "/dev/null".into(),
        data_storage: Some("some-storage".to_string()),
        data_bus: "virtio1".to_string(),
        min_free_gb: 10,
        tls: Tls::Insecure,
        task_timeout: Duration::from_secs(2),
        sweep_within: Duration::from_secs(900),
        request_timeout: Duration::from_secs(5),
        clone_mode: CloneMode::Auto,
    };
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");
    p.set_poll_interval(Duration::from_millis(5));

    let f = p.diagnose(&[RegisteredGuest {
        name: "g".into(),
        template: "9000".into(),
    }]);

    // The template's disk lives on stand-in-storage, which only the configured
    // node has. othernode is in the pool and cannot hold it.
    let said: Vec<&Finding> = find(&f, "storage")
        .into_iter()
        .filter(|x| x.health == Health::Warn)
        .collect();
    assert_eq!(
        said.len(),
        1,
        "the unpriceable pair must produce exactly one line, not silence and not a pile: {f:?}"
    );
    assert!(
        said[0].detail.contains("othernode") && said[0].detail.contains("stand-in-storage"),
        "and it must name BOTH the node and the storage, since the operator's next \
         question is which pair: {:?}",
        said[0].detail
    );
    assert!(
        said[0].detail.contains("could not be priced"),
        "and say what was not done, rather than implying a measurement: {:?}",
        said[0].detail
    );
}

#[test]
fn a_pool_node_short_of_room_fails_the_diagnosis_too() {
    let pve = pve_with_template();
    // A second node, offering the same storage name and holding a copy of the
    // template, so nothing but ROOM separates it from the configured one.
    pve.add_node_with_memory("othernode", "some-storage", 500 * GIB, 16 * GIB);
    pve.copy_template_to("9000", "othernode");
    // Roomy where reaper is configured...
    pve.storage_on_node_has(NODE, "some-storage", 500 * GIB);
    // ...and short on the other node's own copy of it.
    pve.storage_on_node_has("othernode", "some-storage", 2 * GIB);

    let config = Config {
        // A storage selector, so the pool is every node offering it -- which
        // is the configuration this check exists for.
        placement: vec![crate::placement::Selector::Storage("some-storage".into())],
        api: pve.url(),
        node: NODE.to_string(),
        pool: POOL.to_string(),
        ids: IdRange::new(9000, 9099).unwrap(),
        token_file: "/dev/null".into(),
        data_storage: Some("some-storage".to_string()),
        data_bus: "virtio1".to_string(),
        min_free_gb: 10,
        tls: Tls::Insecure,
        task_timeout: Duration::from_secs(2),
        sweep_within: Duration::from_secs(900),
        request_timeout: Duration::from_secs(5),
        clone_mode: CloneMode::Auto,
    };
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");
    p.set_poll_interval(Duration::from_millis(5));

    let f = p.diagnose(&[RegisteredGuest {
        name: "g".into(),
        template: "9000".into(),
    }]);
    let bad: Vec<_> = find(&f, "storage")
        .into_iter()
        .filter(|x| x.health == Health::Fail)
        .collect();
    assert_eq!(
        bad.len(),
        1,
        "the short node must be the one and only storage failure: {f:?}"
    );
    assert!(
        bad[0].detail.contains("othernode"),
        "and it must name WHICH node is short, since the fix is on that one: {:?}",
        bad[0].detail
    );
    // The configured node is still priced and still healthy, so this is not a
    // check that fails whenever a pool has more than one node.
    assert!(
        find(&f, "storage")
            .iter()
            .any(|x| x.health == Health::Ok && x.detail.contains(NODE)),
        "{f:?}"
    );
}

#[test]
fn a_storage_under_the_floor_fails_the_diagnosis() {
    let pve = pve_with_template();
    pve.storage_named_has("stand-in-storage", 2 * 1024 * 1024 * 1024); // template's home, tiny
    let p = provider_for(&pve);
    let f = p.diagnose(&[RegisteredGuest {
        name: "g".into(),
        template: "9000".into(),
    }]);
    let bad: Vec<_> = find(&f, "storage")
        .into_iter()
        .filter(|x| x.health == Health::Fail)
        .collect();
    assert_eq!(bad.len(), 1, "{f:?}");
    assert!(bad[0].detail.contains("stand-in-storage"));
}

#[test]
fn pool_hygiene_names_the_machines_that_want_a_human() {
    let pve = pve_with_template();
    pve.with_state(|s| {
        // Untagged, in pool and range: nothing will ever collect it.
        s.vms.insert(
            9030,
            Vm {
                name: "somebody-built-this".into(),
                pool: POOL.into(),
                ..Vm::default()
            },
        );
        // Expired an hour ago, sweep_within is 15m: the sweeper is absent.
        s.vms.insert(
            9031,
            Vm {
                name: "long-dead".into(),
                pool: POOL.into(),
                tags: "expires-1000000000".into(),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);
    let f = p.diagnose(&[RegisteredGuest {
        name: "g".into(),
        template: "9000".into(),
    }]);
    assert!(
        find(&f, "pool hygiene")
            .iter()
            .any(|x| x.detail.contains("9030")),
        "{f:?}"
    );
    let sweeper = find(&f, "sweeper");
    assert_eq!(sweeper[0].health, Health::Fail, "{f:?}");
    assert!(sweeper[0].detail.contains("9031"));
}

#[test]
fn an_expired_machine_inside_the_window_is_the_sweepers_to_take() {
    let pve = pve_with_template();
    let recent = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 60;
    pve.with_state(|s| {
        s.vms.insert(
            9032,
            Vm {
                name: "just-expired".into(),
                pool: POOL.into(),
                tags: format!("expires-{recent}"),
                ..Vm::default()
            },
        );
    });
    let p = provider_for(&pve);
    let f = p.diagnose(&[RegisteredGuest {
        name: "g".into(),
        template: "9000".into(),
    }]);
    assert_eq!(find(&f, "sweeper")[0].health, Health::Ok, "{f:?}");
}

// --- placement reaches the hypervisor --------------------------------------

/// THE CHOSEN STORAGE IS SENT ON THE CLONE, and without it the pair is
/// decorative: a full clone with no `storage` copies each disk to whichever
/// storage the TEMPLATE keeps it on, so the chooser could pick a pair and
/// the machine would land somewhere else -- and the room checked would not
/// be the room used.
#[test]
fn the_clone_is_told_which_storage_was_chosen() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    p.create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");

    let clone = pve
        .calls()
        .into_iter()
        .find(|(m, path)| m == "POST" && path.contains("/clone"))
        .expect("a clone happened");
    // The configured pair's storage, which is what the default pool resolves
    // to and what the room check priced.
    assert!(
        pve.config_bodies()
            .iter()
            .any(|b| b.contains("some-storage"))
            || clone.1.contains("some-storage"),
        "the clone or its disk must name the chosen storage: {:?}",
        pve.config_bodies()
    );
}

/// A SESSION DISK GOES BESIDE THE CLONE IT SERVES, on the pair's storage,
/// because that is the storage the chooser proved has room for both.
#[test]
fn the_session_disk_lands_on_the_chosen_storage() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let mut req = request("a-session", 1_700_000_000);
    req.data_disk_gb = Some(8);
    let m = p.create(&req, &Unwatched).expect("create");

    let disks = pve.attached_disks(m.as_str());
    let spec = disks.get("virtio1").map(String::as_str).unwrap_or_default();
    assert!(
        spec.starts_with("some-storage:"),
        "the session disk must sit on the chosen storage: {disks:?}"
    );
}

/// A CONFIGURED PAIR THE CLUSTER DOES NOT OFFER IS REFUSED BEFORE ANYTHING
/// IS MADE, and names what is missing. A typo in a storage name used to
/// reach the hypervisor and fail minutes later with a half-copied disk.
#[test]
fn a_storage_the_cluster_does_not_offer_is_refused_by_name() {
    let pve = pve_with_template();
    let mut config = crate::config::from_table(&table(&format!(
        "{}\nnode = \"{NODE}\"\npool = \"{POOL}\"\nid_range = [9000, 9099]\n\
         token_file = \"/dev/null\"\ndata_storage = \"not-a-storage\"\ntls = \"insecure\"\n",
        format_args!("api = \"{}\"", pve.url())
    )))
    .expect("config");
    config.task_timeout = Duration::from_secs(2);
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");
    p.set_poll_interval(Duration::from_millis(5));

    let e = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect_err("refuses");
    assert!(e.to_string().contains("not-a-storage"), "{e}");

    // AND NOTHING WAS MADE. The refusal must come before the clone, or it is
    // just a nicer message over the same leaked machine.
    assert!(
        !pve.calls()
            .iter()
            .any(|(m, p)| m == "POST" && p.contains("/clone")),
        "a refusal must precede the clone: {:?}",
        pve.calls()
    );
}

/// WHERE A MACHINE IS, ASKED OF THE CLUSTER. Every per-machine call is
/// addressed to the node the listing says holds it, not the configured one.
/// Sending a destroy to the wrong node answers "no such machine", which
/// reads exactly like a machine somebody already removed -- and a `down`
/// that believes it forgets a session still running and still costing room.
#[test]
fn a_machine_is_addressed_on_the_node_that_holds_it() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");

    // The stand-in cluster reports one node, so every per-machine path must
    // name it. The property under test is that the path comes from the
    // LISTING rather than from configuration; they agree here, and the
    // mutant that reverts it is what tells them apart.
    pve.with_state(|s| s.node = "somenode".to_string());
    p.stop(&m).expect("stop");

    let per_machine: Vec<String> = pve
        .paths()
        .into_iter()
        .filter(|path| path.contains(&format!("/qemu/{}", m.as_str())))
        .collect();
    assert!(!per_machine.is_empty(), "nothing addressed the machine");
    for path in &per_machine {
        assert!(
            path.contains("/nodes/somenode/"),
            "a per-machine call went somewhere else: {path}"
        );
    }
}

/// A POOL OF TWO, WHERE THE CHOSEN PLACE IS NOT THE CONFIGURED ONE.
///
/// Every arm above runs on a one-node cluster, where the chosen node and the
/// configured node are the same string -- so a provider that ignored the
/// chooser entirely passed all of them. Four mutants proved it. This is the
/// fixture that can tell them apart: a second node, roomier, and a template
/// copied onto it.
fn two_node_site() -> (MockPve, crate::config::Config) {
    let pve = pve_with_template();
    // The configured node's storage is nearly full; the second node's is not.
    pve.storage_named_has("some-storage", 20 * 1024 * 1024 * 1024);
    pve.add_node("othernode", "other-storage", 4096 * 1024 * 1024 * 1024);
    pve.copy_template_to("9000", "othernode");

    let config = crate::config::from_table(&table(&format!(
        "{}\nnode = \"{NODE}\"\npool = \"{POOL}\"\nid_range = [9000, 9099]\n\
         token_file = \"/dev/null\"\ndata_storage = \"some-storage\"\ntls = \"insecure\"\n\
         placement = [{{ node = \"{NODE}\", storage = \"some-storage\" }}, \
                      {{ node = \"othernode\", storage = \"other-storage\" }}]\n",
        format_args!("api = \"{}\"", pve.url())
    )))
    .expect("config");
    (pve, config)
}

/// THE DISK GATE DECIDES, AND IT SENDS THE SESSION TO THE OTHER NODE.
/// The configured node cannot hold it; the second can. A provider that
/// cloned on the configured node would be refused by the cluster, or worse,
/// succeed against a storage nobody priced.
#[test]
fn a_session_too_big_for_the_configured_node_is_placed_on_the_other_one() {
    let (pve, mut config) = two_node_site();
    config.task_timeout = Duration::from_secs(2);
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");
    p.set_poll_interval(Duration::from_millis(5));

    let mut req = request("a-session", 1_700_000_000);
    req.data_disk_gb = Some(64);
    let m = p.create(&req, &Unwatched).expect("the roomy node takes it");

    let clone = pve
        .calls()
        .into_iter()
        .find(|(method, path)| method == "POST" && path.contains("/clone"))
        .expect("a clone happened");
    assert!(
        clone.1.contains("/nodes/othernode/"),
        "the clone must go to the node that has room: {}",
        clone.1
    );
    // And it cloned THAT node's copy of the template, not the configured
    // node's identifier, which means nothing there.
    assert!(
        !clone.1.contains("/qemu/9000/"),
        "the configured node's template id must not be used on another node: {}",
        clone.1
    );
    // THE CLONE ITSELF WAS DIRECTED THERE, not merely issued on that node.
    // Without the storage on the form, a full clone leaves every disk on the
    // storage the TEMPLATE uses -- so the pair would be half honored and the
    // room that was priced would not be the room consumed.
    assert_eq!(
        pve.boot_storage(m.as_str()).as_deref(),
        Some("other-storage"),
        "the clone must be told which storage was chosen"
    );

    // The session disk lands on the chosen pair's storage.
    let disks = pve.attached_disks(m.as_str());
    let spec = disks.get("virtio1").map(String::as_str).unwrap_or_default();
    assert!(
        spec.starts_with("other-storage:"),
        "the session disk must follow the clone: {disks:?}"
    );
}

/// AND THE MACHINE IS ADDRESSED WHERE IT ACTUALLY IS. Once placed on the
/// second node, every later call must reach that node. Sending a stop to the
/// configured node answers "no such machine" -- indistinguishable from a
/// machine somebody already removed, which is how a session gets forgotten
/// while it is still running and still costing room.
#[test]
fn a_machine_placed_elsewhere_is_still_found_by_later_calls() {
    let (pve, mut config) = two_node_site();
    config.task_timeout = Duration::from_secs(2);
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");
    p.set_poll_interval(Duration::from_millis(5));

    let mut req = request("a-session", 1_700_000_000);
    req.data_disk_gb = Some(64);
    let m = p.create(&req, &Unwatched).expect("create");

    p.stop(&m).expect("stop reaches it");
    p.destroy(&m).expect("destroy reaches it");

    let per_machine: Vec<String> = pve
        .paths()
        .into_iter()
        .filter(|path| path.contains(&format!("/qemu/{}", m.as_str())))
        .collect();
    assert!(!per_machine.is_empty(), "nothing addressed the machine");
    for path in &per_machine {
        assert!(
            path.contains("/nodes/othernode/"),
            "a call went to the configured node, not the machine's: {path}"
        );
    }
}

/// THE REFUSAL THE RECORD'S DOC PROMISES. `Session::node` says a record
/// naming a place the pool no longer offers refuses, naming it. That was
/// documented before it was built -- prose asserting a safety the code did
/// not keep -- and this is the arm that makes the promise true.
#[test]
fn a_recorded_place_the_pool_no_longer_offers_is_refused_by_name() {
    let (pve, config) = two_node_site();
    let p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");

    // Still in the pool: accepted.
    p.accepts_placement("othernode").expect("in the pool");
    p.accepts_placement(NODE).expect("in the pool");

    // Never in it: refused, and the refusal names it and says what is left.
    let e = p
        .accepts_placement("a-node-that-left")
        .expect_err("refuses");
    let text = e.to_string();
    assert!(text.contains("a-node-that-left"), "names the place: {text}");
    assert!(
        text.contains("othernode"),
        "names what is offered now: {text}"
    );
    assert!(text.contains("placement"), "says where to fix it: {text}");
    let _ = &pve;
}

/// IT IS THE CLUSTER THAT DECIDES, NOT THE CONFIGURATION. A node named in
/// the selectors but gone from the cluster is the case that matters, and a
/// string comparison against config would call it present.
#[test]
fn a_configured_node_missing_from_the_cluster_is_not_in_the_pool() {
    let (pve, config) = two_node_site();
    // The selectors still name it; the cluster stops offering it.
    pve.with_state(|s| s.storages.retain(|(node, _, _)| node != "othernode"));
    let p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");

    let e = p
        .accepts_placement("othernode")
        .expect_err("gone from the cluster");
    assert!(e.to_string().contains("othernode"), "{e}");
    // CONTROL: the node that is still there is still accepted, so the
    // refusal above is about absence and not about refusing everything.
    p.accepts_placement(NODE).expect("still offered");
}

/// CAL'S AMENDMENT ACTUALLY RUNS. The rank gates on memory a node cannot
/// hold, and the provider passed ZERO for weeks of design -- which admits
/// every node and gates nothing. The figure is the request's where it states
/// one, and the template's where it does not.
#[test]
fn the_memory_gate_is_given_a_real_figure() {
    let pve = pve_with_template();
    let vms = pve.with_state(|s| {
        serde_json::json!(s
            .vms
            .keys()
            .map(|id| serde_json::json!({"vmid": id, "maxmem": 2147483648u64}))
            .collect::<Vec<_>>())
    });

    // Stated by the request: that figure, in bytes.
    let mut req = request("a-session", 1);
    req.ram_gb = Some(8);
    assert_eq!(
        Proxmox::session_memory(&req, &vms, 9000),
        8 * 1024 * 1024 * 1024,
        "the request's own figure"
    );

    // Not stated: the template's, because that is what a clone inherits.
    req.ram_gb = None;
    assert_eq!(
        Proxmox::session_memory(&req, &vms, 9000),
        2147483648,
        "the template's memory"
    );

    // Neither knowable: zero, which admits every node. A last resort, and
    // never the first answer -- refusing every node over a figure nobody
    // stated would be worse.
    assert_eq!(
        Proxmox::session_memory(&req, &serde_json::json!([]), 9000),
        0
    );
}

/// MEMORY DECIDES, WHICH IS CAL'S AMENDMENT RUNNING RATHER THAN DECLARED.
///
/// Both nodes have disk; only one has memory for the session. A provider
/// that hands the gate zero -- as this one did until the figure was threaded
/// through -- admits both and ranks on load alone, and the session goes to
/// the node that cannot hold it.
#[test]
fn a_node_without_memory_for_the_session_does_not_get_it() {
    // THE FIGURES ARE CHOSEN SO THE GATE AND THE RANK DISAGREE, which an
    // earlier pair did not: a node starved of memory also has high memory
    // PRESSURE, so the bottleneck rank disfavors it anyway and both rules
    // pick the same node. The mutant that zeroed the gate's figure survived
    // that fixture.
    //
    // The case where only the gate can answer is the same inversion the disk
    // gate has: a SMALL, LIGHTLY LOADED node ranks best on ratio and has too
    // few absolute bytes.
    //
    //   somenode  8 GiB total, 1 used  -> ratio 0.125, free   7 GiB
    //   roomy   256 GiB total, 128 used -> ratio 0.500, free 128 GiB
    //
    // A 16 GiB session fits only on `roomy`. Rank alone prefers `somenode`.
    let pve = pve_with_template();
    pve.with_state(|s| {
        s.node_load = vec![(NODE.to_string(), 0.05, 1u64 << 30, 8u64 << 30)];
    });
    pve.storage_named_has("some-storage", 4096 * 1024 * 1024 * 1024);
    pve.add_node_with_memory(
        "roomy",
        "roomy-storage",
        4096 * 1024 * 1024 * 1024,
        256u64 << 30,
    );
    pve.with_state(|s| {
        if let Some(row) = s.node_load.iter_mut().find(|(n, ..)| n == "roomy") {
            row.2 = 128u64 << 30;
        }
    });
    pve.copy_template_to("9000", "roomy");

    let mut config = crate::config::from_table(&table(&format!(
        "{}\nnode = \"{NODE}\"\npool = \"{POOL}\"\nid_range = [9000, 9099]\n\
         token_file = \"/dev/null\"\ndata_storage = \"some-storage\"\ntls = \"insecure\"\n\
         placement = [{{ node = \"{NODE}\", storage = \"some-storage\" }}, \
                      {{ node = \"roomy\", storage = \"roomy-storage\" }}]\n",
        format_args!("api = \"{}\"", pve.url())
    )))
    .expect("config");
    config.task_timeout = Duration::from_secs(2);
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");
    p.set_poll_interval(Duration::from_millis(5));

    let mut req = request("a-session", 1_700_000_000);
    req.ram_gb = Some(16);
    p.create(&req, &Unwatched)
        .expect("the node with memory takes it");

    let clone = pve
        .calls()
        .into_iter()
        .find(|(m, path)| m == "POST" && path.contains("/clone"))
        .expect("a clone happened");
    assert!(
        clone.1.contains("/nodes/roomy/"),
        "a 16 GiB session must go where the BYTES are, not where the ratio is \
         lowest: {}",
        clone.1
    );
}

/// THE RANK DECIDES AMONG EQUALS, which is the half the gate cannot cover.
///
/// Both nodes fit the session, so the gate narrows nothing and whatever the
/// resolver listed first would be taken by a provider that skipped ranking.
/// The resolver returns pairs in order, so the busier node is named first on
/// purpose here: if load is not consulted, the session lands on it.
#[test]
fn among_nodes_that_all_fit_the_least_loaded_is_chosen() {
    let pve = pve_with_template();
    // "aaa" sorts first and is nearly saturated; "zzz" sorts last and is idle.
    pve.with_state(|s| s.node_load.clear());
    pve.add_node_with_memory(
        "aaa",
        "aaa-storage",
        4096 * 1024 * 1024 * 1024,
        256u64 << 30,
    );
    pve.add_node_with_memory(
        "zzz",
        "zzz-storage",
        4096 * 1024 * 1024 * 1024,
        256u64 << 30,
    );
    pve.with_state(|s| {
        for row in s.node_load.iter_mut() {
            if row.0 == "aaa" {
                row.1 = 0.95;
            } else {
                row.1 = 0.02;
            }
        }
    });
    pve.copy_template_to("9000", "aaa");
    pve.copy_template_to("9000", "zzz");

    let mut config = crate::config::from_table(&table(&format!(
        "{}\nnode = \"{NODE}\"\npool = \"{POOL}\"\nid_range = [9000, 9099]\n\
         token_file = \"/dev/null\"\ndata_storage = \"aaa-storage\"\ntls = \"insecure\"\n\
         placement = [{{ node = \"aaa\", storage = \"aaa-storage\" }}, \
                      {{ node = \"zzz\", storage = \"zzz-storage\" }}]\n",
        format_args!("api = \"{}\"", pve.url())
    )))
    .expect("config");
    config.task_timeout = Duration::from_secs(2);
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");
    p.set_poll_interval(Duration::from_millis(5));

    let mut req = request("a-session", 1_700_000_000);
    req.ram_gb = Some(4);
    p.create(&req, &Unwatched).expect("create");

    let clone = pve
        .calls()
        .into_iter()
        .find(|(m, path)| m == "POST" && path.contains("/clone"))
        .expect("a clone happened");
    assert!(
        clone.1.contains("/nodes/zzz/"),
        "both nodes fit, so the idle one must win over the one listed first: {}",
        clone.1
    );
}

/// THE FALLBACK IS THE RULING'S OWN CLAUSE, and it was unproven.
///
/// A machine the cluster listing does not show -- a configuration sitting on
/// a node that `/cluster/resources` omits, which this provider already knows
/// happens -- has no node to read. It must reach the CONFIGURED node, which
/// is the only one a single-node site has and the only honest guess.
///
/// fable drove `listed.unwrap_or_else(|| self.node())` to a node that does
/// not exist and all 416 arms passed: the branch was never exercised, so a
/// fallback pointing anywhere at all would have shipped.
#[test]
fn a_machine_the_listing_omits_is_addressed_on_the_configured_node() {
    let pve = pve_with_template();
    // A second node exists, so "the configured node" is a real choice rather
    // than the only string available.
    pve.add_node("othernode", "other-storage", 4096 * 1024 * 1024 * 1024);
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");

    // Now the listing stops showing it, exactly as a leftover configuration
    // on a node does.
    let id: u32 = m.as_str().parse().expect("an id");
    pve.hide_from_listing(id);

    let before = pve.paths().len();
    let _ = p.stop(&m);

    let after: Vec<String> = pve.paths().into_iter().skip(before).collect();
    let per_machine: Vec<&String> = after
        .iter()
        .filter(|path| path.contains(&format!("/qemu/{id}")))
        .collect();
    assert!(
        !per_machine.is_empty(),
        "nothing addressed the machine: {after:?}"
    );
    for path in per_machine {
        assert!(
            path.contains(&format!("/nodes/{NODE}/")),
            "a machine the listing omits must fall back to the configured \
             node, not to anywhere else: {path}"
        );
    }
}

// A task is polled on the node its UPID names. This is the handle PVE issued
// on 2026-12-29 for a clone placed on mass, which reaper then polled on bass.
#[test]
fn a_upid_names_the_node_its_task_runs_on() {
    let upid = "UPID:mass:00050D54:00965087:6B342787:qmclone:9011:cal@pve!harness:";
    assert_eq!(crate::http::upid_node(upid), Some("mass"));
    assert_eq!(crate::http::upid_node("UPID::0000:task:"), None);
    assert_eq!(crate::http::upid_node("not a upid"), None);
}

// --- an outcome nobody could read ------------------------------------------

/// A POLL WE COULD NOT READ MUST NOT BE TREATED AS A TASK THAT FAILED.
///
/// Measured 2026-12-29: a clone placed on a second node was polled on the
/// configured one, which answered 400 "no such task". `clone_failure` had two
/// branches -- unknown outcome, which leaves the machine alone, and
/// everything else, which DESTROYS and reports "nothing was left behind".
/// The 400 landed in the second, so reaper destroyed a machine whose state it
/// had never read and then asserted the one thing nobody knew.
///
/// The destroy is the part that matters. A wrong message is a bad day; a
/// destroy on an unknown outcome removes a machine that may be fine, or
/// removes whatever now holds that identifier somewhere else.
#[test]
fn a_clone_whose_task_cannot_be_read_is_not_destroyed() {
    let pve = pve_with_template();
    let p = provider_for(&pve);

    // Every status poll is denied the way a node denies a task it does not
    // have -- 400, "no such task". Persistently, so the loop's tolerance for a
    // blink is exhausted and it has to decide what an unreadable poll means.
    pve.deny_task_status(99);

    let before = pve.calls().len();
    let e = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect_err("the task cannot be read");

    // THE OUTCOME IS NAMED AS UNKNOWN, not as a failure, AND IT NAMES THE
    // MACHINE. The identifier is what `up` records and `down` aims at; prose
    // in the message is not something another process can act on.
    let reaper_core::provider::ProviderError::OutcomeUnknown { machine, .. } = &e else {
        panic!("an unreadable poll must be an unknown outcome, not a failure: {e:?}");
    };
    // Not a literal: the one the stand-in actually made, so a provider that
    // reported some other identifier could not pass by coincidence.
    let made: Vec<String> = pve.with_state(|s| s.vms.keys().map(|i| i.to_string()).collect());
    assert_eq!(
        machine.as_ref().map(|m| m.as_str().to_string()),
        made.last().cloned(),
        "the unknown outcome must name the machine the clone was making"
    );

    let text = e.to_string();
    assert!(text.contains("UNKNOWN"), "it must say so in words: {text}");
    assert!(
        text.contains("may exist"),
        "and say the machine may be there: {text}"
    );

    // AND NOTHING WAS DESTROYED. This is the assertion the incident is about.
    let destroys: Vec<_> = pve
        .calls()
        .into_iter()
        .skip(before)
        .filter(|(m, _)| m == "DELETE")
        .collect();
    assert!(
        destroys.is_empty(),
        "a destroy was sent for a machine whose outcome was never read: {destroys:?}"
    );
}

// --- the record before the clone (issue #35, the 2026-12-31 shape) ----------
//
// A process that dies inside the clone runs no error path, so the only record
// of the machine it was making is one written BEFORE the clone was asked for.
// The provider has no store to write it to; it says which identifier it is
// about to use, and the ORDER of that against the clone request is the whole
// property. A claim made after the clone is a record made after the death.

/// Remembers every claim and release, and at each claim notes whether the
/// stand-in had yet been asked for a clone.
struct Ledger<'a> {
    pve: &'a MockPve,
    claimed: std::cell::RefCell<Vec<(String, bool)>>,
    released: std::cell::RefCell<Vec<String>>,
    refuse: bool,
}

impl reaper_core::provider::CreateWatch for Ledger<'_> {
    fn claimed(&self, machine: &MachineRef) -> reaper_core::provider::Result<()> {
        let clone_already_asked = self.pve.paths().iter().any(|p| p.ends_with("/clone"));
        self.claimed
            .borrow_mut()
            .push((machine.as_str().to_string(), clone_already_asked));
        if self.refuse {
            return Err(ProviderError::Refused("the store is read-only".into()));
        }
        Ok(())
    }

    fn released(&self, machine: &MachineRef) {
        self.released
            .borrow_mut()
            .push(machine.as_str().to_string());
    }
}

fn ledger(pve: &MockPve, refuse: bool) -> Ledger<'_> {
    Ledger {
        pve,
        claimed: Default::default(),
        released: Default::default(),
        refuse,
    }
}

#[test]
fn the_identifier_is_claimed_before_the_clone_is_asked_for() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let w = ledger(&pve, false);
    let m = p
        .create(&request("a-session", 1_700_000_000), &w)
        .expect("create");

    let claimed = w.claimed.borrow();
    assert_eq!(
        claimed.len(),
        1,
        "one identifier, claimed once: {claimed:?}"
    );
    assert_eq!(
        claimed[0].0,
        m.as_str(),
        "the claim names the machine that was then made"
    );
    assert!(
        !claimed[0].1,
        "the claim must come BEFORE the clone is asked for: a claim after it is a \
         record written after the death it exists to survive"
    );
    assert!(w.released.borrow().is_empty(), "nothing was stepped over");
}

#[test]
fn a_claim_that_cannot_be_recorded_stops_the_create_before_anything_exists() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let w = ledger(&pve, true);
    let e = p
        .create(&request("a-session", 1_700_000_000), &w)
        .expect_err("the record could not be written");

    assert!(
        e.to_string().contains("read-only"),
        "the store's reason travels: {e}"
    );
    assert!(
        !pve.paths().iter().any(|p| p.ends_with("/clone")),
        "no clone may be asked for once the record failed -- a machine with no record \
         is the thing this prevents: {:?}",
        pve.paths()
    );
    assert!(pve.session_machines().is_empty(), "nothing exists");
}

#[test]
fn a_collision_releases_the_claim_before_the_next_identifier_is_claimed() {
    // The leftover from `an_identifier_the_listing_cannot_see_is_stepped_over`,
    // seen from the record's side: the first identifier was claimed, turned
    // out to be somebody's, and a record still naming it would aim a later
    // `down` at that somebody's machine.
    let pve = pve_with_template();
    pve.with_state(|s| {
        s.vms.insert(
            9001,
            Vm {
                name: "a-leftover".into(),
                pool: POOL.into(),
                ..Vm::default()
            },
        );
    });
    pve.hide_from_listing(9001);

    let p = provider_for(&pve);
    let w = ledger(&pve, false);
    let m = p
        .create(&request("a-session", 1_700_000_000), &w)
        .expect("stepped over");
    assert_eq!(m.as_str(), "9002");

    let claimed: Vec<String> = w
        .claimed
        .borrow()
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(
        claimed,
        vec!["9001".to_string(), "9002".to_string()],
        "every attempt is claimed before it is made"
    );
    assert_eq!(
        *w.released.borrow(),
        vec!["9001".to_string()],
        "the collided identifier is released, and only that one"
    );
}

// ---------------------------------------------------------------------------
// #34: `data_storage` was demanded by create and doctor, and then ignored --
// the session disk is made on the chosen pair's storage. On a pool whose
// nodes name their storages differently no single value is right everywhere,
// so the gate made the operator write a wrong value to pass a check that
// protected nothing.
// ---------------------------------------------------------------------------

fn provider_without_data_storage(pve: &MockPve) -> Proxmox {
    let config = Config {
        api: pve.url(),
        node: NODE.to_string(),
        placement: vec![crate::placement::Selector::Pair(crate::placement::Pair {
            node: NODE.to_string(),
            storage: "some-storage".to_string(),
        })],
        pool: POOL.to_string(),
        ids: IdRange::new(9000, 9099).unwrap(),
        token_file: "/dev/null".into(),
        data_storage: None,
        data_bus: "virtio1".to_string(),
        min_free_gb: 10,
        tls: Tls::Insecure,
        task_timeout: Duration::from_secs(2),
        sweep_within: Duration::from_secs(900),
        request_timeout: Duration::from_secs(5),
        clone_mode: CloneMode::Auto,
    };
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");
    p.set_poll_interval(Duration::from_millis(5));
    p
}

/// THE DISK FOLLOWS THE PAIR, SO NOTHING IS "NOWHERE". A site that names its
/// placement and no `data_storage` gets its session disk on the pair's
/// storage, which is where it always went.
#[test]
fn a_session_disk_needs_no_data_storage_when_the_pair_names_its_storage() {
    let pve = pve_with_template();
    let p = provider_without_data_storage(&pve);
    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("the pair's storage is where the disk goes; data_storage decides nothing here");
    let disks = pve.attached_disks(m.as_str());
    let spec = disks.get("virtio1").map(String::as_str).unwrap_or_default();
    assert!(
        spec.starts_with("some-storage:64"),
        "the session disk lands on the pair's storage: {spec:?}"
    );
}

/// DOCTOR PRICES THE POOL'S PAIRS, NOT A VALUE THE DISK NEVER USED. No Fail
/// for a missing `data_storage`; the pair's storage is priced by name.
#[test]
fn doctor_prices_the_pairs_storage_and_does_not_fail_on_a_missing_data_storage() {
    let pve = pve_with_template();
    let p = provider_without_data_storage(&pve);
    let f = p.diagnose(&[RegisteredGuest {
        name: "a-guest".into(),
        template: "9000".into(),
    }]);
    assert_eq!(health_count(&f, Health::Fail), 0, "{f:?}");
    let storage = find(&f, "storage");
    assert!(
        storage
            .iter()
            .any(|x| x.health == Health::Ok && x.detail.contains("some-storage on somenode")),
        "the pair's storage is priced on its node: {f:?}"
    );
    assert!(
        !storage
            .iter()
            .any(|x| x.detail.contains("data_storage is not set")),
        "{f:?}"
    );
}

// ---------------------------------------------------------------------------
// #42: Proxmox ends a task that completed with warnings as "WARNINGS: n".
// `wait` read anything but "OK" as failure, so a destroy that worked was
// reported as failed, the record was kept for a machine that was gone, and a
// green run exited 1 (machine 9005 on mass, 2026-12-31).
// ---------------------------------------------------------------------------

/// A TASK THAT ENDS "WARNINGS: n" FINISHED. The destroy succeeds, so the
/// caller drops the record; the machine is gone on the hypervisor.
#[test]
fn a_destroy_whose_task_ends_with_warnings_succeeded() {
    let pve = pve_with_template();
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");
    let id: u32 = m.as_str().parse().expect("a numeric identifier");
    pve.with_state(|s| s.next_task_fails = Some("WARNINGS: 1".into()));
    p.destroy(&m)
        .expect("a destroy whose task logged warnings is a destroy that happened");
    assert!(
        pve.vm(id).is_none(),
        "the machine is gone from the hypervisor"
    );
}

/// `data_storage` IS NOT A STORAGE EVERY POOL NODE MUST OFFER. On a pool whose
/// nodes name their storages differently, pricing the default pair's storage
/// on every node warned that the other node "does not offer" it (read live on
/// matrix 2026-12-31, reaper-pool/168). The pairs are priced, each on its own
/// node, and nothing is said about a storage on a node it was never meant for.
#[test]
fn doctor_does_not_price_data_storage_on_nodes_that_never_offered_it() {
    let (_pve, config) = two_node_site();
    let mut p = Proxmox::with_token(config, "someone@realm!test=secret".into()).expect("provider");
    p.set_poll_interval(Duration::from_millis(5));
    let f = p.diagnose(&[RegisteredGuest {
        name: "a-guest".into(),
        template: "9000".into(),
    }]);
    let storage = find(&f, "storage");
    assert!(
        !storage
            .iter()
            .any(|x| x.detail.contains("does not offer storage some-storage")),
        "some-storage is bass's pair, not a demand on othernode: {f:?}"
    );
    assert!(
        storage
            .iter()
            .any(|x| x.detail.contains("some-storage on somenode")),
        "{f:?}"
    );
    assert!(
        storage
            .iter()
            .any(|x| x.detail.contains("other-storage on othernode")),
        "the other pair is priced on its own node: {f:?}"
    );
}

// --- clone mode: linked where the storage can, a full copy where it cannot --
//
// Found live on 2027-01-01: every clone was a full 8 GiB copy, because the
// form always carried full=1 and a storage name, and Proxmox will not link a
// clone onto a named storage. A bug hunt of a dozen batteries wrote about a
// terabyte to one consumer SSD in a day. The remedy is to ask for a linked
// clone exactly when Proxmox can grant one: the chosen pair IS the storage
// every disk of the template lives on, and that storage can snapshot.

fn provider_placed_on(pve: &MockPve, storage: &str) -> Proxmox {
    let mut p = provider_for(pve);
    p.config.placement = vec![crate::placement::Selector::Pair(crate::placement::Pair {
        node: NODE.to_string(),
        storage: storage.to_string(),
    })];
    p
}

#[test]
fn a_clone_links_when_the_pair_is_the_templates_own_thin_storage() {
    let pve = pve_with_template();
    pve.storage_is(crate::mock::STORAGE, "lvmthin");
    let p = provider_placed_on(&pve, crate::mock::STORAGE);
    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");
    let vm = pve.vm(m.as_str().parse().unwrap()).unwrap();
    assert_eq!(vm.full_clone, Some(false), "must ask for a linked clone");
    assert_eq!(vm.linked_from, Some(9000));
    assert_eq!(
        vm.boot_storage.as_deref(),
        Some(crate::mock::STORAGE),
        "a linked clone stays on the template's storage"
    );
    let d = vm.description.unwrap_or_default();
    assert!(
        d.contains("linked") && d.contains("9000") && d.contains("lvmthin"),
        "the machine says how it was made: {d}"
    );
}

#[test]
fn a_template_on_plain_lvm_is_copied_in_full_and_says_why() {
    let pve = pve_with_template();
    // No type named: plain lvm, the cluster this tool was built against.
    let p = provider_placed_on(&pve, crate::mock::STORAGE);
    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");
    let vm = pve.vm(m.as_str().parse().unwrap()).unwrap();
    assert_eq!(vm.full_clone, Some(true));
    assert_eq!(vm.linked_from, None);
    let d = vm.description.unwrap_or_default();
    assert!(
        d.contains("full copy") && d.contains("lvm") && d.contains("cannot link"),
        "{d}"
    );
}

#[test]
fn a_pair_that_is_not_the_templates_storage_is_copied_in_full() {
    let pve = pve_with_template();
    pve.storage_is(crate::mock::STORAGE, "lvmthin");
    pve.storage_is("some-storage", "lvmthin");
    // The default harness pair: thin, but not where the template's disk lives.
    let p = provider_for(&pve);
    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");
    let vm = pve.vm(m.as_str().parse().unwrap()).unwrap();
    assert_eq!(
        vm.full_clone,
        Some(true),
        "a clone onto another storage can only be a copy"
    );
    assert_eq!(
        vm.boot_storage.as_deref(),
        Some("some-storage"),
        "and it lands where the chooser said"
    );
    let d = vm.description.unwrap_or_default();
    assert!(
        d.contains("full copy") && d.contains("some-storage") && d.contains(crate::mock::STORAGE),
        "{d}"
    );
}

#[test]
fn clone_full_in_the_site_config_overrides_linking() {
    let pve = pve_with_template();
    pve.storage_is(crate::mock::STORAGE, "lvmthin");
    let mut p = provider_placed_on(&pve, crate::mock::STORAGE);
    p.config.clone_mode = CloneMode::Full;
    let m = p
        .create(&request("a-session", 1_700_000_000), &Unwatched)
        .expect("create");
    let vm = pve.vm(m.as_str().parse().unwrap()).unwrap();
    assert_eq!(vm.full_clone, Some(true));
    assert!(vm
        .description
        .unwrap_or_default()
        .contains("clone = \"full\""));
}

#[test]
fn clone_full_on_the_request_overrides_linking_for_that_guest() {
    let pve = pve_with_template();
    pve.storage_is(crate::mock::STORAGE, "lvmthin");
    let p = provider_placed_on(&pve, crate::mock::STORAGE);
    let mut req = request("a-session", 1_700_000_000);
    req.clone_mode = CloneMode::Full;
    let m = p.create(&req, &Unwatched).expect("create");
    let vm = pve.vm(m.as_str().parse().unwrap()).unwrap();
    assert_eq!(vm.full_clone, Some(true));
    assert!(vm
        .description
        .unwrap_or_default()
        .contains("guest asked for a full copy"));
}

#[test]
fn the_doctor_warns_when_a_thin_pool_is_nearly_full() {
    let pve = pve_with_template();
    pve.storage_is("some-storage", "lvmthin");
    pve.storage_named_has("some-storage", 40 << 30);
    pve.storage_fill("some-storage", 200 << 30, 170 << 30); // 85 percent
    let p = provider_for(&pve);
    let findings = p.diagnose(&[]);
    let warn = findings
        .iter()
        .find(|f| f.label == "storage" && f.detail.contains("85%"));
    assert!(warn.is_some(), "no fill warning in {findings:?}");
    assert_eq!(warn.unwrap().health, Health::Warn);
    assert!(
        warn.unwrap().detail.contains("read-only"),
        "says what a full thin pool does"
    );
}

#[test]
fn the_doctor_names_the_clone_mode_each_template_gets() {
    let pve = pve_with_template();
    pve.storage_is(crate::mock::STORAGE, "lvmthin");
    let p = provider_placed_on(&pve, crate::mock::STORAGE);
    // A guest name that names no system: the guest seam guard reads this
    // file, and an operating system's name in a provider module is exactly
    // the leak it exists to catch.
    let guests = vec![RegisteredGuest {
        name: "stub-guest".into(),
        template: "9000".into(),
    }];
    let findings = p.diagnose(&guests);
    let line = findings
        .iter()
        .find(|f| f.label == "clone")
        .expect("a clone line per guest");
    assert_eq!(line.health, Health::Ok);
    assert!(
        line.detail.contains("stub-guest") && line.detail.contains("link"),
        "{}",
        line.detail
    );

    // And on plain lvm the same line says every session is a copy, as a warning.
    let pve2 = pve_with_template();
    let p2 = provider_placed_on(&pve2, crate::mock::STORAGE);
    let f2 = p2.diagnose(&guests);
    let line2 = f2
        .iter()
        .find(|f| f.label == "clone")
        .expect("a clone line");
    assert_eq!(line2.health, Health::Warn);
    assert!(line2.detail.contains("full copy"), "{}", line2.detail);
}

//! A stand-in Proxmox API, over loopback.
//!
//! Deliberately a real HTTP server rather than a stubbed-out client. The whole
//! request path -- URL building, the authorization header, form encoding, the
//! `{"data": ...}` envelope, status handling, task polling -- is the part most
//! likely to be subtly wrong, and a fake that replaced it would test nothing
//! but the fake.
//!
//! It is also why plain HTTP to loopback is permitted by the provider's own
//! endpoint check: that rule exists so this can work without a certificate,
//! and it is defensible on its own terms.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct Vm {
    pub name: String,
    /// Which node holds it.
    ///
    /// A ONE-NODE STAND-IN CANNOT TEST PLACEMENT. With a single node the
    /// chosen node and the configured node are the same string, so every
    /// mutant that swaps one for the other is a no-op and the arms that
    /// "cover" placement pass against code that ignores it entirely. Four
    /// did, measured, before this field existed.
    pub node: String,
    pub tags: String,
    pub running: bool,
    pub template: bool,
    pub pool: String,
    /// Proxmox copies this to clones. A protected machine cannot be destroyed.
    pub protection: bool,
    pub cores: Option<u32>,
    pub memory: Option<u64>,
    /// Disks attached after creation, as bus -> "<storage>:<gib>".
    pub extra_disks: BTreeMap<String, String>,
    /// A template with no disks at all -- a real misconfiguration a doctor
    /// must be able to see; the config route synthesizes a boot disk for
    /// everything else.
    pub diskless: bool,
    /// Which storage this machine's cloned disks were put on.
    ///
    /// A full clone with `storage` set lands every disk there; without it,
    /// each disk stays on whatever storage the SOURCE keeps it on. Recorded
    /// because that difference is the whole point of choosing a pair, and a
    /// stand-in that discarded the field could not tell a provider that
    /// chose a storage from one that ignored its own choice.
    pub boot_storage: Option<String>,
    /// What the clone request said: `Some(true)` for a full copy, `Some(false)`
    /// for a linked clone, `None` for a machine that was not cloned here.
    pub full_clone: Option<bool>,
    /// The template a linked clone depends on, as Proxmox would record it.
    pub linked_from: Option<u32>,
    pub description: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub status: String,
    pub exitstatus: String,
    /// The node the task runs on. A real node knows only its own tasks and
    /// answers any other node's UPID with 400 "no such task" -- measured
    /// 2026-12-29, when a clone placed on mass was polled on bass. A stand-in
    /// that answered every node made that bug invisible.
    pub node: String,
}

/// One name for the stand-in storage, so the configuration handed out and the
/// disk specs reported cannot drift apart.
pub(crate) const STORAGE: &str = "stand-in-storage";

#[derive(Debug, Default)]
pub struct State {
    pub vms: BTreeMap<u32, Vm>,
    pub tasks: BTreeMap<String, Task>,
    /// Every request the provider made, in order: method and path. Tests assert
    /// on this to prove that a refusal happened *before* the network, which is
    /// the whole claim the range guard makes.
    pub requests: Vec<(String, String)>,
    /// Bodies of every `PUT .../config`, in order.
    ///
    /// The method and path cannot tell one config write from another, and
    /// the fix for machine 9012 is precisely that two of them happen in a
    /// particular ORDER -- the guards, then the disk. A test that can only
    /// count them cannot say which came first.
    pub config_writes: Vec<String>,
    /// Fail any config write that attaches a disk, however much room the
    /// storage reports. Machine 9012's case.
    pub disk_allocation_fails: bool,
    pub task_seq: u32,

    // Behaviours a test can ask for.
    pub tasks_never_finish: bool,
    pub next_task_fails: Option<String>,
    pub reject_config_writes: bool,
    /// Refuse only a config write that carries `tags`: the second post-clone
    /// PUT fails while the protection clear before it lands. Machine 9005's
    /// shape (#35) once the guards are split.
    pub reject_tag_writes: bool,
    /// Refuse every DELETE with a 500 of its own. The tests that need "a
    /// destroy the hypervisor refuses" used PROTECTION as their lever; once
    /// destroy clears protection itself that lever is gone, and the subject
    /// those tests hold -- a refused destroy keeps the record -- needs one.
    pub refuse_destroy: bool,
    pub unauthorized: bool,
    pub agent_interfaces: Option<Value>,
    pub agent_unavailable: bool,
    /// The agent route answers 403 while every other route works.
    ///
    /// Narrower than `unauthorized` on purpose, and the difference is the
    /// whole point: a pool-scoped token that authenticates fine can still be
    /// denied VM.GuestAgent.Audit, and the agent route is the only way reaper
    /// learns an address. A global 403 cannot model that -- it fails at
    /// /version, long before anything interesting.
    pub agent_forbidden: bool,
    /// Free space every storage reports. Generous by default, so only the tests
    /// that care about the floor have to arrange anything; zero means the
    /// storage refuses to answer at all.
    pub storage_avail_bytes: u64,
    /// Per-storage overrides, so a test can starve one storage while its
    /// neighbour stays roomy -- without this, an accounting bug that summed
    /// everything against one figure would pass every test.
    pub storage_avail_named: BTreeMap<String, u64>,
    /// Free space for ONE (node, storage), overriding the figure by name.
    ///
    /// A storage name is not one storage. `local-zfs` exists on every node of
    /// this cluster and each copy has its own room -- measured 2026-12-29:
    /// 202.5 GiB free on one node and 85.5 on the other, under the same name.
    /// A stand-in keyed by name alone cannot hold that, and so could not tell
    /// a reader that prices one node from one that prices the pool.
    pub storage_avail_by_pair: BTreeMap<(String, String), u64>,
    /// The node this stand-in cluster reports itself as.
    ///
    /// The per-VM routes match any node in the path, so nothing needed one
    /// until `/cluster/resources?type=storage` had to say which node a
    /// storage sits on.
    pub node: String,
    /// Each node's load, as `/cluster/resources?type=node` reports it:
    /// `(node, cpu fraction, mem used, mem total)`.
    ///
    /// Served because without it the rank sees nothing, falls to its
    /// unmeasured branch, and the memory GATE never excludes anyone -- so a
    /// provider that passed zero for the session's memory passed every arm.
    /// It did, measured.
    pub node_load: Vec<(String, f64, u64, u64)>,
    /// The storages this stand-in cluster offers, as that listing reports
    /// them: `(node, name, content)`. The content matters, because a storage
    /// that cannot hold an image is not a placement candidate; the node
    /// matters because a pair is the unit of selection.
    pub storages: Vec<(String, String, String)>,
    /// Each storage's plugin type as the cluster listing and the status
    /// route report it; a storage not named here is plain `lvm`, which
    /// cannot link a clone, so a stand-in that says nothing behaves as the
    /// plain-LVM cluster this tool was built against.
    pub storage_types: BTreeMap<String, String>,
    /// (total, used) for a storage whose status should report fill; absent
    /// means total equals the free figure and nothing is used.
    pub storage_fill: BTreeMap<String, (u64, u64)>,
    /// Answer the next N task-status polls with a 502. How a test says "the
    /// API blinked mid-wait" without breaking the operation itself.
    pub flake_next: u32,
    /// Answer the next N task-status polls the way a node answers for a task
    /// it does not have: 400, "Parameter verification failed", "no such task".
    ///
    /// The measured answer from 2026-12-29, and a different claim from
    /// `flake_next`'s 502. A 502 reads as "ask again"; a 400 reads as "your
    /// request was wrong", and that is what made reaper treat an unreadable
    /// poll as a task that had failed -- and destroy the machine. A node
    /// answers this for any UPID it did not run, and for one that has aged out
    /// of its task list, so it outlives the wrong-node bug that found it.
    pub task_status_denied: u32,
    /// Identifiers that exist but are left out of the cluster listing.
    ///
    /// The state a live node was found in: a configuration file sitting on
    /// disk that `/cluster/resources` does not report. Nothing can allocate
    /// around what it cannot see, so the only thing that discovers one is the
    /// clone that collides with it.
    pub hidden_from_listing: Vec<u32>,
    /// Answer the cluster listing with something that is not a list.
    ///
    /// "The listing could not be read" and "there is nothing there" are
    /// different claims, and the second one licenses handing out an identifier
    /// somebody is using and forgetting a session without destroying it.
    pub listing_unreadable: bool,
}

/// A machine nobody placed sits on the stand-in cluster's primary node.
///
/// Spelled out rather than derived, because a derived `String::default()` is
/// the EMPTY node -- and an empty node builds `/nodes//qemu/...`, which is a
/// path no cluster answers and a fixture nobody notices is wrong.
impl Default for Vm {
    fn default() -> Self {
        Vm {
            node: "somenode".to_string(),
            name: String::new(),
            tags: String::new(),
            running: false,
            template: false,
            pool: String::new(),
            protection: false,
            cores: None,
            memory: None,
            extra_disks: BTreeMap::new(),
            diskless: false,
            boot_storage: None,
            full_clone: None,
            linked_from: None,
            description: None,
        }
    }
}

pub struct MockPve {
    pub addr: SocketAddr,
    pub state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
}

impl MockPve {
    pub fn start() -> MockPve {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let state = Arc::new(Mutex::new(State {
            config_writes: Vec::new(),
            disk_allocation_fails: false,
            reject_tag_writes: false,
            refuse_destroy: false,
            storage_avail_bytes: 4 * 1024 * 1024 * 1024 * 1024,
            storage_avail_named: BTreeMap::new(),
            storage_avail_by_pair: BTreeMap::new(),
            node: "somenode".to_string(),
            // Both storages the suite names: the template's and the one
            // sessions are configured onto. A cluster that does not offer a
            // configured storage refuses placement, correctly, so a stand-in
            // missing one tests the stand-in.
            storages: vec![
                (
                    "somenode".to_string(),
                    STORAGE.to_string(),
                    "images,rootdir".to_string(),
                ),
                (
                    "somenode".to_string(),
                    "some-storage".to_string(),
                    "rootdir,images".to_string(),
                ),
            ],
            flake_next: 0,
            task_status_denied: 0,
            task_seq: 1,
            ..State::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if thread_stop.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(stream) = stream else { continue };
                let _ = serve(stream, &thread_state);
            }
        });

        MockPve { addr, state, stop }
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Add a template and return the handle a guest registry would record.
    ///
    /// Callers get an opaque string back, so a test can register a guest
    /// without knowing what this provider's handles look like.
    pub fn add_template(&self, pool: &str) -> String {
        let id = self.with_state(|s| {
            let id = (9000..=9099)
                .find(|id| !s.vms.contains_key(id))
                .expect("a free identifier");
            s.vms.insert(
                id,
                Vm {
                    node: "somenode".to_string(),
                    name: "stand-in-template".into(),
                    template: true,
                    pool: pool.to_string(),
                    ..Vm::default()
                },
            );
            id
        });
        id.to_string()
    }

    /// A session this workstation did not create.
    ///
    /// The cluster is shared, so a cap that only counts what is in the local
    /// session file is no cap at all. This is how a test says "somebody else
    /// already has one up".
    pub fn add_foreign_session(&self, pool: &str) -> String {
        let id = self.with_state(|s| {
            let id = (9000..=9099)
                .find(|id| !s.vms.contains_key(id))
                .expect("a free identifier");
            s.vms.insert(
                id,
                Vm {
                    node: "somenode".to_string(),
                    name: "somebody-elses-session".into(),
                    template: false,
                    running: true,
                    tags: "expires-9999999999".into(),
                    pool: pool.to_string(),
                    ..Vm::default()
                },
            );
            id
        });
        id.to_string()
    }

    /// A site-configuration fragment pointing reaper at this stand-in.
    ///
    /// Knowing how to be configured is the provider's business, not the
    /// caller's -- which is what lets a caller drive the whole stack without
    /// naming a hypervisor anywhere in its own source.
    pub fn site_config(&self, token_file: &std::path::Path, pool: &str) -> String {
        format!(
            r#"provider = "proxmox"

[proxmox]
api        = "{}"
node       = "somenode"
pool       = "{pool}"
id_range   = [9000, 9099]
token_file = "{}"
data_storage = "stand-in-storage"
tls        = "insecure"
# Short, so a test exercising the timeout path finishes in seconds rather than
# waiting out a duration chosen for full-copy clones.
task_timeout = "5s"
"#,
            self.url(),
            token_file.display()
        )
    }

    /// The machines that are not templates: the sessions, in other words.
    pub fn session_machines(&self) -> Vec<String> {
        self.with_state(|s| {
            s.vms
                .iter()
                .filter(|(_, vm)| !vm.template)
                .map(|(id, _)| id.to_string())
                .collect()
        })
    }

    /// What was attached to a machine after it was made, by slot.
    pub fn attached_disks(&self, machine: &str) -> BTreeMap<String, String> {
        let id: u32 = machine.parse().expect("handle this provider issued");
        self.with_state(|s| {
            s.vms
                .get(&id)
                .map(|v| v.extra_disks.clone())
                .unwrap_or_default()
        })
    }

    /// The tag string a machine carries.
    pub fn tags_of(&self, machine: &str) -> String {
        let id: u32 = machine.parse().expect("handle this provider issued");
        self.with_state(|s| s.vms.get(&id).map(|v| v.tags.clone()).unwrap_or_default())
    }

    /// Mark a template protected, as a real one should be.
    pub fn protect(&self, machine: &str) {
        let id: u32 = machine.parse().expect("handle this provider issued");
        self.with_state(|s| {
            if let Some(vm) = s.vms.get_mut(&id) {
                vm.protection = true;
            }
        });
    }

    /// Is this machine protected?
    pub fn is_protected(&self, machine: &str) -> bool {
        let id: u32 = machine.parse().expect("handle this provider issued");
        self.with_state(|s| s.vms.get(&id).map(|v| v.protection).unwrap_or(false))
    }

    /// A credential this stand-in accepts.
    ///
    /// What a valid credential looks like is the provider's business too, so a
    /// caller can write one to disk without knowing the shape.
    pub fn credential(&self) -> &'static str {
        "someone@realm!test=secret"
    }

    /// Report this address from every machine's guest agent.
    /// How much room every storage claims to have.
    pub fn storage_has(&self, bytes: u64) {
        self.state.lock().expect("mock state").storage_avail_bytes = bytes;
    }

    /// One (node, storage) pair's free space, leaving its copies on other
    /// nodes alone. The only way to say "this storage is short HERE".
    pub fn storage_on_node_has(&self, node: &str, name: &str, bytes: u64) {
        self.with_state(|s| {
            s.storage_avail_by_pair
                .insert((node.to_string(), name.to_string()), bytes);
        });
    }

    /// One storage's free space, leaving every other storage on the default.
    /// Name a storage's plugin type (`lvmthin`, `zfspool`, `lvm`, ...).
    pub fn storage_is(&self, name: &str, plugintype: &str) {
        self.with_state(|s| {
            s.storage_types
                .insert(name.to_string(), plugintype.to_string());
        });
    }

    /// Make a storage's status report `total` bytes with `used` of them taken.
    pub fn storage_fill(&self, name: &str, total: u64, used: u64) {
        self.with_state(|s| {
            s.storage_fill.insert(name.to_string(), (total, used));
        });
    }

    pub fn storage_named_has(&self, name: &str, bytes: u64) {
        self.state
            .lock()
            .expect("mock state")
            .storage_avail_named
            .insert(name.to_string(), bytes);
    }

    /// Refuse the config write that carries the expiry tag, and only that one.
    pub fn reject_tag_writes(&self, yes: bool) {
        self.with_state(|s| s.reject_tag_writes = yes);
    }

    /// Refuse every destroy, as a hypervisor that will not let go.
    pub fn refuse_destroy(&self, yes: bool) {
        self.with_state(|s| s.refuse_destroy = yes);
    }

    /// Answer the next N task-status polls with a 502.
    pub fn flake_next(&self, n: u32) {
        self.state.lock().expect("mock state").flake_next = n;
    }

    /// Answer the next N task-status polls with the measured 400 "no such
    /// task" -- a node denying a task it does not have.
    pub fn deny_task_status(&self, n: u32) {
        self.state.lock().expect("mock state").task_status_denied = n;
    }

    /// Make this machine real but invisible to the cluster listing.
    pub fn hide_from_listing(&self, id: u32) {
        self.with_state(|s| s.hidden_from_listing.push(id));
    }

    /// Answer the cluster listing with a null rather than a list of machines.
    /// Deny VM.GuestAgent.Audit while leaving every other route working.
    pub fn forbid_agent(&self, forbidden: bool) {
        self.with_state(|s| s.agent_forbidden = forbidden);
    }

    pub fn listing_unreadable(&self, broken: bool) {
        self.with_state(|s| s.listing_unreadable = broken);
    }

    pub fn reports_address(&self, addr: &str) {
        self.with_state(|s| {
            s.agent_interfaces = Some(serde_json::json!([
                {"name": "net0", "ip-addresses": [
                    {"ip-address": addr, "ip-address-type": "ipv4"}
                ]}
            ]));
        });
    }

    /// Leave asynchronous operations unfinished, so callers must time out.
    pub fn stall_operations(&self, stalled: bool) {
        self.with_state(|s| s.tasks_never_finish = stalled);
    }

    /// The machine carrying this name, if one does.
    pub fn machine_named(&self, name: &str) -> Option<String> {
        self.with_state(|s| {
            s.vms
                .iter()
                .find(|(_, vm)| vm.name == name && !vm.template)
                .map(|(id, _)| id.to_string())
        })
    }

    /// Forget a machine, as an external sweeper would.
    pub fn collect(&self, machine: &str) {
        let id: u32 = machine.parse().expect("handle this provider issued");
        self.with_state(|s| {
            s.vms.remove(&id);
        });
    }

    pub fn with_state<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.state.lock().expect("state lock"))
    }

    pub fn vm(&self, id: u32) -> Option<Vm> {
        self.with_state(|s| s.vms.get(&id).cloned())
    }

    /// Paths the provider actually requested, in order.
    pub fn paths(&self) -> Vec<String> {
        self.with_state(|s| s.requests.iter().map(|(_, p)| p.clone()).collect())
    }

    /// Requests as method and path.
    ///
    /// The path alone is not enough to say what happened: reading a template's
    /// configuration and writing a session's tags are both `/config`, and a
    /// test that means the second must be able to say so.
    pub fn calls(&self) -> Vec<(String, String)> {
        self.with_state(|s| s.requests.clone())
    }

    pub fn request_count(&self) -> usize {
        self.with_state(|s| s.requests.len())
    }

    /// Bodies of every `PUT .../config`, in the order they arrived.
    pub fn config_bodies(&self) -> Vec<String> {
        self.with_state(|s| s.config_writes.clone())
    }

    /// Which storage a machine's cloned disks were placed on, if the clone
    /// was told.
    pub fn boot_storage(&self, machine: &str) -> Option<String> {
        let id: u32 = machine.parse().ok()?;
        self.with_state(|s| s.vms.get(&id).and_then(|v| v.boot_storage.clone()))
    }

    /// Add a second node to this stand-in cluster, offering one storage.
    ///
    /// WITHOUT ONE, PLACEMENT CANNOT BE TESTED AT ALL: on a single node the
    /// chosen node and the configured node are the same string, every call
    /// built from either reaches the same path, and an implementation that
    /// ignored the chooser entirely would pass every arm. Measured: four
    /// mutants survived a suite of placement arms written on a one-node
    /// cluster.
    pub fn add_node(&self, node: &str, storage: &str, bytes: u64) {
        self.add_node_with_memory(node, storage, bytes, 64u64 << 30);
    }

    /// The same, saying how much memory that node has.
    ///
    /// Needed because the memory GATE is the half of the rank that decides
    /// whether a node can take a session at all, and a stand-in whose nodes
    /// all have the same memory cannot exercise it.
    pub fn add_node_with_memory(&self, node: &str, storage: &str, bytes: u64, maxmem: u64) {
        self.with_state(|s| {
            s.storages.push((
                node.to_string(),
                storage.to_string(),
                "images,rootdir".to_string(),
            ));
            s.storage_avail_named.insert(storage.to_string(), bytes);
            s.node_load.push((node.to_string(), 0.05, 1 << 30, maxmem));
        });
    }

    /// Copy a template onto another node under the same name, with a new id,
    /// as a real cluster holds per-node copies of one template.
    pub fn copy_template_to(&self, template: &str, node: &str) -> String {
        self.with_state(|s| {
            let from: u32 = template.parse().expect("a template id");
            let src = s.vms.get(&from).expect("the template exists").clone();
            let id = (9000..=9099)
                .find(|id| !s.vms.contains_key(id))
                .expect("a free id");
            s.vms.insert(
                id,
                Vm {
                    node: node.to_string(),
                    ..src
                },
            );
            id.to_string()
        })
    }

    /// Make the hypervisor refuse to allocate a session disk even though its
    /// storage reports room. Machine 9012's case; see the handler.
    pub fn disk_allocation_fails(&self, yes: bool) {
        self.state.lock().expect("mock state").disk_allocation_fails = yes;
    }
}

impl Drop for MockPve {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Unblock the accept loop so the thread can notice and exit.
        let _ = TcpStream::connect(self.addr);
    }
}

fn serve(mut stream: TcpStream, state: &Arc<Mutex<State>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let mut length = 0usize;
    let mut authorized = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            length = v.trim().parse().unwrap_or(0);
        }
        // The value, not just the scheme: a provider change that corrupted
        // the token while keeping the prefix must fail here the way the real
        // API would fail it.
        if lower.starts_with("authorization:")
            && line.contains("PVEAPIToken=someone@realm!test=secret")
        {
            authorized = true;
        }
    }

    let mut body = vec![0u8; length];
    if length > 0 {
        reader.read_exact(&mut body)?;
    }
    let body = String::from_utf8_lossy(&body).to_string();

    let (status, payload) = {
        let mut s = state.lock().expect("state lock");
        s.requests.push((method.clone(), path.clone()));
        // Recorded BEFORE the handler runs, so a write that is refused is
        // still visible: a test about ordering has to see the attempt, not
        // only the ones that landed.
        if method == "PUT" && path.ends_with("/config") {
            s.config_writes.push(body.clone());
        }
        if s.flake_next > 0 && path.contains("/tasks/") {
            s.flake_next -= 1;
            (502u16, json!({"errors": "bad gateway (mock flake)"}))
        } else if s.task_status_denied > 0 && path.contains("/tasks/") {
            s.task_status_denied -= 1;
            (
                400u16,
                json!({"data": null, "message": "Parameter verification failed.\n",
                       "errors": {"upid": "no such task"}}),
            )
        } else if !authorized {
            (401u16, json!({"errors": "no ticket"}))
        } else if s.unauthorized {
            (403, json!({"errors": "permission denied"}))
        } else {
            route(&mut s, &method, &path, &body)
        }
    };

    let body = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
    let reason = match status {
        200 => "OK",
        401 => "authentication failure",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

fn route(s: &mut State, method: &str, path: &str, body: &str) -> (u16, Value) {
    let (path_only, query) = match path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (path, ""),
    };
    let segments: Vec<&str> = path_only.trim_matches('/').split('/').collect();

    // Everything lives under /api2/json.
    let seg = match segments.as_slice() {
        ["api2", "json", rest @ ..] => rest,
        _ => return (404, json!({"errors": "not an api path"})),
    };

    match (method, seg) {
        ("GET", ["version"]) => (200, json!({"data": {"version": "9.1.4", "release": "9.1"}})),

        // THE TYPE DECIDES WHAT IS LISTED, as it does on a real cluster.
        // Ignoring it meant a request for storages was answered with guests,
        // which no caller can tell from a cluster that offers no storage.
        ("GET", ["cluster", "resources"]) if query.contains("type=node") => {
            let rows: Vec<Value> = s
                .node_load
                .iter()
                .map(|(node, cpu, mem, maxmem)| {
                    json!({
                        "type": "node", "id": format!("node/{node}"), "node": node,
                        "status": "online", "cpu": cpu, "maxcpu": 8,
                        "mem": mem, "maxmem": maxmem,
                    })
                })
                .collect();
            (200, json!({ "data": rows }))
        }

        ("GET", ["cluster", "resources"]) if query.contains("type=storage") => {
            let rows: Vec<Value> = s
                .storages
                .iter()
                .map(|(node, name, content)| {
                    // The real listing carries maxdisk and disk, and the
                    // placement gate prices a pair from them. Derived from
                    // the same figure the per-storage status route answers
                    // with, so the two cannot disagree about one storage.
                    let avail = avail_of(s, node, name);
                    let mut row = json!({
                        "type": "storage",
                        "id": format!("storage/{node}/{name}"),
                        "node": node,
                        "storage": name,
                        "content": content,
                        "status": "available",
                        "shared": 0,
                        "plugintype": plugintype_of(s, name),
                    });
                    // ZERO MEANS "WILL NOT SAY", NOT "NOTHING LEFT". That is
                    // what `storage_has(0)` means everywhere else here -- the
                    // status route answers 500 for it -- and a listing that
                    // reported 0 bytes free would turn a storage that cannot
                    // report into one that is full. Different facts, and the
                    // placement gate treats them differently on purpose.
                    if avail > 0 {
                        row["maxdisk"] = json!(avail);
                        row["disk"] = json!(0);
                    }
                    row
                })
                .collect();
            (200, json!({ "data": rows }))
        }

        ("GET", ["cluster", "resources"]) => {
            let _ = query;
            if s.listing_unreadable {
                return (200, json!({ "data": Value::Null }));
            }
            let items: Vec<Value> = s
                .vms
                .iter()
                .filter(|(id, _)| !s.hidden_from_listing.contains(id))
                .map(|(id, vm)| {
                    json!({
                        "vmid": id,
                        "name": vm.name,
                        "tags": vm.tags,
                        "pool": vm.pool,
                        // The real listing carries the node, and a template
                        // map keyed by (name, node) cannot be built without
                        // it. A stand-in that omits a field the caller reads
                        // tests the stand-in. Per MACHINE, not per cluster:
                        // reporting one node for everything is what made the
                        // placement arms pass against code that ignored it.
                        "node": vm.node,
                        "status": if vm.running { "running" } else { "stopped" },
                        "template": if vm.template { 1 } else { 0 },
                        "type": "qemu",
                    })
                })
                .collect();
            (200, json!({ "data": items }))
        }

        ("POST", ["nodes", addressed_node, "qemu", id, "clone"]) => {
            let Some(source) = id.parse::<u32>().ok().and_then(|i| s.vms.get(&i).cloned()) else {
                return (404, json!({"errors": "no such template"}));
            };
            let form = parse_form(body);
            let newid: u32 = form.get("newid").and_then(|v| v.parse().ok()).unwrap_or(0);
            // full=1 is a copy; anything else asks Proxmox for a linked clone,
            // which it grants only on the template's own storage and only
            // where that storage can snapshot. Messages verbatim from a node.
            let full = form.get("full").map(|v| v == "1").unwrap_or(false);
            let source_storage = source
                .boot_storage
                .clone()
                .unwrap_or_else(|| STORAGE.to_string());
            if !full {
                if let Some(target) = form.get("storage") {
                    if *target != source_storage {
                        return (
                            500,
                            json!({"data": Value::Null,
                            "message": "clone failed: can't clone to different storage for linked clone"}),
                        );
                    }
                }
                if !linkable(&plugintype_of(s, &source_storage)) {
                    return (
                        500,
                        json!({"data": Value::Null,
                        "message": "clone failed: Linked clone feature is not supported for drive 'virtio0'"}),
                    );
                }
            }
            if s.vms.contains_key(&newid) {
                // Verbatim from a live node, including the oddity that the
                // message names the identifier being created while the URL
                // names the template it is being cloned from.
                return (
                    500,
                    json!({
                        "data": Value::Null,
                        "message": format!("unable to create VM {newid}: config file already exists")
                    }),
                );
            }
            let vm = Vm {
                name: form.get("name").cloned().unwrap_or_default(),
                // A clone lands on the node the request was addressed to,
                // which is how a chooser's decision becomes a fact.
                node: addressed_node.to_string(),
                tags: String::new(),
                running: false,
                template: false,
                pool: form.get("pool").cloned().unwrap_or_default(),
                // Inherited from the source, exactly as Proxmox does it.
                protection: source.protection,
                cores: source.cores,
                memory: source.memory,
                extra_disks: BTreeMap::new(),
                // Where the full clone was told to put the disks; absent
                // means it was not told, and they stay with the source.
                // A full clone lands where it was told, or where the source
                // keeps its disks; a linked clone has no storage of its own
                // and a node reports the template's.
                boot_storage: if full {
                    form.get("storage").cloned().or(source.boot_storage.clone())
                } else {
                    Some(source_storage.clone())
                },
                // Inherited too: a clone of a diskless template is diskless.
                diskless: source.diskless,
                full_clone: Some(full),
                linked_from: if full { None } else { id.parse().ok() },
                description: source.description.clone(),
            };
            s.vms.insert(newid, vm);
            let t = new_task(s, addressed_node);
            (200, json!({ "data": t }))
        }

        ("GET", ["nodes", _node, "qemu", id, "config"]) => match lookup(s, id) {
            // 403 for a machine that is gone, like every per-VM route: the
            // ACL check precedes the existence check on a pool-scoped token.
            None => (
                403,
                json!({"message": format!("Permission check failed (/vms/{id}, VM.Audit)")}),
            ),
            Some(vm) => {
                let mut cfg = json!({
                    "tags": vm.tags,
                    "cores": vm.cores,
                    "memory": vm.memory,
                    // Not a disk, and named to catch a prefix match that thinks
                    // it is.
                    "virtiofs0": "some-share",
                });
                if !vm.diskless {
                    // A boot disk, because a machine without one weighs nothing
                    // and a free-space check would have nothing to weigh.
                    cfg["virtio0"] = json!(format!("{STORAGE}:vm-{id}-disk-0,iothread=1,size=8G"));
                }
                for (bus, spec) in &vm.extra_disks {
                    cfg[bus] = json!(spec);
                }
                (200, json!({ "data": cfg }))
            }
        },

        // How much room a storage has. The stand-in is generous unless a test
        // says otherwise, so only the tests that care have to arrange it.
        ("GET", ["nodes", node, "storage", storage, "status"]) => {
            let avail = avail_of(s, node, storage);
            if avail == 0 {
                return (500, json!({"errors": "storage is not online"}));
            }
            let (total, used) = s.storage_fill.get(*storage).copied().unwrap_or((avail, 0));
            (
                200,
                json!({"data": {"avail": avail, "total": total, "used": used,
                                  "type": plugintype_of(s, storage)}}),
            )
        }

        ("PUT", ["nodes", _node, "qemu", id, "config"]) => {
            if s.reject_config_writes {
                return (500, json!({"errors": "configuration write refused"}));
            }
            if s.reject_tag_writes && body.contains("tags=") {
                return (500, json!({"errors": "configuration write refused (tags)"}));
            }
            let Some(key) = id.parse::<u32>().ok() else {
                return (404, json!({"errors": "no such machine"}));
            };
            let form = parse_form(body);

            // AN ALLOCATION THAT FAILS AFTER THE FIGURE SAID IT WOULD NOT.
            //
            // This is machine 9012's shape and the reason it is not derived
            // from `storage_avail_bytes`: the provider ALREADY refuses a
            // session up front when the reported free space is too small, so
            // a mock that failed the allocation whenever the figure was small
            // could only reproduce a case the provider never reaches. What
            // happened on 9012 is that the figure said yes and lvcreate said
            // no -- a check is not the operation -- so that divergence is
            // what this models, and a test asks for it explicitly.
            //
            // The whole PUT fails together, applying nothing, which is what
            // left 9012 with neither its tag nor its cleared protection.
            if s.disk_allocation_fails
                && form.keys().any(|k| {
                    k.starts_with("virtio") || k.starts_with("scsi") || k.starts_with("sata")
                })
            {
                return (
                    500,
                    json!({"message": format!(
                        "lvcreate 'stand-in/vm-{key}-disk-1' error:   Volume group \
                         \"stand-in\" has insufficient free space (5507 extents): \
                         16384 required."
                    )}),
                );
            }

            // 403 for a machine that is gone, like every per-VM route: the
            // ACL check precedes the existence check on a pool-scoped token.
            let Some(vm) = s.vms.get_mut(&key) else {
                return (
                    403,
                    json!({"message": format!("Permission check failed (/vms/{key}, VM.Config.Options)")}),
                );
            };
            if let Some(t) = form.get("tags") {
                vm.tags = t.clone();
            }
            if let Some(p) = form.get("protection") {
                vm.protection = p != "0";
            }
            if let Some(d) = form.get("description") {
                vm.description = Some(d.clone());
            }
            if let Some(c) = form.get("cores").and_then(|v| v.parse().ok()) {
                vm.cores = Some(c);
            }
            if let Some(m) = form.get("memory").and_then(|v| v.parse().ok()) {
                vm.memory = Some(m);
            }
            // Anything shaped like a disk slot is a disk being attached.
            for (k, v) in &form {
                if k.starts_with("virtio") || k.starts_with("scsi") || k.starts_with("sata") {
                    vm.extra_disks.insert(k.clone(), v.clone());
                }
            }
            (200, json!({ "data": null }))
        }

        ("GET", ["nodes", _node, "qemu", id, "status", "current"]) => match lookup(s, id) {
            Some(vm) => (
                200,
                json!({"data": {
                    "status": if vm.running { "running" } else { "stopped" },
                    "vmid": id,
                }}),
            ),
            // 403, not 404, exactly as the real API answers: the ACL check on
            // /vms/<id> precedes the existence check, and a machine that is
            // gone has no ACL entry. This distinction cost a bug.
            None => (
                403,
                json!({"message": "Permission check failed (/vms/x, VM.Audit)"}),
            ),
        },

        ("POST", ["nodes", node, "qemu", id, "status", action]) => {
            let Some(key) = id.parse::<u32>().ok() else {
                return (404, json!({"errors": "no such machine"}));
            };
            let running = match *action {
                "start" => true,
                "stop" => false,
                _ => return (404, json!({"errors": "no such action"})),
            };
            // Same 403-before-existence rule as every per-VM route.
            let Some(vm) = s.vms.get_mut(&key) else {
                return (
                    403,
                    json!({"message": format!("Permission check failed (/vms/{key}, VM.PowerMgmt)")}),
                );
            };
            vm.running = running;
            let t = new_task(s, node);
            (200, json!({ "data": t }))
        }

        ("DELETE", ["nodes", node, "qemu", id]) => {
            let Some(key) = id.parse::<u32>().ok() else {
                return (404, json!({"errors": "no such machine"}));
            };
            // Refuses what the real thing refuses. A stand-in that is kinder
            // than the API it stands in for tests only itself -- this one has
            // already hidden two bugs that live use found immediately.
            if s.refuse_destroy {
                return (500, json!({"errors": "destroy refused (stand-in)"}));
            }
            if s.vms.get(&key).map(|v| v.protection).unwrap_or(false) {
                return (500, json!({"errors": "protection mode enabled"}));
            }
            if s.vms.get(&key).map(|v| v.running).unwrap_or(false) {
                return (500, json!({"message": "VM is running - destroy failed"}));
            }
            if s.vms.remove(&key).is_none() {
                // Same 403-before-existence rule as every per-VM route.
                return (
                    403,
                    json!({"message": format!("Permission check failed (/vms/{key}, VM.Allocate)")}),
                );
            }
            let t = new_task(s, node);
            (200, json!({ "data": t }))
        }

        ("GET", ["nodes", _node, "qemu", id, "agent", "network-get-interfaces"]) => {
            // Observed live on a pool-scoped token: a missing machine answers
            // 403, because the ACL check precedes the existence check -- same
            // as status/current below. The permission text is all a caller
            // gets, and it reads like the wrong problem entirely.
            if lookup(s, id).is_none() {
                return (
                    403,
                    json!({"message": format!("Permission check failed (/vms/{id}, VM.GuestAgent.Audit)")}),
                );
            }
            // The machine exists and the credential is good; this one right
            // is missing. Same wording the real API uses.
            if s.agent_forbidden {
                return (
                    403,
                    json!({"message": format!("Permission check failed (/vms/{id}, VM.GuestAgent.Audit)")}),
                );
            }
            // Observed live: a machine that exists but is stopped.
            if !s
                .vms
                .get(&id.parse::<u32>().unwrap_or(0))
                .map(|v| v.running)
                .unwrap_or(false)
            {
                return (500, json!({"message": format!("VM {id} is not running")}));
            }
            if s.agent_unavailable {
                return (500, json!({"errors": "QEMU guest agent is not running"}));
            }
            let result = s.agent_interfaces.clone().unwrap_or_else(|| json!([]));
            (200, json!({ "data": { "result": result } }))
        }

        ("GET", ["nodes", node, "tasks", upid, "status"]) => match s.tasks.get(*upid) {
            Some(t) if t.node == *node => (
                200,
                json!({"data": {"status": t.status, "exitstatus": t.exitstatus, "upid": upid}}),
            ),
            // What PVE answered on 2026-12-29 for a task of another node.
            _ => (
                400,
                json!({"data": null, "message": "Parameter verification failed.\n",
                       "errors": {"upid": "no such task"}}),
            ),
        },

        _ => (
            404,
            json!({ "errors": format!("unrouted: {method} {path_only}") }),
        ),
    }
}

/// What one node says this storage has free.
///
/// THE ONE PLACE THAT ANSWERS IT. The per-storage status route and the cluster
/// listing both report free space, and a stand-in whose two reporters could
/// disagree about one storage would let a provider pass by reading the
/// friendlier of them. Pair first, then the figure by name, then the default.
fn avail_of(s: &State, node: &str, storage: &str) -> u64 {
    s.storage_avail_by_pair
        .get(&(node.to_string(), storage.to_string()))
        .or_else(|| s.storage_avail_named.get(storage))
        .copied()
        .unwrap_or(s.storage_avail_bytes)
}

fn plugintype_of(s: &State, storage: &str) -> String {
    s.storage_types
        .get(storage)
        .cloned()
        .unwrap_or_else(|| "lvm".to_string())
}

/// The storage types on which Proxmox can make a linked clone.
fn linkable(plugintype: &str) -> bool {
    matches!(plugintype, "lvmthin" | "zfspool" | "rbd" | "btrfs")
}

fn lookup(s: &State, id: &str) -> Option<Vm> {
    id.parse::<u32>().ok().and_then(|i| s.vms.get(&i).cloned())
}

fn new_task(s: &mut State, node: &str) -> String {
    let upid = format!("UPID:{node}:0000:0000:0000:task:{}:cal@pve:", s.task_seq);
    s.task_seq += 1;

    let task = if s.tasks_never_finish {
        Task {
            status: "running".into(),
            exitstatus: String::new(),
            node: node.to_string(),
        }
    } else if let Some(reason) = s.next_task_fails.take() {
        Task {
            status: "stopped".into(),
            exitstatus: reason,
            node: node.to_string(),
        }
    } else {
        Task {
            status: "stopped".into(),
            exitstatus: "OK".into(),
            node: node.to_string(),
        }
    };

    s.tasks.insert(upid.clone(), task);
    upid
}

fn parse_form(body: &str) -> BTreeMap<String, String> {
    body.split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (percent_decode(k), percent_decode(v)))
        .collect()
}

/// Enough percent-decoding for form bodies. Tags contain semicolons, which are
/// encoded, so this is load-bearing rather than decorative.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

//! The Proxmox VE provider.
//!
//! Everything Proxmox-shaped lives behind this crate boundary: numeric machine
//! identifiers and the range reaper may touch, resource pools, asynchronous
//! task handles, API token authentication and TLS policy. A lint guard fails
//! the build if any of that vocabulary appears in the core or the CLI.
//!
//! The contract this satisfies is written out in `docs/providers.md`.

pub mod config;
pub mod discovery;
pub mod http;
pub mod ids;
/// A stand-in API for tests. Behind a feature so that other crates -- the CLI,
/// principally -- can drive the whole stack against a fake hypervisor without
/// it ever being compiled into a shipped binary.
#[cfg(any(test, feature = "mock"))]
pub mod mock;
pub mod placement;
pub mod tags;
pub mod templates;

use std::net::IpAddr;
use std::time::{Duration, SystemTime};

use reaper_core::provider::{
    CloneMode, CreateRequest, Finding, Health, MachineRef, MachineSummary, Provider, ProviderError,
    RegisteredGuest, Result,
};
use serde_json::Value;

pub use config::Config;

pub struct Proxmox {
    config: Config,
    client: http::Client,
    poll_interval: Duration,
    /// The last set of addresses a guest agent reported, as it was printed.
    ///
    /// `address` is polled every few seconds while a machine boots, so the
    /// note below would otherwise repeat until it buried everything else.
    /// Keyed on nothing but the text: what is worth saying again is a set that
    /// has *changed*, which is exactly the moment a lease arrived.
    reported: std::sync::Mutex<Option<String>>,
}

impl Proxmox {
    /// Build a provider from the `[proxmox]` table the core carried through.
    pub fn from_table(table: &toml::Value) -> Result<Proxmox> {
        let config = config::from_table(table).map_err(|e| ProviderError::Config(e.to_string()))?;
        let token = config::read_token(&config.token_file)
            .map_err(|e| ProviderError::Config(e.to_string()))?;
        Self::with_token(config, token)
    }

    pub fn with_token(config: Config, token: String) -> Result<Proxmox> {
        let client = http::Client::new(&config, token)?;
        Ok(Proxmox {
            config,
            client,
            poll_interval: Duration::from_secs(2),
            reported: std::sync::Mutex::new(None),
        })
    }

    /// Poll faster than production would. For tests only, so that a suite
    /// exercising task handling does not spend its life asleep.
    pub fn set_poll_interval(&mut self, d: Duration) {
        self.poll_interval = d;
    }

    fn node(&self) -> &str {
        &self.config.node
    }

    /// Which node this machine is actually on.
    ///
    /// ASKED OF THE CLUSTER, NOT OF CONFIGURATION OR OF THE RECORD. Every
    /// per-machine call is `/nodes/{node}/...`, and sending one to the wrong
    /// node is not a miss: the reply is "no such machine", which reads
    /// exactly like a machine somebody already destroyed. A `down` that
    /// believes that forgets a session still running and still costing room.
    ///
    /// The listing is authoritative where a record is only a memory: it
    /// follows a machine that was migrated between nodes by a hand this tool
    /// never saw. That is worth one GET per operation -- these are already
    /// multi-call network operations, and a cache that can go stale would
    /// reintroduce exactly the failure above.
    ///
    /// A machine the listing does not show falls back to the configured node,
    /// because that is the only node a single-node site has and the listing
    /// is known to hide a configuration that exists on disk. The caller then
    /// gets that node's own answer, which for a machine that is genuinely
    /// gone is the honest "no such machine".
    fn node_of(&self, id: u32) -> String {
        let listed = self
            .client
            .get("/cluster/resources?type=vm")
            .ok()
            .and_then(|v| {
                v.as_array().and_then(|rows| {
                    rows.iter()
                        .find(|r| r.get("vmid").and_then(Value::as_u64) == Some(u64::from(id)))
                        .and_then(|r| r.get("node").and_then(Value::as_str))
                        .map(str::to_string)
                })
            });
        listed.unwrap_or_else(|| self.node().to_string())
    }

    fn wait(&self, task: &Value) -> Result<()> {
        let upid = task.as_str().ok_or_else(|| ProviderError::Api {
            status: 200,
            message: "expected a task handle, got something else".into(),
        })?;
        // Poll the node the task runs on, which the UPID names, never the
        // configured one: since placement a clone runs on whichever node was
        // chosen, and a node answers another node's UPID with "no such task".
        let node = http::upid_node(upid).ok_or_else(|| ProviderError::Api {
            status: 200,
            message: format!("task handle {upid:?} does not name a node"),
        })?;
        http::wait_for_task(
            &self.client,
            node,
            upid,
            self.config.task_timeout,
            self.poll_interval,
        )
    }

    /// Does this machine still exist, as far as we are concerned?
    ///
    /// Not as simple as asking. For a machine that no longer exists the API
    /// answers 403, not 404 -- the ACL check on /vms/<id> runs before the
    /// existence check, and there is no ACL entry for a machine that is gone.
    /// A refusal is therefore ambiguous: gone, or a credential problem.
    ///
    /// It is disambiguated by consulting the listing, which uses a different
    /// permission. If the listing works, the credential is fine, and a machine
    /// absent from it is genuinely gone. If the listing itself fails, the
    /// original refusal is propagated rather than guessed at -- reporting a
    /// live machine as gone would drop the session that is the only convenient
    /// record of it.
    fn still_exists(&self, id: u32) -> Result<bool> {
        match self.client.get(&format!(
            "/nodes/{}/qemu/{id}/status/current",
            self.node_of(id)
        )) {
            Ok(_) => Ok(true),
            Err(e @ (ProviderError::NotFound(_) | ProviderError::Unauthorized(_))) => {
                let listed = self.occupied_in_range()?;
                if listed.contains(&id) {
                    Err(e)
                } else {
                    Ok(false)
                }
            }
            Err(e) => Err(e),
        }
    }

    /// The 403 trap, in one place: on a pool-scoped token every per-VM route
    /// answers a *gone* machine with "Permission check failed", because the
    /// ACL check precedes the existence check. Any refusal for a machine the
    /// cluster listing no longer shows means gone, not forbidden. Observed
    /// live during acceptance; address() and destroy() learned it first, and
    /// this is what holds their siblings to the same reading.
    fn disambiguate(&self, id: u32, e: ProviderError) -> ProviderError {
        if matches!(
            e,
            ProviderError::NotFound(_) | ProviderError::Unauthorized(_)
        ) {
            match self.occupied_in_range() {
                Ok(listed) if !listed.contains(&id) => {
                    return ProviderError::NotFound(format!("machine {id} no longer exists"));
                }
                _ => {}
            }
        }
        e
    }

    fn is_running(&self, id: u32) -> Result<bool> {
        let s = self.client.get(&format!(
            "/nodes/{}/qemu/{id}/status/current",
            self.node_of(id)
        ))?;
        Ok(s.get("status").and_then(Value::as_str) == Some("running"))
    }

    /// Wait for a machine to actually be stopped.
    ///
    /// The stop task completing and the machine being stopped are not quite the
    /// same instant, and deleting in the gap fails.
    fn await_stopped(&self, id: u32) -> Result<()> {
        let deadline = std::time::Instant::now() + self.config.task_timeout;
        loop {
            if !self.is_running(id)? {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(ProviderError::OutcomeUnknown {
                    detail: format!(
                        "machine {id} was still running {}s after being asked to stop",
                        self.config.task_timeout.as_secs()
                    ),
                    machine: Some(MachineRef::new(id.to_string())),
                });
            }
            std::thread::sleep(self.poll_interval);
        }
    }

    /// The machine's current tag string, or empty if it carries none.
    fn tags_of(&self, id: u32) -> Result<String> {
        let cfg = self
            .client
            .get(&format!("/nodes/{}/qemu/{id}/config", self.node_of(id)))?;
        Ok(cfg
            .get("tags")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    /// Refuse a session that would leave a storage too full.
    ///
    /// What a session costs is the template's disks copied whole -- this
    /// storage has no snapshots, so a clone is a byte-for-byte copy -- plus the
    /// blank pool disk. Those can land on different storages, so the need is
    /// totalled per storage and each is checked against its own free space.
    /// Where this session should go, and which template to clone there.
    ///
    /// THIS IS THE CALL THAT MAKES A POOL A POOL. Everything under
    /// `placement`, `discovery` and `templates` was tested library code that
    /// nothing invoked until here; without it a site with free space on a
    /// second node still refuses sessions, which is what it did all of
    /// 2026-12-29 while 70% of the cluster's free space sat unreachable.
    ///
    /// The order is cal's: resolve the configured selectors against what the
    /// cluster offers, drop pairs that cannot hold the session AT ALL, then
    /// rank what survives by node load and take the least loaded. Disk is a
    /// hard stop and load is a preference, and neither stands in for the
    /// other.
    fn choose(
        &self,
        template: u32,
        req: &CreateRequest,
    ) -> Result<(placement::Pair, u32, Linkage)> {
        let data_disk_gb = req.data_disk_gb;
        // THE GUEST LISTING IS READ ONCE, UP FRONT, because two questions
        // need it: which identifier the template has on each node, and how
        // much memory a clone of it will want.
        let vms = self.client.get("/cluster/resources?type=vm")?;
        let storages = self.client.get("/cluster/resources?type=storage")?;
        let found = discovery::pairs_from(&storages)
            .map_err(|message| ProviderError::Api { status: 0, message })?;
        let pool = placement::resolve(&self.config.placement, &found.pairs).map_err(|why| {
            ProviderError::Refused(if found.pairs.is_empty() {
                format!("{why} -- {}", found.why_empty())
            } else {
                why
            })
        })?;

        // What a session costs on the storage it lands on: the template's own
        // disks plus the blank session disk. Priced once from the template,
        // because a clone of it costs the same wherever it goes.
        let cost = self.clone_cost(template, data_disk_gb)?;
        let floor = u64::from(self.config.min_free_gb) * GIB;

        // Free space per pair, from the same listing the pairs came from, so
        // the figure and the candidate cannot disagree about which storage
        // they describe.
        let rows = storages.as_array().cloned().unwrap_or_default();
        let room: Vec<(placement::Pair, placement::Room)> = pool
            .iter()
            .map(|pair| {
                let free = rows
                    .iter()
                    .find(|r| {
                        r.get("node").and_then(Value::as_str) == Some(pair.node.as_str())
                            && r.get("storage").and_then(Value::as_str)
                                == Some(pair.storage.as_str())
                    })
                    .and_then(|r| {
                        let total = r.get("maxdisk").and_then(Value::as_u64)?;
                        let used = r.get("disk").and_then(Value::as_u64)?;
                        total.checked_sub(used)
                    });
                let state = match free {
                    Some(free) => placement::Room::Free(free),
                    None => placement::Room::Unreported,
                };
                (pair.clone(), state)
            })
            .collect();

        let need = placement::Need {
            template: cost,
            session: 0,
            floor,
        };
        let gated = placement::gate(&room, need).map_err(|why| {
            // The gate is pure and cannot name a provider's configuration
            // key. The caller can, and the refusal it replaced told people
            // what to do about it -- losing that would make a clearer
            // message less useful.
            ProviderError::Refused(format!(
                "{why}. Take a session down, or lower [proxmox].min_free_gb if you \
                 mean to run it close"
            ))
        })?;
        let survivors = match gated {
            placement::Gate::Fit(pairs) => pairs,
            placement::Gate::OnlyUnmeasured(pairs) => {
                eprintln!(
                    "reaper: no storage in the pool reported its free space; placing on {} \
                     without checking there is room",
                    pairs
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(" or ")
                );
                pairs
            }
        };

        // Node load decides among what fits. A failure to read it is not a
        // failure to place: the pool already passed the hard gate, so the
        // first survivor is a correct answer, just not the best one.
        let chosen = match self.client.get("/cluster/resources?type=node") {
            Err(e) => {
                eprintln!(
                    "reaper: node load could not be read ({e}); placing on the first pair \
                     that fits rather than the least loaded"
                );
                survivors[0].clone()
            }
            Ok(nodes) => {
                let load = Self::node_load(&nodes);
                match placement::rank(&survivors, &load, Self::session_memory(req, &vms, template))
                {
                    Err(why) => return Err(ProviderError::Refused(why)),
                    Ok(placement::Ranked::Measured(order)) => order[0].clone(),
                    Ok(placement::Ranked::OnlyUnmeasured(order)) => order[0].clone(),
                }
            }
        };

        // The template on THAT node, by name. A bare identifier means
        // something on exactly one node.
        let map = templates::Templates::from_listing(&vms)
            .map_err(|message| ProviderError::Api { status: 0, message })?;
        let on_node = map
            .resolve(&template.to_string(), &chosen.node)
            .map_err(ProviderError::Refused)?;

        // WHAT KIND OF CLONE THE PLACE ALLOWS. Proxmox links a clone only
        // onto the template's own storage, and only where that storage can
        // snapshot; both facts are in hand here -- the storage listing has
        // the type, the template's config has its disks -- so the decision
        // is made where the place is chosen and not guessed at the form.
        let pair_type = rows
            .iter()
            .find(|r| {
                r.get("node").and_then(Value::as_str) == Some(chosen.node.as_str())
                    && r.get("storage").and_then(Value::as_str) == Some(chosen.storage.as_str())
            })
            .and_then(|r| r.get("plugintype").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let template_storages = self.template_storages(on_node)?;
        Ok((
            chosen,
            on_node,
            Linkage {
                pair_type,
                template_storages,
            },
        ))
    }

    /// Every storage the template's disks live on (CD-ROMs aside).
    fn template_storages(&self, template: u32) -> Result<Vec<String>> {
        let config = self.client.get(&format!(
            "/nodes/{}/qemu/{template}/config",
            self.node_of(template)
        ))?;
        let mut out: Vec<String> = Vec::new();
        for (key, value) in config.as_object().into_iter().flatten() {
            if !is_disk_key(key) {
                continue;
            }
            let Some(spec) = value.as_str() else { continue };
            if spec.contains("media=cdrom") {
                continue;
            }
            if let Some((storage, _)) = disk_storage_and_size(spec) {
                if !out.contains(&storage) {
                    out.push(storage);
                }
            }
        }
        Ok(out)
    }

    /// Every node's load, as `/cluster/resources?type=node` reports it.
    ///
    /// A node that carries none of the four figures is `Unreported` rather
    /// than absent: measured on this cluster, a third node answers `online`
    /// with no cpu, maxcpu, mem or maxmem at all, and the rank's own rule is
    /// that a measured node beats a silent one.
    fn node_load(nodes: &Value) -> Vec<(String, placement::NodeLoad)> {
        nodes
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|r| {
                let node = r.get("node").and_then(Value::as_str)?.to_string();
                let load = match (
                    r.get("cpu").and_then(Value::as_f64),
                    r.get("mem").and_then(Value::as_u64),
                    r.get("maxmem").and_then(Value::as_u64),
                ) {
                    (Some(cpu), Some(mem_used), Some(mem_total)) => placement::NodeLoad::Measured {
                        cpu,
                        mem_used,
                        mem_total,
                    },
                    _ => placement::NodeLoad::Unreported,
                };
                Some((node, load))
            })
            .collect()
    }

    /// What a clone of this template costs on the storage it lands on.
    fn clone_cost(&self, template: u32, data_disk_gb: Option<u32>) -> Result<u64> {
        let config = self.client.get(&format!(
            "/nodes/{}/qemu/{template}/config",
            self.node_of(template)
        ))?;
        let mut total = 0u64;
        for (key, value) in config.as_object().into_iter().flatten() {
            if !is_disk_key(key) {
                continue;
            }
            let Some(spec) = value.as_str() else { continue };
            match disk_storage_and_size(spec) {
                Some((_, bytes)) => total += bytes,
                None if !spec.contains("media=cdrom") => eprintln!(
                    "reaper: could not price {key}={spec}; it is not counted toward the room this session needs"
                ),
                None => {}
            }
        }
        if let Some(gb) = data_disk_gb {
            total += u64::from(gb) * GIB;
        }
        Ok(total)
    }

    /// How much memory this session will want, in bytes.
    ///
    /// THIS IS WHAT MAKES CAL'S AMENDMENT RUN. The rank gates on memory a
    /// node cannot hold at all, and a gate handed zero admits everything --
    /// so the figure has to be the real one or the rule is implemented and
    /// switched off. It was switched off until this existed.
    ///
    /// The request's own figure where it states one. Where it does not, the
    /// clone inherits the TEMPLATE's memory, so that is the honest number
    /// and it is already in the listing this call was given. Only when
    /// neither is knowable is it zero, which admits every node -- a
    /// deliberate last resort, since refusing every node over a figure
    /// nobody stated would be worse.
    fn session_memory(req: &CreateRequest, vms: &Value, template: u32) -> u64 {
        if let Some(gb) = req.ram_gb {
            return u64::from(gb) * GIB;
        }
        vms.as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .find(|r| r.get("vmid").and_then(Value::as_u64) == Some(u64::from(template)))
            .and_then(|r| r.get("maxmem").and_then(Value::as_u64))
            .unwrap_or(0)
    }

    fn free_id_avoiding(&self, avoid: &[u32]) -> Result<u32> {
        // Every machine in range, whoever owns it. Identifiers are cluster-wide
        // in Proxmox, so an identifier held by another pool -- or by a template,
        // which `list` deliberately hides -- is still taken. Drawing from the
        // filtered view would hand back an identifier already in use, and the
        // clone would fail on a collision that reads like a race.
        let taken = self.occupied_in_range()?;
        self.config
            .ids
            .iter()
            .find(|id| !taken.contains(id) && !avoid.contains(id))
            .ok_or_else(|| {
                ProviderError::Refused(format!(
                    "every identifier in {} is in use; nothing can be created until \
                     something is destroyed",
                    self.config.ids
                ))
            })
    }

    /// The cluster's virtual machines, or an error.
    ///
    /// Deliberately not "or an empty list". Everything that reads this treats
    /// absence as proof: `free_id` hands out an identifier nothing is using,
    /// `still_exists` reports a machine gone, `list` shows the operator what
    /// they have. A listing that could not be read is *unknown*, and quietly
    /// spelling unknown as empty turns each of those into a confident wrong
    /// answer -- an identifier that is already taken, a live session forgotten
    /// without being destroyed, an empty `reaper list` on a busy cluster.
    fn cluster_vms(&self) -> Result<Vec<Value>> {
        let data = self.client.get("/cluster/resources?type=vm")?;
        data.as_array().cloned().ok_or_else(|| ProviderError::Api {
            status: 200,
            message: format!(
                "/cluster/resources?type=vm answered with {}, not a list of machines. \
                 Nothing can be allocated or judged gone against a listing that \
                 cannot be read",
                kind_of(&data)
            ),
        })
    }

    /// Every identifier in range that is spoken for, regardless of pool, and
    /// including templates.
    ///
    /// This is the allocation view, and it is deliberately wider than `list`:
    /// the question here is "what would collide", not "what is mine".
    fn occupied_in_range(&self) -> Result<Vec<u32>> {
        Ok(self
            .cluster_vms()?
            .iter()
            .filter_map(|item| item.get("vmid").and_then(Value::as_u64))
            .map(|id| id as u32)
            .filter(|id| self.config.ids.contains(*id))
            .collect())
    }

    /// Machines in reaper's pool and inside its identifier range.
    ///
    /// Both conditions, always. The pool alone is not enough: this provider
    /// must never report, still less act on, a machine outside the range it is
    /// permitted to touch.
    fn all_in_pool(&self) -> Result<Vec<(u32, String, String, bool)>> {
        let items = self.cluster_vms()?;

        let mut out = Vec::new();
        for item in items {
            let Some(id) = item.get("vmid").and_then(Value::as_u64) else {
                continue;
            };
            let id = id as u32;
            if !self.config.ids.contains(id) {
                continue;
            }
            if item.get("pool").and_then(Value::as_str) != Some(self.config.pool.as_str()) {
                continue;
            }
            // A template is not a session; it is the thing sessions are made
            // from, and reporting it as one would invite something to destroy it.
            if item.get("template").and_then(Value::as_u64).unwrap_or(0) == 1 {
                continue;
            }

            out.push((
                id,
                item.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                item.get("tags")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                item.get("status").and_then(Value::as_str) == Some("running"),
            ));
        }
        Ok(out)
    }
}

impl Provider for Proxmox {
    fn name(&self) -> &'static str {
        "proxmox"
    }

    fn placed_on(&self, machine: &MachineRef) -> Option<String> {
        let id = self.config.ids.check(machine).ok()?;
        Some(self.node_of(id))
    }

    /// The pool's membership, read from the cluster, is what decides.
    ///
    /// NOT A STRING COMPARISON AGAINST CONFIGURATION. A node named in the
    /// selectors but gone from the cluster is exactly the case that matters,
    /// and only the listing can say so.
    fn accepts_placement(&self, placed_on: &str) -> Result<()> {
        let storages = self.client.get("/cluster/resources?type=storage")?;
        let found = discovery::pairs_from(&storages)
            .map_err(|message| ProviderError::Api { status: 0, message })?;
        // EACH SELECTOR ON ITS OWN, not the pool as a whole.
        //
        // `resolve` refuses the entire set when ANY selector names something
        // the cluster does not offer -- correct for building a pool, where a
        // typo must not quietly shrink it. But this question is narrower: is
        // the place this record names still one of ours? Resolving the whole
        // set would answer "no" for a healthy node because an UNRELATED
        // selector had gone bad, and send someone to the wrong fault while a
        // live session waited.
        let offered: Vec<placement::Pair> = self
            .config
            .placement
            .iter()
            .filter_map(|sel| placement::resolve(std::slice::from_ref(sel), &found.pairs).ok())
            .flatten()
            .collect();
        if offered.iter().any(|p| p.node == placed_on) {
            return Ok(());
        }
        let pool = offered;
        Err(ProviderError::Refused(format!(
            "this session was placed on {placed_on:?}, which the placement pool no \
             longer offers -- it now offers {}. Acting on it would address a machine \
             somewhere this reaper no longer manages, and \"no machine there\" is \
             indistinguishable from one somebody already removed. Put {placed_on:?} \
             back in [proxmox].placement, or take the session down from a reaper that \
             still has it",
            pool.iter()
                .map(|p| p.node.as_str())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }

    fn create(
        &self,
        req: &CreateRequest,
        watch: &dyn reaper_core::provider::CreateWatch,
    ) -> Result<MachineRef> {
        // The template is an identifier too, and cloning *from* outside the
        // permitted range is just as wrong as cloning into it.
        let template = self
            .config
            .ids
            .check(&MachineRef::new(req.template.clone()))
            .map_err(|e| {
                ProviderError::Refused(format!(
                    "the registered template {:?} is not usable: {e}",
                    req.template
                ))
            })?;

        // NO `data_storage` GATE HERE. The session disk is made on the chosen
        // pair's storage (below), so a site that names its placement and no
        // `data_storage` has somewhere to put it: the gate that refused such a
        // site was demanding a value the disk never used, and on a pool whose
        // nodes name their storages differently no single value is right
        // everywhere (#34).

        // WHERE, BEFORE ANYTHING EXISTS. The chooser resolves the configured
        // pool against what the cluster offers, drops every pair that cannot
        // hold this session, and ranks what survives by node load -- so a
        // clone that would run a storage out of space is refused here rather
        // than minutes in with a half-copied disk to clean up. It depends on
        // the template and the requested disk, not on which identifier is
        // chosen, so it is asked once however many identifiers the loop below
        // walks past.
        let (place, template, link) = self.choose(template, req)?;
        let verdict = clone_verdict(&link, &place, self.config.clone_mode, req.clone_mode);

        // An identifier the cluster listing shows as free can still have a
        // configuration file sitting on a node, and then the clone is refused
        // with "config file already exists". That used to end `up`, and every
        // later `up` for the tenant, until somebody cleared it by hand -- the
        // pre-deploy gate simply unavailable for the project. It is a
        // collision, not a catastrophe: note the identifier, take the next
        // one, and say what was stepped over so the leftover can be chased.
        let mut spoken_for: Vec<u32> = Vec::new();
        let (id, machine) = loop {
            let id = self.free_id_avoiding(&spoken_for)?;
            let machine = MachineRef::new(id.to_string());

            // THE RECORD BEFORE THE CLONE. Whoever is watching writes this
            // identifier down now, while nothing exists under it; if they
            // cannot, the create stops here rather than making a machine
            // nobody could find. A death inside the clone below runs no
            // error path, so this is the only line that reaches `down`.
            watch.claimed(&machine)?;

            // pool is always sent. The credential can allocate nowhere else, and
            // omitting it produces a permission error that reads like a bug.
            // THE CHOSEN STORAGE IS SENT, and without it the pair is
            // decorative: a full clone with no `storage` copies each disk to
            // whichever storage the TEMPLATE keeps it on, so the chooser
            // could pick a pair and the machine would land somewhere else
            // entirely -- and the room that was checked would not be the
            // room that was used.
            // A LINKED CLONE NAMES NEITHER: `full` absent asks Proxmox to
            // link, and a `storage` on a linked clone is refused by the node,
            // so the verdict above is what decides the form here.
            let mut form = vec![
                ("newid", id.to_string()),
                ("name", sanitize_name(&req.name)),
                ("pool", self.config.pool.clone()),
            ];
            if let CloneVerdict::Full(_) = verdict {
                form.push(("full", "1".to_string()));
                form.push(("storage", place.storage.clone()));
            }
            let outcome = self
                .client
                .post_form(
                    // The chosen node's own copy of the template, cloned on
                    // that node. A bare identifier names a template on
                    // exactly one node, which is why `choose` returned this
                    // one rather than the configured one.
                    &format!("/nodes/{}/qemu/{template}/clone", place.node),
                    &form,
                )
                // A node refuses a colliding identifier outright, before any
                // task exists; a cluster that got further reports it through
                // the task. Both are the same answer and both arrive here.
                .and_then(|task| self.wait(&task));

            match outcome {
                Ok(()) => break (id, machine),
                Err(e) if identifier_taken(&e) => {
                    // Nothing was created, so nothing may be cleaned up. The
                    // machine behind that identifier belongs to somebody, and
                    // destroying it on the strength of our own failed clone
                    // would be the worst thing this provider could do.
                    eprintln!(
                        "reaper: identifier {id} is taken by something the cluster listing \
                         does not show ({e}); trying the next one. That leftover wants a \
                         human eventually -- nothing here will ever collect it"
                    );
                    // And the record that named it goes: it would aim a
                    // later `down` at that somebody's machine.
                    watch.released(&machine);
                    spoken_for.push(id);
                    if spoken_for.len() >= MAX_ID_COLLISIONS {
                        return Err(ProviderError::Refused(format!(
                            "{} identifier(s) in {} were refused as already existing ({}), \
                             which is too many to be leftovers. Something else is allocating \
                             in this range, or these configurations need clearing on the node",
                            spoken_for.len(),
                            self.config.ids,
                            spoken_for
                                .iter()
                                .map(u32::to_string)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )));
                    }
                }
                Err(e) => return Err(clone_failure(self, template, id, &machine, e)),
            }
        };

        // THE GUARDS GO ON BEFORE ANYTHING THAT CAN FAIL ON STORAGE, AND THEY
        // ARE TWO GUARDS AGAINST TWO VERBS.
        //
        // `protection` answers DESTROY; the expiry tag answers STOP. They are
        // not two spellings of one safety. Machine 9005 proved it: protection
        // held off a destroy while the sweeper stopped it 25 seconds past its
        // tag. A reader meeting them set together is invited to conflate them,
        // so they are named apart here.
        //
        // Between the clone finishing and this succeeding the machine is
        // untagged, which is the one state nothing will ever clean up -- so if
        // this fails, destroy what we just made rather than leaving it. (A
        // *crash* in the same window leaves the untagged machine the sweeper
        // logs for a human. The two look identical afterwards and are not the
        // same thing.)
        //
        // A clone inherits the template's protection flag, and templates are
        // rightly protected -- that is what stops a stray destroy taking the
        // thing every session is made from. But a protected session cannot be
        // destroyed by anything: not `down`, not the sweeper.
        // PROTECTION IS CLEARED ALONE, FIRST, IN A WRITE OF ITS OWN -- issue #35,
        // second shape, machine 9005 on 2026-12-31. The guards used to ride in
        // one PUT with the resources. When that PUT failed the machine was left
        // untagged AND still protected, and the cleanup destroy below met
        // "protection mode enabled" -- because the flag that blocks destroy is
        // cleared by the very write that failed. `down` then met the same 500,
        // and the sweeper cannot take an untagged machine. A human cleared it.
        //
        // Cleared on its own, the one write that can fail for want of
        // resources no longer holds the one flag that makes failure
        // unrecoverable. If THIS write fails, destroy will fail too and the
        // error says so by name; it cannot fail for space.
        if let Err(unprotect_failure) = self.client.put_form(
            &format!("/nodes/{}/qemu/{id}/config", self.node_of(id)),
            &[("protection", "0".to_string())],
        ) {
            let cleanup = self.destroy(&machine);
            return Err(ProviderError::Api {
                status: 0,
                message: match cleanup {
                    Ok(()) => format!(
                        "machine {id} was created but its protection could not be \
                         cleared ({unprotect_failure}); it has been destroyed"
                    ),
                    Err(also) => format!(
                        "machine {id} was created, its protection could not be cleared \
                         ({unprotect_failure}), and so it could not be destroyed either \
                         ({also}). It is PROTECTED and carries no expiry: `qm set {id} \
                         --protection 0` and destroy it by hand"
                    ),
                },
            });
        }
        // THE MACHINE SAYS HOW IT WAS MADE, in the description the web
        // interface shows, because "linked or copied" is the first question
        // anyone pricing a storage will ask of it and the clone form is gone.
        let made = match &verdict {
            CloneVerdict::Linked => format!(
                "reaper: linked clone of {template} on {} ({})",
                place.storage,
                link.type_name()
            ),
            CloneVerdict::Full(why) => format!(
                "reaper: full copy of {template} onto {} ({}): {why}",
                place.storage,
                link.type_name()
            ),
        };
        eprintln!("{made}");
        let mut settings = vec![
            ("tags", tags::encode(req.expires_at)),
            ("description", made),
        ];
        if let Some(cores) = req.cores {
            settings.push(("cores", cores.to_string()));
        }
        if let Some(ram) = req.ram_gb {
            settings.push(("memory", (u64::from(ram) * 1024).to_string()));
        }

        if let Err(tag_failure) = self.client.put_form(
            &format!("/nodes/{}/qemu/{id}/config", self.node_of(id)),
            &settings,
        ) {
            let cleanup = self.destroy(&machine);
            return Err(match cleanup {
                Ok(()) => ProviderError::Api {
                    status: 0,
                    message: format!(
                        "machine {id} was created but could not be given an expiry \
                         ({tag_failure}); it has been destroyed"
                    ),
                },
                Err(also) => ProviderError::Api {
                    status: 0,
                    message: format!(
                        "machine {id} was created, could not be given an expiry \
                         ({tag_failure}), and could not be destroyed either ({also}). \
                         It carries no expiry, so nothing will collect it: destroy {id} by hand"
                    ),
                },
            });
        }

        // THE DISK COMES AFTER, IN A CALL OF ITS OWN, AND THAT IS THE WHOLE
        // FIX FOR 9012.
        //
        // It used to ride along with the guards above, on the reasoning that
        // one call "does not widen the window in which the machine exists
        // without a tag". That reasoning was backwards. Sharing a call does
        // not shorten the untagged window; it makes the window's END depend on
        // the disk succeeding. Proxmox applies a config PUT atomically, so
        // when `lvcreate` ran out of extents on machine 9012 the tag and the
        // cleared protection went down with it -- leaving a machine that was
        // untagged (so the sweeper never reported it) AND still protected (so
        // the cleanup destroy was refused). Nothing could ever collect it and
        // it had to be removed by hand.
        //
        // Split, the guards land first and cannot fail for want of space. A
        // disk failure now leaves a machine that is tagged and unprotected:
        // the destroy below works, and if even that fails the sweeper collects
        // it at its expiry. The untagged window is strictly shorter than
        // before, not longer, because it now ends on a call that touches no
        // storage.
        if let Some(gb) = req.data_disk_gb {
            // The pair's storage, not the configured one: the session disk
            // belongs beside the clone it serves, and the chooser already
            // proved this storage has room for both.
            let storage = &place.storage;
            if let Err(disk_failure) = self.client.put_form(
                &format!("/nodes/{}/qemu/{id}/config", self.node_of(id)),
                &[(self.config.data_bus.as_str(), format!("{storage}:{gb}"))],
            ) {
                let cleanup = self.destroy(&machine);
                return Err(match cleanup {
                    Ok(()) => ProviderError::Api {
                        status: 0,
                        message: format!(
                            "machine {id} was created but its {gb} GiB session disk could \
                             not be attached on {storage} ({disk_failure}); it has been \
                             destroyed"
                        ),
                    },
                    Err(also) => ProviderError::Api {
                        status: 0,
                        message: format!(
                            "machine {id} was created, its {gb} GiB session disk could not \
                             be attached on {storage} ({disk_failure}), and it could not be \
                             destroyed either ({also}). It carries its expiry, so the \
                             sweeper will collect it when that passes -- but it is taking \
                             up room until then"
                        ),
                    },
                });
            }
        }

        Ok(machine)
    }

    fn set_expiry(&self, machine: &MachineRef, at: SystemTime) -> Result<()> {
        let id = self.config.ids.check(machine)?;
        // Read-modify-write. This is a shared cluster and reaper is not the
        // only thing that writes tags; replacing the whole string would discard
        // somebody else's, invisibly.
        let existing = self.tags_of(id).map_err(|e| self.disambiguate(id, e))?;
        let updated = tags::with_expiry(&existing, at);
        self.client
            .put_form(
                &format!("/nodes/{}/qemu/{id}/config", self.node_of(id)),
                &[("tags", updated)],
            )
            .map_err(|e| self.disambiguate(id, e))?;
        Ok(())
    }

    fn start(&self, machine: &MachineRef) -> Result<()> {
        let id = self.config.ids.check(machine)?;
        let task = self
            .client
            .post_form(
                &format!("/nodes/{}/qemu/{id}/status/start", self.node_of(id)),
                &[],
            )
            .map_err(|e| self.disambiguate(id, e))?;
        self.wait(&task)
    }

    fn stop(&self, machine: &MachineRef) -> Result<()> {
        let id = self.config.ids.check(machine)?;
        let task = self
            .client
            .post_form(
                &format!("/nodes/{}/qemu/{id}/status/stop", self.node_of(id)),
                &[],
            )
            .map_err(|e| self.disambiguate(id, e))?;
        self.wait(&task)
    }

    fn destroy(&self, machine: &MachineRef) -> Result<()> {
        let id = self.config.ids.check(machine)?;

        // Already gone is a success, not a failure. The usual reason is the
        // happy one: the sweeper collected an expired machine, doing exactly
        // its job. Reporting that as an error leaves an operator holding a
        // session they cannot clear.
        if !self.still_exists(id)? {
            return Err(ProviderError::NotFound(format!(
                "machine {id} no longer exists"
            )));
        }

        // Stop first if it is running. The API refuses to delete a running
        // machine, so a destroy that did not do this failed every time it was
        // asked to clean up a live session -- which is every time it matters.
        // The sweeper has always worked this way; the two now agree.
        if self.is_running(id)? {
            self.stop(machine)?;
            self.await_stopped(id)?;
        }

        // CLEAR PROTECTION BEFORE DESTROYING, EVERY TIME. A machine that reached
        // this call protected is one of three crash states #35 names (untagged
        // and protected, tagged and protected, tagged and clear), and the
        // first two were undestroyable by anything in this program until a
        // human ran `qm set --protection 0`. Idempotent: clearing an
        // already-clear flag is free, so this is not guarded by a read.
        //
        // BEST EFFORT, AND THE DELETE ARBITRATES. A hypervisor refusing config
        // writes must not block the destroy of a machine that was never
        // protected, so a failed clear is kept rather than returned: if the
        // DELETE then fails too, both are named, and if it succeeds the refused
        // clear changed nothing.
        let unprotect = self.client.put_form(
            &format!("/nodes/{}/qemu/{id}/config", self.node_of(id)),
            &[("protection", "0".to_string())],
        );

        // Same parameters the sweeper uses, deliberately. Disks named in the
        // configuration go either way, so this is not a leak being fixed --
        // but destroy-unreferenced-disks is what clears a disk left behind by
        // a create that failed between attaching one and recording it, and the
        // backstop and the thing it backs up should not disagree about what
        // destroying means.
        let task = match self.client.delete(&format!(
            "/nodes/{}/qemu/{id}?purge=1&destroy-unreferenced-disks=1",
            self.node_of(id)
        )) {
            Ok(t) => t,
            Err(e) => {
                return Err(match unprotect {
                    Err(u) => ProviderError::Api {
                        status: 0,
                        message: format!(
                            "machine {id} could not be destroyed ({e}), and its protection \
                             could not be cleared first either ({u}). If it is protected, \
                             `qm set {id} --protection 0` and destroy it by hand"
                        ),
                    },
                    Ok(_) => e,
                })
            }
        };
        self.wait(&task)
    }

    fn address(&self, machine: &MachineRef) -> Result<Option<IpAddr>> {
        let id = self.config.ids.check(machine)?;
        let path = format!(
            "/nodes/{}/qemu/{id}/agent/network-get-interfaces",
            self.node_of(id)
        );

        let data = match self.client.get(&path) {
            Ok(d) => d,
            // Before the guest agent is up, asking is not an error -- it is
            // the ordinary state of a machine that has only just been started.
            // Observed live: "QEMU guest agent is not running" while booting,
            // and "VM <id> is not running" for a machine that is (perhaps
            // momentarily) stopped. Neither has an address to report yet.
            Err(ProviderError::Api { message, .. })
                if message.contains("guest agent") || message.contains("is not running") =>
            {
                return Ok(None);
            }
            // A machine that is *gone* answers differently depending on the
            // token: a pool-scoped one gets 403, because the ACL check
            // precedes the existence check (the same trap still_exists
            // documents); a root-ish one gets a 500 naming the missing
            // configuration file. Text alone cannot be trusted for the 403 --
            // it reads like a permission problem -- so the cluster listing
            // disambiguates, exactly as it does for destroy.
            Err(e @ (ProviderError::NotFound(_) | ProviderError::Unauthorized(_))) => {
                if self.still_exists(id)? {
                    return Err(e);
                }
                return Err(ProviderError::NotFound(format!(
                    "machine {id} no longer exists"
                )));
            }
            Err(ProviderError::Api { message, .. }) if message.contains("does not exist") => {
                return Err(ProviderError::NotFound(message));
            }
            Err(e) => return Err(e),
        };

        let candidates = usable_addresses(&data);
        // Said out loud when there is a choice to be made, because otherwise
        // the choice is invisible: a session comes up on a v6 address one time
        // and a v4 address the next, and nothing anywhere records that both
        // were on offer. Silent when the guest reports one address, which is
        // the ordinary case and carries no decision.
        if candidates.len() > 1 {
            let line = candidates
                .iter()
                .map(IpAddr::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let mut last = self.reported.lock().unwrap_or_else(|e| e.into_inner());
            if last.as_deref() != Some(line.as_str()) {
                eprintln!(
                    "reaper: machine {id} reports {line}; using {} (IPv4 is preferred where \
                     the guest offers both)",
                    candidates[0]
                );
                *last = Some(line);
            }
        }
        Ok(candidates.into_iter().next())
    }

    fn list(&self) -> Result<Vec<MachineSummary>> {
        Ok(self
            .all_in_pool()?
            .into_iter()
            .map(|(id, name, tag_string, running)| MachineSummary {
                machine: MachineRef::new(id.to_string()),
                name,
                expires_at: tags::expiry_of(&tag_string),
                running,
            })
            .collect())
    }

    /// Staged deliberately: on a pool-scoped token the ACL check precedes the
    /// existence check, so one bad credential yields refusals on everything
    /// downstream. The stages that depend on a failed one report "skipped"
    /// rather than piling on findings that all mean the same broken thing.
    ///
    /// Every probe here uses only what the live token has been proven to
    /// answer -- /version, the cluster listing, per-VM config/status -- and
    /// deliberately not /nodes/<n>/status or /pools/<p>, which need Sys.Audit
    /// and Pool.Audit grants no site is required to have given. The node's
    /// health is evidenced through the template checks, whose requests all
    /// cross it.
    fn summary_bears_name_of(&self, summary: &MachineSummary, session: &str) -> Option<bool> {
        Some(summary.name == sanitize_name(session))
    }

    fn bears_name_of(&self, machine: &MachineRef, session: &str) -> Result<Option<bool>> {
        // Read from the listing rather than the machine's own config: the
        // listing is what every other reconciliation here uses, so one answer
        // cannot disagree with another about whether a machine exists. The
        // comparison itself is delegated, so `down` and `list` cannot drift
        // apart about what counts as the same machine.
        for m in self.list()? {
            if &m.machine == machine {
                return Ok(self.summary_bears_name_of(&m, session));
            }
        }
        // Absent, which is not a mismatch. `destroy` is already idempotent
        // about a machine the sweeper took, and that path reports it properly.
        Ok(None)
    }

    fn diagnose(&self, guests: &[RegisteredGuest]) -> Vec<Finding> {
        let mut out = Vec::new();
        let mut push = |label: &str, health: Health, detail: String| {
            out.push(Finding {
                label: label.into(),
                health,
                detail,
            })
        };
        let skipped = |what: &str| (Health::Warn, format!("skipped: {what}"));

        // Stage 1: is anyone there, and do they know us.
        match self.client.get("/version") {
            Ok(v) => {
                let version = v.get("version").and_then(Value::as_str).unwrap_or("?");
                push(
                    "api",
                    Health::Ok,
                    format!(
                        "{} answers (version {version}) and accepts the credential",
                        self.config.api
                    ),
                );
            }
            Err(ProviderError::Unauthorized(m)) => {
                push(
                    "api",
                    Health::Fail,
                    format!(
                        "{} answers but refuses the credential: {m}",
                        self.config.api
                    ),
                );
                let (h, d) = skipped("the credential is refused");
                push("pool and sweeper", h, d.clone());
                push("templates", h, d.clone());
                push("storage", h, d);
                return out;
            }
            Err(e) => {
                push(
                    "api",
                    Health::Fail,
                    format!(
                        "{} did not answer: {e}. Nothing past this point could be checked",
                        self.config.api
                    ),
                );
                let (h, d) = skipped("the API is unreachable");
                push("pool and sweeper", h, d.clone());
                push("templates", h, d.clone());
                push("storage", h, d);
                return out;
            }
        }

        // Stage 2: the cluster listing, read once; pool visibility and pool
        // hygiene both come from it -- the one view this token provably has.
        let listing = match self.client.get("/cluster/resources?type=vm") {
            Ok(d) => d.as_array().cloned().unwrap_or_default(),
            Err(e) => {
                push(
                    "pool",
                    Health::Fail,
                    format!("the cluster listing failed: {e}"),
                );
                let (h, d) = skipped("the cluster listing failed");
                push("templates", h, d.clone());
                push("storage", h, d);
                self.diagnose_tls(&mut |l, h, d| push(l, h, d));
                return out;
            }
        };

        let in_pool: Vec<&Value> = listing
            .iter()
            .filter(|i| i.get("pool").and_then(Value::as_str) == Some(self.config.pool.as_str()))
            .collect();
        if in_pool.is_empty() {
            push("pool", Health::Fail, format!(
                "pool {} has no members visible to this token -- either it does not exist, it is empty of even templates, or the token cannot see it",
                self.config.pool
            ));
        } else {
            push(
                "pool",
                Health::Ok,
                format!(
                    "pool {} is visible with {} member(s)",
                    self.config.pool,
                    in_pool.len()
                ),
            );
        }

        // Pool hygiene: the states that want a human.
        let now = SystemTime::now();
        let mut expired_seen = false;
        for item in &in_pool {
            let Some(id) = item.get("vmid").and_then(Value::as_u64).map(|v| v as u32) else {
                continue;
            };
            let name = item.get("name").and_then(Value::as_str).unwrap_or("?");
            if item.get("template").and_then(Value::as_u64).unwrap_or(0) == 1 {
                continue;
            }
            if !self.config.ids.contains(id) {
                push("pool hygiene", Health::Warn, format!(
                    "{id} ({name}) is in pool {} but outside {} -- the sweeper refuses to touch it by design, so it is somebody's by hand",
                    self.config.pool, self.config.ids
                ));
                continue;
            }
            let tag_string = item.get("tags").and_then(Value::as_str).unwrap_or("");
            match tags::expiry_of(tag_string) {
                None => push("pool hygiene", Health::Warn, format!(
                    "{id} ({name}) carries no expiry tag: nothing will ever collect it, and it wants a human"
                )),
                Some(at) => {
                    if let Ok(past) = now.duration_since(at) {
                        expired_seen = true;
                        if past > self.config.sweep_within {
                            push("sweeper", Health::Fail, format!(
                                "{id} ({name}) expired {}s ago and is still here, which is longer than sweep_within allows: the sweeper does not appear to be collecting",
                                past.as_secs()
                            ));
                        } else {
                            push("sweeper", Health::Ok, format!(
                                "{id} ({name}) is expired and inside the {}s sweep_within window; the sweeper has time",
                                self.config.sweep_within.as_secs()
                            ));
                        }
                    }
                }
            }
        }
        if !expired_seen {
            push("sweeper", Health::Warn,
                "no expired machine is present, so there is no evidence the sweeper works -- and none that it does not. Only a canary can answer this on a clean pool".to_string());
        }

        // Stage 3: every registered template, deduplicated -- findings
        // attributed per template, guests named together. Storage needs are
        // collected for stage 4.
        let mut storages: std::collections::BTreeMap<String, u64> =
            std::collections::BTreeMap::new();
        let mut checked: std::collections::BTreeMap<&str, Vec<&str>> =
            std::collections::BTreeMap::new();
        for g in guests {
            checked
                .entry(g.template.as_str())
                .or_default()
                .push(g.name.as_str());
        }
        for (template, guest_names) in checked {
            let whose = guest_names.join(", ");
            let id = match self.config.ids.check(&MachineRef::new(template)) {
                Ok(id) => id,
                Err(e) => {
                    push(
                        "template",
                        Health::Fail,
                        format!("template {template} (guest {whose}) is not usable: {e}"),
                    );
                    continue;
                }
            };
            let listed = listing
                .iter()
                .find(|i| i.get("vmid").and_then(Value::as_u64) == Some(u64::from(id)));
            match listed {
                None => {
                    push(
                        "template",
                        Health::Fail,
                        format!("template {id} (guest {whose}) does not exist on the cluster"),
                    );
                    continue;
                }
                Some(item) if item.get("template").and_then(Value::as_u64).unwrap_or(0) != 1 => {
                    push("template", Health::Fail, format!(
                        "{id} (guest {whose}) exists but is not a template -- a clone would copy a machine somebody may be using"
                    ));
                    continue;
                }
                Some(_) => {}
            }
            match self
                .client
                .get(&format!("/nodes/{}/qemu/{id}/config", self.node_of(id)))
            {
                Ok(cfg) => {
                    let mut disks = 0;
                    let mut unpriceable = Vec::new();
                    for (key, value) in cfg.as_object().into_iter().flatten() {
                        if !is_disk_key(key) {
                            continue;
                        }
                        let Some(spec) = value.as_str() else { continue };
                        match disk_storage_and_size(spec) {
                            Some((storage, bytes)) => {
                                disks += 1;
                                let e = storages.entry(storage).or_default();
                                *e = (*e).max(bytes);
                            }
                            None if !spec.contains("media=cdrom") => unpriceable.push(key.clone()),
                            None => {}
                        }
                    }
                    if disks == 0 {
                        push("template", Health::Fail, format!(
                            "template {id} (guest {whose}) has no priceable disk: a clone of it would boot nothing"
                        ));
                    } else if !unpriceable.is_empty() {
                        push("template", Health::Warn, format!(
                            "template {id} (guest {whose}): {} disk(s) priceable, but {} could not be priced and will not count toward room checks",
                            disks,
                            unpriceable.join(", ")
                        ));
                    } else {
                        push("template", Health::Ok, format!(
                            "template {id} (guest {whose}) exists, is a template, and its {disks} disk(s) price cleanly"
                        ));
                    }
                }
                Err(e) => push(
                    "template",
                    Health::Fail,
                    format!(
                        "template {id} (guest {whose}): its configuration could not be read: {}",
                        self.disambiguate(id, e)
                    ),
                ),
            }
        }

        // Stage 3b: the placement pool, resolved against what the cluster
        // actually offers.
        //
        // THIS IS WHERE SESSIONS GO. The paragraph here used to say the create
        // path still placed on the configured node and that this stage was a
        // preview "before anything switches over" -- true when it was written
        // and false since `create` started asking `choose`. A report that
        // describes behavior the code no longer has is worse than no report:
        // it reads perfectly and sends the operator to the wrong node.
        //
        // What it is for now is unchanged in substance: an operator sees the
        // pool their selectors resolve to and whether every template they need
        // exists on every node in it, and Stage 4 prices every node in it.
        // Every node a session could land on, and every (node, storage) the
        // cluster offers. Empty until the pool resolves, and Stage 4 says what
        // it does with an empty one.
        let mut pool_nodes: std::collections::BTreeSet<String> = Default::default();
        let mut offered: Vec<crate::placement::Pair> = Vec::new();
        let mut pool_pairs: Vec<crate::placement::Pair> = Vec::new();
        match self.client.get("/cluster/resources?type=storage") {
            Err(e) => push(
                "placement",
                Health::Warn,
                format!(
                    "the storage listing could not be read, so the placement pool cannot be \
                 resolved: {e}"
                ),
            ),
            Ok(listing) => {
                let found = crate::discovery::pairs_from(&listing);
                match found {
                    Err(why) => push("placement", Health::Fail, why),
                    Ok(found) => {
                        for (what, why) in &found.skipped {
                            push(
                                "placement",
                                Health::Warn,
                                format!("{what} is not a placement candidate: {why}"),
                            );
                        }
                        match crate::placement::resolve(&self.config.placement, &found.pairs) {
                            Err(why) => push(
                                "placement",
                                Health::Fail,
                                if found.pairs.is_empty() {
                                    format!("{why} -- {}", found.why_empty())
                                } else {
                                    why
                                },
                            ),
                            Ok(pool) => {
                                // Stage 4 prices every node in it, and every
                                // pair's storage on its own node, so both have
                                // to outlive this arm.
                                pool_nodes = pool.iter().map(|p| p.node.clone()).collect();
                                pool_pairs = pool.to_vec();
                                offered = found.pairs.clone();
                                push(
                                    "placement",
                                    Health::Ok,
                                    format!(
                                        "the placement pool resolves to {}",
                                        pool.iter()
                                            .map(|p| p.to_string())
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    ),
                                );
                                // EVERY TEMPLATE ON EVERY NODE IN THE POOL,
                                // because a pool whose second node lacks a
                                // template is a pool that will refuse exactly
                                // the sessions it was widened to allow.
                                let nodes: std::collections::BTreeSet<&str> =
                                    pool.iter().map(|p| p.node.as_str()).collect();
                                match self.client.get("/cluster/resources?type=vm") {
                                    Err(e) => push(
                                        "placement",
                                        Health::Warn,
                                        format!(
                                            "the guest listing could not be read, so templates \
                                         cannot be checked across the pool: {e}"
                                        ),
                                    ),
                                    Ok(vms) => {
                                        match crate::templates::Templates::from_listing(&vms) {
                                            Err(why) => push("placement", Health::Fail, why),
                                            Ok(map) => {
                                                for g in guests {
                                                    for node in &nodes {
                                                        match map.resolve(&g.template, node) {
                                                        Ok(v) => push("placement", Health::Ok, format!(
                                                            "guest {}: template {} is {v} on {node}",
                                                            g.name, g.template
                                                        )),
                                                        Err(why) => push("placement", Health::Fail, format!(
                                                            "guest {}: {why}", g.name
                                                        )),
                                                    }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Stage 4: the storages those templates and the session disk live on.
        // The session disk is made on the chosen pair's storage, so the pool's
        // pairs are what to price, each on its own node (#34). `data_storage`
        // is the default pair's storage for a site that names no placement,
        // and the resolved pool already carries that pair; it is priced here
        // by name only when the pool could not be resolved at all, and it is
        // not a gate -- this stage used to Fail on its absence while `up` put
        // every disk on the pair, and pricing it on every pool node warned
        // that the other node "does not offer" a storage it was never meant to.
        if pool_pairs.is_empty() {
            if let Some(ds) = self.config.data_storage.as_ref() {
                storages.entry(ds.clone()).or_default();
            }
        }
        let floor = u64::from(self.config.min_free_gb) * GIB;

        // A STORAGE NAME IS NOT ONE STORAGE, AND THE REPORT IS ABOUT WHERE
        // SESSIONS GO. `local-zfs` exists on every node of this cluster and
        // each copy has its own room: measured 2026-12-29, 202.5 GiB free on
        // one node and 85.5 on the other under that one name. Priced on the
        // configured node alone -- which is what this loop did -- a pool whose
        // other node is below the floor reported healthy, and the operator
        // learned otherwise from an `up` that refused. The create path chooses
        // across the pool, so the report has to price across the pool.
        //
        // With no pool (the listing could not be read, or the selectors
        // resolved to nothing) the configured node is all there is to price,
        // and Stage 3b has already said why the pool is missing.
        let priced: Vec<String> = if pool_nodes.is_empty() {
            vec![self.node().to_string()]
        } else {
            pool_nodes.iter().cloned().collect()
        };
        let mut to_price: std::collections::BTreeSet<(String, String)> = Default::default();
        for storage in storages.keys() {
            for node in &priced {
                to_price.insert((node.clone(), storage.clone()));
            }
        }
        for pair in &pool_pairs {
            to_price.insert((pair.node.clone(), pair.storage.clone()));
        }
        for (node, storage) in to_price {
            let template_need = storages.get(&storage).copied().unwrap_or(0);
            let node = &node;
            {
                // A node that does not offer this storage has no figure to
                // give, and that is reported as what it is and nothing more.
                //
                // NOT A FAILURE, BECAUSE NOTHING HERE MEASURED ONE. Templates
                // commonly sit on a storage that exists on one node only,
                // while the clone's target is the pair's storage -- whether
                // such a clone is refused is a question about the hypervisor
                // that this provider has not asked. Calling it a Fail would
                // put a red line in front of an operator whose site is fine,
                // which is the same defect as the one above with the sign
                // flipped: a report that describes something other than the
                // system. Stage 3b prints what it passed over and why.
                if !offered.is_empty()
                    && !offered
                        .iter()
                        .any(|p| p.node == *node && p.storage == storage)
                {
                    push("storage", Health::Warn, format!(
                        "{node} does not offer storage {storage}, so its room there could not be priced (the placement lines above say what this cluster offers)"
                    ));
                    continue;
                }
                match self
                    .client
                    .get(&format!("/nodes/{node}/storage/{storage}/status"))
                {
                    Ok(status) => {
                        // A thin pool that fills takes every volume on it
                        // read-only at once, sessions and templates alike,
                        // and nothing in a clone's own figures says it is
                        // coming. Eighty percent is the line where a person
                        // should be told, well before the gate above bites.
                        let ty = status.get("type").and_then(Value::as_str).unwrap_or("");
                        if linkable(ty) {
                            if let (Some(total), Some(used)) = (
                                status.get("total").and_then(Value::as_u64),
                                status.get("used").and_then(Value::as_u64),
                            ) {
                                if total > 0
                                    && used.saturating_mul(100) / total >= THIN_FILL_WARN_PERCENT
                                {
                                    push("storage", Health::Warn, format!(
                                        "{storage} on {node} is {}% full ({} of {}); a thin pool that fills takes every volume on it read-only, sessions included: thin it or stop placing sessions there",
                                        used.saturating_mul(100) / total, gib(used), gib(total)
                                    ));
                                }
                            }
                        }
                        match status.get("avail").and_then(Value::as_u64) {
                        Some(avail) if avail < floor + template_need => {
                            push("storage", Health::Fail, format!(
                                "{storage} on {node} has {} free, under the {} floor plus the {} a clone would take: sessions placed there will be refused",
                                gib(avail), gib(floor), gib(template_need)
                            ))
                        }
                        Some(avail) => push("storage", Health::Ok, format!(
                            "{storage} on {node} has {} free ({} floor)",
                            gib(avail), gib(floor)
                        )),
                        None => push("storage", Health::Warn, format!(
                            "{storage} on {node} answered without a free-space figure; room checks will proceed unchecked against it"
                        )),
                    }
                    }
                    Err(e) => push(
                        "storage",
                        Health::Fail,
                        format!("{storage} on {node} did not answer: {e}"),
                    ),
                }
            }
        }

        self.diagnose_clone_mode(guests, &mut |l, h, d| push(l, h, d));
        self.diagnose_agent_right(guests, &mut |l, h, d| push(l, h, d));
        self.diagnose_tls(&mut |l, h, d| push(l, h, d));
        out
    }
}

impl Proxmox {
    /// Whether this credential may read a guest agent.
    ///
    /// `doctor` checked that the token AUTHENTICATES and never that it is
    /// PERMITTED, so a token denied VM.GuestAgent.Audit produced a clean
    /// report while every `up` was doomed: the agent route is where reaper
    /// learns a session's address and there is no second source.
    ///
    /// ASKED OF A TEMPLATE, so nothing is created and nothing is started. On
    /// this route the ACL check precedes the existence-and-state check, which
    /// is usually a trap and is the measurement here: a credential that MAY
    /// ask about a machine that is not running is told "VM <id> is not
    /// running", and one that may not is told 403. That difference separates
    /// "not allowed to ask" from "nothing to report", which is the same pair
    /// `address` has to tell apart at runtime.
    /// One line per registered guest: on which of the configured pairs a
    /// session links, and where every session is a whole copy and why.
    fn diagnose_clone_mode(
        &self,
        guests: &[RegisteredGuest],
        push: &mut dyn FnMut(&str, Health, String),
    ) {
        if guests.is_empty() {
            return;
        }
        let (rows, pool) = match self.client.get("/cluster/resources?type=storage") {
            Ok(storages) => {
                let rows = storages.as_array().cloned().unwrap_or_default();
                let pool = discovery::pairs_from(&storages)
                    .ok()
                    .and_then(|found| placement::resolve(&self.config.placement, &found.pairs).ok())
                    .unwrap_or_default();
                (rows, pool)
            }
            Err(e) => {
                push(
                    "clone",
                    Health::Warn,
                    format!("skipped: the storage listing did not answer ({e})"),
                );
                return;
            }
        };
        for g in guests {
            let Ok(id) = g.template.parse::<u32>() else {
                continue;
            };
            let storages = match self.template_storages(id) {
                Ok(s) => s,
                Err(e) => {
                    push("clone", Health::Warn, format!(
                        "guest {}: template {id}'s disks could not be read ({e}); whether its sessions link is unknown", g.name
                    ));
                    continue;
                }
            };
            let mut linking: Vec<String> = Vec::new();
            let mut first_why: Option<String> = None;
            for pair in &pool {
                let pair_type = rows
                    .iter()
                    .find(|r| {
                        r.get("node").and_then(Value::as_str) == Some(pair.node.as_str())
                            && r.get("storage").and_then(Value::as_str)
                                == Some(pair.storage.as_str())
                    })
                    .and_then(|r| r.get("plugintype").and_then(Value::as_str))
                    .unwrap_or("")
                    .to_string();
                let link = Linkage {
                    pair_type,
                    template_storages: storages.clone(),
                };
                match clone_verdict(&link, pair, self.config.clone_mode, CloneMode::Auto) {
                    CloneVerdict::Linked => linking.push(pair.to_string()),
                    CloneVerdict::Full(why) => {
                        first_why.get_or_insert(why);
                    }
                }
            }
            if linking.is_empty() {
                push(
                    "clone",
                    Health::Warn,
                    format!(
                        "guest {}: every session from template {id} is a full copy -- {}",
                        g.name,
                        first_why.unwrap_or_else(|| "no configured pair can link it".to_string())
                    ),
                );
            } else {
                push(
                    "clone",
                    Health::Ok,
                    format!(
                        "guest {}: sessions from template {id} link on {}{}",
                        g.name,
                        linking.join(", "),
                        if linking.len() < pool.len() {
                            "; on any other pair they are full copies"
                        } else {
                            ""
                        }
                    ),
                );
            }
        }
    }

    fn diagnose_agent_right(
        &self,
        guests: &[RegisteredGuest],
        push: &mut dyn FnMut(&str, Health, String),
    ) {
        let Some(id) = guests
            .iter()
            .find_map(|g| self.config.ids.check(&MachineRef::new(&g.template)).ok())
        else {
            push(
                "guest agent",
                Health::Warn,
                "no usable template to ask, so it is unknown whether this credential may read a guest agent -- the right every session's address depends on".to_string(),
            );
            return;
        };

        let path = format!(
            "/nodes/{}/qemu/{id}/agent/network-get-interfaces",
            self.node_of(id)
        );
        match self.client.get(&path) {
            Err(ProviderError::Unauthorized(m)) => push(
                "guest agent",
                Health::Fail,
                format!(
                    "this credential is denied the guest agent on template {id}: {m}. reaper learns a session's address from that route and nowhere else, so `up` will make a machine and then fail to reach it every time. Grant VM.GuestAgent.Audit on {}",
                    self.config.pool
                ),
            ),
            // A state, not a refusal: being told the machine is not running
            // is proof the question was allowed.
            Err(ProviderError::Api { ref message, .. })
                if message.contains("not running") || message.contains("guest agent") =>
            {
                push(
                    "guest agent",
                    Health::Ok,
                    format!("this credential may read the guest agent (template {id} answered about its state)"),
                )
            }
            Ok(_) => push(
                "guest agent",
                Health::Ok,
                format!("this credential may read the guest agent (template {id} answered)"),
            ),
            // Anything else is not evidence either way, and saying "ok" here
            // would be the very thing this check exists to stop.
            Err(e) => push(
                "guest agent",
                Health::Warn,
                format!("could not tell whether this credential may read the guest agent: {e}"),
            ),
        }
    }

    fn diagnose_tls(&self, push: &mut dyn FnMut(&str, Health, String)) {
        match &self.config.tls {
            crate::config::Tls::Insecure => push("tls", Health::Warn,
                "certificate verification is disabled: anyone between here and the node can read the token and rewrite replies. Export the node's CA and set tls = \"ca-file\"".to_string()),
            _ => push("tls", Health::Ok, "certificate verification is on".to_string()),
        }
    }
}

/// How many colliding identifiers to step over before calling it a pattern.
///
/// One or two are leftovers -- a destroy that did not finish, a configuration
/// the cluster listing has not caught up with. Eight in a row is something else
/// allocating in this range, and walking the whole range to find out would take
/// a very long time and make a very confusing log.
const MAX_ID_COLLISIONS: usize = 8;

/// Does this failure mean the identifier we asked for is already spoken for?
///
/// Two spellings have been seen. A live node refuses with `unable to create VM
/// <newid>: config file already exists` -- note that the message names the new
/// identifier while the URL names the template, which reads as though it is
/// complaining about the wrong machine. The stand-in says `identifier already
/// in use`. Both mean the same thing, and neither describes a state reaper
/// created: no cleanup may follow from one.
fn identifier_taken(e: &ProviderError) -> bool {
    let text = e.to_string().to_ascii_lowercase();
    text.contains("already exists") || text.contains("already in use")
}

/// What a failed clone means once it is known *not* to be a collision.
///
/// Split out of `create` so that the collision path above cannot fall into it
/// by accident: everything here is willing to destroy the target identifier,
/// which is correct for a half-made clone of ours and catastrophic for a
/// machine that was already there.
fn clone_failure(
    provider: &Proxmox,
    template: u32,
    id: u32,
    machine: &MachineRef,
    e: ProviderError,
) -> ProviderError {
    match e {
        // Unknown outcome: leave it alone, but do not repeat the
        // generic timeout's claim that the expiry tag covers this --
        // no tag has been applied yet, so if the clone does finish,
        // nothing will ever collect it.
        // The machine travels with it. `up` records a session for this
        // identifier precisely because nothing else can: no expiry tag means
        // no sweeper, and no record means no `down`.
        ProviderError::OutcomeUnknown { detail, .. } => ProviderError::OutcomeUnknown {
            detail: format!(
                "{detail}. CAUTION: this was the clone making {id}, which has no expiry tag yet -- if it did finish, {id} exists and nothing will collect it. Check for {id} and destroy it by hand"
            ),
            machine: Some(machine.clone()),
        },
        // Known failure: the task itself said so, which licenses a
        // cleanup the way a timeout does not. PVE usually removes the
        // half-made target itself, in which case this is a NotFound
        // and there was nothing to do.
        failed => match provider.destroy(machine) {
            Ok(()) | Err(ProviderError::NotFound(_)) => ProviderError::Api {
                status: 0,
                message: format!(
                    "cloning {template} into {id} failed ({failed}); nothing was left behind"
                ),
            },
            Err(also) => ProviderError::Api {
                status: 0,
                message: format!(
                    "cloning {template} into {id} failed ({failed}), and the leftover could not be destroyed either ({also}). It carries no expiry, so nothing will collect it: destroy {id} by hand"
                ),
            },
        },
    }
}

/// Proxmox names must look like hostnames. Rather than reject a session name a
/// person chose, bend it into something acceptable and get on with it.
fn sanitize_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    out = out.trim_matches('-').to_string();
    if out.is_empty() {
        out.push_str("reaper");
    }
    out.truncate(63);
    out.trim_end_matches('-').to_string()
}

/// Every address a guest agent reports that is worth talking to, best first.
///
/// Loopback and link-local are skipped: both are things every machine has and
/// neither is reachable from here, so returning one would look like success and
/// fail at the first connection.
///
/// Separate from the pick so that the pick can be *shown*. A guest configures
/// IPv6 by autoconfiguration in a second or two and takes several more to get a
/// DHCPv4 lease, so which family a session lands on is decided by boot timing
/// -- and a session recorded on an address the workstation cannot reach fails
/// later as a connection timeout naming an address, with nothing to say where
/// that address came from. The list is the evidence.
fn usable_addresses(data: &Value) -> Vec<IpAddr> {
    let Some(interfaces) = data
        .get("result")
        .and_then(Value::as_array)
        .or_else(|| data.as_array())
    else {
        return Vec::new();
    };

    let mut candidates: Vec<IpAddr> = Vec::new();
    for iface in interfaces {
        let Some(addrs) = iface.get("ip-addresses").and_then(Value::as_array) else {
            continue;
        };
        for a in addrs {
            let Some(ip) = a.get("ip-address").and_then(Value::as_str) else {
                continue;
            };
            let Ok(ip) = ip.parse::<IpAddr>() else {
                continue;
            };
            if ip.is_loopback() {
                continue;
            }
            if let IpAddr::V4(v4) = ip {
                if v4.is_link_local() {
                    continue;
                }
            }
            if let IpAddr::V6(v6) = ip {
                // No is_unicast_link_local on stable; the fe80::/10 test is the
                // same thing written out.
                if v6.segments()[0] & 0xffc0 == 0xfe80 {
                    continue;
                }
            }
            candidates.push(ip);
        }
    }

    // IPv4 first: every path this project uses today is v4, and preferring a
    // v6 address the tunnel cannot carry would be a confusing way to fail.
    // A stable sort, so the agent's own order survives within each family.
    candidates.sort_by_key(|ip| !ip.is_ipv4());
    candidates
}

#[cfg(test)]
mod tests;

/// What a JSON value is, in one word, for an error message that has to explain
/// why a reply could not be used.
fn kind_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

const GIB: u64 = 1024 * 1024 * 1024;

pub(crate) fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

/// Disk keys, and only disk keys. `virtio0` is one; `virtiofs0` is not, and
/// neither is anything else that merely starts with a bus name.
fn is_disk_key(key: &str) -> bool {
    // efidisk, tpmstate and unused volumes are copied by a full clone just
    // as the bus disks are; leaving them out made every template look
    // slightly cheaper than it is (and an unused0 can be arbitrarily large).
    for bus in [
        "virtio", "scsi", "sata", "ide", "efidisk", "tpmstate", "unused",
    ] {
        if let Some(rest) = key.strip_prefix(bus) {
            return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
        }
    }
    false
}

/// The storage a disk lives on, and how much room it takes.
///
/// A spec reads `storage:vm-9001-disk-0,iothread=1,size=8G`. A `cdrom` is not a
/// disk that gets copied, and `none`/`cloudinit` entries have no size at all.
/// The percentage of a thin pool in use at which the doctor speaks up.
const THIN_FILL_WARN_PERCENT: u64 = 80;

/// The storage plugin types on which Proxmox can make a linked clone. A
/// directory-backed qcow2 could too, but only with the right format, and
/// the gain there is small; it can join when a site has one to measure.
fn linkable(plugintype: &str) -> bool {
    matches!(plugintype, "lvmthin" | "zfspool" | "rbd" | "btrfs")
}

/// What the chooser learned about the place and the template that decides
/// how a clone can be made there.
#[derive(Debug, Clone)]
struct Linkage {
    /// The chosen storage's plugin type as the cluster listing reports it;
    /// empty when the listing did not say.
    pair_type: String,
    /// Every storage the template's disks live on.
    template_storages: Vec<String>,
}

impl Linkage {
    fn type_name(&self) -> &str {
        if self.pair_type.is_empty() {
            "type unknown"
        } else {
            &self.pair_type
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CloneVerdict {
    Linked,
    /// A whole copy, and the reason in words a person can act on.
    Full(String),
}

/// Whether a session made at `place` links to its template or copies it.
///
/// The order is the order of authority: the guest's own word, then the
/// site's, then the facts of the storage. A guest that asked for a copy gets
/// one however linkable the storage is.
fn clone_verdict(
    link: &Linkage,
    place: &placement::Pair,
    site: CloneMode,
    guest: CloneMode,
) -> CloneVerdict {
    if guest == CloneMode::Full {
        return CloneVerdict::Full(
            "the guest asked for a full copy (clone = \"full\" in its registry entry)".to_string(),
        );
    }
    if site == CloneMode::Full {
        return CloneVerdict::Full("the site sets clone = \"full\"".to_string());
    }
    if link.template_storages.is_empty() {
        return CloneVerdict::Full(
            "the template's disks could not be placed on any storage".to_string(),
        );
    }
    if !link.template_storages.iter().all(|s| *s == place.storage) {
        return CloneVerdict::Full(format!(
            "the template's disks live on {}, not on {}, and a linked clone cannot leave its template's storage",
            link.template_storages.join(" and "),
            place.storage
        ));
    }
    if !linkable(&link.pair_type) {
        return CloneVerdict::Full(format!(
            "{} is {} and cannot link a clone",
            place.storage,
            link.type_name()
        ));
    }
    CloneVerdict::Linked
}

fn disk_storage_and_size(spec: &str) -> Option<(String, u64)> {
    if spec.contains("media=cdrom") {
        return None;
    }
    let storage = spec.split(':').next()?.to_string();
    if storage.is_empty() || storage == "none" {
        return None;
    }
    let size = spec
        .split(',')
        .find_map(|part| part.strip_prefix("size="))
        .and_then(parse_size)?;
    Some((storage, size))
}

/// `8G`, `512M`, `1T`, `4.5G`, or a bare byte count.
fn parse_size(text: &str) -> Option<u64> {
    let (digits, scale) = match text.chars().last()? {
        'K' | 'k' => (&text[..text.len() - 1], 1024u64),
        'M' | 'm' => (&text[..text.len() - 1], 1024 * 1024),
        'G' | 'g' => (&text[..text.len() - 1], GIB),
        'T' | 't' => (&text[..text.len() - 1], GIB * 1024),
        _ => (text, 1),
    };
    // Through f64, because PVE will happily write `4.5G`; disk sizes are far
    // inside f64's exact-integer range. Guarded, because `n * scale` on an
    // absurd digit string would wrap in release and price a disk at almost
    // nothing.
    let n: f64 = digits.trim().parse().ok()?;
    let bytes = n * scale as f64;
    if !(0.0..=(u64::MAX / 2) as f64).contains(&bytes) {
        return None;
    }
    Some(bytes.ceil() as u64)
}

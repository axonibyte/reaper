//! The session verbs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use reaper_core::config::Config;
use reaper_core::provider::{
    CreateRequest, CreateWatch, MachineRef, MachineSummary, Provider, ProviderError, Unwatched,
};
use reaper_core::session::{Session, Store};
use reaper_core::sync;
use reaper_core::transport::{Ssh, Transport};
use reaper_core::{config, duration, job};
use reaper_manifest::{Exec, Manifest};

pub type Error = Box<dyn std::error::Error>;
pub type Result<T> = std::result::Result<T, Error>;

fn load_config() -> Result<Config> {
    Ok(config::load()?)
}

fn provider_for(cfg: &Config) -> Result<Box<dyn Provider>> {
    Ok(reaper_providers::build(
        &cfg.provider,
        cfg.provider_table(),
    )?)
}

/// A manifest, and the directory it sits in -- which is the tree that gets
/// synced. Taken from the manifest rather than from the current directory, so
/// `--manifest` points at a project rather than just at a file.
fn load_manifest_at(explicit: Option<PathBuf>) -> Result<(Manifest, PathBuf)> {
    let path = explicit
        .clone()
        .unwrap_or_else(|| PathBuf::from(".reaper.toml"));
    let root = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    Ok((load_manifest(explicit)?, root))
}

fn load_manifest(explicit: Option<PathBuf>) -> Result<Manifest> {
    let path = explicit.unwrap_or_else(|| PathBuf::from(".reaper.toml"));
    if !path.exists() {
        return Err(format!(
            "no manifest at {}. reaper is run from inside a project; \
             see docs/tenants.md for what one looks like",
            path.display()
        )
        .into());
    }
    Ok(reaper_manifest::load(&path)?)
}

/// One session per guest. The name is the project alone when there is only one,
/// because `my-project` reads better than `my-project-some-guest` and most
/// projects have exactly one.
fn session_name(project: &str, guest: &str, job: Option<&str>, single: bool) -> String {
    let mut name = if single {
        project.to_string()
    } else {
        format!("{project}-{guest}")
    };
    // Only a named job lengthens the name, so a manifest written before jobs
    // existed keeps the session names it has always had -- which matters more
    // than tidiness: a name that changed would orphan every machine already
    // running under the old one.
    if let Some(j) = job {
        name.push('-');
        name.push_str(j);
    }
    name
}

/// Where this session's results land under `out/`, if not at its top.
///
/// A session running a named job gets a directory of its own, because its
/// siblings are other machines running the same suite and writing the same
/// file names: four shards all producing `results.xml` into one directory is
/// three shards' results lost, and nothing would look wrong. The directory is
/// what distinguishes the session from those siblings -- its name with the
/// project stripped off -- so `out/shard-3/` under one guest and
/// `out/some-bsd-shard-3/` under two.
///
/// A session with no job keeps `out/` itself, whatever else the manifest says.
/// Multi-guest manifests have always collected into one directory, and
/// changing that would be a change to what existing projects find after a
/// run rather than part of making jobs work.
fn results_subdir(s: &Session) -> Option<&str> {
    s.job.as_deref()?;
    let prefix = format!("{}-", s.project);
    s.name.strip_prefix(&prefix)
}

fn ttl_for(
    cfg: &Config,
    manifest: &Manifest,
    profile: Option<&str>,
    override_: Option<&str>,
) -> Result<Duration> {
    if let Some(t) = override_ {
        return Ok(duration::parse(t)?);
    }
    if let Some(name) = profile {
        let p = manifest.profiles.get(name).ok_or_else(|| {
            let known: Vec<&str> = manifest.profiles.keys().map(String::as_str).collect();
            format!(
                "the manifest has no profile {name:?}; it defines: {}",
                if known.is_empty() {
                    "none".to_string()
                } else {
                    known.join(", ")
                }
            )
        })?;
        if let Some(t) = &p.ttl {
            return Ok(duration::parse(t)?);
        }
    }
    Ok(cfg.session.default_ttl)
}

/// Writes the session's record the moment the provider names the identifier
/// it is about to clone into -- see `CreateWatch`. The machine will exist
/// before `create` returns, so the record has to exist before `create` is
/// allowed to begin; a process that dies in between then leaves a record
/// `down` can finish from, where it used to leave an untagged machine that
/// nothing knew about.
struct RecordBeforeClone<'a> {
    store: &'a Store,
    /// Everything but the machine, which the provider has not chosen yet.
    /// Its `machine` is a placeholder and is REPLACED at every use; no record
    /// carrying it is ever written.
    draft: Session,
}

impl CreateWatch for RecordBeforeClone<'_> {
    fn claimed(&self, machine: &MachineRef) -> reaper_core::provider::Result<()> {
        let mut record = self.draft.clone();
        record.machine = machine.clone();
        record.creating = true;
        self.store.put(record).map_err(|e| {
            ProviderError::Refused(format!(
                "the session record could not be written before the clone ({e}), so                  nothing was created: a machine with no record is the one thing                  nothing could ever take down"
            ))
        })
    }

    fn released(&self, machine: &MachineRef) {
        // Nothing of ours is behind this identifier, so the record naming it
        // goes; the next claim writes the next one under the same key. Said
        // rather than swallowed if it cannot: `up` settles whatever is left
        // when the create ends, but the operator should know the store
        // misbehaved.
        if let Err(e) = self.store.remove(&self.draft.name) {
            warn_line!(
                "{}: could not forget the record naming {machine}, which turned out to be                  somebody else's ({e}); `up` reconciles it when the create ends",
                self.draft.name
            );
        }
    }
}

/// What `up` does with a record its watch wrote for a create that then
/// FAILED. The provider has said what happened; the record was written for
/// the case where nothing could. It is judged against the cluster rather
/// than the error's prose:
///
///   - no such machine (the provider cleaned up, or never got that far):
///     forgotten, and there is nothing to say;
///   - the machine is there bearing another session's name (a collision
///     the loop stepped over and could not forget): forgotten -- aiming
///     `down` at it would destroy somebody else's machine;
///   - the machine is there and may be ours, or the cluster cannot be
///     asked: KEPT, and the returned hint says `down` finishes the job.
fn settle_unfinished_record(store: &Store, provider: &dyn Provider, name: &str) -> String {
    let record = match store.get(name) {
        Ok(Some(r)) if r.creating => r,
        _ => return String::new(),
    };
    let kept_because = match provider.list() {
        Ok(machines) => match machines.iter().find(|m| m.machine == record.machine) {
            None => None,
            Some(found) if provider.summary_bears_name_of(found, name) == Some(false) => None,
            Some(_) => Some(format!("machine {} is still there", record.machine)),
        },
        Err(why) => Some(format!(
            "the cluster could not be asked whether {} exists ({why})",
            record.machine
        )),
    };
    match kept_because {
        Some(why) => format!(
            " -- {why}, so it stays recorded as session {name:?} and `reaper down {name}` finishes the job"
        ),
        None => {
            if let Err(e) = store.remove(name) {
                warn_line!(
                    "{name}: nothing was left behind, but the record of the attempt could not                      be forgotten ({e}); `reaper down {name}` will"
                );
            }
            String::new()
        }
    }
}

pub fn up(
    guest: Option<String>,
    profile: Option<String>,
    ttl: Option<String>,
    manifest_path: Option<PathBuf>,
) -> Result<()> {
    let cfg = load_config()?;
    let manifest = load_manifest(manifest_path)?;
    let store = Store::open();

    let wanted: Vec<&reaper_manifest::Guest> = match &guest {
        Some(name) => vec![manifest.guest(name).ok_or_else(|| {
            format!(
                "the manifest does not name a guest {name:?}; it names: {}",
                manifest
                    .guests
                    .iter()
                    .map(|g| g.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?],
        None => manifest.guests.iter().collect(),
    };

    // Resolve every guest against the registry before creating anything. A typo
    // should cost nothing, and it certainly should not leave one machine
    // running while the second name turns out to be wrong.
    for g in &wanted {
        if let Some(complaint) = unregistered_guest(&cfg, &g.name) {
            return Err(complaint.into());
        }
    }

    // Cheap checks before expensive spending: a machine created ahead of
    // these failing is a machine wasted -- unreachable forever without the
    // key, or unfindable later without a writable record.
    store.probe_writable()?;
    if let Some(complaint) = missing_ssh_key(&cfg) {
        return Err(complaint.into());
    }

    let ttl = ttl_for(&cfg, &manifest, profile.as_deref(), ttl.as_deref())?;
    // From the manifest, not the selection: `up --guest a` in a two-guest
    // manifest must produce the same name a plain `up` would, or the two
    // spellings create sessions that cannot see each other.
    let single = manifest.guests.len() == 1;
    let provider = provider_for(&cfg)?;

    // Every session this `up` has been asked for, named before any of them is
    // created. A guest's run is a list of jobs -- one, for a manifest that
    // declares none -- and each job gets a machine of its own, because that is
    // what makes two of them finish in the time one used to take.
    let project = manifest.project.as_str();
    let planned: Vec<(&reaper_manifest::Guest, &reaper_manifest::Job, String)> = wanted
        .iter()
        .flat_map(|g| {
            let g: &reaper_manifest::Guest = g;
            g.run.jobs.iter().map(move |j| {
                let name = session_name(project, &g.name, j.name.as_deref(), single);
                (g, j, name)
            })
        })
        .collect();

    // Two sessions cannot share a name, and two names can meet by accident the
    // moment a job's name is part of one: guest "a" with job "b" and guest
    // "a-b" with no job both spell {project}-a-b. The second would then find
    // the first's record, decide it was looking at its own machine, and push a
    // tree across the boundary. Refused here, before either exists, because
    // afterwards one of them is a running machine nothing can address.
    for (i, (g, j, name)) in planned.iter().enumerate() {
        if let Some((og, oj, _)) = planned[..i].iter().find(|(_, _, n)| n == name) {
            let describe = |g: &reaper_manifest::Guest, j: &reaper_manifest::Job| match &j.name {
                Some(n) => format!("guest {:?} job {n:?}", g.name),
                None => format!("guest {:?}", g.name),
            };
            return Err(format!(
                "{} and {} would both be session {name:?}, and a session name has to \
                 name one machine. Rename the job, or the guest entry",
                describe(og, oj),
                describe(g, j)
            )
            .into());
        }
    }

    // The concurrency cap is NOT asked here, deliberately. Asking once up
    // front would refuse a request the cap cannot fit before creating any of
    // it, which reads like the better failure -- but `up` is resumable and
    // this project decided the other way: the half that fits is created, stays
    // visible, and a later `up` finishes the rest once something is taken
    // down. Jobs do not change that; what they change is the cost of a
    // half-finished set, and that is answered where it actually bites, in the
    // verbs -- a run of three shards out of four must not report a green
    // suite. See `every_job_has_a_session`.
    let mut not_ready: Vec<String> = Vec::new();
    for (g, job, name) in planned {
        if let Some(existing) = store.get(&name)? {
            // Whose record is this? Session names are {project}-{guest} (or
            // the bare project), so distinct projects can mint the same name
            // -- "a" with guest "b-guest" and a project named "a-b-guest".
            // Reusing across that boundary would hand this project another
            // one's machine, and every verb after would push trees and take
            // snapshots across it.
            if existing.project != manifest.project {
                return Err(format!(
                    "{name}: that session name is taken by project {:?}, whose \
                     naming collides with {:?} here. Rename one of the two \
                     projects, or take the other session down first",
                    existing.project, manifest.project
                )
                .into());
            }
            // A record with no address is an `up` that never finished; there
            // is nothing here to reuse and no way to resume it. Judged before
            // the cluster is consulted: it is about the record's own shape.
            let Some(address) = existing.address else {
                return Err(format!(
                    "{name}: a session by this name exists but never became ready, so \
                     there is nothing to reuse. `reaper down {name}` clears it"
                )
                .into());
            };
            // The record says up; the cluster may know better. Reusing a
            // machine the sweeper has taken hands back a session every verb
            // fails against, with a heartbeat that ends seconds later.
            let live_machines = provider.list()?;
            let Some(summary) = live_machines.iter().find(|m| m.machine == existing.machine) else {
                return Err(format!(
                    "{name}: its machine is gone (the sweeper collects anything past its expiry). `reaper down {name}` clears the record, and the next `reaper up` starts fresh"
                )
                .into());
            };
            // PRESENCE IS NOT OWNERSHIP, and the pool recycles identifiers.
            // Asking only whether the id is listed is what let `up` answer
            // "already up ... reusing it" about a machine the pool had given to
            // another session -- exit 0, on somebody else's VM, handing every
            // verb after it a tree to push across that boundary. `list` has
            // always distinguished these two questions; see `cluster_verdict`.
            // One listing, one comparison: the reason
            // `summary_bears_name_of` exists rather than re-fetching per record.
            //
            // Only a definite mismatch refuses, matching `down`: a provider
            // that cannot say whose machine this is cannot be trusted to deny
            // the reuse either, and stranding a session nobody can resume is
            // the worse failure.
            if let Some(false) = provider.summary_bears_name_of(summary, &name) {
                return Err(format!(
                    "{name}: its machine ({}) is live but carries another session's name, so there is nothing here to reuse. `reaper down {name}` leaves that machine alone and forgets this box's record; the next `reaper up` starts fresh",
                    existing.machine
                )
                .into());
            }
            // Nothing to restart: renewal belongs to work in progress and no
            // longer persists between commands, so a reused session simply
            // carries the expiry it has until the next command renews it or
            // `reaper renew` does.
            say!(
                "{name}: already up on {address} since {} ago -- reusing it",
                duration::format_rough(existing.age(SystemTime::now()))
            );
            continue;
        }

        // Counted from the provider, not from this workstation's session file.
        // The resources a cap protects -- identifiers and storage -- are the
        // cluster's, and a limit that only sees your own sessions is no limit
        // at all the moment a second person shares the hardware.
        let live = provider.list()?;
        if live.len() >= cfg.session.max_concurrent {
            let mine: Vec<String> = store.list()?.into_iter().map(|s| s.name).collect();
            let others = live.len().saturating_sub(mine.len());
            return Err(format!(
                "{} session(s) are already up on this provider and it allows {}{}. \
                 Take one down, or raise session.max_concurrent in {}",
                live.len(),
                cfg.session.max_concurrent,
                if others > 0 {
                    format!(" -- {others} of them not yours")
                } else {
                    String::new()
                },
                cfg.path.display()
            )
            .into());
        }

        let template = cfg
            .template_for(&g.name)
            .expect("resolved above")
            .to_string();
        say!("{name}: creating on {}", g.name);

        // The first expiry is the readiness grace, not the session's TTL: a
        // full-copy clone can take minutes, and a TTL counted from the create
        // request would collect machines that were never used. The heartbeat
        // switches to the real TTL once the machine answers.
        let created_at = SystemTime::now();
        let request = CreateRequest {
            name: name.clone(),
            template: template.clone(),
            cores: g.resources.cores,
            ram_gb: g.resources.ram_gb,
            // The tenant's size if it named one, otherwise the site's. A
            // project with a large build cache needs a bigger pool, and that
            // is the tenant's knowledge, not the sysadmin's.
            data_disk_gb: Some(g.resources.disk_gb.unwrap_or(cfg.session.default_disk_gb)),
            expires_at: created_at + cfg.session.ready_grace,
            clone_mode: cfg.clone_mode_for(&g.name)?,
        };
        // One record shape for every way the create can end, and the watch
        // writes the first of them BEFORE the clone begins.
        let watch = RecordBeforeClone {
            store: &store,
            draft: Session {
                name: name.clone(),
                project: manifest.project.clone(),
                guest: g.name.clone(),
                job: job.name.clone(),
                template: template.clone(),
                machine: MachineRef::new(""),
                node: None,
                address: None,
                created_at,
                ready_at: None,
                expires_at: created_at + cfg.session.ready_grace,
                ttl,
                synced_at: None,
                provider: Some(provider.name().to_string()),
                creating: false,
            },
        };
        let machine = match provider.create(&request, &watch) {
            Ok(machine) => machine,
            // A CREATE WHOSE OUTCOME IS UNKNOWN STILL GETS A RECORD, when the
            // provider can say which machine it was about.
            //
            // The failure is not that the machine was lost -- it is that the
            // identifier was. A clone whose task could not be read may have
            // finished: the machine carries this session's name and no expiry
            // tag, so the sweeper will never collect it, and `up` returning
            // the error without writing anything meant `down` had nothing to
            // aim at either. The operator's only remaining instrument was the
            // identifier in the error text and the hypervisor's own console.
            //
            // The record says what is known: a machine that may exist, no
            // address, expiring on the readiness grace. `down` tolerates a
            // machine that turns out not to be there (destroy is idempotent)
            // and checks the name before destroying one that is, so writing
            // it is safe in both worlds -- and in one of them it is the only
            // way back.
            Err(ProviderError::OutcomeUnknown {
                detail,
                machine: Some(machine),
            }) => {
                // The watch has usually written this already; a provider
                // that names a machine here without having claimed it first
                // gets the same record now. Its place stays unknown, like
                // the outcome: the create never returned, so nothing asked
                // where it was put, and `down` skips the placement check
                // when a record cannot say. It is still `creating`: the
                // machine was never tagged, and the cell must not promise a
                // sweeper.
                let mut orphan = watch.draft.clone();
                orphan.machine = machine.clone();
                orphan.creating = true;
                let kept = store.put(orphan).is_ok();
                return Err(format!(
                    "{name}: {detail}{}",
                    if kept {
                        format!(" -- recorded as session {name:?} so `reaper down {name}` can finish the job")
                    } else {
                        String::new()
                    }
                )
                .into());
            }
            // A KNOWN failure. The provider said what it did about the
            // machine; the record written before the clone is settled
            // against the cluster, and the hint says so only when it stays.
            Err(e) => {
                let hint = settle_unfinished_record(&store, provider.as_ref(), &name);
                return Err(format!("{name}: {e}{hint}").into());
            }
        };

        // Recorded again now that the machine is known to exist, replacing
        // the `creating` record the watch wrote: an interrupted `up` from
        // here on leaves a session `down` can find, carrying its grace
        // expiry, so the sweeper is the backstop as well.
        let mut session = watch.draft.clone();
        session.machine = machine.clone();
        // Asked of the provider rather than assumed from configuration: the
        // chooser may have put this anywhere in the pool, and a record that
        // cannot say where cannot find it again.
        session.node = provider.placed_on(&machine);
        store.put(session.clone())?;

        provider.start(&machine)?;

        match wait_until_reachable(provider.as_ref(), &machine, &cfg, &name, created_at)? {
            Some((address, ssh)) => {
                // A machine we can reach is not yet a machine anyone can use:
                // it has no pool. Firstboot is what makes it a session, so it
                // happens before the session is called ready.
                prepare(&name, &ssh)?;
                prepull(&ssh, &name, &declared_images(g, job));
                if !manifest.reset.is_empty() {
                    start_control(&ssh, &manifest.project)?;
                }

                let ready_at = SystemTime::now();
                provider.set_expiry(&machine, ready_at + ttl)?;

                // The ready session is recorded before the heartbeat spawns:
                // a failed spawn used to abort `up` after the machine had its
                // full TTL, leaving a store record that still said "no
                // address, expiring on the grace". The machine is fine either
                // way -- it just will not renew -- so say that instead.
                session.address = Some(address);
                session.ready_at = Some(ready_at);
                session.expires_at = ready_at + ttl;
                store.put(session)?;

                say!(
                    "{name}: up at {address}, expires in {}",
                    duration::format(ttl)
                );
                // `up` now leaves NO process behind, which is the whole of the
                // change: the expiry moves while a command is working and not
                // otherwise. Said plainly, because the previous behaviour was
                // announced here and its absence would otherwise be inferred.
                say!(
                    "{name}: nothing renews between commands -- this expires in {} unless \
                     work or `reaper renew` moves it",
                    duration::format(ttl)
                );
            }
            None => {
                // The machine exists and carries its grace expiry, so nothing
                // is leaked whatever happens next. It is NOT a session,
                // though, and the exit status says so below.
                not_ready.push(name.clone());
                say!(
                    "{name}: created, but nothing answered on it within {}. \
                     It is tagged to expire; `reaper list` will show it, and \
                     `reaper down {name}` will remove it.",
                    duration::format(cfg.session.ready_grace)
                );
            }
        }
    }

    // A SESSION THAT NEVER ANSWERED IS NOT AN `up` THAT SUCCEEDED.
    //
    // Reported by plumb from the field: seven BoneMesh agents ran `reaper up`
    // against a loaded node, the guests never came ready, and `up` EXITED 0.
    // Anything of the shape `reaper up && reaper test` then runs its suite
    // against a session with no address, and the first real error comes from
    // whatever tries to reach it -- which reads as a broken tenant rather than
    // a machine that never booted.
    //
    // The machine is still kept and still tagged, which is a separate decision
    // and the right one: it carries its expiry, `list` shows it, `down`
    // removes it, and destroying it here would throw away the one machine
    // somebody might want to look at. What changes is only the STATUS, because
    // that is the part a script reads. `up` is resumable, so a partial run
    // keeps what it made and says what it did not.
    if !not_ready.is_empty() {
        return Err(format!(
            "{} session(s) were created but never answered: {}. The machine(s) \
             exist and are tagged to expire -- `reaper list` shows them and \
             `reaper down` removes them -- but nothing is usable on them yet, \
             so this is not a session you can run against",
            not_ready.len(),
            not_ready.join(", ")
        )
        .into());
    }

    Ok(())
}

/// Wait until the machine has an address that actually answers.
///
/// Having an address and being reachable at it are different claims, and this
/// used to make only the first. A dual-stacked guest configures IPv6 by
/// autoconfiguration in a second or two and takes several more to get a DHCP
/// lease, so the first address it reports is often a v6 one -- and if the path
/// from here carries no v6, every later step fails with `No route to host` on a
/// machine that was working perfectly.
///
/// So the address is re-asked for on every attempt rather than fixed on the
/// first sighting, and the test is a real connection over the real transport.
/// Not a TCP probe of port 22: the transport is configurable, nothing else here
/// assumes a port, and "the daemon is listening" is a weaker claim than "a
/// command ran" in any case.
fn wait_until_reachable(
    provider: &dyn Provider,
    machine: &MachineRef,
    cfg: &Config,
    session: &str,
    created_at: SystemTime,
) -> Result<Option<(std::net::IpAddr, Ssh)>> {
    // Cleared once, here. A session starts with no history, so it cannot
    // inherit a stale key from an address that has been recycled -- and the
    // loop below may legitimately try more than one address for one machine.
    let _ = std::fs::remove_file(state_file(session, "known-hosts")?);

    // From creation, not from now: the machine's grace expiry was stamped at
    // creation, and a clone that took six minutes must not leave this loop
    // polling a machine the sweeper is already entitled to collect.
    let deadline = created_at + cfg.session.ready_grace;
    let mut said: Option<String> = None;

    loop {
        let address = match provider.address(machine) {
            Ok(a) => a,
            // Gone mid-wait means collected: the grace expired while we were
            // still polling. Saying so beats surfacing a raw NotFound.
            Err(reaper_core::ProviderError::NotFound(_)) => {
                return Err(format!(
                    "{session}: the machine was destroyed while waiting for it \
                     to answer. The usual reason is the readiness grace ({}) \
                     running out and the sweeper collecting it -- a slow clone \
                     eats most of the grace, and session.ready_grace in the \
                     site config is the knob -- but anything with access may \
                     have destroyed it",
                    duration::format(cfg.session.ready_grace)
                )
                .into());
            }
            Err(e) => return Err(e.into()),
        };
        if let Some(address) = address {
            let ssh = ssh_to(cfg, session, address)?;
            match ssh.run("true", "reaching the machine") {
                Ok(_) => return Ok(Some((address, ssh))),
                Err(e) => {
                    // Said once per distinct reason. A machine that is still
                    // booting produces the same refusal every three seconds,
                    // and repeating it would bury anything else.
                    let note = format!("{address}: {e}");
                    if said.as_deref() != Some(&note) {
                        say!("{session}: waiting -- {note}");
                        said = Some(note);
                    }
                }
            }
        }
        if SystemTime::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// The runner, as shipped. Compiled in so the CLI and the runner can never be
/// separate versions of themselves -- the reason nothing reaper wrote lives in
/// a template in the first place.
const RUNNER: &str = include_str!("../../runner/runner.sh");

/// Where the runner lands, and where a rendered job lands beside it.
const RUNNER_PATH: &str = "/tmp/reaper-runner.sh";

/// The snapshot a session takes for itself, and the one `reset` returns to
/// unless told otherwise.
const PRISTINE: &str = "pristine";
const JOB_PATH: &str = "/tmp/reaper-job.sh";

/// A file this session owns, beside the session store.
/// The sentence for a guest the site does not register, or None if it does.
/// Shared by `up` (a refusal) and `doctor` (a finding) so the two can never
/// drift into disagreeing about what registered means.
fn unregistered_guest(cfg: &Config, guest: &str) -> Option<String> {
    if cfg.template_for(guest).is_some() {
        return None;
    }
    Some(format!(
        "no guest named {guest:?} is registered here; this site offers: {}. \
         Registering one is a template build and an entry in {} -- see docs/guests.md",
        cfg.guest_names().join(", "),
        cfg.path.display()
    ))
}

/// The sentence for a configured ssh key that does not exist, or None.
/// Shared by `up` and `doctor` for the same no-drift reason.
fn missing_ssh_key(cfg: &Config) -> Option<String> {
    let key = cfg.session.ssh_key.as_ref()?;
    if key.exists() {
        return None;
    }
    Some(format!(
        "session.ssh_key {} does not exist, so no session could ever be reached. \
         Fix the path in {} before creating machines",
        key.display(),
        cfg.path.display()
    ))
}

/// Remove what a session accumulated on the workstation, when the session
/// itself is forgotten: its known-hosts file, its rsh wrapper, its heartbeat
/// log. Tied to the forgetting, not the destroying -- a kept session keeps
/// its files, because the rsh wrapper is how the next attempt reaches it.
/// Best-effort: a file that will not delete is not worth failing a down over.
fn forget_workstation_files(session: &str) {
    let store = Store::open();
    for name in [
        format!("known-hosts-{session}"),
        format!("rsh-{session}"),
        format!("heartbeat-{session}.log"),
    ] {
        let _ = std::fs::remove_file(store.path().with_file_name(name));
    }
}

fn state_file(session: &str, prefix: &str) -> Result<PathBuf> {
    let path = Store::open()
        .path()
        .with_file_name(format!("{prefix}-{session}"));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    Ok(path)
}

/// Why a verb against this session probably failed, when the session is past
/// its expiry.
///
/// An expired session keeps its record and its address, and the machine behind
/// it may already have been collected. Every verb then fails the same way --
/// `ssh: connect to host <addr> port 22: Operation timed out`, minutes later,
/// naming an address that stopped meaning anything hours ago. The record knows
/// better than the transport does, so it says so.
fn expiry_note(s: &Session) -> Option<String> {
    if s.remaining(SystemTime::now()).is_some() {
        return None;
    }
    Some(format!(
        "{}: this session expired {} ago, so the machine has very likely been collected \
         and its address means nothing now. `reaper down {}` clears the record and \
         `reaper up` starts fresh",
        s.name,
        duration::format_rough(
            SystemTime::now()
                .duration_since(s.expires_at)
                .unwrap_or_default()
        ),
        s.name
    ))
}

fn ssh_to(cfg: &Config, session: &str, address: std::net::IpAddr) -> Result<Ssh> {
    // Per-session, and thrown away with the session. A shared known-hosts file
    // would accumulate keys for addresses that get recycled, and then refuse to
    // connect at the least convenient moment.
    Ok(Ssh::new(
        cfg.session.ssh_command.clone(),
        cfg.session.ssh_user.clone(),
        address,
        cfg.session.ssh_key.clone(),
        state_file(session, "known-hosts")?,
        cfg.session.ssh_connect_timeout,
        cfg.session.io_timeout,
    ))
}

fn ssh_for(cfg: &Config, s: &Session) -> Result<Ssh> {
    let address = s.address.ok_or_else(|| {
        format!(
            "{}: no address, so there is nothing to connect to. It may still be \
             starting; `reaper list` will show one when it has",
            s.name
        )
    })?;
    ssh_to(cfg, &s.name, address)
}

/// Delivered before every remote operation, not once at creation.
///
/// It is a few kilobytes over an already-open connection, and it means the
/// runner in a session can never be an older version of itself than the CLI
/// driving it -- including in a session created before the CLI was upgraded.
fn deliver_runner(ssh: &Ssh) -> Result<()> {
    ssh.put_executable(RUNNER.as_bytes(), RUNNER_PATH)?;
    Ok(())
}

/// Ask the runner where this project's tree and results live.
///
/// The CLI deliberately does not compute these. Pool layout belongs to the
/// runner, and a second opinion here would be a second thing to keep in step.
fn workspace(ssh: &Ssh, project: &str) -> Result<(String, String)> {
    let reply = ssh.run(
        &format!("{RUNNER_PATH} workspace --project {project}"),
        "making the workspace",
    )?;

    let mut work = None;
    let mut results = None;
    for line in reply.lines() {
        if let Some(v) = line.strip_prefix("work=") {
            work = Some(v.trim().to_string());
        }
        if let Some(v) = line.strip_prefix("out=") {
            results = Some(v.trim().to_string());
        }
    }
    match (work, results) {
        (Some(w), Some(o)) => Ok((w, o)),
        _ => Err(
            format!("the runner did not say where the workspace is; it replied: {reply:?}").into(),
        ),
    }
}

/// Deliver the runner and build the session's storage.
fn prepare(session: &str, ssh: &Ssh) -> Result<()> {
    say!("{session}: preparing storage on {}", ssh.describe());
    deliver_runner(ssh)?;
    ssh.run(&format!("{RUNNER_PATH} firstboot"), "firstboot")?;
    Ok(())
}

/// Renews one session's expiry for exactly as long as a piece of work is
/// running, and stops when that work returns.
///
/// A THREAD, and not the detached process this replaces. That daemon was
/// deliberately detached so it would outlive the terminal, and that is how a
/// session came to refresh ITSELF: nothing tied the renewal to anybody still
/// wanting the machine, so a session was renewed for 797 hours after its owner
/// walked away. A thread cannot outlive its process, so the renewal cannot
/// outlive the work it attests -- and nothing records a pid, which REMOVES the
/// recycled-pid question rather than guarding against it.
///
/// Between commands nothing renews, which is the point: an idle session spends
/// the TTL it already has and the sweeper collects it. `reaper renew` is the
/// local agent saying otherwise, out loud.
struct Renewing {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Renewing {
    fn during(cfg: &Config, session: &str) -> Renewing {
        use std::sync::atomic::Ordering;

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let cfg = cfg.clone();
        let name = session.to_string();
        let interval = cfg.session.heartbeat_interval;

        let thread = std::thread::Builder::new()
            .name(format!("renew-{name}"))
            .spawn(move || {
                // Its OWN provider, built here: `dyn Provider` is not Send, and
                // demanding that of every implementation so one could be shared
                // across this boundary would be the tail wagging the dog.
                let provider = match provider_for(&cfg) {
                    Ok(p) => p,
                    Err(e) => {
                        warn_line!(
                            "{name}: not renewing while this runs ({e}); the session keeps \
                             the expiry it already has"
                        );
                        return;
                    }
                };
                let store = Store::open();
                let mut said: Option<String> = None;

                loop {
                    // Polled rather than slept through, so the end of the work
                    // is not waited on for a whole interval.
                    let step = std::time::Duration::from_millis(200);
                    let mut waited = std::time::Duration::ZERO;
                    while waited < interval {
                        if flag.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(step);
                        waited += step;
                    }
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }

                    // Re-read each time: `down` may have removed the record,
                    // and a TTL changed by `renew` mid-work is the operator's
                    // word and not ours to override.
                    let Ok(Some(s)) = store.get(&name) else {
                        return;
                    };
                    let expires_at = SystemTime::now() + s.ttl;
                    match provider.set_expiry(&s.machine, expires_at) {
                        Ok(()) => {
                            let _ = store.update(&name, |st| st.expires_at = expires_at);
                        }
                        // Gone is not a blip and nothing here brings it back.
                        Err(reaper_core::ProviderError::NotFound(_)) => {
                            warn_line!(
                                "{name}: its machine is gone, so nothing is being renewed \
                                 while this work runs"
                            );
                            return;
                        }
                        Err(e) => {
                            // Said once per distinct reason. A single failed
                            // renewal is survivable precisely because the
                            // interval fits several times into the TTL, which
                            // is what the configuration insists on.
                            let note = e.to_string();
                            if said.as_deref() != Some(&note) {
                                warn_line!("{name}: could not renew ({note}); still working");
                                said = Some(note);
                            }
                        }
                    }
                }
            })
            .ok();

        Renewing { stop, thread }
    }
}

impl Drop for Renewing {
    /// Stops the renewal and WAITS for it, so no renewal lands after the work
    /// that justified it has returned.
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// What the cluster says about the machines this box has records for.
///
/// Asked of `Provider`, never of a particular provider: reconciliation is the
/// trait's `list()`, so a second provider gets this by implementing what it
/// already must.
enum ClusterView {
    /// The provider answered. Its `list` is every machine it is responsible
    /// for, so a session missing from it is really missing.
    ///
    /// The SUMMARIES are kept rather than the refs alone, because an
    /// identifier that is present says nothing about whose it is: the pool
    /// reuses ids, so a record can name a machine that now belongs to another
    /// session. Presence answered "ok" for exactly that case and the table
    /// read as reassurance while `down` on that row would have destroyed
    /// somebody else's machine.
    Answered {
        provider: String,
        machines: Vec<MachineSummary>,
    },
    /// No answer -- unconfigured, unreachable, or refused.
    ///
    /// NOT absence, and the distinction is the whole reason this is an enum
    /// rather than an empty vector. An unreachable hypervisor rendered as a
    /// pool containing nothing reads as every session having died at once,
    /// which is the most alarming thing `list` could say and would be said
    /// precisely when it knows least.
    Silent(String),
}

/// The cluster's view AND the provider that gave it.
///
/// The provider comes back because the verdict needs it to compare a name, and
/// the first version of this dropped it -- which is why the column could only
/// ask whether an identifier was present.
fn cluster_view() -> (ClusterView, Option<Box<dyn Provider>>) {
    let cfg = match load_config() {
        Ok(c) => c,
        // `list` answered from the store alone for as long as it existed, so a
        // box with records and no usable configuration still gets its table.
        Err(e) => {
            return (
                ClusterView::Silent(format!("no usable configuration ({e})")),
                None,
            )
        }
    };
    let provider = match provider_for(&cfg) {
        Ok(p) => p,
        Err(e) => {
            return (
                ClusterView::Silent(format!("the provider could not be built ({e})")),
                None,
            )
        }
    };
    match provider.list() {
        Ok(machines) => (
            ClusterView::Answered {
                provider: provider.name().to_string(),
                machines,
            },
            Some(provider),
        ),
        Err(e) => {
            let why = format!("{} did not answer ({e})", provider.name());
            (ClusterView::Silent(why), Some(provider))
        }
    }
}

/// The CLUSTER column for one session.
///
/// Four answers and not two, because "the id is present" and "the machine is
/// still this session's" are different questions and the pool recycles ids.
/// REUSED is the one that matters: it names a record whose `down` would
/// destroy a live session belonging to somebody else.
fn cluster_verdict(s: &Session, view: &ClusterView, provider_impl: &dyn Provider) -> &'static str {
    let (provider, machines) = match view {
        ClusterView::Silent(_) => return "-",
        ClusterView::Answered { provider, machines } => (provider, machines),
    };
    // `None` is a record written before reaper recorded the provider, when
    // configuration named exactly one -- so it is THIS one. Reading it as "any
    // provider" would let a record from another cluster be judged against this
    // listing, which is the wrong answer in the one direction that destroys
    // something.
    let recorded = s.provider.as_deref().unwrap_or(provider.as_str());
    if recorded != provider.as_str() {
        return "elsewhere";
    }
    let Some(found) = machines.iter().find(|m| m.machine == s.machine) else {
        return "GONE";
    };
    // Asked of the PROVIDER, which owns the name transform, and answered
    // against the listing already in hand.
    match provider_impl.summary_bears_name_of(found, &s.name) {
        Some(true) => "ok",
        // The destroy hazard, and the only verdict here that is load-bearing:
        // the id is live and belongs to something else.
        Some(false) => "REUSED",
        // Present, and this provider cannot say whose. Not "ok".
        None => "?",
    }
}

pub fn list() -> Result<()> {
    let store = Store::open();
    let sessions = store.list()?;

    if sessions.is_empty() {
        say!("no sessions");
        return Ok(());
    }

    // The store is this workstation's file, and a record is not a machine. Two
    // actors read the same session name on two boxes and saw records 394 hours
    // apart, each given a true answer about a different object; a `down` aimed
    // at the stale one is destructive against a machine the pool has since
    // handed to somebody else.
    let (view, provider) = cluster_view();

    let now = SystemTime::now();
    // EXPIRES is wide enough for the grace marker, which is the column's
    // whole point: see `Session::expires_cell`.
    say!(
        "{:<24} {:<16} {:<8} {:<16} {:<16} {}",
        "SESSION",
        "GUEST",
        "AGE",
        "EXPIRES",
        "ADDRESS",
        "CLUSTER"
    );
    let mut reused: Vec<String> = Vec::new();
    for s in sessions {
        let verdict = match &provider {
            Some(p) => cluster_verdict(&s, &view, p.as_ref()),
            None => "-",
        };
        if verdict == "REUSED" {
            reused.push(s.name.clone());
        }
        say!(
            "{:<24} {:<16} {:<8} {:<16} {:<16} {}",
            s.name,
            s.guest,
            duration::format_rough(s.age(now)),
            s.expires_cell(now),
            s.address
                .map(|a| a.to_string())
                .unwrap_or_else(|| "-".into()),
            verdict
        );
    }
    // Said LOUDLY and after the table, because this is the row an operator is
    // most likely to act on and the action destroys somebody else's machine.
    // The table alone was not enough: a reader who sees a stale, expired record
    // reaches for `down`, which is exactly what the pool has made unsafe.
    if !reused.is_empty() {
        warn_line!(
            "{} record(s) name a machine the pool has since given to something else: {}. \
             `reaper down` on those would destroy another session's machine -- this box's \
             record is stale, not the machine. Reconcile before acting on them",
            reused.len(),
            reused.join(", ")
        );
    }
    if let ClusterView::Silent(why) = &view {
        // Said once, under the table, rather than as a value in every row: the
        // column already reads `-`, and what a reader needs is why it is not
        // an answer.
        say!("the cluster was not consulted: {why}. CLUSTER says nothing in this listing");
    }
    Ok(())
}

/// The sessions a bare `renew`/`down` should act on: this project's, if we are
/// standing in one, and otherwise nothing without an explicit name.
/// The project a verb was pointed at, if it was pointed at one.
///
/// Every verb that acts on a project's sessions takes `--manifest`, and they
/// all have to agree about what it means -- otherwise it selects the work for
/// one verb and is silently rejected by the next, which is how a `down` came to
/// do nothing at all while reporting no error worth noticing.
fn project_of(manifest_path: Option<PathBuf>) -> Result<Option<String>> {
    match manifest_path {
        Some(p) => Ok(Some(load_manifest(Some(p))?.project)),
        None => Ok(None),
    }
}

/// Refuse a verb that would act on some of a guest's jobs but not all of them.
///
/// `up` is resumable and creates the half of a request the concurrency cap can
/// fit, which is a deliberate decision and a good one -- a machine already
/// cloned should not be thrown away because its sibling did not fit. What jobs
/// add is a cost to stopping there: three shards of a four-shard suite run,
/// every one of them passes, `out/` fills with green result files, and the
/// exit status agrees. Nothing in that picture says a quarter of the suite
/// never executed. That is the same failure `clear_results` exists to prevent,
/// one level up, and it is the one shape a result can have that nobody
/// catches.
///
/// Only a guest that is already up is held to this. A guest with no session at
/// all was left out on purpose: `up --guest` exists precisely so one platform
/// can be brought up alone, and a manifest declaring no jobs has exactly one
/// per guest, so this can never fire on a manifest written before jobs
/// existed.
fn every_job_has_a_session(manifest: &Manifest, sessions: &[Session]) -> Result<()> {
    let mut missing: Vec<String> = Vec::new();
    for g in &manifest.guests {
        if !sessions.iter().any(|s| s.guest == g.name) {
            continue;
        }
        for j in &g.run.jobs {
            if !sessions
                .iter()
                .any(|s| s.guest == g.name && s.job == j.name)
            {
                missing.push(match &j.name {
                    Some(n) => format!("{} job {n:?}", g.name),
                    None => g.name.clone(),
                });
            }
        }
    }

    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} declared job(s) have no session: {}. Running the rest would leave {}/ \
         holding a green result for work that never executed, with an exit status \
         agreeing. `reaper up` makes the missing sessions; naming one session runs \
         just that one",
        missing.len(),
        missing.join(", "),
        sync::RESULTS
    )
    .into())
}

fn implied_sessions(
    store: &Store,
    explicit: Option<String>,
    project: Option<&str>,
) -> Result<Vec<Session>> {
    if let Some(name) = explicit {
        let s = store
            .get(&name)?
            .ok_or_else(|| format!("no session named {name:?}; try `reaper list`"))?;
        // A verb that knows which project it is acting for must not cross to
        // another project's machine on the strength of a typo: pushing tree A
        // into session B's workspace, or running A's command there, poisons B.
        // Verbs with no project in hand (`down foo` from anywhere) still work.
        if let Some(p) = project {
            if s.project != p {
                return Err(format!(
                    "session {name:?} belongs to {:?}, but this command is acting for {p:?}. Run it from that project (or with its --manifest), or name one of this project's sessions",
                    s.project
                )
                .into());
            }
        }
        return Ok(vec![s]);
    }

    // The project is passed in by any verb that has already read a manifest, so
    // that `--manifest` means the same thing everywhere. It used to be read
    // from `.reaper.toml` here regardless, which made `--manifest` decide what
    // to run while the current directory decided where to run it -- and pointed
    // at a project with no sessions, `reaper sync --manifest other.toml` failed
    // saying there were no sessions for a project it had not been asked about.
    let project = match project {
        Some(p) => p.to_string(),
        None => {
            let here = Path::new(".reaper.toml");
            if !here.exists() {
                return Err(
                    "not inside a project, so there is nothing implied. Name a session, or run \
                     this where a .reaper.toml is"
                        .into(),
                );
            }
            reaper_manifest::load(here)?.project
        }
    };
    let mine: Vec<Session> = store
        .list()?
        .into_iter()
        .filter(|s| s.project == project)
        .collect();

    if mine.is_empty() {
        // Naming `up` rather than only `list`. "The whole loop: sync, build,
        // reset, run" reads as though it includes bringing a machine up, and
        // `reaper test` is the first thing a new tenant runs -- so the answer
        // to "there are none" should be the command that makes one, not just
        // the one that confirms there are none.
        return Err(format!(
            "no sessions for {project:?}. `reaper up` creates one (it is not part \
             of `reaper test`, which needs a session to already be there); \
             `reaper list` shows what is running"
        )
        .into());
    }
    Ok(mine)
}

pub fn renew(
    session: Option<String>,
    ttl: Option<String>,
    manifest_path: Option<PathBuf>,
) -> Result<()> {
    let cfg = load_config()?;
    let store = Store::open();
    let provider = provider_for(&cfg)?;
    let project = project_of(manifest_path)?;

    // Per session, to the end: one machine the sweeper took must not leave
    // its siblings unrenewed -- the surviving sessions are exactly the ones
    // that still need their expiry moved.
    let mut failures = 0;
    for s in implied_sessions(&store, session, project.as_deref())? {
        let ttl = match &ttl {
            Some(t) => duration::parse(t)?,
            None => s.ttl,
        };
        let expires_at = SystemTime::now() + ttl;
        // Same reason as `down`: moving an expiry somewhere this reaper no
        // longer manages either fails or, worse, moves somebody else's.
        if let Some(placed_on) = s.node.as_deref() {
            provider.accepts_placement(placed_on)?;
        }
        match provider.set_expiry(&s.machine, expires_at) {
            Ok(()) => {
                store.update(&s.name, |st| {
                    st.expires_at = expires_at;
                    st.ttl = ttl;
                })?;
                say!("{}: expires in {}", s.name, duration::format(ttl));
            }
            Err(reaper_core::ProviderError::NotFound(_)) => {
                failures += 1;
                warn_line!(
                    "{}: its machine is gone (the sweeper collects anything past its expiry); there is nothing left to renew. `reaper down {}` clears the record",
                    s.name, s.name
                );
            }
            Err(e) => {
                failures += 1;
                warn_line!("{}: could not renew: {e}", s.name);
            }
        }
    }
    if failures > 0 {
        return Err(format!("{failures} session(s) could not be renewed").into());
    }
    Ok(())
}

pub fn down(session: Option<String>, all: bool, manifest_path: Option<PathBuf>) -> Result<()> {
    let cfg = load_config()?;
    let store = Store::open();
    let provider = provider_for(&cfg)?;

    let targets = if all {
        store.list()?
    } else {
        let project = project_of(manifest_path.clone())?;
        implied_sessions(&store, session, project.as_deref())?
    };

    if targets.is_empty() {
        say!("no sessions");
        return Ok(());
    }

    let mut failures = 0;
    for s in targets {
        // OWNERSHIP FIRST, BEFORE ANYTHING THAT TOUCHES THE MACHINE. This
        // record was written by a different process, possibly days ago, and
        // THE POOL REUSES IDENTIFIERS: machine 9005 was one session's and was
        // handed to another after the first was collected. The store is
        // per-box, so a record here can name a machine another box is using
        // right now, and `down` is aimed by exactly such a record.
        //
        // This check used to sit AFTER collect_last_results, which ssh's and
        // rsync's into the machine to fetch results -- so a stale record sent
        // this session's key into another project's VM before anything asked
        // whether the machine was ours. The collection is worth having and it
        // is not worth having first.
        //
        // Only a definite mismatch acts. An error or an "I cannot tell" is
        // left to fall through to `destroy`, which is the behavior that
        // existed before this check: a provider that cannot answer this
        // question cannot carry out the destroy either, and it reports that
        // itself rather than stranding a session nobody can remove.
        if let Ok(Some(false)) = provider.bears_name_of(&s.machine, &s.name) {
            // THE MACHINE IS LEFT ALONE AND THE RECORD IS FORGOTTEN. Doing
            // neither was the wedge: `down` is the only verb that can clear a
            // record, so a recycled id left a session that could be neither
            // cleared nor reused, while `list` told the operator to
            // "reconcile" with a verb that does not exist. The record is
            // PROVABLY stale -- the machine bears another session's name -- so
            // forgetting it loses nothing and hides nothing; what it hid
            // before was the operator's only way out. Same shape as the
            // NotFound arm below, and not a failure for the same reason: the
            // operator asked to be rid of this session, and they are.
            store.remove(&s.name)?;
            forget_workstation_files(&s.name);
            say!(
                "{}: machine {} carries another session's name now -- left alone, and this box's record is forgotten",
                s.name,
                s.machine
            );
            continue;
        }

        // Results next, now that the machine is known to be this session's.
        // Before the heartbeat stops: a collection of a large artifact takes
        // time, and the expiry should keep moving while it does.
        collect_last_results(&cfg, &s, manifest_path.as_deref());

        // THE RECORD'S PLACE MUST STILL BE OURS. A destroy addressed where
        // this reaper no longer manages gets "no machine there by that name"
        // -- indistinguishable from one somebody already removed -- and
        // acting on that reading removes the session from the store while
        // the machine keeps running somewhere else.
        if let Some(placed_on) = s.node.as_deref() {
            provider.accepts_placement(placed_on)?;
        }

        match provider.destroy(&s.machine) {
            Ok(()) => {
                store.remove(&s.name)?;
                forget_workstation_files(&s.name);
                say!("{}: destroyed", s.name);
            }
            // Already gone. The usual reason is the happy one: the session
            // outlived its expiry and the sweeper did exactly its job. Treating
            // that as a failure would leave the operator with a session they
            // cannot get rid of, so destroy is idempotent.
            Err(reaper_core::ProviderError::NotFound(_)) => {
                store.remove(&s.name)?;
                forget_workstation_files(&s.name);
                say!("{}: already gone; forgotten", s.name);
            }
            Err(e) => {
                failures += 1;
                // The session stays in the store deliberately: forgetting it
                // here would hide a machine that still exists. It carries an
                // expiry, so the sweeper is the backstop either way.
                if s.creating {
                    // No expiry was ever written to this machine -- its
                    // create did not finish -- so the usual reassurance
                    // would be false here. There is no backstop but a retry.
                    warn_line!(
                        "{}: could not destroy {}: {e}. The session is kept so it \
                         stays visible. Its create never finished, so the machine \
                         carries no expiry and nothing will collect it on its own: \
                         run `reaper down {}` again once it can be destroyed",
                        s.name,
                        s.machine,
                        s.name
                    );
                } else {
                    warn_line!(
                        "{}: could not destroy {}: {e}. The session is kept so it \
                         stays visible; its expiry means it will be collected regardless",
                        s.name,
                        s.machine
                    );
                }
            }
        }
    }

    if failures > 0 {
        return Err(format!("{failures} session(s) could not be destroyed").into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Getting work in, and results back out
// ---------------------------------------------------------------------------

/// Every image this guest declared, in one list and without duplicates.
///
/// Pre-pulling covers the toolchain as well as the tenant's own stack: both are
/// declared, both are needed, and a digest already in the store costs nothing
/// to ask for again.
fn declared_images(g: &reaper_manifest::Guest, job: &reaper_manifest::Job) -> Vec<String> {
    // This session's job, and not its siblings'. Each job has a machine of its
    // own, and pre-pulling a toolchain only another shard runs would spend
    // minutes of this one's clone on an image it never starts.
    let mut all: Vec<String> = g
        .build
        .as_ref()
        .and_then(|b| b.image.clone())
        .into_iter()
        .chain(job.image.clone())
        .chain(g.run.images.iter().cloned())
        .collect();
    all.sort();
    all.dedup();
    all
}

/// Fetch what the manifest declared, and do not let a failure cost a session.
///
/// A pre-pull is an optimisation -- the engine would fetch on demand anyway --
/// so a registry outage should cost a slow first build and never a machine that
/// took nine minutes to clone.
fn prepull(ssh: &Ssh, session: &str, images: &[String]) {
    if images.is_empty() {
        return;
    }
    say!("{session}: fetching {} declared image(s)", images.len());
    let command = format!("{RUNNER_PATH} pull {}", images.join(" "));
    if let Err(e) = ssh.run_live(&command, "pre-pulling images") {
        warn_line!(
            "{session}: could not pre-fetch images: {e}. The session is up and \
             usable; the first build will fetch them itself."
        );
    }
}

/// The tree that belongs to a session, if we are standing in it.
///
/// `down` may be run from anywhere, and results have nowhere to land unless
/// the project they belong to is here. Saying so beats writing them somewhere
/// arbitrary.
fn tree_for(s: &Session, manifest_path: Option<&Path>) -> Option<PathBuf> {
    // The explicit --manifest wins, exactly as it does for selecting the
    // sessions: a `down --manifest X` that selected X's sessions and then
    // "could not find" X's tree was collecting from half a contract.
    if let Some(p) = manifest_path {
        let m = reaper_manifest::load(p).ok()?;
        if m.project == s.project {
            let root = p
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            return Some(root);
        }
        return None;
    }
    let here = Path::new(".reaper.toml");
    let project = reaper_manifest::load(here).ok()?.project;
    (project == s.project).then(|| PathBuf::from("."))
}

/// One reverse-sync, built ready to run repeatedly.
///
/// Where it lands is the session's business rather than the tree's: a session
/// running a named job collects into a directory of its own, so that its
/// siblings -- other machines running the same suite, writing the same file
/// names -- do not overwrite each other. See [`results_subdir`].
fn results_plan(
    cfg: &Config,
    ssh: &Ssh,
    rsh: &Path,
    s: &Session,
    remote_results: &str,
    tree: &Path,
) -> Result<sync::Plan> {
    let mut local = tree.join(sync::RESULTS);
    if let Some(d) = results_subdir(s) {
        local.push(d);
    }
    std::fs::create_dir_all(&local)?;
    Ok(sync::pull(
        &cfg.session.rsync_command,
        rsh,
        ssh,
        remote_results,
        &local,
    ))
}

pub fn sync(session: Option<String>, manifest_path: Option<PathBuf>) -> Result<()> {
    let cfg = load_config()?;
    let (manifest, tree) = load_manifest_at(manifest_path)?;
    let store = Store::open();

    // Per session, to the end: an unreachable machine costs itself, never
    // its siblings their copy of the tree.
    //
    // At once where the project declares jobs, for the reason given in `exec`:
    // several sessions each waiting on their own rsync is several waits that
    // did not have to be taken one after another, and this direction has no
    // terminal output to interleave -- rsync's own is captured either way.
    let sessions = implied_sessions(&store, session, Some(&manifest.project))?;
    let concurrent = sessions.len() > 1 && sessions.iter().any(|s| s.job.is_some());

    let failures = AtomicUsize::new(0);
    let one = |s: &Session| {
        let attempt = || -> Result<()> {
            // Renewed only while THIS session's work runs, and stopped when it
            // returns. Nothing renews between commands.
            let _renewing = Renewing::during(&cfg, &s.name);
            let ssh = ssh_for(&cfg, s)?;
            deliver_runner(&ssh)?;
            let (work, results) = workspace(&ssh, &manifest.project)?;
            let rsh = sync::rsh_wrapper(&ssh, &state_file(&s.name, "rsh")?)?;

            say!("{}: {} -> {}", s.name, tree.display(), ssh.describe());
            let (plans, worktree) = sync::push_plans(
                &cfg.session.rsync_command,
                &rsh,
                &ssh,
                &tree,
                &work,
                &manifest.sync_exclude,
            )?;
            if let Some(wt) = &worktree {
                // Said, because the tree that lands there is not a copy of
                // this one: it carries a repository this directory does not.
                say!(
                    "{}: {} is a linked working tree; shipping the repository it shares at {}",
                    s.name,
                    tree.display(),
                    wt.common.display()
                );
            }
            // The tree's own sync is the first plan whatever the shape, and
            // the only one whose removals are the operator's.
            let mut pushed = String::new();
            for (i, plan) in plans.iter().enumerate() {
                let out = plan.run()?;
                if i == 0 {
                    pushed = out;
                }
            }
            // Said out loud, because the alternative is inferring it. A
            // baseline taken by stashing removes files, and if that removal
            // does not reach the guest the build there compiles code the
            // operator deleted -- a green baseline for the wrong reason, and
            // the one failure in this channel that looks like success.
            let removed = sync::deletions(&pushed);
            if removed > 0 {
                say!(
                    "{}: {removed} path(s) removed there to match the tree here",
                    s.name
                );
            }
            store.update(&s.name, |st| st.synced_at = Some(SystemTime::now()))?;

            // And straight back, so a session that already holds results hands
            // them over on the first sync rather than waiting for a run.
            results_plan(&cfg, &ssh, &rsh, s, &results, &tree)?.run()?;

            // WHAT IT MOVED, NOT THAT IT RAN. The bare word "synced" went out
            // after a tree of 39,047 files and after one of 1,136 -- the same
            // word, thirty-five times apart -- so an operator watching a sync
            // take twenty minutes could not tell a long scan of an unchanged
            // tree from a transfer that moved all of it. rsync knows both
            // figures and reaper was throwing them away.
            //
            // Two counts because they answer different questions: EXAMINED is
            // the clock, TRANSFERRED is the wire. And the excludes, because a
            // file that did not move because nobody asked for it to move is
            // the other half of what the operator is looking at.
            // THE PATTERNS AS RSYNC RECEIVES THEM. The results directory is
            // excluded anchored, `/out/`, and the tenant's own patterns go
            // through verbatim -- so printing the bare name for one and the
            // raw pattern for the others would show the operator two
            // different things under one heading, when the question they are
            // answering is what rsync was actually told.
            let excluded: Vec<String> = std::iter::once(format!("/{}/", sync::RESULTS))
                .chain(manifest.sync_exclude.iter().cloned())
                .collect();
            match sync::moved(&pushed) {
                Some(m) => say!(
                    "{}: synced -- {} of {} path(s) moved, {}, excluding {}",
                    s.name,
                    m.transferred,
                    m.examined,
                    reaper_core::bytes::format(m.bytes),
                    excluded.join(", ")
                ),
                // NOT REPORTED AS A SYNC THAT MOVED NOTHING. An rsync build
                // that writes no stats block has not said the tree was
                // unchanged; it has said nothing, and those read identically
                // to anyone who is told "0 of 0".
                None => say!(
                    "{}: synced -- rsync reported no counts, so what moved is unknown (excluding {})",
                    s.name,
                    excluded.join(", ")
                ),
            }
            Ok(())
        };
        if let Err(e) = attempt() {
            failures.fetch_add(1, Ordering::Relaxed);
            warn_line!("{}: could not sync: {e}", s.name);
            if let Some(note) = expiry_note(s) {
                warn_line!("{note}");
            }
        }
    };

    if concurrent {
        std::thread::scope(|scope| {
            for s in &sessions {
                scope.spawn(move || one(s));
            }
        });
    } else {
        for s in &sessions {
            one(s);
        }
    }

    let failures = failures.load(Ordering::Relaxed);
    if failures > 0 {
        return Err(format!("{failures} session(s) could not be synced").into());
    }
    Ok(())
}

/// Take `@pristine` after a run, if the tenant wants resets and has none yet.
///
/// Be exact about what this captures: the state *after* the whole run, test
/// residue included -- not the state right after the stack came up, which is
/// what a runner would take if it could tell the difference. It cannot: a
/// tenant's command is opaque, and "the stack is up now" is that tenant's
/// vocabulary. A project that wants a tighter point calls `reaper snapshot` at
/// the moment it chooses.
///
/// Reset is deterministic either way. Every reset returns to the same place; it
/// is just a slightly later place than the plan first imagined.
fn take_pristine(ssh: &Ssh, session: &str, manifest: &Manifest) {
    if manifest.reset.is_empty() {
        return;
    }
    for d in &manifest.reset {
        match ssh.run(
            &format!("{RUNNER_PATH} snapshot --dataset {d} --name {PRISTINE} --if-absent"),
            "taking the pristine snapshot",
        ) {
            // The runner says so only when it actually took one, so a second
            // run does not repeat the explanation.
            Ok(out) if out.contains("snapshot=") => say!(
                "{session}: {d} snapshotted as {PRISTINE} -- as it stands now, after this run. \
                 `reaper snapshot` names an earlier point if you want one"
            ),
            Ok(_) => {}
            // Not fatal. The run succeeded, and that is what was asked for.
            Err(e) => warn_line!("{session}: could not take {PRISTINE}: {e}"),
        }
    }
}

/// Start the in-guest reset trigger, idempotently.
///
/// Started with the session and again before anything that might need it, for
/// the same reason the runner is re-delivered: it is one cheap call over an
/// open connection, and a session whose loop died for any reason repairs
/// itself rather than failing a tenant's reset much later.
fn start_control(ssh: &Ssh, project: &str) -> Result<()> {
    ssh.run(
        &format!("{RUNNER_PATH} control --project {project} start"),
        "starting the reset trigger",
    )?;
    Ok(())
}

/// The datasets a manifest asks to be able to roll back.
fn reset_datasets(manifest: &Manifest) -> &[String] {
    &manifest.reset
}

/// The points a session's state can be rolled back to.
fn existing_snapshots(ssh: &Ssh, dataset: &str) -> Result<Vec<String>> {
    let out = ssh.run(
        &format!("{RUNNER_PATH} snapshots --dataset {dataset}"),
        "listing snapshots",
    )?;
    Ok(out.split_whitespace().map(str::to_string).collect())
}

/// The loop, as one verb: sync, build, reset, run.
///
/// Composition rather than new machinery -- each step is the same code path the
/// individual verb uses, so nothing behaves differently for having been called
/// from here. What this adds is the order, and the judgement about which steps
/// have anything to do.
pub fn test(
    to: Option<String>,
    session: Option<String>,
    profile: Option<String>,
    manifest_path: Option<PathBuf>,
) -> Result<()> {
    let (manifest, tree) = load_manifest_at(manifest_path.clone())?;

    // Which sessions this loop will act on, asked before anything is touched.
    // `sync` asks the same question a moment later and would refuse just as
    // clearly -- but by then the results directory has been emptied, and a
    // loop that could not start must not cost the last one its output.
    let sessions = implied_sessions(&Store::open(), session.clone(), Some(&manifest.project))?;
    if session.is_none() {
        every_job_has_a_session(&manifest, &sessions)?;
    }

    // Before anything else, and only here. `test` is the whole loop, so this
    // is exactly once per run -- whereas clearing inside `build` or `run`
    // would have the second step delete the first step's output. What it
    // prevents is the shape found while wiring a full-stack tier: `test`
    // failed in the build verb, never reached the run, pulled nothing back,
    // and left eight result files from a green run four hours earlier sitting
    // in `out/`. The exit status said failed and the artifacts said passed.
    match sync::clear_results(&tree) {
        Ok(0) => {}
        Ok(n) => say!(
            "{}: cleared {n} entr{} from {}/ -- this run's results, and only this run's, land there",
            manifest.project,
            if n == 1 { "y" } else { "ies" },
            sync::RESULTS
        ),
        // Not fatal. A results directory that will not clear is a permissions
        // problem worth saying out loud, but refusing to run the tests over it
        // helps nobody -- and the operator now knows what `out/` holds.
        Err(e) => warn_line!(
            "{}: could not clear {}/ before this run ({e}), so it may still hold results from an earlier one",
            manifest.project,
            sync::RESULTS
        ),
    }

    say!("{}: sync", manifest.project);
    sync(session.clone(), manifest_path.clone())?;

    // A project with no build step is ordinary -- the smallest legal manifest
    // has none -- so this is a skip rather than a failure.
    let builds = manifest.guests.iter().any(|g| g.build.is_some());
    if builds {
        say!("{}: build", manifest.project);
        exec(
            Verb::Build,
            session.clone(),
            profile.clone(),
            manifest_path.clone(),
        )?;
    } else {
        say!("{}: no build declared; skipping", manifest.project);
    }

    reset_before_run(&manifest, to, session.clone(), manifest_path.clone())?;

    say!("{}: run", manifest.project);
    exec(Verb::Run, session, profile, manifest_path)?;
    Ok(())
}

/// Roll state back, but only when there is somewhere to roll back to.
///
/// On a session that has never had a successful run there is no `@pristine`,
/// and resetting would fail on the first pass of `test` for a reason that has
/// nothing to do with the project. `run` takes the snapshot at the end of that
/// first pass, so every later `test` gets the full four steps.
fn reset_before_run(
    manifest: &Manifest,
    to: Option<String>,
    session: Option<String>,
    manifest_path: Option<PathBuf>,
) -> Result<()> {
    let name = to.clone().unwrap_or_else(|| PRISTINE.to_string());
    if manifest.reset.is_empty() {
        say!("{}: no reset datasets declared; skipping", manifest.project);
        return Ok(());
    }

    let cfg = load_config()?;
    let store = Store::open();
    let sessions = implied_sessions(&store, session.clone(), Some(&manifest.project))?;

    // Asked of the session rather than assumed, because "has this project ever
    // completed a run here" is a fact about the machine and not about the
    // manifest. Per session, too: a fresh session skipping its first reset
    // must not cancel the rollback its older sibling was owed.
    for s in &sessions {
        // Renewed only while THIS session's work runs, and stopped when it
        // returns. Nothing renews between commands.
        let _renewing = Renewing::during(&cfg, &s.name);
        let ssh = ssh_for(&cfg, s)?;
        deliver_runner(&ssh)?;
        let mut missing = false;
        for d in &manifest.reset {
            if !existing_snapshots(&ssh, d)?.iter().any(|n| n == &name) {
                // A point the tenant asked for by name and that does not exist
                // is a different thing from having no pristine yet: the first
                // is very likely a typo, and skipping it silently would run the
                // command against whatever state happened to be there.
                if to.is_some() {
                    return Err(format!(
                        "{}: there is no {name:?} to reset to. `reaper snapshot {name}` names one, or a run can name it for itself through $REAPER_CONTROL/snapshot",
                        s.name
                    )
                    .into());
                }
                say!(
                    "{}: nothing to reset to yet; this run will take {PRISTINE}",
                    s.name
                );
                missing = true;
                break;
            }
        }
        if missing {
            continue;
        }
        say!("{}: reset to {name}", s.name);
        reset(to.clone(), Some(s.name.clone()), manifest_path.clone())?;
    }
    Ok(())
}

pub fn snapshot(
    name: String,
    session: Option<String>,
    manifest_path: Option<PathBuf>,
) -> Result<()> {
    let cfg = load_config()?;
    let (manifest, _) = load_manifest_at(manifest_path)?;
    let store = Store::open();

    let datasets = reset_datasets(&manifest);
    if datasets.is_empty() {
        return Err(format!(
            "{} declares no reset datasets, so there is no state to name a point in. \
             Add `[reset]` with `datasets = [\"state\"]` to the manifest",
            manifest.project
        )
        .into());
    }

    for s in implied_sessions(&store, session, Some(&manifest.project))? {
        // Renewed only while THIS session's work runs, and stopped when it
        // returns. Nothing renews between commands.
        let _renewing = Renewing::during(&cfg, &s.name);
        let ssh = ssh_for(&cfg, &s)?;
        deliver_runner(&ssh)?;
        for d in datasets {
            // Quoted: the name is the one free-text argument on this line,
            // and the runner's own validation runs only after the remote
            // shell has already parsed the string.
            ssh.run(
                &format!(
                    "{RUNNER_PATH} snapshot --dataset {d} --name {}",
                    job::quote(&name)
                ),
                "taking a snapshot",
            )?;
        }
        say!("{}: {} snapshotted as {name}", s.name, datasets.join(", "));
    }
    Ok(())
}

pub fn reset(
    to: Option<String>,
    session: Option<String>,
    manifest_path: Option<PathBuf>,
) -> Result<()> {
    let cfg = load_config()?;
    let (manifest, _) = load_manifest_at(manifest_path)?;
    let store = Store::open();

    let datasets = reset_datasets(&manifest);
    if datasets.is_empty() {
        return Err(format!(
            "{} declares no reset datasets, so there is nothing to roll back. \
             Add `[reset]` with `datasets = [\"state\"]` to the manifest",
            manifest.project
        )
        .into());
    }
    let name = to.unwrap_or_else(|| PRISTINE.to_string());

    for s in implied_sessions(&store, session, Some(&manifest.project))? {
        // Renewed only while THIS session's work runs, and stopped when it
        // returns. Nothing renews between commands.
        let _renewing = Renewing::during(&cfg, &s.name);
        let ssh = ssh_for(&cfg, &s)?;
        deliver_runner(&ssh)?;

        let started = SystemTime::now();
        for d in datasets {
            // Output goes straight through: the runner announces what it stops
            // and what it rolls back, and that is exactly what somebody
            // watching a reset wants to see.
            ssh.run_live(
                &format!(
                    "{RUNNER_PATH} rollback --dataset {d} --name {}",
                    job::quote(&name)
                ),
                "rolling back",
            )?;
        }
        say!(
            "{}: rolled back to {name} in {}",
            s.name,
            duration::format_rough(started.elapsed().unwrap_or_default())
        );
    }
    Ok(())
}

/// Which of a guest's two commands to run. They differ in what they execute
/// and in nothing else, which is why they share a path.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Build,
    Run,
}

impl Verb {
    fn label(self) -> &'static str {
        match self {
            Verb::Build => "build",
            Verb::Run => "run",
        }
    }
}

pub fn exec(
    which: Verb,
    session: Option<String>,
    profile: Option<String>,
    manifest_path: Option<PathBuf>,
) -> Result<()> {
    let cfg = load_config()?;
    let (manifest, tree) = load_manifest_at(manifest_path)?;
    let store = Store::open();

    let profile = match &profile {
        Some(name) => Some(manifest.profiles.get(name).ok_or_else(|| {
            let known: Vec<&str> = manifest.profiles.keys().map(String::as_str).collect();
            format!(
                "the manifest has no profile {name:?}; it defines: {}",
                if known.is_empty() {
                    "none".to_string()
                } else {
                    known.join(", ")
                }
            )
        })?),
        None => None,
    };

    // Refused up front, so the per-guest skip below can never add up to a
    // silent no-op: `reaper build` on a project with no build step anywhere
    // is a misunderstanding worth a sentence.
    if which == Verb::Build && manifest.guests.iter().all(|g| g.build.is_none()) {
        return Err(format!(
            "{} declares no build for any guest, so there is nothing to build. A project whose test command needs no build step is ordinary; run it instead",
            manifest.project
        )
        .into());
    }

    let named = session.is_some();
    let sessions = implied_sessions(&store, session, Some(&manifest.project))?;
    // Not when a session was named: asking for one session is asking for one
    // session, and that is how a shard is re-run on its own after a failure.
    if !named {
        every_job_has_a_session(&manifest, &sessions)?;
    }

    // Everything the verb needs, resolved for every session before any of them
    // is touched.
    //
    // These are refusals about the request rather than failures of one machine
    // -- a session whose guest or job the manifest no longer describes, one
    // that has never been synced -- and they used to be found mid-loop, which
    // on a two-session project meant the first session had already run and the
    // verb then threw its output away. Asked here, nothing has been spent when
    // the answer is no. It is also what lets the work below run concurrently:
    // a thread cannot refuse on the whole verb's behalf.
    struct Work<'m> {
        s: Session,
        g: &'m reaper_manifest::Guest,
        image: Option<&'m String>,
        caches: Vec<String>,
        warm: bool,
        script: String,
    }

    let mut work: Vec<Work> = Vec::new();
    for s in sessions {
        // Nothing has ever been pushed, so the workspace is empty; a build
        // has nothing to compile and a run's "success" would be meaningless
        // -- and on a project with reset datasets, that success would take
        // @pristine of unseeded state, poisoning every later reset.
        if s.synced_at.is_none() {
            return Err(format!(
                "{}: nothing has been synced into it yet, so there is nothing to {}. `reaper sync` pushes the tree (and `reaper test` does all of this in order)",
                s.name,
                which.label()
            )
            .into());
        }
        let g = manifest.guest(&s.guest).ok_or_else(|| {
            format!(
                "this session runs on {:?}, and the manifest no longer names that \
                 guest. Take the session down, or put the guest back",
                s.guest
            )
        })?;
        // By the name the session recorded, never by position. A manifest
        // edited between `up` and here would otherwise hand this machine a
        // different job's command, and nothing about the run would look wrong
        // -- the results would simply be the wrong shard's, under this one's
        // name.
        let job = g.job(s.job.as_deref()).ok_or_else(|| match &s.job {
            Some(j) => format!(
                "this session runs job {j:?} of {:?}, and the manifest no longer declares \
                 it. Take the session down, or put the job back",
                g.name
            ),
            None => format!(
                "this session was created before {:?} declared any jobs, and it now \
                 declares some, so there is no command here that belongs to it. \
                 `reaper down {}` clears it, and the next `reaper up` makes one session \
                 per job",
                g.name, s.name
            ),
        })?;

        let (cmd, verb_env, image, mode) = match which {
            Verb::Build => match g.build.as_ref() {
                Some(b) => (&b.cmd, &b.env, b.image.as_ref(), b.exec),
                // A skip, not a failure: build is per-guest, and a manifest
                // mixing a compiled guest with an interpreted one is legal.
                // The nothing-to-build-anywhere case was refused before the
                // loop, so silence here never means "did nothing at all".
                None => {
                    say!("{}: {} declares no build; skipping", s.name, g.name);
                    continue;
                }
            },
            Verb::Run => (&job.cmd, &job.env, job.image.as_ref(), job.exec),
        };

        // The schema guarantees these agree, having checked the resolved form.
        // Asserting it here costs a line and turns an impossible state into a
        // sentence rather than into an argument the runner would refuse.
        let image = match mode {
            Exec::Container => Some(
                image.ok_or_else(|| format!("{}: container execution with no image", g.name))?,
            ),
            Exec::Host => None,
        };

        // A cold profile still names every cache; what changes is that the
        // runner gives it an empty one. That is the whole of determinism mode:
        // if a run passes here, a warm cache was not the reason. Dropping the
        // names instead -- which this did first -- broke every command that
        // referred to a cache path, which is the documented way to use one.
        let warm = profile.and_then(|p| p.warm_cache) != Some(false);
        let caches: Vec<String> = g
            .build
            .as_ref()
            .map(|b| b.cache.clone())
            .unwrap_or_default();

        let env: BTreeMap<String, String> = job::overlay(verb_env, profile.map(|p| &p.env));
        let script = job::render(cmd, &env);

        work.push(Work {
            s,
            g,
            image,
            caches,
            warm,
            script,
        });
    }

    // Whether these happen at once, and the rule behind it: A MANIFEST THAT
    // DECLARES JOBS ASKED FOR THEM TOGETHER. That is what declaring them
    // means -- a suite split into four pieces that still takes four hours to
    // run is the entire problem jobs exist to solve. A manifest that declares
    // none behaves exactly as it did, one session after another with the
    // command's output live on the terminal, because nothing about guests ever
    // promised otherwise and taking that away would be a change nobody asked
    // for.
    //
    // Unbounded on purpose. The figure that rations machines is
    // session.max_concurrent and it was spent at `up`: every session here
    // already exists, so bounding this would only make an operator wait for
    // machines they are already paying for. What it costs locally is an ssh
    // client and an rsync per session.
    let concurrent = work.len() > 1 && work.iter().any(|w| w.s.job.is_some());

    let failures = AtomicUsize::new(0);
    let one = |w: &Work| {
        let s = &w.s;
        // Renewed only while THIS session's work runs, and stopped when it
        // returns. Nothing renews between commands.
        let _renewing = Renewing::during(&cfg, &s.name);

        // Where this session's output will be, when it is not the terminal.
        //
        // One terminal cannot show several commands at once; interleaved they
        // are worse than either alone, and attributing a line to a machine
        // afterwards is guesswork. So a concurrent verb sends each session's
        // output to a file in that session's own results directory ON THE
        // GUEST -- which means it comes back on the channel that is already
        // running, every few seconds while the command runs and once more when
        // it stops. `tail -f` on the workstation's copy is the live view, and
        // the file is there afterwards whether the command passed or failed.
        let log = concurrent.then(|| {
            let mut p = PathBuf::from(sync::RESULTS);
            if let Some(d) = results_subdir(s) {
                p.push(d);
            }
            p.push(format!("{}.log", which.label()));
            p
        });

        // Everything from here on is one session's business. A failure --
        // unreachable machine, failed command, broken results channel --
        // costs this session and is reported; its siblings still run, and
        // the verb exits non-zero at the end. One dead machine silently
        // cancelling every other session's run was the multi-session bug
        // this file kept re-growing.
        let attempt = || -> Result<()> {
            let ssh = ssh_for(&cfg, s)?;
            deliver_runner(&ssh)?;
            let (_, results) = workspace(&ssh, &manifest.project)?;
            // Over stdin, as a file. Never as a quoted argument: a command
            // containing an apostrophe passed inline closes the quote, and the
            // rest of it then runs somewhere nobody intended.
            ssh.put_executable(w.script.as_bytes(), JOB_PATH)?;

            let mut command = format!(
                "{RUNNER_PATH} exec --project {} --job {JOB_PATH}",
                manifest.project
            );
            if let Some(i) = w.image {
                command.push_str(&format!(" --image {i}"));
            }
            for c in &w.caches {
                command.push_str(&format!(" --cache {c}"));
            }
            if !w.warm {
                command.push_str(" --cold");
            }
            // Redirected by the remote shell rather than captured here: the
            // runner's own announcements go to stderr and belong in the same
            // file as the command's output, and a pipe read on this side would
            // have to be drained by a thread per session to avoid filling.
            if log.is_some() {
                let remote = format!("{results}/{}.log", which.label());
                command = format!("{command} > {} 2>&1", job::quote(&remote));
            }

            let rsh = sync::rsh_wrapper(&ssh, &state_file(&s.name, "rsh")?)?;
            let plan = results_plan(&cfg, &ssh, &rsh, s, &results, &tree)?;

            let cold = if w.warm { "" } else { " (cold)" };
            match &log {
                Some(p) => say!(
                    "{}: {} on {}{} -- output to {}",
                    s.name,
                    which.label(),
                    w.g.name,
                    cold,
                    p.display()
                ),
                None => say!("{}: {} on {}{}", s.name, which.label(), w.g.name, cold),
            }

            // Results flow while the command runs, not after it. A failure
            // trace must never exist only on a machine scheduled for
            // destruction, and the interesting failures are the ones that end
            // with the operator giving up and running `down`. Under capture
            // this channel carries the output itself, which is what makes the
            // live view possible at all.
            let stop = Arc::new(AtomicBool::new(false));
            let collector = {
                let plan = plan.clone();
                let stop = Arc::clone(&stop);
                let interval = cfg.session.results_interval;
                let name = s.name.clone();
                std::thread::spawn(move || {
                    let mut complained = false;
                    while !stop.load(Ordering::Relaxed) {
                        // Slept in slices so that stopping is prompt: the
                        // interval is minutes-scale in some configurations,
                        // and a command that finished should not wait one out.
                        let slice = Duration::from_millis(200);
                        let mut waited = Duration::ZERO;
                        while waited < interval && !stop.load(Ordering::Relaxed) {
                            std::thread::sleep(slice);
                            waited += slice;
                        }
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if let Err(e) = plan.run() {
                            // Once. A broken channel would otherwise print on
                            // every tick and bury the output of the command
                            // itself.
                            if !complained {
                                warn_line!("{name}: results are not coming back: {e}");
                                complained = true;
                            }
                        }
                    }
                })
            };

            let outcome = ssh.run_live(&command, which.label());
            stop.store(true, Ordering::Relaxed);
            let _ = collector.join();

            // The last pass happens whatever the command did, and before its
            // failure is reported: a failed run is exactly when its trace
            // matters.
            let collected = plan.run();

            match (outcome, collected) {
                (Err(e), pulled) => {
                    if let Err(p) = pulled {
                        warn_line!("{}: results could not be collected: {p}", s.name);
                    }
                    return Err(e.into());
                }
                (Ok(()), Err(p)) => return Err(p.into()),
                (Ok(()), Ok(_)) => {
                    say!("{}: {} finished", s.name, which.label());
                    if which == Verb::Run {
                        take_pristine(&ssh, &s.name, &manifest);
                    }
                }
            }
            Ok(())
        };

        if let Err(e) = attempt() {
            failures.fetch_add(1, Ordering::Relaxed);
            warn_line!("{}: {} failed: {e}", s.name, which.label());
            // The output did not go to the terminal, so the failure has to say
            // where it did go, or it is a failure with no trace attached.
            if let Some(p) = &log {
                warn_line!("{}: what it printed is in {}", s.name, p.display());
            }
            if let Some(note) = expiry_note(s) {
                warn_line!("{note}");
            }
        }
    };

    if concurrent {
        say!(
            "{}: {} on {} sessions at once",
            manifest.project,
            which.label(),
            work.len()
        );
        std::thread::scope(|scope| {
            for w in &work {
                scope.spawn(move || one(w));
            }
        });
    } else {
        for w in &work {
            one(w);
        }
    }

    let failures = failures.load(Ordering::Relaxed);
    if failures > 0 {
        return Err(format!("{failures} session(s) failed to {}", which.label()).into());
    }
    Ok(())
}

/// One last reverse-sync before a machine is destroyed.
///
/// Best-effort throughout, and never allowed to stop a destroy: a machine that
/// cannot be reached is exactly the machine most in need of being taken down,
/// and refusing to remove it because its results could not be fetched would
/// leave the operator with a session they cannot get rid of.
fn collect_last_results(cfg: &Config, s: &Session, manifest_path: Option<&Path>) {
    // Nothing was ever pushed, so there is no workspace to read and nothing
    // could have been written. Attempting it would fail on a directory that was
    // never made, and read as though results had been lost.
    if s.synced_at.is_none() {
        return;
    }

    let Some(tree) = tree_for(s, manifest_path) else {
        warn_line!(
            "{}: not standing in {}, so its results have nowhere to land. \
             Run `reaper sync` from the project before taking it down if you want them",
            s.name,
            s.project
        );
        return;
    };

    let attempt = || -> Result<()> {
        let ssh = ssh_for(cfg, s)?;
        deliver_runner(&ssh)?;
        let (_, results) = workspace(&ssh, &s.project)?;
        let rsh = sync::rsh_wrapper(&ssh, &state_file(&s.name, "rsh")?)?;
        results_plan(cfg, &ssh, &rsh, s, &results, &tree)?.run()?;
        Ok(())
    };

    match attempt() {
        Ok(()) => say!("{}: results collected", s.name),
        Err(e) => {
            warn_line!(
                "{}: could not collect results before destroying it: {e}",
                s.name
            );
            if let Some(note) = expiry_note(s) {
                warn_line!("{note}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// doctor: the site, judged
// ---------------------------------------------------------------------------

/// What the report added up to. `main` maps this to the exit contract
/// (0 healthy-or-warned / 1 any failure / 2 doctor itself could not run),
/// which the generic Ok/Err mapping cannot express. Only the failure count
/// crosses this boundary: the ok/warn tallies live in the printed report,
/// and a field nothing reads is a warning the strict build rightly refuses.
pub struct DoctorVerdict {
    pub fail: usize,
}

struct Report {
    ok: usize,
    warn: usize,
    fail: usize,
}

impl Report {
    fn new() -> Report {
        Report {
            ok: 0,
            warn: 0,
            fail: 0,
        }
    }

    fn section(&mut self, title: &str) {
        say!("\n--- {title} ---\n");
    }

    fn line(&mut self, label: &str, health: reaper_core::Health, detail: &str) {
        let word = match health {
            reaper_core::Health::Ok => {
                self.ok += 1;
                "ok  "
            }
            reaper_core::Health::Warn => {
                self.warn += 1;
                "WARN"
            }
            reaper_core::Health::Fail => {
                self.fail += 1;
                "FAIL"
            }
        };
        say!("{word}  {label}");
        for l in detail.lines() {
            // Six spaces, and the padding-collapse sweep must not "fix" it:
            // this indent is the report's structure, not an accident.
            say!("{}{l}", "      ");
        }
    }
}

/// Judge the site end to end and say what is wrong, in one pass. Every
/// problem is a finding rather than an abort -- knowing that three things
/// broke is worth more than knowing that one did -- and nothing here creates
/// anything unless `--canary` asks for the one deliberate exception.
pub fn doctor(
    manifest_path: Option<PathBuf>,
    canary: bool,
    within: Option<String>,
) -> Result<DoctorVerdict> {
    use reaper_core::Health;
    // A malformed flag is doctor failing to run, not a site finding.
    let within = match within.as_deref() {
        Some(t) => duration::parse(t)?,
        None => Duration::from_secs(15 * 60),
    };

    let mut r = Report::new();
    r.section("workstation");

    // The config is the root of everything else; unparseable means one Fail
    // and the shortest honest report there is.
    let cfg = match reaper_core::config::load() {
        Ok(c) => c,
        Err(e) => {
            r.line("site configuration", Health::Fail, &e.to_string());
            say!("\n{} ok, {} warnings, {} failed", r.ok, r.warn, r.fail);
            return Ok(DoctorVerdict { fail: r.fail });
        }
    };
    r.line(
        "site configuration",
        Health::Ok,
        &format!(
            "{} parses, {} guest(s) registered",
            cfg.path.display(),
            cfg.guests.len()
        ),
    );

    match missing_ssh_key(&cfg) {
        Some(complaint) => r.line("session key", Health::Fail, &complaint),
        None => match &cfg.session.ssh_key {
            Some(k) => r.line(
                "session key",
                Health::Ok,
                &format!("{} exists", k.display()),
            ),
            None => r.line(
                "session key",
                Health::Warn,
                "no session.ssh_key is configured; whatever identities ssh \
                 offers will be tried, which works until it quietly does not",
            ),
        },
    }

    for (what, cmd) in [
        ("ssh command", &cfg.session.ssh_command),
        ("rsync command", &cfg.session.rsync_command),
    ] {
        match resolvable(cmd) {
            Some(path) => r.line(what, Health::Ok, &format!("{cmd} is {}", path.display())),
            None => r.line(
                what,
                Health::Fail,
                &format!(
                    "{cmd} is not on PATH and is not an executable path; \
                          every session operation needs it"
                ),
            ),
        }
    }

    let store = Store::open();
    match store.probe_writable() {
        Ok(()) => r.line(
            "session store",
            Health::Ok,
            &format!("{} is writable", store.path().display()),
        ),
        Err(e) => r.line("session store", Health::Fail, &e.to_string()),
    }

    // Creates that never finished. Their machines, where they exist, carry
    // no expiry tag -- the sweeper will not report them and will not take
    // them -- so this box's records are the one place they show up at all.
    match store.list() {
        Ok(sessions) => {
            let unfinished: Vec<&str> = sessions
                .iter()
                .filter(|s| s.creating)
                .map(|s| s.name.as_str())
                .collect();
            if !unfinished.is_empty() {
                r.line(
                    "unfinished creates",
                    Health::Warn,
                    &format!(
                        "{} record(s) name a create that never finished: {}. Each machine, \
                         if it exists, carries no expiry and nothing will collect it; \
                         `reaper down <session>` destroys it, or forgets the record if \
                         there is nothing there",
                        unfinished.len(),
                        unfinished.join(", ")
                    ),
                );
            }
        }
        Err(e) => r.line(
            "unfinished creates",
            Health::Fail,
            &format!("the session store could not be read, so none can be looked for: {e}"),
        ),
    }

    // Registry coherence: two guests naming one template is legal and worth a
    // person's eyes -- their sessions clone the same machine.
    {
        let mut by_template: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for name in cfg.guest_names() {
            if let Some(t) = cfg.template_for(name) {
                by_template.entry(t).or_default().push(name);
            }
        }
        let shared: Vec<String> = by_template
            .iter()
            .filter(|(_, gs)| gs.len() > 1)
            .map(|(t, gs)| format!("{t} is registered for {}", gs.join(" and ")))
            .collect();
        if shared.is_empty() {
            r.line(
                "guest registry",
                Health::Ok,
                "every guest has its own template",
            );
        } else {
            r.line("guest registry", Health::Warn, &shared.join("\n"));
        }
    }

    // The manifest, when one is in reach. Its absence is a normal state for a
    // doctor run from anywhere, not an unchecked hazard.
    let manifest_at = manifest_path.unwrap_or_else(|| PathBuf::from(".reaper.toml"));
    if manifest_at.exists() {
        match reaper_manifest::load(&manifest_at) {
            Ok(m) => {
                let complaints: Vec<String> = m
                    .guests
                    .iter()
                    .filter_map(|g| unregistered_guest(&cfg, &g.name))
                    .collect();
                if complaints.is_empty() {
                    r.line(
                        "manifest",
                        Health::Ok,
                        &format!(
                            "{} is valid and every guest it names is registered",
                            manifest_at.display()
                        ),
                    );
                } else {
                    r.line("manifest", Health::Fail, &complaints.join("\n"));
                }
            }
            Err(e) => r.line("manifest", Health::Fail, &e.to_string()),
        }
    } else {
        r.line(
            "manifest",
            Health::Ok,
            &format!("no manifest at {}; nothing to judge", manifest_at.display()),
        );
    }

    // The provider. Construction failure IS the credential/config finding --
    // the token is read and permission-checked on this path.
    r.section("provider");
    let provider = match provider_for(&cfg) {
        Ok(p) => p,
        Err(e) => {
            r.line("provider", Health::Fail, &e.to_string());
            r.line(
                "sessions",
                Health::Warn,
                "skipped: without the provider, records cannot be checked \
                 against the machines they claim",
            );
            say!("\n{} ok, {} warnings, {} failed", r.ok, r.warn, r.fail);
            return Ok(DoctorVerdict { fail: r.fail });
        }
    };
    let guests: Vec<reaper_core::RegisteredGuest> = cfg
        .guest_names()
        .iter()
        .filter_map(|n| {
            cfg.template_for(n).map(|t| reaper_core::RegisteredGuest {
                name: (*n).to_string(),
                template: t.to_string(),
            })
        })
        .collect();
    for f in provider.diagnose(&guests) {
        r.line(&f.label, f.health, &f.detail);
    }

    // The records, judged against the machines they claim.
    r.section("sessions");
    let live = provider.list().ok();
    match store.list() {
        Err(e) => r.line("session store", Health::Fail, &e.to_string()),
        Ok(sessions) if sessions.is_empty() => {
            r.line("sessions", Health::Ok, "no sessions recorded");
        }
        Ok(sessions) => {
            let now = SystemTime::now();
            for s in sessions {
                let mut notes = Vec::new();
                let mut worst = Health::Ok;
                match &live {
                    Some(l) if !l.iter().any(|m| m.machine == s.machine) => {
                        worst = Health::Fail;
                        notes.push(format!(
                            "its machine is gone; `reaper down {}` clears the record",
                            s.name
                        ));
                    }
                    Some(_) => {}
                    None => notes.push(
                        "machine check skipped: the provider \
                                        could not list"
                            .to_string(),
                    ),
                }
                if s.remaining(now).is_none() {
                    if worst == Health::Ok {
                        worst = Health::Warn;
                    }
                    notes.push(
                        "its record is expired: the sweeper may take \
                                the machine at any moment"
                            .to_string(),
                    );
                }
                if notes.is_empty() {
                    notes.push("record and machine agree".to_string());
                }
                r.line(&format!("session {}", s.name), worst, &notes.join("\n"));
            }
        }
    }

    if canary {
        r.section("canary");
        run_canary(&mut r, &cfg, provider.as_ref(), within);
    }

    say!("\n{} ok, {} warnings, {} failed", r.ok, r.warn, r.fail);
    Ok(DoctorVerdict { fail: r.fail })
}

/// The active sweeper check: make a machine that is expired from birth, and
/// watch for the sweeper to take it. Inherently safe -- even a crashed doctor
/// leaves nothing the sweeper will not collect -- and the strongest evidence
/// there is: a canary disappearing IS the sweeper working.
fn run_canary(r: &mut Report, cfg: &Config, provider: &dyn Provider, within: Duration) {
    use reaper_core::Health;
    let Some((guest, template)) = cfg.guest_names().first().and_then(|n| {
        cfg.template_for(n)
            .map(|t| ((*n).to_string(), t.to_string()))
    }) else {
        r.line(
            "canary",
            Health::Fail,
            "no guest is registered to clone from",
        );
        return;
    };

    let born_expired = SystemTime::now() - Duration::from_secs(1);
    // Unwatched: the canary is born expired, so the sweeper is its record,
    // and a store entry for it would outlive the thing it named.
    let machine = match provider.create(
        &CreateRequest {
            name: "reaper-doctor-canary".into(),
            template,
            cores: None,
            ram_gb: None,
            data_disk_gb: None,
            expires_at: born_expired,
            clone_mode: reaper_core::provider::CloneMode::Auto,
        },
        &Unwatched,
    ) {
        Ok(m) => m,
        Err(e) => {
            r.line(
                "canary",
                Health::Fail,
                &format!("could not create the canary (from {guest}'s template): {e}"),
            );
            return;
        }
    };
    say!(
        "      canary {machine} created, already expired; waiting up to {} \
         for the sweeper",
        duration::format(within)
    );

    let started = std::time::Instant::now();
    let deadline = started + within;
    loop {
        match provider.list() {
            Ok(l) if !l.iter().any(|m| m.machine == machine) => {
                r.line(
                    "canary",
                    Health::Ok,
                    &format!(
                        "the sweeper collected it after {}s -- the dead-man's \
                         switch is live",
                        started.elapsed().as_secs()
                    ),
                );
                return;
            }
            Ok(_) => {}
            Err(e) => {
                // A blink mid-wait is absorbed; the deadline bounds it.
                warn_line!("reaper: canary poll failed ({e}); retrying");
            }
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_secs(5));
    }

    let cleanup = match provider.destroy(&machine) {
        Ok(()) => "the canary has been destroyed by hand".to_string(),
        Err(reaper_core::ProviderError::NotFound(_)) => {
            // Collected between the last poll and now: late, but alive.
            r.line(
                "canary",
                Health::Warn,
                &format!(
                    "the sweeper took it only as the wait expired (~{}s) -- \
                     alive, but slower than sweep_within expects",
                    started.elapsed().as_secs()
                ),
            );
            return;
        }
        Err(e) => format!(
            "and destroying it failed too ({e}); it is expired, so \
                           a working sweeper would still collect it"
        ),
    };
    r.line(
        "canary",
        Health::Fail,
        &format!(
            "nothing collected an expired machine in {}: the sweeper is absent \
             or stopped; {cleanup}",
            duration::format(within)
        ),
    );
}

/// A command as configured: an explicit path must exist and be executable, a
/// bare name must be findable on PATH. Checked nowhere else, and a missing
/// rsync surfaces today only mid-verb with rsync's own error.
fn resolvable(cmd: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let executable = |p: &Path| {
        std::fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    };
    if cmd.contains('/') {
        let p = PathBuf::from(cmd);
        return executable(&p).then_some(p);
    }
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| Path::new(d).join(cmd))
        .find(|p| executable(p))
}

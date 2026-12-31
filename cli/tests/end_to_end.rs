//! The CLI, end to end, against a stand-in hypervisor.
//!
//! This runs the real binary as a subprocess -- argument parsing, configuration
//! discovery, manifest loading, the provider, the session store and the
//! heartbeat all included. It is as close to Phase 1's live acceptance criteria
//! as can be reached without a hypervisor, and it exists so that the live run,
//! when it happens, is confirming rather than discovering.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use reaper_providers::mock::StandIn;

const POOL: &str = "a/pool";

struct Harness {
    hypervisor: StandIn,
    dir: PathBuf,
}

impl Harness {
    fn new(label: &str) -> Harness {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "reaper-cli-{}-{}-{label}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let hypervisor = StandIn::start();
        let template = hypervisor.add_template(POOL);
        // The machine answers as soon as it is asked, so `up` does not spend
        // the test's life waiting.
        hypervisor.reports_address("192.0.2.42");

        write(&dir.join("token"), hypervisor.credential(), Some(0o600));
        write_executable(
            &dir.join("fake-ssh"),
            r#"#!/bin/sh
# Stands in for ssh. Records the invocation; captures an upload's stdin; fails
# on demand. It deliberately does not run the runner -- the runner has its own
# suite, and re-testing it through here would only make failures harder to read.
here=$(dirname "$0")
# A ONE-SHOT delay, consumed on use, so a test can make a single command outlive
# the renewal interval without slowing every other invocation in the suite.
if [ -f "${here}/slow" ]; then
    secs=$(cat "${here}/slow")
    rm -f "${here}/slow"
    sleep "${secs}"
fi
printf '%s
' "$*" >> "${here}/ssh.log"
for a in "$@"; do
    case "${a}" in
        *"cat > '/tmp/reaper-job.sh'"*)
            # Per session as well as to one file. One job per session means
            # several uploads in a single verb, and a single capture file holds
            # only whichever of them finished last -- which is how a test
            # asserting "the slow job ran its own command" passes while the
            # fast job runs the wrong one.
            sess=''
            for b in "$@"; do
                case "${b}" in
                    UserKnownHostsFile=*known-hosts-*) sess=${b##*known-hosts-} ;;
                esac
            done
            if [ -n "${sess}" ]; then
                tee "${here}/job.${sess}" > "${here}/job"
            else
                cat > "${here}/job"
            fi ;;
        *"cat > "*) cat > "${here}/uploaded" ;;
        # The one runner reply the CLI reads rather than ignores: where the
        # workspace is. Answered here so the CLI's own use of it is exercised.
        *workspace*)
            printf 'work=/a-pool/work/a-project\nout=/a-pool/work/a-project/out\n' ;;
        # The other reply the CLI reads rather than ignores: whether a snapshot
        # was actually taken. Deciding that is the runner's job and is tested
        # there; what is tested here is what the CLI does with the answer.
        # Which points exist. A file the test controls, so both the
        # never-run-yet case and the ordinary one can be modelled.
        *"runner.sh snapshots"*)
            sess=''
            for b in "$@"; do
                case "${b}" in
                    UserKnownHostsFile=*known-hosts-*) sess=${b##*known-hosts-} ;;
                esac
            done
            if [ -n "${sess}" ] && [ -f "${here}/snapshots.${sess}" ]; then
                cat "${here}/snapshots.${sess}"
            else
                cat "${here}/snapshots" 2>/dev/null || true
            fi ;;
        *"runner.sh snapshot"*)
            printf 'snapshot=tank/state@pristine\n' ;;
        *"runner.sh exec"*)
            # The overlap instrument, and only when a test asks for it.
            #
            # It records entry and exit around a deliberate pause, so a test
            # can tell "these two ran at the same time" from "these two ran one
            # after the other" by READING THE ORDER rather than by measuring a
            # clock. A wall-time assertion on a loaded machine is a test that
            # fails for reasons that have nothing to do with the claim.
            if [ -f "${here}/trace-exec" ]; then
                sess=''
                for b in "$@"; do
                    case "${b}" in
                        UserKnownHostsFile=*known-hosts-*) sess=${b##*known-hosts-} ;;
                    esac
                done
                printf 'ENTER %s\n' "${sess}" >> "${here}/exec.trace"
                sleep 1
                printf 'LEAVE %s\n' "${sess}" >> "${here}/exec.trace"
            fi ;;
    esac
done
# Refuses the first N invocations and then works, so a test can model a machine
# that is not reachable yet without making it permanently unreachable.
if [ -f "${here}/ssh.refuse-times" ]; then
    n=$(cat "${here}/ssh.refuse-times")
    if [ "${n}" -gt 0 ]; then
        printf '%s' "$((n - 1))" > "${here}/ssh.refuse-times"
        echo "stand-in ssh: no route to host" >&2
        exit 255
    fi
fi
# Fails only for commands matching the pattern it was given, so a test can
# break one step without breaking the ones before it.
if [ -f "$(dirname "$0")/ssh.fail" ]; then
    pattern=$(cat "$(dirname "$0")/ssh.fail")
    for a in "$@"; do
        case "${a}" in
            *"${pattern}"*)
                echo "stand-in ssh: refusing ${pattern}" >&2
                exit 7 ;;
        esac
    done
fi
exit 0
"#,
        );
        write_executable(
            &dir.join("fake-rsync"),
            r#"#!/bin/sh
# Stands in for rsync. Records the invocation and copies nothing: what the real
# flags do is proved against real rsync in reaper-core, and repeating it here
# would only test rsync twice.
printf '%s
' "$*" >> "$(dirname "$0")/rsync.log"
# AND IT ANSWERS LIKE THE PROGRAM WHEN ASKED LIKE THE PROGRAM. Only on
# --stats, so a reaper that stopped asking would get no figures here either
# and the sync line would fall back to saying it cannot tell -- which is what
# the arm about that line then catches. The block is rsync 3.5.1's own shape,
# measured on this box; the counts are quill's 1,136-file tree.
case "$*" in
  *--stats*)
    # An rsync too old to write a stats block, when a test asks for one.
    if [ -f "$(dirname "$0")/no-stats" ]; then exit 0; fi
    printf 'Number of files: 1,136 (reg: 1,100, dir: 36)\n'
    printf 'Number of created files: 0\n'
    printf 'Number of regular files transferred: 3\n'
    printf 'Total file size: 4,096,000 bytes\n'
    printf 'Total transferred file size: 2,048 bytes\n'
    ;;
esac
exit 0
"#,
        );
        write(
            &dir.join("config.toml"),
            &format!(
                "{provider}\n\
                 [session]\n\
                 default_ttl = \"2h\"\n\
                 heartbeat_interval = \"10m\"\n\
                 ready_grace = \"30m\"\n\
                 max_concurrent = 2\n\
                 ssh_command = \"{ssh}\"\n\
                 ssh_user = \"root\"\n\
                 rsync_command = \"{rsync}\"\n\
                 results_interval = \"1s\"\n\n\
                 [guests.\"a-guest\"]\n\
                 template = \"{template}\"\n",
                provider = hypervisor.site_config(&dir.join("token"), POOL),
                ssh = dir.join("fake-ssh").display(),
                rsync = dir.join("fake-rsync").display(),
            ),
            None,
        );
        write(
            &dir.join(".reaper.toml"),
            r#"
schema = 1
project = "a-project"
guests = ["a-guest"]
exec = "host"

[run]
cmd = "make check"
"#,
            None,
        );

        Harness { hypervisor, dir }
    }

    /// Like `run`, but standing somewhere that is not the project tree.
    fn run_from(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_reaper"))
            .args(args)
            .current_dir(cwd)
            .env("REAPER_CONFIG", self.dir.join("config.toml"))
            .env("REAPER_STATE", self.dir.join("sessions.json"))
            .output()
            .expect("run reaper")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_reaper"))
            .args(args)
            .current_dir(&self.dir)
            .env("REAPER_CONFIG", self.dir.join("config.toml"))
            .env("REAPER_STATE", self.dir.join("sessions.json"))
            .output()
            .expect("run reaper")
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "reaper {args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "reaper {args:?} should have failed");
        String::from_utf8_lossy(&out.stderr).to_string()
    }

    /// The session machines the stand-in holds, templates excluded.
    fn machines(&self) -> Vec<String> {
        self.hypervisor.session_machines()
    }

    fn log(&self, which: &str) -> String {
        std::fs::read_to_string(self.dir.join(which)).unwrap_or_default()
    }

    fn forget_logs(&self) {
        for f in ["ssh.log", "rsync.log"] {
            let _ = std::fs::remove_file(self.dir.join(f));
        }
    }

    /// The job script the CLI delivered, as the guest would have received it.
    fn job(&self) -> String {
        std::fs::read_to_string(self.dir.join("job")).expect("no job was delivered")
    }
}

/// Every harness takes its sessions down and takes its directory with it.
///
/// Not tidiness. `up` detaches a heartbeat into its own process group so it
/// survives the terminal that started it, which is exactly right in production
/// and means a test that leaves a session behind leaves a process behind too --
/// renewing an expiry against a stand-in that stopped listening, for as long as
/// the machine is up. They were found by looking, three deep, after an
/// afternoon of running this suite.
///
/// Drop rather than an explicit call at the end of each test, because the tests
/// that most need it are the ones that fail partway through.
impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.run(&["down", "--all"]);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write(path: &Path, body: &str, mode: Option<u32>) {
    std::fs::write(path, body).unwrap();
    if let Some(m) = mode {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(m)).unwrap();
    }
}

/// The line every stand-in carries, so that [`write_executable`] can prove a
/// file is executable without the script *doing* anything. The ssh stand-in
/// records every invocation it receives and several tests count those lines,
/// so a probe run that logged itself would be a test failing for a reason the
/// harness invented.
const EXEC_PROBE_GUARD: &str = "if [ -n \"${REAPER_EXEC_PROBE:-}\" ]; then exit 0; fi\n";

/// Write a stand-in, and do not return until it can actually be executed.
///
/// ETXTBSY. The kernel refuses to exec a file any process holds open for
/// writing, and in a threaded test binary that is routine: while this thread
/// has the file open, another thread's fork duplicates the descriptor into its
/// child, and the copy is closed only when that child's own exec *succeeds*.
/// For the width of that window a file this thread has already closed is still
/// open somewhere else.
///
/// The exposure is worse here than in reaper-core, because the child that
/// inherits the descriptor is a whole `reaper` process rather than something
/// that execs immediately. Same fix, and the only one available: retrying the
/// exec, since nothing on this side can close somebody else's descriptor.
fn write_executable(path: &Path, body: &str) {
    let (shebang, rest) = body.split_once('\n').expect("a stand-in needs a shebang");
    assert!(
        shebang.starts_with("#!"),
        "a stand-in needs a shebang: {shebang:?}"
    );
    write(
        path,
        &format!("{shebang}\n{EXEC_PROBE_GUARD}{rest}"),
        Some(0o755),
    );

    for _ in 0..400 {
        match Command::new(path).env("REAPER_EXEC_PROBE", "1").output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => return,
        }
    }
    panic!(
        "{} was still not executable after two seconds",
        path.display()
    );
}

#[test]
fn a_session_goes_up_gets_listed_renewed_and_comes_back_down() {
    // Phase 1's acceptance criteria, in the one form available without a
    // hypervisor.
    let h = Harness::new("lifecycle");

    let up = h.ok(&["up"]);
    assert!(
        up.contains("192.0.2.42"),
        "up should report the address: {up}"
    );
    let created = h.machines();
    assert_eq!(created.len(), 1, "exactly one machine: {created:?}");
    let id = created[0].clone();

    // Tagged with an expiry from the moment it existed.
    let tags = h.hypervisor.tags_of(&id);
    assert!(tags.contains("expires-"), "no expiry tag: {tags:?}");
    let first_expiry = expiry_in(&tags);

    let listed = h.ok(&["list"]);
    assert!(listed.contains("a-project"), "{listed}");
    assert!(listed.contains("192.0.2.42"), "{listed}");
    assert!(listed.contains("a-guest"), "{listed}");
    // Ready, so EXPIRES is the real TTL and carries no grace marker (issue #1).
    assert!(
        !listed.contains("(grace)"),
        "a ready session is not on its grace: {listed}"
    );

    // Renewing moves the tag forward, which is the whole dead-man's switch.
    std::thread::sleep(Duration::from_millis(1100));
    h.ok(&["renew"]);
    let renewed = expiry_in(&h.hypervisor.tags_of(&id));
    assert!(
        renewed > first_expiry,
        "renew must move the expiry: {first_expiry} -> {renewed}"
    );

    h.ok(&["down"]);
    assert!(h.machines().is_empty(), "down must destroy the machine");
    assert!(h.ok(&["list"]).contains("no sessions"));
}

fn expiry_in(tags: &str) -> u64 {
    tags.split([';', ','])
        .find_map(|t| t.trim().strip_prefix("expires-"))
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no expiry in {tags:?}"))
}

#[test]
fn a_second_up_reuses_the_live_session_rather_than_making_another() {
    let h = Harness::new("reuse");
    h.ok(&["up"]);
    let after_first = h.machines();

    let again = h.ok(&["up"]);
    assert!(again.contains("reusing"), "{again}");
    assert_eq!(
        h.machines(),
        after_first,
        "a second up must not create more"
    );

    h.ok(&["down"]);
}

#[test]
fn an_unregistered_guest_is_refused_before_anything_is_created() {
    // A typo should cost nothing, and certainly not a machine.
    let h = Harness::new("unregistered");
    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a-project"
guests = ["never-registered"]
exec = "host"

[run]
cmd = "make check"
"#,
        None,
    );

    let err = h.fails(&["up"]);
    assert!(err.contains("never-registered"), "{err}");
    assert!(
        err.contains("a-guest"),
        "should list what is registered: {err}"
    );
    assert!(h.machines().is_empty(), "nothing may have been created");
}

#[test]
fn the_concurrency_cap_is_enforced() {
    let h = Harness::new("cap");
    // The cap is two; three projects cannot all be up.
    for project in ["one", "two"] {
        write(
            &h.dir.join(".reaper.toml"),
            &format!("schema = 1\nproject = \"{project}\"\nguests = [\"a-guest\"]\nexec = \"host\"\n[run]\ncmd = \"make check\"\n"),
            None,
        );
        h.ok(&["up"]);
    }
    write(
        &h.dir.join(".reaper.toml"),
        "schema = 1\nproject = \"three\"\nguests = [\"a-guest\"]\nexec = \"host\"\n[run]\ncmd = \"make check\"\n",
        None,
    );

    let err = h.fails(&["up"]);
    assert!(err.contains("max_concurrent"), "{err}");
    assert_eq!(
        h.machines().len(),
        2,
        "the third must not have been created"
    );

    h.ok(&["down", "--all"]);
}

#[test]
fn down_keeps_a_session_it_could_not_destroy() {
    // Forgetting it would hide a machine that still exists. The expiry means
    // the sweeper collects it regardless, but the operator should see it.
    let h = Harness::new("down-fails");
    h.ok(&["up"]);
    h.hypervisor.stall_operations(true);

    let err = h.fails(&["down"]);
    assert!(err.contains("could not destroy"), "{err}");
    assert!(
        h.ok(&["list"]).contains("a-project"),
        "the session must remain visible"
    );

    // Retrying succeeds once operations complete again. Asserted on the
    // outcome rather than the wording: what matters is that the machine is
    // gone and the session is cleared, not which of the two paths got there.
    h.hypervisor.stall_operations(false);
    h.ok(&["down"]);
    assert!(h.machines().is_empty(), "the machine should be gone");
    assert!(h.ok(&["list"]).contains("no sessions"));
}

#[test]
fn down_forgets_a_session_whose_machine_something_else_already_collected() {
    // The sweeper exists precisely to destroy machines whose expiry passed.
    // When it has, `down` must still let the operator clear the session.
    let h = Harness::new("already-collected");
    h.ok(&["up"]);
    let id = h.machines()[0].clone();
    h.hypervisor.collect(&id);

    let out = h.ok(&["down"]);
    assert!(out.contains("already gone"), "{out}");
    assert!(h.ok(&["list"]).contains("no sessions"));
}

#[test]
fn a_missing_manifest_says_what_to_do_about_it() {
    let h = Harness::new("no-manifest");
    std::fs::remove_file(h.dir.join(".reaper.toml")).unwrap();
    let err = h.fails(&["up"]);
    assert!(err.contains("docs/tenants.md"), "{err}");
}

#[test]
fn a_session_gets_a_blank_disk_sized_by_the_site_default() {
    let h = Harness::new("disk-default");
    h.ok(&["up"]);
    let id = h.machines()[0].clone();

    let disks = h.hypervisor.attached_disks(&id);
    assert!(
        disks.values().any(|d| d.ends_with(":64")),
        "expected a 64 GiB disk, attached: {disks:?}"
    );
    h.ok(&["down"]);
}

#[test]
fn a_tenant_can_ask_for_a_bigger_pool_than_the_site_default() {
    // The size is the tenant's knowledge -- a project with a large build cache
    // needs more -- so the manifest wins over the site's default.
    let h = Harness::new("disk-override");
    write(
        &h.dir.join(".reaper.toml"),
        "schema = 1\nproject = \"a-project\"\nguests = [\"a-guest\"]\nexec = \"host\"\n\
         [run]\ncmd = \"make check\"\n[resources]\ndisk_gb = 200\n",
        None,
    );
    h.ok(&["up"]);
    let id = h.machines()[0].clone();

    let disks = h.hypervisor.attached_disks(&id);
    assert!(
        disks.values().any(|d| d.ends_with(":200")),
        "expected a 200 GiB disk, attached: {disks:?}"
    );
    h.ok(&["down"]);
}

// --- bringing a machine to readiness ---------------------------------------

impl Harness {
    fn ssh_log(&self) -> String {
        std::fs::read_to_string(self.dir.join("ssh.log")).unwrap_or_default()
    }
    fn uploaded(&self) -> String {
        std::fs::read_to_string(self.dir.join("uploaded")).unwrap_or_default()
    }
    /// Make the stand-in refuse only commands containing `pattern`.
    fn make_ssh_fail(&self, pattern: &str) {
        std::fs::write(self.dir.join("ssh.fail"), pattern).unwrap();
    }
}

#[test]
fn up_delivers_the_runner_and_builds_the_storage_before_declaring_ready() {
    let h = Harness::new("prepare");
    h.ok(&["up"]);

    // The runner is shipped, not installed into a template.
    let shipped = h.uploaded();
    assert!(
        shipped.contains("firstboot"),
        "runner not uploaded: {shipped:.80}"
    );
    assert_eq!(
        shipped,
        include_str!("../../runner/runner.sh"),
        "what was uploaded must be exactly the runner this build carries"
    );

    let log = h.ssh_log();
    assert!(log.contains("chmod 0755 '/tmp/reaper-runner.sh'"), "{log}");
    assert!(log.contains("/tmp/reaper-runner.sh firstboot"), "{log}");

    // The connection is unattended and the host is brand new.
    assert!(log.contains("BatchMode=yes"), "{log}");
    assert!(log.contains("StrictHostKeyChecking=accept-new"), "{log}");
    assert!(
        log.contains("known-hosts-a-project"),
        "the known-hosts file must be per-session: {log}"
    );

    h.ok(&["down"]);
}

#[test]
fn a_session_whose_storage_cannot_be_built_is_not_reported_as_ready() {
    // A machine with an address but no pool is not a session. Reporting it as
    // up would send someone to a machine that cannot hold their work.
    let h = Harness::new("prepare-fails");
    h.make_ssh_fail("firstboot");

    let err = h.fails(&["up"]);
    assert!(err.contains("firstboot"), "{err}");
    // The upload succeeded, so the failure really is the storage step and not
    // an earlier one wearing its name.
    assert!(
        !h.uploaded().is_empty(),
        "the runner should still have been delivered"
    );

    // The machine still exists and still carries its expiry, so nothing is
    // leaked -- and the session is recorded, so `down` can clear it.
    assert_eq!(h.machines().len(), 1);
    let listed = h.ok(&["list"]);
    assert!(listed.contains("a-project"));
    // Never ready, so what EXPIRES shows is the creation grace, and the row
    // says so where the number is (issue #1): a reader must not take it for
    // the profile's TTL.
    assert!(
        listed.contains("(grace)"),
        "a session on its grace must say so: {listed}"
    );

    std::fs::remove_file(h.dir.join("ssh.fail")).unwrap();
    h.ok(&["down"]);
}

// ---------------------------------------------------------------------------
// Phase 3: getting work in, and results back out
// ---------------------------------------------------------------------------

/// A manifest with both verbs, two caches, a sync exclusion and a cold profile.
/// The same shape as `FULL` with DIFFERENT excludes, so the sync line can be
/// required to name this tenant's and not another's. One manifest cannot tell
/// a reported list from a remembered one.
const OTHER_EXCLUDES: &str = r#"
schema = 1
project = "a-project"
guests = ["a-guest"]
exec = "container"

[build]
image = "docker.io/library/toolchain@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
cmd = "make build"

[run]
exec = "host"
cmd = "make check"

[sync]
exclude = ["/vendor/", "/node_modules/"]
"#;

const FULL: &str = r#"
schema = 1
project = "a-project"
guests = ["a-guest"]
exec = "container"

[build]
image = "docker.io/library/toolchain@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
cmd = "make build"
cache = ["deps", "build-dir"]

[build.env]
SHARED = "from-the-build"
ONLY_BUILD = "1"

[run]
exec = "host"
cmd = "make check"
images = ["docker.io/library/db@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"]

[sync]
exclude = ["/scratch/"]

[reset]
datasets = ["state"]

[profiles]

[profiles.nightly]
warm_cache = false
env = { SHARED = "from-the-profile" }
"#;

/// THE SYNC LINE SAYS WHAT IT MOVED, NOT MERELY THAT IT RAN.
///
/// It said the bare word "synced" after a tree of 39,047 files and after one
/// of 1,136 -- the same word, thirty-five times apart. An operator watching a
/// sync take twenty minutes could not tell a long scan of an unchanged tree
/// from a transfer that carried all of it, and rsync knew both figures the
/// whole time: reaper asked for the itemized output, counted the deletions out
/// of it, and threw the rest away.
///
/// Two counts because they answer different questions, which is quill's
/// correction and not a flourish: EXAMINED explains the clock, TRANSFERRED
/// explains the wire. The excludes are named because a file that did not move
/// because nobody asked for it is the other half of what the operator is
/// looking at.
/// THE EXCLUDES IN THE LINE ARE THIS TENANT'S, NOT A LITERAL.
///
/// fable's finding on PR 32: the arm beside this one asserts the line contains
/// `excluding /out/, /scratch/`, which is exactly what a mutant printing that
/// string would also produce. One manifest cannot tell a reported list from a
/// remembered one, so this drives a DIFFERENT tenant and requires its own
/// patterns -- and requires that the other tenant's are absent, because a line
/// printing both would pass a containment check while naming excludes that
/// have nothing to do with this sync.
#[test]
fn the_sync_line_names_this_tenants_excludes() {
    let h = Harness::new("syncexcl");
    write(&h.dir.join(".reaper.toml"), OTHER_EXCLUDES, None);
    h.ok(&["up"]);
    h.forget_logs();

    let out = h.ok(&["sync"]);
    assert!(
        out.contains("excluding /out/, /vendor/, /node_modules/"),
        "the patterns this manifest declared, in the order rsync got them: {out}"
    );
    assert!(
        !out.contains("/scratch/"),
        "and not another manifest's, which a hard-coded line would still carry: {out}"
    );
}

#[test]
fn the_sync_line_says_what_it_moved() {
    let h = Harness::new("syncline");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.forget_logs();

    let out = h.ok(&["sync"]);
    assert!(
        out.contains("3 of 1136 path(s) moved"),
        "both counts, in one line, from the figures rsync reported: {out}"
    );
    assert!(
        out.contains("2.0 KiB"),
        "and the logical bytes those files carried, in the units the rest of \
         reaper prints: {out}"
    );
    assert!(
        out.contains("excluding /out/, /scratch/"),
        "and what was never going to move, as the patterns rsync was \
         actually given: {out}"
    );
}

/// AN RSYNC THAT REPORTS NOTHING IS NOT A SYNC THAT MOVED NOTHING.
///
/// A build old enough to write no stats block has not said the tree was
/// unchanged -- it has said nothing, and "0 of 0 path(s) moved" is a sentence
/// an operator would act on. The quiet channel and the silent one look
/// identical from the outside, which is the whole defect this line was added
/// to fix; printing zeros for an absent figure would reintroduce it in a
/// friendlier font.
#[test]
fn a_sync_whose_counts_are_absent_says_so_rather_than_reporting_zero() {
    let h = Harness::new("syncnostats");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.forget_logs();
    // The stand-in stops answering with figures, as an older rsync does.
    write(&h.dir.join("no-stats"), "", None);

    let out = h.ok(&["sync"]);
    assert!(
        out.contains("no counts, so what moved is unknown"),
        "the absence has to be said in words: {out}"
    );
    assert!(
        !out.contains("0 of 0"),
        "and must never be dressed up as a measurement: {out}"
    );
    assert!(
        out.contains("excluding /out/, /scratch/"),
        "what was never going to move is still known: {out}"
    );
}

#[test]
fn a_sync_pushes_the_tree_and_brings_results_back() {
    let h = Harness::new("sync");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.forget_logs();

    let out = h.ok(&["sync"]);
    assert!(out.contains("synced"), "{out}");

    let rsync = h.log("rsync.log");
    let lines: Vec<&str> = rsync.lines().collect();
    assert_eq!(lines.len(), 2, "one push and one pull: {rsync}");

    // Forward. The destination is the path the *runner* reported, not one the
    // CLI worked out for itself -- pool layout is the runner's business.
    let push = lines[0];
    assert!(push.contains("--delete"), "{push}");
    assert!(push.contains("--exclude=/out/"), "{push}");
    assert!(
        push.contains("--exclude=/scratch/"),
        "the tenant's own: {push}"
    );
    assert!(
        push.contains("192.0.2.42:/a-pool/work/a-project/"),
        "the runner said where the workspace is: {push}"
    );

    // And back, with no --delete: the guest is not authoritative for what was
    // in the operator's results directory beforehand.
    let pull = lines[1];
    assert!(
        !pull.contains("--delete"),
        "the results channel must never delete: {pull}"
    );
    assert!(
        pull.contains("192.0.2.42:/a-pool/work/a-project/out/"),
        "{pull}"
    );

    h.ok(&["down"]);
}

#[test]
fn a_sync_from_a_linked_working_tree_ships_a_repository_not_a_pointer() {
    // reaper#3: a worktree's `.git` is a one-line pointer into the main
    // checkout. Shipped as a file it names a path the guest does not have,
    // and every git-dependent oracle there then runs on nothing.
    let h = Harness::new("sync-worktree");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    let main_git = h.dir.join("main-checkout/.git");
    std::fs::create_dir_all(main_git.join("objects")).unwrap();
    std::fs::create_dir_all(main_git.join("worktrees/here")).unwrap();
    write(
        &main_git.join("worktrees/here/HEAD"),
        "ref: refs/heads/topic\n",
        None,
    );
    write(&main_git.join("worktrees/here/commondir"), "../..\n", None);
    write(
        &h.dir.join(".git"),
        &format!("gitdir: {}\n", main_git.join("worktrees/here").display()),
        None,
    );
    h.ok(&["up"]);
    h.forget_logs();

    let out = h.ok(&["sync"]);
    assert!(out.contains("linked working tree"), "said so: {out}");
    assert!(out.contains("synced"), "{out}");

    let rsync = h.log("rsync.log");
    let lines: Vec<&str> = rsync.lines().collect();
    assert_eq!(lines.len(), 4, "three pushes and one pull: {rsync}");
    assert!(
        lines[0].contains("--exclude=/.git"),
        "the pointer stays home: {}",
        lines[0]
    );
    assert!(
        lines[0].contains("--exclude=/scratch/"),
        "the tenant's own still apply: {}",
        lines[0]
    );
    assert!(
        lines[1].contains("192.0.2.42:/a-pool/work/a-project/.git/"),
        "{}",
        lines[1]
    );
    assert!(lines[1].contains("--delete"), "{}", lines[1]);
    assert!(
        lines[2].contains("192.0.2.42:/a-pool/work/a-project/.git/"),
        "{}",
        lines[2]
    );
    assert!(
        !lines[2].contains("--delete"),
        "the overlay adds: {}",
        lines[2]
    );
    assert!(
        lines[3].contains("/a-pool/work/a-project/out/"),
        "and results back: {}",
        lines[3]
    );

    h.ok(&["down"]);
}

#[test]
fn a_worktree_whose_repository_is_gone_is_refused_before_anything_is_synced() {
    let h = Harness::new("sync-worktree-gone");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    write(
        &h.dir.join(".git"),
        "gitdir: /nowhere/at/all/.git/worktrees/x\n",
        None,
    );
    h.ok(&["up"]);
    h.forget_logs();

    let err = h.fails(&["sync"]);
    assert!(err.contains("moved or removed"), "{err}");
    assert!(err.contains("git worktree repair"), "names the cure: {err}");
    // Two oracles: the refusal, and that nothing went. A sync that shipped
    // the pointer and then complained would have cost the battery anyway.
    assert_eq!(h.log("rsync.log").trim(), "", "nothing may be synced");

    h.ok(&["down"]);
}

#[test]
fn a_build_runs_in_the_declared_image_with_its_caches() {
    let h = Harness::new("build");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.forget_logs();

    h.ok(&["build"]);

    let ssh = h.log("ssh.log");
    assert!(
        ssh.contains("exec --project a-project --job /tmp/reaper-job.sh"),
        "{ssh}"
    );
    assert!(
        ssh.contains("--image docker.io/library/toolchain@sha256:aaaa"),
        "{ssh}"
    );
    assert!(ssh.contains("--cache deps"), "{ssh}");
    assert!(ssh.contains("--cache build-dir"), "{ssh}");

    // The command reached the guest as a delivered file, not as an argument.
    let job = h.job();
    assert!(job.contains("make build"), "{job}");
    assert!(job.contains("ONLY_BUILD='1'"), "{job}");
    assert!(
        !ssh.contains("make build"),
        "a tenant's command must never appear in an argument list: {ssh}"
    );

    h.ok(&["down"]);
}

#[test]
fn a_run_may_execute_on_the_host_of_a_container_guest() {
    let h = Harness::new("run-host");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.forget_logs();

    h.ok(&["run"]);

    let ssh = h.log("ssh.log");
    assert!(ssh.contains("exec --project a-project"), "{ssh}");
    // The guest defaults to container execution and this verb overrode it. The
    // absence of an image is the whole assertion.
    assert!(
        !ssh.contains("--image"),
        "a host-execution run must not be given an image: {ssh}"
    );
    assert!(h.job().contains("make check"));

    h.ok(&["down"]);
}

#[test]
fn a_cold_profile_mounts_no_cache_and_wins_on_environment() {
    let h = Harness::new("cold");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.forget_logs();

    let out = h.ok(&["build", "--profile", "nightly"]);
    assert!(out.contains("cold"), "the operator should be told: {out}");

    let ssh = h.log("ssh.log");
    // The caches are still named -- the runner is what makes them empty. A
    // tenant's command that refers to a cache path is the documented way to
    // use one, and dropping the names broke exactly that.
    assert!(ssh.contains("--cache deps"), "{ssh}");
    assert!(
        ssh.contains("--cold"),
        "the runner has to be told this is determinism mode: {ssh}"
    );

    // A profile changes how a session is run, so it wins where both name the
    // same variable -- otherwise the nightly profile could not change anything.
    let job = h.job();
    assert!(job.contains("SHARED='from-the-profile'"), "{job}");
    assert!(!job.contains("from-the-build"), "{job}");

    h.ok(&["down"]);
}

#[test]
fn an_unknown_profile_is_refused_by_name() {
    let h = Harness::new("bad-profile");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);

    let err = h.fails(&["build", "--profile", "does-not-exist"]);
    assert!(err.contains("does-not-exist"), "{err}");
    assert!(err.contains("nightly"), "should say what does exist: {err}");

    h.ok(&["down"]);
}

#[test]
fn a_project_with_no_build_is_told_so_rather_than_failing_in_the_guest() {
    let h = Harness::new("no-build");
    h.ok(&["up"]);

    let err = h.fails(&["build"]);
    assert!(err.contains("no build"), "{err}");

    h.ok(&["down"]);
}

#[test]
fn every_declared_image_is_fetched_when_a_session_first_comes_up() {
    let h = Harness::new("prepull");
    write(&h.dir.join(".reaper.toml"), FULL, None);

    h.ok(&["up"]);
    let ssh = h.log("ssh.log");
    // The toolchain as well as the tenant's own stack: both were declared, both
    // are needed, and a digest already in the store costs nothing to ask for.
    assert!(
        ssh.contains("pull docker.io/library/db@sha256:bbbb"),
        "{ssh}"
    );
    assert!(
        ssh.contains("docker.io/library/toolchain@sha256:aaaa"),
        "{ssh}"
    );

    h.ok(&["down"]);
}

#[test]
fn a_session_that_cannot_pre_fetch_is_still_a_usable_session() {
    // A registry outage must cost a slow first build, never a machine that
    // took nine minutes to clone.
    let h = Harness::new("prefetch-refused");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    // Narrow on purpose: the stand-in fails any invocation whose arguments
    // contain this, and every invocation carries the session directory in a
    // path, so a loose pattern breaks steps it was never meant to touch.
    write(&h.dir.join("ssh.fail"), "reaper-runner.sh pull", None);

    let out = h.ok(&["up"]);
    assert!(
        out.contains("192.0.2.42"),
        "the session must still come up: {out}"
    );
    assert_eq!(h.machines().len(), 1);

    let _ = std::fs::remove_file(h.dir.join("ssh.fail"));
    h.ok(&["down"]);
}

#[test]
fn results_are_collected_before_a_machine_is_destroyed() {
    let h = Harness::new("down-collects");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.forget_logs();

    let out = h.ok(&["down"]);
    assert!(out.contains("results collected"), "{out}");

    let rsync = h.log("rsync.log");
    assert_eq!(rsync.lines().count(), 1, "one last pull: {rsync}");
    assert!(
        !rsync.contains("--delete"),
        "and still not a mirror: {rsync}"
    );
    assert!(h.machines().is_empty());
}

#[test]
fn a_session_that_was_never_synced_is_not_asked_for_results() {
    // The workspace was never made, so a pull would fail on a directory that
    // never existed -- and read as though results had been lost.
    let h = Harness::new("down-never-synced");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.forget_logs();

    h.ok(&["down"]);
    assert_eq!(
        h.log("rsync.log"),
        "",
        "nothing to collect, so nothing tried"
    );
    assert!(h.machines().is_empty());
}

#[test]
fn a_failed_command_still_gets_its_results_out() {
    // The interesting failures are the ones that end with somebody giving up
    // and running `down`, so the trace has to leave before the failure is
    // reported rather than after.
    let h = Harness::new("failure-collects");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.forget_logs();
    write(&h.dir.join("ssh.fail"), "exec --project", None);

    h.fails(&["build"]);

    let rsync = h.log("rsync.log");
    assert!(
        rsync.contains("/a-pool/work/a-project/out/"),
        "a failing build must still hand its results over: {rsync}"
    );

    let _ = std::fs::remove_file(h.dir.join("ssh.fail"));
    h.ok(&["down"]);
}

/// Having an address and being reachable at it are different claims.
///
/// A dual-stacked guest autoconfigures IPv6 in a second or two and takes
/// several more to get a DHCP lease, so the first address it reports is often
/// one nothing here can route to. Accepting it made every later step fail with
/// `No route to host` against a machine that was working perfectly -- which is
/// exactly what happened on the cluster, and what this reproduces.
#[test]
fn up_waits_for_a_machine_that_answers_not_merely_one_with_an_address() {
    let h = Harness::new("unreachable-at-first");
    // Three refusals, then the machine starts answering.
    write(&h.dir.join("ssh.refuse-times"), "3", None);

    let out = h.ok(&["up"]);
    assert!(
        out.contains("192.0.2.42"),
        "it should get there in the end: {out}"
    );
    assert!(
        out.contains("waiting"),
        "and should say what it is waiting on rather than sitting silent: {out}"
    );
    assert_eq!(
        h.machines().len(),
        1,
        "and must not create a second machine"
    );

    // The refusals were consumed rather than ignored.
    let left = std::fs::read_to_string(h.dir.join("ssh.refuse-times")).unwrap();
    assert_eq!(left.trim(), "0");

    h.ok(&["down"]);
}

/// And a machine that never answers is reported, not destroyed -- and `up`
/// says so with its STATUS as well as its words.
///
/// This arm used to exit 0. plumb reported the cost from the field: seven
/// agents ran `reaper up` against a loaded node, the guests never came ready,
/// and the command reported success, so anything shaped like
/// `reaper up && reaper test` ran its suite against a session with no address.
/// The machine being kept and tagged is a separate decision and is unchanged
/// below; what this test now also pins is that the exit status is a failure,
/// because that is the part a script reads.
#[test]
fn a_machine_that_never_answers_is_left_tagged_rather_than_torn_down() {
    let h = Harness::new("never-answers");
    // More refusals than the grace period allows attempts.
    write(&h.dir.join("ssh.refuse-times"), "100000", None);
    write(
        &h.dir.join("config.toml"),
        &std::fs::read_to_string(h.dir.join("config.toml"))
            .unwrap()
            .replace("ready_grace = \"30m\"", "ready_grace = \"4s\""),
        None,
    );

    let err = h.fails(&["up"]);
    assert!(
        err.contains("never answered"),
        "the status must fail and the reason must say why: {err}"
    );
    assert!(
        err.contains("reaper down"),
        "and name the way out, since the machine is deliberately kept: {err}"
    );
    // Nothing is leaked: it exists, it carries an expiry, and `down` can find
    // it. Destroying it here would throw away the one machine somebody might
    // want to look at.
    assert_eq!(h.machines().len(), 1);
    let tags = h.hypervisor.tags_of(&h.machines()[0]);
    assert!(
        tags.contains("expires-"),
        "must still be collectable: {tags:?}"
    );

    let _ = std::fs::remove_file(h.dir.join("ssh.refuse-times"));
    h.ok(&["down"]);
    assert!(h.machines().is_empty());
}

/// `--manifest` has to mean the same thing to every verb.
///
/// It used to decide *what* to run while the current directory decided *which
/// session to run it on*, so `reaper sync --manifest other.toml` looked up
/// sessions for whichever project happened to be in `.reaper.toml` and failed
/// saying there were none -- naming a project it had not been asked about.
/// Found live, driving a second guest from a scratch manifest.
#[test]
fn a_manifest_elsewhere_decides_the_project_too() {
    let h = Harness::new("manifest-elsewhere");

    // The directory's own manifest names one project; the one we pass names
    // another. Only the second has a session.
    write(&h.dir.join(".reaper.toml"), FULL, None);
    write(
        &h.dir.join("other.toml"),
        r#"
schema = 1
project = "elsewhere"
guests = ["a-guest"]
exec = "host"

[run]
cmd = "make check"
"#,
        None,
    );

    h.ok(&["up", "--manifest", "other.toml"]);
    assert_eq!(h.machines().len(), 1);

    // Both must find the session the passed manifest describes, rather than
    // looking for one belonging to the directory's project.
    let synced = h.ok(&["sync", "--manifest", "other.toml"]);
    assert!(synced.contains("elsewhere"), "{synced}");
    let ran = h.ok(&["run", "--manifest", "other.toml"]);
    assert!(ran.contains("elsewhere"), "{ran}");

    // And the directory's own project still has no session, which is the
    // thing that made the old behaviour look plausible.
    let err = h.fails(&["sync"]);
    assert!(err.contains("a-project"), "{err}");

    // down and renew take it too. They did not, so `reaper down --manifest x`
    // was rejected outright -- and in a script that reads as a session that
    // was taken down when it was not.
    h.ok(&["renew", "--manifest", "other.toml"]);
    h.ok(&["down", "--manifest", "other.toml"]);
    assert!(
        h.machines().is_empty(),
        "down must have acted on the right project"
    );
}

// ---------------------------------------------------------------------------
// Phase 4: rolling state back
// ---------------------------------------------------------------------------

#[test]
fn a_run_takes_the_pristine_snapshot_and_says_what_it_captured() {
    let h = Harness::new("pristine");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.forget_logs();

    let out = h.ok(&["run"]);

    // --if-absent, because whether a snapshot already exists is the runner's
    // decision and not one to duplicate here.
    let ssh = h.log("ssh.log");
    assert!(
        ssh.contains("snapshot --dataset state --name pristine --if-absent"),
        "{ssh}"
    );

    // And when the runner reports it took one, say what it captured --
    // "pristine" reads like the state before anything happened, and this is
    // the state after a whole run.
    assert!(out.contains("after this run"), "{out}");

    h.ok(&["down"]);
}

#[test]
fn a_failed_run_takes_no_snapshot() {
    // Pristine has to be a point the tenant's own stack reached successfully.
    // Snapshotting a failed run would make every later reset return to a
    // broken state, which is far worse than having no pristine at all.
    let h = Harness::new("pristine-not-after-failure");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.forget_logs();
    write(&h.dir.join("ssh.fail"), "exec --project", None);

    h.fails(&["run"]);
    assert!(
        !h.log("ssh.log").contains("snapshot"),
        "no snapshot may be taken after a failed run: {}",
        h.log("ssh.log")
    );

    let _ = std::fs::remove_file(h.dir.join("ssh.fail"));
    h.ok(&["down"]);
}

#[test]
fn reset_rolls_back_every_declared_dataset() {
    let h = Harness::new("reset");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.forget_logs();

    let out = h.ok(&["reset"]);
    let ssh = h.log("ssh.log");
    assert!(
        ssh.contains("rollback --dataset state --name 'pristine'"),
        "{ssh}"
    );
    assert!(out.contains("rolled back to pristine"), "{out}");

    // And to a named point when asked.
    h.forget_logs();
    h.ok(&["reset", "--to", "before-the-bad-step"]);
    assert!(
        h.log("ssh.log").contains("--name 'before-the-bad-step'"),
        "{}",
        h.log("ssh.log")
    );

    h.ok(&["down"]);
}

#[test]
fn snapshot_names_a_point() {
    let h = Harness::new("snapshot");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    h.ok(&["up"]);
    h.forget_logs();

    h.ok(&["snapshot", "mid"]);
    let ssh = h.log("ssh.log");
    assert!(
        ssh.contains("snapshot --dataset state --name 'mid'"),
        "{ssh}"
    );
    // Not --if-absent: an explicit name is a deliberate act, and silently
    // keeping an older point of the same name would be the wrong answer.
    assert!(!ssh.contains("--if-absent"), "{ssh}");

    h.ok(&["down"]);
}

#[test]
fn a_project_with_no_reset_datasets_is_told_so() {
    // The minimal manifest declares none. Reset would otherwise be a no-op
    // that looked like it had done something.
    let h = Harness::new("no-reset");
    h.ok(&["up"]);

    let err = h.fails(&["reset"]);
    assert!(err.contains("nothing to roll back"), "{err}");
    let err = h.fails(&["snapshot", "mid"]);
    assert!(err.contains("no state"), "{err}");

    h.ok(&["down"]);
}

#[test]
fn the_reset_trigger_is_started_with_a_session_that_wants_one() {
    let h = Harness::new("trigger");
    write(&h.dir.join(".reaper.toml"), FULL, None);

    h.ok(&["up"]);
    assert!(
        h.log("ssh.log")
            .contains("control --project a-project start"),
        "{}",
        h.log("ssh.log")
    );

    h.ok(&["down"]);
}

#[test]
fn a_session_that_cannot_roll_anything_back_starts_no_trigger() {
    // The minimal manifest declares no reset datasets, so there is nothing for
    // a trigger to do and no reason to leave a process running in the guest.
    let h = Harness::new("no-trigger");
    h.ok(&["up"]);
    assert!(
        !h.log("ssh.log").contains("control --project"),
        "{}",
        h.log("ssh.log")
    );
    h.ok(&["down"]);
}

// ---------------------------------------------------------------------------
// Phase 5: the loop as one verb
// ---------------------------------------------------------------------------

/// The order is the substance of this verb, so the order is what is asserted.
fn step_order(log: &str) -> Vec<&'static str> {
    let mut seen = Vec::new();
    for line in log.lines() {
        // rsync and ssh share one log here only in spirit; each step is
        // recognisable by the command it runs.
        if line.contains("--delete") && !seen.contains(&"sync") {
            seen.push("sync");
        }
        if line.contains("--image") && line.contains("exec --project") && !seen.contains(&"build") {
            seen.push("build");
        }
        if line.contains("rollback --dataset") && !seen.contains(&"reset") {
            seen.push("reset");
        }
        if line.contains("exec --project") && !line.contains("--image") && !seen.contains(&"run") {
            seen.push("run");
        }
    }
    seen
}

#[test]
fn test_runs_the_four_steps_in_order() {
    let h = Harness::new("loop-order");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    // A session that has already had a successful run, so there is a pristine
    // and the reset step has somewhere to go.
    write(&h.dir.join("snapshots"), "pristine\n", None);
    h.ok(&["up"]);
    h.forget_logs();

    h.ok(&["test"]);

    // One combined view: rsync's log carries the sync, ssh's the rest.
    let combined = format!("{}\n{}", h.log("rsync.log"), h.log("ssh.log"));
    let order = step_order(&combined);
    assert_eq!(
        order,
        vec!["sync", "build", "reset", "run"],
        "steps ran in the wrong order:\n{combined}"
    );

    h.ok(&["down"]);
}

#[test]
fn the_first_test_on_a_session_does_not_reset() {
    // There is no pristine yet, so a reset would fail for a reason that has
    // nothing to do with the project. `run` takes the snapshot at the end of
    // this pass, and every later `test` gets all four steps.
    let h = Harness::new("loop-first");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    write(&h.dir.join("snapshots"), "", None);
    h.ok(&["up"]);
    h.forget_logs();

    let out = h.ok(&["test"]);
    assert!(out.contains("nothing to reset to yet"), "{out}");
    assert!(
        !h.log("ssh.log").contains("rollback --dataset"),
        "no rollback may be attempted: {}",
        h.log("ssh.log")
    );
    // But the run still happened, and still took the snapshot.
    assert!(
        h.log("ssh.log").contains("snapshot --dataset state"),
        "{}",
        h.log("ssh.log")
    );

    h.ok(&["down"]);
}

#[test]
fn test_skips_the_steps_a_project_does_not_have() {
    // The minimal manifest has no build and no reset datasets. Both are
    // ordinary, so both are skips rather than failures.
    let h = Harness::new("loop-minimal");
    h.ok(&["up"]);
    h.forget_logs();

    let out = h.ok(&["test"]);
    assert!(out.contains("no build declared"), "{out}");
    assert!(out.contains("no reset datasets declared"), "{out}");
    assert!(
        !h.log("ssh.log").contains("--image"),
        "nothing may be built: {}",
        h.log("ssh.log")
    );
    // And the run still ran, which is the whole point of the verb.
    assert!(
        h.log("ssh.log").contains("exec --project"),
        "{}",
        h.log("ssh.log")
    );

    h.ok(&["down"]);
}

#[test]
fn a_failing_step_stops_the_ones_after_it() {
    let h = Harness::new("loop-stops");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    write(&h.dir.join("snapshots"), "pristine\n", None);
    h.ok(&["up"]);
    h.forget_logs();
    // Break the build. Nothing after it should be attempted.
    write(
        &h.dir.join("ssh.fail"),
        "--image docker.io/library/toolchain",
        None,
    );

    h.fails(&["test"]);
    let ssh = h.log("ssh.log");
    assert!(
        !ssh.contains("rollback --dataset"),
        "a failed build must not be followed by a reset: {ssh}"
    );

    let _ = std::fs::remove_file(h.dir.join("ssh.fail"));
    h.ok(&["down"]);
}

#[test]
fn the_cap_counts_the_cluster_and_not_just_this_workstation() {
    // The resources a cap protects -- identifiers and storage -- belong to the
    // cluster. Counting only the local session file meant two people each got
    // the whole allowance, which is not a cap.
    let h = Harness::new("cap-shared");

    // Somebody else already has two up. The cap here is two.
    h.hypervisor.add_foreign_session(POOL);
    h.hypervisor.add_foreign_session(POOL);

    let err = h.fails(&["up"]);
    assert!(err.contains("already up on this provider"), "{err}");
    assert!(
        err.contains("not yours"),
        "it should say whose they are, or the message is baffling: {err}"
    );
    assert!(
        h.machines().len() == 2,
        "nothing of ours may have been created: {:?}",
        h.machines()
    );
}

#[test]
fn test_can_reset_to_a_named_point() {
    let h = Harness::new("loop-named");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    write(&h.dir.join("snapshots"), "pristine\nafter-stack-up\n", None);
    h.ok(&["up"]);
    h.forget_logs();

    let out = h.ok(&["test", "--to", "after-stack-up"]);
    assert!(out.contains("reset to after-stack-up"), "{out}");
    assert!(
        h.log("ssh.log")
            .contains("rollback --dataset state --name 'after-stack-up'"),
        "{}",
        h.log("ssh.log")
    );

    h.ok(&["down"]);
}

#[test]
fn a_named_point_that_does_not_exist_is_an_error_not_a_skip() {
    // Absent pristine is "this session has not run yet" and is skipped. A name
    // the tenant typed and that is not there is very likely a typo, and
    // skipping it would run the command against whatever state was lying about.
    let h = Harness::new("loop-named-missing");
    write(&h.dir.join(".reaper.toml"), FULL, None);
    write(&h.dir.join("snapshots"), "pristine\n", None);
    h.ok(&["up"]);
    h.forget_logs();

    let err = h.fails(&["test", "--to", "no-such-point"]);
    assert!(err.contains("no-such-point"), "{err}");
    assert!(
        err.contains("REAPER_CONTROL/snapshot"),
        "should name both ways to make one: {err}"
    );
    // The build legitimately ran -- it comes before the reset step. What must
    // not have happened is the *run*, which is the one that would have gone
    // against whatever state was lying about.
    let combined = format!("{}\n{}", h.log("rsync.log"), h.log("ssh.log"));
    assert!(
        !step_order(&combined).contains(&"run"),
        "nothing may run against unreset state: {combined}"
    );

    h.ok(&["down"]);
}

// ---------------------------------------------------------------------------
// Hardening: defects found by adversarial review. Every test here was watched
// failing against the code as first written.
// ---------------------------------------------------------------------------

impl Harness {
    /// Register a second guest at the site and hand back nothing: the point
    /// is that the config and the hypervisor both know it.
    /// Room for this many sessions on the provider.
    ///
    /// A manifest that shards is a manifest that wants several machines, and
    /// the harness default of two is deliberately tight so that the cap is
    /// exercised -- so a test about jobs has to say how much room it means.
    fn set_cap(&self, n: usize) {
        let cfg = std::fs::read_to_string(self.dir.join("config.toml")).unwrap();
        let replaced = cfg
            .lines()
            .map(|l| {
                if l.trim_start().starts_with("max_concurrent") {
                    format!("max_concurrent = {n}")
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            replaced.contains(&format!("max_concurrent = {n}")),
            "the harness config has no max_concurrent to replace"
        );
        std::fs::write(self.dir.join("config.toml"), replaced + "\n").unwrap();
    }

    fn add_guest(&self, name: &str) {
        let template = self.hypervisor.add_template(POOL);
        let mut cfg = std::fs::read_to_string(self.dir.join("config.toml")).unwrap();
        cfg.push_str(&format!(
            "\n[guests.\"{name}\"]\ntemplate = \"{template}\"\n"
        ));
        std::fs::write(self.dir.join("config.toml"), cfg).unwrap();
    }
}

const TWO_GUESTS: &str = r#"
schema = 1
project = "a-project"
guests = ["a-guest", "b-guest"]
exec = "host"

[run]
cmd = "make check"
"#;

#[test]
fn selecting_one_guest_of_two_names_the_session_the_same_way() {
    // `up --guest a` in a two-guest manifest used to name its session
    // "a-project" -- the single-guest spelling -- so a later plain `up` could
    // not see it and brought up a second machine for the same guest.
    let h = Harness::new("guestname");
    h.add_guest("b-guest");
    write(&h.dir.join(".reaper.toml"), TWO_GUESTS, None);

    let out = h.ok(&["up", "--guest", "a-guest"]);
    assert!(
        out.contains("a-project-a-guest: creating"),
        "the name must carry the guest suffix whenever the manifest has more \
         than one, whatever subset this invocation chose: {out}"
    );

    let out = h.ok(&["up"]);
    assert!(out.contains("a-project-a-guest: already up"), "{out}");
    assert!(out.contains("a-project-b-guest: creating"), "{out}");
    assert_eq!(
        h.machines().len(),
        2,
        "two guests means two machines; three means the spellings disagreed"
    );
}

#[test]
fn a_guest_without_a_build_is_skipped_not_fatal() {
    // Build is per-guest. A manifest mixing a compiled guest with an
    // interpreted one used to abort the whole `test` at the second session.
    let h = Harness::new("mixedbuild");
    h.add_guest("b-guest");
    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a-project"
guests = [{ name = "a-guest", build = { cmd = "make prep" } }, "b-guest"]
exec = "host"

[run]
cmd = "make check"
"#,
        None,
    );

    h.ok(&["up"]);
    let out = h.ok(&["test"]);
    assert!(out.contains("b-guest declares no build; skipping"), "{out}");
    assert!(
        out.contains("a-project-b-guest: run on b-guest"),
        "the skip must not cost the guest its run: {out}"
    );
    assert!(
        out.contains("a-project-a-guest: build on a-guest"),
        "and the guest that declares one still builds: {out}"
    );
}

#[test]
fn a_session_without_the_point_skips_only_itself() {
    // reset-before-run returned from inside the per-session loop, so one
    // fresh session cancelled the rollback its older sibling was owed, and
    // the older session ran on dirty state with nothing saying so.
    let h = Harness::new("resetpair");
    h.add_guest("b-guest");
    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a-project"
guests = ["a-guest", "b-guest"]
exec = "host"

[run]
cmd = "make check"

[reset]
datasets = ["state"]
"#,
        None,
    );

    h.ok(&["up"]);
    // The b session has run before and holds a pristine; the a session --
    // which sorts first, which is what made the early return quiet -- has
    // nothing yet.
    write(
        &h.dir.join("snapshots.a-project-b-guest"),
        "pristine\n",
        None,
    );

    let out = h.ok(&["test"]);
    assert!(
        out.contains("a-project-a-guest: nothing to reset to yet"),
        "{out}"
    );
    assert!(
        out.contains("a-project-b-guest: reset to pristine"),
        "{out}"
    );
    let rolled: Vec<&str> = h
        .log("ssh.log")
        .lines()
        .filter(|l| l.contains("rollback --dataset state"))
        .map(|l| {
            if l.contains("known-hosts-a-project-b-guest") {
                "b"
            } else {
                "a"
            }
        })
        .collect::<Vec<_>>()
        .into_iter()
        .collect();
    assert_eq!(
        rolled,
        vec!["b"],
        "exactly the session that has the point rolls back"
    );
}

#[test]
fn a_snapshot_name_reaches_the_guest_as_data_not_shell() {
    // The name is the one free-text argument the snapshot verbs send, and the
    // runner's own validation happens only after the remote shell has parsed
    // the command line. Unquoted, `a;boom` runs boom.
    let h = Harness::new("snapquote");
    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a-project"
guests = ["a-guest"]
exec = "host"

[run]
cmd = "make check"

[reset]
datasets = ["state"]
"#,
        None,
    );
    h.ok(&["up"]);
    h.ok(&["snapshot", "a;boom"]);
    assert!(
        h.log("ssh.log").contains("--name 'a;boom'"),
        "the whole name must arrive as one quoted word: {}",
        h.log("ssh.log")
    );
}

#[test]
fn down_refuses_a_session_and_all_together() {
    // `down staging --all` silently ignored "staging" and destroyed every
    // session of every project. Contradictory instructions are an error.
    let h = Harness::new("downall");
    let err = h.fails(&["down", "a-project", "--all"]);
    assert!(err.contains("--all"), "{err}");
}

#[test]
fn an_explicit_session_of_another_project_is_refused() {
    // `reaper sync <other-projects-session>` used to push this tree into that
    // project's machine -- with --delete -- and stamp its synced_at. A verb
    // acting for a project stays inside it; a one-character typo costs a
    // sentence, not a poisoned workspace.
    let h = Harness::new("crossproj");
    h.ok(&["up"]);
    write(
        &h.dir.join("other.toml"),
        r#"
schema = 1
project = "b-project"
guests = ["a-guest"]
exec = "host"

[run]
cmd = "make check"
"#,
        None,
    );
    let err = h.fails(&["sync", "a-project", "--manifest", "other.toml"]);
    assert!(err.contains("belongs to"), "{err}");
    assert!(
        !h.log("rsync.log").contains("--delete"),
        "nothing may have been pushed: {}",
        h.log("rsync.log")
    );
}

#[test]
fn reusing_a_session_that_never_became_ready_is_refused() {
    // The reuse branch used to print "already up on no address yet -- reusing
    // it" and exit 0, handing the operator a session no verb can use.
    let h = Harness::new("unready");
    write(
        &h.dir.join("sessions.json"),
        r#"{
  "version": 1,
  "sessions": {
    "a-project": {
      "name": "a-project",
      "project": "a-project",
      "guest": "a-guest",
      "template": "opaque",
      "machine": "an-opaque-handle",
      "address": null,
      "created_at": 1700000000,
      "ready_at": null,
      "expires_at": 1700003600,
      "ttl": 7200,
      "heartbeat_pid": null,
      "synced_at": null
    }
  }
}"#,
        None,
    );
    let err = h.fails(&["up"]);
    assert!(err.contains("never became ready"), "{err}");
    assert!(err.contains("reaper down"), "say what clears it: {err}");
}

#[test]
fn down_with_a_manifest_collects_results_from_anywhere() {
    // --manifest selected the sessions but the results tree was still read
    // from the current directory, so `down --manifest X` from elsewhere
    // destroyed the machine after printing that results had nowhere to land.
    let h = Harness::new("downmanifest");
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.forget_logs();

    let elsewhere = h.dir.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let manifest = h.dir.join(".reaper.toml");
    let out = h.run_from(
        &elsewhere,
        &["down", "--manifest", manifest.to_str().unwrap()],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains("results collected"),
        "the manifest names the tree, wherever the invocation stands: {stdout}"
    );
    assert!(
        !h.log("rsync.log").is_empty(),
        "the final pull must actually have run"
    );
}

// ---------------------------------------------------------------------------
// Fresh battery: paths the adversarial review found no test exercising.
// ---------------------------------------------------------------------------

#[test]
fn a_profile_ttl_reaches_the_machine() {
    let h = Harness::new("profilettl");
    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a-project"
guests = ["a-guest"]
exec = "host"

[run]
cmd = "make check"

[profiles]

[profiles.quick]
ttl = "1h"
"#,
        None,
    );
    let out = h.ok(&["up", "--profile", "quick"]);
    assert!(
        out.contains("expires in 1h"),
        "the profile's TTL, not the site default: {out}"
    );
}

#[test]
fn renew_with_an_explicit_ttl_uses_it() {
    let h = Harness::new("renewttl");
    h.ok(&["up"]);
    let out = h.ok(&["renew", "--ttl", "30m"]);
    assert!(out.contains("expires in 30m"), "{out}");
}

impl Harness {
    /// The `expires_at` this box's record carries, read from the store rather
    /// than from `list`'s rendering -- the question is what was WRITTEN.
    fn expires_at(&self, session: &str) -> u64 {
        let raw = std::fs::read_to_string(self.dir.join("sessions.json")).expect("store");
        // Deliberately crude: the suite has no json dependency, and the field
        // is unambiguous in a file this shape.
        let key = format!("\"{session}\"");
        let at = raw
            .find(&key)
            .unwrap_or_else(|| panic!("no record {session} in:\n{raw}"));
        let tail = &raw[at..];
        let f = tail.find("\"expires_at\"").expect("expires_at");
        let rest = &tail[f + "\"expires_at\"".len()..];
        let digits: String = rest
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse().expect("an epoch")
    }
}

#[test]
fn work_in_progress_renews_the_session_and_idleness_does_not() {
    // The whole of the change, in one pair. Renewal belongs to work: it moves
    // the expiry while a command runs and does not exist between commands.
    // The daemon this replaces renewed regardless of whether anybody still
    // wanted the machine, which is how a session reached 797 hours.
    let h = Harness::new("renewduringwork");
    h.amend_config("heartbeat_interval", "1s");
    h.ok(&["up"]);

    // IDLE FIRST, so the pair is a comparison and not an assertion about one
    // number: a command that touches no guest must not move the expiry.
    let before_idle = h.expires_at("a-project");
    h.ok(&["list"]);
    h.ok(&["list"]);
    assert_eq!(
        h.expires_at("a-project"),
        before_idle,
        "nothing may renew between commands -- that is the dead-man's switch"
    );

    // NOW WORK, made to outlive the 1s interval by a one-shot delay.
    write(&h.dir.join("slow"), "3", None);
    let before_work = h.expires_at("a-project");
    h.ok(&["sync"]);
    let after_work = h.expires_at("a-project");
    assert!(
        after_work > before_work,
        "work in progress must renew: {before_work} -> {after_work}"
    );
}

#[test]
fn up_leaves_nothing_renewing_behind_it() {
    // `up` used to detach a second reaper process that renewed until `down`.
    // It leaves none now, and says so, because the previous behaviour was
    // announced here and its absence would otherwise have to be inferred.
    let h = Harness::new("upnodaemon");
    let out = h.ok(&["up"]);
    assert!(
        out.contains("nothing renews between commands"),
        "say what no longer happens: {out}"
    );
    assert!(
        !out.contains("renewing in the background"),
        "and do not announce a process that is not there: {out}"
    );

    // The cheap discriminator against REINTRODUCING a daemon: anything that
    // renews after the command exits has to be findable again, and the only
    // place this store can keep it is a pid. A thread needs none, because it
    // does not outlive the command that owns it. So the guard is a property of
    // the SCHEMA, not of timing -- which is the arm a leaked in-process
    // renewer could never trip.
    //
    // Spelled as "no pid-shaped key at all" rather than naming the field that
    // used to be here: that field is gone now, so naming it would make this
    // assertion unfailable, and re-adding a daemon would reach for a new name
    // anyway.
    let raw = std::fs::read_to_string(h.dir.join("sessions.json")).expect("store");
    assert!(
        !raw.to_lowercase().contains("pid"),
        "the record names a pid, so something detached is being kept track of \
         again:\n{raw}"
    );
}

#[test]
fn list_is_honest_about_an_expired_record() {
    // EXPIRED is not cosmetic: the sweeper may take the machine at any moment.
    //
    // This once asserted a DEAD heartbeat beside it. There is no longer a
    // persistent heartbeat to be dead -- renewal lives for the length of a
    // command -- so a decaying expiry is the DESIGN and not a fault, and the
    // only honest thing left to check here is the expiry itself.
    let h = Harness::new("listhonest");
    write(
        &h.dir.join("sessions.json"),
        r#"{
  "version": 1,
  "sessions": {
    "a-project": {
      "name": "a-project",
      "project": "a-project",
      "guest": "a-guest",
      "template": "opaque",
      "machine": "an-opaque-handle",
      "address": "192.0.2.42",
      "created_at": 1700000000,
      "ready_at": 1700000060,
      "expires_at": 1700007200,
      "ttl": 7200,
      "heartbeat_pid": 4194000,
      "synced_at": null
    }
  }
}"#,
        None,
    );
    let out = h.ok(&["list"]);
    assert!(out.contains("EXPIRED"), "{out}");
    assert!(
        !out.contains("HEARTBEAT"),
        "the column reported a daemon that no longer exists: {out}"
    );
}

// ---------------------------------------------------------------------------
// Battery: the cluster changed underneath you. One dead or vanished session
// must cost exactly itself, never its siblings' verb; and every surprise must
// arrive as a sentence, not a raw refusal. Written before the fixes and
// watched failing.
// ---------------------------------------------------------------------------

impl Harness {
    /// Rewrite one `[session]` key in the site config.
    fn amend_config(&self, key: &str, value: &str) {
        let p = self.dir.join("config.toml");
        let cfg = std::fs::read_to_string(&p).unwrap();
        let mut hit = false;
        let out: Vec<String> = cfg
            .lines()
            .map(|l| {
                if l.trim_start().starts_with(key) {
                    hit = true;
                    format!("{key} = \"{value}\"")
                } else {
                    l.to_string()
                }
            })
            .collect();
        assert!(hit, "no {key} in the harness config");
        std::fs::write(&p, out.join("\n")).unwrap();
    }
}

#[test]
fn renew_survives_a_machine_the_sweeper_took() {
    // Two sessions; the sweeper (played by the stand-in) took a-guest's
    // machine. Renewing used to abort at the first refusal, leaving b-guest's
    // expiry unmoved -- the session most in need of renewal punished for its
    // sibling's death.
    let h = Harness::new("renewgone");
    h.add_guest("b-guest");
    write(&h.dir.join(".reaper.toml"), TWO_GUESTS, None);
    h.ok(&["up"]);
    let gone = h
        .hypervisor
        .machine_named("a-project-a-guest")
        .expect("a-guest's machine");
    h.hypervisor.collect(&gone);

    let out = h.run(&["renew", "--ttl", "1h"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "a vanished machine is worth a non-zero exit"
    );
    assert!(
        stdout.contains("a-project-b-guest: expires in 1h"),
        "the surviving session still renews: {stdout}"
    );
    assert!(
        stderr.contains("a-project-a-guest") && stderr.contains("gone"),
        "and the dead one is named, as gone: {stderr}"
    );
    assert!(stderr.contains("reaper down"), "with the way out: {stderr}");
}

#[test]
fn sync_survives_a_session_that_cannot_be_reached() {
    let h = Harness::new("syncgone");
    h.add_guest("b-guest");
    write(&h.dir.join(".reaper.toml"), TWO_GUESTS, None);
    h.ok(&["up"]);
    // Every connection to a-guest's session refuses; b-guest's works.
    h.make_ssh_fail("known-hosts-a-project-a-guest");

    let out = h.run(&["sync"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "a failed push is a failure");
    assert!(
        stdout.contains("a-project-b-guest: synced"),
        "the reachable session still gets the tree: {stdout}"
    );
    assert!(
        stderr.contains("a-project-a-guest"),
        "the unreachable one is named: {stderr}"
    );
}

#[test]
fn run_survives_a_session_that_cannot_be_reached() {
    let h = Harness::new("rungone");
    h.add_guest("b-guest");
    write(&h.dir.join(".reaper.toml"), TWO_GUESTS, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.make_ssh_fail("known-hosts-a-project-a-guest");

    let out = h.run(&["run"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        stdout.contains("a-project-b-guest: run finished"),
        "the reachable session still runs: {stdout}"
    );
    assert!(
        stderr.contains("a-project-a-guest"),
        "the unreachable one is named: {stderr}"
    );
}

#[test]
fn the_cap_message_counts_strangers() {
    let h = Harness::new("capstrangers");
    h.hypervisor.add_foreign_session(POOL);
    h.hypervisor.add_foreign_session(POOL);
    let err = h.fails(&["up"]);
    assert!(err.contains("2 of them not yours"), "{err}");
}

#[test]
fn a_corrupt_store_is_a_sentence_not_a_panic() {
    let h = Harness::new("corruptstore");
    write(&h.dir.join("sessions.json"), "{ definitely not json", None);
    let err = h.fails(&["list"]);
    assert!(!err.contains("panicked"), "{err}");
    assert!(
        err.contains("sessions.json"),
        "name the file somebody must look at: {err}"
    );
}

#[test]
fn list_says_gone_for_a_session_the_cluster_no_longer_has() {
    let h = Harness::new("listgone");
    h.ok(&["up"]);
    let m = h.hypervisor.machine_named("a-project").expect("machine");
    h.hypervisor
        .hide_from_listing(m.parse().expect("an id this provider issued"));

    let list = h.ok(&["list"]);
    assert!(
        list.contains("GONE"),
        "the record outlived the machine and the table must say so: {list}"
    );
}

#[test]
fn list_says_reused_not_ok_when_the_pool_has_given_the_id_to_something_else() {
    let h = Harness::new("listreused");
    h.ok(&["up"]);
    let m = h.hypervisor.machine_named("a-project").expect("machine");
    let id: u32 = m.parse().expect("an id this provider issued");

    // THE INCIDENT, not a hypothetical. A record expired, the sweeper took its
    // machine, the pool handed the same id to another session, and the stale
    // record still named it. Presence answered "ok" for exactly this, the
    // table read as reassurance, and `down` on that row destroys the other
    // session's live machine.
    h.hypervisor.with_state(|s| {
        s.vms
            .get_mut(&id)
            .expect("the machine we just created")
            .name = "someone-elses".to_string();
    });

    let listed = h.ok(&["list"]);
    assert!(
        listed.contains("REUSED"),
        "the id is live and is NOT this session's; 'ok' here is the defect: {listed}"
    );
    assert!(
        !listed.contains("a-project          a-guest") || !listed.contains(" ok"),
        "it must not also read ok: {listed}"
    );
}

#[test]
fn list_warns_after_the_table_when_a_record_names_a_reused_machine() {
    // The column is not enough on its own: the row an operator acts on is the
    // stale one, and the action is the destructive one. So it is said again,
    // loudly, naming the session.
    let h = Harness::new("listreusedwarn");
    h.ok(&["up"]);
    let m = h.hypervisor.machine_named("a-project").expect("machine");
    let id: u32 = m.parse().expect("an id");
    h.hypervisor.with_state(|s| {
        s.vms.get_mut(&id).expect("vm").name = "someone-elses".to_string();
    });

    let out = h.run(&["list"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        said.contains("would destroy another session's machine"),
        "name the hazard, not just the state: {said}"
    );
    assert!(said.contains("a-project"), "and name the record: {said}");
}

#[test]
fn a_cluster_that_cannot_be_read_is_not_a_cluster_with_nothing_in_it() {
    let h = Harness::new("listsilent");
    h.ok(&["up"]);
    // The listing answers null rather than a list. Counting that as "no
    // machines" would render every session GONE at the exact moment reaper
    // knows least -- the most alarming thing this table can say, said on no
    // evidence.
    h.hypervisor.listing_unreadable(true);

    let list = h.ok(&["list"]);
    assert!(!list.contains("GONE"), "an outage is not a death: {list}");
    assert!(
        list.contains("the cluster was not consulted"),
        "say why the column is empty: {list}"
    );
    assert!(
        list.contains("a-project"),
        "and still show the record: {list}"
    );
}

#[test]
fn a_session_recorded_against_another_provider_is_not_judged_by_this_one() {
    let h = Harness::new("listelsewhere");
    // A machine this cluster has never issued, recorded as another provider's.
    // Judged against THIS listing it would read GONE, and that is the wrong
    // answer in the one direction that destroys something: `down` is aimed by
    // what `list` shows, and ids are recycled pool-wide.
    write(
        &h.dir.join("sessions.json"),
        r#"{"version":1,"sessions":{"from-elsewhere":{
             "name":"from-elsewhere","project":"p","guest":"a-guest",
             "template":"t","machine":"99999","address":null,
             "created_at":1700000000,"ready_at":null,"expires_at":4102444800,
             "ttl":7200,"heartbeat_pid":null,"synced_at":null,
             "provider":"some-other-cloud"}}}"#,
        None,
    );

    let list = h.ok(&["list"]);
    assert!(list.contains("elsewhere"), "{list}");
    assert!(
        !list.contains("GONE"),
        "absence from a cluster it was never on is not absence: {list}"
    );
}

#[test]
fn an_up_nobody_answers_leaves_an_inspectable_tagged_session() {
    let h = Harness::new("neveranswers");
    h.amend_config("ready_grace", "1s");
    // The agent never comes up, so no address is ever reported and the wait
    // can only time out.
    h.hypervisor.with_state(|s| s.agent_unavailable = true);
    // THE STATUS FAILS AND THE MACHINE STAYS. Both halves matter and they used
    // to disagree: the words said nothing answered and the exit code said
    // success, so `up && test` ran a suite against a session with no address
    // (plumb, reaper-pool/136).
    let err = h.fails(&["up"]);
    assert!(
        err.contains("never answered"),
        "say what happened and what to do: {err}"
    );
    assert_eq!(
        h.machines().len(),
        1,
        "the machine exists, tagged, for autopsy"
    );
    let list = h.ok(&["list"]);
    assert!(list.contains("a-project"), "{list}");
    h.ok(&["down"]);
    assert!(h.machines().is_empty(), "and down clears it");
}

#[test]
fn doctor_says_the_guest_agent_right_is_held_when_it_is() {
    // The other arm. A check that reported Fail whichever way the right went
    // would pass the test above and be worthless, and the healthy answer here
    // arrives as an ERROR -- "VM <id> is not running", because a template is
    // not running -- so the Ok path is the one most likely to be written
    // wrong.
    let h = Harness::new("doctoragentok");
    let out = h.run(&["doctor"]);
    let said = String::from_utf8_lossy(&out.stdout).to_string();

    assert!(
        said.contains("may read the guest agent"),
        "the right is held and doctor should say so: {said}"
    );
    assert!(
        !said.contains("denied the guest agent"),
        "and must not report it denied: {said}"
    );
}

#[test]
fn doctor_does_not_report_ok_for_a_token_denied_the_guest_agent() {
    let h = Harness::new("doctoragentperm");
    h.hypervisor.forbid_agent(true);

    let out = h.run(&["doctor"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // Asserted as a FAILURE, not merely as a mention. "guest agent" appears
    // in this check's Warn text too, so a substring match would pass a check
    // that had quietly degraded from Fail to "could not tell" -- which is the
    // same shape as the defect: a report that says something without saying
    // anything is wrong.
    assert!(
        said.contains("denied the guest agent"),
        "doctor must not pass a credential denied the one route an address \
         comes from -- it checks that the token AUTHENTICATES, never that it \
         is PERMITTED:\n{said}"
    );
    assert!(
        said.contains("VM.GuestAgent.Audit"),
        "name the right an operator has to grant: {said}"
    );
    assert!(
        !said.contains("0 failed"),
        "and it must count as a failure, not a warning: {said}"
    );
    assert!(!out.status.success(), "so doctor exits non-zero: {said}");
}

#[test]
fn up_fails_loudly_when_the_token_may_not_read_the_guest_agent() {
    let h = Harness::new("agentforbidden");
    // The credential authenticates and every other route works; this one
    // right is missing. The agent route is the only way reaper learns an
    // address, so the session can never become usable.
    h.hypervisor.forbid_agent(true);

    let err = h.fails(&["up"]);
    assert!(
        err.contains("VM.GuestAgent.Audit"),
        "name the right that is missing, because the text is all an operator gets: {err}"
    );
}

#[test]
fn a_create_whose_outcome_is_unknown_leaves_a_session_down_can_finish() {
    let h = Harness::new("unknownoutcome");
    // Every poll of the clone's task is denied the way a node denies a task
    // it does not have -- 400, "no such task" -- and the loop gives up after
    // three. Exactly three, so the destroy later in this test can still be
    // waited on: the subject here is the clone, not the stand-in.
    //
    // Whether the machine exists is then unknown to reaper. In this stand-in
    // it DOES, which is the case that costs something: it carries this
    // session's name and no expiry tag, so no sweeper will ever collect it.
    h.hypervisor.deny_task_status(3);

    let err = h.fails(&["up"]);
    assert!(
        err.contains("UNKNOWN"),
        "an unreadable poll is an unknown outcome, and the operator has to be told \
         that plainly rather than reading it as a failure: {err}"
    );
    assert!(
        err.contains("down"),
        "and told the way out, since this is the one case they cannot wait out: {err}"
    );

    let machine = h
        .hypervisor
        .machine_named("a-project")
        .expect("the clone finished -- only its task could not be read");

    // THE RECORD IS THE WAY BACK. `up` used to return the error having written
    // nothing: no record meant `down` had nothing to aim at, no expiry tag
    // meant the sweeper would not act, and the operator's only instruments
    // were the identifier in the error text and the hypervisor's own console.
    let listed = h.ok(&["list"]);
    assert!(
        listed.contains("a-project"),
        "a machine that may exist must leave a session behind: {listed}"
    );
    // `list` names the session; the record has to name the MACHINE, which is
    // the thing `down` is aimed by. Read from the store rather than inferred
    // from a verb's prose.
    let stored = std::fs::read_to_string(h.dir.join("sessions.json")).expect("store");
    assert!(
        stored.contains(&format!("\"{machine}\"")),
        "the record must name the machine the clone actually made: {stored} \
         (machine {machine})"
    );

    let said = h.ok(&["down"]);
    assert!(
        h.hypervisor.machine_named("a-project").is_none(),
        "`down` must be able to finish the job the create could not: {said}"
    );
}

#[test]
fn down_spares_a_machine_the_pool_gave_away_and_forgets_the_record() {
    let h = Harness::new("downrecycled");
    h.ok(&["up"]);
    let m = h.hypervisor.machine_named("a-project").expect("machine");
    let id: u32 = m.parse().expect("an id this provider issued");

    // The pool collected this session's machine and handed the SAME id to
    // somebody else's -- measured in the field: machine 9005 was `css`'s and
    // was reaper's answer for `merlin-cal` the same night. This box's record
    // still names it, and `down` is aimed by exactly such a record.
    h.hypervisor.with_state(|s| {
        s.vms
            .get_mut(&id)
            .expect("the machine we just created")
            .name = "someone-elses".to_string();
    });

    // This used to refuse BOTH halves and exit non-zero, and the assertion
    // below used to read "the record is kept, because forgetting it would hide
    // the problem". It hid the operator's only way out instead: `down` is the
    // only verb that can clear a record, so the session could be neither
    // cleared nor reused and `list` said "reconcile" naming no such verb.
    let said = h.ok(&["down"]);
    assert!(
        h.hypervisor.machine_named("someone-elses").is_some(),
        "the other session's machine must survive a down aimed at a stale record"
    );
    assert!(
        said.contains("left alone") && said.contains("forgotten"),
        "say both halves -- what was spared and what was dropped: {said}"
    );
    assert!(
        !h.ok(&["list"]).contains("a-project"),
        "the record is provably stale, so it must be gone: {said}"
    );
    // And the way out is complete: a fresh `up` must now be able to start.
    let fresh = h.ok(&["up"]);
    assert!(
        fresh.contains("creating"),
        "after the forget, `up` starts a new session rather than reusing: {fresh}"
    );
}

#[test]
fn down_does_not_reach_into_a_machine_it_is_about_to_spare() {
    // The ownership check used to sit AFTER result collection, which ssh's and
    // rsync's into the machine. For a record whose whole defect is that it
    // names somebody else's VM, that sent this session's key into it before
    // anything asked whose it was. Collection needs a sync to have happened at
    // all -- `collect_last_results` returns early on `synced_at: None` -- so
    // the bare-`up` tests above could never have caught this.
    let h = Harness::new("downrecycledssh");
    h.ok(&["up"]);
    h.ok(&["sync"]);
    let m = h.hypervisor.machine_named("a-project").expect("machine");
    let id: u32 = m.parse().expect("an id this provider issued");
    h.hypervisor.with_state(|s| {
        s.vms
            .get_mut(&id)
            .expect("the machine we just created")
            .name = "someone-elses".to_string();
    });

    let before = h.ssh_log().len();
    let said = h.ok(&["down"]);
    let after = h.ssh_log().len();

    assert_eq!(
        before,
        after,
        "down must not open a connection to a machine it has decided is not \
         this session's; the log grew by {} byte(s): {said}",
        after.saturating_sub(before)
    );
    assert!(
        !said.contains("results collected") && !said.contains("could not collect results"),
        "collection must not even be attempted on a reused record: {said}"
    );
}

#[test]
fn up_refuses_a_record_whose_machine_the_pool_gave_away() {
    // The id is LIVE, so the "its machine is gone" branch does not fire; the
    // defect was that presence was the only question asked, so `up` answered
    // "already up ... reusing it", exited 0, and handed every verb after it
    // another project's machine to push a tree into.
    let h = Harness::new("uprecycled");
    h.ok(&["up"]);
    let m = h.hypervisor.machine_named("a-project").expect("machine");
    let id: u32 = m.parse().expect("an id this provider issued");
    h.hypervisor.with_state(|s| {
        s.vms
            .get_mut(&id)
            .expect("the machine we just created")
            .name = "someone-elses".to_string();
    });

    let err = h.fails(&["up"]);
    assert!(
        !err.contains("reusing it"),
        "it must not adopt another session's machine: {err}"
    );
    assert!(
        err.contains("another session's name"),
        "say why there is nothing to reuse: {err}"
    );
    assert!(
        err.contains("reaper down"),
        "and name the way out, which now works: {err}"
    );
    assert!(
        h.hypervisor.machine_named("someone-elses").is_some(),
        "and nothing of the other session's is touched"
    );
}

/// `down` FINISHES A PROTECTED MACHINE. plumb's 9005 (reaper-pool/154):
/// `reaper down` met api 500 "protection mode enabled" and the sweeper could
/// not take it either. destroy clears protection itself now, so `down` on
/// any of #35's crash states removes the machine instead of stranding it.
#[test]
fn down_removes_a_machine_that_was_left_protected() {
    let h = Harness::new("downprotected");
    h.ok(&["up"]);
    let m = h.hypervisor.machine_named("a-project").expect("machine");
    h.hypervisor.protect(&m);
    let said = h.ok(&["down"]);
    assert!(said.contains("destroyed"), "{said}");
    assert!(
        h.hypervisor.machine_named("a-project").is_none(),
        "a protected machine must not strand the session: {said}"
    );
}

#[test]
fn a_destroy_the_hypervisor_refuses_keeps_the_session_visible() {
    let h = Harness::new("downrefused");
    h.ok(&["up"]);
    // The lever was `protect(&m)` until destroy learned to clear protection
    // itself (#35); the SUBJECT -- a refused destroy keeps what it must -- is
    // unchanged, so the refusal now comes from the hypervisor refusing outright.
    h.hypervisor.refuse_destroy(true);
    let err = h.fails(&["down"]);
    assert!(err.contains("could not destroy"), "{err}");
    assert!(
        h.ok(&["list"]).contains("a-project"),
        "forgetting a machine that still exists would hide it"
    );
}

// ---------------------------------------------------------------------------
// Battery: what `up` spends before checking, and what a session leaves
// behind on the workstation. Written before the fixes and watched failing.
// ---------------------------------------------------------------------------

#[test]
fn down_leaves_no_per_session_droppings_on_the_workstation() {
    // Fourteen files from long-destroyed sessions were sitting in the real
    // state directory when somebody finally looked: a heartbeat log, a
    // known-hosts file and an rsh wrapper per session, kept forever. The
    // project that counts leaked directories does not get to litter its own.
    let h = Harness::new("droppings");
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.ok(&["down"]);
    for leftover in [
        "known-hosts-a-project",
        "rsh-a-project",
        "heartbeat-a-project.log",
    ] {
        assert!(
            !h.dir.join(leftover).exists(),
            "{leftover} outlived its session"
        );
    }
}

#[test]
fn a_failed_down_keeps_the_sessions_workstation_files() {
    // The cleanup must be tied to the forgetting: a session that could not
    // be destroyed keeps its record, and its files with it -- the rsh
    // wrapper is how the next attempt will reach the machine.
    let h = Harness::new("keepfiles");
    h.ok(&["up"]);
    h.ok(&["sync"]);
    // The lever was `protect(&m)` until destroy learned to clear protection
    // itself (#35); the SUBJECT -- a refused destroy keeps what it must -- is
    // unchanged, so the refusal now comes from the hypervisor refusing outright.
    h.hypervisor.refuse_destroy(true);
    h.fails(&["down"]);
    assert!(
        h.dir.join("rsh-a-project").exists(),
        "a kept session keeps its transport"
    );
}

#[test]
fn up_refuses_an_unwritable_store_before_spending_a_machine() {
    // The session record is the only thing that lets `down` find the machine
    // later. Discovering the store is unwritable AFTER the clone leaves a
    // machine running on its grace with no record -- the exact shape of loss
    // the record exists to prevent. Refuse first; a machine is the expensive
    // half.
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new("rostore");
    let ro = h.dir.join("ro-state");
    std::fs::create_dir_all(&ro).unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
    // Root ignores modes (the in-guest suite runs as root); assert only what
    // this world can enforce, and never a spent machine either way.
    let wedge_holds = std::fs::write(ro.join("probe"), "").is_err();

    let out = Command::new(env!("CARGO_BIN_EXE_reaper"))
        .args(["up"])
        .current_dir(&h.dir)
        .env("REAPER_CONFIG", h.dir.join("config.toml"))
        .env("REAPER_STATE", ro.join("sessions.json"))
        .output()
        .expect("run reaper");
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();

    if wedge_holds {
        assert!(!out.status.success(), "an unwritable store is a refusal");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("sessions.json"), "name the path: {err}");
        assert!(
            h.machines().is_empty(),
            "the refusal must come before the machine is spent"
        );
    } else {
        assert!(out.status.success(), "writable after all, so up proceeds");
    }
}

#[test]
fn up_refuses_a_missing_ssh_key_before_spending_a_machine() {
    // Without the key no session is ever reachable, so a machine created
    // first is a machine wasted -- it would sit for the whole readiness
    // grace failing every connection, then need a manual down.
    let h = Harness::new("nokey");
    // Short, so a regression fails in seconds; the bug this test was written
    // against polled the full grace with a key that could never work.
    h.amend_config("ready_grace", "2s");
    h.amend_config("ssh_command", "/nonexistent/reaper-test-ssh");
    let cfg = std::fs::read_to_string(h.dir.join("config.toml")).unwrap();
    let cfg = cfg.replace(
        "ssh_user = \"root\"",
        "ssh_user = \"root\"\nssh_key = \"/nonexistent/reaper-test-key\"",
    );
    std::fs::write(h.dir.join("config.toml"), cfg).unwrap();

    let err = h.fails(&["up"]);
    assert!(
        err.contains("/nonexistent/reaper-test-key"),
        "name the missing key: {err}"
    );
    assert!(
        h.machines().is_empty(),
        "the refusal must come before the machine is spent"
    );
}

// ---------------------------------------------------------------------------
// Battery three: records that have quietly stopped being true. Written
// before the fixes and watched failing.
// ---------------------------------------------------------------------------

#[test]
fn a_run_before_any_sync_is_refused_not_run_against_nothing() {
    // The workspace is empty until a sync; a run "succeeding" against it is
    // meaningless -- and on a project that declares reset datasets, that
    // meaningless success would take @pristine of unseeded state, poisoning
    // every later reset. The refusal is the cheap moment.
    let h = Harness::new("runnosync");
    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a-project"
guests = ["a-guest"]
exec = "host"

[run]
cmd = "make check"

[reset]
datasets = ["state"]
"#,
        None,
    );
    h.ok(&["up"]);
    let err = h.fails(&["run"]);
    assert!(err.contains("sync"), "say what has not happened yet: {err}");
    assert!(
        !h.log("ssh.log").contains("snapshot --dataset"),
        "and above all take no pristine of an empty workspace: {}",
        h.log("ssh.log")
    );
}

#[test]
fn up_does_not_reuse_a_session_whose_machine_is_gone() {
    // The record said up; the sweeper had other information. "Reusing" a
    // machine that no longer exists hands the operator a session every verb
    // will fail against, with a heartbeat that exits seconds later.
    let h = Harness::new("reusegone");
    h.ok(&["up"]);
    let m = h.hypervisor.machine_named("a-project").expect("machine");
    h.hypervisor.collect(&m);
    let err = h.fails(&["up"]);
    assert!(
        err.contains("gone") && err.contains("reaper down"),
        "say what happened and the way out: {err}"
    );
}

// ---------------------------------------------------------------------------
// Battery four: names that collide across projects, and an up that half
// happens.
// ---------------------------------------------------------------------------

#[test]
fn a_session_name_collision_across_projects_is_refused() {
    // project "a" with guests [b-guest, x] names a session "a-b-guest";
    // a single-guest project literally named "a-b-guest" names its session
    // the same thing. The reuse branch used to hand the second project the
    // first one's machine -- and every verb after that would have pushed
    // trees and taken snapshots across the boundary.
    let h = Harness::new("namecollision");
    h.add_guest("b-guest");
    h.add_guest("x-guest");
    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a"
guests = ["b-guest", "x-guest"]
exec = "host"

[run]
cmd = "make check"
"#,
        None,
    );
    h.ok(&["up"]);

    write(
        &h.dir.join("colliding.toml"),
        r#"
schema = 1
project = "a-b-guest"
guests = ["x-guest"]
exec = "host"

[run]
cmd = "make check"
"#,
        None,
    );
    let out = h.run(&["up", "--manifest", "colliding.toml"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stdout.contains("reusing it"),
        "another project's machine is not reusable: {stdout}"
    );
    assert!(
        !out.status.success(),
        "a name collision is a refusal, not a quiet adoption: {stdout}"
    );
    assert!(
        stderr.contains("\"a\"") && stderr.contains("a-b-guest"),
        "name both projects so somebody can rename one: {stderr}"
    );
}

#[test]
fn an_up_stopped_by_the_cap_keeps_what_it_made() {
    // Two guests, room for one: the first is created, the second is refused
    // by the concurrency cap. The half that exists must stay -- visible,
    // renewable, downable -- and the error must name the cap, not imply the
    // whole up failed.
    let h = Harness::new("partialup");
    h.add_guest("b-guest");
    h.hypervisor.add_foreign_session(POOL);
    write(&h.dir.join(".reaper.toml"), TWO_GUESTS, None);
    let err = h.fails(&["up"]);
    assert!(err.contains("max_concurrent"), "{err}");
    let list = h.ok(&["list"]);
    assert!(
        list.contains("a-project-a-guest"),
        "the created half stays: {list}"
    );
    h.ok(&["down"]);
    assert_eq!(
        h.hypervisor.session_machines().len(),
        1,
        "only the stranger's machine remains"
    );
}

// ---------------------------------------------------------------------------
// Battery five: probes at the remaining seams. Where these pass on first
// contact, they pin behavior that was correct but unwitnessed.
// ---------------------------------------------------------------------------

#[test]
fn an_expired_record_with_a_live_machine_is_still_reusable() {
    // The sweeper has not come yet; the machine is real; the record's expiry
    // is merely stale. Reuse restarts the renewal rather than refusing a
    // perfectly good machine.
    let h = Harness::new("staleexpiry");
    h.ok(&["up"]);
    let p = h.dir.join("sessions.json");
    let stored = std::fs::read_to_string(&p).unwrap();
    let re_stored: String = stored
        .lines()
        .map(|l| {
            if l.trim_start().starts_with("\"expires_at\"") {
                "      \"expires_at\": 1500000000,".to_string()
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&p, re_stored).unwrap();

    let out = h.ok(&["up"]);
    assert!(out.contains("reusing it"), "{out}");
    let out = h.ok(&["renew"]);
    assert!(out.contains("expires in"), "{out}");
}

#[test]
fn a_second_run_does_not_move_the_pristine_point() {
    // The first successful run takes @pristine; the second must not quietly
    // re-take it -- the point is a fixed place resets return to, not a
    // rolling one.
    let h = Harness::new("fixedpristine");
    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a-project"
guests = ["a-guest"]
exec = "host"

[run]
cmd = "make check"

[reset]
datasets = ["state"]
"#,
        None,
    );
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.ok(&["run"]);
    let first: usize = h
        .log("ssh.log")
        .matches("snapshot --dataset state --name pristine --if-absent")
        .count();
    assert_eq!(first, 1, "the first run asks (with --if-absent)");
    h.ok(&["run"]);
    let second: usize = h.log("ssh.log").matches("--if-absent").count();
    assert_eq!(
        second, 2,
        "the second run may ask again, but only ever --if-absent: the runner \
         refuses to move an existing point"
    );
}

#[test]
fn down_with_nothing_says_so_gently() {
    // Nothing up: a bare `down` should explain, not stack-trace, and `down
    // --all` should be a calm no-op.
    let h = Harness::new("downnothing");
    let err = h.fails(&["down"]);
    assert!(err.contains("no sessions"), "{err}");
    let out = h.ok(&["down", "--all"]);
    assert!(out.contains("no sessions"), "{out}");
}

#[test]
fn every_forward_sync_excludes_what_the_manifest_says() {
    // The exclusions ride every push, not just the first: a later sync that
    // forgot them would mirror the build tree over and delete out/'s
    // protection.
    let h = Harness::new("excludesalways");
    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a-project"
guests = ["a-guest"]
exec = "host"

[run]
cmd = "make check"

[sync]
exclude = ["/target/", "*.tmp"]
"#,
        None,
    );
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.ok(&["sync"]);
    let pushes: Vec<&str> = h
        .log("rsync.log")
        .lines()
        .filter(|l| l.contains("--delete"))
        .map(|l| l.to_owned().leak() as &str)
        .collect();
    assert_eq!(pushes.len(), 2, "two syncs, two pushes");
    for p in pushes {
        assert!(p.contains("--exclude=/target/"), "{p}");
        assert!(p.contains("--exclude=*.tmp"), "{p}");
        assert!(
            p.contains("--exclude=/out/"),
            "out/ is always protected: {p}"
        );
    }
}

// ---------------------------------------------------------------------------
// doctor. Assertions here are on health words, counts and the CLI's own
// labels -- never on provider sentences, which are the provider's vocabulary
// and the seam guard scans this file too.
// ---------------------------------------------------------------------------

#[test]
fn doctor_judges_a_healthy_site_clean() {
    let h = Harness::new("doctorclean");
    let out = h.run(&["doctor"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains("0 failed"), "{stdout}");
    // The honest warns: an unexercised sweeper and this harness's TLS mode.
    assert!(stdout.contains("WARN"), "{stdout}");
    for label in [
        "site configuration",
        "session store",
        "manifest",
        "sessions",
    ] {
        assert!(stdout.contains(label), "missing {label}: {stdout}");
    }
}

#[test]
fn doctor_counts_a_refused_credential_as_one_failure() {
    let h = Harness::new("doctorauth");
    h.hypervisor.with_state(|s| s.unauthorized = true);
    let out = h.run(&["doctor"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains("1 failed"),
        "one cause, one failure: {stdout}"
    );
    assert!(stdout.contains("skipped"), "{stdout}");
}

#[test]
fn doctor_flags_a_record_whose_machine_is_gone() {
    let h = Harness::new("doctorgone");
    h.ok(&["up"]);
    let m = h.hypervisor.machine_named("a-project").expect("machine");
    h.hypervisor.collect(&m);
    let out = h.run(&["doctor"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("session a-project"), "{stdout}");
    assert!(
        stdout.contains("reaper down"),
        "the way out is named: {stdout}"
    );
}

#[test]
fn doctor_fails_a_missing_transport_binary() {
    let h = Harness::new("doctorrsync");
    h.amend_config("rsync_command", "/nonexistent/reaper-doctor-rsync");
    let out = h.run(&["doctor"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("rsync command"), "{stdout}");
}

#[test]
fn doctor_exits_two_when_it_cannot_run_at_all() {
    let h = Harness::new("doctorusage");
    let out = h.run(&["doctor", "--within", "nonsense"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "a malformed flag is doctor's own failure"
    );
}

#[test]
fn a_canary_collected_is_the_sweeper_proven() {
    let h = Harness::new("canaryok");
    let dir = h.dir.clone();
    // The stand-in itself must not be cloned -- its Drop stops the server --
    // but its state is shared, which is all a pretend sweeper needs.
    let state = h.hypervisor.state.clone();
    let sweeper = std::thread::spawn(move || {
        // Play the sweeper: take the canary once it is COLLECTABLE -- named AND
        // carrying an expiry -- because an expiry is the only thing a real
        // sweeper collects on. An untagged machine has no expiry and so is
        // never taken by anything; the provider calls that "the one state
        // nothing ever collects" and deliberately keeps the window short
        // ("does not widen the window in which the machine exists without a
        // tag" -- quoted rather than cited by path, because the provider seam
        // guard forbids naming that crate from here and a quoted phrase is the
        // better address anyway). Taking the canary on EXISTENCE modelled
        // something no sweeper can do.
        //
        // And it raced that window. `create` clones first and sets the expiry
        // in a second config call, so this thread could remove the machine in
        // between; the expiry then landed on a machine that was gone, and a
        // pool-scoped token answers a per-VM route for a gone machine with 403
        // "Permission check failed (VM.Config.Options)" -- the 403 trap the
        // provider documents, where the ACL check precedes the existence
        // check. So the race reported itself as a missing permission,
        // and this test failed six times in eight.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let taken = {
                let mut s = state.lock().unwrap();
                let id = s
                    .vms
                    .iter()
                    .find(|(_, vm)| {
                        vm.name == "reaper-doctor-canary"
                            && vm
                                .tags
                                .split([';', ','])
                                .any(|t| t.trim().starts_with("expires-"))
                    })
                    .map(|(id, _)| *id);
                match id {
                    Some(id) => {
                        s.vms.remove(&id);
                        true
                    }
                    None => false,
                }
            };
            if taken {
                return true;
            }
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    let out = Command::new(env!("CARGO_BIN_EXE_reaper"))
        .args(["doctor", "--canary", "--within", "1m"])
        .current_dir(&dir)
        .env("REAPER_CONFIG", dir.join("config.toml"))
        .env("REAPER_STATE", dir.join("sessions.json"))
        .output()
        .expect("run doctor");
    assert!(
        sweeper.join().unwrap(),
        "the stand-in sweeper saw no canary"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains("canary"), "{stdout}");
    assert!(stdout.contains("collected"), "{stdout}");
}

#[test]
fn a_canary_nobody_collects_is_the_sweeper_absent() {
    let h = Harness::new("canarydead");
    let out = h.run(&["doctor", "--canary", "--within", "1s"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("canary"), "{stdout}");
    assert!(
        h.hypervisor.machine_named("reaper-doctor-canary").is_none(),
        "doctor cleans up its own canary on timeout"
    );
}

// ---------------------------------------------------------------------------
// F5: doctor judges renewal by the expiry, never by the log. A heartbeat's
// log receives output only when something goes wrong, so its mtime freezes
// at spawn -- judging it stale reported every healthy session as stalled.
// ---------------------------------------------------------------------------

/// Rewrite one numeric field of the stored session, returning the old line.
fn rewrite_session_field(h: &Harness, field: &str, value: u64) {
    let p = h.dir.join("sessions.json");
    let stored = std::fs::read_to_string(&p).unwrap();
    let out: Vec<String> = stored
        .lines()
        .map(|l| {
            if l.trim_start().starts_with(&format!("\"{field}\"")) {
                let comma = if l.trim_end().ends_with(',') { "," } else { "" };
                format!("      \"{field}\": {value}{comma}")
            } else {
                l.to_string()
            }
        })
        .collect();
    std::fs::write(&p, out.join("\n")).unwrap();
}

// ---------------------------------------------------------------------------
// Reports from tenants dogfooding reaper, 2026-08-16 to 2026-08-21.
//
// Every one of these is a shape somebody met while using reaper on a real
// project, written from their account of it. They are grouped because they
// share a character: none of them is a crash. Each is reaper being confidently
// wrong, or silently right in a way nobody could tell apart from being wrong.
// ---------------------------------------------------------------------------

#[test]
fn a_loop_that_fails_early_does_not_leave_the_last_green_run_in_place() {
    // Reported while wiring a full-stack tier. `reaper test` failed in an
    // early verb and never reached the run, so nothing was pulled back -- and
    // because the backward sync merges rather than mirrors, `out/` still held
    // eight stage result files from a successful run four hours earlier, all
    // failures="0". A collector globbing out/*.xml, or a person, reads a
    // complete green battery for a tier that did not execute. The exit status
    // was right and the artifacts contradicted it.
    let h = Harness::new("stalegreen");
    h.ok(&["up"]);

    let out = h.dir.join("out");
    std::fs::create_dir_all(out.join("stage-3")).unwrap();
    std::fs::write(out.join("results.xml"), "<testsuite failures=\"0\"/>").unwrap();
    std::fs::write(
        out.join("stage-3/results.xml"),
        "<testsuite failures=\"0\"/>",
    )
    .unwrap();

    // This run never reaches the guest at all.
    h.make_ssh_fail("workspace");
    let failed = h.run(&["test"]);
    let _ = std::fs::remove_file(h.dir.join("ssh.fail"));

    assert!(!failed.status.success(), "the loop failed and must say so");
    let leftovers: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        leftovers.is_empty(),
        "a run that produced nothing must not leave the last run's results reading as its own: {leftovers:?}"
    );
    assert!(
        out.exists(),
        "the directory itself is the rsync destination"
    );
}

#[test]
fn a_loop_that_cannot_start_does_not_cost_the_last_one_its_results() {
    // The clearing above must not fire for a run that never begins. `test` on
    // a project whose session is gone would otherwise empty `out/` and then
    // refuse -- taking the results of the run the operator is very likely
    // still reading.
    let h = Harness::new("noclearnostart");
    let out = h.dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("results.xml"), "<testsuite failures=\"3\"/>").unwrap();

    let err = h.fails(&["test"]);
    assert!(err.contains("no sessions for"), "{err}");
    assert!(
        out.join("results.xml").exists(),
        "a loop that could not start must leave the last one's results alone"
    );
}

#[test]
fn a_project_with_no_session_is_told_which_verb_makes_one() {
    // "The whole loop: sync, build, reset, run" reads as though it includes
    // bringing a machine up, and `reaper test` is the first thing a new tenant
    // runs. Pointing only at `reaper list` answers a question they did not ask.
    let h = Harness::new("nosession");
    let err = h.fails(&["test"]);
    assert!(err.contains("no sessions for"), "{err}");
    assert!(
        err.contains("reaper up"),
        "name the verb that makes one: {err}"
    );
}

#[test]
fn a_verb_against_an_expired_session_says_so_rather_than_timing_out() {
    // An expired session keeps its record and its address, and the machine
    // behind it has very likely been collected. Every verb then fails as
    // `ssh: connect to host <addr> port 22: Operation timed out`, minutes
    // later, naming an address that stopped meaning anything hours ago. The
    // record knows better than the transport does.
    let h = Harness::new("expired");
    h.ok(&["up"]);
    h.ok(&["sync"]);

    let long_ago = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 7_200;
    rewrite_session_field(&h, "expires_at", long_ago);

    h.make_ssh_fail("workspace");
    let out = h.run(&["sync"]);
    let _ = std::fs::remove_file(h.dir.join("ssh.fail"));

    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        err.contains("expired"),
        "the expiry is the explanation, and it is in the record: {err}"
    );
    assert!(err.contains("reaper up"), "and say what recovers it: {err}");
}

#[test]
fn a_forward_sync_says_what_it_removed_there() {
    // Reported from a QA run: a stash-based baseline removed two source files
    // and the guest appeared not to notice, compiling as UP-TO-DATE. Whether
    // `--delete` reached that path is answerable only by rsync, and reaper
    // never asked. A baseline that quietly carries the previous run's classes
    // is green for the wrong reason -- the one failure in this channel that
    // looks like success.
    let h = Harness::new("saysdeletions");
    h.ok(&["up"]);

    // The stand-in rsync records its arguments and copies nothing, so the flag
    // is what is asserted here; core's suite runs the real program over the
    // same flags and counts a real deletion.
    h.ok(&["sync"]);
    let invoked = h.log("rsync.log");
    let forward = invoked
        .lines()
        .find(|l| l.contains("--delete"))
        .unwrap_or_else(|| panic!("no forward sync in:\n{invoked}"));
    assert!(
        forward.contains("--itemize-changes"),
        "without it rsync says nothing about what it deleted: {forward}"
    );
}

#[test]
fn a_listing_whose_reader_goes_away_ends_quietly() {
    // R-2, from the seance reports, reproducible on demand: `reaper list |
    // head -1` printed the listing and then panicked. Rust ignores SIGPIPE, so
    // a write into a closed pipe returns EPIPE and the print macros panic on
    // it -- and a panic trace out of the tool that owns the test environment
    // is exactly what gets read as a real failure at three in the morning.
    //
    // The listing has to be bigger than a pipe buffer for the write to reach
    // the closed pipe at all; at seven lines everything fits in the buffer and
    // reaper finishes before the reader is gone. That is why this was seen
    // against a real cluster and never on a small one.
    let h = Harness::new("epipe");
    let mut store = String::from("{\n  \"version\": 1,\n  \"sessions\": {\n");
    for i in 0..3000 {
        if i > 0 {
            store.push_str(",\n");
        }
        store.push_str(&format!(
            "    \"p{i:05}\": {{ \"name\": \"p{i:05}\", \"project\": \"p{i:05}\", \
             \"guest\": \"a-guest\", \"template\": \"t\", \"machine\": \"opaque-{i:05}\", \
             \"address\": \"192.0.2.1\", \"created_at\": 1700000000, \"ready_at\": null, \
             \"expires_at\": 4102444800, \"ttl\": 7200, \"heartbeat_pid\": null, \
             \"synced_at\": null }}"
        ));
    }
    store.push_str("\n  }\n}\n");
    write(&h.dir.join("sessions.json"), &store, None);

    // stdout to a pipe that is dropped after one line, which is what `head -1`
    // is. stderr kept, because the panic went there and is the thing under
    // test.
    let mut child = Command::new(env!("CARGO_BIN_EXE_reaper"))
        .arg("list")
        .current_dir(&h.dir)
        .env("REAPER_CONFIG", h.dir.join("config.toml"))
        .env("REAPER_STATE", h.dir.join("sessions.json"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run reaper");

    {
        use std::io::{BufRead, BufReader};
        let out = child.stdout.take().expect("stdout was piped");
        let mut reader = BufReader::new(out);
        let mut first = String::new();
        reader.read_line(&mut first).expect("the header");
        assert!(
            first.starts_with("SESSION"),
            "wanted the header, got {first:?}"
        );
        // Dropped here: the reader has gone, exactly as `head -1` leaves it.
    }

    let done = child.wait_with_output().expect("reap");
    let err = String::from_utf8_lossy(&done.stderr);
    assert!(
        !err.contains("panicked"),
        "a closed pipe is not a defect to panic about: {err}"
    );
    assert!(
        done.status.success(),
        "expected a quiet exit, got {:?}: {err}",
        done.status
    );
}

// --- jobs ------------------------------------------------------------------
//
// A guest's run is a list of jobs, and each job gets a machine of its own. The
// axis exists because a tenant whose suite outgrew one run was writing a
// manifest per piece -- which is a project per piece, and so several copies of
// everything the pieces share.

const JOBS: &str = r#"
schema = 1
project = "a-project"
guests = ["a-guest"]
exec = "host"

[run]
cmd = "make check"

[[run.jobs]]
name = "fast"

[[run.jobs]]
name = "slow"
cmd = "make slow"
"#;

#[test]
fn each_job_gets_a_session_of_its_own_running_its_own_command() {
    let h = Harness::new("jobs");
    h.set_cap(4);
    write(&h.dir.join(".reaper.toml"), JOBS, None);

    let up = h.ok(&["up"]);
    assert!(up.contains("a-project-fast"), "{up}");
    assert!(up.contains("a-project-slow"), "{up}");
    assert_eq!(h.machines().len(), 2, "a machine each: {:?}", h.machines());

    h.ok(&["sync"]);
    let run = h.ok(&["run"]);
    assert!(run.contains("a-project-fast: run finished"), "{run}");
    assert!(run.contains("a-project-slow: run finished"), "{run}");

    // The command each machine was actually handed. Asserted per session
    // rather than from one capture file, because the whole claim is that the
    // two differ: `slow` names its own command and `fast` inherits the run's.
    let fast = h.log("job.a-project-fast");
    let slow = h.log("job.a-project-slow");
    assert!(
        fast.contains("make check") && !fast.contains("make slow"),
        "the inheriting job runs the run's command: {fast}"
    );
    assert!(
        slow.contains("make slow"),
        "the overriding job runs its own: {slow}"
    );

    h.ok(&["down"]);
}

#[test]
fn each_jobs_results_come_back_in_a_directory_of_its_own() {
    // Four shards of one suite all write `results.xml`. Collected into one
    // directory that is three shards' results lost, with nothing to show that
    // anything went missing -- so a session that runs a named job owns a
    // directory under out/ rather than the top of it.
    let h = Harness::new("jobsout");
    h.set_cap(4);
    write(&h.dir.join(".reaper.toml"), JOBS, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);

    let rsync = h.log("rsync.log");
    assert!(
        rsync.contains("/out/fast/"),
        "the fast job pulls into its own directory: {rsync}"
    );
    assert!(
        rsync.contains("/out/slow/"),
        "and so does the slow one: {rsync}"
    );
    assert!(
        h.dir.join("out/fast").is_dir() && h.dir.join("out/slow").is_dir(),
        "and the directories are made before the first pull, or the pull fails \
         on a destination that was never created"
    );

    h.ok(&["down"]);
}

#[test]
fn a_manifest_declaring_no_jobs_keeps_its_session_name_and_its_out_directory() {
    // The backwards-compatibility claim, stated as its own arm rather than
    // left as an inference from the arms that happen to use the default
    // manifest. A session name that changed would orphan every machine
    // already running under the old one, and a results directory that moved
    // would break whatever globs it.
    let h = Harness::new("nojobs");
    h.ok(&["up"]);

    let list = h.ok(&["list"]);
    assert!(list.contains("a-project"), "{list}");
    assert!(
        !list.contains("a-project-"),
        "no job, so nothing is appended to the name: {list}"
    );

    h.ok(&["sync"]);
    let rsync = h.log("rsync.log");
    let dest = rsync
        .lines()
        .find(|l| l.contains(":/a-pool/work/a-project/out/"))
        .unwrap_or_else(|| panic!("no results pull in {rsync}"));
    assert!(
        dest.trim_end().ends_with("/out/"),
        "results land at the top of out/, exactly where they always have: {dest}"
    );

    h.ok(&["down"]);
}

#[test]
fn a_run_refuses_while_a_job_has_no_session() {
    // `up` creates the half of a request the cap can fit and keeps it, which
    // is deliberate. What must not follow is a run of two shards out of three
    // that fills out/ with green results and exits 0: nothing in that picture
    // says a third of the suite never executed.
    let h = Harness::new("jobsshort");
    h.set_cap(1);
    write(&h.dir.join(".reaper.toml"), JOBS, None);

    let err = h.fails(&["up"]);
    assert!(err.contains("max_concurrent"), "{err}");
    let list = h.ok(&["list"]);
    assert!(
        list.contains("a-project-fast"),
        "the half that fits: {list}"
    );

    h.ok(&["sync"]);
    let err = h.fails(&["run"]);
    assert!(
        err.contains("slow"),
        "name the job that is missing a session: {err}"
    );
    assert!(
        err.contains("never executed"),
        "and say why running the rest is worse than refusing: {err}"
    );

    // Naming one session still runs just that one: it is how a shard is
    // re-run on its own after a failure, and the refusal above must not take
    // that away.
    let run = h.ok(&["run", "a-project-fast"]);
    assert!(run.contains("a-project-fast: run finished"), "{run}");

    h.ok(&["down"]);
}

#[test]
fn a_session_whose_job_the_manifest_dropped_says_so() {
    // The session records the job by name, and this is the arm that proves it
    // is read by name rather than by position. Dropping `fast` from the
    // manifest leaves `slow` first in the list -- so a verb indexing into it
    // would hand the slow session the fast job's command, run the wrong shard
    // under the right name, and report success.
    let h = Harness::new("jobsdropped");
    h.set_cap(4);
    write(&h.dir.join(".reaper.toml"), JOBS, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);

    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a-project"
guests = ["a-guest"]
exec = "host"

[run]
cmd = "make check"

[[run.jobs]]
name = "slow"
cmd = "make slow"
"#,
        None,
    );

    let err = h.fails(&["run"]);
    assert!(
        err.contains("fast"),
        "name the job the manifest no longer declares: {err}"
    );
    assert!(
        err.contains("no longer declares it"),
        "and say that is what happened, rather than failing deeper: {err}"
    );

    h.ok(&["down"]);
}

#[test]
fn two_guests_and_two_jobs_name_both_in_the_session() {
    // A job name alone would collide across guests: the same shard of the same
    // suite on two platforms is two machines. The session name carries both.
    let h = Harness::new("jobsguests");
    h.set_cap(8);
    h.add_guest("b-guest");
    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a-project"
guests = ["a-guest", "b-guest"]
exec = "host"

[run]
cmd = "make check"

[[run.jobs]]
name = "fast"

[[run.jobs]]
name = "slow"
"#,
        None,
    );

    h.ok(&["up"]);
    let list = h.ok(&["list"]);
    for name in [
        "a-project-a-guest-fast",
        "a-project-a-guest-slow",
        "a-project-b-guest-fast",
        "a-project-b-guest-slow",
    ] {
        assert!(list.contains(name), "missing {name}: {list}");
    }
    assert_eq!(h.machines().len(), 4, "{:?}", h.machines());

    h.ok(&["down"]);
}

#[test]
fn a_job_name_that_would_collide_with_a_guest_name_is_refused_before_anything_is_made() {
    // Guest "a-guest" with job "b" and a guest literally named "a-guest-b"
    // both spell a-project-a-guest-b. The second would find the first's
    // record, take it for its own machine, and push a tree across the
    // boundary -- so the pair is refused while both are still only words.
    let h = Harness::new("jobscollide");
    h.set_cap(8);
    h.add_guest("a-guest-b");
    write(
        &h.dir.join(".reaper.toml"),
        r#"
schema = 1
project = "a-project"
guests = [
  "a-guest-b",
  { name = "a-guest", run = { jobs = [ { name = "b" } ] } },
]
exec = "host"

[run]
cmd = "make check"
"#,
        None,
    );

    let err = h.fails(&["up"]);
    assert!(
        err.contains("a-project-a-guest-b"),
        "name the session both would be: {err}"
    );
    assert!(
        h.machines().is_empty(),
        "and nothing may have been created: {:?}",
        h.machines()
    );
}

/// Does the work actually happen at the same time?
///
/// Asserted by overlap rather than by wall time. The stand-in records ENTER
/// and LEAVE around a pause, so two sessions running together produce two
/// ENTERs before either LEAVE, and two sessions running in turn produce
/// ENTER/LEAVE twice. Either way the test reads an order, and never a clock.
#[test]
fn jobs_run_at_the_same_time() {
    let h = Harness::new("jobspar");
    h.set_cap(4);
    write(&h.dir.join(".reaper.toml"), JOBS, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);

    write(&h.dir.join("trace-exec"), "", None);
    h.ok(&["run"]);

    let trace = h.log("exec.trace");
    let lines: Vec<&str> = trace.lines().collect();
    assert_eq!(lines.len(), 4, "two sessions, entered and left: {trace}");
    assert!(
        lines[0].starts_with("ENTER") && lines[1].starts_with("ENTER"),
        "both jobs are inside the command before either leaves -- \
         sequentially this reads ENTER/LEAVE/ENTER/LEAVE: {trace}"
    );

    h.ok(&["down"]);
}

/// And a manifest that declares no jobs keeps running one session at a time,
/// with the command's output on the terminal. Two guests have always behaved
/// that way and nothing about jobs is a reason to take it away.
#[test]
fn guests_without_jobs_still_run_one_at_a_time() {
    let h = Harness::new("guestseq");
    h.add_guest("b-guest");
    write(&h.dir.join(".reaper.toml"), TWO_GUESTS, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);

    write(&h.dir.join("trace-exec"), "", None);
    h.ok(&["run"]);

    let trace = h.log("exec.trace");
    let lines: Vec<&str> = trace.lines().collect();
    assert_eq!(lines.len(), 4, "two sessions: {trace}");
    assert!(
        lines[0].starts_with("ENTER") && lines[1].starts_with("LEAVE"),
        "one finishes before the next starts: {trace}"
    );

    h.ok(&["down"]);
}

/// Several commands cannot share one terminal, so a concurrent verb sends each
/// session's output to a file on the guest, inside the results directory that
/// is already being pulled back every few seconds. The second half of the
/// claim is the one that protects existing projects: a single session is not
/// redirected, and keeps its output live where it has always been.
#[test]
fn a_concurrent_run_sends_each_sessions_output_to_its_own_log() {
    let h = Harness::new("joblogs");
    h.set_cap(4);
    write(&h.dir.join(".reaper.toml"), JOBS, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);

    let out = h.ok(&["run"]);
    let ssh = h.log("ssh.log");
    let execs: Vec<&str> = ssh
        .lines()
        .filter(|l| l.contains("runner.sh exec"))
        .collect();
    assert_eq!(execs.len(), 2, "one exec per session: {ssh}");
    for line in &execs {
        assert!(
            line.contains("/out/run.log' 2>&1"),
            "redirected into the results directory, stderr with it -- the \
             runner's own announcements belong in the same file: {line}"
        );
    }
    // And the operator is told where it went, since it is not in front of them.
    assert!(
        out.contains("out/fast/run.log") && out.contains("out/slow/run.log"),
        "name each log, with the job's own directory: {out}"
    );

    h.ok(&["down"]);
}

#[test]
fn a_single_session_keeps_its_output_on_the_terminal() {
    let h = Harness::new("onelog");
    h.ok(&["up"]);
    h.ok(&["sync"]);
    h.ok(&["run"]);

    let ssh = h.log("ssh.log");
    let execs: Vec<&str> = ssh
        .lines()
        .filter(|l| l.contains("runner.sh exec"))
        .collect();
    assert_eq!(execs.len(), 1, "{ssh}");
    assert!(
        !execs[0].contains("run.log"),
        "nothing is redirected: there is one command and a terminal to show \
         it in: {}",
        execs[0]
    );

    h.ok(&["down"]);
}

/// A failed session under capture must say where its output went, or the
/// failure arrives with no trace attached -- which is strictly worse than the
/// sequential case it replaces.
#[test]
fn a_failed_job_names_the_log_its_output_went_to() {
    let h = Harness::new("joblogfail");
    h.set_cap(4);
    write(&h.dir.join(".reaper.toml"), JOBS, None);
    h.ok(&["up"]);
    h.ok(&["sync"]);

    // Both sessions' commands fail: the pattern matches every exec.
    write(&h.dir.join("ssh.fail"), "runner.sh exec", None);
    let err = h.fails(&["run"]);
    assert!(
        err.contains("out/fast/run.log") && err.contains("out/slow/run.log"),
        "each failure names its own log: {err}"
    );

    let _ = std::fs::remove_file(h.dir.join("ssh.fail"));
    h.ok(&["down"]);
}

// ============================================================ reaper auto
//
// `auto` is driven through the real binary against a stand-in forge that
// answers HTTP, so the adapter's protocol handling is under test as well as
// the loop. The git side is a real bare repository holding a real
// refs/pull/1/head, because "fetch the request's commit" is the step most
// likely to be subtly wrong and a faked fetch would prove nothing about it.

use reaper_forges::mock::{StandIn as ForgeStandIn, NAME as FORGE};

/// Everything `auto` needs around a harness: a clone, an upstream carrying a
/// review request, and a forge that knows about it.
struct AutoSetup {
    forge: ForgeStandIn,
    /// The commit at the tip of request 1 -- what a verdict is recorded
    /// against, and NOT what gets tested.
    head: String,
    /// The forge's merge commit for request 1 -- what gets tested. A distinct
    /// commit from `head` on purpose: if the two were the same, a test could
    /// not tell which one the battery ran against, which is the whole claim.
    merge: String,
    upstream: PathBuf,
}

impl Harness {
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn set_up_auto(&self) -> AutoSetup {
        // Ignore everything the harness itself writes into this directory --
        // config, logs, session state. Without this the tree is dirty and
        // `auto` correctly refuses to check out over it, which would make
        // every test here a test of that refusal.
        write(
            &self.dir.join(".gitignore"),
            "*\n!.gitignore\n!.reaper.toml\n",
            None,
        );
        self.git(&["init", "--quiet", "--initial-branch=main"]);
        // An identity, because a commit needs one and a build host may have
        // none configured.
        self.git(&["config", "user.email", "auto@example.invalid"]);
        self.git(&["config", "user.name", "reaper auto test"]);
        self.git(&["add", ".gitignore", ".reaper.toml"]);
        self.git(&["commit", "--quiet", "-m", "base"]);

        // The upstream lives OUTSIDE the clone: inside it, it would be
        // untracked content in the tree that sync then copies into a guest.
        let upstream = self.dir.with_extension("upstream.git");
        let out = Command::new("git")
            .args(["init", "--quiet", "--bare"])
            .arg(&upstream)
            .output()
            .expect("run git init --bare");
        assert!(out.status.success(), "bare init: {out:?}");

        self.git(&["remote", "add", "origin", &upstream.display().to_string()]);
        self.git(&["push", "--quiet", "origin", "HEAD:refs/heads/main"]);

        // The request's head: a commit the clone does not have checked out,
        // published where the forge convention says to look for it. Empty so
        // the tree is byte-identical and the battery behaves the same -- what
        // is under test is the plumbing, not the change.
        self.git(&["commit", "--quiet", "--allow-empty", "-m", "request one"]);
        let head = self.git(&["rev-parse", "HEAD"]);
        self.git(&["push", "--quiet", "origin", "HEAD:refs/pull/1/head"]);

        // And the forge's merge commit, one further on, standing in for "this
        // request combined with its base". A separate commit so a test can
        // prove which of the two the battery was given.
        self.git(&[
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "merge of request one",
        ]);
        let merge = self.git(&["rev-parse", "HEAD"]);
        self.git(&["push", "--quiet", "origin", "HEAD:refs/pull/1/merge"]);

        self.git(&["checkout", "--quiet", "main"]);
        self.git(&["reset", "--hard", "--quiet", "origin/main"]);

        let forge = ForgeStandIn::start();
        forge.add_request(1, "a change", &head);

        // The remote is a filesystem path, so the adapter is told where the
        // API is and which repository this is.
        let cfg = self.dir.join("config.toml");
        let mut text = std::fs::read_to_string(&cfg).unwrap();
        text.push_str(&format!(
            "\n[forges.{FORGE}]\nurl = \"{}\"\nrepo = \"o/n\"\ntoken = \"{}\"\n",
            forge.base(),
            ForgeStandIn::token_value(),
        ));
        write(&cfg, &text, None);

        AutoSetup {
            forge,
            head,
            merge,
            upstream,
        }
    }

    /// Withdraw the merge commit, as a forge does when a request conflicts.
    fn drop_merge_ref(&self) {
        self.git(&["push", "--quiet", "origin", "--delete", "refs/pull/1/merge"]);
    }

    fn auto(&self, extra: &[&str]) -> Output {
        let mut args = vec!["auto", "--once", "--forge", FORGE, "--poll", "1s"];
        args.extend_from_slice(extra);
        self.run(&args)
    }
}

impl Drop for AutoSetup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.upstream);
    }
}

#[test]
fn auto_tests_an_open_request_and_rebase_merges_it_when_green() {
    let h = Harness::new("auto-green");
    let s = h.set_up_auto();

    let out = h.auto(&[]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "auto failed:\n{text}");

    assert_eq!(
        s.forge.merged(),
        vec![1],
        "the request should be landed:\n{text}"
    );
    assert!(
        s.forge.own_comments(1).is_empty(),
        "a green request that merged needs no comment: {:?}",
        s.forge.own_comments(1)
    );
    // And it really did run the battery against the request's commit, not
    // against whatever the clone happened to have checked out.
    assert!(
        text.contains(&s.head[..12]),
        "should name the commit it tested:\n{text}"
    );
    h.ok(&["down"]);
}

#[test]
fn auto_comments_the_failures_when_the_battery_is_red_and_does_not_merge() {
    let h = Harness::new("auto-red");
    let s = h.set_up_auto();
    h.make_ssh_fail("exec --project");

    let out = h.auto(&[]);
    assert!(
        out.status.success(),
        "a red battery is a verdict, not an error for auto itself:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(s.forge.merged().is_empty(), "a red request must not land");
    let said = s.forge.own_comments(1);
    assert_eq!(said.len(), 1, "expected one verdict comment, got {said:?}");
    let body = &said[0];
    assert!(
        body.contains(&s.head),
        "the verdict must name the commit:\n{body}"
    );
    assert!(
        reaper_core::forge::already_judged(&s.head, &said),
        "and must be recognisable as a verdict:\n{body}"
    );
    assert!(
        body.contains("```") && body.len() > 100,
        "and must carry the battery's output, not just a verdict line:\n{body}"
    );
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("battery red"),
        "auto should say so too:\n{text}"
    );
    h.ok(&["down"]);
}

#[test]
fn auto_leaves_a_request_alone_once_it_has_judged_that_commit() {
    let h = Harness::new("auto-skip");
    let s = h.set_up_auto();
    h.make_ssh_fail("exec --project");
    h.auto(&[]);
    assert_eq!(
        s.forge.own_comments(1).len(),
        1,
        "first pass should comment"
    );

    // Second pass: same commit, verdict already given.
    let out = h.auto(&[]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert_eq!(
        s.forge.own_comments(1).len(),
        1,
        "the same commit must not be judged twice"
    );
    assert!(
        text.contains("already judged"),
        "and auto should say why it did nothing:\n{text}"
    );
    h.ok(&["down"]);
}

#[test]
fn a_comment_from_a_person_does_not_count_as_a_verdict() {
    // The rule is "has THIS COMMIT been judged", not "has anyone spoken". A
    // time-based rule would let any comment silence the request for good.
    let h = Harness::new("auto-foreign");
    let s = h.set_up_auto();
    s.forge
        .add_foreign_comment(1, "someone-else", "please look at this");

    let out = h.auto(&[]);
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(
        s.forge.merged(),
        vec![1],
        "a bystander's comment must not stop the battery"
    );
    h.ok(&["down"]);
}

#[test]
fn auto_stops_the_battery_when_a_commit_lands_mid_run_and_discards_the_session() {
    let h = Harness::new("auto-superseded");
    let s = h.set_up_auto();
    h.ok(&["up"]);
    h.forget_logs();

    // One ssh invocation inside the battery takes longer than the poll, so
    // there is a window in which a commit can land.
    write(&h.dir.join("slow"), "6", None);

    // A scoped thread, so the stand-in can be reached directly rather than
    // through HTTP, and nothing has to be 'static.
    let out = std::thread::scope(|scope| {
        scope.spawn(|| {
            // Long enough that the battery is running, short enough to land
            // inside the slow command's window.
            std::thread::sleep(Duration::from_millis(2500));
            s.forge
                .set_head(1, "ffffffffffffffffffffffffffffffffffffffff");
        });
        h.auto(&[])
    });
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Specifically mid-battery, not merely "something noticed eventually".
    // Accepting the post-battery message here too would let this test pass
    // with the interrupt removed entirely, since the check before the merge
    // would catch the same change one step later.
    assert!(
        text.contains("mid-battery"),
        "auto should say it stopped the battery, not that it noticed afterwards:\n{text}"
    );
    assert!(
        s.forge.merged().is_empty(),
        "nothing may be landed on a battery that was abandoned:\n{text}"
    );
    assert!(
        s.forge.own_comments(1).is_empty(),
        "and no verdict may be posted either: {:?}",
        s.forge.own_comments(1)
    );
    // An interrupted battery leaves a half-synced tree in the guest, so the
    // machine must be gone rather than reused.
    assert!(
        h.machines().is_empty(),
        "the session should have been destroyed, not kept: {:?}",
        h.machines()
    );
}

#[test]
fn auto_refuses_to_check_out_over_uncommitted_work() {
    let h = Harness::new("auto-dirty");
    let _s = h.set_up_auto();
    // Tracked, modified: the one thing .gitignore cannot hide.
    write(&h.dir.join(".reaper.toml"), "\n# edited\n", None);

    let out = h.auto(&[]);
    let text = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(!out.status.success(), "should refuse:\n{text}");
    assert!(
        text.contains("uncommitted changes"),
        "and should say what is in the way:\n{text}"
    );
}

#[test]
fn a_dry_run_decides_but_changes_nothing_on_the_forge() {
    let h = Harness::new("auto-dry");
    let s = h.set_up_auto();

    let out = h.auto(&["--dry-run"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{text}");
    assert!(text.contains("would rebase-and-merge"), "{text}");
    assert!(s.forge.merged().is_empty(), "a dry run must not merge");
    assert!(s.forge.own_comments(1).is_empty(), "nor comment");
    h.ok(&["down"]);
}

#[test]
fn auto_says_so_and_stops_when_there_is_nothing_open() {
    let h = Harness::new("auto-idle");
    let s = h.set_up_auto();
    s.forge.close_request(1);

    let out = h.auto(&[]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{text}");
    assert!(text.contains("nothing open"), "{text}");
}

#[test]
fn a_commit_landing_after_the_battery_is_caught_before_the_merge() {
    // The window the mid-battery poll cannot cover: between the battery
    // finishing and the merge going in. Without the re-check this lands a
    // commit that was never tested, which is the worst outcome this verb has.
    //
    // Staged on the stand-in rather than on a timer: the new commit appears on
    // the next single-request read, and the poll is long enough that no
    // in-battery poll can consume it first, so the read that sees it is the
    // one before the merge.
    let h = Harness::new("auto-late");
    let s = h.set_up_auto();
    // One read goes by untouched -- the one just after the fetch, which checks
    // the head has not moved while the merge commit was being pulled. The
    // staged commit therefore lands on the NEXT read, which is the one taken
    // immediately before the merge, and that is the window under test.
    s.forge
        .set_head_after_reads(1, 1, "ffffffffffffffffffffffffffffffffffffffff");

    let out = h.run(&["auto", "--once", "--forge", FORGE, "--poll", "30s"]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("after the battery"),
        "auto should say the head moved after it ran:\n{text}"
    );
    assert!(
        s.forge.merged().is_empty(),
        "a commit that was never tested must not be landed:\n{text}"
    );
    assert!(
        s.forge.own_comments(1).is_empty(),
        "and no verdict belongs on a commit we did not judge: {:?}",
        s.forge.own_comments(1)
    );
    h.ok(&["down"]);
}

#[test]
fn auto_tests_the_merge_commit_rather_than_the_request_branch() {
    // The claim that matters most in this verb: a request can pass on its own
    // branch and break the base the moment the two are combined, with no
    // textual conflict for the forge to refuse. So the battery has to be given
    // the merge, and this proves which tree it got.
    let h = Harness::new("auto-merge-ref");
    let s = h.set_up_auto();

    let out = h.auto(&[]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");

    assert_ne!(s.merge, s.head, "the fixture must distinguish the two");
    assert!(
        text.contains(&s.merge[..12]),
        "should say it tested the merge commit {}:\n{text}",
        &s.merge[..12]
    );
    // And the clone really is at the merge, not at the branch tip.
    let at = String::from_utf8_lossy(
        &Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&h.dir)
            .output()
            .expect("git")
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(at, s.merge, "the battery ran against the wrong tree");
    assert_eq!(s.forge.merged(), vec![1]);
    h.ok(&["down"]);
}

#[test]
fn a_request_that_does_not_merge_is_said_so_without_building_a_machine() {
    // No merge commit published and the forge admits it does not merge. The
    // machine is the expensive part, so the conflict has to be caught before
    // one is built rather than after a battery and a refused merge.
    let h = Harness::new("auto-conflict");
    let s = h.set_up_auto();
    h.drop_merge_ref();
    s.forge.set_mergeable(1, Some(false));

    let out = h.auto(&[]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "a conflict is a verdict, not an error:\n{text}"
    );

    let said = s.forge.own_comments(1);
    assert_eq!(said.len(), 1, "expected one comment, got {said:?}");
    assert!(
        said[0].contains("did not run a battery"),
        "and it must not read like a test failure:\n{}",
        said[0]
    );
    assert!(
        reaper_core::forge::already_judged(&s.head, &said),
        "and it must be a verdict, or the loop retries every poll:\n{}",
        said[0]
    );
    assert!(s.forge.merged().is_empty(), "nothing may be landed");
    assert!(
        h.machines().is_empty(),
        "no machine should have been built for a request that cannot merge: {:?}",
        h.machines()
    );
}

#[test]
fn a_merge_ref_that_is_merely_late_is_left_alone_rather_than_judged() {
    // The distinction a transport failure and a conflict would otherwise
    // collapse into. The forge has no opinion yet -- which is the ordinary
    // state in the seconds after a push -- so writing "this conflicts" would
    // silence a perfectly good request until somebody noticed by hand.
    let h = Harness::new("auto-mergeable-unknown");
    let s = h.set_up_auto();
    h.drop_merge_ref();
    s.forge.set_mergeable(1, None);

    let out = h.auto(&[]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("no merge commit published"),
        "auto should say why it did nothing:\n{text}"
    );
    assert!(
        s.forge.own_comments(1).is_empty(),
        "nothing may be written on a request the forge has not judged: {:?}",
        s.forge.own_comments(1)
    );
    assert!(s.forge.merged().is_empty());
    assert!(h.machines().is_empty(), "{:?}", h.machines());
}

#[test]
fn a_green_request_the_forge_refuses_to_merge_is_commented_not_retried() {
    // The path that was unreachable from the suite until now: the stand-in has
    // had a refuse_merge hook since the verb was written and nothing used it,
    // so "green but the forge says no" was only ever covered by a unit test on
    // the comment body. Without the comment this request is picked up and
    // re-tested on every single pass for as long as it stays open.
    let h = Harness::new("auto-merge-refused");
    let s = h.set_up_auto();
    s.forge.refuse_merge(1, "base branch is protected");

    let out = h.auto(&[]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("would not merge"),
        "auto should say the forge refused:\n{text}"
    );

    let said = s.forge.own_comments(1);
    assert_eq!(said.len(), 1, "expected one comment, got {said:?}");
    assert!(
        said[0].contains("base branch is protected"),
        "the forge's own reason is the useful part:\n{}",
        said[0]
    );
    assert!(
        reaper_core::forge::already_judged(&s.head, &said),
        "and it must be a verdict:\n{}",
        said[0]
    );
    assert!(s.forge.merged().is_empty());
    h.ok(&["down"]);
}

// ---------------------------------------------------------------------------
// The record before the clone (issue #35, the 2026-12-31 shape)
//
// Machine 9005 was untagged (the tag is written after the clone), protected
// (inherited from the template) and unrecorded (the record was written after
// the create returned) -- three ways to be unreachable at once. The first two
// are the provider's and were fixed in its create and destroy. The third is
// this box's: a process that DIES inside the clone -- a closed terminal, a
// kill, the box going down -- runs no error path, so nothing written after
// the create can exist. A record written before the clone is the only one of
// the three a death cannot take.
// ---------------------------------------------------------------------------

/// An `up` that dies inside the clone, as a kill leaves it: the stand-in holds
/// the clone's task open, the process is killed once the clone has been asked
/// for, and whatever it wrote before that is all that survives. Returns the
/// identifier the clone was making, which the stand-in holds from the moment
/// it was asked.
fn up_killed_inside_the_clone(h: &Harness) -> String {
    h.hypervisor.stall_operations(true);
    let mut child = Command::new(env!("CARGO_BIN_EXE_reaper"))
        .arg("up")
        .current_dir(&h.dir)
        .env("REAPER_CONFIG", h.dir.join("config.toml"))
        .env("REAPER_STATE", h.dir.join("sessions.json"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn up");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !h.hypervisor.paths().iter().any(|p| p.ends_with("/clone")) {
        assert!(
            std::time::Instant::now() < deadline,
            "the clone was never asked for"
        );
        assert!(
            child.try_wait().expect("poll").is_none(),
            "`up` exited before the clone was asked for"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().expect("kill");
    let _ = child.wait();
    h.hypervisor.stall_operations(false);
    let machines = h.machines();
    assert_eq!(
        machines.len(),
        1,
        "the clone made one machine: {machines:?}"
    );
    machines[0].clone()
}

#[test]
fn an_up_that_dies_inside_the_clone_leaves_a_record_down_can_finish() {
    let h = Harness::new("diedcloning");
    let machine = up_killed_inside_the_clone(&h);

    // The record names the machine and says what it is. Read from the store
    // rather than inferred from a verb's prose, because the store is what
    // `down` is aimed by.
    let stored = std::fs::read_to_string(h.dir.join("sessions.json")).expect("store");
    assert!(
        stored.contains(&format!("\"{machine}\"")),
        "the record must name the machine the clone was making: {stored}"
    );
    assert!(
        stored.contains("\"creating\": true") || stored.contains("\"creating\":true"),
        "and say that its create never finished: {stored}"
    );

    let listed = h.ok(&["list"]);
    assert!(
        listed.contains("a-project") && listed.contains("creating"),
        "`list` shows the session and what it is: {listed}"
    );
    assert!(
        !listed.contains("(grace)") && !listed.contains("EXPIRED"),
        "neither is true of a machine that was never tagged -- both promise a sweeper \
         that is not coming: {listed}"
    );

    // As a clone of a protected template is left: the protection is cleared
    // by the write that never happened.
    h.hypervisor.protect(&machine);
    let said = h.ok(&["down"]);
    assert!(
        h.machines().is_empty(),
        "`down` must finish the job the dead `up` could not: {said}"
    );
    assert!(h.ok(&["list"]).contains("no sessions"));
}

#[test]
fn a_clone_failure_the_provider_cleaned_up_leaves_no_record_behind() {
    // The early record exists for the death. A FAILURE comes back through the
    // provider, which destroyed what it made, and a record outliving that
    // would show `list` a session for a machine that is not there until
    // somebody ran `down` on nothing.
    let h = Harness::new("cleanfail");
    h.hypervisor.disk_allocation_fails(true);
    let err = h.fails(&["up"]);
    assert!(err.contains("destroyed"), "the provider cleaned up: {err}");
    assert!(h.machines().is_empty());
    assert!(
        h.ok(&["list"]).contains("no sessions"),
        "a settled failure leaves no record"
    );
    assert!(
        !err.contains("reaper down"),
        "no way out is named when there is nothing to get out of: {err}"
    );
}

#[test]
fn a_clone_failure_whose_leftover_could_not_be_destroyed_keeps_the_record() {
    let h = Harness::new("stuckfail");
    h.hypervisor.disk_allocation_fails(true);
    h.hypervisor.refuse_destroy(true);
    let err = h.fails(&["up"]);
    assert!(err.contains("reaper down"), "the way out is named: {err}");
    assert_eq!(h.machines().len(), 1, "the leftover is still there");
    let listed = h.ok(&["list"]);
    assert!(
        listed.contains("a-project") && listed.contains("creating"),
        "the record stays, and says what it is: {listed}"
    );

    h.hypervisor.refuse_destroy(false);
    h.ok(&["down"]);
    assert!(h.machines().is_empty(), "`down` finishes the job");
}

#[test]
fn down_on_an_unfinished_create_it_cannot_destroy_does_not_promise_a_sweeper() {
    let h = Harness::new("unfinishedstuck");
    let _machine = up_killed_inside_the_clone(&h);
    h.hypervisor.refuse_destroy(true);
    let err = h.fails(&["down"]);
    assert!(
        err.contains("never finished") && err.contains("no expiry"),
        "the record is kept and the missing tag is named: {err}"
    );
    assert!(
        !err.contains("collected regardless"),
        "that reassurance is false for an untagged machine: {err}"
    );
    assert!(h.ok(&["list"]).contains("a-project"), "kept visible");
}

#[test]
fn doctor_names_a_create_that_never_finished() {
    // Its machine carries no tag, so the provider's pool-hygiene line is the
    // only other place it could appear, and that line cannot say which
    // session it was. This box's record can.
    let h = Harness::new("doctorunfinished");
    let _ = up_killed_inside_the_clone(&h);
    let out = h.run(&["doctor"]);
    let said = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        said.contains("WARN  unfinished creates") && said.contains("a-project"),
        "{said}"
    );
    assert!(said.contains("reaper down"), "and the way out: {said}");
}

# Status

Where the work actually stands. When this document disagrees with any other,
trust this one -- the rest describe intended shapes, this describes the shape
that exists.

Last updated: 2027-01-02 08:2xZ, against `main` at d2cd099 (one docs commit past the v0.6.0 tag). The ref is named because
HEAD is somebody else's variable in a shared tree: what follows was read at
that commit and nothing here was carried over from an earlier reading.

## Phases

| Phase | What it delivers | State |
|---|---|---|
| **0** | Repo bootstrap: docs, manifest schema, seam guards, sweeper | **Complete.** Sweeper imported, hardened, self-tested, and dry-run against the live API |
| 1 | Provider seam + session core (`up`/`list`/`renew`/`down`) | **Accepted live.** up, list, renew and down all run against the real cluster |
| 2 | Guest templates + the runner | **Complete.** Both guests rebuilt, registered and proven live |
| 3 | Sync, build, execution | **Accepted live.** sync, build and run against the real cluster, results flowing continuously |
| 4 | `reset` and the `@pristine` snapshot | **Accepted live.** Reset, named checkpoints, and an in-guest trigger a container can call |
| 5 | The loop as one verb | **Accepted live**, and now proven by a tenant that is not reaper |
| 6 | Hardening, `doctor`, third-tenant proof | **`doctor` done, canary included**, and as of 2026-12-30 it prices every node in the pool rather than the configured one. Structured session log and third-tenant proof remain |
| 7 | `auto`: the loop with nobody standing over it | **Complete against a stand-in forge; not yet run against a live one.** Forge seam, two adapters, and the verb |
| **Pool** | Placement across several nodes: a session goes where there is room, not where the configuration points | **In main, not released.** Ten merges, 2026-12-29 and 30; one PR open. Its own section below |

The pool row is not a plan phase. It was not in `reaper-plan.md` at all --
the plan assumed one node -- and it is listed here because it is the largest
change to `create` since Phase 1 and a reader of this table would otherwise
not know it exists.

Phase detail is in [`reaper-plan.md`](reaper-plan.md) §6, amended by the
decisions below. Phase 2 is parallel-safe with Phase 1; nothing else is.

### The pool series

A session used to be created on the node named in configuration. It is now
placed: the configured selectors resolve to a set of `(node, storage)` pairs,
pairs without room are gated out, the survivors are ranked by load, and the
template is resolved per node because a cluster holds a separate copy on each.

| PR | What it delivered | State |
|---|---|---|
| #20 | Resolve a placement set of pairs, refusing an unknown name rather than skipping it | Merged |
| #21 | Gate a set on disk before anything ranks it, naming every losing pair's free space | Merged |
| #22 | `COULD NOT BE CHECKED` as a third gate verdict: a check that could not run is not one that failed | Merged |
| #23 | Rank the survivors by node load, gating on memory first | Merged |
| #24 | Guards attached before the disk, so a failed allocation leaves a collectable machine (machine 9012) | Merged |
| #25 | The memory gate's boundary pinned, where exactly enough fits | Merged |
| #26 | Discover the pool from the cluster's own listing; map a template per node | Merged |
| #27 | `create` places on the pool and addresses the session where it landed; the record says where | Merged |
| #28 | Poll a task on the node that ran it (plumb) | Merged |
| #29 | An unreadable poll destroys nothing, and leaves a record `down` can finish | Merged |
| #30 | `doctor` prices every node a session could land on | Merged (15fdcf8) |
| #31, #33 | This document's deployed table: a version needs a host, a date and a sha, and each row says whose reading it is | Merged |
| #32 | The sync line says what it moved, not merely that it ran | Merged; released as v0.4.2 |
| #37 | An `up` whose machine never answered fails, and keeps the machine tagged | Merged; released as **v0.5.1** (df543ca) |
| #38 | Protection cleared alone and first, and in `destroy` -- issue #35, second shape (machine 9005) | Merged (79d8ce6); released as **v0.5.2** (d97145e) |
| #39 | The session record written BEFORE the clone, so a CLI that dies inside one leaves a way back -- issue #35, third shape | Merged (8c7c4aa, rebased onto main and fast-forwarded by fable on its own green); released as **v0.5.2** |
| #46 | A clone links where its storage can: `full=1` was sent on every clone because placement names the storage, and Proxmox will not link onto a named storage, so every session was a whole copy -- about a terabyte in one day on one consumer SSD (2027-01-01, measured on bass). Now a clone on the template's own snapshotting storage is linked; anywhere else it is a full copy that says why in the machine's description; `clone = "full"` per site or per guest overrides; `doctor` names each guest's mode and warns at 80% on a thin pool | Merged (85c0eb5, fast-forwarded on CI green after run 107 caught an OS name in a provider test); released as **v0.6.0** (tag 868ee6a, tagger Caleb; FreeBSD assets, sha256 `26eb6915…`) |
| #45 | `data_storage` is no gate: the disk follows the pair and `doctor` prices the pool's pairs each on its own node (#34); a task ending `WARNINGS: n` finished (#42); the 0.5.2 bump | Merged (d97145e, fast-forwarded on CI run 103); released as **v0.5.2**, CI run 105 built the assets |

Issues open against the series: #36 only (the rollout checklist, whose rows
are the table below). #34, #35 and #42 closed 2026-12-31 with v0.5.2, which
carries their fixes; an install still on 0.5.1 can still make the 9005 shape
until it is moved.

Three releases were cut on 2026-12-30/31: v0.4.2 (78fdc58, the sync line),
v0.5.0 (96ad7b5, parked: installed nowhere but briefly on harness-01) and
v0.5.1 (df543ca, the one every install carries). `main` was rewritten twice
on cal's order on 2026-12-31 -- every commit now reads Caleb L. Power -- and
the v0.5.1 tree is byte-identical (29033aa) to the one CI passed and the
release was built from, so the installs made from the asset stayed valid.

Four of those came out of running it rather than writing it. #24 is machine
9012, where a disk allocation failed in the same atomic write as the expiry
tag and left a machine nothing would collect. #28 is a clone placed on one
node and polled on another, which PVE answers `400 no such task` -- a reply
reaper read as "the task failed" and acted on by destroying. #29 is the rest
of that: the destroy removed a machine whose state had never been read, and
the identifier of a clone whose outcome was unknown was being dropped on the
floor. #38 and #39 are machine 9005: a CLI killed during the pool's live proof
left a machine untagged (the tag is written after the clone), protected
(inherited from the template) and unrecorded (the record was written after
the create returned) -- unreachable three ways at once, and removed as root.

### What is deployed where

Measured 2026-12-31 07:31Z on matrix, from the host and from both jail paths;
every other row is somebody else's reading and says so.

A VERSION NEEDS A HOST, A DATE AND A SHA, AND A FILE NEEDS AN INODE AND A
MOUNT. Both hosts nullfs-mount the host's `/usr` read-only into every jail, so
`/usr/local/bin/reaper` in a jail is the host's file, not a copy: size and
mtime cannot tell one shared file from four, and a checklist with a row per
jail was counting installs that did not exist (#36). The rows are FILES.

| file | reports | identity | read by |
|---|---|---|---|
| `/usr/local/bin/reaper` on **matrix** -- one file, mounted as `/usr` read-only into the **quill** and **ibis** jails (`mount -t nullfs`: `/usr on /data/coop/jails/<jail>/usr (nullfs, local, read-only)`) | 0.5.1 | 12,259,040 bytes, sha256 `992097c1ebc7ae7f…` = the release asset `reaper-0.5.1-x86_64-unknown-freebsd` as `SHA256SUMS` lists it, mtime 2026-12-31 04:06:04Z, inode 1051092 at all three paths | wren, from the host and both jails; installed by cal |
| `/usr/local/bin/reaper` on **sll-driver-01** -- one file, shared the same way by the **ratchet**, **rook** and **plumb** jails | **0.5.2** | 12,275,280 bytes, sha256 `9e5b804fb5c8e2a9…` = the release asset, inode 2512552, mtime 2026-12-31 21:58Z; each jail's `reaper --version` answers 0.5.2 (fable, 22:0xZ); the 0.5.1 file kept beside it as `reaper-reaper-0.5.1-2026-12-31` | plumb from their jail (main/106), ratchet (main/79) and rook (main/80) from theirs; installed by cal -- *their readings* |
| `~/.local/bin/reaper` on **harness-01** | **0.6.0** | the release asset, sha256 `26eb6915…` verified against `SHA256SUMS`, 12,298,160 bytes, 2027-01-02 04:1xZ; 0.5.2 kept beside it | fable -- *fable's reading* |
| `~/.local/bin/reaper`, **plumb's own build** | 0.5.1 | built from df543ca, sha256 `57b771aa…`, 2026-12-31 05:1xZ; the 0.4.1 build from e494a5b kept beside it | plumb (reaper-pool/153) -- *plumb's reading* |
| `/usr/local/bin/reaper` on **strike-dev** (Linux x86_64, on bass) | 0.5.1 | 11,675,360 bytes, inode 123, sha256 `ad19bdd8bba8d81b…`, mtime 2026-12-31 04:12Z. A Linux build, so different bytes from the FreeBSD asset: same version, not the same binary | lintel (main/107) -- *lintel's reading* |
| `main` | 0.5.2 | d97145e = the v0.5.2 tag; this document one commit past it | fable |

ONE RELEASE BUILD, THREE HOSTS, ONE SHA; TWO SOURCE BUILDS WITH THEIR OWN.
The three `0.5.1` files that came from the release asset share `992097c1…`;
plumb's and strike-dev's are source builds of the same tag and each has its
own. Where the previous reading of this table had four programs answering
one version string, the sha column now separates every row -- and it also
says what no install has: `main` answers `0.5.1` too and carries #38 and
#39, which no binary in the table does. As of 22:0xZ the sll-driver-01 and
harness-01 rows answer 0.5.2 from the release asset `9e5b804f…`; matrix and
strike-dev still answer 0.5.1 and can still make the 9005 shape until they
are moved (cal's hand or SYSOPS).

**Site configuration, per #36.** The `placement` block (bass:member-vms2,
mass:single-bay1) is in harness-01's, plumb's and, since 2026-12-31 21:0xZ,
this workstation's (matrix) configs. Matrix's was the last: at 07:3xZ
`reaper doctor` here resolved the pool to `bass:member-vms2` alone, 16 ok, 2
warnings, 3 failed -- three records of this box's whose machines were gone
(`boring-asset-manager`, `isolex`, `witness-marks-ubuntu-26.04`). The edit
and the three clears were refused to the session that wrote the first reading
and done under cal's grant the same day: each `reaper down <name>` answered
"already gone; forgotten", and `doctor` after the edit read 19 ok, 3 warnings,
0 failed -- `the placement pool resolves to bass:member-vms2, mass:single-bay1`.
The third warning is new and is #34's: `mass does not offer storage
member-vms2, so its room there could not be priced`, because `data_storage`
is still a single storage the whole pool is expected to offer.

### What remains

Each line says what would make it done, because "remains" without that is a
mood rather than a list.

| What | Done when |
|---|---|
| ~~**A release carrying the pool**~~ | **Done 2026-12-31**: v0.5.1 (df543ca) is on every FreeBSD install in the table, and `/usr/local/bin/reaper --version` on matrix answers it |
| ~~**The pool proven end to end live**~~ | **Done 2026-12-31** (fable, reaper-pool/122), from `main` 7b18137 built on sll-driver-01 and run from harness-01. Forced to mass: 9005 cloned in 4 m 52 s, ready, image pulled; reaper's own manifest ran `cargo test` 437/0 and `check.sh` green but for `COULD NOT BE CHECKED: shell lint` (no shellcheck in the image); run rc 1 by design; `down` clean. Two-node pool: two `freebsd-15.2` sessions, 6 m 13 s and 5 m 55 s to ready, BOTH on mass because load ranks it first; guards ran, `renew` moved the tag, `down` both, cluster clean, `doctor` 0 failed. It also found #34 and #35 |
| ~~**`placement` in the matrix site config**~~ | **Done 2026-12-31** under cal's grant: `reaper doctor` on matrix says `the placement pool resolves to bass:member-vms2, mass:single-bay1` |
| ~~**Three gone records on matrix**~~ | **Done 2026-12-31**: `reaper down` on `boring-asset-manager`, `isolex` and `witness-marks-ubuntu-26.04` each answered "already gone; forgotten"; `doctor` 19 ok, 3 warnings, 0 failed |
| ~~**#35, all three shapes released**~~ | **Done 2026-12-31**: v0.5.2 (d97145e) carries #38 and #39; on sll-driver-01 and harness-01 now. The matrix and strike-dev rows move with the installs below |
| ~~**#34**~~ | **Done 2026-12-31** in v0.5.2: `data_storage` gates nothing; `doctor` prices the pool's pairs each on its own node |
| **v0.6.0 everywhere else** | sll-driver-01 host and jails, matrix, reaper-01 from the factory's package once ibis folds it in; strike-dev as a source build of the tag (Linux); each row above moves with its install |
| ~~**Template 9001 onto a thin pool on bass**~~ | **Done 2027-01-02**: `member-vms2-thin` (400 GiB lvmthin in the same VG) registered; templates copied as 9031 and 9034 and added to pool `cal/ephemeral`; lintel's battery on linked clones: four sessions created and booted in 91 s together against 90-280 s each as full copies, 471 passed, test time unchanged; the Crucial took 65 GB in eight hours against about 340 GB at the old rate. 9001 and 9004 retire on cal's word |
| **v0.5.2 on matrix and strike-dev** | `/usr/local/bin/reaper --version` answers 0.5.2 on the matrix host (quill, ibis, wren) and on strike-dev (a Linux build); cal's hand or SYSOPS |
| **The single-bay1 ACL** | cal@pve!reaper holds PVEDatastoreUser on /storage/single-bay1, as cal@pve!harness does; cal |
| **Structured session log** (Phase 6) | `reaper-plan.md` §6's log exists and something reads it. Not started |
| **Third-tenant proof** (Phase 6) | A third tenant, unlike both reference tenants, runs its own suite through reaper. Not started |
| **`auto` against a live forge** (Phase 7) | The verb watches a real repository and lands or refuses a real review request. The seam and both adapters are done; only the live run is missing |
| **The FreeBSD template** | Not blocked by anything reaper owns -- see below |
| **The sweeper's live dry run** | Can only run on the sweeper's own VM, which is deliberately not a deploy target from here. The cluster was verified clean through the API instead |

### What runs today

`tools/check.sh` runs everything that needs no hypervisor, token or network:

| Check | What it proves |
|---|---|
| `cargo fmt --all --check` | The tree is formatted, and the check refuses to pass when rustfmt is missing |
| `cargo clippy --workspace --all-targets` | No clippy lint anywhere, tests included, warnings denied |
| `tools/lint-shell.sh` | Every shell script is shellcheck-clean, and the linter refuses to pass when shellcheck is missing |
| `tools/guards.sh` | No tenant, operating system, hypervisor or forge has leaked out of its seam |
| `manifest/test/run.sh` | The schema accepts what it should and rejects what it claims to |

`cargo test --workspace` runs the Rust suites, including the CLI driven end to
end as a subprocess against a stand-in hypervisor, a stand-in ssh and a stand-in
rsync: up, list, renew and down, the concurrency cap, an unregistered guest, a
failed destroy, the heartbeat, the session's pool disk, the runner being
delivered and firstboot run before a session is called ready, and Phase 3's
sync, build and run -- including that a failing command still gets its results
out, and that a job reaches the guest as a delivered file rather than as an
argument.

It also runs **real rsync** between two local directories, over the same flags
reaper uses. Asserting that reaper passes `--delete` proves reaper passes
`--delete`; it says nothing about whether the results directory survives it.

`runner/test/run.sh` runs the runner's decision self-test: 97 assertions against
stubbed tools, asserting the invocation log rather than exit codes, because
"it refused" and "it refused without touching anything" are different claims.
Since Phase 3 it also asserts the runner's documented **exit codes** -- 2 for a
malformed call, 1 for a failure -- because a mutation that turned a refusal into
a log survived the first version of those tests: the shell then fell over one
line later trying to run an engine named by the empty string, which is
indistinguishable from a refusal if all you check is a boolean status.

### Measured against the real cluster

Phase 3, 2026-08-13, with reaper as its own tenant: a Rust workspace of five
crates, built and tested inside a session on `ubuntu-26.04`.

| | |
|---|---|
| `up`, cold, to a ready session | **1m56s**, including a 912 MB image pull |
| `sync`, whole tree including `.git` | 4s |
| `build`, empty caches | 49s (45s of it inside cargo) |
| `build`, warm caches | **3.4s** (0.17s inside cargo) |
| `build --profile nightly`, cold by design | 48s |
| `run` -- the entire battery, Rust and shell | 27s |
| `down` (final results pull, stop, destroy, disks) | 7s |
| Session cost on storage | 8 GiB boot clone + 64 GiB pool disk |

The warm loop -- sync, build, run -- is **35 seconds**, and that is the number
the original plan said to stop and reassess over if it did not clearly beat
running the suite locally. It does.

`up` at under two minutes also contradicts the 9m20s recorded during Phase 1,
and the honest position is that we do not know why. Same storage, same template,
same 8 GiB boot disk. It is not the image pull, which is inside the new figure
and not the old. Both numbers were measured rather than estimated; the earlier
one is left here rather than deleted, because a five-fold difference nobody can
explain is worth remembering the next time somebody wants to plan around it.

What has not changed: storage is plain LVM with no snapshots, so every clone is
a full copy. That is still why the pool disk is attached rather than carried --
only the boot disk is copied, and never the session's 64 GiB of storage.

### Guests registered

| Name | Template | Execution | Notes |
|---|---|---|---|
| `ubuntu-26.04` | 9001 | `container` | ZFS, podman, rsync, guest agent. No language toolchains. Rebuilt 2026-08-13 to add the three packages podman needs to work |
| `freebsd-15.1` | 9004 | `host` | ZFS in base, rsync, guest agent. No container engine, and none wanted -- the engine here runs only foreign-format images under emulation |

The FreeBSD template ships a C compiler because FreeBSD base includes one. It
ships no Rust, Node or JDK, so it cannot yet serve a host-execution tenant that
needs one; adding a toolchain is a deliberate, recorded act per the runbook.

### Building the second template was much cheaper than the first

Not because the first taught transferable fixes -- most of them did not
transfer -- but because the platform was checked rather than assumed. Four of
the six Ubuntu problems simply do not exist on FreeBSD: `rc.d/sshd` regenerates
host keys unconditionally, there is no cloud-init to destroy the network
configuration, `dhclient` identifies by MAC already, and sshd is a persistent
daemon rather than socket-activated so deleting keys does not sever the
connection in use.

Two FreeBSD-specific traps were found by looking instead: it carries **both**
`/etc/hostid` and `/etc/machine-id`, and it ships `PermitRootLogin no` where
Ubuntu ships `prohibit-password`.

The runner was exercised on real FreeBSD before the template was sealed,
including its refusal path: with no spare disk it declined to build a pool and
said why, and `info` reported `platform=FreeBSD` with no engine. Both platform
branches are now proven against real systems rather than fixtures.

### The sweeper proved itself in production, unplanned

A template-in-progress was left carrying the expiry tag it had been given as a
session. Its TTL passed while nobody was watching, and the **deployed** sweeper
collected it on its own cron -- no involvement from this project at all. That is
the backstop working exactly as designed, and it is the one thing that had not
been demonstrated in production rather than in a test.

It also cost an evening of template work, and the mistake was ours: **an expiry
tag must be cleared the moment a machine stops being a session.** The Ubuntu
template had this done; the FreeBSD one did not. Rebuilding it now uses a direct
clone that is never tagged at all, so the failure cannot recur -- an untagged
machine in the pool is reported by the sweeper and never destroyed, which is the
correct state for work in progress.

### FreeBSD works

Repaired and proven on 2026-08-13. `freebsd-15.1` is registered again, at
template **9004**.

| Proof | Result |
|---|---|
| `reaper up` | 1m34s to a reachable session |
| Firstboot | `tank` ONLINE on `vtbd1`, all four datasets |
| `reaper sync` | working tree in |
| `reaper run`, **host execution** | ran on the guest itself; this guest's whole reason for existing, exercised through a session for the first time |
| A second clone | distinct `hostid` *and* distinct host keys |

The repair itself was three lines: delete the six empty key files, let
`service sshd start` regenerate them, restore the truncated
`/boot/loader.conf`. It was done through the guest agent -- the machine had no
ssh, which was the fault -- after `VM.GuestAgent.Unrestricted` was added to the
token's pool grant. That privilege adds nothing meaningful: the token could
already create, destroy and re-disk every machine in the pool.

The broken template was 9002. It was destroyed once Cal authorised it, and the
working one took its name -- so the identifier changed and nothing else did. The
safety guard refused 9002 until it was named explicitly, which was correct: only
9001 had been authorised before, and inferring the rest from a precedent is how
a template gets destroyed that somebody still wanted.

### How it was diagnosed

**The cause is known exactly.** Clones of template 9002 have no ssh because the
template carries six **zero-byte** files in `/etc/ssh`, and FreeBSD's
`rc.d/sshd` regenerates a host key only when the file does not exist -- an empty
file exists. sshd then fails on an empty key, which is the
`failed precmd routine for sshd` recorded on every boot.

The empty files came from this project's own runbook: it said to stop the
machine hard at seal time, which is correct on Ubuntu and destructive on UFS.
On the sealed image, **every file written during the final session is zero
bytes and nothing else is** -- host keys, `/boot/loader.conf`, and the
`/etc/rc.local` that an earlier debugging attempt had added to fix this exact
symptom, which is why that attempt "did not help". The superblock's clean flag
is 0.

Two of the earlier conclusions were wrong, and both mattered:

- "the guest agent does not start either" -- it does. A clone boots to
  multi-user and reports an address; `rc` continues past a failed `sshd`. The
  address it reported first was often IPv6, which the CLI then could not route
  to. That was a genuine bug, found independently during Phase 3 and fixed.
- "an explicit early rc script did not help" -- it was never given the chance.

**How it was found**, since the method is reusable and beats what was tried
before: the clone's disk was attached to a running Linux guest and mounted
read-only, making the whole sealed image readable -- configuration, logs, file
sizes, superblock -- without booting it. No console, no extra privilege. Linux
cannot write UFS, so it is a reading instrument only.

What remains is the repair, and it is blocked on reaching a machine with no
ssh. See "What is blocked".

### The console cannot be read with an API token

`providers/proxmox/tools/console.mjs` reads a guest's serial console through the
API. It is finished and it cannot be used with the harness credential: **an API
token cannot authenticate a console.** The `termproxy` call succeeds -- it is an
ordinary API call and `VM.Console` covers it -- and then the terminal's own
ticket check rejects a name of the form `user@realm!tokenid`. The websocket
opens and is closed a few seconds later with no diagnosis. This is a known
Proxmox limitation, confirmed against their support forum after the behaviour
was reproduced.

The tool therefore takes `--user` and `--password-file` instead. A user holding
`VM.Console` on the pool and nothing else is enough, and is less privileged than
the harness token in every other respect. Until such a user exists, the tool
refuses at startup and explains why rather than failing at the websocket.

### FreeBSD, as previously recorded — superseded

**This section is history, kept for the diagnostic record. The template it
describes (9002) was destroyed; "FreeBSD works" above is the current truth,
and the guest at 9004 is registered and exercised by every `reaper test`.**

Clones of the FreeBSD template did not boot usefully: without host keys they come
up with no ssh, and with host keys the last attempt did not start the guest
agent either. Six hypotheses were tested and refuted -- `sshd_enable`, malformed
`sshd_config`, entropy, missing `hostid`, the attached data disk, and an
explicit early rc script. `docs/runbooks/freebsd.md` records each with its
evidence.

The sharpest unexplained clue: key generation succeeds on a warm reboot and
fails on a cold boot.

It blocks nothing. Phase 3 is sync, build and execution, which needs the
container-execution guest -- Ubuntu -- and there are no host-execution tenants
yet. `freebsd-15.1` is unregistered so nothing can depend on it by accident.

The next step is not more remote inference: it is **watching the console during
a clone's first boot**, which is where every one of these failures is visible
and outside the machine none of them are. That should have been the second move
rather than the last.

### Phase 3, and what running it live found

Five findings, four fixed and one handed back. Every one of them was invisible
to a suite that never left this machine, which is the same lesson Phase 1
recorded and worth recording again rather than assuming it was learned.

| Found | Why nothing offline saw it |
|---|---|
| The engine can pull images but cannot start one -- no `nftables` | Nothing offline runs a container, and `podman info` does not either |
| Containers cannot resolve each other by name -- no `aardvark-dns` | As above, and it only *warns*, so nothing fails loudly enough to notice |
| An address a machine reports is not an address anything can reach | Both ends of an offline test are the same machine, and the stand-in has one address |
| Determinism mode broke every command that named a cache | The stand-in never expanded a variable |
| rsync carried uids across machines with no shared user database | Both ends of an offline test are the same machine |
| `manifest/test` ignored `CARGO_TARGET_DIR`, which a session always sets | Nothing here redirects the build output |
| `mktemp -d -t <name>` is a prefix on one system and a template on another | The suites had only ever run on one of them |

The first two are template defects and were fixed by **rebuilding template 9001**
on 2026-08-13, with Cal's explicit authorisation to replace it in place. See
below.

The second is worth stating as a rule rather than a bug. `warm_cache: false`
means *the cache is not warm*. It never meant "the tenant's command must be
written twice", which is what dropping the variables amounted to -- the
documented way to use a cache is to name its path in your command, and that
expanded to an empty string. A cold run now gets the same variables and the
same paths, pointing at a directory emptied first, and the claim that matters
is unchanged: nothing from the warm cache is reachable.

Two of the five were bugs in reaper's own test suites, found only because
reaper became its own tenant and tried to run them somewhere that was not this
workstation. That is the whole argument for dogfooding, arriving on the first
day of it.

### The first tenant that is not reaper

Onboarded 2026-08-14 from Arch on WSL2 — the first time the CLI has been driven
from Linux. Findings are recorded in `reaper_bugs.md` beside this repository.

**It needed no change to reaper.** One manifest and four tenant-side scripts;
no framework patch, no plugin. The seam held, which is the claim the three lint
guards exist to protect and the first time anything outside this repository has
tested it.

**And the cycle time came out the other way round.** Phase 5 could only measure
reaper against itself, where the loop loses because reaper's own battery needs no
machine. This tenant's battery **cannot run on the workstation at all** — a
7.6 GiB WSL2 exhausts itself on the stack plus a browser — and the machine it
replaces was a hand-kept VM that hard-reset under the same load.

| | |
|---|---|
| the tenant's battery, on the workstation | does not run |
| on the hand-kept VM it replaces | 8.7–10 min, when that VM survived the load |
| `reaper test`, warm | **9m04s**, of which the suite is 8.6 min |

So reaper's overhead on a warm session is **about 30 seconds on a nine-minute
suite** — a sync, a no-op build, and result collection. That is the comparison
the original plan asked for, and it is the tier a session is for.

### Three things that tenant found

**A false pass, waiting to happen.** A job runs under `/bin/sh`, which is dash
on Ubuntu, and dash has no `pipefail` — so `make test | tee $REAPER_OUT/log`
exits with *tee's* status. A failing suite reads as a pass, and on a tenant that
declares a reset dataset `@pristine` is then taken on the strength of it, so
every later reset returns to a broken state. Now documented in
`docs/tenants.md`, with the reason reaper does not silently switch to bash:
bash is not in the base system on every guest.

**The guest is missing ordinary build plumbing**, and "no language toolchain"
does not imply "no make". Recorded below and in `docs/guests.md`.

**A wrong conclusion worth recording**, because the next tenant may draw it too:
that no registered guest can run a containerized test stack. It does not follow.
A container-execution verb gets no engine socket, so a tenant orchestrating
containers must run that verb on the host — but `ubuntu-26.04` under
`exec: host` has working podman and can orchestrate anything. What it lacks is a
*toolchain*, and the answer is to containerize the test driver as well, which is
the shape `manifest/examples/yasss.reaper.toml` demonstrates. **No third guest is
being built**; `docs/tenants.md` now spells the pattern out.

### `ubuntu-26.04` as a tenant finds it

Probed 2026-08-14 on template 9001. A tenant cannot see inside a template until
a session exists, so this is written down rather than discovered a clone at a
time.

| | |
|---|---|
| Present | bash, curl, wget, tar, xz, rsync, zfs, podman 5.7.0, pgrep/pkill, ss, python3 3.14.4 |
| **Absent** | **make**, git, gcc, unzip, node, npm, jq, lsof, fuser |
| Resources | 4 cores, 15.5 GiB RAM, `/dev/shm` 7.6 GiB |
| Root disk | 7.8 GiB, **~3.3 GiB free** — not scratch space; put caches on the pool |
| Pool | `tank`, 62 GiB |
| Egress | reachable: docker.io, archive.ubuntu.com, nodejs.org, npmjs, astral.sh, playwright |

### Phase 5: the loop, and an honest cycle time

`reaper test` is sync -> build -> reset -> run. Proven live against reaper
itself and against a fixture tenant, three loops in sequence on one session:

| Loop | What ran | |
|---|---|---|
| 1st, fresh session | sync, build, run -- reset skipped, nothing to reset to | 2m05s |
| 2nd | the same; the run succeeded, so it took `@pristine` | 55s |
| 3rd | **all four steps**, rolled back in 2s | 57s |

The first run failed, which was not staged: it hit a real bug (below). That made
the design's own rule visible without arranging it -- **a failed run takes no
pristine**, so the loop kept skipping the reset until a run succeeded.

### The payoff, proven both ways

> The same seed, replayed against two consecutive resets, produces an identical
> action sequence and an identical outcome.

A fixture tenant whose action sequence depends on accumulated state as well as
on its seed -- the state-accumulation problem the methodology describes, where a
journey engine tags data per-run to avoid colliding with its own history.

| | Same seed, twice |
|---|---|
| **Without** a reset | `step 1 -> 749 …` then `step 1 -> 780 …` -- **different** |
| **With** a reset | `step 1 -> 749 …` both times -- **identical** |

The negative half was run first and deliberately: a fixture that cannot detect
accumulation would have proved nothing at all.

### The cycle time, and what it does not show

| | |
|---|---|
| reaper's battery, locally on the workstation | **27.5s** |
| `reaper test` for reaper, warm | **57s** |
| `reaper test` for the fixture tenant, warm | **9.5s** |

So for reaper as its own tenant the loop is **twice as slow as running it
locally**, and the original plan says to stop and reassess if it does not
clearly beat local. Reassessed, and recorded rather than dropped for being
unflattering: this is the correct answer for this tenant, not a failure of the
design. reaper's battery needs no database, no browser and no pod. It is exactly
the kind of suite `docs/tenants.md` says belongs on a workstation, and moving it
into a session because sessions exist is the anti-pattern that document warns
about.

What the third row shows is that the loop's own overhead is small -- under ten
seconds including a rollback. The 57s is reaper's battery being run twice over,
once locally to build and once in the session. A tenant whose battery genuinely
needs a real machine is where the comparison becomes meaningful, and this
repository does not contain one.

### What dogfooding caught that nothing else had

Running reaper's own suite inside a Linux session failed, on a check that has
always passed on the FreeBSD workstation. `stat -f` means "format" on BSD and
**"filesystem status" on Linux** -- so the BSD spelling *succeeds* there and
prints something that is not a mode, and the `||` fallback never fires. The test
now tries both spellings and judges the answer rather than the exit status.

That is the third portability bug in this project's own suites found only by
running them somewhere other than where they were written, after `mktemp -t` and
`CARGO_TARGET_DIR`. It is the argument for dogfooding stated as a fact rather
than a hope.

### Phase 4, and the number that justifies the whole design

`reset` rolls tenant state back in **2.9 seconds** -- and the same 2.9 seconds
whether there is 104 KB of state or 801 MB, because ZFS discards blocks rather
than rewriting them. The cost is two SSH round trips, not the data. That is the
argument for this design over rebuilding a stack per test, and it is now
measured rather than asserted.

Proven live, with a tenant that accumulates state:

| | |
|---|---|
| `@pristine` | taken automatically after the first successful run |
| Rollback | rows written after the snapshot gone, earlier ones back, exactly |
| `tank/work`, `tank/cache` | byte-identical across a reset |
| `tank/images` | image still present, no re-pull; only the engine's own bookkeeping moves |
| Idempotence | two consecutive resets leave the same state |
| Named checkpoints | `snapshot mid` -> change -> `reset --to mid` returns to `mid` |
| Stop-first | a live container is stopped (SIGTERM, SIGKILL after 10s) and the rollback proceeds |
| The in-guest trigger | a container called `$REAPER_CONTROL/reset`, the reset happened, **and the container survived to keep working** |

### Three things Phase 4 got wrong before it got them right

**A safety promise that was not kept.** `docs/tenants.md` said reset "never
rolls the filesystem out from under a running process", on the assumption that
ZFS refuses a rollback on a busy dataset. It does not. Measured on a live guest
with a descriptor verifiably open inside the dataset -- `/proc/<pid>/fd/6 ->
/tank/state/db/held` -- `zfs rollback -r` succeeded, the file vanished, and the
holder carried on reading an inode with no name. The runner now looks for
holders itself and refuses, naming them; a process holding an *already unlinked*
file is the one exception, since a rollback cannot reach it and counting it
would let one leaked process veto every reset for the session's life.

**A root-executed script inside a container-writable mount.** The control loop's
copy of the runner was placed in the directory bind-mounted into containers. Any
toolchain image could have replaced it and had root on the guest -- and from
there the results channel runs back to the workstation. Caught by the automated
security review of the commit, and the galling part is that the job script two
functions away is mounted read-only with a comment saying exactly why. The
control directory is now split: what the host executes lives outside anything
mounted, mode 0700, and containers see a writable queue and a read-only wrapper.
The same review caught the caller id, which arrives from inside a container and
is used as a shell pattern -- `*` would have spared every container and left the
rollback running against a live stack.

**A disk that was never used, and was not blank.** The first session after some
volumes were destroyed failed with "corrupt primary EFI label" on a freshly
created 64 GiB disk. The storage recycles space without zeroing it, so a *backup*
partition-table header survived in the final sector of a volume deleted long ago
-- invisible to every check the runner makes, and fatal to `zpool create`. The
answer was not `-f`: the runner now zeroes the first and last mebibyte of a disk
it has already accepted as unused, and lets ZFS check again with its veto
intact.

### Phase 4 decisions

| Question | Answer |
|---|---|
| When `@pristine` is taken | After the first successful run, never after a failed one. It captures post-run state, which is said plainly at the time, and `reaper snapshot` names an earlier point |
| Where state lives | `tank/state`, reachable as `REAPER_STATE` in both execution modes. It was created by firstboot and exposed to nothing at all until now |
| The in-guest trigger | Request files and rename, not a socket or FIFO -- neither template ships netcat, and a FIFO handshake in shell is delicate about who opens what and when |
| Named checkpoints | Shipped. `snapshot <name>` and `reset --to <name>`, which is what makes checkpoint-and-replay shrinking possible |
| What may be rolled back | `state`, and only `state` -- enforced in the schema and again in the runner |

### Phase 3 decisions

| Question | Answer |
|---|---|
| Execution mode | A property of a **verb**, not of a guest. A toolchain image carries no engine client, so a run that orchestrates containers cannot execute inside the image that built it -- while a run that is `cargo test` very much wants to |
| Image inheritance | A container-execution `run` with no image of its own uses `build.image`, resolved before validation so the schema still sees a complete guest |
| Where paths live | The runner. The CLI asks it where a workspace is rather than computing one, so pool layout is one component's business |
| Job delivery | Rendered in Rust, quoted there, delivered over stdin. Never an argument -- an apostrophe in a command has already cost this project a `rm -f` on the workstation |
| Results | Continuous while a command runs, again when it stops whatever it did, and once more on `down`. A trace that exists only on a machine scheduled for destruction is a trace nobody reads |
| Reverse sync | Never `--delete`. The guest is authoritative for what it produced, not for what was in the operator's results directory beforehand |
| `.git` | Synced by default. Never needing a commit is the point, and deltas make it cheap after the first |
| Pre-fetch failure | Warns, never fatal. The engine would fetch on demand anyway, and a registry blip must not cost a machine that took two minutes to clone |

### Rebuilding a template through the API alone

The Ubuntu template was rebuilt on 2026-08-13 without touching the web
interface, which settles a question the Phase 1 plan left open: the harness
token can do it. `VM.Allocate` and `VM.Config.Options` come with the pool grant,
and `POST /nodes/{node}/qemu/{id}/template` accepts them by inheritance -- the
permissions endpoint reports `/vms/9001` with an empty *direct* set, so this had
to be established by doing it rather than by reading.

The sequence, which is the one to repeat:

1. Clone the template to a spare identifier. Reads the original, writes nothing
   to it. **Leave the clone untagged** -- an untagged machine in the pool is
   reported by the sweeper and never destroyed, which is the correct state for
   work in progress. A tagged one gets collected while you are asleep, which has
   happened here once already.
2. Clear the protection the clone inherited, start it, do the work.
3. `podman rmi -af` before sealing. A test image left behind is baked into every
   clone for the life of the template; the one here was 1.7 GB on an 8 GB disk.
4. Runbook step 6d, then a **hard** stop from the hypervisor.
5. Convert, then prove it with two clones before believing it -- distinct
   machine-ids and distinct host keys, or the template is carrying an identity.
6. Only then replace the original.

Doing it in that order meant the original template still existed at every point
up to the last one, which is the only reason replacing it in place was a
reasonable thing to agree to.

### An extra privilege PVE 9 requires

The original plan's list of token privileges predates PVE 9 and is incomplete.
Cloning a machine with a network interface now also needs **`SDN.Use`**, granted
here at `/sdn/zones` with propagation.

That path is broader than the ideal `/sdn/zones/localnetwork/vmbr0`, and it was
used because the narrower path could not be selected and this cluster has **no
SDN zones configured** -- so the two are presently the same set of networks. If
anyone configures SDN later, this grant silently widens to include those zones
and should be narrowed then.

### What live testing found that offline testing could not

Six defects, all of which would have surfaced as sessions that silently cannot
be reached or destroyed. Three of them shared a root cause worth naming: the
stand-in API was **kinder than the real one**, accepting operations the real
API refuses. It now models those refusals.

| Found | Why offline missed it |
|---|---|
| Clones inherit the template's protection flag, so sessions could never be destroyed | Stand-in ignored protection |
| A running machine cannot be deleted; destroy must stop first | Stand-in ignored run state |
| The heartbeat died with its terminal -- no `setsid` | No test harness signals the process group |
| `cloud-init clean` destroys networking on an ISO install | Not modelled at all |
| `ConditionFirstBoot` never fires for host-key generation | Not modelled at all |
| `DefaultDependencies=no` needed, or systemd deletes ssh.socket's start job | Not modelled at all |

### Phase 2 decisions

| Question | Answer |
|---|---|
| Runner | POSIX sh, delivered over SSH and invoked. Nothing reaper wrote lives in a template, so upgrading it never means rebuilding one |
| Data disk | Attached per session by the provider. Where cloning is a full copy, a template disk would be copied whole every time |
| Template build | ISO install, documented step by step in `docs/runbooks/` |
| FreeBSD root | UFS, so a session has exactly one pool |
| SSH user | root, with the key trusted for root. A session's blast radius is the sandbox, and escalation would differ per guest |
| Media | Never reaper's. Expected present on the provider; a missing ISO is a request to the cluster's administrator |

Every assertion in those suites has been mutation-checked: broken deliberately,
and observed failing, before being counted as coverage.

### Phase 1 decisions

| Question | Answer |
|---|---|
| Heartbeat cadence | 5 minutes by default, and configuration refuses any value that does not fit three times into the TTL |
| Resources | Applied at clone time, not baked into templates -- a guest is an operating system, not an operating system crossed with every size a tenant might want |
| TLS | Three modes, no default. `insecure` warns on every invocation; plain HTTP is refused unless the host is loopback |
| Credential | One file holding `user@realm!name=secret`, refused if anyone but the owner can read it |
| TTL from readiness | Creation tags a short `ready_grace`; the heartbeat switches to the real TTL once the machine answers. No untagged window at any point |

### First contact with the real cluster

The harness token works: `cal@pve!harness`, PVE 9.1.4, verified with a live
`GET /version`. `~/.config/reaper/config.toml` points at the real endpoint with
`tls = "insecure"`, since the node's certificate is issued by an internal CA
that is not available -- reaper warns on every invocation, and switching to
`ca-file` is a one-line change once it is.

The sweeper's live `--dry-run` reaches the API, parses the reply and reports
`0/0`. Be precise about what that proves: reachability, credential and JSON
handling. It does **not** prove the pool filter selects correctly, because there
is nothing yet to select. The mocked suite covers the filter; the live proof
arrives with the first machine.

The pool is empty -- zero VMs in `cal/ephemeral` -- so anything that appears
there is something reaper put there.

### What is blocked

**The FreeBSD template.** Not blocked by anything reaper owns. See above.

**The sweeper's live dry run**, from this workstation. Its credential file lives
on the sweeper's own VM, which is deliberately not a deploy target for anything
here, so `cull.sh --dry-run` can only be run there. The cluster was verified
clean through the API instead.

## Live acceptance, 2026-08-14 (post-hardening, post-TOML)

The ~40 review-driven fixes and the TOML conversion were accepted against the
real cluster in one session, created and destroyed by the same run:

- `up` from `.reaper.toml` in 1m32s; reuse; a killed heartbeat restarted by
  the next `up`. Cold `test` loop 1m26s, warm 1m47s, warm-with-rollback 1m09s
  -- the live rollback to `@pristine` took 3s.
- The first `test` run FAILED honestly (exit 1) and did not take `@pristine`:
  the in-guest suite runs as root, and the new wedged-lock test assumed an
  unwritable directory binds. The workstation could never have shown this;
  the loop found it in one pass, the test now probes which world it is in,
  and the next loop was green and took the snapshot.
- `snapshot 'x;touch /tmp/...'` arrived in the guest as data, was refused by
  name validation, exit 1, nothing executed. Named reset worked; a missing
  point was refused with the runner's sentence, exit 1.
- `renew --ttl 30m` moved the machine's own tag (verified at the API).
- A machine destroyed mid-wait (deliberately, via the API) surfaced as "the
  machine was destroyed while waiting" with exit 1, and `down` then said
  "already gone; forgotten". This path was REWRITTEN during acceptance:
  observed live, a pool-scoped token gets 403 for a missing machine -- the
  ACL check precedes the existence check -- not the 500 the fix had assumed,
  so address() now disambiguates refusals through the cluster listing instead
  of trusting message text. A stopped machine ("VM <id> is not running") is
  "no address yet", not an error.
- Sweeper dry-run against the live API: saw the session, would reap 0.
- `down`: results collected, machine destroyed, store empty, zero heartbeat
  processes, pool restored to exactly the two templates.

## Phase 6 acceptance: doctor, canary, and both guests, 2026-08-15

`reaper doctor` is live. Against the real site it reports 14 ok, 2 warnings
(the honest ones: tls = "insecure", and -- on a clean pool -- "no evidence
either way" about the sweeper), 0 failed, exit 0. With sessions up it judged
both records "record, machine and heartbeat agree".

`reaper doctor --canary` performed the sweeper's first witnessed wet
collection: machine 9000, created already expired and never started, was
collected by the sweeper **10 seconds** after creation. The dead-man's
switch is no longer an inference from tags; it has been watched working.

The two-guest loop is the daily default now: `up` brings both sessions in
2m48s, and `reaper test` runs the full battery in the Ubuntu toolchain image
while the runner's 202-case self-test runs **natively on FreeBSD** -- its own
sh, awk and userland, including the new holders cases -- in a 2m53s loop.
Both guests take their own @pristine. FreeBSD stopped being the platform
nothing exercises.

## FreeBSD holders(), observed then hardened, 2026-08-15

The open-files check that guards rollback had an fstat branch written
alongside the Linux one and never exercised: no test modelled fstat, so a
missing binary printed nothing and the rollback proceeded unchecked, and the
unlinked-file exclusion the Linux branch promises did not exist on FreeBSD.

Observed live on a 15.1-RELEASE-p2 session before writing the fix, which is
what decided the filter's exact form:

- `fstat -f` output carries no NAME column; MOUNT ($5) is the mountpoint for
  a linked file -- descriptors and working directories both -- and `-` for a
  file unlinked after opening. The exclusion is therefore `$5 == mountpoint`.
- An idle dataset lists nothing: no root/text-vnode noise in practice.
- A checker whose own working directory is on the dataset counts itself,
  exactly as the Linux branch would.
- Known scope limit, deliberate: -f is per-filesystem, so a child dataset
  mounted beneath is not covered (the Linux prefix match would catch it).

The hardened branch excludes unlinked holders, refuses loudly when fstat is
absent, and an operating system the check does not know now fails closed --
"no holders found" must never be the reading of "did not look". Proven live
both ways on the same session: a daemonized holder blocked `reaper reset`
with its pid named (1725), and after unlinking the held file the same holder
did not block, with the rollback completing in 0s.

One unexplained observation, recorded honestly: twice, the ssh operation
immediately following a `daemon`-planted holder stalled for minutes client-
side while the guest stayed healthy (fstat instant, no runner process ever
started); each time the retry succeeded instantly. Not reproduced on demand;
worth an eye if it recurs.

## The battery cycle, 2026-08-15

Five successive end-to-end batteries, each written to fail first, run until
one came up dry. Thirteen defects fixed across four rounds: the gone-machine
403 generalized to every per-VM mutation (set_expiry, start, stop) with the
stand-in taught to answer 403 the way the live API does; renew, sync and run
made per-session so one dead machine costs itself and never its siblings; a
heartbeat whose machine is gone now ends instead of warning forever; up
pre-flights the store's writability and the ssh key's existence before
spending a machine; down removes the session's known-hosts, rsh wrapper and
heartbeat log alongside the record (fourteen stale ones were sitting in the
real state directory); run/build refuse a never-synced session rather than
taking @pristine of unseeded state; list no longer vouches for a recycled
pid; up refuses to reuse a session whose machine is gone, and refuses a
cross-project session-name collision ("a"+"b-guest" vs a project named
"a-b-guest"). Round five's four probes all passed on first contact and were
kept as pins. Closed with a live up/renew/down smoke; the cluster and the
state directory both came back clean.

## Decisions taken

| Question | Answer | When |
|---|---|---|
| CLI implementation language | Rust. The runner too, for portability across guests | Phase 0 |
| Guest support | Multiple guests from the start, registry-driven and sysadmin-owned | Phase 0 |
| First two guests | Ubuntu 26.04 LTS and FreeBSD 15.1-RELEASE | Phase 0 |
| Hypervisor coupling | A provider seam; Proxmox implemented, CBSD documented only | Phase 0 |
| Worked examples | Two, deliberately dissimilar, shipped in Phase 0 rather than deferred | Phase 0 |
| TLS stack | `rustls` only, never `native-tls` | Phase 0 |

### Overrides of `reaper-plan.md`

The plan ships verbatim as a record. Three of its constraints have been lifted;
the plan text still carries the old wording. Also listed in the root README.

| The plan says | What is true now |
|---|---|
| §4: "No support for guests other than the one blessed template" | Multiple guests; which exist is a registry entry |
| §3: "No language toolchains in the template, ever" | Holds for container-execution templates; host-execution templates carry a toolchain by design |
| §5: "The PVE API is the only hypervisor interface" | True of the Proxmox provider; the core talks to a trait |

## Still open

Each is deliberately deferred to the phase that first needs it, per
[`reaper-plan.md`](reaper-plan.md) §8.

| Question | Decide in |
|---|---|
| Heartbeat cadence and per-profile TTL defaults (strawman: renew every 10 min to now+2h for dev) | Phase 1 |
| Whether `resources.cores`/`ram_gb` apply at clone time or are fixed per template | Phase 1 or 2 |
| ~~`reset --to <name>` and `snapshot <name>` in v1~~ | **Shipped in Phase 4.** Cheap once rollback works, and what makes checkpoint-and-replay shrinking possible |
| ~~Registry strategy for image pulls~~ | **Decided in Phase 3: direct.** A 912 MB image pulled inside a two-minute `up`, so availability is the only thing a LAN cache would buy and digest pinning already rules out getting the wrong bytes. Revisit when a registry outage first stings |
| Storage fallback if full-copy clone latency proves intolerable | **Not needed.** `up` measured at 1m56s; see the numbers above, and the unexplained gap from Phase 1's 9m20s |

## Environment facts

Verified 2026-08-12. These correct and extend [`reaper-plan.md`](reaper-plan.md)
§2, which describes a client environment that is not where development is
happening.

- **The development host is FreeBSD 15.0-RELEASE-p1**, not the Windows/WSL
  workstation §2 describes. WSL remains a target. The dev host is also the
  natural build host for a FreeBSD guest's runner.
- **No cross-compilation from the dev host.** `rustc`/`cargo` 1.97.1 are
  source-tarball builds with no `rustup`; the only installed rustlib targets are
  `x86_64-unknown-freebsd` and `wasm32-unknown-unknown`, and there is no cross
  linker. **Build natively per host and per guest.** This is why `rustls` is
  mandatory and `native-tls` is banned: an OpenSSL linkage difference between
  build hosts is exactly the kind of portability failure that would show up
  late and confusingly.
- **`podman` on FreeBSD is rootful-only** and runs Linux images under the
  Linux emulation layer, so it cannot execute FreeBSD-native binaries. This is
  the concrete reason `exec: host` exists.
- Present: `shellcheck` 0.11.0 (package `hs-ShellCheck` -- note the
  capitalisation, `pkg search -q shellcheck` finds nothing and `-i` is needed),
  `node` v24.18.0, `jq`, `rsync`, `yq`, `podman`.
- Absent: `npm`/`npx`, `pip` (system Python has `venv` only), `rustup`.
  `cargo-spellcheck` is installed but is a different tool from `shellcheck` and
  is not used by this project.
- The Proxmox API is reachable from the dev host (verified: HTTP 401 without a
  token, which is the API answering). This was **not** true at the start of
  Phase 0 and required a routing change.

## Corrections carried forward

Findings from reading the reference tenants. Recorded rather than silently
absorbed, because each one changes an acceptance criterion.

### 1. Phase 5's payoff test conflates two different problems

[`reaper-plan.md`](reaper-plan.md) §6 Phase 5 says that replaying a promoted
seed proves "the state-accumulation problem the `_staleNote` in `seeds.json`
documents is gone".

Those are two different problems. The `_staleNote` documents **seed-stream
drift**: an action began drawing one extra random number, and every seed
consequently walked a different sequence from then on. Rollback cannot fix
that, and neither can anything else in this framework -- it is a property of
the tenant's own generator, and the note itself draws the right conclusion
("a regression that must stay caught belongs in a written test, not in a seed").

What `reset` genuinely fixes is the **state accumulation** that forces a
journeys engine to tag its data per-run and per-attempt to avoid colliding with
its own history.

So the acceptance criterion is restated:

> The same seed, replayed against two consecutive `reset`s, produces an
> identical action sequence and an identical outcome.

That is a claim `reset` can actually carry, and it is worth carrying.

### 2. `testing-methodology.md` linked to a document that is not here -- resolved

Its §7 and §11 pointed at `simulated-user-testing.md`, which is superseded and
deliberately not shipped. The link was left intact on the grounds that the
document is a record. Two tenants dogfooding reaper followed it independently
and each concluded a file was missing from their checkout, so the citations now
point at §11 of that same document, which is the specification for the tier.
Preserving a record should not cost every new reader the same wrong conclusion.

## Reference tenants

Neither is a dependency, and neither is named anywhere in framework code -- a
lint guard enforces that. They exist as worked examples, chosen to be
dissimilar, because a schema validated against one project silently becomes that
project's schema.

| | JVM web service | Rust CLI |
|---|---|---|
| Stack | database + mail catcher + app in one pod | none: a process and temp trees |
| Drivers | browser automation inside the pod | the language's own test runner |
| State to roll back | database data dir, app file storage | embedded-SQLite cache, fixture trees |
| Build cache | one ecosystem's | a different ecosystem's |
| Pre-pulled images | four | **none** |
| Guest / exec | Linux, `container` | **BSD, `host`** |

The second one is the more valuable, because it breaks assumptions the first
would let stand: that state means a database container, that a run needs
pre-pulled images at all, that a tenant has a pod, that the guest is Linux, and
that execution is containerized. One of its suites is gated on the host
operating system and had nowhere to run under a single-guest design.

## Known risks

- **Full-copy clones.** On storage without snapshots or linked clones, every
  session start is a whole disk copy -- minutes, not seconds. The in-session
  loop never pays it again, but Phase 2 must measure it honestly, and if it is
  intolerable the fallback is confined to which storage a template lives on.
- **Two templates double the storage and the maintenance.** This sharpens the
  storage decision above and makes automated template rebuilds more valuable,
  not less.
- **Templates are hand-built pets in v1.** Runbooks plus backups are the
  mitigation; automated rebuilds are a v2 item.
- **FreeBSD 15.1-RELEASE may not exist yet.** The dev host runs 15.0-RELEASE-p1.
  Phase 2 confirms the media before committing to it and falls back to 15.0
  explicitly rather than silently.
- **Ubuntu 26.04 is a young LTS.** Pin to point-release media, record exact
  package versions in the template's notes.
- **A migrated session cannot be operated on.** Listing is cluster-wide, but
  every mutation addresses the configured node -- so a session VM that has been
  live-migrated elsewhere still shows in `reaper list` while stop, destroy and
  address queries fail against the node it left. Sessions are ephemeral and
  nothing reaper does migrates them, so this takes deliberate operator
  interference to hit; if it ever matters, the fix is resolving each machine's
  node from the cluster listing instead of the config. Recorded, not fixed.
- **The provider seam has exactly one implementation**, so it is a hypothesis
  rather than a proof. The lint guard tests that hypervisor vocabulary has not
  leaked across the boundary; it cannot test that the boundary is in the right
  place. Only a second implementation would, and building one speculatively
  costs more than it proves.

## Deferred to v2

CA-issued TLS everywhere (dropping the insecure-transport flag), automated
template rebuilds, a pull-through registry cache, multi-VM topologies per
session, a broker holding the harness credential off-workstation, a
container/jail profile for sub-second sandboxes on projects that do not need a
kernel boundary, and the CBSD provider.

Multi-guest support is **not** on this list. It moved into v1.

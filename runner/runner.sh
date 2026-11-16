#!/bin/sh
#
# The reaper runner.
#
# Delivered over SSH by the CLI at session start and invoked; it is never
# installed into a template and nothing here runs at boot. That is deliberate:
# a runner living in a template would mean rebuilding hand-made templates
# whenever it changed, and version skew between a template and the CLI driving
# it.
#
# POSIX sh on purpose. Everything below is shelling out to zpool, zfs and a
# container engine, so a compiled binary would buy types around subprocess
# calls and cost a cross-build for every guest operating system.
#
# Usage:
#   runner.sh firstboot                     make the pool and datasets; idempotent
#   runner.sh info                          report what exists, as key=value
#   runner.sh workspace --project P         make the work and results directories
#   runner.sh pull REF...                   fetch digest-pinned images
#   runner.sh exec --project P --job PATH [--image REF] [--cache NAME]...
#                                           run a delivered job script
#   runner.sh snapshots --dataset D          list the points that exist
#   runner.sh snapshot --dataset D --name N [--if-absent]
#   runner.sh rollback --dataset D --name N [--except-container ID]
#   runner.sh control --project P {start|stop}
#                                           the in-guest reset trigger
#
# Exit 0 on success, 1 on failure, 2 on a usage error.
set -eu

POOL="${REAPER_POOL:-tank}"

# Where the pool is mounted. `zpool create -m` below puts it here. Overridable
# for the same reason SYSROOT is: the test suite points it at a scratch
# directory so the suite never writes to the machine running it.
POOL_MOUNT="${REAPER_POOL_MOUNT:-/${POOL}}"

# Where a container sees its mounts. Fixed rather than configurable, because
# these paths appear in a tenant's environment and a site that moved them would
# quietly break every manifest written against the documented ones.
MOUNT_WORK="/reaper/work"
MOUNT_CACHE="/reaper/cache"
MOUNT_STATE="/reaper/state"
MOUNT_CONTROL="/reaper/control"
MOUNT_JOB="/reaper/job.sh"
ARC_MAX_MB="${REAPER_ARC_MAX_MB:-1536}"

# Prefix for files written outside the pool. Empty in production; the test
# suite points it at a scratch directory so the suite never writes to the
# machine running it.
SYSROOT="${REAPER_SYSROOT:-}"

# Where process information lives. Overridable for the same reason as SYSROOT
# and POOL_MOUNT: this suite runs on one platform while exercising another's
# code path, and a function that reads the real /proc cannot be tested at all
# from a system that has none.
PROC="${REAPER_PROC:-/proc}"

# The datasets from the guest contract. images, cache and work are never rolled
# back; state is the only rollback target, which is the whole reason they are
# separate.
DATASETS="images cache state work"

# The only dataset `reset` may roll back, and it is checked here as well as in
# the manifest schema. work carries results outward and cache and images are
# what make the next iteration fast; rolling either of those back would destroy
# the thing the split exists to protect.
ROLLBACKABLE="state"

log()  { printf 'runner: %s\n' "$*" >&2; }
die()  { printf 'runner: %s\n' "$*" >&2; exit 1; }

# A malformed argument, as distinct from something that went wrong. Exit 2, per
# the contract at the top of this file: a caller can then tell "you asked me
# wrongly" from "I could not do it", and the suite can tell a refusal from a
# shell falling over one line later.
usage() { printf 'runner: %s\n' "$*" >&2; exit 2; }

# Announce anything destructive before doing it, so a log read afterwards says
# what happened rather than what was intended.
announce() { printf 'runner: about to %s\n' "$*" >&2; }

platform() { uname -s; }

# ---------------------------------------------------------------------------
# Choosing a disk
#
# This is the part that can destroy a machine, so it fails closed. The rule is
# NOT "the disk that is not the root disk": on a system with a ZFS root,
# `mount` reports a dataset rather than a device, and any rule phrased that way
# needs a special case per platform.
#
# A candidate is a whole disk that is *unused*: no partition table, no
# filesystem signature, not mounted, not in a pool. Exactly one must exist.
# ---------------------------------------------------------------------------

# Basenames of every device any imported pool is using, exactly as reported.
pool_members() {
    zpool status -LP 2>/dev/null \
        | awk '{ for (i = 1; i <= NF; i++) if ($i ~ /^\/dev\//) { n = split($i, p, "/"); print p[n] } }' \
        | sort -u
}

# Is this disk claimed by a pool, whole or in part?
#
# Compared prefix-first rather than by deriving a parent from a partition name.
# The obvious approach -- strip trailing digits from "vdb1" to get "vdb" -- also
# turns "nvme0n1", which is a whole disk, into "nvme0n". Asking instead whether
# a pool member is this disk plus a partition suffix gets both right.
in_a_pool() {
    pool_members | awk -v disk="$1" '
        $0 == disk { found = 1 }
        index($0, disk) == 1 {
            rest = substr($0, length(disk) + 1)
            # Partition and slice suffixes: "1", "p1", "s1", "s1a".
            if (rest ~ /^p?[0-9]+$/ || rest ~ /^s[0-9]+[a-z]?$/) { found = 1 }
        }
        END { exit found ? 0 : 1 }
    '
}

# Linux: three single-column questions per disk.
#
# One multi-column query would be fewer calls and is what this used to do. It
# was wrong: with raw output an empty column collapses, so the answer to "is
# there a filesystem?" could land in the position meant for "is it mounted?".
# The result still failed safe, but the two rules became indistinguishable --
# which mutation testing noticed, because breaking one of them changed nothing.
# One column per question has no such ambiguity.
disk_free_linux() {
    # Any child device means partitions exist.
    if [ "$(lsblk -rno NAME "/dev/$1" 2>/dev/null | grep -c .)" -gt 1 ]; then
        return 1
    fi
    # A filesystem signature anywhere in the tree.
    if lsblk -rno FSTYPE "/dev/$1" 2>/dev/null | grep -q .; then
        return 1
    fi
    # Mounted anywhere in the tree.
    if lsblk -rno MOUNTPOINT "/dev/$1" 2>/dev/null | grep -q .; then
        return 1
    fi
    return 0
}

disks_linux() {
    # Two columns, both always populated, so field collapsing cannot bite here.
    lsblk -rno NAME,TYPE 2>/dev/null | awk '$2 == "disk" { print $1 }'
}

# FreeBSD: no single tool says it all, so ask three questions. Any "yes" means
# the disk is spoken for.
# True when zpool can still import a pool from this disk or a partition of it.
#
# Asked only where a corrupt table has been accepted as residue below, and it
# is the only tool that can answer: fstyp on 15.1 does not know zfs at all --
# it reports exfat, ext2fs, geli and ntfs -- so a partition holding a HEALTHY
# pool reads "filesystem not recognized" exactly as a dead one does. Without
# this, an un-imported pool whose primary GPT had been zeroed would read as an
# empty disk.
#
# Only lines naming this disk or one of its partitions are considered, and such
# a line keeps the disk unless zpool itself marks it unusable.
importable_from() {
    zpool import 2>/dev/null | awk -v d="$1" '
        {
            dev = $1
            if (dev != d && index(dev, d) != 1) next
            rest = substr(dev, length(d) + 1)
            if (dev != d && !(rest ~ /^p?[0-9]+$/ || rest ~ /^s[0-9]+[a-z]?$/)) next
            if ($0 !~ /UNAVAIL|FAULTED|invalid label|corrupted data/) usable = 1
        }
        END { exit usable ? 0 : 1 }
    '
}

# A GPT that GEOM recovered from its SECONDARY table is residue, not data --
# and FreeBSD is the only platform here that can see it.
#
# The provider asks for a blank volume and gets one whose blocks the storage
# behind it recycled from a destroyed session's pool: the primary GPT is gone, the backup
# in the final sector survives, GEOM falls back to it and reports the disk as
# partitioned. So `gpart show` SUCCEEDS, this rule refused the only disk the
# provider attached, candidates came back empty, and firstboot died with "no
# unused disk" on a machine whose disk was in fact blank.
#
# lsblk reads the primary only, so the same volume looks empty on Linux:
# selection accepts it, clear_residue zeroes both copies, and zpool create
# succeeds. The cleaner written for exactly this residue therefore never ran on
# the one platform able to detect it. This brings the two to the same verdict
# for the same disk.
#
# MEASURED on a 64G session volume, not reasoned: "GPT (64G) [CORRUPT]" with an
# apple-zfs partition and ZFS's 8M reserved partition beside it, the first MiB
# entirely zero, the kernel logging "the primary GPT table is corrupt or
# invalid ... using the secondary instead", and `zpool import` finding the dead
# pool UNAVAIL on an invalid label.
#
# A table GEOM reads from its PRIMARY still refuses the disk, unchanged, and so
# does a filesystem, a mount, pool membership, and zpool create's own veto.
disk_free_freebsd() {
    # The STATUS answers "is there a table", exactly as before, so a disk gpart
    # refuses outright is still refused on the old rule. The OUTPUT answers the
    # new question -- whether GEOM trusts the table it found -- because the exit
    # status cannot distinguish one read from the primary from one recovered off
    # the secondary, and those mean opposite things here.
    if free_table=$(gpart show -p "$1" 2>/dev/null); then
        case "${free_table}" in
            *'[CORRUPT]'*)
                # Residue, unless zfs still has a use for it.
                if importable_from "$1"; then
                    return 1
                fi ;;
            *)
                return 1                          # a table GEOM trusts
                ;;
        esac
    fi

    if fstyp "/dev/$1" >/dev/null 2>&1; then
        return 1                                  # has a filesystem on it
    fi
    if mount -p 2>/dev/null | awk '{print $1}' | grep -q "^/dev/$1"; then
        return 1                                  # mounted, partitions or not
    fi
    return 0
}

disks_freebsd() {
    # Optical devices are disks as far as the kernel is concerned and are never
    # what we want.
    #
    # sed rather than grep -v, deliberately: grep exits non-zero when it filters
    # everything away, and under `set -e` that turns "this machine has no
    # candidate disks" into a silent death instead of the refusal it should be.
    sysctl -n kern.disks 2>/dev/null | tr ' ' '\n' | sed '/^$/d; /^cd[0-9]/d'
}

candidates() {
    case "$(platform)" in
        Linux)   candidates_all=$(disks_linux) ;;
        FreeBSD) candidates_all=$(disks_freebsd) ;;
        *)       die "unsupported platform $(platform); the runner knows Linux and FreeBSD" ;;
    esac

    for candidates_d in ${candidates_all}; do
        if in_a_pool "${candidates_d}"; then
            continue
        fi
        case "$(platform)" in
            Linux)   disk_free_linux   "${candidates_d}" || continue ;;
            FreeBSD) disk_free_freebsd "${candidates_d}" || continue ;;
        esac
        printf '%s\n' "${candidates_d}"
    done
}

select_disk() {
    select_found=$(candidates)
    select_count=$(printf '%s' "${select_found}" | grep -c . || true)

    if [ "${select_count}" -eq 0 ]; then
        die "no unused disk to build ${POOL} on. The provider attaches one when it
       creates a session; if this machine was made another way, attach an
       empty disk and try again"
    fi
    if [ "${select_count}" -gt 1 ]; then
        die "more than one unused disk ($(printf '%s' "${select_found}" | tr '\n' ' ')).
       Refusing to guess which one to destroy -- detach the others, or make
       the intended one the only empty disk"
    fi

    printf '%s\n' "${select_found}"
}

# Zero the first and last mebibyte of a disk that selection has already
# accepted.
#
# Not the same thing as `zpool create -f`, and the difference matters. A
# provider hands out volumes on storage that recycles space without zeroing it,
# so a disk created seconds ago can carry a *backup* GPT header in its final
# sector from a volume deleted long ago. Nothing sees it: the first sectors are
# blank, lsblk reports no partitions, no filesystem and no mount -- and then
# zpool finds a backup label with no primary and refuses the disk as having "a
# corrupt primary EFI label".
#
# `-f` would answer that by telling zpool to ignore whatever it finds, whatever
# it is. This instead removes the residue that the rules above have *already*
# established is not data, and then lets zpool check again from a clean slate
# with its veto intact. If it still objects after this, that refusal stands.
#
# First and last, because that is where a partition table keeps its two copies;
# a mebibyte because filesystem superblocks live near the front.
clear_residue() {
    announce "zero the first and last MiB of $1, which selection has accepted as unused"

    dd if=/dev/zero of="/dev/$1" bs=1048576 count=1 conv=notrunc 2>/dev/null \
        || die "could not clear the start of $1"

    # Seek in mebibytes to the last one. A disk whose size cannot be read is a
    # disk to leave alone rather than guess at.
    clear_mib=$(disk_mib "$1") || die "could not size $1"
    if [ "${clear_mib}" -gt 1 ]; then
        dd if=/dev/zero of="/dev/$1" bs=1048576 count=1 \
            seek=$((clear_mib - 1)) conv=notrunc 2>/dev/null \
            || die "could not clear the end of $1"
    fi
}

# A disk's size in whole mebibytes.
disk_mib() {
    case "$(platform)" in
        Linux)
            # blockdev reports bytes and is in util-linux, which is where
            # lsblk comes from, so it is present wherever the rest of this is.
            _bytes=$(blockdev --getsize64 "/dev/$1" 2>/dev/null) || return 1 ;;
        FreeBSD)
            _bytes=$(diskinfo "$1" 2>/dev/null | awk '{print $3}') || return 1 ;;
        *) return 1 ;;
    esac
    [ -n "${_bytes}" ] || return 1
    printf '%s\n' $((_bytes / 1048576))
}

# ---------------------------------------------------------------------------
# Pool and datasets
# ---------------------------------------------------------------------------

pool_exists() { zpool list -H -o name "${POOL}" >/dev/null 2>&1; }

engine() {
    if command -v podman >/dev/null 2>&1; then
        printf 'podman\n'
    elif command -v docker >/dev/null 2>&1; then
        printf 'docker\n'
    fi
}

cap_arc() {
    cap_bytes=$((ARC_MAX_MB * 1024 * 1024))
    announce "cap the ZFS ARC at ${ARC_MAX_MB} MB"

    case "$(platform)" in
        Linux)
            # Live, then persisted. A cache that grows without bound competes
            # with the workload under test for memory, and a database and a
            # browser in one machine will both lose that fight.
            if [ -w "${SYSROOT}/sys/module/zfs/parameters/zfs_arc_max" ] 2>/dev/null; then
                printf '%s\n' "${cap_bytes}" > "${SYSROOT}/sys/module/zfs/parameters/zfs_arc_max"
            fi
            mkdir -p "${SYSROOT}/etc/modprobe.d"
            printf 'options zfs zfs_arc_max=%s\n' "${cap_bytes}" \
                > "${SYSROOT}/etc/modprobe.d/zfs-reaper.conf"
            ;;
        FreeBSD)
            sysctl "vfs.zfs.arc_max=${cap_bytes}" >/dev/null 2>&1 || true
            mkdir -p "${SYSROOT}/etc"
            printf 'vfs.zfs.arc_max=%s\n' "${cap_bytes}" \
                >> "${SYSROOT}/etc/sysctl.conf"
            ;;
    esac
}

point_engine_at_pool() {
    point_engine=$(engine)
    if [ -z "${point_engine}" ]; then
        # Correct, not a failure. A host-execution template has no engine, and
        # on some platforms an engine could not run native binaries anyway.
        log "no container engine here; leaving the image store alone"
        return 0
    fi

    announce "point ${point_engine} at ${POOL_MOUNT}/images for its image store"
    mkdir -p "${SYSROOT}/etc/containers"
    cat > "${SYSROOT}/etc/containers/storage.conf" <<EOF
# Written by the reaper runner. Images live on the pool so that they survive a
# rollback of tenant state and are never copied by one.
[storage]
driver = "overlay"
graphroot = "${POOL_MOUNT}/images"
runroot = "/run/containers/storage"
EOF
}

cmd_firstboot() {
    if pool_exists; then
        # Idempotent by design: the CLI may run this on a session that is
        # already up, and doing so must be free.
        log "${POOL} already exists; nothing to do"
        return 0
    fi

    firstboot_disk=$(select_disk)

    announce "create pool ${POOL} on ${firstboot_disk}, destroying anything on it"
    log "chosen because it is the only disk here with no partitions, no"
    log "filesystem, no mount and no pool membership"

    clear_residue "${firstboot_disk}"

    # No -f. Without it zpool refuses a disk that still looks like it holds
    # something, which is a second opinion on the check above from code that
    # was not written here.
    zpool create \
        -o ashift=12 \
        -O compression=lz4 \
        -O atime=off \
        -m "${POOL_MOUNT}" \
        "${POOL}" "${firstboot_disk}" \
        || die "could not create ${POOL} on ${firstboot_disk}"

    for firstboot_ds in ${DATASETS}; do
        zfs create "${POOL}/${firstboot_ds}" \
            || die "could not create ${POOL}/${firstboot_ds}"
    done

    cap_arc
    point_engine_at_pool

    log "ready: ${POOL} on ${firstboot_disk}"
}

cmd_info() {
    printf 'platform=%s\n' "$(platform)"
    printf 'pool=%s\n' "${POOL}"

    if pool_exists; then
        printf 'pool_present=yes\n'
        printf 'pool_health=%s\n' "$(zpool list -H -o health "${POOL}" 2>/dev/null)"
    else
        printf 'pool_present=no\n'
    fi

    for info_ds in ${DATASETS}; do
        if zfs list -H -o name "${POOL}/${info_ds}" >/dev/null 2>&1; then
            printf 'dataset_%s=present\n' "${info_ds}"
        else
            printf 'dataset_%s=absent\n' "${info_ds}"
        fi
    done

    printf 'engine=%s\n' "$(engine)"
}


# ---------------------------------------------------------------------------
# Running a tenant's work
#
# The job itself arrives as a script the CLI rendered and delivered over stdin:
# every value in it is already quoted, and nothing a tenant wrote is ever
# assembled into an argument here. What is decided here is only *where* the job
# runs, which is the one question that differs between the execution modes.
# ---------------------------------------------------------------------------

# Defence in depth. The manifest schema already constrains these to the same
# shapes, but this is the code that turns them into paths and into an argument
# vector, so it checks for itself rather than trusting a caller it cannot see.
valid_name() {
    printf '%s' "$1" | grep -Eq '^[a-z0-9][a-z0-9._-]{0,63}$'
}

valid_image() {
    printf '%s' "$1" | grep -Eq '^[A-Za-z0-9._-]+(:[0-9]+)?(/[A-Za-z0-9._-]+)+@sha256:[0-9a-f]{64}$'
}

work_dir()    { printf '%s/work/%s\n' "${POOL_MOUNT}" "$1"; }
state_dir()   { printf '%s/state\n' "${POOL_MOUNT}"; }
# Two directories, and the split is a security boundary rather than tidiness.
#
# control_dir holds things the *host* executes as root -- the runner copy, the
# pid file. It is never mounted anywhere.
#
# control_io is the only part a container sees, and it is writable because
# requests have to land somewhere. Nothing in it is ever executed by the host.
# The job script is already mounted read-only for exactly this reason; putting
# a root-executed script inside a container-writable directory would have
# handed any toolchain image root on the guest.
control_dir() { printf '%s/control/%s\n' "${POOL_MOUNT}" "$1"; }
control_io()  { printf '%s/control/%s/io\n' "${POOL_MOUNT}" "$1"; }

# Warm caches persist between runs and are never rolled back. A cold run gets
# the same variable and the same path inside a container, pointing at a
# directory that is emptied first.
#
# Not "no variable at all", which is what this used to do: a tenant's command
# that names a cache path -- the documented way to use one -- then expanded it
# to nothing and failed inside the toolchain with a message about an empty
# string. Determinism mode means the cache is not warm. It does not mean the
# tenant writes their command twice.
cache_dir() {
    if [ -n "${COLD:-}" ]; then
        printf '%s/cold/%s\n' "${POOL_MOUNT}" "$1"
    else
        printf '%s/cache/%s\n' "${POOL_MOUNT}" "$1"
    fi
}

# A cache name as an environment variable suffix. A manifest name may carry a
# dot or a hyphen; an environment variable may not.
cache_var() {
    printf 'REAPER_CACHE_%s' "$(printf '%s' "$1" | tr 'a-z.-' 'A-Z__')"
}

cmd_workspace() {
    [ "${1:-}" = "--project" ] || usage "workspace: expected --project"
    [ $# -ge 2 ] || usage "workspace: --project needs a value"
    valid_name "$2" || usage "workspace: $2 is not a usable project name"

    workspace_work=$(work_dir "$2")
    # Both, and both idempotent. The results directory has to exist before the
    # first job runs or the reverse channel has nothing to read, and a failure
    # there would read as though results had been lost rather than never made.
    mkdir -p "${workspace_work}/out" || die "cannot make ${workspace_work}/out"
    printf 'work=%s\nout=%s/out\n' "${workspace_work}" "${workspace_work}"
}

cmd_pull() {
    [ $# -gt 0 ] || usage "pull: nothing to pull"

    pull_engine=$(engine)
    if [ -z "${pull_engine}" ]; then
        # A host-execution guest may legitimately have no engine, and on some
        # platforms one could not run these images anyway. Loud, and not fatal:
        # a pre-pull is an optimisation, and refusing here would cost a session
        # that is otherwise perfectly usable.
        log "no container engine here; not pulling $# image(s)"
        return 0
    fi

    for pull_ref in "$@"; do
        valid_image "${pull_ref}" || usage "pull: ${pull_ref} is not a digest-pinned image"
        announce "pull ${pull_ref}"
        "${pull_engine}" pull "${pull_ref}" >&2 || die "could not pull ${pull_ref}"
        pull_last=${pull_ref}
    done

    # Then prove the engine can actually *start* one.
    #
    # Pulling exercises none of the container runtime: an engine with a broken
    # network backend pulls perfectly, reports itself healthy, and fails only
    # when something tries to run. That is exactly how a template shipped here
    # with podman installed and no packet-filter tooling for netavark to drive,
    # and the failure surfaced minutes later inside a build as an error about a
    # missing `nft` binary. Checking here costs one container start and moves
    # the discovery to the moment the template is first used.
    if ! "${pull_engine}" run --rm "${pull_last}" /bin/true >&2; then
        die "${pull_engine} can fetch images here but cannot run one. That is a
       fault in this guest's template rather than in anything a tenant wrote --
       usually a container engine installed without the packet-filter tooling
       its network backend needs. Until it is fixed, only host execution will
       work on this guest"
    fi
}

# What an interrupted reaper leaves behind.
#
# A tenant's job runs over a plain ssh session with no tty, and nothing on the
# guest notices when the reaper that started it dies: sshd closes the pipes,
# the shell running this script carries on, and a container engine's attached
# client keeps its container running. Observed 2026-10-25: a `reaper test`
# killed during its build left `npm ci` running inside a container; the next
# `test` synced the tree and started a second `npm ci` into the same
# node_modules, and the two raced -- ENOTEMPTY on an rmdir, a stale dist, then
# `prettier: not found` three steps later, in a step that had nothing to do
# with the cause. Only destroying the machine cured it.
#
# So exec leaves a record of itself -- its pid and process group, in the
# project's control directory, which the host owns and no container sees --
# and names its container after the project. The next exec of that project
# stops both before it touches the tree. Only one job runs on a tree at a time,
# and a job still going after the reaper that started it has returned is one
# whose reaper did not return normally.
exec_record()    { printf '%s/exec.running\n' "$(control_dir "$1")"; }
exec_container() { printf 'reaper-%s\n' "$1"; }

stop_stale_exec() {
    stale_project=$1
    stale_record=$(exec_record "${stale_project}")

    if [ -f "${stale_record}" ]; then
        stale_pid=""; stale_pgid=""; stale_since=""
        read -r stale_pid stale_pgid stale_since < "${stale_record}" || :
        if [ -n "${stale_pid}" ] && kill -0 "${stale_pid}" 2>/dev/null; then
            # The pid is checked against what is running under it before
            # anything is signalled. A record survives only when an exec was
            # interrupted, and a guest that has been up for weeks will have
            # handed that number to something else by then; a process group
            # killed on the strength of a stale number is the one mistake here
            # that cannot be taken back. No ps, or something that is not a
            # runner: leave it alone and say so.
            case "$(ps -o command= -p "${stale_pid}" 2>/dev/null)" in
                *runner*exec*)
                    log "an earlier exec of ${stale_project} (pid ${stale_pid}, since ${stale_since:-?}) is still running on this guest. Only one job runs on a tree at a time, and one still going after its reaper has returned is one whose reaper was interrupted; stopping it before this one starts"
                    # The whole group, so the engine's attached client and the
                    # job's own children go with it; the pid alone if the group
                    # cannot be addressed.
                    kill -TERM -- "-${stale_pgid:-0}" 2>/dev/null \
                        || kill -TERM "${stale_pid}" 2>/dev/null || :
                    stale_waited=0
                    while kill -0 "${stale_pid}" 2>/dev/null && [ "${stale_waited}" -lt 10 ]; do
                        sleep 1
                        stale_waited=$((stale_waited + 1))
                    done
                    if kill -0 "${stale_pid}" 2>/dev/null; then
                        kill -KILL -- "-${stale_pgid:-0}" 2>/dev/null \
                            || kill -KILL "${stale_pid}" 2>/dev/null || :
                    fi ;;
                *)
                    log "a record says an exec of ${stale_project} is running as pid ${stale_pid}, but that pid is not a runner now; leaving it alone" ;;
            esac
        fi
        rm -f "${stale_record}"
    fi

    # The container, by the name exec gives it. `ps -a` rather than `ps`: a
    # client that died without its --rm being honoured leaves a stopped one
    # holding the name, and the next run would then be refused by the engine
    # with a message about a name already in use. `rm -f` stops a running one
    # first.
    stale_engine=$(engine)
    [ -n "${stale_engine}" ] || return 0
    for stale_id in $("${stale_engine}" ps -a -q --filter "name=^$(exec_container "${stale_project}")\$" 2>/dev/null); do
        log "an earlier exec of ${stale_project} left container ${stale_id} on this guest, most likely because the reaper that started it was interrupted; removing it before this one starts"
        "${stale_engine}" rm -f -t 10 "${stale_id}" >&2 || log "could not remove ${stale_id}"
    done
}

cmd_exec() {
    exec_project=""; exec_job=""; exec_image=""; exec_caches=""; COLD=""

    while [ $# -gt 0 ]; do
        case "$1" in
            --cold) COLD=1; shift ;;
            --project|--job|--image|--cache)
                [ $# -ge 2 ] || usage "exec: $1 needs a value"
                case "$1" in
                    --project) exec_project=$2 ;;
                    --job)     exec_job=$2 ;;
                    --image)   exec_image=$2 ;;
                    --cache)   exec_caches="${exec_caches} $2" ;;
                esac
                shift 2 ;;
            *) usage "exec: unexpected argument $1" ;;
        esac
    done

    [ -n "${exec_project}" ] || usage "exec: no --project"
    [ -n "${exec_job}" ]     || usage "exec: no --job"
    valid_name "${exec_project}" || usage "exec: ${exec_project} is not a usable project name"
    [ -r "${exec_job}" ] || usage "exec: no job script at ${exec_job}"

    exec_work=$(work_dir "${exec_project}")
    [ -d "${exec_work}" ] || die "exec: no working tree at ${exec_work}; sync first"
    mkdir -p "${exec_work}/out"
    # State is a dataset firstboot made; control is per project. Both have to
    # exist before a container tries to mount them, or the engine creates a
    # directory owned by nobody in their place.
    mkdir -p "$(state_dir)"

    for exec_c in ${exec_caches}; do
        valid_name "${exec_c}" || usage "exec: ${exec_c} is not a usable cache name"
        exec_dir=$(cache_dir "${exec_c}")
        if [ -n "${COLD}" ]; then
            # Emptied rather than merely separate. A cold run that inherited
            # the last cold run's output would answer a different question from
            # the one determinism mode is asked.
            announce "empty the cold ${exec_c} cache at ${exec_dir}"
            rm -rf "${exec_dir}" || die "cannot clear the cold ${exec_c} cache"
        fi
        mkdir -p "${exec_dir}" || die "cannot make the ${exec_c} cache"
    done

    stop_stale_exec "${exec_project}"
    mkdir -p "$(control_dir "${exec_project}")" || die "cannot make $(control_dir "${exec_project}")"
    # pid, process group, and when: what the next exec needs to find this one
    # if it is still here, and to say since when.
    exec_pgid=$(ps -o pgid= -p $$ 2>/dev/null | tr -d ' ')
    printf '%s %s %s\n' "$$" "${exec_pgid:-$$}" "$(date '+%Y-%m-%dT%H:%M:%S' 2>/dev/null || echo ?)" \
        > "$(exec_record "${exec_project}")"

    exec_rc=0
    if [ -n "${exec_image}" ]; then
        exec_in_container || exec_rc=$?
    else
        exec_on_host || exec_rc=$?
    fi
    # Gone the moment the job is, whatever it exited with: the record means
    # "still running", and a record that outlived a normal exit would have
    # the next exec reading pids that mean nothing.
    rm -f "$(exec_record "${exec_project}")"
    return "${exec_rc}"
}

exec_in_container() {
    valid_image "${exec_image}" || usage "exec: ${exec_image} is not a digest-pinned image"

    exec_engine=$(engine)
    [ -n "${exec_engine}" ] || die "exec: ${exec_image} was asked for, and there is
       no container engine here. Either this guest's template is missing one, or
       the manifest wants host execution for this verb"

    # --rm because a session is disposable and a stopped container left behind
    # would only accumulate. The job script is mounted read-only: nothing inside
    # has any business rewriting what it was asked to run.
    set -- run --rm \
        --name "$(exec_container "${exec_project}")" \
        -w "${MOUNT_WORK}" \
        -v "${exec_work}:${MOUNT_WORK}" \
        -v "${exec_job}:${MOUNT_JOB}:ro" \
        -v "$(state_dir):${MOUNT_STATE}" \
        -e "REAPER_WORK=${MOUNT_WORK}" \
        -e "REAPER_OUT=${MOUNT_WORK}/out" \
        -e "REAPER_STATE=${MOUNT_STATE}"

    # The reset trigger, only if one has been set up.
    #
    # This used to start a control loop here when it found no wrapper to mount,
    # which meant a resident process appeared as a side effect of preparing a
    # directory -- for every tenant, including those that declare nothing to
    # roll back and for which the CLI deliberately starts no trigger. Starting a
    # daemon is a decision, and it belongs to whoever knows whether the tenant
    # can reset at all.
    if [ -e "$(control_dir "${exec_project}")/reset" ]; then
        set -- "$@" \
            -v "$(control_io "${exec_project}"):${MOUNT_CONTROL}/io" \
            -v "$(control_dir "${exec_project}")/reset:${MOUNT_CONTROL}/reset:ro" \
            -v "$(control_dir "${exec_project}")/snapshot:${MOUNT_CONTROL}/snapshot:ro" \
            -e "REAPER_CONTROL=${MOUNT_CONTROL}"
    fi

    for exec_c in ${exec_caches}; do
        set -- "$@" -v "$(cache_dir "${exec_c}"):${MOUNT_CACHE}/${exec_c}"
        set -- "$@" -e "$(cache_var "${exec_c}")=${MOUNT_CACHE}/${exec_c}"
    done

    set -- "$@" "${exec_image}" /bin/sh "${MOUNT_JOB}"
    "${exec_engine}" "$@"
}

exec_on_host() {
    # env rather than exporting into this shell: the job gets exactly the
    # variables it was promised, and nothing this script happens to be holding.
    set -- "REAPER_WORK=${exec_work}" "REAPER_OUT=${exec_work}/out" \
        "REAPER_STATE=$(state_dir)"
    # As above: named only when there is something to name.
    if [ -e "$(control_dir "${exec_project}")/reset" ]; then
        set -- "$@" "REAPER_CONTROL=$(control_dir "${exec_project}")"
    fi
    for exec_c in ${exec_caches}; do
        set -- "$@" "$(cache_var "${exec_c}")=$(cache_dir "${exec_c}")"
    done

    cd "${exec_work}" || die "cannot enter ${exec_work}"
    env "$@" /bin/sh "${exec_job}"
}


# ---------------------------------------------------------------------------
# Snapshots, and rolling back to one
#
# The rule that must hold forever: **nothing here ever constructs or seeds
# tenant state.** A snapshot is whatever the tenant's own stack-up produced,
# hostility included -- a database deliberately started in an awkward charset
# stays that way. Rollback-to-pristine is legitimate exactly because the
# snapshot was earned through the real path once, and a convenience here that
# pre-seeded something friendly would silently destroy that.
# ---------------------------------------------------------------------------

valid_snapname() {
    printf '%s' "$1" | grep -Eq '^[a-z0-9][a-z0-9._-]{0,63}$'
}

# A dataset a caller is allowed to name, resolved to its full path.
rollback_target() {
    for _r in ${ROLLBACKABLE}; do
        if [ "$1" = "${_r}" ]; then
            printf '%s/%s\n' "${POOL}" "$1"
            return 0
        fi
    done
    return 1
}

snapshot_exists() {
    zfs list -t snapshot -H -o name "$1@$2" >/dev/null 2>&1
}

# What points this dataset can be rolled back to.
#
# The CLI needs this to answer a question it must not answer by guessing: on a
# session that has never had a successful run there is no @pristine, and a
# `test` that blindly reset would fail on its first pass for a reason that has
# nothing to do with the tenant.
cmd_snapshots() {
    snaps_dataset=""

    while [ $# -gt 0 ]; do
        case "$1" in
            --dataset)
                [ $# -ge 2 ] || usage "snapshots: --dataset needs a value"
                snaps_dataset=$2; shift 2 ;;
            *) usage "snapshots: unexpected argument $1" ;;
        esac
    done

    [ -n "${snaps_dataset}" ] || usage "snapshots: no --dataset"
    snaps_target=$(rollback_target "${snaps_dataset}") \
        || usage "snapshots: ${snaps_dataset} is not a dataset this knows about (only: ${ROLLBACKABLE})"

    # Names only. The full path is this script's business and the caller has no
    # use for it -- it asked which points exist, not where they live.
    zfs list -t snapshot -H -o name -r "${snaps_target}" 2>/dev/null \
        | sed -n "s|^${snaps_target}@||p"
}

cmd_snapshot() {
    snap_dataset=""; snap_name=""; snap_if_absent=""

    while [ $# -gt 0 ]; do
        case "$1" in
            --if-absent) snap_if_absent=1; shift ;;
            --dataset|--name)
                [ $# -ge 2 ] || usage "snapshot: $1 needs a value"
                case "$1" in
                    --dataset) snap_dataset=$2 ;;
                    --name)    snap_name=$2 ;;
                esac
                shift 2 ;;
            *) usage "snapshot: unexpected argument $1" ;;
        esac
    done

    [ -n "${snap_dataset}" ] || usage "snapshot: no --dataset"
    [ -n "${snap_name}" ]    || usage "snapshot: no --name"
    valid_snapname "${snap_name}" || usage "snapshot: ${snap_name} is not a usable snapshot name"
    snap_target=$(rollback_target "${snap_dataset}") \
        || usage "snapshot: ${snap_dataset} is not a dataset this may snapshot (only: ${ROLLBACKABLE})"

    if snapshot_exists "${snap_target}" "${snap_name}"; then
        if [ -n "${snap_if_absent}" ]; then
            log "${snap_target}@${snap_name} already exists; keeping the one that is there"
            return 0
        fi
        die "${snap_target}@${snap_name} already exists. Snapshots are not
       overwritten here: the whole value of a named point is that it does not
       move under you. Pick another name"
    fi

    announce "snapshot ${snap_target}@${snap_name}"
    zfs snapshot "${snap_target}@${snap_name}" \
        || die "could not snapshot ${snap_target}@${snap_name}"
    printf 'snapshot=%s@%s\n' "${snap_target}" "${snap_name}"
}

# Stop the tenant's containers, optionally sparing one.
#
# The exception is for the in-guest trigger: a driver container that asks for a
# reset has to survive it, and stopping the caller would look exactly like the
# reset having crashed.
stop_containers() {
    stop_except=${1:-}
    stop_engine=$(engine)
    [ -n "${stop_engine}" ] || return 0

    for stop_id in $("${stop_engine}" ps -q 2>/dev/null); do
        # Compared both ways: `ps -q` gives a short id and a caller reporting
        # its own hostname gives a short one too, but neither is guaranteed.
        if [ -n "${stop_except}" ]; then
            case "${stop_except}" in
                "${stop_id}"*) continue ;;
            esac
            case "${stop_id}" in
                "${stop_except}"*) continue ;;
            esac
        fi
        announce "stop container ${stop_id}"
        "${stop_engine}" stop "${stop_id}" >&2 || log "could not stop ${stop_id}"
    done
}

# Every process holding something open under a mountpoint.
#
# This exists because ZFS does not refuse. It was assumed here that a rollback
# would fail on a busy dataset and that the refusal was the guarantee; it was
# tested on a live guest and it is not so. With a file verifiably open --
# `/proc/<pid>/fd/6 -> /tank/state/db/held` -- `zfs rollback -r` succeeded, the
# file vanished, and the holder carried on with a descriptor onto data that no
# longer exists.
#
# So the promise in docs/tenants.md, that reset never rolls the filesystem out
# from under a running process, has to be kept here or not at all.
holders() {
    case "$(platform)" in
        Linux)
            # Descriptors and working directories both. A process sitting in
            # the dataset is as much a problem as one reading from it.
            for holders_l in "${PROC}"/[0-9]*/fd/* "${PROC}"/[0-9]*/cwd; do
                holders_t=$(readlink "${holders_l}" 2>/dev/null) || continue
                # A descriptor onto a file that has already been unlinked is
                # excluded, and only that. Such a process is reading an inode
                # ZFS keeps alive until it closes; a rollback removes directory
                # entries and cannot reach it. Counting them would mean one
                # leaked process blocking every reset for the life of the
                # session, which is a worse failure than the one being avoided.
                case "${holders_t}" in
                    *" (deleted)") continue ;;
                esac
                case "${holders_t}" in
                    "$1"|"$1"/*)
                        holders_p=${holders_l#"${PROC}"/}
                        printf '%s\n' "${holders_p%%/*}" ;;
                esac
            done | sort -u ;;
        FreeBSD)
            # fstat reads kern.proc.filedesc directly; no procfs involved. But
            # its absence must be a refusal, not silence: without this guard a
            # missing binary is eaten by the redirect below, prints nothing,
            # and the rollback proceeds unchecked.
            command -v fstat >/dev/null 2>&1 \
                || die "fstat is not available, so open files under $1 cannot be checked; not rolling back"
            # Observed live (2026-08-15, 15.1-RELEASE-p2): MOUNT ($5) carries
            # the mountpoint for a linked file -- descriptors and working
            # directories both -- and "-" for a file unlinked after opening.
            # Excluding "-" keeps the same promise the Linux branch makes
            # above: a process reading an inode a rollback cannot reach must
            # not veto every reset for the life of the session.
            #
            # Known scope limits, deliberate: -f is per-filesystem, so a child
            # dataset mounted beneath this one is not covered (the Linux
            # prefix match would catch it); and a checker whose own working
            # directory is on the dataset counts itself, exactly as the Linux
            # branch would.
            fstat -f "$1" 2>/dev/null \
                | awk -v m="$1" 'NR > 1 && $5 == m { print $3 }' | sort -u ;;
        *)
            # Fail closed. An operating system this function does not know is
            # one whose open files it cannot see, and "no holders found" must
            # never be the reading of "did not look".
            die "no way to check for open files on $(platform); not rolling back" ;;
    esac
}

cmd_rollback() {
    roll_dataset=""; roll_name=""; roll_except=""

    while [ $# -gt 0 ]; do
        case "$1" in
            --dataset|--name|--except-container)
                [ $# -ge 2 ] || usage "rollback: $1 needs a value"
                case "$1" in
                    --dataset)          roll_dataset=$2 ;;
                    --name)             roll_name=$2 ;;
                    --except-container) roll_except=$2 ;;
                esac
                shift 2 ;;
            *) usage "rollback: unexpected argument $1" ;;
        esac
    done

    [ -n "${roll_dataset}" ] || usage "rollback: no --dataset"
    [ -n "${roll_name}" ]    || usage "rollback: no --name"
    valid_snapname "${roll_name}" || usage "rollback: ${roll_name} is not a usable snapshot name"
    roll_target=$(rollback_target "${roll_dataset}") \
        || usage "rollback: ${roll_dataset} is not a dataset this may roll back (only: ${ROLLBACKABLE})"

    snapshot_exists "${roll_target}" "${roll_name}" \
        || die "there is no ${roll_target}@${roll_name} to roll back to. A session
       takes @pristine after its first successful run, and 'reaper snapshot'
       names one whenever you like"

    # Stop first. The contract is that the next run restarts the stack, because
    # a process holding credentials or sessions from before the rollback must
    # never survive it.
    stop_containers "${roll_except}"

    # Then check, because stopping containers is not the same as the dataset
    # being idle -- a host-execution tenant that daemonised something has
    # nothing for the step above to stop.
    # Guarded: under set -e an unguarded substitution failing here would kill
    # the runner with no message at all. Failing to learn the mountpoint is
    # answered like every other refusal, with a sentence.
    roll_mount=$(zfs get -H -o value mountpoint "${roll_target}" 2>/dev/null) \
        || die "cannot read ${roll_target}'s mountpoint, so cannot check for open files; not rolling back"
    if [ -n "${roll_mount}" ] && [ "${roll_mount}" != "-" ]; then
        roll_held=$(holders "${roll_mount}") \
            || die "could not check for open files under ${roll_mount}; not rolling back"
        if [ -n "${roll_held}" ]; then
            die "refusing to roll ${roll_target} back: process(es) $(printf '%s' "${roll_held}" | tr '\n' ' ') still
       have files open under ${roll_mount}. Rolling the filesystem out from
       under a running process leaves it reading data that no longer exists,
       which is the one outcome worse than not resetting. Stop them and try
       again"
        fi
    fi

    # -r discards snapshots taken after this one. That is ZFS's behaviour rather
    # than a choice made here, and it is worth saying out loud because it
    # silently removes named checkpoints.
    announce "roll ${roll_target} back to @${roll_name}, discarding anything since"
    if ! zfs rollback -r "${roll_target}@${roll_name}"; then
        die "could not roll ${roll_target} back to @${roll_name}"
    fi
    printf 'rolled_back=%s@%s\n' "${roll_target}" "${roll_name}"
}

# ---------------------------------------------------------------------------
# The in-guest trigger
#
# A driver container has to be able to ask for a reset without knowing that ZFS
# exists, and it cannot run commands on the guest. So something in the guest
# listens -- the first resident process this design allows inside one, confined
# to a single directory and a single verb.
#
# Request files and rename, rather than a socket or a FIFO: neither template
# ships netcat, and a FIFO handshake in shell is delicate about who opens what
# and in which order. A rename is atomic and needs nothing but sh.
# ---------------------------------------------------------------------------

cmd_control() {
    ctl_project=""; ctl_action=""

    while [ $# -gt 0 ]; do
        case "$1" in
            --project)
                [ $# -ge 2 ] || usage "control: --project needs a value"
                ctl_project=$2; shift 2 ;;
            start|stop|serve) ctl_action=$1; shift ;;
            *) usage "control: unexpected argument $1" ;;
        esac
    done

    [ -n "${ctl_project}" ] || usage "control: no --project"
    valid_name "${ctl_project}" || usage "control: ${ctl_project} is not a usable project name"
    [ -n "${ctl_action}" ] || usage "control: expected start, stop or serve"

    ctl_dir=$(control_dir "${ctl_project}")
    ctl_io=$(control_io "${ctl_project}")
    ctl_pid="${ctl_dir}/loop.pid"
    # Set for every action, not only for start. `serve` runs as its own
    # process and reaches this function the same way -- when only start set
    # this, the loop died under `set -u` on its first request, and the only
    # thing that noticed was the wrapper's timeout five minutes later.
    ctl_runner="${ctl_dir}/runner.sh"

    case "${ctl_action}" in
        start) control_start ;;
        stop)  control_stop ;;
        serve) control_serve ;;
    esac
}

control_running() {
    [ -f "${ctl_pid}" ] || return 1
    kill -0 "$(cat "${ctl_pid}" 2>/dev/null)" 2>/dev/null
}

control_start() {
    mkdir -p "${ctl_io}" || die "cannot make ${ctl_io}"

    if control_running; then
        log "the control loop is already running as $(cat "${ctl_pid}")"
        return 0
    fi

    # A copy of this script, taken now. The CLI re-delivers the runner before
    # every remote operation, and rewriting a file a running shell is still
    # reading from is a good way to make it behave unaccountably.
    cp "$0" "${ctl_runner}" || die "cannot copy the runner to ${ctl_runner}"
    # Root-executable and root-only. It lives outside ${ctl_io} deliberately;
    # see the comment on control_dir.
    chmod 0700 "${ctl_runner}"

    # The wrapper a tenant actually runs. It hides the protocol so that nothing
    # inside a container needs to know any of this. One script, two names: it
    # takes the verb from how it was called, so there is one copy of the
    # protocol rather than two that can drift.
    cat > "${ctl_dir}/reset" <<'WRAPPER'
#!/bin/sh
# Ask the guest to do something to this project's state, and wait for it.
#
#   reset    [name]    roll back        default: pristine
#   snapshot [name]    name this point  default: pristine
#
# Exits with the status of the rollback. Run it from anywhere that can see this
# directory -- inside a container it is mounted at /reaper/control.
set -eu
dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
verb=$(basename -- "$0")
name=${1:-pristine}
case "${verb}" in
    reset|snapshot) : ;;
    *) echo "control: called as '${verb}', which is not a verb it knows" >&2; exit 2 ;;
esac
# Bounded wait, in seconds. Overridable so a test suite need not sit through
# the production default.
limit=${REAPER_RESET_TIMEOUT:-300}

# Whatever identifies this caller. Under a container engine the hostname is the
# container's own id, which is what stops the reset from stopping the thing
# that asked for it.
caller=$(hostname 2>/dev/null || echo unknown)
id="${caller}-$$"

io="${dir}/io"
printf '%s\n%s\n%s\n' "${verb}" "${name}" "${caller}" > "${io}/req.${id}.tmp"
mv "${io}/req.${id}.tmp" "${io}/req.${id}"

# Bounded. A wrapper that waits forever on a loop that has died is worse than
# one that gives up and says so.
waited=0
while [ ! -f "${io}/res.${id}" ]; do
    sleep 1
    waited=$((waited + 1))
    if [ "${waited}" -gt "${limit}" ]; then
        rm -f "${io}/req.${id}"
        echo "${verb}: no answer from the guest in ${limit}s; is the control loop running?" >&2
        exit 1
    fi
done

rc=$(cat "${io}/res.${id}")
rm -f "${io}/res.${id}"
exit "${rc}"
WRAPPER
    chmod 0755 "${ctl_dir}/reset"
    # The same script under the other name. `basename $0` is what tells it
    # which it is.
    cp "${ctl_dir}/reset" "${ctl_dir}/snapshot"
    chmod 0755 "${ctl_dir}/snapshot"

    # Detached, so it outlives the connection that started it.
    nohup "${ctl_runner}" control --project "${ctl_project}" serve \
        >> "${ctl_dir}/loop.log" 2>&1 &
    printf '%s\n' "$!" > "${ctl_pid}"
    log "control loop started as $(cat "${ctl_pid}"), watching ${ctl_io}"
    printf 'control=%s\n' "${ctl_io}"
}

control_stop() {
    if control_running; then
        ctl_victim=$(cat "${ctl_pid}")
        announce "stop the control loop ${ctl_victim}"
        kill "${ctl_victim}" 2>/dev/null || true
        # Wait for it to be gone before returning. Signalling and returning
        # made every caller race the loop: stop would return in microseconds
        # while the loop, which spends nearly all of its life in `sleep 1`,
        # was still on its way out. Whether that mattered depended on the
        # shell -- FreeBSD's sh dropped it fast enough to hide the gap, dash
        # did not -- so the only thing that noticed was the leak check at the
        # end of the runner suite, failing on one run in many. A stop that
        # does not mean stopped is the defect; the intermittent test was the
        # symptom.
        #
        # Bounded, then KILL, the same shape as stop_stale_exec above. The
        # limit is overridable so a test need not sit through the default, as
        # the reset wrapper's limit is.
        ctl_waited=0
        while kill -0 "${ctl_victim}" 2>/dev/null \
              && [ "${ctl_waited}" -lt "${REAPER_STOP_TIMEOUT:-10}" ]; do
            sleep 1
            ctl_waited=$((ctl_waited + 1))
        done
        if kill -0 "${ctl_victim}" 2>/dev/null; then
            log "the control loop ${ctl_victim} did not stop for SIGTERM; killing it"
            kill -KILL "${ctl_victim}" 2>/dev/null || true
            # A KILLed process is gone from the kernel's side at once, but it
            # answers kill -0 until it is reaped. The loop is detached, so
            # init reaps it promptly; this only keeps the postcondition true
            # rather than almost true.
            ctl_waited=0
            while kill -0 "${ctl_victim}" 2>/dev/null \
                  && [ "${ctl_waited}" -lt 5 ]; do
                sleep 1
                ctl_waited=$((ctl_waited + 1))
            done
        fi
    fi
    rm -f "${ctl_pid}"
}

control_serve() {
    log "serving ${ctl_io}"
    while :; do
        for control_req in "${ctl_io}"/req.*; do
            [ -e "${control_req}" ] || continue
            case "${control_req}" in *.tmp) continue ;; esac

            control_id=${control_req##*/req.}
            control_verb=$(sed -n 1p "${control_req}" 2>/dev/null)
            control_snap=$(sed -n 2p "${control_req}" 2>/dev/null)
            control_from=$(sed -n 3p "${control_req}" 2>/dev/null)

            # Removed before it is acted on. A request that kills the loop
            # would otherwise be retried on every pass, forever.
            rm -f "${control_req}"

            # The caller id comes from inside a container and is used as a
            # `case` pattern when deciding what not to stop. A value of `*`
            # would match every container and spare the lot, so the rollback
            # would then run with the stack still live and fail on a busy
            # dataset -- a confusing way to discover an unvalidated string.
            if [ -n "${control_from}" ] && ! printf '%s' "${control_from}" \
                | grep -Eq '^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$'; then
                log "control: refusing a caller id that is not one: ${control_from}"
                control_verb=""
            fi

            control_rc=0
            if [ ! -x "${ctl_runner}" ]; then
                log "control: ${ctl_runner} is gone; cannot serve"
                control_verb=""
            fi
            case "${control_verb}" in
                reset)
                    "${ctl_runner}" rollback \
                        --dataset state \
                        --name "${control_snap:-pristine}" \
                        --except-container "${control_from}" || control_rc=$?
                    ;;
                snapshot)
                    # --if-absent, because the point of this is a tenant saying
                    # "my stack is up, mark here" at the start of every run. The
                    # first successful one defines the point and later runs
                    # reset *to* it rather than moving it -- which is the whole
                    # value of a named point.
                    "${ctl_runner}" snapshot \
                        --dataset state \
                        --name "${control_snap:-pristine}" \
                        --if-absent || control_rc=$?
                    ;;
                *)
                    log "control: ignoring an unknown request ${control_verb:-<empty>}"
                    control_rc=2
                    ;;
            esac

            printf '%s\n' "${control_rc}" > "${ctl_io}/res.${control_id}.tmp"
            mv "${ctl_io}/res.${control_id}.tmp" "${ctl_io}/res.${control_id}"
        done
        sleep 1
    done
}

case "${1:-}" in
    firstboot) cmd_firstboot ;;
    info)      cmd_info ;;
    workspace) shift; cmd_workspace "$@" ;;
    pull)      shift; cmd_pull "$@" ;;
    exec)      shift; cmd_exec "$@" ;;
    snapshot)  shift; cmd_snapshot "$@" ;;
    snapshots) shift; cmd_snapshots "$@" ;;
    rollback)  shift; cmd_rollback "$@" ;;
    control)   shift; cmd_control "$@" ;;
    -h|--help)
        sed -n '2,/^set -eu/p' "$0" | sed 's/^# \{0,1\}//;$d'
        ;;
    *)
        printf 'usage: %s {firstboot|info|workspace|pull|exec|snapshot|snapshots|rollback|control}\n' "$0" >&2
        exit 2
        ;;
esac

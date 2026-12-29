#!/bin/sh
#
# Drives tools/verdict.sh -- the gate's verdict vocabulary -- against checks
# that pass, that fail, and that could not run.
#
# IT SOURCES verdict.sh AND NEVER INVOKES check.sh. This suite is itself a
# member of check.sh's list, so calling check.sh from here would call this
# again. That is not hypothetical: the same mistake in another project's
# battery reached 255 processes and a load average of 461.
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
cd "${root}"

pass=0
fail=0

ok() { pass=$((pass+1)); printf '  ok    %s\n' "$1"; }
no() { fail=$((fail+1)); printf '  FAIL  %s\n' "$1"; printf '        %s\n' "$2"; }

check() { # check <name> <expected substring> <actual>
    case "$3" in
        *"$2"*) ok "$1" ;;
        *)      no "$1" "wanted ${2}, got: $3" ;;
    esac
}

# Each arm runs in a subshell so the accumulators start clean; verdict.sh is
# re-sourced there rather than reset by hand, because a reset this suite
# performs is a reset the gate does not.
drive() { # drive <command...> -> the verdict output, with its rc appended
    (
        . "${root}/tools/verdict.sh"
        run "a" "$@" >/dev/null 2>&1 || true
        out=$(verdict 2>&1) && rc=0 || rc=$?
        printf '%s\n[rc=%s]\n' "${out}" "${rc}"
    )
}

exit_with() { # a sub-check that exits with the code it is given
    sh -c 'exit "$1"' _ "$1"
}

printf '\n--- a check that ran and passed ---\n'
got=$(drive true)
check "a passing check reaches the all-clear"      "all checks passed" "${got}"
check "and the gate exits 0"                       "[rc=0]"            "${got}"

printf '\n--- a check that ran and found a problem ---\n'
got=$(drive exit_with 1)
check "a failing check is named as FAILED"         "FAILED: a"         "${got}"
check "and the gate exits 1"                       "[rc=1]"            "${got}"

# THE ARM THIS SUITE EXISTS FOR. Before the third verdict, this case was
# indistinguishable from the one above: both printed "FAILED: a", so a reader
# was sent to the patch when the thing to fix was the machine. Measured on
# reaper CI run 47, which read as a patch failure to three people and was
# green on the identical sha in run 48 once the runner carried shellcheck.
printf '\n--- a check that could not run at all ---\n'
got=$(drive exit_with 2)
check "an unrunnable check is NOT called failed"   "COULD NOT BE CHECKED: a" "${got}"
check "and it still blocks, exit 1"                "[rc=1]"                  "${got}"
case "${got}" in
    *"FAILED:"*) no "it never borrows the word failed" "the verdict said FAILED: ${got}" ;;
    *)           ok "it never borrows the word failed" ;;
esac

# A usage error is not "could not be checked". guards.sh returns 64 for one
# precisely so it cannot land in that bucket; 2 is reserved.
printf '\n--- a usage error is a failure, not an absence ---\n'
got=$(drive exit_with 64)
check "rc 64 is reported as a failure"             "FAILED: a"         "${got}"

printf '\n--- both kinds at once, each in its own bucket ---\n'
got=$(
    . "${root}/tools/verdict.sh"
    run "broke"   exit_with 1 >/dev/null 2>&1 || true
    run "absent"  exit_with 2 >/dev/null 2>&1 || true
    out=$(verdict 2>&1) && rc=0 || rc=$?
    printf '%s\n[rc=%s]\n' "${out}" "${rc}"
)
check "the failure is named"                       "FAILED: broke"             "${got}"
check "the absence is named separately"            "COULD NOT BE CHECKED: absent" "${got}"
check "and the gate still exits 1"                 "[rc=1]"                    "${got}"

# CONTROL. Without this, every arm above would pass against a verdict() that
# printed both headings unconditionally.
printf '\n--- control: a clean run prints neither heading ---\n'
got=$(drive true)
case "${got}" in
    *"COULD NOT BE CHECKED"*|*"FAILED:"*) no "a clean run prints neither heading" "got: ${got}" ;;
    *)                                    ok "a clean run prints neither heading" ;;
esac

# The contract is only kept if the scripts in the tree actually honor it.
# run() mapping 64 to a failure proves nothing if guards.sh still exits 2 for
# its usage error -- that would land a bad argument in "could not be checked",
# which is the very confusion this change removes.
printf '\n--- the tree honors the reservation of 2 ---\n'
grc=0
./tools/guards.sh definitely-not-a-seam >/dev/null 2>&1 || grc=$?
if [ "${grc}" -eq 64 ]; then
    ok "guards.sh answers a bad argument with 64, not 2"
else
    no "guards.sh answers a bad argument with 64, not 2" "got rc ${grc}"
fi

# And no gate member may use 2 for anything but "could not run". A new script
# that spends it on a usage error reintroduces the defect silently.
printf '\n--- no gate member spends 2 on something else ---\n'
stray=$(grep -n -E '(exit|return) 2\b' tools/guards.sh tools/invariants.sh 2>/dev/null || true)
if [ -z "${stray}" ]; then
    ok "neither guards.sh nor invariants.sh returns 2"
else
    no "neither guards.sh nor invariants.sh returns 2" "${stray}"
fi

printf '\n%s passed, %s failed\n' "${pass}" "${fail}"
[ "${fail}" -eq 0 ]

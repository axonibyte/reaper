# shellcheck shell=sh
#
# This file is sourced, never executed, so it carries no shebang. The directive
# above names the dialect for shellcheck, which otherwise cannot tell which
# shell to check it against (SC2148) and checks it against none.
# The gate's verdict vocabulary. Sourced by tools/check.sh; runs nothing of its
# own, so a test may source it without executing a single check. That property
# is deliberate: a test that had to invoke check.sh to reach run() would be run
# BY check.sh and would call it again, recursively.
#
# THE CONTRACT, AND WHY A THIRD WORD EXISTS.
# A check that could not run is not a check that failed. Both must block a
# merge, so both exit 1 -- but "FAILED: shell lint" asserts that a check was
# performed and did not pass, and when shellcheck is absent no such check was
# performed. The reader is then sent to read the patch when the thing to fix is
# the machine.
#
# Measured, 2026-12-29: reaper CI run 47 was red on exactly this and read as a
# patch failure to three people; the same sha was green in run 48 once the
# runner image carried shellcheck, nothing in the tree having changed.
#
# Prior art in this organization, which this follows rather than invents:
# rumor's .forgejo/workflows/ci.yml:561 draws the same line for its failure
# view -- empty output is the no-failures case, any non-zero rc is the
# instrument breaking -- and says so at :576 and :578 in words that never
# borrow "failed": "FAILURE VIEW BROKEN: ... so ../test.json has NOT been
# searched and no verdict below rests on it".
#
# EXIT CODES A SUB-CHECK MAY RETURN:
#   0  the check ran and passed
#   2  THE CHECK COULD NOT RUN -- a tool it needs is absent, or its input is
#      missing. Reserved for exactly this; never for "found a problem" and
#      never for a usage error (use 64, EX_USAGE, for that).
#   *  the check ran and found a problem
#
# A sub-check that cannot tell the two apart must return the problem code: the
# dangerous mistake is reporting "could not be checked" for a real failure,
# because that reads as nobody's fault.

failed=''
unchecked=''

run() { # run <label> <command...>
    label=$1
    shift
    printf '\n=== %s ===\n' "${label}"
    # Capture the status from the command itself. `$?` read after a bare `if`
    # is NOT the condition's status -- POSIX gives an `if` whose branches did
    # not run an exit status of 0 -- so reading it there sorted every failure
    # into the same bucket and the third verdict never fired. The arm named
    # "an unrunnable check is NOT called failed" is what caught that.
    status=0
    "$@" || status=$?
    if [ "${status}" -eq 0 ]; then
        return 0
    elif [ "${status}" -eq 2 ]; then
        unchecked="${unchecked} ${label}"
    else
        failed="${failed} ${label}"
    fi
}

verdict() { # verdict  -> 0 if everything ran and passed, 1 otherwise
    printf '\n'
    if [ -n "${unchecked}" ]; then
        echo "COULD NOT BE CHECKED:${unchecked}"
        echo "  Those checks did not run, so nothing here says whether they would"
        echo "  pass. This is a fault in this machine, not in the tree. Install"
        echo "  what they need rather than skipping them."
    fi
    if [ -n "${failed}" ]; then
        echo "FAILED:${failed}"
    fi
    if [ -n "${failed}" ] || [ -n "${unchecked}" ]; then
        return 1
    fi
    echo "all checks passed"
    return 0
}

#!/bin/bash
# Lu IDE orphan reconciliation (IDE-03 section 7): at each start, end any
# job still running from before (Lu or the sandbox stopped mid-job) and
# print its id, so Lu can mark it "ended uncertainly".
# Installed root-owned at /usr/local/lib/lu-ide/reconcile.
set -u
seen=""
if [ -d /sys/fs/cgroup/lu-ide ]; then
    for cg in /sys/fs/cgroup/lu-ide/*/; do
        [ -d "$cg" ] || continue
        job=$(basename "$cg")
        # A finished job leaves an empty group: just remove it.
        if [ "$(wc -l < "${cg}cgroup.procs" 2>/dev/null || echo 0)" = "0" ]; then rmdir "$cg" 2>/dev/null; continue; fi
        seen="$seen $job"
    done
fi
for p in /proc/[0-9]*; do
    j=$(tr '\0' '\n' < "$p/environ" 2>/dev/null | sed -n 's/^LU_JOB=//p' | head -n1)
    [ -n "$j" ] && case " $seen " in *" $j "*) ;; *) seen="$seen $j" ;; esac
done
for job in $seen; do
    left=$(/usr/local/lib/lu-ide/kill "$job" | sed -n 's/^left //p')
    echo "ended $job left ${left:-0}"
done

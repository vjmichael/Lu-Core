#!/bin/bash
# Lu IDE job kill (IDE-03 section 7): end every process of a job, then
# check none is left. Installed root-owned at /usr/local/lib/lu-ide/kill.
# Prints "left N" (0 means the job is gone).
#
# usage: kill JOB
set -u
job="${1:-}"
case "$job" in "" | *[!A-Za-z0-9_-]*) echo "lu-kill: bad job id" >&2; exit 125 ;; esac
cg="/sys/fs/cgroup/lu-ide/$job"

by_environ() {
    # Every process that carries the job's marker, detached ones included.
    for p in /proc/[0-9]*; do
        if tr '\0' '\n' < "$p/environ" 2>/dev/null | grep -qx "LU_JOB=$job"; then
            echo "${p#/proc/}"
        fi
    done
}

# Nothing running (the usual case after a normal end): done at once.
if [ ! -s "$cg/cgroup.procs" ] && [ -z "$(by_environ)" ]; then
    [ -d "$cg" ] && rmdir "$cg" 2>/dev/null
    echo "left 0"
    exit 0
fi
# Ask nicely first, then a short grace period.
if [ -d "$cg" ]; then
    for pid in $(cat "$cg/cgroup.procs" 2>/dev/null); do kill -TERM "$pid" 2>/dev/null; done
fi
for pid in $(by_environ); do kill -TERM "$pid" 2>/dev/null; done
sleep 2
# Then everything.
if [ -f "$cg/cgroup.kill" ]; then
    echo 1 > "$cg/cgroup.kill" 2>/dev/null
fi
for pid in $(by_environ); do kill -KILL "$pid" 2>/dev/null; done
sleep 0.5
left=0
if [ -d "$cg" ]; then
    left=$(wc -l < "$cg/cgroup.procs" 2>/dev/null || echo 0)
    [ "$left" = "0" ] && rmdir "$cg" 2>/dev/null
fi
more=$(by_environ | wc -l)
echo "left $((left + more))"

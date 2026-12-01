#!/bin/bash
# Lu IDE launcher (IDE-03 section 7). Installed root-owned at
# /usr/local/lib/lu-ide/launch. It runs as root only to put the job in a
# control group of its own; the command itself runs as the unprivileged
# user lu, in the project folder, with a clean environment.
#
# usage: launch JOB CWD [NAME=VALUE ...] -- COMMAND
set -u
job="${1:-}"
cwd="${2:-}"
shift 2 || exit 125
case "$job" in "" | *[!A-Za-z0-9_-]*) echo "lu-launch: bad job id" >&2; exit 125 ;; esac
envs=("LU_JOB=$job" "HOME=/home/lu" "USER=lu" "LOGNAME=lu" "LANG=C.UTF-8" "TERM=dumb"
      "PATH=/home/lu/.local/bin:/home/lu/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do
    case "$1" in
        [A-Za-z_]*=*) envs+=("$1") ;;
        *) echo "lu-launch: bad environment entry" >&2; exit 125 ;;
    esac
    shift
done
[ "${1:-}" = "--" ] || { echo "lu-launch: missing --" >&2; exit 125; }
shift
command="$*"
jobdir="/home/lu/.lu-ide/jobs/$job"
install -d -o lu -g lu -m 0755 "/home/lu/.lu-ide/jobs" "$jobdir" "$jobdir/crash"

# The job's control group: timeout and cancel end every process in it.
cg="/sys/fs/cgroup/lu-ide/$job"
if grep -q " /sys/fs/cgroup cgroup2 " /proc/mounts && mkdir -p "$cg" 2>/dev/null; then
    echo $$ > "$cg/cgroup.procs" 2>/dev/null || cg=""
else
    cg=""
fi
[ -n "$cg" ] && echo "cgroup" > "$jobdir/kill-mode" || echo "environ" > "$jobdir/kill-mode"
chown lu:lu "$jobdir/kill-mode"

if [ ! -d "$cwd" ]; then
    echo "lu-launch: the folder $cwd does not exist in the sandbox" >&2
    echo 125 > "$jobdir/exit"
    exit 125
fi
cd "$cwd" || exit 125
setpriv --reuid=lu --regid=lu --init-groups --reset-env env -i "${envs[@]}" bash -lc "$command"
rc=$?
echo "$rc" > "$jobdir/exit"
exit "$rc"

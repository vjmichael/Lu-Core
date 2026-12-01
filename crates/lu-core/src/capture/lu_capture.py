# Lu IDE crash capture, level 0 (IDE-07). Installed by Lu next to its own
# sitecustomize.py; loaded only when LU_IDE_JOB_DIR is set. It never imports
# the project's code, never changes the program's exit status or traceback,
# and does nothing when the program ends normally.
#
# Limits (owner answer IDE-07 Q2): locals only for frames in project files,
# at most 20 variables per frame, 200 characters per value, 15 frames
# (innermost first), 64 KB per record.
import os
import sys

MAX_VARS, MAX_VALUE, MAX_FRAMES, MAX_BYTES = 20, 200, 15, 64 * 1024
_installed = False


def _setup():
    import reprlib

    job = os.environ.get("LU_IDE_JOB_DIR")
    if not job:
        return None
    crash = os.path.join(job, "crash")
    os.makedirs(crash, exist_ok=True)
    root = os.path.abspath(os.environ.get("LU_IDE_PROJECT") or os.getcwd())
    r = reprlib.Repr()
    r.maxstring = MAX_VALUE
    r.maxother = MAX_VALUE
    r.maxlist = r.maxtuple = r.maxset = r.maxdict = 20
    r.maxlevel = 3
    return crash, root, r


_state = None


def _project(path):
    if not _state:
        return False
    p = os.path.abspath(path)
    low = p.lower()
    return p.startswith(_state[1] + os.sep) and "site-packages" not in low and (os.sep + ".venv" + os.sep) not in low


def _show(v):
    # Showing a value runs its code: never let that break the capture.
    try:
        s = _state[2].repr(v)
    except BaseException as e:  # noqa: BLE001
        s = "<not shown: %s>" % type(e).__name__
    return s[:MAX_VALUE]


def _text(e):
    # The exception's own message, as the traceback prints it.
    try:
        return str(e)[:MAX_VALUE]
    except BaseException as x:  # noqa: BLE001
        return "<not shown: %s>" % type(x).__name__


def _frames(tb):
    import traceback

    out = []
    for fr, line in traceback.walk_tb(tb):
        co = fr.f_code
        proj = _project(co.co_filename)
        item = {"function": co.co_name, "file": co.co_filename, "line": line, "project": proj}
        if proj:
            loc = []
            try:
                items = list(fr.f_locals.items())
            except BaseException:  # noqa: BLE001
                items = []
            for i, (k, v) in enumerate(items):
                if i >= MAX_VARS:
                    loc.append(["…", "%d more not shown" % (len(items) - MAX_VARS)])
                    break
                loc.append([str(k), _show(v)])
            item["locals"] = loc
        out.append(item)
    out.reverse()
    return out[:MAX_FRAMES]


def chain(e):
    """The exception and what it was raised from (and exception groups)."""
    parts, seen = [], set()
    while e is not None and id(e) not in seen and len(parts) < 5:
        seen.add(id(e))
        p = {"type": type(e).__name__, "message": _text(e), "frames": _frames(e.__traceback__)}
        subs = getattr(e, "exceptions", None)
        if subs:
            p["group"] = [{"type": type(x).__name__, "message": _text(x)} for x in list(subs)[:10]]
        parts.append(p)
        e = e.__cause__ or (None if e.__suppress_context__ else e.__context__)
    return parts


def write(rec):
    if not _state:
        return
    try:
        import json
        import time

        data = json.dumps(rec, default=str)
        if len(data) > MAX_BYTES:
            for p in rec.get("chain", []):
                for f in p.get("frames", []):
                    f.pop("locals", None)
            rec.setdefault("notes", []).append("locals cut: the record was over 64 KB")
            data = json.dumps(rec, default=str)[:MAX_BYTES]
        name = os.path.join(_state[0], "py-%d-%d.json" % (os.getpid(), int(time.time() * 1000)))
        with open(name, "w", encoding="utf-8") as fh:
            fh.write(data)
    except BaseException:  # noqa: BLE001
        pass


def install():
    global _installed, _state
    if _installed:
        return
    _installed = True
    try:
        _state = _setup()
        if not _state:
            return
        import faulthandler
        import threading

        prev = sys.excepthook

        def hook(t, e, tb):
            try:
                if not issubclass(t, (KeyboardInterrupt, SystemExit)):
                    write({"kind": "EXCEPTION", "thread": "main", "chain": chain(e)})
            except BaseException:  # noqa: BLE001
                pass
            prev(t, e, tb)

        sys.excepthook = hook

        prev_t = threading.excepthook

        def thook(a):
            try:
                write({"kind": "EXCEPTION", "thread": getattr(a.thread, "name", "?"), "chain": chain(a.exc_value)})
            except BaseException:  # noqa: BLE001
                pass
            prev_t(a)

        threading.excepthook = thook

        prev_u = sys.unraisablehook

        def uhook(u):
            try:
                if u.exc_value is not None:
                    write({"kind": "EXCEPTION", "thread": "unraisable", "chain": chain(u.exc_value)})
            except BaseException:  # noqa: BLE001
                pass
            prev_u(u)

        sys.unraisablehook = uhook
        # Native faults: Python stacks of all threads (to stderr).
        if not faulthandler.is_enabled():
            faulthandler.enable(all_threads=True)
        # Level 1: just before the command's time limit, dump every thread.
        after = os.environ.get("LU_IDE_DUMP_AFTER")
        if after:
            fh = open(os.path.join(_state[0], "hang-%d.txt" % os.getpid()), "w", encoding="utf-8")
            faulthandler.dump_traceback_later(float(after), repeat=False, file=fh, exit=False)
    except BaseException:  # noqa: BLE001
        pass

# Lu IDE crash capture: started through PYTHONPATH (owner answer IDE-07 Q1).
# First runs the sitecustomize that would have run without Lu (the
# project's or the environment's), then installs Lu's hooks. If anything
# goes wrong, Lu steps aside and the program runs as it would anyway.
import os
import sys


def _lu_chain():
    here = os.path.dirname(os.path.abspath(__file__))
    try:
        import importlib.machinery
        import importlib.util

        path = [p for p in sys.path if os.path.abspath(p or ".") != here]
        spec = importlib.machinery.PathFinder.find_spec("sitecustomize", path)
        if spec and spec.origin and os.path.dirname(os.path.abspath(spec.origin)) != here:
            mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(mod)
    except Exception:  # noqa: BLE001
        pass


_lu_chain()
try:
    import lu_capture

    lu_capture.install()
except Exception:  # noqa: BLE001
    pass

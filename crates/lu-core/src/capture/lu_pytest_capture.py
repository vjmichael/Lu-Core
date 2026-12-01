# Lu IDE crash capture for pytest (loaded through PYTEST_PLUGINS): records
# the locals of a failing test's project frames. Test results are unchanged.
import pytest

try:
    import lu_capture
except Exception:  # noqa: BLE001
    lu_capture = None


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item, call):
    outcome = yield
    try:
        rep = outcome.get_result()
        if lu_capture and rep.when == "call" and rep.failed and call.excinfo is not None:
            lu_capture.install()
            lu_capture.write({"kind": "TEST", "test": item.nodeid, "chain": lu_capture.chain(call.excinfo.value)})
    except Exception:  # noqa: BLE001
        pass

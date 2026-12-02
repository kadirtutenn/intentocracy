"""Failure-injection audit (M17f): each injected fault class must be attributed to the right cause BEFORE any
reputation change. Only a failed deterministic check on a model's own artifact may be MODEL/merit."""
import pytest

from intentocracy import verify
from intentocracy.adapters import ExecResult


def res(**kw):
    base = dict(exit_code=0, stdout="", stderr="", wall_time_s=1.0, final_text='{"STATUS":"DONE","RESULT":"x"}', usage={})
    return ExecResult(**{**base, **kw})


def chk(code=1, tail="AssertionError"):
    return {"passed": code == 0, "results": [{"cmd": "c", "exit_code": code, "tail": tail}], "seconds": 0.1}


DONE, PARTIAL, FAILED = {"STATUS": "DONE"}, {"STATUS": "PARTIAL"}, {"STATUS": "FAILED"}

PROVIDER_TEXT = [
    "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 4h",
    "RESOURCE_EXHAUSTED (code 429)", "HTTP 429 Too Many Requests", "rate limit exceeded", "Your credit balance is too low",
    "API overloaded_error", "401 Unauthorized", "insufficient_quota", "billing hard limit has been reached",
    "model is currently overloaded, try again later", "Service Unavailable (503)", "connection reset by peer",
    "Could not resolve host: api.example.com", "ECONNREFUSED 127.0.0.1:443",
]


@pytest.mark.parametrize("text", PROVIDER_TEXT)
def test_provider_faults_are_environment_not_executor_failures(text):
    assert verify.attribute(res(error=text, final_text=None, exit_code=1), None, None) == "ENVIRONMENT"


def test_timeout_and_missing_binary_are_environment():
    assert verify.attribute(res(timed_out=True, error="timed out after 900s", final_text=None), None, None) == "ENVIRONMENT"
    assert verify.attribute(res(error="missing binary: agy", final_text=None), None, None) == "ENVIRONMENT"


def test_unknown_runtime_error_is_tool_not_model():
    assert verify.attribute(res(error="segfault in cli", final_text=None, exit_code=139), None, None) == "TOOL"


@pytest.mark.parametrize("name,kw,expected", [
    ("no output at all", dict(wr=None, text=None), "TOOL"),
    ("prose instead of contract", dict(wr=None, text="I fixed it"), "MODEL"),
    ("worker says FAILED", dict(wr=FAILED), "MODEL"),
    ("partial after permission denial", dict(wr=PARTIAL, usage={"permission_denials": 2}), "PERMISSION"),
    ("partial without denial", dict(wr=PARTIAL), "MODEL"),
])
def test_unverified_run_attribution(name, kw, expected):
    r = res(final_text=kw.get("text", "x"), usage=kw.get("usage", {}))
    assert verify.attribute(r, kw.get("wr"), None) == expected, name


@pytest.mark.parametrize("name,checks,expected", [
    ("assertion failure on the artifact", chk(1, "AssertionError: 3 != 5"), "MODEL"),
    ("verifier cannot execute", chk(127, "bash: pytestx: command not found"), "VERIFICATION"),
    ("host lacks tool output", chk(1, "xcrun: error: unable to find utility swift"), "ENVIRONMENT"),
    ("dependency resolution", chk(1, "ERROR: No matching distribution found for foo"), "DEPENDENCY"),
    ("sandbox blocked verifier", chk(1, "Operation not permitted"), "ENVIRONMENT"),
])
def test_check_failure_attribution(name, checks, expected):
    assert verify.attribute(res(), DONE, checks, write=True, changed=["a.py"]) == expected, name


def test_worker_done_with_failing_check_is_model_and_counts_for_merit():
    c = chk(1)
    f = verify.attribute(res(), DONE, c, write=True, changed=["a.py"])
    assert f == "MODEL" and verify.counts_for_merit(f, c) and verify.report_conflict("DONE", "failed", False)


def test_environment_failure_never_counts_for_merit():
    c = chk(1, "no space left on device")
    f = verify.attribute(res(), DONE, c, write=True, changed=["a.py"])
    assert f == "ENVIRONMENT" and not verify.counts_for_merit(f, c)


def test_read_only_contract_with_failing_check_is_unattainable_not_model():
    assert verify.attribute(res(), DONE, chk(1), write=False) == "VERIFICATION"


def test_untouched_tree_cannot_be_accepted_on_a_baseline_pass():
    assert verify.attribute(res(), DONE, chk(0), write=True, changed=[], require_change=True) == "VERIFICATION"


def test_passing_authoritative_checks_outrank_a_failed_report():
    assert verify.attribute(res(), FAILED, chk(0), write=True, changed=["a.py"], authoritative=True) is None


def test_honest_uncertainty_is_not_punished():
    assert verify.attribute(res(), {"STATUS": "INSUFFICIENT_EVIDENCE"}, None) is None

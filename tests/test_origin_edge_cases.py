"""Check output decides who broke it: a dependency resolver or a missing host toolchain is not the executor's defect,
while an ordinary failing assertion is."""
from intentocracy import verify
from intentocracy.adapters import ExecResult


def failing(tail):
    return {"passed": False, "results": [{"cmd": "c", "exit_code": 1, "seconds": 0.1, "tail": tail}], "seconds": 0.1}


def test_origin_dependency_and_environment_patterns():
    done = ExecResult(0, "", "", 1.0, final_text="ok")
    cases = [("npm ERR! code ERESOLVE\nnpm ERR! unable to resolve dependency tree", "DEPENDENCY", "dependency"),
             ("xcrun: error: invalid active developer path", "ENVIRONMENT", "verifier_environment"),
             ("E   AssertionError: assert 1 == 2", "MODEL", "implementation_defect")]
    for tail, failure, where in cases:
        checks = failing(tail)
        assert verify.attribute(done, {"STATUS": "DONE"}, checks, changed=["f"]) == failure, tail
        assert verify.origin(failure, checks, changed=["f"]) == where, tail

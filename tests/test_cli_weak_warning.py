from intentocracy.cli import warn_weak


def test_warn_weak(capsys):
    warn_weak(["true", "pytest -q"])
    err = capsys.readouterr().err
    assert err.startswith("warning: check cannot fail")
    assert "true" in err
    assert "pytest" not in err

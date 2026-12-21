from intentocracy.outindex import excerpt


def _file(name, body):
    return f"diff --git a/{name} b/{name}\n--- a/{name}\n+++ b/{name}\n" + "".join(f"+{body} line {i}\n" for i in range(200))


def test_fits_unchanged():
    assert excerpt("small", "q", 6000) == "small"


def test_late_relevant_file_survives_and_omissions_are_named():
    diff = "".join(_file(f"pkg/mod{i}.py", "noise") for i in range(6)) + _file("auth/login.py", "password hashing")
    out = excerpt(diff, "fix password hashing in login", 6000)
    assert len(out) <= 6000 and "auth/login.py" in out.split("[...")[0]      # blind [:6000] would have cut it
    assert "omitted" in out and "pkg/mod" in out.split("not shown:")[1]

import stat

import pytest

from intentocracy import keys


def test_keys_are_stored_private_listed_masked_and_reach_agents(tmp_path):
    assert all(not r["set"] for r in keys.listing(tmp_path))
    row = keys.put("openai", "  sk-test-0123456789abcdef  ", tmp_path)
    assert row == {"provider": "openai", "label": "OpenAI", "env": ["OPENAI_API_KEY", "CODEX_API_KEY"],
                   "set": True, "hint": "…cdef"}
    assert stat.S_IMODE((tmp_path / "keys.json").stat().st_mode) == 0o600
    assert "sk-test" not in str(keys.listing(tmp_path))
    env = keys.agent_env({"PATH": "/bin"}, tmp_path)
    assert env == {"PATH": "/bin", "OPENAI_API_KEY": "sk-test-0123456789abcdef", "CODEX_API_KEY": "sk-test-0123456789abcdef"}
    assert keys.scrub("leaked sk-test-0123456789abcdef here", tmp_path) == "leaked [REDACTED] here"
    assert not keys.remove("openai", tmp_path)["set"]
    assert keys.agent_env({}, tmp_path) == {}


@pytest.mark.parametrize("provider,key", [("nope", "sk-0123456789abcdef"), ("anthropic", "short"),
                                          ("anthropic", "sk-ant has spaces inside it"), ("anthropic", "")])
def test_bad_input_is_refused_without_echoing_the_key(tmp_path, provider, key):
    with pytest.raises(ValueError) as e:
        keys.put(provider, key, tmp_path)
    assert not key or key not in str(e.value)
    assert not (tmp_path / "keys.json").exists()


def test_corrupt_file_reads_as_empty(tmp_path):
    (tmp_path / "keys.json").write_text("{not json")
    assert keys.agent_env({}, tmp_path) == {}


def test_keys_api_never_returns_the_key(tmp_path, monkeypatch, conn):
    from intentocracy.config import load_settings
    from intentocracy.daemon import Client, ControlPlane, serve
    from tests.test_daemon import free_port
    monkeypatch.setenv("INTENTOCRACY_PORT", str(free_port()))
    monkeypatch.setenv("OLLAYA_BASE_URL", "http://127.0.0.1:9")
    s = load_settings()
    httpd, pl = serve(s, ControlPlane(s), block=False)
    try:
        c = Client(s)
        assert c.post("/keys/anthropic", {"key": "sk-ant-test-0123456789"})["hint"] == "…6789"
        assert "sk-ant-test" not in str(c.get("/keys"))
        with pytest.raises(RuntimeError):
            c.post("/keys/anthropic", {"key": "bad key"})
        assert keys.agent_env({}, s.home) == {"ANTHROPIC_API_KEY": "sk-ant-test-0123456789"}
        assert not c.post("/keys/anthropic/delete")["set"]
    finally:
        pl.stopping.set()
        httpd.shutdown()


def test_hardening_private_home_loopback_client_and_verify_scrub(tmp_path, monkeypatch, conn):
    import dataclasses
    import subprocess
    from intentocracy import verify
    from intentocracy.config import load_settings
    from intentocracy.daemon import Client, ControlPlane
    monkeypatch.setenv("OLLAYA_BASE_URL", "http://127.0.0.1:9")
    s = load_settings()
    s.home.chmod(0o755)
    ControlPlane(s)
    assert stat.S_IMODE(s.home.stat().st_mode) == 0o700   # other accounts on the Mac cannot read Core's data
    with pytest.raises(ValueError):
        Client(dataclasses.replace(s, host="10.0.0.5"))   # the token never leaves loopback
    keys.put("openai", "sk-proj-verifyleak-0123456789", s.home)
    r = verify._run_check("leak", "echo sk-proj-verifyleak-0123456789", tmp_path, str(tmp_path), 10, subprocess.run, True)
    assert "verifyleak" not in r["tail"] + r["raw"]

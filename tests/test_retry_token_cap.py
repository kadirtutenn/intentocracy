from intentocracy import breakers


def _failure(run_id):
    return {"run_id": run_id, "failure_type": "ENVIRONMENT", "origin": None, "signature": run_id}


def test_retry_stops_once_failed_attempts_spent_the_token_cap(conn, monkeypatch):
    monkeypatch.setattr(breakers, "tokens_spent", lambda *a, **k: {"total": breakers.MAX_RETRY_TOKENS})
    assert "token cap" in breakers.retry_stop_reason(conn, [_failure("run_a")], 10)


def test_retry_continues_below_the_cap(conn, monkeypatch):
    monkeypatch.setattr(breakers, "tokens_spent", lambda *a, **k: {"total": 1000})
    assert breakers.retry_stop_reason(conn, [_failure("run_a")], 10) is None

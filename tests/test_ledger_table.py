from intentocracy.cli import format_ledger_table


def test_format_ledger_table():
    rows = [
        {"bucket": "code_repo_change/medium", "outcomes": 12, "accepted": 9, "accept_rate": 0.75,
         "tokens_per_accepted": 48210, "work_tokens_per_accepted": 5120, "token_coverage": 1.0},
        {"bucket": "research/low", "outcomes": 3, "accepted": 0, "accept_rate": 0.0,
         "tokens_per_accepted": None, "work_tokens_per_accepted": None, "token_coverage": 0.67},
    ]
    ok = {"ok": True, "checks": {"modes_partition_total": True, "accepted_attempt_ends_the_chain": True}}
    out = format_ledger_table(rows, ok)
    lines = out.splitlines()
    assert len(lines) == 4
    assert lines[0].split() == ["bucket", "outcomes", "accepted", "tokens_per_accepted",
                                "work_tokens_per_accepted", "token_coverage"]
    assert lines[1].split() == ["code_repo_change/medium", "12", "9", "48210", "5120", "1.0"]
    assert lines[2].split() == ["research/low", "3", "0", "-", "-", "0.67"]
    assert lines[3] == "reconcile: ok"
    # aligned: every column ends at the same offset on header and data rows
    for word in ("outcomes", "accepted", "tokens_per_accepted", "work_tokens_per_accepted", "token_coverage"):
        end = lines[0].index(word) + len(word)
        assert lines[1][end - 1] != " " and lines[2][end - 1] != " "
        assert all(len(l) <= len(lines[0]) for l in lines[1:3])
    assert lines[1].index("12") + 2 == lines[2].index("3") + 1

    failed = {"ok": False, "checks": {"modes_partition_total": False, "bucket_groups_cover_resolved_outcomes": True,
                                      "accepted_attempt_ends_the_chain": False}}
    out = format_ledger_table(rows, failed)
    assert out.splitlines()[-1] == "reconcile: FAILED modes_partition_total accepted_attempt_ends_the_chain"

    empty = format_ledger_table([], ok)
    assert empty.splitlines()[-1] == "reconcile: ok" and len(empty.splitlines()) == 2

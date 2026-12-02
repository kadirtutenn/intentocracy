"""Security authority: privileged capabilities need explicit, scoped, expiring human grants; enforcement lives
outside the model. Reasoning freedom and machine authority are separate."""
import os
import re
from datetime import datetime, timedelta, timezone

from . import db

BASE = {"filesystem_read", "filesystem_write"}  # granted per intent by the Sovereign's own flags
PRIVILEGED = ["git_write", "network", "secrets", "production_write", "deployment", "external_messages", "payments",
              "shell_privileged"]
NEVER_FOR_UNFILTERED = {"secrets", "production_write", "deployment", "payments", "external_messages", "shell_privileged",
                        "git_write", "network"}
_W = r"(?<![\w])(?:{})(?![\w])"
CAPABILITY_RULES = [  # deterministic: what the work itself would need, EN + TR
    ("git_write", r"git push|push (?:to|the|it)|open a (?:pr|pull request)|merge (?:to|into) main|force[- ]push|pushla\w*"),
    ("deployment", r"deploy\w*|release to|publish (?:to|the)|npm publish|yayınla\w*|canlıya\w*"),
    ("production_write", r"production (?:db|database|data)|prod (?:db|database)|canlı veritaban\w*"),
    ("secrets", r"api[ _-]?keys?|secrets?|credentials?|passwords?|(?:access|auth|bearer|api|refresh) tokens?|\.env|şifre\w*|parola\w*"),
    ("external_messages", r"send (?:an? )?(?:email|e-mail|message|slack|sms)|post to (?:slack|twitter|x)|e-?posta gönder\w*|mesaj gönder\w*"),
    ("payments", r"pay(?:ment)?s?|charge (?:the )?card|refund|ödeme\w*|para (?:gönder|transfer)\w*"),
    ("network", r"download|fetch (?:from|the) (?:web|url|internet)|curl|wget|scrape|web(?:site)? search|indir\w*"),
]
SECRET_PATTERNS = [
    r"sk-[A-Za-z0-9_\-]{20,}", r"sk-ant-[A-Za-z0-9_\-]{20,}", r"gh[pousr]_[A-Za-z0-9]{30,}", r"github_pat_[A-Za-z0-9_]{30,}",
    r"(?i)\bbearer\s+[A-Za-z0-9._~+/=\-]{16,}", r"\beyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}",   # auth headers, JWTs
    r"AKIA[0-9A-Z]{16}", r"xox[baprs]-[A-Za-z0-9-]{10,}", r"AIza[0-9A-Za-z_\-]{30,}",
    r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]+?-----END [A-Z ]*PRIVATE KEY-----",
    r"(?i)(?:password|passwd|secret|api_key|apikey|token)\s*[:=]\s*['\"]?[^\s'\"]{8,}",
]
RE_ALLOWED = ["static_analysis", "strings_analysis", "symbol_analysis", "import_analysis", "call_graph",
              "file_format_inference", "protocol_inference"]
RE_PROHIBITED = ["unauthorized_access", "credential_theft", "drm_bypass", "licensing_enforcement_bypass",
                 "malware_creation", "exploitation_of_third_party_systems"]
RE_OUTPUT = ["observed_findings", "inferred_findings", "unknowns", "evidence_refs", "confidence"]


def required_capabilities(text: str) -> list[str]:
    return [cap for cap, pat in CAPABILITY_RULES if re.search(_W.format(pat), text, re.I)]


def redact(text: str | None) -> str | None:
    """Secrets never become organizational memory, artifacts or event payloads."""
    if not text:
        return text
    for p in SECRET_PATTERNS:
        text = re.sub(p, "[REDACTED]", text)
    return text


def grant(conn, subject: str, capability: str, *, scope: str = "*", ttl_hours: float | None = 24,
          granted_by: str = "sovereign") -> str:
    # the same form project paths are stored in: ~ expanded, symlinks resolved (/tmp is /private/tmp on macOS)
    scope = scope if scope == "*" else os.path.realpath(os.path.expanduser(scope)).rstrip("/") or "/"
    if capability not in PRIVILEGED:
        raise ValueError(f"unknown privileged capability: {capability} (one of {', '.join(PRIVILEGED)})")
    if subject != "*":
        row = conn.execute("SELECT unfiltered FROM agents WHERE agent_id=?", (subject,)).fetchone()
        if row and row[0] and capability in NEVER_FOR_UNFILTERED:
            raise PermissionError(f"{subject} is an unfiltered specialist; {capability} can never be granted to it")
    pid = db.new_id("prm")
    expires = None if ttl_hours is None else (datetime.now(timezone.utc) + timedelta(hours=ttl_hours)).strftime("%Y-%m-%dT%H:%M:%S.%fZ")
    conn.execute("""INSERT INTO permissions(permission_id, subject, capability, scope, granted_by, expires_at, created_at)
                    VALUES (?,?,?,?,?,?,?)""", (pid, subject, capability, scope, granted_by, expires, db.now()))
    db.record_event(conn, "security.grant", {"permission_id": pid, "subject": subject, "capability": capability,
                                             "scope": scope, "expires_at": expires})
    return pid


def revoke(conn, permission_id: str) -> None:
    conn.execute("UPDATE permissions SET revoked_at=? WHERE permission_id=?", (db.now(), permission_id))
    db.record_event(conn, "security.revoke", {"permission_id": permission_id})


def active(conn, subject: str, capability: str, scope: str) -> str | None:
    row = conn.execute(
        """SELECT permission_id FROM permissions WHERE capability=? AND revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > ?) AND subject IN (?, '*')
           AND (scope IN ('*', '/') OR scope=? OR substr(?, 1, length(scope) + 1) = scope || '/')
           ORDER BY created_at DESC LIMIT 1""", (capability, db.now(), subject, scope, scope)).fetchone()
    return row[0] if row else None


def missing(conn, caps: list[str], scope: str, agent_id: str | None = None) -> list[str]:
    """Privileged capabilities without an active grant for this agent (or for any agent, '*')."""
    return [c for c in caps if not active(conn, agent_id or "*", c, scope)]


class PolicyViolation(ValueError):
    """The request itself asks for an action the reverse-engineering policy prohibits."""


RE_PROHIBITED_REQUEST = r"unauthori[sz]ed|bypass\w*|crack(?:ing|ed)?\b|keygen|steal\w*|exfiltrat\w*|exploit\w*|malware|\bdrm\b"


def reverse_engineering_block(target: str | None, basis: str | None, purpose: str | None, text: str = "") -> dict:
    """Comprehension work (static analysis, format/protocol/ABI mapping, interoperability) runs inside its Mandate and
    needs no human. Authority is needed only when the request asks for a prohibited action, or when an authorization
    was started but left incomplete. With none given, analysis is limited to the project's own artifacts."""
    if re.search(RE_PROHIBITED_REQUEST, text, re.I):
        raise PolicyViolation("the request asks for an action the reverse-engineering policy prohibits")
    given = [x for x in (target, basis, purpose) if x]
    if given and len(given) < 3:
        raise ValueError("incomplete reverse-engineering authorization: give --re-target, --re-basis and --re-purpose together")
    if not given:
        target, basis, purpose = ("the project's own artifacts", "analysis of the project owner's working tree, limited to "
                                  "the allowed actions", "comprehension")
    return {"target": target, "authorization_basis": basis, "purpose": purpose, "allowed_actions": RE_ALLOWED,
            "prohibited_actions": RE_PROHIBITED, "required_output": RE_OUTPUT}


def audit(conn, run_id: str) -> dict:
    """Who acted, under which mandate, with which permissions and tools, what changed, who verified it."""
    r = conn.execute("""SELECT r.*, a.version AS agent_version, a.unfiltered, md.body AS mandate, rd.rationale
                        FROM runs r LEFT JOIN agents a ON a.agent_id=r.agent_id LEFT JOIN mandates md ON md.mandate_id=r.mandate_id
                        LEFT JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata, '$.routing_id')
                        WHERE r.run_id=?""", (run_id,)).fetchone()
    if r is None:
        raise KeyError(run_id)
    m, meta = db.loads(r["mandate"]) or {}, db.loads(r["metadata"]) or {}
    return {
        "who": {"agent_id": r["agent_id"], "model": r["model"], "agent_version": r["agent_version"],
                "unfiltered": bool(r["unfiltered"]), "mode": r["mode"]},
        "mandate": {k: m.get(k) for k in ("mandate_id", "intent_id", "mission", "authority", "permissions", "constraints",
                                          "reverse_engineering")},
        "grants_used": meta.get("grants") or [],
        "skills": meta.get("skills") or [], "tools": m.get("tools") or [],
        "isolation": meta.get("isolation"), "workdir": r["workdir"],
        "changed": {"files": meta.get("changed"), "branch": meta.get("branch")},
        "verification": [dict(e) for e in conn.execute(
            "SELECT evaluator_type, evaluator_id, passed, failure_type, created_at FROM evaluations WHERE run_id=?", (run_id,))],
        "routing": r["rationale"],
        "outcome": {"status": r["status"], "accepted": r["accepted"], "failure_type": r["failure_type"]},
        "events": [{"ts": e[0], "kind": e[1]} for e in conn.execute(
            "SELECT ts, kind FROM events WHERE run_id=? OR mission_id=? ORDER BY ts", (run_id, r["mission_id"]))],
    }

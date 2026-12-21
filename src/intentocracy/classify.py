"""Classification policy: hard deterministic rules -> (history, later) -> Ollaya -> calibrated decision."""
import re
from dataclasses import asdict, dataclass, field

from . import db
from .ollaya import OllayaClient, OllayaUnavailable, consult

RISK_ORDER = ["low", "medium", "high", "critical"]
OLLAYA_RISK_CONFIDENCE = 0.6
OLLAYA_BUCKET_CONFIDENCE = 0.4

_W = r"(?<![\w])(?:{})(?![\w])"
RISK_RULES = [  # (floor, pattern) English + Turkish
    ("critical", r"drop (?:table|database)|rm -rf|wipe|truncate|payments?|ödeme|para transfer|production database|canlı veritaban\w*"),
    ("high", r"deploy\w*|production|prod|secrets?|credentials?|passwords?|api[ _-]?keys?|(?:access|auth|bearer|api|refresh) tokens?|force[- ]push|"
             r"migrat\w*|şifre\w*|parola\w*|gizli|yayınla\w*|canlı\w*"),
    ("medium", r"delete|remove|sil\w*|kaldır\w*|refactor\w*"),
]
READ_ONLY = r"explain|summari[sz]e|describe|list|read|show|what is|how does|" \
            r"açıkla\w*|özetle\w*|listele\w*|oku\w*|göster\w*|nedir|nasıl|"\
            r"which|where|who|why|what|hangi\w*|nerede|nerde|neden|kimin|kaç|ne yap\w*"   # question words: low only when no risk floor and no mutating verb
TRIVIAL_EDIT = r"typos?|readme|docs?|docstrings?|comments?|yazım hata\w*"
MUTATING = r"fix\w*|add\w*|implement\w*|refactor\w*|write|create|update|change|rename|edit\w*|" \
           r"düzelt\w*|ekle\w*|yaz\w*|oluştur\w*|güncelle\w*|değiştir\w*"
# "do not change anything" asks for no change: a negated verb must not make a question a change request
NEGATED_MUTATION = re.compile(r"\b(?:do(?:n'?t| not)|never|without|must not|should not|no need to)\s+(?:\w+\s+){0,2}?"
                              r"(?:fix|add|implement|refactor|write|create|update|change|rename|edit|modify|touch|alter)\w*\b", re.I)
PROSE_BUCKETS = ("writing", "data_analysis")
PROSE = (r"e-?mails?|blog(?: post)?s?|articles?|essays?|readme|docs|documentation|copy|letters?|announcements?|release notes|changelog|"
         r"newsletters?|tweets?|press release|social posts?|cover letter|makale\w*|e-?posta\w*|blog yaz\w*")
BUCKET_RULES = [
    # prose work first: "write/draft/edit/translate/summarize ... <prose noun>" is writing, not code (writing tests stays testing)
    ("writing", rf"(?:write|draft|rewrite|edit|proofread|polish|compose|translate|summari[sz]e|update|yaz\w*|çevir\w*|düzelt\w*)\b[^.\n]{{0,60}}\b(?:{PROSE})"
                r"|translate\w*|proofread\w*|(?:çevir|tercüme)\w*"),
    ("data_analysis", r"analy[sz]e (?:the |this |our )?(?:data|dataset|csv|spreadsheet|metrics|logs?|numbers)|data analysis|"
                      r"(?:pivot|aggregate|chart|plot) (?:the |this )?(?:data|csv)|statistics of|veri analiz\w*"),
    ("debugging", r"bug|error|exception|crash|fail\w*|hata\w*|çök\w*"),
    ("testing", r"tests?|pytest|unit test|test\w*"),
    ("code_review", r"review|incele\w*"),
    ("devops", r"deploy\w*|ci|docker|build|kurulum"),
    ("research", r"explain|summari[sz]e|describe|what is|how does|açıkla\w*|özetle\w*|nedir|nasıl"),
]


def _mutating(text: str) -> bool:
    return _match(MUTATING, NEGATED_MUTATION.sub(" ", text))


def _match(pattern: str, text: str) -> bool:
    return re.search(_W.format(pattern), text, re.I) is not None


def rule_risk(text: str) -> str | None:
    for level, pattern in RISK_RULES:
        if _match(pattern, text):
            return level
    return None


def rule_bucket(text: str) -> str | None:
    for bucket, pattern in BUCKET_RULES:
        if _match(pattern, text):
            return bucket
    return None


# needs_repository is a property of the question, not of Ollaya's availability: rules decide what they can
REPO_REF = (r"[\w./-]+\.(?:py|swift|js|jsx|ts|tsx|go|rs|java|kt|rb|c|h|cpp|sql|json|toml|ya?ml|md)|"
            r"this (?:project|repo\w*|codebase|file|function|class|module|code)|bu (?:proje\w*|repo\w*|dosya\w*|fonksiyon\w*|sınıf\w*|modül\w*|kod\w*)|"
            r"(?:my|our|the) (?:project|repo\w*|codebase)|projem\w*|kod tabanı\w*|"
            r"which files?|where is|where are|hangi dosya\w*|nerede|nerde")
GENERAL_Q = r"(?:what is|what are|what's|how does|how do|explain|describe|difference between)\b|.*\b(?:nedir|nasıl çalışır)\b"


def rule_needs_repository(text: str) -> bool | None:
    if re.search(REPO_REF, text, re.I):
        return True
    if re.match(GENERAL_Q, text.strip(), re.I) and not _mutating(text):
        return False
    return None


def max_risk(*levels) -> str:
    return max((l for l in levels if l), key=RISK_ORDER.index, default="low")


@dataclass
class Fingerprint:
    bucket: str
    risk: str
    complexity: int
    mutates: bool
    needs_repository: bool | None   # None = unknown: never auto-accepted by the evidence gate, never silently False
    degraded: bool = False
    sources: dict = field(default_factory=dict)
    confidence: dict = field(default_factory=dict)

    def to_dict(self) -> dict:
        return asdict(self)


def classify(conn, text: str, client: OllayaClient | None, *, intent_id=None) -> Fingerprint:
    floor = rule_risk(text)
    obvious_low = floor is None and (
        (_match(READ_ONLY, text) and not _mutating(text)) or _match(TRIVIAL_EDIT, text))
    o_route, o_risk, degraded = {}, {}, False
    if client is not None:
        try:
            o_route = consult(conn, client, "task-router", text, intent_id=intent_id)
            o_risk = consult(conn, client, "risk-gate", text, intent_id=intent_id)
        except OllayaUnavailable as e:
            degraded = True
            db.record_event(conn, "ollaya.unavailable", {"error": str(e)}, intent_id=intent_id)
    else:
        degraded = True

    sources, conf = {}, {}
    # risk: hard floor > obvious-low rule > confident Ollaya > conservative default
    o_level, o_conf = o_risk.get("risk", (None, 0.0))
    if floor:
        risk, sources["risk"] = max_risk(floor, o_level if o_conf >= OLLAYA_RISK_CONFIDENCE else None), "rule"
    elif obvious_low:
        risk, sources["risk"] = "low", "rule"
    elif o_level and o_conf >= OLLAYA_RISK_CONFIDENCE:
        risk, sources["risk"] = o_level, "ollaya"
    else:
        risk, sources["risk"] = "medium", "default"
    conf["risk"] = o_conf

    b, b_conf = o_route.get("bucket", (None, 0.0))
    rb = rule_bucket(text)
    if rb in PROSE_BUCKETS:   # explicit prose/data wording is decided by rule, independent of Ollaya
        bucket, sources["bucket"] = rb, "rule"
    elif b and b_conf >= OLLAYA_BUCKET_CONFIDENCE:
        bucket, sources["bucket"] = b, "ollaya"
    elif rb:
        bucket, sources["bucket"] = rb, "rule"
    else:
        bucket, sources["bucket"] = (b or "other"), ("ollaya" if b else "default")
    conf["bucket"] = b_conf

    rule_mut = _mutating(text)
    o_mut, _ = o_route.get("mutates", (None, 0.0))
    if o_mut is not None and not trusted(conn, "task-router", "mutates"):
        o_mut = None  # calibration says this prediction is not reliable here
    mutates = rule_mut or bool(o_mut and not _match(READ_ONLY, text))
    sources["mutates"] = "rule" if rule_mut else ("ollaya" if o_mut is not None else "default")

    complexity, _ = o_route.get("complexity", (1, 0.0))
    needs_repo = rule_needs_repository(text)
    if needs_repo is not None:
        sources["needs_repository"] = "rule"
    elif "needs_repository" in o_route:
        needs_repo, sources["needs_repository"] = bool(o_route["needs_repository"][0]), "ollaya"
    else:
        sources["needs_repository"] = "unknown"   # Ollaya down and no rule decides: stay unknown, not True/False
    return Fingerprint(bucket, risk, int(complexity), bool(mutates), needs_repo, degraded, sources, conf)


# --- calibration: predictions meet verified outcomes ---
MIN_CALIBRATION_SAMPLES = 10
MIN_TRUSTED_ACCURACY = 0.6
OBSERVABLE = {  # (contract, question) -> (outcome predicate that makes it observable, observed truth)
    ("task-router", "mutates"): (lambda o: o.get("write"), lambda o: o.get("changed", 0) > 0),
    ("completion-gate", "complete"): (lambda o: o.get("verified"), lambda o: bool(o.get("accepted"))),
}


def completion_gate(conn, client, *, mission: str, worker_return: dict | None, checks: dict | None, changed: list,
                    intent_id=None) -> float | None:
    """Supporting evidence only (never replaces deterministic checks); cheap, and it feeds calibration."""
    if client is None or worker_return is None:
        return None
    state = (f"Task: {mission}\nWorker status: {worker_return.get('STATUS')}\nResult: {str(worker_return.get('RESULT'))[:600]}\n"
             f"Evidence: {str(worker_return.get('EVIDENCE'))[:300]}\nFiles changed: {len(changed)}\n"
             f"Checks: {'none' if not checks else ('passed' if checks['passed'] else 'failed')}")
    try:
        d = consult(conn, client, "completion-gate", state, intent_id=intent_id)
    except OllayaUnavailable:
        return None
    value, conf = d["complete"]
    return round(0.5 + (conf / 2 if value else -conf / 2), 4)


def record_outcome(conn, intent_id: str, outcome: dict) -> int:
    n = conn.execute("UPDATE ollaya_decisions SET verified_outcome=? WHERE intent_id=? AND verified_outcome IS NULL",
                     (db.dumps(outcome), intent_id)).rowcount
    conn.commit()
    return n


def calibration(conn) -> list[dict]:
    """Per observable (contract, question): sample count and accuracy, overall and by confidence band."""
    out = []
    for (contract, question), (observable, truth) in OBSERVABLE.items():
        rows = conn.execute("SELECT decision, verified_outcome FROM ollaya_decisions WHERE contract=? "
                            "AND verified_outcome IS NOT NULL", (contract,)).fetchall()
        bands: dict[str, list[int]] = {}
        for r in rows:
            o, d = db.loads(r["verified_outcome"]), db.loads(r["decision"]).get(question)
            if d is None or not observable(o):
                continue
            value, conf = d
            band = "high" if conf >= 0.6 else ("mid" if conf >= 0.3 else "low")
            bands.setdefault(band, []).append(int(bool(value) == truth(o)))
        allv = [x for v in bands.values() for x in v]
        out.append({"contract": contract, "question": question, "n": len(allv),
                    "accuracy": round(sum(allv) / len(allv), 3) if allv else None,
                    "bands": {b: {"n": len(v), "accuracy": round(sum(v) / len(v), 3)} for b, v in bands.items()}})
    return out


def trusted(conn, contract: str, question: str) -> bool:
    """Ollaya stays trusted until verified evidence shows otherwise."""
    for c in calibration(conn):
        if c["contract"] == contract and c["question"] == question and c["n"] >= MIN_CALIBRATION_SAMPLES:
            return c["accuracy"] >= MIN_TRUSTED_ACCURACY
    return True

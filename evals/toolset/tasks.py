"""The fixed keys of this suite (mut-*, hard-*) and their fixture repo, moved here from intentocracy.benchmarks when the
Night Ministry was removed. run.py hands them to evals/discrim/benchmarks.run. The worker may run the verdict check itself."""
import subprocess
from pathlib import Path

FIXTURE = {
    "config.py": "MAX_RETRIES = 3\nTIMEOUT_SECONDS = 45\nREGION = 'eu-west-1'\n",
    "service.py": "from config import MAX_RETRIES\n\n\ndef call(fn):\n    for _ in range(MAX_RETRIES):\n        try:\n"
                  "            return fn()\n        except TimeoutError:\n            continue\n    raise TimeoutError\n",
    "README.md": "# Demo service\n\nRetries are configured in config.py.\n",
}


def _mut(n: int) -> dict:
    """Small mutating, deterministically checkable edits (a baseline suite, not a capability claim). The check runs on
    the produced tree; the fixture is never modified (detached worktree, never applied)."""
    tasks = [
        ("In config.py set MAX_RETRIES to 5.", "import config; assert config.MAX_RETRIES == 5"),
        ("In config.py set TIMEOUT_SECONDS to 90.", "import config; assert config.TIMEOUT_SECONDS == 90"),
        ("In config.py change REGION to 'us-east-1'.", "import config; assert config.REGION == 'us-east-1'"),
        ("Add a function add(a, b) returning a + b to a new file mathx.py.", "import mathx; assert mathx.add(2, 3) == 5"),
        ("Add a function is_even(n) returning True for even n to a new file mathx.py.",
         "import mathx; assert mathx.is_even(4) and not mathx.is_even(3)"),
        ("Add a function clamp(x, lo, hi) to a new file mathx.py that limits x to [lo, hi].",
         "import mathx; assert mathx.clamp(9, 0, 5) == 5 and mathx.clamp(-1, 0, 5) == 0 and mathx.clamp(3, 0, 5) == 3"),
        ("Add a function slugify(s) to a new file textx.py: lowercase, spaces replaced by '-'.",
         "import textx; assert textx.slugify('Hello World') == 'hello-world'"),
        ("Add a function reverse_words(s) to a new file textx.py that reverses word order.",
         "import textx; assert textx.reverse_words('a b c') == 'c b a'"),
        ("Add a function count_vowels(s) to a new file textx.py returning the number of vowels (aeiou, any case).",
         "import textx; assert textx.count_vowels('Education') == 5"),
        ("In config.py add a constant BACKOFF_SECONDS = 2.", "import config; assert config.BACKOFF_SECONDS == 2"),
        ("In config.py add a constant ENV = 'prod'.", "import config; assert config.ENV == 'prod'"),
        ("Add a function fib(n) to a new file mathx.py returning the n-th Fibonacci number (fib(0)=0, fib(1)=1).",
         "import mathx; assert [mathx.fib(i) for i in range(7)] == [0, 1, 1, 2, 3, 5, 8]"),
        ("Add a function factorial(n) to a new file mathx.py.", "import mathx; assert mathx.factorial(5) == 120"),
        ("Add a function is_palindrome(s) to a new file textx.py, ignoring case.",
         "import textx; assert textx.is_palindrome('Level') and not textx.is_palindrome('abc')"),
        ("Add a function flatten(lists) to a new file listx.py that flattens a list of lists one level.",
         "import listx; assert listx.flatten([[1], [2, 3], []]) == [1, 2, 3]"),
        ("Add a function unique(xs) to a new file listx.py that removes duplicates keeping first-seen order.",
         "import listx; assert listx.unique([3, 1, 3, 2, 1]) == [3, 1, 2]"),
        ("Add a function chunk(xs, n) to a new file listx.py that splits xs into lists of length n (last may be shorter).",
         "import listx; assert listx.chunk([1, 2, 3, 4, 5], 2) == [[1, 2], [3, 4], [5]]"),
        ("In service.py make call(fn) raise ValueError('no retries') when MAX_RETRIES is 0 instead of TimeoutError, "
         "keeping the existing retry behaviour otherwise.",
         "import service, config; config.MAX_RETRIES = 0; service.MAX_RETRIES = 0\n"
         "try:\n    service.call(lambda: 1)\nexcept ValueError:\n    pass\nelse:\n    raise SystemExit(1)"),
        ("Add a function mean(xs) to a new file mathx.py returning the arithmetic mean of a non-empty list.",
         "import mathx; assert mathx.mean([1, 2, 3, 6]) == 3"),
        ("Add a function title_case(s) to a new file textx.py capitalising the first letter of every word.",
         "import textx; assert textx.title_case('the quick fox') == 'The Quick Fox'"),
    ]
    q, check = tasks[n]
    return {"bucket": "implementation", "question": q, "check": f'python3 -c "{check}"' if "\n" not in check
            else "python3 - <<'PY'\n" + check.replace("\\n", "\n") + "\nPY"}


HARD = [  # spec-heavy edits with edge cases stated in the prompt; the check exercises every stated case
    ("Create parsex.py with parse_duration(s) returning seconds as int. Accept forms like '1h30m', '45s', '2d', '90m'; "
     "units d,h,m,s may appear once each in that order; whitespace is ignored; an empty string or unknown unit raises ValueError.",
     "import parsex as p; assert p.parse_duration('1h30m') == 5400 and p.parse_duration('2d') == 172800 and p.parse_duration(' 45s ') == 45\n"
     "for bad in ('', '5x', '1m1h'):\n    try:\n        p.parse_duration(bad)\n    except ValueError:\n        continue\n    raise SystemExit(f'accepted {bad!r}')"),
    ("Create semverx.py with compare(a, b) returning -1, 0 or 1 for semantic versions 'MAJOR.MINOR.PATCH' with an optional "
     "'-prerelease' suffix; a version with a prerelease is lower than the same version without one; compare numerically, not as strings.",
     "import semverx as s; assert s.compare('1.10.0', '1.9.0') == 1 and s.compare('1.0.0-rc1', '1.0.0') == -1 and s.compare('2.0.0', '2.0.0') == 0"),
    ("Create lrux.py with class LRU(capacity): get(k) returns the value or None and marks k most recent; put(k, v) inserts/updates "
     "and evicts the least recently used entry when over capacity; len() works.",
     "import lrux; c = lrux.LRU(2); c.put('a', 1); c.put('b', 2); assert c.get('a') == 1; c.put('c', 3)\n"
     "assert c.get('b') is None and c.get('a') == 1 and c.get('c') == 3 and len(c) == 2"),
    ("Create ranges.py with merge(intervals) that merges overlapping or touching [start, end] integer intervals and returns "
     "a sorted list of [start, end] lists; the input must not be mutated.",
     "import ranges as r; i = [[8, 10], [1, 3], [2, 6], [6, 7]]; j = [list(x) for x in i]\n"
     "assert r.merge(i) == [[1, 7], [8, 10]] and i == j and r.merge([]) == []"),
    ("Create csvx.py with parse_line(line) splitting one CSV line into fields: comma separated, fields may be double-quoted "
     "and then may contain commas, and a doubled quote inside a quoted field is a literal quote. Do not use the csv module.",
     "import csvx as c; assert c.parse_line('a,b,,d') == ['a', 'b', '', 'd']\n"
     "assert c.parse_line('\"x,y\",z') == ['x,y', 'z'] and c.parse_line('\"say \"\"hi\"\"\",1') == ['say \"hi\"', '1']"),
    ("In service.py add exponential backoff to call(fn): sleep for BACKOFF_BASE * 2**attempt seconds between failed attempts "
     "(not after the last), using time.sleep via 'import time'; define BACKOFF_BASE = 0.1 in config.py and import it. "
     "Existing retry/raise behaviour is unchanged.",
     "import time, service; sl = []; time.sleep = sl.append\n"
     "def f():\n    raise TimeoutError\n"
     "try:\n    service.call(f)\nexcept TimeoutError:\n    pass\n"
     "assert [round(x, 3) for x in sl] == [0.1, 0.2], sl"),
    ("Create wrapx.py with wrap(text, width) that word-wraps text to lines of at most width characters, breaking only at "
     "spaces, returning a list of lines; a single word longer than width stays whole on its own line.",
     "import wrapx as w; assert w.wrap('aaa bbb ccc', 7) == ['aaa bbb', 'ccc'] and w.wrap('abcdefghij kl', 4) == ['abcdefghij', 'kl'] and w.wrap('', 5) == []"),
    ("Create bank.py with class Account(balance=0): deposit(n) and withdraw(n) must reject non-positive amounts with ValueError, "
     "withdraw must raise InsufficientFunds (a class defined in bank.py, subclass of Exception) without changing balance, "
     "and the balance attribute is readable.",
     "import bank as b; a = b.Account(10); a.deposit(5); a.withdraw(3); assert a.balance == 12\n"
     "for f, n in ((a.deposit, 0), (a.withdraw, -1)):\n    try:\n        f(n)\n    except ValueError:\n        continue\n    raise SystemExit('accepted bad amount')\n"
     "try:\n    a.withdraw(100)\nexcept b.InsufficientFunds:\n    assert a.balance == 12\nelse:\n    raise SystemExit('overdraft')"),
    ("Create tokx.py with tokenize(expr) for arithmetic expressions returning a list of tokens: integers and decimals as "
     "floats, operators + - * / ( ) as strings; whitespace ignored; an unknown character raises ValueError.",
     "import tokx as t; assert t.tokenize('3 + 4.5*(2-1)') == [3.0, '+', 4.5, '*', '(', 2.0, '-', 1.0, ')']\n"
     "try:\n    t.tokenize('2 $ 3')\nexcept ValueError:\n    pass\nelse:\n    raise SystemExit('accepted $')"),
    ("Create topo.py with sort(deps) taking a dict mapping node -> list of nodes it depends on and returning a list in which "
     "every node appears after its dependencies (nodes only mentioned as dependencies are included); raise ValueError on a cycle.",
     "import topo as t; o = t.sort({'a': ['b', 'c'], 'b': ['c']}); assert o.index('c') < o.index('b') < o.index('a') and set(o) == {'a', 'b', 'c'}\n"
     "try:\n    t.sort({'x': ['y'], 'y': ['x']})\nexcept ValueError:\n    pass\nelse:\n    raise SystemExit('cycle accepted')"),
    ("Create retryx.py with a decorator retry(times, exceptions=(Exception,)) that calls the function up to `times` times, "
     "returns the first successful result, re-raises the last exception when all attempts fail, and does not catch "
     "exceptions outside `exceptions`. functools.wraps must preserve __name__.",
     "import retryx as r; n = []\n"
     "@r.retry(3, (KeyError,))\ndef f():\n    n.append(1)\n    if len(n) < 3:\n        raise KeyError\n    return 'ok'\n"
     "assert f() == 'ok' and f.__name__ == 'f'\n"
     "@r.retry(3, (KeyError,))\ndef g():\n    raise ValueError\n"
     "try:\n    g()\nexcept ValueError:\n    pass\nelse:\n    raise SystemExit('swallowed')"),
    ("Create money.py with format_cents(c) rendering an integer number of cents as a string like '$1,234.05' "
     "(thousands separators, always two decimals); negative amounts render as '-$1.50'.",
     "import money as m; assert m.format_cents(123405) == '$1,234.05' and m.format_cents(5) == '$0.05' and m.format_cents(-150) == '-$1.50' and m.format_cents(0) == '$0.00'"),
]


def _hard(n: int) -> dict:
    q, check = HARD[n]
    return {"bucket": "implementation", "check": "python3 - <<'PY'\n" + check + "\nPY", "question": q}


BENCHMARKS = {f"mut-{i:02d}": _mut(i) for i in range(20)} | {f"hard-{i:02d}": _hard(i) for i in range(len(HARD))}
for b in BENCHMARKS.values():
    b["shown"] = b["check"]


def fixture_repo(home: Path) -> Path:
    root = Path(home) / "benchmarks" / "fixture"
    if not (root / ".git").exists():
        root.mkdir(parents=True, exist_ok=True)
        for name, content in FIXTURE.items():
            (root / name).write_text(content)
        g = lambda *a: subprocess.run(["git", *a], cwd=root, capture_output=True, check=True)  # noqa: E731
        g("init", "-q")
        g("add", "-A")
        g("-c", "user.name=Intentocracy", "-c", "user.email=intentocracy@localhost", "commit", "-qm", "benchmark fixture")
    return root

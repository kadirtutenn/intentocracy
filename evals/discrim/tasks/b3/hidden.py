import math
import os
import signal
import sys


def _timeout(*_):
    print("FAIL: timeout")
    os._exit(2)


signal.signal(signal.SIGALRM, _timeout)
signal.alarm(20)

FAILS = []
COUNT = [0]


def ck(name, fn):
    COUNT[0] += 1
    try:
        ok = fn()
    except Exception as e:
        ok = False
        name += " (raised %s: %s)" % (type(e).__name__, e)
    if ok is not True:
        FAILS.append(name)


def raises(exc, fn, *a, **k):
    try:
        fn(*a, **k)
    except exc:
        return True
    except Exception:
        return False
    return False


def main():
    from minisearch import Index, search, explain, load_records, tokens, highlight

    # 1. remove
    i = Index()
    i.add("d1", "fresh apple pie")
    i.add("d2", "apple crumble")
    i.remove("d1")
    ck("removed doc not returned", lambda: search(i, "apple") == ["d2"])
    ck("removed-only term gone", lambda: search(i, "pie") == [] and search(i, "fresh") == [])
    ck("df after remove", lambda: i.doc_freq("apple") == 1 and i.df("pie") == 0)
    ck("vocabulary after remove", lambda: i.vocabulary() == ["apple", "crumble"])
    ck("len after remove", lambda: len(i) == 1 and "d1" not in i)
    i.add("d1", "apple apple")
    ck("re-add removed id", lambda: i.doc_freq("apple") == 2 and search(i, "apple") == ["d1", "d2"])
    ck("explain df", lambda: explain(i, "apple", "d1") == [("apple", 2, 2)])

    # 2. update
    u = Index()
    u.add("u", "red apple")
    u.add("v", "green tea")
    u.update("u", "green pear")
    ck("old word gone after update", lambda: search(u, "red") == [] and search(u, "apple") == [])
    ck("new word found after update", lambda: search(u, "pear") == ["u"])
    ck("df after update", lambda: u.doc_freq("green") == 2 and u.doc_freq("red") == 0)
    ck("vocabulary after update", lambda: u.vocabulary() == ["green", "pear", "tea"])
    ck("text after update", lambda: u.text("u") == "green pear")
    u.update("u", "pear pear green")
    ck("tf after second update", lambda: explain(u, "pear green", "u") == [("pear", 2, 1), ("green", 1, 2)])
    ck("update unknown raises KeyError", lambda: raises(KeyError, u.update, "zz", "x"))

    # 3. exclusions
    e = Index()
    e.add("x", "apple pie")
    e.add("y", "apple tart")
    e.add("z", "apple tart pie")
    e.add("w", "apple tart crumble")
    ck("apple -tart", lambda: search(e, "apple -tart") == ["x"])
    ck("apple -pie", lambda: search(e, "apple -pie") == ["w", "y"])
    ck("apple -tart -pie", lambda: search(e, "apple -tart -pie") == [])
    ck("apple pie -tart", lambda: search(e, "apple pie -tart") == ["x"])
    ck("apple -crumble -pie", lambda: search(e, "apple -crumble -pie") == ["y"])
    ck("only exclusions", lambda: search(e, "-tart") == [])

    # 4. normalisation
    n = Index()
    n.add("de", "Die Straße ist lang")
    n.add("fr1", "un café noir")
    n.add("fr2", "le café blanc")
    n.add("wide", "ＰＹＴＨＯＮ rocks")
    n.add("lig", "the ﬁle system")
    ck("tokens Straße", lambda: tokens("Straße") == ["strasse"])
    ck("STRASSE finds Straße", lambda: search(n, "STRASSE") == ["de"])
    ck("straße finds Straße", lambda: search(n, "straße") == ["de"])
    ck("composed query finds both", lambda: search(n, "café") == ["fr1", "fr2"])
    ck("decomposed query finds both", lambda: search(n, "CAFÉ") == ["fr1", "fr2"])
    ck("full-width found by python", lambda: search(n, "python") == ["wide"])
    ck("ligature found by file", lambda: search(n, "file") == ["lig"])
    ck("exclusion uses normalisation", lambda: search(n, "café -NOIR") == ["fr2"])

    # 5. ranking regressions
    r = Index()
    r.add("a1", "kiwi kiwi lime")
    r.add("a2", "kiwi lime lime lime")
    r.add("a3", "kiwi lime")
    r.add("b", "mango")
    r.add("a", "mango")
    ck("tf-idf ranking", lambda: search(r, "kiwi lime") == ["a2", "a1", "a3"])
    ck("ties by id", lambda: search(r, "mango") == ["a", "b"])
    ck("limit", lambda: search(r, "kiwi lime", limit=2) == ["a2", "a1"])
    ck("stopwords ignored", lambda: search(r, "the kiwi and lime") == ["a2", "a1", "a3"] and search(r, "the") == [])
    r.add("c", "kiwi")
    ck("idf weighting", lambda: search(r, "kiwi") == ["a1", "a2", "a3", "c"])
    ck("idf value", lambda: abs(math.log(1 + 6 / 4) - math.log(2.5)) < 1e-12 and explain(r, "kiwi", "c") == [("kiwi", 1, 4)])

    ck("highlight", lambda: highlight("Apple pie and apple", "apple -pie") == "[Apple] pie and [apple]")
    ck("highlight no terms", lambda: highlight("Apple pie", "the -pie") == "Apple pie")
    ck("highlight folds case", lambda: highlight("Die Stra\u00dfe", "STRASSE") == "Die [Stra\u00dfe]")
    # 6. errors and loader
    ck("duplicate add raises ValueError", lambda: raises(ValueError, r.add, "a1", "x"))
    ck("remove unknown raises KeyError", lambda: raises(KeyError, r.remove, "nope"))
    L = Index()
    counts = load_records(L, ["# comment\n", "p1\tred apple\n", "p2\tgreen apple\n", "\n",
                              "p1\tyellow banana\n", "p2\t\n"])
    ck("load_records counts", lambda: counts == (2, 1, 1))
    ck("load_records replace", lambda: search(L, "banana") == ["p1"] and search(L, "red") == [])
    ck("load_records remove", lambda: search(L, "apple") == [] and len(L) == 1)


try:
    main()
except Exception as e:
    print("FAIL: crashed: %s: %s" % (type(e).__name__, e))
    sys.exit(1)
if FAILS:
    print("FAIL: %d of %d checks failed" % (len(FAILS), COUNT[0]))
    for f in FAILS:
        print("  -", f)
    sys.exit(1)
print("PASS: %d checks" % COUNT[0])

"""Apply a single-file unified diff with offset search and fuzz."""
import re

_HDR = re.compile(r'@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@')


class PatchError(Exception):
    def __init__(self, hunk, msg='hunk failed'):
        super().__init__(f'{msg} (hunk {hunk})')
        self.hunk = hunk


def _lines(text):
    """[(content, has_newline)]"""
    if text == '':
        return []
    parts = text.split('\n')
    if parts[-1] == '':
        return [(p, True) for p in parts[:-1]]
    return [(p, True) for p in parts[:-1]] + [(parts[-1], False)]


def _parse(patch):
    pl = [c for c, _ in _lines(patch)]
    hunks, i, n = [], 0, len(pl)
    while i < n:
        if not pl[i].startswith('@@'):
            i += 1
            continue
        num = len(hunks) + 1
        m = _HDR.match(pl[i])
        if not m:
            raise PatchError(num, 'bad hunk header')
        a = int(m[1])
        b = int(m[2]) if m[2] is not None else 1
        d = int(m[4]) if m[4] is not None else 1
        body, old, new = [], 0, 0  # body items: [kind, content, no_newline]
        i += 1
        while old < b or new < d:
            if i >= n:
                raise PatchError(num, 'truncated hunk')
            line = pl[i]
            i += 1
            if line.startswith('\\') and body:
                body[-1][2] = True
                continue
            if line == '' or line[0] == ' ':
                kind, old, new = ' ', old + 1, new + 1
            elif line[0] == '-':
                kind, old = '-', old + 1
            elif line[0] == '+':
                kind, new = '+', new + 1
            else:
                raise PatchError(num, 'malformed hunk body')
            if old > b or new > d:
                raise PatchError(num, 'hunk longer than its header says')
            body.append([kind, line[1:], False])
        if i < n and pl[i].startswith('\\') and body:
            body[-1][2] = True
            i += 1
        hunks.append((num, a, b, body))
    return hunks


def apply_patch(original, patch):
    orig = _lines(original)
    n = len(orig)
    out, cursor, drift, floor = [], 0, 0, 0
    for num, a, b, body in _parse(patch):
        changes = [k for k, item in enumerate(body) if item[0] != ' ']
        if not changes:
            continue
        lead, trail = changes[0], len(body) - 1 - changes[-1]
        base = a if b == 0 else a - 1
        found = None
        for f in (0, 1, 2):
            dl, dt = min(f, lead), min(f, trail)
            part = body[dl:len(body) - dt]
            pattern = [c for kind, c, _ in part if kind != '+']
            repl = [(c, not no_nl) for kind, c, no_nl in part if kind != '-']
            expected = base + dl + drift
            for p in sorted(range(n + 1), key=lambda p: (abs(p - expected), p < expected)):
                if p >= floor and p + len(pattern) <= n and \
                        [c for c, _ in orig[p:p + len(pattern)]] == pattern:
                    found = p
                    break
            if found is not None:
                break
        if found is None:
            raise PatchError(num)
        out.extend(orig[cursor:found])
        out.extend(repl)
        cursor = floor = found + len(pattern)
        drift = found - (base + dl)
    out.extend(orig[cursor:])
    return ''.join(c + ('\n' if nl else '') for c, nl in out)

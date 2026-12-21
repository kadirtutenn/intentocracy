"""gitignore-style path matching."""
import re


def _esc(c):
    return c if c.isalnum() else '\\' + c


def _bracket(pat, i):
    """Translate the bracket expression starting at pat[i] == '['. Returns (regex, next_index) or None."""
    n, j = len(pat), i + 1
    negate = j < n and pat[j] in '!^'
    if negate:
        j += 1
    start = j
    if j < n and pat[j] == ']':
        j += 1
    while j < n and pat[j] != ']':
        j += 2 if pat[j] == '\\' else 1
    if j >= n:
        return None
    toks, k = [], start  # (char, is_unescaped_dash)
    while k < j:
        if pat[k] == '\\' and k + 1 < j:
            toks.append((pat[k + 1], False))
            k += 2
        else:
            toks.append((pat[k], pat[k] == '-'))
            k += 1
    parts, t = [], 0
    while t < len(toks):
        if t + 2 < len(toks) and toks[t + 1][1]:
            parts.append(_esc(toks[t][0]) + '-' + _esc(toks[t + 2][0]))
            t += 3
        else:
            parts.append(_esc(toks[t][0]))
            t += 1
    body = ''.join(parts)
    rx = f'[^/{body}]' if negate else f'(?!/)[{body}]'
    return rx, j + 1


def _translate(pat):
    out, i, n = [], 0, len(pat)
    while i < n:
        c = pat[i]
        if c == '*':
            j = i
            while j < n and pat[j] == '*':
                j += 1
            delimited_left = i == 0 or pat[i - 1] == '/'
            if j - i == 2 and delimited_left and j < n and pat[j] == '/':
                out.append('(?:.*/)?')  # leading **/ or middle /**/
                i = j + 1
                continue
            if j - i == 2 and delimited_left and j == n:
                out.append('.+')  # trailing /** or the whole pattern **
                i = j
                continue
            out.append('[^/]*')
            i = j
        elif c == '?':
            out.append('[^/]')
            i += 1
        elif c == '[':
            br = _bracket(pat, i)
            if br is None:
                out.append('\\[')
                i += 1
            else:
                out.append(br[0])
                i = br[1]
        elif c == '\\':
            if i + 1 >= n:
                return None  # trailing backslash: matches nothing
            out.append(_esc(pat[i + 1]))
            i += 2
        else:
            out.append(_esc(c))
            i += 1
    return re.compile(''.join(out), re.DOTALL)


class IgnoreRules:
    def __init__(self, text):
        self.rules = []  # (regex, negate, dir_only, anchored)
        for line in text.split('\n'):
            if line.endswith('\r'):
                line = line[:-1]
            while line.endswith(' ') and not line.endswith('\\ '):
                line = line[:-1]
            if not line or line.startswith('#'):
                continue
            negate = line.startswith('!')
            if negate:
                line = line[1:]
            dir_only = line.endswith('/')
            if dir_only:
                line = line[:-1]
            if not line:
                continue
            anchored = '/' in line
            if line.startswith('/'):
                line = line[1:]
            rx = _translate(line)
            if rx is not None:
                self.rules.append((rx, negate, dir_only, anchored))

    def _decide(self, path, is_dir):
        base = path.rsplit('/', 1)[-1]
        for rx, negate, dir_only, anchored in reversed(self.rules):
            if dir_only and not is_dir:
                continue
            if rx.fullmatch(path if anchored else base):
                return not negate
        return False

    def ignored(self, path, is_dir=False):
        parts = path.split('/')
        for k in range(1, len(parts)):
            if self._decide('/'.join(parts[:k]), True):
                return True
        return self._decide(path, is_dir)

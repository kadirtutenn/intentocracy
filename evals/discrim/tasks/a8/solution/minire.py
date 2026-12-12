"""A small backtracking regex engine (Python-re-compatible subset)."""

DIGITS = set('0123456789')
WORD = set('abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_')
SPACE = set(' \t\n\r\f\v')
CLASS_ESC = {'d': (DIGITS, False), 'D': (DIGITS, True), 'w': (WORD, False), 'W': (WORD, True),
             's': (SPACE, False), 'S': (SPACE, True)}
CTRL = {'n': '\n', 't': '\t', 'r': '\r', 'f': '\f', 'v': '\v'}
ASCII_ALNUM = WORD - {'_'}


class RegexError(Exception):
    pass


class _Parser:
    def __init__(self, pat):
        self.p, self.i, self.ngroups, self.closed = pat, 0, 0, set()

    def peek(self):
        return self.p[self.i] if self.i < len(self.p) else None

    def parse(self):
        node = self.alt()
        if self.i < len(self.p):
            raise RegexError(f'unbalanced parenthesis at {self.i}')
        return node

    def alt(self):
        alts = [self.seq()]
        while self.peek() == '|':
            self.i += 1
            alts.append(self.seq())
        return alts[0] if len(alts) == 1 else ('alt', alts)

    def seq(self):
        items = []
        while self.peek() is not None and self.peek() not in '|)':
            atom = self.atom()
            q = self.quant()
            if q:
                if atom is None or atom[0] in ('bol', 'eol'):
                    raise RegexError(f'nothing to repeat at {self.i}')
                atom = ('rep', atom) + q
                if self.quant_ahead():
                    raise RegexError(f'multiple repeat at {self.i}')
            if atom is not None:
                items.append(atom)
        return ('seq', items)

    def brace(self):
        """If a valid {m}, {m,}, {,n}, {m,n} starts at self.i, return (lo, hi, end_index)."""
        p, j = self.p, self.i + 1
        k = j
        while k < len(p) and p[k] in DIGITS:
            k += 1
        lo_s = p[j:k]
        if k < len(p) and p[k] == '}' and lo_s:
            return int(lo_s), int(lo_s), k + 1
        if k >= len(p) or p[k] != ',':
            return None
        m = k + 1
        while m < len(p) and p[m] in DIGITS:
            m += 1
        hi_s = p[k + 1:m]
        if m >= len(p) or p[m] != '}' or not (lo_s or hi_s):
            return None
        return int(lo_s or 0), (int(hi_s) if hi_s else None), m + 1

    def quant_ahead(self):
        c = self.peek()
        return c in ('*', '+', '?') or (c == '{' and self.brace() is not None)

    def quant(self):
        c = self.peek()
        if c == '*':
            lo, hi, end = 0, None, self.i + 1
        elif c == '+':
            lo, hi, end = 1, None, self.i + 1
        elif c == '?':
            lo, hi, end = 0, 1, self.i + 1
        elif c == '{' and self.brace() is not None:
            lo, hi, end = self.brace()
            if hi is not None and lo > hi:
                raise RegexError('min repeat greater than max repeat')
        else:
            return None
        self.i = end
        greedy = True
        if self.peek() == '?':
            greedy = False
            self.i += 1
        return lo, hi, greedy

    def atom(self):
        c = self.p[self.i]
        if c in '*+?' or (c == '{' and self.brace() is not None):
            raise RegexError(f'nothing to repeat at {self.i}')
        self.i += 1
        if c == '.':
            return ('set', set('\n'), True)
        if c == '^':
            return ('bol',)
        if c == '$':
            return ('eol',)
        if c == '[':
            return self.cls()
        if c == '(':
            idx = None
            if self.peek() == '?':
                if self.p[self.i:self.i + 2] != '?:':
                    raise RegexError('unsupported group syntax')
                self.i += 2
            else:
                self.ngroups += 1
                idx = self.ngroups
            body = self.alt()
            if self.peek() != ')':
                raise RegexError('missing )')
            self.i += 1
            if idx is not None:
                self.closed.add(idx)
            return ('group', idx, body)
        if c == '\\':
            return self.escape(in_class=False)
        return ('char', c)

    def escape(self, in_class):
        if self.i >= len(self.p):
            raise RegexError('trailing backslash')
        c = self.p[self.i]
        self.i += 1
        if c in CLASS_ESC:
            chars, neg = CLASS_ESC[c]
            return ('set', chars, neg)
        if c in CTRL:
            return ('char', CTRL[c])
        if not in_class and c in DIGITS and c != '0':
            n = int(c)
            if n not in self.closed:
                raise RegexError(f'invalid group reference {n}')
            return ('backref', n)
        if c in ASCII_ALNUM:
            raise RegexError(f'bad escape \\{c}')
        return ('char', c)

    def cls(self):
        neg = self.peek() == '^'
        if neg:
            self.i += 1
        chars, classes, first = set(), [], True
        while True:
            c = self.peek()
            if c is None:
                raise RegexError('unterminated character set')
            if c == ']' and not first:
                self.i += 1
                break
            first = False
            if c == '\\':
                self.i += 1
                item = self.escape(in_class=True)
            else:
                self.i += 1
                item = ('char', c)
            if self.peek() == '-' and self.i + 1 < len(self.p) and self.p[self.i + 1] != ']':
                self.i += 1
                if self.p[self.i] == '\\':
                    self.i += 1
                    end = self.escape(in_class=True)
                else:
                    end = ('char', self.p[self.i])
                    self.i += 1
                if item[0] != 'char' or end[0] != 'char' or item[1] > end[1]:
                    raise RegexError('bad character range')
                chars.update(chr(x) for x in range(ord(item[1]), ord(end[1]) + 1))
            elif item[0] == 'char':
                chars.add(item[1])
            else:
                classes.append(item)
        return ('cset', chars, classes, neg)


def _single(node, ch):
    t = node[0]
    if t == 'char':
        return ch == node[1]
    if t == 'set':
        return (ch in node[1]) != node[2]
    hit = ch in node[1] or any((ch in s) != n for _, s, n in node[2])
    return hit != node[3]


def search(pattern, text):
    parser = _Parser(pattern)
    tree = parser.parse()
    ng, n = parser.ngroups, len(text)

    def m(node, i, caps, k):
        t = node[0]
        if t in ('char', 'set', 'cset'):
            return k(i + 1, caps) if i < n and _single(node, text[i]) else None
        if t == 'seq':
            items = node[1]

            def step(j, idx, c):
                if idx == len(items):
                    return k(j, c)
                return m(items[idx], j, c, lambda j2, c2: step(j2, idx + 1, c2))
            return step(i, 0, caps)
        if t == 'alt':
            for a in node[1]:
                r = m(a, i, caps, k)
                if r is not None:
                    return r
            return None
        if t == 'group':
            idx = node[1]
            if idx is None:
                return m(node[2], i, caps, k)
            return m(node[2], i, caps, lambda j, c: k(j, c[:idx - 1] + ((i, j),) + c[idx:]))
        if t == 'bol':
            return k(i, caps) if i == 0 else None
        if t == 'eol':
            return k(i, caps) if i == n or (i == n - 1 and text[i] == '\n') else None
        if t == 'backref':
            g = caps[node[1] - 1]
            if g is None:
                return None
            s = text[g[0]:g[1]]
            return k(i + len(s), caps) if text.startswith(s, i) else None
        _, body, lo, hi, greedy = node  # rep

        def it(count, j, c):
            def more():
                if hi is not None and count >= hi:
                    return None

                def after(j2, c2):
                    if j2 == j and count + 1 >= lo:
                        return k(j2, c2)  # an empty iteration ends the loop
                    return it(count + 1, j2, c2)
                return m(body, j, c, after)

            def stop():
                return k(j, c) if count >= lo else None
            first, second = (more, stop) if greedy else (stop, more)
            r = first()
            return r if r is not None else second()
        return it(0, i, caps)

    for start in range(n + 1):
        r = m(tree, start, (None,) * ng, lambda j, c: (j, c))
        if r is not None:
            return start, r[0], r[1]
    return None

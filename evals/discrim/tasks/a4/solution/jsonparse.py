"""Strict JSON parser with exact error positions. No imports."""

WS = ' \t\n\r'
DIG = '0123456789'
HEX = '0123456789abcdefABCDEF'
ESC = {'"': '"', '\\': '\\', '/': '/', 'b': '\b', 'f': '\f', 'n': '\n', 'r': '\r', 't': '\t'}
LITERALS = (('true', True), ('false', False), ('null', None))
MAX_DEPTH = 200


class JSONError(ValueError):
    def __init__(self, msg, text, pos):
        self.pos = pos
        self.line = text.count('\n', 0, pos) + 1
        self.col = pos - (text.rfind('\n', 0, pos) + 1) + 1
        super().__init__(f'{msg} at line {self.line} column {self.col} (char {pos})')


class _Parser:
    def __init__(self, text):
        self.s, self.n = text, len(text)

    def fail(self, pos, msg='unexpected character'):
        if pos >= self.n:
            msg = 'unexpected end of input'
        raise JSONError(msg, self.s, pos)

    def ws(self, i):
        while i < self.n and self.s[i] in WS:
            i += 1
        return i

    def at(self, i, ch):
        return i < self.n and self.s[i] == ch

    def value(self, i, depth):
        if i >= self.n:
            self.fail(i)
        c = self.s[i]
        if c == '{':
            return self.obj(i, depth + 1)
        if c == '[':
            return self.arr(i, depth + 1)
        if c == '"':
            return self.string(i)
        if c == '-' or c in DIG:
            return self.number(i)
        for word, val in LITERALS:
            if c == word[0]:
                for k, ch in enumerate(word):
                    if not self.at(i + k, ch):
                        self.fail(i + k)
                return val, i + len(word)
        self.fail(i)

    def digits(self, j, required):
        if required and (j >= self.n or self.s[j] not in DIG):
            self.fail(j)
        while j < self.n and self.s[j] in DIG:
            j += 1
        return j

    def number(self, i):
        j = i + 1 if self.s[i] == '-' else i
        j = j + 1 if self.at(j, '0') else self.digits(j, True)
        is_float = False
        if self.at(j, '.'):
            j = self.digits(j + 1, True)
            is_float = True
        if j < self.n and self.s[j] in 'eE':
            j += 1
            if j < self.n and self.s[j] in '+-':
                j += 1
            j = self.digits(j, True)
            is_float = True
        lex = self.s[i:j]
        return (float(lex) if is_float else int(lex)), j

    def hex4(self, p):
        for k in range(4):
            if p + k >= self.n or self.s[p + k] not in HEX:
                self.fail(p + k, 'bad \\u escape')
        return int(self.s[p:p + 4], 16)

    def string(self, i):
        s, j, out = self.s, i + 1, []
        while True:
            if j >= self.n:
                self.fail(j)
            c = s[j]
            if c == '"':
                return ''.join(out), j + 1
            if c == '\\':
                if j + 1 >= self.n:
                    self.fail(j + 1)
                e = s[j + 1]
                if e in ESC:
                    out.append(ESC[e])
                    j += 2
                    continue
                if e != 'u':
                    self.fail(j + 1, 'bad escape')
                cp = self.hex4(j + 2)
                if 0xD800 <= cp <= 0xDBFF:
                    k = j + 6
                    low = s[k + 2:k + 6]
                    ok = s.startswith('\\u', k) and len(low) == 4 and all(h in HEX for h in low) \
                        and 0xDC00 <= int(low, 16) <= 0xDFFF
                    if not ok:
                        self.fail(j, 'unpaired surrogate')
                    out.append(chr(0x10000 + ((cp - 0xD800) << 10) + (int(low, 16) - 0xDC00)))
                    j = k + 6
                    continue
                if 0xDC00 <= cp <= 0xDFFF:
                    self.fail(j, 'unpaired surrogate')
                out.append(chr(cp))
                j += 6
                continue
            if c < ' ':
                self.fail(j, 'control character in string')
            out.append(c)
            j += 1

    def arr(self, i, depth):
        if depth > MAX_DEPTH:
            self.fail(i, 'nesting too deep')
        out = []
        j = self.ws(i + 1)
        if self.at(j, ']'):
            return out, j + 1
        while True:
            v, j = self.value(j, depth)
            out.append(v)
            j = self.ws(j)
            if self.at(j, ','):
                j = self.ws(j + 1)
            elif self.at(j, ']'):
                return out, j + 1
            else:
                self.fail(j)

    def obj(self, i, depth):
        if depth > MAX_DEPTH:
            self.fail(i, 'nesting too deep')
        out = {}
        j = self.ws(i + 1)
        if self.at(j, '}'):
            return out, j + 1
        while True:
            if not self.at(j, '"'):
                self.fail(j)
            key, k = self.string(j)
            if key in out:
                self.fail(j, 'duplicate key')
            j = self.ws(k)
            if not self.at(j, ':'):
                self.fail(j)
            v, j = self.value(self.ws(j + 1), depth)
            out[key] = v
            j = self.ws(j)
            if self.at(j, ','):
                j = self.ws(j + 1)
            elif self.at(j, '}'):
                return out, j + 1
            else:
                self.fail(j)


def parse(text):
    p = _Parser(text)
    v, j = p.value(p.ws(0), 0)
    j = p.ws(j)
    if j != p.n:
        p.fail(j)
    return v

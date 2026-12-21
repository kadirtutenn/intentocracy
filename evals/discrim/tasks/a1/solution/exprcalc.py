"""Exact arithmetic expression evaluator."""
from fractions import Fraction

FUNCS = {'abs': (1, 1), 'floor': (1, 1), 'ceil': (1, 1), 'round': (1, 2),
         'min': (1, None), 'max': (1, None)}
DIGITS = '0123456789'
LETTERS = 'abcdefghijklmnopqrstuvwxyz'


class ExprError(Exception):
    def __init__(self, pos, msg='syntax error'):
        super().__init__(f'{msg} at {pos}')
        self.pos = pos


def _tokenize(src):
    # Lexical problems become a 'bad' token so the parser reports them in left-to-right order.
    toks, i, n = [], 0, len(src)
    while i < n:
        c = src[i]
        if c in ' \t':
            i += 1
        elif c in DIGITS:
            j = i
            while j < n and src[j] in DIGITS:
                j += 1
            if j < n and src[j] == '.':
                if j + 1 < n and src[j + 1] in DIGITS:
                    j += 1
                    while j < n and src[j] in DIGITS:
                        j += 1
                else:
                    toks.append(('num', Fraction(src[i:j]), i))
                    toks.append(('bad', None, j + 1))
                    return toks
            toks.append(('num', Fraction(src[i:j]), i))
            i = j
        elif c in LETTERS:
            j = i
            while j < n and src[j] in LETTERS:
                j += 1
            toks.append(('name', src[i:j], i))
            i = j
        elif c in '+-*/^(),':
            toks.append((c, None, i))
            i += 1
        else:
            toks.append(('bad', None, i))
            return toks
    toks.append(('end', None, n))
    return toks


class _Parser:
    def __init__(self, toks):
        self.t, self.i = toks, 0

    def peek(self):
        return self.t[self.i][0]

    def take(self):
        self.i += 1
        return self.t[self.i - 1]

    def err(self):
        raise ExprError(self.t[self.i][2])

    def expect(self, kind):
        if self.peek() != kind:
            self.err()
        return self.take()

    def expr(self):
        node = self.term()
        while self.peek() in ('+', '-'):
            op, _, p = self.take()
            node = ('bin', op, node, self.term(), p)
        return node

    def term(self):
        node = self.unary()
        while self.peek() in ('*', '/'):
            op, _, p = self.take()
            node = ('bin', op, node, self.unary(), p)
        return node

    def unary(self):
        if self.peek() in ('+', '-'):
            op = self.take()[0]
            x = self.unary()
            return x if op == '+' else ('neg', x)
        return self.power()

    def power(self):
        base = self.primary()
        if self.peek() == '^':
            p = self.take()[2]
            return ('bin', '^', base, self.unary(), p)
        return base

    def primary(self):
        kind, val, p = self.t[self.i]
        if kind == 'num':
            self.take()
            return ('num', val)
        if kind == '(':
            self.take()
            e = self.expr()
            self.expect(')')
            return e
        if kind == 'name':
            self.take()
            if self.peek() != '(':
                self.err()
            if val not in FUNCS:
                raise ExprError(p, 'unknown function')
            self.take()
            args = [self.expr()]
            while self.peek() == ',':
                self.take()
                args.append(self.expr())
            self.expect(')')
            lo, hi = FUNCS[val]
            if len(args) < lo or (hi is not None and len(args) > hi):
                raise ExprError(p, 'wrong argument count')
            return ('call', val, args, p)
        self.err()


def _floor(x):
    return Fraction(x.numerator // x.denominator)


def _ev(node):
    tag = node[0]
    if tag == 'num':
        return node[1]
    if tag == 'neg':
        return -_ev(node[1])
    if tag == 'bin':
        _, op, left, right, p = node
        a = _ev(left)
        b = _ev(right)
        if op == '+':
            return a + b
        if op == '-':
            return a - b
        if op == '*':
            return a * b
        if op == '/':
            if b == 0:
                raise ExprError(p, 'division by zero')
            return a / b
        if b.denominator != 1 or abs(b) > 1000 or (a == 0 and b < 0):
            raise ExprError(p, 'invalid power')
        return Fraction(a) ** int(b)
    _, name, args, p = node
    vals = [_ev(a) for a in args]
    x = vals[0]
    if name == 'abs':
        return abs(x)
    if name == 'floor':
        return _floor(x)
    if name == 'ceil':
        return -_floor(-x)
    if name == 'min':
        return min(vals)
    if name == 'max':
        return max(vals)
    places = vals[1] if len(vals) > 1 else Fraction(0)
    if places.denominator != 1:
        raise ExprError(p, 'round places must be an integer')
    scale = Fraction(10) ** int(places)
    q = _floor(abs(x) * scale + Fraction(1, 2)) / scale
    return q if x >= 0 else -q


def evaluate(src):
    parser = _Parser(_tokenize(src))
    tree = parser.expr()
    if parser.peek() != 'end':
        parser.err()
    return Fraction(_ev(tree))

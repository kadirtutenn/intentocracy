# Task: strict JSON parser with exact error positions

Create the file `jsonparse.py` in the repository root. Put all code in that single file. **It must not import any module at all** (in particular not `json`, `re` or `ast`) and must not use `eval`, `exec` or `__import__`.

It must provide:

- `class JSONError(ValueError)` with three integer attributes: `pos` (0-based index into the input string), `line` (1-based: 1 plus the number of `\n` characters before `pos`) and `col` (1-based: `pos` minus the index just after the last `\n` before `pos`, plus 1; on the first line that is `pos + 1`).
- `parse(text: str)` — parses one JSON document and returns the Python value, or raises `JSONError`. No other exception type may escape.

## Grammar (strict RFC 8259)

- The document is exactly one value, optionally surrounded by whitespace. Whitespace is only space, tab (`\t`), line feed (`\n`) and carriage return (`\r`); any other character (form feed, non-breaking space, a byte-order mark, ...) is not whitespace.
- Values: object, array, string, number, `true`, `false`, `null` (lowercase, spelled exactly).
- Objects map to `dict` (keys in document order), arrays to `list`, strings to `str`, `true`/`false`/`null` to `True`/`False`/`None`.
- Numbers follow `-? (0 | [1-9][0-9]*) (\.[0-9]+)? ([eE][+-]?[0-9]+)?` with ASCII digits only. So `01`, `+1`, `.5`, `1.`, `1.e5`, `1e`, `-` are invalid. A number with neither a fraction part nor an exponent is returned as an exact `int` (a 300-digit integer stays exact; `-0` gives `0`). Any other number is returned as `float(lexeme)` (so `1e400` gives `float('inf')`).
- Strings are enclosed in `"`. The escapes are `\"` `\\` `\/` `\b` `\f` `\n` `\r` `\t` and `\uXXXX` with exactly four hex digits in either case. Any other character after a backslash is invalid. The characters U+0000 to U+001F may not appear unescaped inside a string; every other character (including non-BMP characters) may.
- Surrogates: a `\u` escape in the range D800-DBFF (high surrogate) must be immediately followed by a complete `\uXXXX` escape in the range DC00-DFFF (low surrogate); the pair decodes to the single code point `0x10000 + (high - 0xD800) * 0x400 + (low - 0xDC00)`. A low-surrogate escape that does not directly follow a high-surrogate escape is invalid.
- Object keys are strings; duplicate keys within one object are an error. Keys are compared after decoding escapes (`"a"` and `"\u0061"` are duplicates).
- Trailing commas and empty elements are invalid (`[1,]`, `[,1]`, `{"a":1,}`).
- Nesting: at most 200 arrays/objects may be open at the same time. The 201st nested opening bracket is an error. Deeply nested input (for example 100000 `[` characters) must produce a `JSONError`, never a `RecursionError`.

## Error positions

The general rule: `pos` is the index of the first character at which the text stops being the beginning of some valid JSON document, or `len(text)` if the whole text is the beginning of a valid document but incomplete.

Examples (the left column shows the raw characters of `text`):

| text | pos |
|---|---|
| (empty) | 0 |
| two spaces | 2 |
| `01` | 1 |
| `[01]` | 2 |
| `-a` | 1 |
| `1.` | 2 |
| `1.e5` | 2 |
| `1e+` | 3 |
| `tru` | 3 |
| `trux` | 3 |
| `1 2` | 2 |
| `[1,]` | 3 |
| `[1 2]` | 3 |
| `{"a" 1}` | 5 |
| `"abc` | 4 |
| `"\x"` | 2 (the character after the backslash) |
| `"\u12G4"` | 5 (the bad hex digit) |
| a string containing a raw line feed | the index of the line feed |

Three errors have their own positions instead:

- **Unpaired surrogate**: the index of the backslash of the offending escape. For a high surrogate this check happens as soon as its escape is complete, looking only at the next six characters, so the texts `"\uD800"`, `"\uD800A"`, `"\uD800\u00G1"` and `"\uD800` all give `pos` 1 (the high surrogate's backslash). For a lone low surrogate it is the low surrogate's backslash (`"ab\uDC00"` gives 3).
- **Duplicate key**: the index of the opening `"` of the later duplicate key, detected as soon as that key string has been read.
- **Too deep**: the index of the 201st nested opening `[` or `{`, detected as soon as it is read.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.

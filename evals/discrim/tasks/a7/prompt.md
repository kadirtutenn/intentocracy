# Task: unified diff applier with offset search and fuzz

Create the file `patcher.py` in the repository root. Put all code in that single file. The only module it may import is `re` (no `difflib`, no `subprocess`, no external `patch` program, no third-party packages).

It must provide:

- `class PatchError(Exception)` with an integer attribute `hunk`: the 1-based number of the hunk that failed.
- `apply_patch(original: str, patch: str) -> str` — applies a single-file unified diff to the text `original` and returns the new text, or raises `PatchError`. When it raises, nothing is returned (all-or-nothing).

## Lines

A text is a sequence of lines, each ending with `\n`, except that the last line may lack the `\n`. The empty string has zero lines. A line's *content* is the line without its `\n` (a `\r` is ordinary content). Lines are compared by content only (exact string equality); whether a line has a trailing `\n` is never compared.

## Patch format

`patch` is split into lines the same way (so a final `\n` does not create an extra empty line).

- Lines of `patch` before the first hunk header are ignored (for example `diff ...`, `--- a/file`, `+++ b/file`). Lines between the end of one hunk and the next hunk header are ignored too. If the patch has no hunks, `original` is returned unchanged.
- A hunk header is a line matching `@@ -A[,B] +C[,D] @@` (A, B, C, D decimal numbers), optionally followed by more text after the closing `@@` (a section heading, which is ignored). An omitted `B` or `D` means 1. Any line that starts with `@@` but is not a valid header raises `PatchError` with the number the hunk would have had.
- The hunk body follows the header. Body lines are read until exactly `B` old-side lines and `D` new-side lines have been seen:
  - a line starting with a space is a *context* line (counts for both sides, content is the rest of the line);
  - a completely empty line is also a context line, with empty content;
  - a line starting with `-` is a *removed* line (old side only);
  - a line starting with `+` is an *added* line (new side only);
  - a line starting with `\` (such as `\ No newline at end of file`) does not count for either side; it marks the body line directly before it as having no trailing newline. Such a marker may also follow the last body line of a hunk, and is then still part of that hunk.
  
  If the patch ends, or any other line appears (including a hunk header), before both counts are reached, or a count is exceeded, the hunk is malformed and `PatchError` is raised with that hunk's number.
- The hunk's *old block* is its context and removed lines in order; its *new block* is its context and added lines in order.

## Applying hunks

All positions refer to the lines of `original` (0-based indices below); hunks are applied in patch order and each is located in `original`, never in a partially patched text. A hunk that has no removed and no added lines changes nothing and is skipped entirely (it is not located and does not affect the state below).

State: `drift = 0` and `floor = 0` before the first hunk.

For each hunk, the base position is `A - 1`, or `A` if `B` is 0 (a pure insertion after line A; `A = 0` inserts at the very beginning). Try fuzz levels `f = 0`, then `1`, then `2`, completing the whole search for one level before trying the next:

1. Let `L` be the number of context lines before the first removed/added line and `T` the number of context lines after the last removed/added line. Drop the first `min(f, L)` and the last `min(f, T)` lines from both the old block and the new block, giving `pattern` and `replacement`.
2. `expected = base + min(f, L) + drift`.
3. Try the positions `expected`, `expected + 1`, `expected - 1`, `expected + 2`, `expected - 2`, ... in that order. A position `p` is acceptable if `p >= floor`, `p + len(pattern) <= len(original lines)`, and the lines at `p .. p + len(pattern) - 1` have exactly the contents of `pattern`. Stop at the first acceptable position. Positions are tried until both directions have left the range `0 .. len(lines)` (an empty pattern matches at any position in that range).

If an acceptable position `p` is found, the lines `p .. p + len(pattern) - 1` of `original` are replaced by `replacement`, then `drift = p - (base + min(f, L))` and `floor = p + len(pattern)`. If no fuzz level finds a position, raise `PatchError` with this hunk's number.

## Trailing newlines in the result

Lines of `original` that are not replaced are copied unchanged, keeping their own trailing newline or lack of it. A line coming from a hunk's replacement ends with `\n` unless the patch marks that body line with a `\` marker line, in which case it has no trailing newline.

Example: `apply_patch('a\nb', '@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+c\n')` returns `'a\nc\n'`; if `+c` is also followed by a marker line the result is `'a\nc'`.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.

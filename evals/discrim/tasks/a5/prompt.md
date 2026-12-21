# Task: gitignore-style path matcher

Create the file `ignore.py` in the repository root. Put all code in that single file. The only module it may import is `re` (not `fnmatch`, `glob`, `pathlib`, `os`, or any third-party package).

It must provide:

```python
class IgnoreRules:
    def __init__(self, text: str): ...
    def ignored(self, path: str, is_dir: bool = False) -> bool: ...
```

`text` is the content of an ignore file. `path` is a relative POSIX path such as `src/app/main.py`: components separated by single `/`, no leading or trailing `/`, no `.` or `..` components. `is_dir` says whether `path` itself is a directory.

## Reading the rules

1. `text` is split into lines at `\n`; one trailing `\r` on a line is removed.
2. Trailing spaces are removed from each line, except a space that is directly preceded by a backslash (`foo\ ` keeps its final escaped space, so the pattern matches the name `foo `; `trail   ` becomes `trail`). Only spaces are trimmed, and only at the end; leading spaces are part of the pattern.
3. A line that is now empty, or that starts with `#`, is skipped. `\#` at the start is a pattern beginning with a literal `#`.
4. A leading `!` makes the rule a *negation* and is removed. `\!` at the start is a pattern beginning with a literal `!`.
5. If the pattern now ends with `/`, that one `/` is removed and the rule is *directory-only*: it can only match paths that are being checked as directories.
6. If the pattern is now empty the line is skipped.
7. If the pattern now contains a `/` anywhere, the rule is *anchored*: it is matched against the whole path, and one leading `/` (if any) is removed first. Otherwise the rule is matched against the last component of the path only, so it applies at any depth (`*.log` matches `a/b/x.log`; `build/` matches a directory named `build` anywhere).

## Pattern syntax

- `*` matches any sequence of characters other than `/`, including the empty sequence.
- `?` matches exactly one character other than `/`.
- `[...]` matches one character other than `/` from the set. `!` or `^` directly after the `[` negates the set. A `]` directly after `[` (or after `[!` / `[^`) is a literal member. `a-z` is an inclusive range; a `-` that is first or last in the set is literal. Inside the brackets a backslash makes the next character a literal member. A `[` that has no closing `]` is a literal `[`.
- Outside brackets, a backslash makes the next character literal (`\*`, `\[`, `\ `, `\\`). A pattern ending in a single unescaped backslash matches nothing.
- `**` has a special meaning only when it is delimited by slashes or by the ends of the pattern:
  - a leading `**/` matches zero or more leading directories (`**/cache` matches `cache`, `a/cache`, `a/b/cache`);
  - a trailing `/**` matches everything inside, at least one more component (`out/**` matches `out/a` and `out/a/b` but not `out`);
  - `/**/` in the middle matches zero or more directories (`src/**/gen` matches `src/gen` and `src/a/b/gen`);
  - a pattern that is exactly `**` matches every path.
  
  Any other run of two or more `*` behaves like a single `*` (`a**b` is `a*b`, `**.tmp` is `*.tmp`).

## Deciding whether a path is ignored

To decide one path *as a file or as a directory*: find the **last** rule in the file that matches it (respecting directory-only). If that rule is a negation, the path is not ignored; if it is a normal rule, the path is ignored; if no rule matches, the path is not ignored.

`ignored(path, is_dir)` first decides each proper ancestor directory of `path`, from the shortest (`a`, then `a/b` for `a/b/c`), as a directory. If any ancestor is ignored, `path` is ignored — a file inside an ignored directory can never be re-included by a later negation. Otherwise the result is the decision for `path` itself with the given `is_dir`.

Example: with the rules `logs/` and `!logs/keep.txt`, `logs/keep.txt` is ignored (its parent directory is). With `/foo/*` and `!/foo/bar`, the directory `foo/bar` and everything inside it are not ignored, while `foo/baz` is.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.

# `notebook` file format version 3: tags and ISO timestamps

The repository contains `notebook/`, a note-taking model with a versioned,
checksummed file format: `model.py` (`Note`, `Notebook`), `format.py` (the
container and its version history), `migrations.py` (the migration chain and
the rules every migration must follow), `files.py` (`dumps`/`loads`/`save`/
`load`), `search.py` and `export.py`. Read the docstrings of `format.py` and
`migrations.py` before you start; the rules written there are requirements of
this task.

Introduce file format **version 3**:

1. Notes gain tags. `Note(...)` accepts a keyword `tags` (default empty): an
   iterable of strings. They are stored on `note.tags` as a tuple, normalised:
   each tag stripped of surrounding whitespace and lower-cased, duplicates
   removed, sorted. A tag that is empty after stripping raises `ValueError`;
   passing a single string instead of an iterable of strings raises
   `TypeError`.
2. The creation time is stored as `note.created_at`, a string in exactly the
   form `YYYY-MM-DDTHH:MM:SSZ`, always in UTC, whatever the local time zone of
   the machine is. `Note(...)` accepts it as the keyword `created_at`; a value
   that is not a valid time in exactly that form raises `ValueError`.
3. Every existing caller must keep working: `Note` still accepts `created`
   (epoch seconds, int, positionally as before or by keyword) and converts it;
   passing both `created` and `created_at` raises `ValueError`; passing neither
   means `"1970-01-01T00:00:00Z"`. `note.created` remains available as a
   read-only property returning the epoch seconds (int); assigning to it raises
   `AttributeError`. `search.recent`, `search.find`, `search.pinned` and
   `export.to_markdown` must return exactly what they return today for the
   same notes.
4. Equality of notes takes `tags` and `created_at` into account.
5. In a version-3 payload each note object has exactly the keys `id`, `title`,
   `body`, `pinned`, `created_at` and `tags` (a list, in normalised order).
   `CURRENT_VERSION` becomes 3 and `dumps`/`save` write version 3.
6. Files of versions 1 and 2 written by the current code must still load,
   with `created_at` derived from their epoch seconds and empty tags. Add the
   migration from version 2 to version 3 following the rules in
   `migrations.py`; existing migrations keep their meaning (each one converts
   exactly one version step). Versions above 3 raise `UnsupportedVersion`;
   checksum and header errors still raise `CorruptFile`.
7. The canonical-file guarantee of `format.py` must hold for version 3, and
   `files.load` must keep writing its backup of older files exactly as
   documented.
8. Add `search.tagged(notebook, tag)`: the notes carrying `tag` (normalised
   the same way as in point 1), sorted by id.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.

# toolout corpus

Synthetic command outputs templated from the real formats of pytest, jest, swift build, cargo test, go test and plain
application logs. `must_keep` lists the substrings that explain the failure; a gate that loses one has lost the cause.
Generated once (seeded); the file is the corpus. Not real user output, no secrets.

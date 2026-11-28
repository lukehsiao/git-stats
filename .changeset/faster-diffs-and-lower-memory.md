---
"git-stats": patch
---

**perf**: Large repositories now run faster and use less peak memory, with identical output. Full-history runs reuse per-thread diff workers with bounded caches, skip redundant commit and blob reads, and count one-sided or unchanged prefix and suffix lines directly. Date- and author-filtered runs reject commits before `.mailmap` lookups and regex checks, and repositories with a git commit-graph decode commits in parallel and pre-filter `--since`/`--until` timestamps from the graph. In `jj` workspaces, conflicted non-boundary merges no longer trigger single-threaded conflict diffs whose counts are discarded, and Windows CRLF endings from `jj git root` are now trimmed.

On a 21,759-commit repository (`prefect`, 16 cores), full-history `HEAD` drops from 1.20 s and 673 MiB to 1.00 s and 507 MiB (-17% time, -25% peak memory). With a commit-graph enabled, `HEAD` runs in 0.92 s (-25%), `--since 2026-01-01` drops from 246 ms to 138 ms (-44%), and `--author` queries drop from 198 ms to 99 ms (-50%).

# Fold commit counts inside repo

## Status

accepted

`Repo::read` previously took an opaque `FnMut(&CommitMeta) -> bool` closure and returned walk-ordered vectors of every kept commit and every commit's Reviewer list. That seam forced single-threaded commit decoding, ran Author regexes and `.mailmap` lookups on date-rejected commits, carried unused timestamps into table building, and allocated strings for every commit rather than every distinct Contributor.

We keep the A-Frame peer split (neither `repo` nor `logic` imports the other) by placing plain query and folding types (`DateWindow`, `Counts`, `StatsAccumulator`, `ReviewsAccumulator`) in `model`. `app` compiles filters in `logic::filter`, passes the date window and a `Sync` Author predicate into `Repo::read`, and hands the folded accumulators to `logic::table` for sorting and `StatsTable` construction.

## Considered Options

- **Keep materialized per-commit vectors**: Simple for tests that assert per-commit diffs in walk order, but wastes O(commits) memory and allocations and blocks parallel commit decoding.
- **Let `repo` depend directly on `logic`**: Avoids moving accumulators to `model`, but breaks A-Frame peer isolation.
- **Fold into `model` accumulators (chosen)**: Eliminates per-commit materialization and unlocks parallel decoding while keeping `logic` and `model` pure and directly property-testable.

## Consequences

- `Repo::read` no longer promises walk order or returns per-commit `DiffStat` lists; repository tests that inspect individual commits query single-commit Revision ranges or distinct Authors instead.
- `model::CommitMeta` is deleted because neither `logic` nor `repo` needs it across the seam.

//! Value objects and pure accumulators passed between the logic and repository modules. Nothing
//! here performs I/O or depends on gix.

use std::collections::HashMap;
use std::collections::hash_map;

/// A person credited in a table: a commit's Author, resolved through `.mailmap` to match git's
/// `%aN`/`%aE`, or a Reviewer named in a trailer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Contributor {
    pub name: String,
    pub email: String,
}

impl Contributor {
    /// The full identity, `Name <email>`, that `--author` patterns match against.
    #[must_use]
    pub fn ident(&self) -> String {
        format!("{} <{}>", self.name, self.email)
    }

    /// The Contributor key that groups and labels a table row: `Name <email>` with `email`, else
    /// `Name`. A Contributor without an email is keyed by the name alone in both modes.
    ///
    /// An empty name uses the email instead, so the row does not show as blank. This differs from
    /// `git shortlog`, which keys such a Contributor as `""`, or ` <email>` with `email`. It also
    /// splits rows: without `email`, git groups every empty-name Contributor into one row, and here
    /// each email gets its own. A missing email differs too: `git shortlog -e` shows `Name <>`.
    #[must_use]
    pub fn key(&self, email: bool) -> String {
        let mut buf = String::new();
        Self::key_str(&self.name, &self.email, email, &mut buf).to_owned()
    }

    /// Borrow or format the Contributor key for `(name, email)` into `buf`.
    ///
    /// Returns a direct slice of `name` or `email` when only one part is used, and writes into
    /// `buf` only when both parts combine as `Name <email>`. Callers that reuse `buf` avoid heap
    /// allocations on lookups.
    #[must_use]
    pub fn key_str<'a>(
        name: &'a str,
        email: &'a str,
        include_email: bool,
        buf: &'a mut String,
    ) -> &'a str {
        if name.is_empty() {
            email
        } else if include_email && !email.is_empty() {
            buf.clear();
            // Three extra bytes hold the space and angle brackets around the email.
            buf.reserve(name.len() + email.len() + 3);
            buf.push_str(name);
            buf.push_str(" <");
            buf.push_str(email);
            buf.push('>');
            buf.as_str()
        } else {
            name
        }
    }
}

/// An inclusive committer-timestamp window in seconds since the Unix epoch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DateWindow {
    pub since: Option<i64>,
    pub until: Option<i64>,
}

impl DateWindow {
    /// Whether `time_seconds` lies within `[since, until]`.
    #[must_use]
    pub fn contains(self, time_seconds: i64) -> bool {
        self.since.is_none_or(|s| time_seconds >= s) && self.until.is_none_or(|u| time_seconds <= u)
    }

    /// Whether neither bound is set.
    #[must_use]
    pub fn is_unbounded(self) -> bool {
        self.since.is_none() && self.until.is_none()
    }
}

/// Line and file changes for a single commit, equivalent to one commit's `git log --numstat`
/// output. Merge commits carry the default (all zero), matching git's default of emitting no
/// numstat for merges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffStat {
    pub insertions: u64,
    pub deletions: u64,
    pub files: u64,
}

/// The sums in one row of the stats table: an Author's, or the Total row's. Sums saturate rather
/// than overflow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub commits: u64,
    pub files: u64,
    pub insertions: u64,
    pub deletions: u64,
}

impl Counts {
    /// The net line delta, insertions minus deletions. Each side is clamped to `i64::MAX` first,
    /// so the difference cannot overflow.
    #[must_use]
    pub fn net(&self) -> i64 {
        let ins = i64::try_from(self.insertions).unwrap_or(i64::MAX);
        let del = i64::try_from(self.deletions).unwrap_or(i64::MAX);
        ins - del
    }

    /// Fold one commit's numstat into these counts using saturating addition.
    pub fn add_commit(&mut self, diff: DiffStat) {
        self.commits = self.commits.saturating_add(1);
        self.files = self.files.saturating_add(diff.files);
        self.insertions = self.insertions.saturating_add(diff.insertions);
        self.deletions = self.deletions.saturating_add(diff.deletions);
    }

    /// Fold another `Counts` into these counts using saturating addition.
    pub fn add_counts(&mut self, other: Self) {
        self.commits = self.commits.saturating_add(other.commits);
        self.files = self.files.saturating_add(other.files);
        self.insertions = self.insertions.saturating_add(other.insertions);
        self.deletions = self.deletions.saturating_add(other.deletions);
    }
}

/// Per-Author commit and line counts folded by Contributor key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatsAccumulator {
    by_key: HashMap<String, Counts>,
}

impl StatsAccumulator {
    /// Create an empty accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether no Author rows have been accumulated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    /// The number of distinct Author Contributor keys.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// The accumulated counts for `key`, if present.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<Counts> {
        self.by_key.get(key).copied()
    }

    /// Sum every Author row into one `Counts` using saturating addition.
    #[must_use]
    pub fn total(&self) -> Counts {
        let mut sum = Counts::default();
        for &counts in self.by_key.values() {
            sum.add_counts(counts);
        }
        sum
    }

    /// Iterate over every `(Contributor key, Counts)` pair in arbitrary order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, Counts)> {
        self.by_key.iter().map(|(k, &v)| (k.as_str(), v))
    }

    /// Fold one commit's numstat for `(name, email)` under the Contributor key selected by
    /// `include_email`.
    pub fn add(&mut self, name: &str, email: &str, include_email: bool, diff: DiffStat) {
        let mut scratch = String::new();
        self.add_with_scratch(name, email, include_email, diff, &mut scratch);
    }

    /// Fold one commit's numstat for `(name, email)`, reusing `scratch` so repeated Contributor
    /// keys allocate no heap memory.
    pub fn add_with_scratch(
        &mut self,
        name: &str,
        email: &str,
        include_email: bool,
        diff: DiffStat,
        scratch: &mut String,
    ) {
        let key = Contributor::key_str(name, email, include_email, scratch);
        if let Some(counts) = self.by_key.get_mut(key) {
            counts.add_commit(diff);
        } else {
            let mut counts = Counts::default();
            counts.add_commit(diff);
            self.by_key.insert(key.to_owned(), counts);
        }
    }

    /// Add pre-folded `counts` under an already-formatted Contributor `key`.
    pub fn add_key_counts(&mut self, key: String, counts: Counts) {
        if let Some(existing) = self.by_key.get_mut(key.as_str()) {
            existing.add_counts(counts);
        } else {
            self.by_key.insert(key, counts);
        }
    }

    /// Merge `other` into `self` using saturating addition.
    pub fn merge(&mut self, other: Self) {
        for (key, counts) in other.by_key {
            self.add_key_counts(key, counts);
        }
    }
}

impl IntoIterator for StatsAccumulator {
    type Item = (String, Counts);
    type IntoIter = hash_map::IntoIter<String, Counts>;

    fn into_iter(self) -> Self::IntoIter {
        self.by_key.into_iter()
    }
}

/// Per-Reviewer commit counts folded by Contributor key. Each Reviewer is credited at most once
/// per commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewsAccumulator {
    by_key: HashMap<String, u64>,
}

impl ReviewsAccumulator {
    /// Create an empty accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether no Reviewer rows have been accumulated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    /// The number of distinct Reviewer Contributor keys.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// The accumulated commit count for `key`, if present.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<u64> {
        self.by_key.get(key).copied()
    }

    /// Iterate over every `(Contributor key, commits)` pair in arbitrary order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, u64)> {
        self.by_key.iter().map(|(k, &v)| (k.as_str(), v))
    }

    /// Credit each distinct Reviewer Contributor key named in one commit at most once.
    pub fn record_commit<N, E>(
        &mut self,
        reviewers: impl IntoIterator<Item = (N, E)>,
        include_email: bool,
    ) where
        N: AsRef<str>,
        E: AsRef<str>,
    {
        let mut seen = Vec::new();
        let mut scratch = String::new();
        self.record_commit_with_scratch(reviewers, include_email, &mut seen, &mut scratch);
    }

    /// Credit each distinct Reviewer Contributor key named in one commit at most once, reusing
    /// `seen` and `scratch` across commits.
    pub fn record_commit_with_scratch<N, E>(
        &mut self,
        reviewers: impl IntoIterator<Item = (N, E)>,
        include_email: bool,
        seen: &mut Vec<String>,
        scratch: &mut String,
    ) where
        N: AsRef<str>,
        E: AsRef<str>,
    {
        let mut iter = reviewers.into_iter();
        let Some((first_name, first_email)) = iter.next() else {
            return;
        };
        let first_key = Contributor::key_str(
            first_name.as_ref(),
            first_email.as_ref(),
            include_email,
            scratch,
        );
        self.credit_one(first_key);
        let Some((second_name, second_email)) = iter.next() else {
            return;
        };
        // Track credited keys only when a commit names more than one Reviewer, so single-reviewer
        // commits avoid copying the key string.
        seen.clear();
        seen.push(first_key.to_owned());
        for (name, email) in std::iter::once((second_name, second_email)).chain(iter) {
            let key = Contributor::key_str(name.as_ref(), email.as_ref(), include_email, scratch);
            if !seen.iter().any(|existing| existing == key) {
                self.credit_one(key);
                seen.push(key.to_owned());
            }
        }
    }

    /// Add `count` commits to an already-formatted Contributor `key` using saturating addition.
    pub fn add_count(&mut self, key: String, count: u64) {
        if let Some(existing) = self.by_key.get_mut(key.as_str()) {
            *existing = existing.saturating_add(count);
        } else {
            self.by_key.insert(key, count);
        }
    }

    /// Merge `other` into `self` using saturating addition.
    pub fn merge(&mut self, other: Self) {
        for (key, count) in other.by_key {
            self.add_count(key, count);
        }
    }

    fn credit_one(&mut self, key: &str) {
        if let Some(count) = self.by_key.get_mut(key) {
            *count = count.saturating_add(1);
        } else {
            self.by_key.insert(key.to_owned(), 1);
        }
    }
}

impl IntoIterator for ReviewsAccumulator {
    type Item = (String, u64);
    type IntoIter = hash_map::IntoIter<String, u64>;

    fn into_iter(self) -> Self::IntoIter {
        self.by_key.into_iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(name: &str, email: &str) -> Contributor {
        Contributor {
            name: name.to_string(),
            email: email.to_string(),
        }
    }

    #[test]
    fn key_shows_the_email_only_when_asked() {
        let ada = who("Ada Lovelace", "ada@x");
        assert_eq!(ada.key(false), "Ada Lovelace");
        assert_eq!(ada.key(true), "Ada Lovelace <ada@x>");
    }

    #[test]
    fn an_empty_name_is_keyed_by_the_email() {
        let anon = who("", "anon@x");
        assert_eq!(anon.key(false), "anon@x");
        assert_eq!(anon.key(true), "anon@x");
    }

    #[test]
    fn a_missing_email_is_left_out_of_the_key() {
        let ada = who("Ada", "");
        assert_eq!(ada.key(false), "Ada");
        assert_eq!(ada.key(true), "Ada");
    }

    /// `--author` matches the whole identity, whatever the key shows.
    #[test]
    fn ident_always_has_both_parts() {
        assert_eq!(who("Ada", "ada@x").ident(), "Ada <ada@x>");
        assert_eq!(who("", "anon@x").ident(), " <anon@x>");
    }

    #[hegel::test]
    fn date_window_membership_is_inclusive_on_both_bounds(tc: hegel::TestCase) {
        const EDGES: [i64; 5] = [i64::MIN, -1, 0, 1, i64::MAX];
        let bound = || {
            hegel::generators::optional(hegel::one_of!(
                hegel::generators::sampled_from(EDGES.as_slice()),
                hegel::generators::integers::<i64>(),
            ))
        };
        let since = tc.draw(bound());
        let until = tc.draw(bound());
        let mut candidates = vec![
            tc.draw(hegel::generators::integers::<i64>()),
            i64::MIN,
            i64::MAX,
        ];
        if let Some(s) = since {
            candidates.push(s);
            candidates.push(s.saturating_sub(1));
            candidates.push(s.saturating_add(1));
        }
        if let Some(u) = until {
            candidates.push(u);
            candidates.push(u.saturating_sub(1));
            candidates.push(u.saturating_add(1));
        }
        let window = DateWindow { since, until };

        assert_eq!(window.is_unbounded(), since.is_none() && until.is_none());
        for time in candidates {
            let expected = since.is_none_or(|s| time >= s) && until.is_none_or(|u| time <= u);
            assert_eq!(
                window.contains(time),
                expected,
                "window={window:?} time={time}"
            );
        }
    }

    #[hegel::test]
    fn contributor_key_str_matches_owned_key(tc: hegel::TestCase) {
        const PARTS: [&str; 5] = ["", "Ada", "Ada Lovelace", "ada@x", "lovelace@y"];
        let mut scratch = String::from("stale-contents");
        let n = tc.draw(
            hegel::generators::integers::<usize>()
                .min_value(1)
                .max_value(10),
        );
        for _ in 0..n {
            let name = tc.draw(hegel::generators::sampled_from(PARTS.as_slice()));
            let email = tc.draw(hegel::generators::sampled_from(PARTS.as_slice()));
            let include_email = tc.draw(hegel::generators::booleans());
            let expected = who(name, email).key(include_email);
            assert_eq!(
                Contributor::key_str(name, email, include_email, &mut scratch),
                expected
            );
        }
    }

    #[hegel::test]
    fn stats_accumulator_folds_and_merges_with_scratch_equivalence(tc: hegel::TestCase) {
        const AUTHORS: [(&str, &str); 6] = [
            ("Ada Lovelace", "ada@x"),
            ("Ada Lovelace", "lovelace@y"),
            ("Bob", "bob@x"),
            ("Bob", ""),
            ("", "anon@x"),
            ("ada", "lower@x"),
        ];
        let include_email = tc.draw(hegel::generators::booleans());
        let n = tc.draw(hegel::generators::integers::<usize>().max_value(50));
        let mut events = Vec::with_capacity(n);
        for _ in 0..n {
            let (name, email) = tc.draw(hegel::generators::sampled_from(AUTHORS.as_slice()));
            let diff = DiffStat {
                insertions: u64::from(tc.draw(hegel::generators::integers::<u32>())),
                deletions: u64::from(tc.draw(hegel::generators::integers::<u32>())),
                files: u64::from(tc.draw(hegel::generators::integers::<u32>())),
            };
            events.push((name, email, diff));
        }

        let mut expected: std::collections::BTreeMap<String, Counts> =
            std::collections::BTreeMap::new();
        let mut via_add = StatsAccumulator::new();
        let mut via_scratch = StatsAccumulator::new();
        let mut scratch = String::new();
        let mut left = StatsAccumulator::new();
        let mut right = StatsAccumulator::new();
        let split = tc.draw(hegel::generators::integers::<usize>().max_value(n));

        for (i, &(name, email, diff)) in events.iter().enumerate() {
            let entry = expected
                .entry(who(name, email).key(include_email))
                .or_default();
            entry.commits += 1;
            entry.files += diff.files;
            entry.insertions += diff.insertions;
            entry.deletions += diff.deletions;

            via_add.add(name, email, include_email, diff);
            via_scratch.add_with_scratch(name, email, include_email, diff, &mut scratch);
            if i < split {
                left.add(name, email, include_email, diff);
            } else {
                right.add(name, email, include_email, diff);
            }
        }
        left.merge(right);

        assert_eq!(via_scratch, via_add);
        assert_eq!(left, via_add);
        let actual: std::collections::BTreeMap<String, Counts> = via_scratch
            .iter()
            .map(|(k, c)| (k.to_string(), c))
            .collect();
        assert_eq!(actual, expected);
    }

    #[hegel::test]
    fn stats_accumulator_saturates_and_clamps_net_at_u64_bounds(tc: hegel::TestCase) {
        const BOUNDARIES: [u64; 4] = [0, 1, i64::MAX.cast_unsigned(), u64::MAX];
        let edge_or_any = || {
            hegel::one_of!(
                hegel::generators::sampled_from(BOUNDARIES.as_slice()),
                hegel::generators::integers::<u64>(),
            )
        };
        let n = tc.draw(
            hegel::generators::integers::<usize>()
                .min_value(1)
                .max_value(12),
        );
        let mut diffs = Vec::with_capacity(n);
        let mut acc = StatsAccumulator::new();
        let mut scratch = String::new();
        for _ in 0..n {
            let diff = DiffStat {
                insertions: tc.draw(edge_or_any()),
                deletions: tc.draw(edge_or_any()),
                files: tc.draw(edge_or_any()),
            };
            diffs.push(diff);
            acc.add_with_scratch("Ada", "ada@x", false, diff, &mut scratch);
        }

        let sat = |f: fn(&DiffStat) -> u64| -> u64 {
            let sum: u128 = diffs.iter().map(|d| u128::from(f(d))).sum();
            u64::try_from(sum).unwrap_or(u64::MAX)
        };
        let clamped = |v: u64| i128::from(v).min(i128::from(i64::MAX));
        let got = acc.get("Ada").unwrap();
        let ins = sat(|d| d.insertions);
        let del = sat(|d| d.deletions);
        assert_eq!(got.commits, u64::try_from(n).unwrap());
        assert_eq!(got.files, sat(|d| d.files));
        assert_eq!(got.insertions, ins);
        assert_eq!(got.deletions, del);
        assert_eq!(i128::from(got.net()), clamped(ins) - clamped(del));
        assert_eq!(acc.total(), got);
    }

    #[hegel::test]
    fn reviews_accumulator_deduplicates_per_commit_by_contributor_key(tc: hegel::TestCase) {
        const REVIEWERS: [(&str, &str); 6] = [
            ("Ada", "ada@work"),
            ("Ada", "ada@home"),
            ("Bob", "bob@x"),
            ("Bob", ""),
            ("", "anon@x"),
            ("ada", "lower@x"),
        ];
        let include_email = tc.draw(hegel::generators::booleans());
        let n = tc.draw(hegel::generators::integers::<usize>().max_value(25));
        let mut commits = Vec::with_capacity(n);
        for _ in 0..n {
            let picks = tc.draw(
                hegel::generators::vecs(hegel::generators::sampled_from(REVIEWERS.as_slice()))
                    .max_size(5),
            );
            commits.push(picks);
        }

        let mut expected: std::collections::BTreeMap<String, u64> =
            std::collections::BTreeMap::new();
        let mut acc = ReviewsAccumulator::new();
        let mut seen = Vec::new();
        let mut scratch = String::new();
        let mut left = ReviewsAccumulator::new();
        let mut right = ReviewsAccumulator::new();
        let split = tc.draw(hegel::generators::integers::<usize>().max_value(n));

        for (i, commit) in commits.iter().enumerate() {
            let keys: std::collections::BTreeSet<String> = commit
                .iter()
                .map(|&(name, email)| who(name, email).key(include_email))
                .collect();
            for key in keys {
                *expected.entry(key).or_default() += 1;
            }
            acc.record_commit_with_scratch(
                commit.iter().copied(),
                include_email,
                &mut seen,
                &mut scratch,
            );
            if i < split {
                left.record_commit(commit.iter().copied(), include_email);
            } else {
                right.record_commit(commit.iter().copied(), include_email);
            }
        }
        left.merge(right);

        assert_eq!(left, acc);
        let actual: std::collections::BTreeMap<String, u64> =
            acc.iter().map(|(k, c)| (k.to_string(), c)).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn reviews_accumulator_saturates_on_merge() {
        let mut a = ReviewsAccumulator::new();
        a.add_count("Ada".to_string(), u64::MAX);
        let mut b = ReviewsAccumulator::new();
        b.record_commit([("Ada", "ada@x")], false);
        a.merge(b);
        assert_eq!(a.get("Ada"), Some(u64::MAX));
    }
}

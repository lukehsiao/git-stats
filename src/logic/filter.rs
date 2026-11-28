use gix::date::ZonedDateTime;
use regex::RegexSet;

use crate::error::{Error, Result};
use crate::model::DateWindow;

/// Which commits count toward the stats table: those by a matching author, committed inside a date
/// window. Mirrors `git log --author/--since/--until`.
#[derive(Debug, Clone)]
pub struct CommitFilter {
    authors: Option<RegexSet>,
    dates: DateWindow,
}

impl CommitFilter {
    /// Compile the author patterns and parse the date window. Each bound is optional and
    /// inclusive. Dates accept ISO 8601, RFC 2822, Unix timestamps, and relative spellings like "2
    /// weeks ago" (a documented subset of git's approxidate), which resolve against `now`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidDate`] if a bound is not a recognized date, or
    /// [`Error::AuthorPattern`] if a pattern is not a valid regex.
    pub fn new(
        authors: &[String],
        since: Option<&str>,
        until: Option<&str>,
        now: &ZonedDateTime,
    ) -> Result<Self> {
        let since = since.map(|s| parse_date(s, now)).transpose()?;
        let until = until.map(|u| parse_date(u, now)).transpose()?;
        let authors = if authors.is_empty() {
            None
        } else {
            Some(RegexSet::new(authors)?)
        };
        Ok(Self {
            authors,
            dates: DateWindow { since, until },
        })
    }

    /// The parsed inclusive committer-timestamp window.
    #[must_use]
    pub fn dates(&self) -> DateWindow {
        self.dates
    }

    /// Whether at least one `--author` pattern was compiled.
    #[must_use]
    pub fn has_author_filter(&self) -> bool {
        self.authors.is_some()
    }

    /// Whether the Author identity `Name <email>` matches at least one compiled pattern, or
    /// unconditionally `true` when no `--author` patterns are set.
    #[must_use]
    pub fn matches_author(&self, name: &str, email: &str) -> bool {
        let Some(authors) = &self.authors else {
            return true;
        };
        // Three extra bytes hold the space and angle brackets around the email.
        let mut ident = String::with_capacity(name.len() + email.len() + 3);
        ident.push_str(name);
        ident.push_str(" <");
        ident.push_str(email);
        ident.push('>');
        authors.is_match(&ident)
    }

    /// Whether a commit with Author `(name, email)` and committer timestamp `time_seconds` counts.
    /// Evaluates the date window before formatting or matching the Author identity.
    #[must_use]
    pub fn keeps(&self, name: &str, email: &str, time_seconds: i64) -> bool {
        self.dates.contains(time_seconds) && self.matches_author(name, email)
    }
}

/// Parse a `--since`/`--until` date into seconds since the Unix epoch.
fn parse_date(input: &str, now: &ZonedDateTime) -> Result<i64> {
    gix::date::parse(input, Some(now.clone()))
        .map(|time| time.seconds)
        .map_err(|e| Error::InvalidDate {
            input: input.to_string(),
            message: e.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::DateWindow;
    use hegel::generators;

    /// An arbitrary but fixed `now`. Its odd offset makes a test that depends on the time zone by
    /// accident stand out.
    fn now() -> ZonedDateTime {
        "2001-02-03T04:05:06+05:45[+05:45]".parse().unwrap()
    }

    /// Multi-word names exercise filtering against idents that contain spaces. Some begin with "a",
    /// so the `^a` pattern keeps a mix.
    #[hegel::composite]
    fn commit_fields(tc: &hegel::TestCase) -> (String, String, i64) {
        const NAMES: [&str; 4] = ["ada lovelace", "amy pond", "bob ross", "carol kane"];
        let name = tc.draw(generators::sampled_from(NAMES.as_slice()));
        (
            name.to_string(),
            format!("{name}@example.com"),
            tc.draw(generators::integers::<i64>()),
        )
    }

    /// A commit is kept exactly when its committer time lies in `[since, until]`, and `dates()`
    /// exposes the parsed `DateWindow`.
    #[hegel::test]
    fn date_window_membership(tc: hegel::TestCase) {
        let (name, email, time) = tc.draw(commit_fields());
        let since = tc.draw(generators::optional(generators::integers::<i64>()));
        let until = tc.draw(generators::optional(generators::integers::<i64>()));
        let want_window = DateWindow { since, until };
        let since = since.map(|s| format!("@{s}"));
        let until = until.map(|u| format!("@{u}"));
        let filter = CommitFilter::new(&[], since.as_deref(), until.as_deref(), &now()).unwrap();
        assert_eq!(filter.dates(), want_window);
        assert!(!filter.has_author_filter());
        assert!(filter.matches_author(&name, &email));
        assert_eq!(
            filter.keeps(&name, &email, time),
            want_window.contains(time)
        );
    }

    /// A relative date counts back from `now`, to the second.
    #[test]
    fn relative_dates_resolve_against_now() {
        let now = now();
        let day_ago = now.timestamp().as_second() - 24 * 60 * 60;
        let filter = CommitFilter::new(&[], Some("1 day ago"), None, &now).unwrap();
        assert!(filter.keeps("Ada", "ada@x", day_ago));
        assert!(!filter.keeps("Ada", "ada@x", day_ago - 1));
    }

    /// With several patterns, a commit is kept when its whole `Name <email>` identity matches any
    /// one of them and its timestamp lies in the date window.
    #[hegel::test]
    fn author_filter_matches_any_pattern_against_the_ident(tc: hegel::TestCase) {
        let (name, email, time) = tc.draw(commit_fields());
        let since = tc.draw(generators::optional(generators::integers::<i64>()));
        let until = tc.draw(generators::optional(generators::integers::<i64>()));
        let patterns = ["^a".to_string(), "ross@".to_string()];
        let since_str = since.map(|s| format!("@{s}"));
        let until_str = until.map(|u| format!("@{u}"));
        let filter = CommitFilter::new(
            &patterns,
            since_str.as_deref(),
            until_str.as_deref(),
            &now(),
        )
        .unwrap();
        let author_want = name.starts_with('a') || name == "bob ross";
        let date_want = DateWindow { since, until }.contains(time);
        assert!(filter.has_author_filter());
        assert_eq!(filter.matches_author(&name, &email), author_want);
        assert_eq!(filter.keeps(&name, &email, time), date_want && author_want);
    }

    #[test]
    fn an_invalid_pattern_is_an_error() {
        let err = CommitFilter::new(&["[".to_string()], None, None, &now()).unwrap_err();
        assert!(matches!(err, Error::AuthorPattern(_)), "{err:?}");
    }

    #[test]
    fn an_unparseable_date_is_an_error() {
        let err = CommitFilter::new(&[], None, Some("not-a-real-date"), &now()).unwrap_err();
        assert!(matches!(err, Error::InvalidDate { .. }), "{err:?}");
    }
}

//! Application: the thin coordinator. It validates the filters, reads the Revision range through
//! the repository with those filters, and builds the tables. It returns the report as data;
//! rendering it is the caller's choice.

use gix::date::ZonedDateTime;

use crate::cli::Cli;
use crate::error::Result;
use crate::logic::filter::CommitFilter;
use crate::logic::table::{self, Report};
use crate::repo::{AuthorMatcher, Query, Repo};

/// Build the report that the command line asks for: the stats table, and the reviews table with
/// `--reviews`. Relative `--since` and `--until` dates resolve against `now`.
///
/// # Errors
///
/// Returns an error if the revision range cannot be resolved, a date or author pattern is invalid,
/// or a commit's diff cannot be read.
pub fn run(repo: &Repo, cli: &Cli, now: &ZonedDateTime) -> Result<Report> {
    // Validate the filters first. They are cheap to compile, and a typo'd pattern or date should
    // error immediately, not after a walk that can take minutes on a large history.
    let filter = CommitFilter::new(&cli.author, cli.since.as_deref(), cli.until.as_deref(), now)?;
    let author_matcher = |name: &str, email: &str| filter.matches_author(name, email);
    let query = Query {
        range: cli.rev_range.as_deref(),
        dates: filter.dates(),
        author: filter
            .has_author_filter()
            .then_some(&author_matcher as AuthorMatcher<'_>),
        email: cli.email,
        reviews: cli.reviews,
    };
    let commits = repo.read(&query)?;
    let stats = table::stats_table(commits.stats, cli.sort, cli.reverse);
    // Reviews cover the full range, ignoring the author and date filters, to match the original
    // tool's behavior.
    let reviews = commits.reviews.map_or_default(table::reviews_table);
    Ok(Report {
        stats,
        reviews,
        reached_shallow_boundary: commits.reached_shallow_boundary,
    })
}

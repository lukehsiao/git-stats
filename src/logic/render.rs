use std::fmt::Write as _;

use unicode_width::UnicodeWidthStr;
use yansi::Paint;

use crate::logic::table::{Column, Counts, Report, Review, StatsTable};

/// Render the report as text: the stats table, then the reviews table after a blank line. A table
/// with nothing to show is left out, along with its blank line, so the text never opens with one.
/// Non-empty text ends with exactly one newline; an empty report renders as the empty string.
///
/// Blue comes from the ANSI 16 palette so terminal themes can remap it. Styling is gated by yansi's
/// global condition, so it is plain text when color is disabled.
#[must_use]
pub fn report(report: &Report) -> String {
    let mut out = String::new();
    if let Some(stats) = &report.stats {
        out.push_str(&render_stats(stats));
        out.push('\n');
    }
    if !report.reviews.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&render_reviews(&report.reviews));
        out.push('\n');
    }
    out
}

/// Render the per-author stats table, with the Total row last and in bold blue.
fn render_stats(stats: &StatsTable) -> String {
    let header: Vec<&str> = Column::all().iter().map(|&c| label(c)).collect();
    let row = |key: &str, counts: Counts| -> Vec<String> {
        Column::all()
            .iter()
            .map(|&c| cell(c, key, counts))
            .collect()
    };
    let rows: Vec<Vec<String>> = stats.rows().iter().map(|r| row(&r.key, r.counts)).collect();
    table(&header, &rows, Some(&row("Total", stats.total())))
}

/// The header of column `c` in the stats table.
fn label(c: Column) -> &'static str {
    match c {
        Column::Author => "Author",
        Column::Commits => "Commits",
        Column::Files => "Changed Files",
        Column::Insertions => "Insertions",
        Column::Deletions => "Deletions",
        Column::Net => "Net Δ",
    }
}

/// The text of column `c` in the stats table row labelled `key`.
fn cell(c: Column, key: &str, counts: Counts) -> String {
    match c {
        Column::Author => key.to_string(),
        Column::Commits => counts.commits.to_string(),
        Column::Files => counts.files.to_string(),
        Column::Insertions => display_add(counts.insertions),
        Column::Deletions => display_del(counts.deletions),
        Column::Net => display_net(counts.net()),
    }
}

/// Render the per-reviewer table. For consistency with the stats table, its header row is bold
/// blue.
fn render_reviews(rows: &[Review]) -> String {
    const HEADER: [&str; 2] = ["Reviewer/Tester", "Commits"];
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| vec![r.key.clone(), r.commits.to_string()])
        .collect();
    table(&HEADER, &cells, None)
}

/// Lay out `header` above `rows`, and then the `total` row if there is one, as a borderless table.
/// The header and the total row are bold blue.
///
/// Every column is as wide as its widest entry, adjacent columns are separated by two spaces, and
/// the leading column is left-aligned while the numeric columns after it are right-aligned. Lines
/// carry no leading or trailing padding and the result has no trailing newline, so a caller decides
/// how the table is terminated.
fn table(header: &[&str], rows: &[Vec<String>], total: Option<&[String]>) -> String {
    let body = rows
        .iter()
        .map(|r| (r.as_slice(), false))
        .chain(total.map(|t| (t, true)));
    let widths = column_widths(header, body.clone().map(|(row, _)| row));
    let mut out = String::new();
    push_row(&mut out, header.iter().copied(), &widths, true);
    for (row, bold) in body {
        out.push('\n');
        push_row(&mut out, row.iter().map(String::as_str), &widths, bold);
    }
    out
}

/// The display width of the widest entry in each column, headers included.
fn column_widths<'a>(header: &[&str], rows: impl Iterator<Item = &'a [String]>) -> Vec<usize> {
    let mut widths: Vec<usize> = header.iter().map(|h| h.width()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    widths
}

fn push_row<'a>(
    out: &mut String,
    cells: impl Iterator<Item = &'a str>,
    widths: &[usize],
    bold: bool,
) {
    let columns = widths.len();
    for (i, (cell, &width)) in cells.zip(widths).enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        // Measured rather than assumed, because a cell can exceed the column width only if it was
        // not among the entries the widths were taken from.
        let padding = width.saturating_sub(cell.width());
        if i == 0 {
            push_cell(out, cell, bold);
            // Padding the final column would only add invisible trailing space.
            if columns > 1 {
                out.extend(std::iter::repeat_n(' ', padding));
            }
        } else {
            out.extend(std::iter::repeat_n(' ', padding));
            push_cell(out, cell, bold);
        }
    }
}

fn push_cell(out: &mut String, cell: &str, bold: bool) {
    if bold {
        // Writing to a `String` cannot fail, so there is no error to handle.
        let _ = write!(out, "{}", cell.blue().bold());
    } else {
        out.push_str(cell);
    }
}

/// Format a deletion count: `0` stays `0`, otherwise it is shown as `-n`.
fn display_del(n: u64) -> String {
    match n {
        0 => "0".to_string(),
        n => format!("-{n}"),
    }
}

/// Format an insertion count: `0` stays `0`, otherwise it is shown as `+n`.
fn display_add(n: u64) -> String {
    match n {
        0 => "0".to_string(),
        n => format!("+{n}"),
    }
}

/// Format a net line delta: positive values get a leading `+`, zero and negative values render with
/// their natural sign (`0`, `-5`).
fn display_net(n: i64) -> String {
    if n > 0 {
        format!("+{n}")
    } else {
        format!("{n}")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use hegel::generators;
    use unicode_width::UnicodeWidthStr;

    use super::report;
    use crate::logic::table::{Column, Report, Review, StatsTable, stats_table};
    use crate::model::{CommitMeta, Contributor, DiffStat};

    /// Turn yansi's styling on or off until the guard drops. The switch is global, and `cargo
    /// test` runs tests on parallel threads, so each test holds this lock while it renders.
    fn styling(on: bool) -> MutexGuard<'static, ()> {
        static SWITCH: Mutex<()> = Mutex::new(());
        let guard = SWITCH.lock().unwrap_or_else(PoisonError::into_inner);
        if on {
            yansi::enable();
        } else {
            yansi::disable();
        }
        guard
    }

    fn stats_report(stats: StatsTable) -> Report {
        Report {
            stats: Some(stats),
            reviews: Vec::new(),
            reached_shallow_boundary: false,
        }
    }

    fn reviews_report(reviews: Vec<Review>) -> Report {
        Report {
            stats: None,
            reviews,
            reached_shallow_boundary: false,
        }
    }

    /// The stats table of one commit per `(author name, diff)`. The Authors have no email, so an
    /// empty name gives an empty Author cell.
    fn table_of(commits: &[(&str, DiffStat)]) -> Option<StatsTable> {
        let commits: Vec<(CommitMeta, DiffStat)> = commits
            .iter()
            .map(|&(name, diff)| {
                let author = Contributor {
                    name: name.to_string(),
                    email: String::new(),
                };
                let meta = CommitMeta {
                    author,
                    time_seconds: 0,
                };
                (meta, diff)
            })
            .collect();
        stats_table(&commits, false, Column::Commits, false)
    }

    fn diff(files: u64, insertions: u64, deletions: u64) -> DiffStat {
        DiffStat {
            insertions,
            deletions,
            files,
        }
    }

    /// The pool mixes ASCII with wide CJK and a combining accent, because column widths are
    /// measured in terminal cells rather than bytes or `char`s.
    #[hegel::composite]
    fn any_stats_table(tc: &hegel::TestCase) -> StatsTable {
        const NAMES: [&str; 5] = ["Ada", "Ada Lovelace", "格蕾丝 <g@x>", "Jose\u{301}", ""];
        let n = tc.draw(generators::integers::<usize>().min_value(1).max_value(20));
        let mut commits = Vec::with_capacity(n);
        for _ in 0..n {
            let who = tc.draw(generators::sampled_from(NAMES.as_slice()));
            let files = tc.draw(generators::integers::<u64>());
            let insertions = tc.draw(generators::integers::<u64>());
            let deletions = tc.draw(generators::integers::<u64>());
            commits.push((who, diff(files, insertions, deletions)));
        }
        table_of(&commits).unwrap()
    }

    /// Columns only line up if every line occupies the same number of terminal cells, which is the
    /// whole job of the width measurement.
    #[hegel::test]
    fn every_stats_line_is_equally_wide(tc: hegel::TestCase) {
        let _plain = styling(false);
        let out = report(&stats_report(tc.draw(any_stats_table())));
        let widths: Vec<usize> = out.lines().map(UnicodeWidthStr::width).collect();
        assert!(
            widths.windows(2).all(|w| w[0] == w[1]),
            "line widths differ: {widths:?}\n{out}"
        );
    }

    #[hegel::test]
    fn stats_lines_never_end_in_whitespace(tc: hegel::TestCase) {
        let _plain = styling(false);
        let out = report(&stats_report(tc.draw(any_stats_table())));
        for line in out.lines() {
            assert_eq!(line.trim_end(), line, "trailing space in:\n{out}");
        }
    }

    #[test]
    fn columns_are_two_spaces_apart_with_numbers_right_aligned() {
        let _plain = styling(false);
        let table = table_of(&[("Ada", diff(3, 1, 2)), ("Bob", diff(1, 4, 0))]).unwrap();
        let out = report(&stats_report(table));
        assert_eq!(
            out,
            concat!(
                "Author  Commits  Changed Files  Insertions  Deletions  Net Δ\n",
                "Ada           1              3          +1         -2     -1\n",
                "Bob           1              1          +4          0     +4\n",
                "Total         2              4          +5         -2     +3\n",
            )
        );
    }

    /// The header and the Total row are bold, and no Author row is.
    #[test]
    fn only_the_header_and_total_rows_are_bold() {
        let _styled = styling(true);
        let table = table_of(&[("Ada", diff(3, 1, 2)), ("Bob", diff(1, 4, 0))]).unwrap();
        let out = report(&stats_report(table));
        let bold: Vec<bool> = out.lines().map(|l| l.contains('\u{1b}')).collect();
        assert_eq!(bold, [true, false, false, true], "{out:?}");
    }

    /// An author wider than its header widens the column for every other row.
    #[test]
    fn a_long_author_widens_the_first_column() {
        let _plain = styling(false);
        let table = table_of(&[
            ("Ada", diff(1, 1, 0)),
            ("Grace Brewster Hopper", diff(1, 1, 0)),
        ])
        .unwrap();
        let out = report(&stats_report(table));
        // Every line's first column is padded to the widest author, so the second column starts at
        // the same offset on all of them.
        let width = "Grace Brewster Hopper".len();
        let labels = ["Author", "Ada", "Grace Brewster Hopper", "Total"];
        assert_eq!(out.lines().count(), labels.len(), "in:\n{out}");
        for (line, author) in out.lines().zip(labels) {
            assert_eq!(&line[..width], &format!("{author:<width$}"), "in:\n{out}");
        }
    }

    #[test]
    fn reviews_render_two_columns() {
        let _plain = styling(false);
        let rows = vec![Review {
            key: "Ada".to_string(),
            commits: 3,
        }];
        assert_eq!(
            report(&reviews_report(rows)),
            concat!("Reviewer/Tester  Commits\n", "Ada                    3\n")
        );
    }

    /// For any report, the text never opens with a blank line, and non-empty text ends with exactly
    /// one newline. A blank line separates the tables only when both show, so the reviews table
    /// alone starts at the top.
    #[hegel::test]
    fn report_framing_is_stable(tc: hegel::TestCase) {
        let _plain = styling(false);
        let stats = if tc.draw(generators::booleans()) {
            Some(tc.draw(any_stats_table()))
        } else {
            None
        };
        let n = tc.draw(generators::integers::<u64>().max_value(3));
        let reviews: Vec<Review> = (0..n)
            .map(|commits| Review {
                key: "Rev Iewer".to_string(),
                commits,
            })
            .collect();
        let both = stats.is_some() && !reviews.is_empty();
        let reviews_only = stats.is_none() && !reviews.is_empty();
        let out = report(&Report {
            stats,
            reviews,
            reached_shallow_boundary: false,
        });

        assert!(!out.starts_with('\n'), "report opens blank: {out:?}");
        if !out.is_empty() {
            assert!(
                out.ends_with('\n') && !out.ends_with("\n\n"),
                "report should end with exactly one newline: {out:?}"
            );
        }
        assert_eq!(out.matches("\n\n").count(), usize::from(both), "{out:?}");
        if reviews_only {
            assert!(out.starts_with("Reviewer/Tester"), "{out:?}");
        }
    }

    #[test]
    fn an_empty_report_renders_nothing() {
        let empty = Report {
            stats: None,
            reviews: Vec::new(),
            reached_shallow_boundary: false,
        };
        assert_eq!(report(&empty), "");
    }

    /// Rendered insertion, deletion, and net cells follow their sign rules across the full `u64`
    /// range, including `0`, `i64::MAX`, and `u64::MAX`.
    #[hegel::test]
    fn line_count_signs_render_across_u64_bounds(tc: hegel::TestCase) {
        const BOUNDARIES: [u64; 4] = [0, 1, i64::MAX.cast_unsigned(), u64::MAX];
        let edge_or_any = || {
            hegel::one_of!(
                generators::sampled_from(BOUNDARIES.as_slice()),
                generators::integers::<u64>(),
            )
        };
        let files = tc.draw(generators::integers::<u64>());
        let insertions = tc.draw(edge_or_any());
        let deletions = tc.draw(edge_or_any());

        let _plain = styling(false);
        let table = table_of(&[("Ada", diff(files, insertions, deletions))]).unwrap();
        let out = report(&stats_report(table));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "unexpected report shape:\n{out}");

        let expected_ins = if insertions == 0 {
            "0".to_string()
        } else {
            format!("+{insertions}")
        };
        let expected_del = if deletions == 0 {
            "0".to_string()
        } else {
            format!("-{deletions}")
        };
        let clamped_ins = i128::from(insertions).min(i128::from(i64::MAX));
        let clamped_del = i128::from(deletions).min(i128::from(i64::MAX));
        let net = clamped_ins - clamped_del;
        let expected_net = if net > 0 {
            format!("+{net}")
        } else {
            net.to_string()
        };

        for row in &lines[1..] {
            let cols: Vec<&str> = row.split_whitespace().collect();
            assert_eq!(cols.len(), 6, "unexpected columns in row: {row:?}");
            assert_eq!(cols[3], expected_ins, "insertions in:\n{out}");
            assert_eq!(cols[4], expected_del, "deletions in:\n{out}");
            assert_eq!(cols[5], expected_net, "net in:\n{out}");
        }
    }
}

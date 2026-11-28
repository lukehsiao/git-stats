//! The jj adapter: the `jj` CLI evaluates a revset in a workspace, and gix reads the commits it
//! selects from the git store that backs the workspace.

use std::path::Path;
use std::process::{Command, Stdio};

use super::Selected;
use crate::error::{Error, Result};
use crate::model::DiffStat;

/// Open the git repository that backs the jj workspace rooted at `workspace`.
pub(super) fn open(workspace: &Path) -> Result<gix::ThreadSafeRepository> {
    // Reading the store location needs no snapshot of the working copy. The revset selection
    // snapshots it later, before any commit is read.
    let git_dir = run(
        workspace,
        "git root",
        &["git", "root", "--ignore-working-copy"],
    )?;
    let git_dir = trim_git_root(&git_dir);
    let mut repo = gix::open(git_dir).map_err(|e| Error::OpenRepository(Box::new(e)))?;
    // gix reads `.mailmap` and `.gitattributes` from the worktree of the git store. jj's own store
    // has none, and a colocated or external store's worktree may be another workspace. So the
    // workspace stands in for the worktree, as the checkout does for git.
    repo.set_workdir(workspace.to_path_buf())
        .map_err(|e| Error::OpenRepository(Box::new(e)))?;
    Ok(repo.into_sync())
}

/// Strip trailing line endings from `jj git root` output while keeping path characters intact.
fn trim_git_root(output: &str) -> &str {
    output.trim_end_matches(['\r', '\n'])
}

/// Select every commit in the jj `revset`, which defaults to `::@`, with jj's numstat for each
/// commit that [`LOG_TEMPLATE`] gives one.
pub(super) fn select(workspace: &Path, revset: Option<&str>) -> Result<Selected<'static>> {
    // Like any jj command, `jj log` snapshots the working copy first, so `@` includes edits that
    // are not yet committed elsewhere.
    let out = run(
        workspace,
        "log",
        &[
            "log",
            "--no-graph",
            "--revisions",
            revset.unwrap_or("::@"),
            "--template",
            LOG_TEMPLATE,
        ],
    )?;
    Ok(Selected::Collected(parse_log(&out)?))
}

/// Parse the output of `jj log` with [`LOG_TEMPLATE`]: each commit in order, with jj's numstat
/// when it printed one. A line that does not parse is an error.
fn parse_log(out: &str) -> Result<Vec<(gix::ObjectId, Option<DiffStat>)>> {
    out.lines()
        .filter_map(|line| match parse_log_line(line) {
            // jj's `root()` is a virtual commit with an all-zero ID and no git object to read.
            Some((id, _)) if id.is_null() => None,
            Some(commit) => Some(Ok(commit)),
            None => Some(Err(Error::JjOutput {
                command: "log",
                output: line.to_string(),
            })),
        })
        .collect()
}

/// The `jj log` template for [`select`]: one line per commit with its ID. A non-merge commit that
/// is conflicted, or has a conflicted parent, also gets its file, insertion, and deletion counts.
/// jj stores a conflict as a git tree of `.jjconflict-*` directories, so a git diff that touches
/// one would count those directories instead of the change. Merges add nothing in git numstats, so
/// `parents.len() <= 1` skips jj's single-threaded diff on non-boundary merges. At the Shallow
/// boundary, jj gives a merge `root()` as its only parent, so it still passes the guard and gets
/// its materialized whole-tree diff. jj diffs only these commits because its diff is
/// single-threaded and roughly ten times slower than the parallel gix diff on a 12,000-commit
/// history.
const LOG_TEMPLATE: &str = r#"
commit_id ++ if(
  parents.len() <= 1 && (conflict || parents.any(|p| p.conflict())),
  " " ++ self.diff().stat().files().len()
    ++ " " ++ self.diff().stat().total_added()
    ++ " " ++ self.diff().stat().total_removed()
) ++ "\n"
"#;

/// Parse one line printed by [`LOG_TEMPLATE`], without its newline.
fn parse_log_line(line: &str) -> Option<(gix::ObjectId, Option<DiffStat>)> {
    let mut fields = line.split(' ');
    let id = gix::ObjectId::from_hex(fields.next()?.as_bytes()).ok()?;
    let diff = match [fields.next(), fields.next(), fields.next(), fields.next()] {
        [None, ..] => None,
        [Some(files), Some(insertions), Some(deletions), None] => Some(DiffStat {
            files: files.parse().ok()?,
            insertions: insertions.parse().ok()?,
            deletions: deletions.parse().ok()?,
        }),
        _ => return None,
    };
    Some((id, diff))
}

/// A diff resource cache with the `.gitattributes` of the workspace. The index and `HEAD` of jj's
/// git store may be empty, or may belong to another workspace, so attributes come only from the
/// files in this workspace, which [`open`] made the worktree.
pub(super) fn diff_cache(repo: &gix::Repository) -> Result<gix::diff::blob::Platform> {
    let err = |e: gix::Error| Error::DiffSetup(Box::new(e));
    let index = gix::index::State::new(repo.object_hash());
    let attributes = repo
        .attributes_only(
            &index,
            gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
        )
        .map_err(err)?
        .detach();
    gix::diff::resource_cache(
        repo,
        gix::diff::blob::pipeline::Mode::ToGit,
        attributes,
        gix::diff::blob::pipeline::WorktreeRoots::default(),
    )
    .map_err(err)
}

/// Run `jj` in `workspace` and return its stdout. `command` names the subcommand in errors. jj's
/// stderr passes through, so its own errors, hints, and warnings reach the user verbatim.
fn run(workspace: &Path, command: &'static str, args: &[&str]) -> Result<String> {
    let out = Command::new("jj")
        .current_dir(workspace)
        // Keep stdout machine-readable whatever the user's jj config says. A wrapped line would
        // split a commit's fields across two lines.
        .args([
            "--no-pager",
            "--color=never",
            "--config",
            "ui.log-word-wrap=false",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(Error::SpawnJj)?;
    if !out.status.success() {
        return Err(Error::Jj {
            command,
            status: out.status,
        });
    }
    String::from_utf8(out.stdout).map_err(|e| Error::JjOutput {
        command,
        output: String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use hegel::generators;

    use super::{parse_log, parse_log_line, select, trim_git_root};
    use crate::error::Error;
    use crate::model::DiffStat;

    struct JjWorkspace {
        _dir: tempfile::TempDir,
        config: PathBuf,
        ws: PathBuf,
        repo_config_dir: Option<PathBuf>,
    }

    impl Drop for JjWorkspace {
        fn drop(&mut self) {
            if let Some(dir) = &self.repo_config_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    impl JjWorkspace {
        fn init() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("config.toml");
            std::fs::write(
                &config,
                "[user]\nname = \"Ada\"\nemail = \"ada@example.com\"\n",
            )
            .unwrap();
            let ws = dir.path().join("ws");
            std::fs::create_dir(&ws).unwrap();
            let mut fixture = Self {
                _dir: dir,
                config,
                ws,
                repo_config_dir: None,
            };
            fixture.jj(&["git", "init", "--no-colocate"]);
            let repo_config = PathBuf::from(fixture.jj(&["config", "path", "--repo"]));
            fixture.repo_config_dir = repo_config.parent().map(Path::to_path_buf);
            fixture.jj(&["config", "set", "--repo", "user.name", "Ada"]);
            fixture.jj(&["config", "set", "--repo", "user.email", "ada@example.com"]);
            fixture.jj(&["config", "set", "--repo", "signing.behavior", "drop"]);
            fixture
        }

        fn jj(&self, args: &[&str]) -> String {
            let out = Command::new("jj")
                .current_dir(&self.ws)
                .arg("--color=never")
                .args(args)
                .env("JJ_CONFIG", &self.config)
                .output()
                .expect("jj should be installed");
            assert!(
                out.status.success(),
                "jj {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        }

        fn write(&self, file: &str, contents: &str) {
            std::fs::write(self.ws.join(file), contents).unwrap();
        }
    }

    #[test]
    fn jj_git_root_trims_lf_and_crlf() {
        assert_eq!(trim_git_root("/repo/.git\n"), "/repo/.git");
        assert_eq!(trim_git_root("C:\\repo\\.git\r\n"), "C:\\repo\\.git");
        assert_eq!(trim_git_root("/repo/.git"), "/repo/.git");
        assert_eq!(trim_git_root("/repo/dir \r\n"), "/repo/dir ");
    }

    /// Non-boundary conflicted merges do not request a single-threaded jj diff, while a
    /// single-parent commit with a conflicted merge parent still gets its materialized numstat.
    #[test]
    fn select_skips_conflict_diffs_for_merges_but_keeps_single_parent_children() {
        if Command::new("jj").arg("--version").output().is_err() {
            return;
        }
        let f = JjWorkspace::init();
        f.write("a.txt", "base\n");
        f.jj(&["commit", "-m", "base"]);
        f.write("a.txt", "left\n");
        f.jj(&["commit", "-m", "left"]);
        f.jj(&["new", "subject(\"base\")"]);
        f.write("a.txt", "right\n");
        f.jj(&["commit", "-m", "right"]);
        f.jj(&[
            "new",
            "subject(\"left\")",
            "subject(\"right\")",
            "-m",
            "merge",
        ]);
        f.write("b.txt", "b\n");
        f.jj(&["new", "-m", "resolve"]);
        f.write("a.txt", "resolved\n");

        let super::Selected::Collected(merge) = select(&f.ws, Some("subject(\"merge\")")).unwrap()
        else {
            panic!("jj::select should return collected commits");
        };
        assert_eq!(merge.len(), 1);
        assert_eq!(
            merge[0].1, None,
            "non-boundary merge should not emit a diff"
        );

        let super::Selected::Collected(child) = select(&f.ws, Some("@")).unwrap() else {
            panic!("jj::select should return collected commits");
        };
        assert_eq!(child.len(), 1);
        assert!(
            child[0].1.is_some(),
            "single-parent child of conflicted merge must emit materialized diff"
        );
    }

    /// The output skips jj's virtual root commit and fails on the first line that does not parse,
    /// naming that line.
    #[test]
    fn jj_log_skips_the_root_and_rejects_bad_lines() {
        let id = "1".repeat(40);
        let root = "0".repeat(40);
        let parsed = parse_log(&format!("{id} 1 2 3\n{root}\n")).unwrap();
        let diff = DiffStat {
            insertions: 2,
            deletions: 3,
            files: 1,
        };
        let want = gix::ObjectId::from_hex(id.as_bytes()).unwrap();
        assert_eq!(parsed, [(want, Some(diff))]);

        let err = parse_log(&format!("{id}\nnot a commit\n")).unwrap_err();
        assert!(
            matches!(&err, Error::JjOutput { output, .. } if output == "not a commit"),
            "{err:?}"
        );
    }

    /// Every line `LOG_TEMPLATE` can print parses back to what it encodes: a bare commit ID, or
    /// an ID followed by files, insertions, and deletions.
    #[hegel::test]
    fn jj_log_lines_round_trip(tc: hegel::TestCase) {
        let id = gix::ObjectId::Sha1(tc.draw(generators::arrays(generators::integers::<u8>())));
        let diff = tc
            .draw(generators::optional(generators::arrays::<_, u64, 3>(
                generators::integers(),
            )))
            .map(|[files, insertions, deletions]| DiffStat {
                insertions,
                deletions,
                files,
            });
        let line = match diff {
            None => id.to_string(),
            Some(d) => format!("{id} {} {} {}", d.files, d.insertions, d.deletions),
        };
        assert_eq!(parse_log_line(&line), Some((id, diff)));
    }

    /// A line with a count field missing or extra is malformed, never a shifted or truncated
    /// numstat.
    #[hegel::test]
    fn jj_log_lines_reject_wrong_field_counts(tc: hegel::TestCase) {
        let id = gix::ObjectId::Sha1(tc.draw(generators::arrays(generators::integers::<u8>())));
        let counts = tc.draw(generators::vecs(generators::integers::<u64>()).max_size(8));
        tc.assume(!counts.is_empty() && counts.len() != 3);
        let line = std::iter::once(id.to_string())
            .chain(counts.iter().map(u64::to_string))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(parse_log_line(&line), None);
    }
}

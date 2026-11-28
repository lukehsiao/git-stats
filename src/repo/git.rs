//! The git adapter: gix discovers the repository and resolves a git revision range.

use std::path::Path;

use gix::revision::walk::{CommitTimeOrder, Sorting};

use super::Selected;
use crate::error::{Error, Result};
use crate::model::DateWindow;

/// Discover the git repository containing `path`, honoring `GIT_DIR` and related environment
/// variables first.
pub(super) fn open(path: &Path) -> Result<gix::ThreadSafeRepository> {
    gix::ThreadSafeRepository::discover_with_environment_overrides(path)
        .map_err(|e| Error::OpenRepository(Box::new(e)))
}

/// Select every commit in the git revision `range`, which defaults to `HEAD`. git knows no numstat
/// ahead of the diff.
///
/// When `prefilter_dates` is `Some`, traversal sorts by commit time so gix populates
/// `info.commit_time` from the commit-graph when available. The walk skips out-of-window commits
/// before object decoding, and still visits every ancestor under clock skew.
pub(super) fn select<'r>(
    repo: &'r gix::Repository,
    range: Option<&str>,
    prefilter_dates: Option<DateWindow>,
) -> Result<Selected<'r>> {
    let range = range.unwrap_or("HEAD");
    let (tips, hidden) = resolve_range(repo, range)?;
    // Load the commit-graph once and pass it into `rev_walk` so gix does not open it twice.
    // When a graph is active, `rev_walk` bypasses the object cache, so commit decoding runs in
    // parallel instead of streaming against a warm cache.
    let commit_graph = repo.commit_graph_if_enabled().ok().flatten();
    let parallel = commit_graph.is_some();
    let mut platform = repo
        .rev_walk(tips)
        .with_hidden(hidden)
        .with_commit_graph(commit_graph);
    if prefilter_dates.is_some() {
        // `ByCommitTime` traverses the whole range without stopping at an older parent, unlike
        // `ByCommitTimeCutoff`, so backdated commits cannot hide newer ancestors.
        platform = platform.sorting(Sorting::ByCommitTime(CommitTimeOrder::NewestFirst));
    }
    let walk = platform.all().map_err(|e| Error::WalkRange {
        range: range.to_string(),
        source: Box::new(e),
    })?;
    let range = range.to_string();
    let iter = walk.filter_map(move |info| match info {
        Ok(info) => {
            if let Some(dates) = prefilter_dates
                && info.commit_time.is_some_and(|t| !dates.contains(t))
            {
                return None;
            }
            Some(Ok((info.id, None)))
        }
        Err(e) => Some(Err(Error::WalkRange {
            range: range.clone(),
            source: Box::new(e),
        })),
    });
    Ok(Selected::GitWalk {
        iter: Box::new(iter),
        parallel,
    })
}

/// A diff resource cache with the `.gitattributes` of the checkout, read from the index as gix
/// reads them.
pub(super) fn diff_cache(repo: &gix::Repository) -> Result<gix::diff::blob::Platform> {
    repo.diff_resource_cache_for_tree_diff()
        .map_err(|e| Error::DiffSetup(Box::new(e)))
}

/// Tips to walk from, and commits to hide, for a revision range.
type RangeEnds = (Vec<gix::ObjectId>, Vec<gix::ObjectId>);

/// Resolve a revision range into walk tips and hidden commits. Each endpoint is fully git-spelled
/// (refs, short hashes, `@{n}`, ...); only the `..`/`...` operators are interpreted here. Exotic
/// gitrevisions(7) forms are unsupported.
fn resolve_range(repo: &gix::Repository, range: &str) -> Result<RangeEnds> {
    if let Some((a, b)) = range.split_once("...") {
        let a = single(repo, default_head(a))?;
        let b = single(repo, default_head(b))?;
        let hidden = merge_bases(repo, a, b, range)?;
        return Ok((vec![a, b], hidden));
    }
    if let Some((a, b)) = range.split_once("..") {
        let excluded = single(repo, default_head(a))?;
        let included = single(repo, default_head(b))?;
        return Ok((vec![included], vec![excluded]));
    }
    Ok((vec![single(repo, range)?], Vec::new()))
}

fn default_head(rev: &str) -> &str {
    if rev.is_empty() { "HEAD" } else { rev }
}

fn single(repo: &gix::Repository, rev: &str) -> Result<gix::ObjectId> {
    let err = |source: Box<dyn std::error::Error + Send + Sync>| {
        let e = Error::ResolveRevision {
            revision: rev.to_string(),
            source,
        };
        // A shallow clone lacks the history past its boundary, the likely cause here.
        if repo.is_shallow().unwrap_or(false) {
            Error::ShallowClone(Box::new(e))
        } else {
            e
        }
    };
    // git peels tags recursively at rev-list endpoints, so an annotated tag must resolve to its
    // target commit here. Without peeling, a tag OID on the hidden side matches nothing during the
    // walk and the range silently degrades to whole-repo history.
    Ok(repo
        .rev_parse_single(rev)
        .map_err(|e| err(Box::new(e)))?
        .object()
        .map_err(|e| err(Box::new(e)))?
        .peel_to_commit()
        .map_err(|e| err(Box::new(e)))?
        .id)
}

/// Every merge base of `a` and `b`, hidden from the walk to form the symmetric difference.
/// Criss-cross histories have several, and git hides them all; hiding only the "best" one leaks the
/// other bases' ancestries into the walk. Disjoint histories have none; then nothing is hidden and
/// the symmetric difference is simply everything reachable from either tip.
fn merge_bases(
    repo: &gix::Repository,
    a: gix::ObjectId,
    b: gix::ObjectId,
    range: &str,
) -> Result<Vec<gix::ObjectId>> {
    let bases = repo
        .merge_bases_many(a, &[b])
        .map_err(|e| Error::WalkRange {
            range: range.to_string(),
            source: Box::new(e),
        })?;
    Ok(bases.into_iter().map(gix::Id::detach).collect())
}

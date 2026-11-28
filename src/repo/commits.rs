//! Commit reading: decodes selected commits, resolves `.mailmap` identities, folds Reviewer
//! trailers and known numstats, interns Contributor keys, and builds the tree-diff plan.

use std::borrow::Cow;
use std::collections::HashMap;

use gix::bstr::{BStr, ByteSlice as _};
use gix::objs::FindExt as _;

use super::{
    ContributorSlot, DiffJob, DiffPlan, Query, WORKER_PACK_CACHE_BYTES, configure_worker_caches,
    diff, run_chunked_parallel,
};
use crate::error::{Error, Result, Source};
use crate::model::{Contributor, Counts, DiffStat, ReviewsAccumulator};

/// Result of commit decoding, ready for parallel tree-diff folding.
pub(super) struct DecodedCommits {
    pub(super) diff_plan: DiffPlan,
    pub(super) reviews: Option<ReviewsAccumulator>,
    pub(super) reached_shallow_boundary: bool,
}

/// Thread-local intern slot index before parallel results merge into global [`ContributorSlot`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalSlot(u32);

/// Dense slot index used by [`ContributorInterner`] so global and thread-local index spaces stay
/// distinct in the type system.
trait SlotIndex: Copy {
    fn from_usize(index: usize) -> Self;
    fn as_usize(self) -> usize;
}

impl SlotIndex for ContributorSlot {
    fn from_usize(index: usize) -> Self {
        Self::from_usize(index)
    }

    fn as_usize(self) -> usize {
        Self::as_usize(self)
    }
}

impl SlotIndex for LocalSlot {
    fn from_usize(index: usize) -> Self {
        Self(u32::try_from(index).expect("distinct contributor count fits in u32"))
    }

    fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// A kept commit whose base parent tree ID still needs lookup against `tree_ids`.
#[derive(Clone, Copy)]
struct PendingDiff<S> {
    contributor: S,
    id: gix::ObjectId,
    tree: gix::ObjectId,
    base: Option<gix::ObjectId>,
}

/// Interns Contributor keys to dense slot indices and folds commits whose numstat is already known
/// during decoding (merges and jj conflict diffs).
struct ContributorInterner<S> {
    index: HashMap<String, S>,
    keys: Vec<String>,
    known: Vec<Counts>,
}

impl<S> Default for ContributorInterner<S> {
    fn default() -> Self {
        Self {
            index: HashMap::new(),
            keys: Vec::new(),
            known: Vec::new(),
        }
    }
}

impl<S: SlotIndex> ContributorInterner<S> {
    fn intern(&mut self, key: &str) -> S {
        if let Some(&slot) = self.index.get(key) {
            return slot;
        }
        let slot = S::from_usize(self.keys.len());
        let owned = key.to_owned();
        self.keys.push(owned.clone());
        self.known.push(Counts::default());
        self.index.insert(owned, slot);
        slot
    }

    fn add_known(&mut self, contributor: S, diff: DiffStat) {
        self.known[contributor.as_usize()].add_commit(diff);
    }

    fn add_counts(&mut self, contributor: S, counts: Counts) {
        self.known[contributor.as_usize()].add_counts(counts);
    }
}

/// Reusable per-worker decode buffers and accumulators.
struct DecodeState<S> {
    buf: Vec<u8>,
    key_scratch: String,
    seen_reviewers: Vec<String>,
    contributors: ContributorInterner<S>,
    reviews: Option<ReviewsAccumulator>,
    reached_shallow_boundary: bool,
}

impl<S> DecodeState<S> {
    fn new(reviews: bool) -> Self {
        Self {
            buf: Vec::new(),
            key_scratch: String::new(),
            seen_reviewers: Vec::new(),
            contributors: ContributorInterner::default(),
            reviews: reviews.then(ReviewsAccumulator::new),
            reached_shallow_boundary: false,
        }
    }
}

/// Shared read-only query inputs passed to each commit decode step.
struct DecodeContext<'a> {
    mailmap: &'a gix::mailmap::Snapshot,
    shallow: Option<&'a gix::shallow::Commits>,
    query: &'a Query<'a>,
}

/// Repository handle used only when a kept commit's parent lies outside `tree_ids`.
enum FallbackRepo<'r> {
    Borrowed(&'r gix::Repository),
    Lazy(&'r gix::ThreadSafeRepository, Option<Box<gix::Repository>>),
}

impl FallbackRepo<'_> {
    fn get(&mut self) -> &gix::Repository {
        match self {
            Self::Borrowed(repo) => repo,
            Self::Lazy(shared, local) => {
                local.get_or_insert_with(|| Box::new(shared.to_thread_local()))
            }
        }
    }
}

/// Decode commits sequentially against the walk thread's warm object cache.
pub(super) fn read_sequential<'r>(
    repo: &'r gix::Repository,
    commits: Box<dyn Iterator<Item = Result<(gix::ObjectId, Option<DiffStat>)>> + 'r>,
    mailmap: &gix::mailmap::Snapshot,
    shallow: Option<&gix::shallow::Commits>,
    query: &Query<'_>,
) -> Result<DecodedCommits> {
    let ctx = DecodeContext {
        mailmap,
        shallow,
        query,
    };
    let mut state: DecodeState<ContributorSlot> = DecodeState::new(query.reviews);
    let mut tree_ids = HashMap::new();
    let mut pending = Vec::new();
    for item in commits {
        let (id, known) = item?;
        let tree =
            decode_one(repo, &ctx, id, known, &mut state, &mut pending).map_err(|source| {
                Error::ReadCommit {
                    id: id.to_string(),
                    source,
                }
            })?;
        tree_ids.insert(id, tree);
    }
    let jobs = resolve_base_trees(pending, &mut tree_ids, &mut FallbackRepo::Borrowed(repo))?;
    Ok(DecodedCommits {
        diff_plan: DiffPlan::new(state.contributors.keys, state.contributors.known, jobs),
        reviews: state.reviews,
        reached_shallow_boundary: state.reached_shallow_boundary,
    })
}

/// Per-thread state and output for parallel commit decoding.
struct ParallelWorker {
    repo: gix::Repository,
    state: DecodeState<LocalSlot>,
    tree_ids: Vec<(gix::ObjectId, gix::ObjectId)>,
    pending_chunks: Vec<(usize, Vec<PendingDiff<LocalSlot>>)>,
}

/// Decode `items` in parallel across the rayon pool when `jj` or a commit-graph supplied commit
/// IDs without warming the walk thread's object cache.
pub(super) fn read_parallel(
    repo: &gix::ThreadSafeRepository,
    items: &[(gix::ObjectId, Option<DiffStat>)],
    mailmap: &gix::mailmap::Snapshot,
    shallow: Option<&gix::shallow::Commits>,
    query: &Query<'_>,
) -> Result<DecodedCommits> {
    // 256 commits per chunk keeps packfile pages warm per thread while keeping small histories
    // balanced across cores.
    const MAX_CHUNK: usize = 256;

    if items.is_empty() {
        return Ok(DecodedCommits {
            diff_plan: DiffPlan::empty(),
            reviews: query.reviews.then(ReviewsAccumulator::new),
            reached_shallow_boundary: false,
        });
    }

    let ctx = DecodeContext {
        mailmap,
        shallow,
        query,
    };
    let workers = run_chunked_parallel(
        items,
        MAX_CHUNK,
        || {
            let mut local = repo.to_thread_local();
            // Each commit is decoded once here, so skip the object cache and cap the pack delta
            // cache.
            configure_worker_caches(&mut local, None, Some(WORKER_PACK_CACHE_BYTES));
            ParallelWorker {
                repo: local,
                state: DecodeState::new(query.reviews),
                tree_ids: Vec::new(),
                pending_chunks: Vec::new(),
            }
        },
        |worker, start, chunk, cancel| {
            let mut chunk_pending = Vec::new();
            for &(id, known) in chunk {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                let tree = decode_one(
                    &worker.repo,
                    &ctx,
                    id,
                    known,
                    &mut worker.state,
                    &mut chunk_pending,
                )
                .map_err(|source| Error::ReadCommit {
                    id: id.to_string(),
                    source,
                })?;
                worker.tree_ids.push((id, tree));
            }
            if !chunk_pending.is_empty() {
                worker.pending_chunks.push((start, chunk_pending));
            }
            Ok(())
        },
    )?;

    merge_parallel_results(repo, workers, items.len(), query.reviews)
}

/// Merge per-thread commit decode results into one walk-ordered diff plan and global Contributor
/// lookup.
fn merge_parallel_results(
    repo: &gix::ThreadSafeRepository,
    workers: Vec<ParallelWorker>,
    item_count: usize,
    want_reviews: bool,
) -> Result<DecodedCommits> {
    let mut global_contributors: ContributorInterner<ContributorSlot> =
        ContributorInterner::default();
    let mut reviews = want_reviews.then(ReviewsAccumulator::new);
    let mut reached_shallow_boundary = false;
    let mut tree_ids = HashMap::with_capacity(item_count);
    let mut ordered_chunks: Vec<(usize, Vec<PendingDiff<ContributorSlot>>)> = Vec::new();

    for worker in workers {
        reached_shallow_boundary |= worker.state.reached_shallow_boundary;
        if let (Some(total), Some(part)) = (&mut reviews, worker.state.reviews) {
            total.merge(part);
        }
        for (id, tree) in worker.tree_ids {
            tree_ids.insert(id, tree);
        }
        let remap: Vec<ContributorSlot> = worker
            .state
            .contributors
            .keys
            .iter()
            .zip(worker.state.contributors.known)
            .map(|(key, counts)| {
                let slot = global_contributors.intern(key);
                global_contributors.add_counts(slot, counts);
                slot
            })
            .collect();
        for (start, chunk) in worker.pending_chunks {
            let remapped = chunk
                .into_iter()
                .map(|item| PendingDiff {
                    contributor: remap[item.contributor.as_usize()],
                    id: item.id,
                    tree: item.tree,
                    base: item.base,
                })
                .collect();
            ordered_chunks.push((start, remapped));
        }
    }

    // Preserve walk order across chunks so parallel diff workers keep adjacent parent and child
    // trees hot in their object caches.
    ordered_chunks.sort_unstable_by_key(|(start, _)| *start);
    let total_pending: usize = ordered_chunks.iter().map(|(_, c)| c.len()).sum();
    let mut pending = Vec::with_capacity(total_pending);
    for (_, chunk) in ordered_chunks {
        pending.extend(chunk);
    }

    let jobs = resolve_base_trees(pending, &mut tree_ids, &mut FallbackRepo::Lazy(repo, None))?;
    Ok(DecodedCommits {
        diff_plan: DiffPlan::new(global_contributors.keys, global_contributors.known, jobs),
        reviews,
        reached_shallow_boundary,
    })
}

/// Decode commit `id`, update shallow and Reviewer state, evaluate date before `.mailmap`
/// resolution and Author matching, and either fold a known numstat or append a `PendingDiff`.
fn decode_one<S: SlotIndex>(
    repo: &gix::Repository,
    ctx: &DecodeContext<'_>,
    id: gix::ObjectId,
    known: Option<DiffStat>,
    state: &mut DecodeState<S>,
    pending: &mut Vec<PendingDiff<S>>,
) -> std::result::Result<gix::ObjectId, Source> {
    // Decode the header once into a reusable buffer; individual accessors on `gix::Commit` would
    // each rescan the raw bytes.
    let commit = repo.objects.find_commit(&id, &mut state.buf)?;
    let tree = commit.tree();
    let is_boundary = ctx.shallow.is_some_and(|s| s.binary_search(&id).is_ok());
    state.reached_shallow_boundary |= is_boundary;

    if let Some(reviews) = &mut state.reviews {
        record_reviewers(
            &commit,
            ctx.mailmap,
            ctx.query.email,
            reviews,
            &mut state.seen_reviewers,
            &mut state.key_scratch,
        );
    }

    // Check the committer date before `.mailmap` resolution and Author matching.
    if !ctx.query.dates.is_unbounded() {
        let time_seconds = commit.committer()?.seconds();
        if !ctx.query.dates.contains(time_seconds) {
            return Ok(tree);
        }
    }

    let (name, email) = resolve_signature(ctx.mailmap, commit.author()?);
    if let Some(matches_author) = ctx.query.author
        && !matches_author(name.as_ref(), email.as_ref())
    {
        return Ok(tree);
    }

    let key = Contributor::key_str(
        name.as_ref(),
        email.as_ref(),
        ctx.query.email,
        &mut state.key_scratch,
    );
    let contributor = state.contributors.intern(key);

    // A merge adds nothing, as `git log --numstat` reports it. At the shallow boundary, git grafts
    // a merge as parentless, and jj gives it its virtual root commit as its only parent. So
    // neither sees a merge there, and it diffs its whole tree like any other boundary commit. A
    // numstat from jj wins over that rule: jj diffs against the root, which is the same whole-tree
    // diff, and only jj sees past a conflict's `.jjconflict-*` trees.
    let is_merge = commit.parents.len() > 1;
    if is_merge && !is_boundary {
        state
            .contributors
            .add_known(contributor, DiffStat::default());
    } else if let Some(diff) = known {
        state.contributors.add_known(contributor, diff);
    } else {
        let base = if is_boundary {
            None
        } else {
            commit.parents().next()
        };
        pending.push(PendingDiff {
            contributor,
            id,
            tree,
            base,
        });
    }
    Ok(tree)
}

/// Resolve each planned `base` commit ID to its tree ID using `tree_ids` from commit decoding,
/// opening `fallback_repo` only when a parent lies outside the decoded commit set.
fn resolve_base_trees(
    pending: Vec<PendingDiff<ContributorSlot>>,
    tree_ids: &mut HashMap<gix::ObjectId, gix::ObjectId>,
    fallback_repo: &mut FallbackRepo<'_>,
) -> Result<Vec<DiffJob>> {
    let mut commit_buf = Vec::new();
    let mut resolved = Vec::with_capacity(pending.len());
    for item in pending {
        let base_tree = match item.base {
            None => None,
            Some(parent) => Some(if let Some(&parent_tree) = tree_ids.get(&parent) {
                parent_tree
            } else {
                let repo = fallback_repo.get();
                let parent_tree = repo
                    .objects
                    .find_commit(&parent, &mut commit_buf)
                    .map(|commit| commit.tree())
                    .map_err(|source| {
                        diff::in_partial_clone(
                            repo,
                            Error::ReadCommit {
                                id: item.id.to_string(),
                                source: source.into(),
                            },
                        )
                    })?;
                tree_ids.insert(parent, parent_tree);
                parent_tree
            }),
        };
        resolved.push(DiffJob {
            contributor: item.contributor,
            id: item.id,
            tree: item.tree,
            base_tree,
        });
    }
    Ok(resolved)
}

/// Resolve `sig` through `mailmap` without allocating on unmapped valid UTF-8 signatures or
/// parsing the unused signature timestamp.
fn resolve_signature<'a>(
    mailmap: &'a gix::mailmap::Snapshot,
    sig: gix::actor::SignatureRef<'a>,
) -> (Cow<'a, str>, Cow<'a, str>) {
    let (name, email) = match mailmap.try_resolve_ref(sig) {
        Some(resolved) => (
            resolved.name.unwrap_or(sig.name),
            resolved.email.unwrap_or(sig.email),
        ),
        None => (sig.name, sig.email),
    };
    (name.to_str_lossy(), email.to_str_lossy())
}

/// Trailer tokens that name a Reviewer, compared without regard to ASCII case as git compares them.
const REVIEW_TOKENS: [&str; 3] = ["Acked-by", "Tested-by", "Reviewed-by"];

/// Parse and fold the Reviewers that a commit's trailers name directly into `acc`. Other trailers,
/// such as `Signed-off-by`, are skipped before any parsing or mailmap lookup.
fn record_reviewers(
    commit: &gix::objs::CommitRef<'_>,
    mailmap: &gix::mailmap::Snapshot,
    include_email: bool,
    acc: &mut ReviewsAccumulator,
    seen: &mut Vec<String>,
    scratch: &mut String,
) {
    let Some(body) = commit.message().body() else {
        return;
    };
    let reviewers = body
        .trailers()
        .filter(|t| {
            REVIEW_TOKENS
                .iter()
                .any(|k| t.token.eq_ignore_ascii_case(k.as_bytes()))
        })
        .map(|t| resolve_trailer(&t.value, mailmap));
    acc.record_commit_with_scratch(reviewers, include_email, seen, scratch);
}

/// Resolve the Contributor a trailer value names through `.mailmap` using `try_resolve_ref`, as
/// `git shortlog --group=trailer` does. A value that is not `Name <email>` is taken literally as
/// the name, with no email and no mailmap lookup, as git takes it.
fn resolve_trailer<'a>(
    value: &Cow<'a, BStr>,
    mailmap: &'a gix::mailmap::Snapshot,
) -> (Cow<'a, str>, Cow<'a, str>) {
    if let Cow::Borrowed(raw) = *value
        && let Ok(text) = raw.to_str()
    {
        return resolve_trailer_str(text, mailmap);
    }
    let owned = value.to_str_lossy();
    let (name, email) = resolve_trailer_str(&owned, mailmap);
    (
        Cow::Owned(name.into_owned()),
        Cow::Owned(email.into_owned()),
    )
}

fn resolve_trailer_str<'a>(
    value: &'a str,
    mailmap: &'a gix::mailmap::Snapshot,
) -> (Cow<'a, str>, Cow<'a, str>) {
    let Some((name, email)) = split_ident(value) else {
        return (Cow::Borrowed(value), Cow::Borrowed(""));
    };
    // The mailmap matches on name and email only, so the signature needs no time.
    resolve_signature(
        mailmap,
        gix::actor::SignatureRef {
            name: name.into(),
            email: email.into(),
            time: "",
        },
    )
}

/// Split `Name <email>` as git's `split_ident_line` does. The name is everything before the first
/// `<`, without trailing whitespace. The email is everything between that `<` and the first `>`
/// after it, untrimmed. Anything after that `>` is ignored. Returns `None` without a `<`, or
/// without a `>` after it.
fn split_ident(value: &str) -> Option<(&str, &str)> {
    // git's `isspace` is locale-independent and covers only these four characters, so a trailing
    // no-break space or vertical tab stays part of the name.
    const GIT_SPACE: [char; 4] = [' ', '\t', '\n', '\r'];
    let (name, rest) = value.split_once('<')?;
    let (email, _) = rest.split_once('>')?;
    Some((name.trim_end_matches(GIT_SPACE), email))
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use gix::bstr::BStr;
    use hegel::generators;

    use super::{record_reviewers, resolve_trailer, split_ident};
    use crate::model::ReviewsAccumulator;

    /// Each case is how git's `split_ident_line` splits the value, so the Reviewer row matches `git
    /// shortlog --group=trailer`.
    #[test]
    fn split_ident_follows_git() {
        let cases = [
            ("Ada Lovelace <ada@x>", Some(("Ada Lovelace", "ada@x"))),
            ("<ada@x>", Some(("", "ada@x"))),
            ("Ada  \t<ada@x>", Some(("Ada", "ada@x"))),
            ("Ada<ada@x>", Some(("Ada", "ada@x"))),
            ("Ada < ada@x >", Some(("Ada", " ada@x "))),
            ("Ada <ada@x> # see <foo>", Some(("Ada", "ada@x"))),
            ("Ada <>", Some(("Ada", ""))),
            ("Ada\r\n <ada@x>", Some(("Ada", "ada@x"))),
            ("Ada\u{a0} <ada@x>", Some(("Ada\u{a0}", "ada@x"))),
            ("Ada\u{b} <ada@x>", Some(("Ada\u{b}", "ada@x"))),
            ("Ada", None),
            ("Ada <ada@x", None),
            ("Ada ada@x>", None),
        ];
        for (value, want) in cases {
            assert_eq!(split_ident(value), want, "value: {value:?}");
        }
    }

    /// Any `Name <email>` splits back into its parts, whatever follows the `>`.
    #[hegel::test]
    fn split_ident_recovers_name_and_email(tc: hegel::TestCase) {
        let name = tc.draw(generators::from_regex(r"([^<\s]([^<]*[^<\s])?)?"));
        let email = tc.draw(generators::from_regex(r"[^>]*"));
        let gap = tc.draw(generators::from_regex(r"[ \t]*"));
        let tail = tc.draw(generators::text());
        let value = format!("{name}{gap}<{email}>{tail}");
        assert_eq!(split_ident(&value), Some((name.as_str(), email.as_str())));
    }

    #[test]
    fn trailer_contributors_resolve_through_the_mailmap() {
        let mailmap = gix::mailmap::Snapshot::from_bytes(b"New Name <new@x> <old@x>\n");
        let resolve = |value: &str| {
            let raw = Cow::Borrowed(BStr::new(value));
            let (name, email) = resolve_trailer(&raw, &mailmap);
            (name.into_owned(), email.into_owned())
        };
        assert_eq!(
            resolve("Old Name <old@x>"),
            ("New Name".to_string(), "new@x".to_string())
        );
        assert_eq!(
            resolve("Other <other@x>"),
            ("Other".to_string(), "other@x".to_string())
        );
        // git takes a value that is not an identity literally, without a mailmap lookup.
        assert_eq!(resolve("old@x"), ("old@x".to_string(), String::new()));
    }

    /// Only review trailers credit Reviewers, whatever their case, and duplicate trailers in one
    /// commit credit a Reviewer only once.
    #[test]
    fn record_reviewers_keeps_only_review_trailers_and_deduplicates() {
        let raw = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
            author A <a@x> 1600000000 +0000\n\
            committer A <a@x> 1600000000 +0000\n\
            \n\
            subject\n\
            \n\
            body\n\
            \n\
            Signed-off-by: A <a@x>\n\
            reviewed-BY: Rev <rev@x>\n\
            Tested-by: Rev <rev@x>\n\
            Acked-by: Ack <ack@x>\n";
        let commit = gix::objs::CommitRef::from_bytes(raw, gix::hash::Kind::Sha1).unwrap();
        let mailmap = gix::mailmap::Snapshot::default();
        let mut acc = ReviewsAccumulator::new();
        let mut seen = Vec::new();
        let mut scratch = String::new();
        record_reviewers(&commit, &mailmap, true, &mut acc, &mut seen, &mut scratch);
        assert_eq!(acc.len(), 2);
        assert_eq!(acc.get("Rev <rev@x>"), Some(1));
        assert_eq!(acc.get("Ack <ack@x>"), Some(1));
    }
}

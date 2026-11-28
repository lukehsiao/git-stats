//! Infrastructure: the only module that reads repositories, through gix's object store, the `jj`
//! CLI, and the filesystem.
//!
//! Two adapters select the commits of a Revision range: `git` resolves a git revision range, and
//! `jj` evaluates a revset with the `jj` CLI. Each also opens the repository and supplies the
//! attributes for diffs. Either way, `commits` reads the selected commits from the git object store
//! and `diff` computes their numstats.

mod commits;
mod diff;
mod git;
mod jj;

use std::collections::HashMap;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use clap::ValueEnum;

use crate::error::{Error, Result};
use crate::model::{Counts, DateWindow, DiffStat, ReviewsAccumulator, StatsAccumulator};

/// Object cache size for the single walk thread, dropped before parallel workers start. 8 MiB
/// keeps commits decoded by `rev_walk` warm for sequential commit reading.
const WALK_OBJECT_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Per-worker object cache size for diff threads. 256 KiB holds adjacent commits' shared trees.
const WORKER_OBJECT_CACHE_BYTES: usize = 256 * 1024;

/// Per-worker pack delta-base cache size for parallel workers. 3 MiB keeps long pack delta chains
/// fast on full histories while keeping total cache memory low across all active threads.
const WORKER_PACK_CACHE_BYTES: usize = 3 * 1024 * 1024;

/// Target number of chunks per rayon thread. Four chunks per thread balances uneven commit costs
/// across cores without adding excess atomic-cursor contention.
const CHUNKS_PER_THREAD: usize = 4;

/// Two-generation byte-capped cache using exact-sized `Box<[u8]>` payloads.
///
/// gix's `MemoryCappedHashmap` weighs entries by `Vec::len()` and pushes evicted or rejected
/// oversized `Vec`s onto an unbounded free list, so small cached objects inherit multi-megabyte
/// capacities across long-lived workers. Storing `Box<[u8]>` and rotating generations when the
/// active half fills enforces a hard memory cap of at most `cap_bytes` per worker.
struct BoundedByteCache<K, V> {
    current: HashMap<K, (Box<[u8]>, V)>,
    previous: HashMap<K, (Box<[u8]>, V)>,
    current_bytes: usize,
    half_cap: usize,
}

impl<K: Eq + Hash, V: Copy> BoundedByteCache<K, V> {
    /// 64 bytes accounts for the hash table slot and boxed slice header, so many tiny objects
    /// cannot exceed the byte cap through map metadata alone.
    const ENTRY_OVERHEAD: usize = 64;

    fn new(cap_bytes: usize) -> Self {
        Self {
            current: HashMap::new(),
            previous: HashMap::new(),
            current_bytes: 0,
            half_cap: (cap_bytes / 2).max(1),
        }
    }

    fn put(&mut self, key: K, data: &[u8], meta: V) {
        let entry_bytes = data.len().saturating_add(Self::ENTRY_OVERHEAD);
        if entry_bytes > self.half_cap {
            return;
        }
        if self.current_bytes.saturating_add(entry_bytes) > self.half_cap {
            self.previous = std::mem::take(&mut self.current);
            self.current_bytes = 0;
        }
        match self.current.insert(key, (Box::from(data), meta)) {
            None => self.current_bytes = self.current_bytes.saturating_add(entry_bytes),
            Some((old_data, _)) => {
                self.current_bytes = self
                    .current_bytes
                    .saturating_sub(old_data.len())
                    .saturating_add(data.len());
            }
        }
    }

    fn get(&self, key: &K, out: &mut Vec<u8>) -> Option<V> {
        let (data, meta) = self.current.get(key).or_else(|| self.previous.get(key))?;
        out.clear();
        out.extend_from_slice(data);
        Some(*meta)
    }

    #[cfg(test)]
    fn tracked_bytes(&self) -> usize {
        let map_bytes = |map: &HashMap<K, (Box<[u8]>, V)>| -> usize {
            map.values()
                .map(|(data, _)| data.len().saturating_add(Self::ENTRY_OVERHEAD))
                .sum()
        };
        map_bytes(&self.current).saturating_add(map_bytes(&self.previous))
    }
}

/// Strictly bounded pack delta-base cache for parallel worker repositories.
struct BoundedPackCache(BoundedByteCache<(u32, u64), (gix::object::Kind, usize)>);

impl BoundedPackCache {
    fn new(cap_bytes: usize) -> Self {
        Self(BoundedByteCache::new(cap_bytes))
    }
}

impl gix::odb::pack::cache::DecodeEntry for BoundedPackCache {
    fn put(
        &mut self,
        pack_id: u32,
        offset: u64,
        data: &[u8],
        kind: gix::object::Kind,
        compressed_size: usize,
    ) {
        self.0.put((pack_id, offset), data, (kind, compressed_size));
    }

    fn get(
        &mut self,
        pack_id: u32,
        offset: u64,
        out: &mut Vec<u8>,
    ) -> Option<(gix::object::Kind, usize)> {
        self.0.get(&(pack_id, offset), out)
    }
}

/// Strictly bounded object cache for parallel worker repositories.
struct BoundedObjectCache(BoundedByteCache<gix::ObjectId, gix::object::Kind>);

impl BoundedObjectCache {
    fn new(cap_bytes: usize) -> Self {
        Self(BoundedByteCache::new(cap_bytes))
    }
}

impl gix::odb::pack::cache::Object for BoundedObjectCache {
    fn put(&mut self, id: gix::ObjectId, kind: gix::object::Kind, data: &[u8]) {
        self.0.put(id, data, kind);
    }

    fn get(&mut self, id: &gix::ObjectId, out: &mut Vec<u8>) -> Option<gix::object::Kind> {
        self.0.get(id, out)
    }
}

/// Configure bounded object and pack caches on a long-lived worker repository. Explicit git
/// configuration (`core.deltaBaseCacheLimit`, `gitoxide.core.defaultPackCacheMemoryLimit`, or
/// `gitoxide.objects.cacheLimit`) takes precedence.
fn configure_worker_caches(
    repo: &mut gix::Repository,
    object_cache_bytes: Option<usize>,
    pack_cache_bytes: Option<usize>,
) {
    let (object_cache_configured, pack_cache_configured) = {
        let config = repo.config_snapshot();
        (
            config.integer("gitoxide.objects.cacheLimit").is_some(),
            config.integer("core.deltaBaseCacheLimit").is_some()
                || config
                    .integer("gitoxide.core.defaultPackCacheMemoryLimit")
                    .is_some(),
        )
    };
    if let Some(bytes) = object_cache_bytes.filter(|&bytes| bytes > 0)
        && !repo.objects.has_object_cache()
        && !object_cache_configured
    {
        repo.objects
            .set_object_cache(move || Box::new(BoundedObjectCache::new(bytes)));
    }
    if let Some(bytes) = pack_cache_bytes.filter(|&bytes| bytes > 0)
        && !pack_cache_configured
    {
        repo.objects
            .set_pack_cache(move || Box::new(BoundedPackCache::new(bytes)));
    }
}

/// Cooperative cancellation flag shared across parallel workers so sibling threads stop early
/// after any worker fails.
struct CancelFlag(AtomicBool);

impl CancelFlag {
    fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Process `items` in contiguous chunks across the current rayon thread pool.
///
/// Each active thread creates its local state lazily via `init` only when it claims its first
/// chunk. Chunks hold at most `max_chunk` items so adjacent commits stay warm in per-thread
/// caches. Returns the local states of threads that claimed work, or the first worker error.
fn run_chunked_parallel<T, S>(
    items: &[T],
    max_chunk: usize,
    init: impl Fn() -> S + Sync,
    run_chunk: impl Fn(&mut S, usize, &[T], &CancelFlag) -> Result<()> + Sync,
) -> Result<Vec<S>>
where
    T: Sync,
    S: Send,
{
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let threads = rayon::current_num_threads().max(1);
    let chunk_size =
        (items.len() / threads.saturating_mul(CHUNKS_PER_THREAD)).clamp(1, max_chunk.max(1));

    let next = AtomicUsize::new(0);
    let cancel = CancelFlag::new();
    let per_thread: Vec<Result<Option<S>>> = rayon::broadcast(|_| {
        let mut state: Option<S> = None;
        while !cancel.is_cancelled() {
            if next.load(Ordering::Relaxed) >= items.len() {
                break;
            }
            let start = next.fetch_add(chunk_size, Ordering::Relaxed);
            if start >= items.len() {
                break;
            }
            let end = (start + chunk_size).min(items.len());
            let state = state.get_or_insert_with(&init);
            if let Err(err) = run_chunk(state, start, &items[start..end], &cancel) {
                cancel.cancel();
                return Err(err);
            }
        }
        Ok(state)
    });

    let mut results = Vec::with_capacity(per_thread.len());
    for thread_result in per_thread {
        if let Some(state) = thread_result? {
            results.push(state);
        }
    }
    Ok(results)
}

/// Which version control system reads the repository and interprets the revision range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Vcs {
    /// Use jj in a jj workspace (colocated or not), git otherwise
    Auto,
    /// Read the git repository and take a git revision range
    Git,
    /// Read the jj workspace and take a jj revset
    Jj,
}

/// Predicate matching a mailmap-resolved Author's `(name, email)`.
pub type AuthorMatcher<'a> = &'a (dyn Fn(&str, &str) -> bool + Sync);

/// What [`Repo::read`] queries and how it groups Contributors.
#[derive(Default)]
pub struct Query<'a> {
    /// A git revision range or jj revset. `None` means `HEAD` for git and `::@` for jj.
    pub range: Option<&'a str>,
    /// Inclusive committer-timestamp window for Author stats.
    pub dates: DateWindow,
    /// Optional predicate matching a mailmap-resolved Author `(name, email)`. `None` accepts
    /// every Author.
    pub author: Option<AuthorMatcher<'a>>,
    /// Whether Contributor keys include `<email>`.
    pub email: bool,
    /// Whether to parse and fold Reviewer trailers across every commit in the range.
    pub reviews: bool,
}

/// What [`Repo::read`] folds from a Revision range.
#[derive(Debug, PartialEq, Eq)]
pub struct Commits {
    /// Folded per-Author commit and line counts for commits accepted by the query.
    pub stats: StatsAccumulator,
    /// Folded per-Reviewer commit counts across every commit in the range, accepted or not.
    /// `None` unless `Query::reviews` was set.
    pub reviews: Option<ReviewsAccumulator>,
    /// Whether any commit in the range, accepted or not, is at the shallow boundary, so that older
    /// history the range would cover is missing.
    pub reached_shallow_boundary: bool,
}

/// Global slot index into a [`DiffPlan`]'s Contributor lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ContributorSlot(u32);

impl ContributorSlot {
    fn from_usize(index: usize) -> Self {
        Self(u32::try_from(index).expect("distinct contributor count fits in u32"))
    }

    fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// One resolved tree-diff work item handed from commit decoding to parallel diff folding.
#[derive(Clone, Copy)]
struct DiffJob {
    /// Global slot into the owning [`DiffPlan`]'s Contributor lookup.
    contributor: ContributorSlot,
    /// Kept only so errors name the offending commit.
    id: gix::ObjectId,
    tree: gix::ObjectId,
    /// `None` diffs against the empty tree (root commits and shallow boundary commits).
    base_tree: Option<gix::ObjectId>,
}

/// Planned tree-diff jobs paired with the Contributor keys and pre-folded counts they index into.
///
/// `contributor_keys` and `known_counts` always have equal length, and every [`DiffJob::contributor`]
/// lies within `0..slot_count()`.
struct DiffPlan {
    contributor_keys: Vec<String>,
    known_counts: Vec<Counts>,
    jobs: Vec<DiffJob>,
}

impl DiffPlan {
    fn empty() -> Self {
        Self {
            contributor_keys: Vec::new(),
            known_counts: Vec::new(),
            jobs: Vec::new(),
        }
    }

    fn new(contributor_keys: Vec<String>, known_counts: Vec<Counts>, jobs: Vec<DiffJob>) -> Self {
        assert_eq!(
            contributor_keys.len(),
            known_counts.len(),
            "contributor keys and known counts must have matching lengths"
        );
        debug_assert!(
            jobs.iter()
                .all(|job| job.contributor.as_usize() < contributor_keys.len()),
            "every diff job must reference a valid contributor slot"
        );
        Self {
            contributor_keys,
            known_counts,
            jobs,
        }
    }

    fn slot_count(&self) -> usize {
        self.contributor_keys.len()
    }

    fn jobs(&self) -> &[DiffJob] {
        &self.jobs
    }

    fn add_diffed(&mut self, diffed: Vec<Counts>) {
        assert_eq!(
            self.known_counts.len(),
            diffed.len(),
            "diffed counts must match plan slot count"
        );
        for (total, added) in self.known_counts.iter_mut().zip(diffed) {
            total.add_counts(added);
        }
    }

    fn into_stats(self) -> StatsAccumulator {
        let mut stats = StatsAccumulator::new();
        for (key, counts) in self.contributor_keys.into_iter().zip(self.known_counts) {
            stats.add_key_counts(key, counts);
        }
        stats
    }
}

/// The commits an adapter selects: either already collected for parallel decoding, or a streaming
/// git walk that decodes in parallel when backed by a commit-graph and sequentially otherwise.
enum Selected<'r> {
    Collected(Vec<(gix::ObjectId, Option<DiffStat>)>),
    GitWalk {
        iter: Box<dyn Iterator<Item = Result<(gix::ObjectId, Option<DiffStat>)>> + 'r>,
        parallel: bool,
    },
}

/// The adapter that selects the commits of a Revision range.
#[derive(Debug, PartialEq, Eq)]
enum Revisions {
    Git,
    /// The jj workspace rooted at this path.
    Jj(PathBuf),
}

impl Revisions {
    fn select<'r>(
        &self,
        repo: &'r gix::Repository,
        range: Option<&str>,
        prefilter_dates: Option<DateWindow>,
    ) -> Result<Selected<'r>> {
        match self {
            Self::Git => git::select(repo, range, prefilter_dates),
            Self::Jj(workspace) => jj::select(workspace, range),
        }
    }

    /// A diff resource cache with the `.gitattributes` of the checkout being read.
    fn diff_cache(&self, repo: &gix::Repository) -> Result<gix::diff::blob::Platform> {
        match self {
            Self::Git => git::diff_cache(repo),
            Self::Jj(_) => jj::diff_cache(repo),
        }
    }
}

/// A git repository or jj workspace.
pub struct Repo {
    repo: gix::ThreadSafeRepository,
    revisions: Revisions,
}

impl Repo {
    /// Open the repository containing `path`.
    ///
    /// For git, this honors `GIT_DIR` and related environment variables first (git sets them when
    /// running hooks and for `--git-dir` invocations), then searches upward from `path`. For jj, it
    /// opens the git repository that backs the nearest jj workspace. [`Vcs::Auto`] picks git when
    /// `GIT_DIR` is set, and otherwise whichever of the two is nearer, with jj for a colocated
    /// workspace.
    ///
    /// # Errors
    ///
    /// Returns an error if no repository can be discovered, or if `jj` cannot run or does not
    /// report a git-backed repository.
    pub fn open(path: impl AsRef<Path>, vcs: Vcs) -> Result<Self> {
        let path = path.as_ref();
        let git_dir_set = std::env::var_os("GIT_DIR").is_some();
        let revisions = discover(path, vcs, git_dir_set)?;
        let repo = match &revisions {
            Revisions::Git => git::open(path)?,
            Revisions::Jj(workspace) => jj::open(workspace)?,
        };
        Ok(Self { repo, revisions })
    }

    /// Read and fold every commit described by `query`.
    ///
    /// Only commits matching `query.dates` and `query.author` get a numstat, since diffing is the
    /// costly step. Merge commits contribute nothing, matching `git log --numstat`'s default,
    /// except at the shallow boundary, where a merge counts its whole tree.
    ///
    /// Reviewers are parsed only when `query.reviews` is set, and cover every commit in the range
    /// regardless of date or author filters.
    ///
    /// # Errors
    ///
    /// Returns an error if the range cannot be resolved, a commit object cannot be read, or a
    /// commit's tree or its parent's tree cannot be diffed.
    pub fn read(&self, query: &Query<'_>) -> Result<Commits> {
        enum DecodeStrategy {
            Parallel(Vec<(gix::ObjectId, Option<DiffStat>)>),
            Sequential(commits::DecodedCommits),
        }

        // The walk repository and its object cache drop at the end of this block, before parallel
        // commit decoding or diff workers open their own thread-local repositories.
        let (cache, options, mailmap, shallow, strategy) = {
            let mut repo = self.repo.to_thread_local();
            // An unreadable shallow file degrades to "not shallow", so a boundary commit then
            // surfaces its missing parent as a read error when its numstat is computed.
            let shallow = repo.shallow_commits().ok().flatten();
            let prefilter_dates =
                (!query.dates.is_unbounded() && !query.reviews && shallow.is_none())
                    .then_some(query.dates);
            // The sequential path reuses the commits that `rev_walk` already decoded.
            repo.object_cache_size_if_unset(WALK_OBJECT_CACHE_BYTES);
            let selected = self.revisions.select(&repo, query.range, prefilter_dates)?;
            // A bad index, `.gitattributes`, or rename config should fail before the walk, which
            // can take minutes, but after a bad range, which is the likelier mistake. Each diff
            // worker clones the cache and options.
            let cache = self.revisions.diff_cache(&repo)?;
            let options = diff::options(&repo)?;
            let mailmap = repo.open_mailmap();

            let strategy = match selected {
                Selected::Collected(items) => DecodeStrategy::Parallel(items),
                Selected::GitWalk {
                    iter,
                    parallel: true,
                } => DecodeStrategy::Parallel(iter.collect::<Result<_>>()?),
                Selected::GitWalk {
                    iter,
                    parallel: false,
                } => DecodeStrategy::Sequential(commits::read_sequential(
                    &repo,
                    iter,
                    &mailmap,
                    shallow.as_ref(),
                    query,
                )?),
            };
            (cache, options, mailmap, shallow, strategy)
        };

        let decoded = match strategy {
            DecodeStrategy::Sequential(decoded) => decoded,
            DecodeStrategy::Parallel(items) => {
                commits::read_parallel(&self.repo, &items, &mailmap, shallow.as_ref(), query)?
            }
        };

        let mut diff_plan = decoded.diff_plan;
        if !diff_plan.jobs().is_empty() {
            let diffed = diff::fold_all(&self.repo, &cache, &options, &diff_plan)?;
            diff_plan.add_diffed(diffed);
        }

        Ok(Commits {
            stats: diff_plan.into_stats(),
            reviews: decoded.reviews,
            reached_shallow_boundary: decoded.reached_shallow_boundary,
        })
    }
}

/// Choose the VCS adapter for `path` from `--vcs`, `GIT_DIR`, and `.jj`/`.git` markers on disk.
///
/// [`Vcs::Auto`] picks git when `GIT_DIR` is set, as it is inside git hooks. Otherwise it picks
/// the nearer of a jj workspace and a git repository, with jj winning for a colocated workspace.
/// [`Vcs::Jj`] ignores `GIT_DIR` and any nearer git repository.
///
/// # Errors
///
/// Returns [`Error::NoJjWorkspace`] if [`Vcs::Jj`] finds no workspace.
fn discover(path: &Path, vcs: Vcs, git_dir_set: bool) -> Result<Revisions> {
    match vcs {
        Vcs::Git => Ok(Revisions::Git),
        Vcs::Auto if git_dir_set => Ok(Revisions::Git),
        Vcs::Auto => Ok(discover_auto(path)),
        Vcs::Jj => find_jj_workspace(path)
            .map(Revisions::Jj)
            .ok_or_else(|| Error::NoJjWorkspace {
                path: std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
            }),
    }
}

/// Walk ancestors of `path` to choose jj or git automatically.
///
/// A colocated directory holds both `.jj` and `.git` and chooses jj. A nearer `.git` file or
/// directory stops the search and chooses git.
fn discover_auto(path: &Path) -> Revisions {
    let Ok(path) = path.canonicalize() else {
        return Revisions::Git;
    };
    for dir in path.ancestors() {
        if dir.join(".jj").is_dir() {
            return Revisions::Jj(dir.to_path_buf());
        }
        if dir.join(".git").exists() {
            return Revisions::Git;
        }
    }
    Revisions::Git
}

/// Return the nearest ancestor of `path` that holds a `.jj` directory.
fn find_jj_workspace(path: &Path) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    path.ancestors()
        .find(|dir| dir.join(".jj").is_dir())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use hegel::generators;

    use super::{
        BoundedByteCache, Revisions, Vcs, WORKER_OBJECT_CACHE_BYTES, WORKER_PACK_CACHE_BYTES,
        configure_worker_caches, discover, run_chunked_parallel,
    };
    use crate::error::Error;

    /// Worker cache configuration enables bounded object and pack caches by default and respects
    /// explicit `core.deltaBaseCacheLimit` and `gitoxide.objects.cacheLimit` git configuration.
    #[test]
    fn worker_caches_respect_explicit_git_config() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = gix::init_bare(dir.path()).unwrap();
        assert!(!repo.objects.has_object_cache());
        configure_worker_caches(
            &mut repo,
            Some(WORKER_OBJECT_CACHE_BYTES),
            Some(WORKER_PACK_CACHE_BYTES),
        );
        assert!(repo.objects.has_object_cache());
        assert!(repo.objects.has_pack_cache());

        // Setting `core.deltaBaseCacheLimit = 0` or `gitoxide.objects.cacheLimit = 0` disables
        // those caches in gix; worker setup must not re-enable them.
        std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join("config"))
            .and_then(|mut f| {
                use std::io::Write as _;
                writeln!(
                    f,
                    "[core]\n\tdeltaBaseCacheLimit = 0\n[gitoxide \"objects\"]\n\tcacheLimit = 0"
                )
            })
            .unwrap();
        let mut repo = gix::open_opts(dir.path(), gix::open::Options::isolated()).unwrap();
        assert!(!repo.objects.has_object_cache());
        assert!(!repo.objects.has_pack_cache());
        configure_worker_caches(
            &mut repo,
            Some(WORKER_OBJECT_CACHE_BYTES),
            Some(WORKER_PACK_CACHE_BYTES),
        );
        assert!(!repo.objects.has_object_cache());
        assert!(!repo.objects.has_pack_cache());
    }

    /// `BoundedByteCache` never exceeds its configured byte cap, skips oversized entries without
    /// evicting cached ones, and returns exact stored bytes on every hit.
    #[hegel::test]
    fn bounded_byte_cache_enforces_cap_and_returns_stored_bytes(tc: hegel::TestCase) {
        let cap_bytes = tc.draw(
            generators::integers::<usize>()
                .min_value(256)
                .max_value(2048),
        );
        let mut cache = BoundedByteCache::<u8, u16>::new(cap_bytes);
        let mut reference = std::collections::HashMap::<u8, (Vec<u8>, u16)>::new();
        let ops = tc.draw(generators::integers::<usize>().min_value(1).max_value(64));
        let mut out = Vec::new();
        for _ in 0..ops {
            let key = tc.draw(generators::integers::<u8>().max_value(15));
            let len = tc.draw(generators::integers::<usize>().max_value(cap_bytes));
            let fill = tc.draw(generators::integers::<u8>());
            let meta = tc.draw(generators::integers::<u16>());
            let payload = vec![fill; len];

            cache.put(key, &payload, meta);
            assert!(
                cache.tracked_bytes() <= cap_bytes,
                "tracked {} > cap {cap_bytes}",
                cache.tracked_bytes()
            );

            let entry_bytes = len + BoundedByteCache::<u8, u16>::ENTRY_OVERHEAD;
            if entry_bytes <= cache.half_cap {
                reference.insert(key, (payload.clone(), meta));
                assert_eq!(cache.get(&key, &mut out), Some(meta));
                assert_eq!(out, payload);
            }

            let probe = tc.draw(generators::integers::<u8>().max_value(15));
            if let Some(got_meta) = cache.get(&probe, &mut out) {
                let (want_bytes, want_meta) = &reference[&probe];
                assert_eq!(got_meta, *want_meta);
                assert_eq!(out, *want_bytes);
            }
        }
    }

    /// Chunked parallel execution handles empty inputs, visits every item once with its true
    /// starting offset, and propagates worker errors.
    #[test]
    fn run_chunked_parallel_visits_all_items_and_propagates_errors() {
        let empty = run_chunked_parallel(&[] as &[usize], 4, Vec::<usize>::new, |_, _, _, _| {
            panic!("empty input must not invoke workers")
        })
        .unwrap();
        assert_eq!(empty, Vec::<Vec<usize>>::new());

        let items: Vec<usize> = (0..100).collect();
        let parts = run_chunked_parallel(&items, 7, Vec::<usize>::new, |acc, start, chunk, _| {
            for (offset, &val) in chunk.iter().enumerate() {
                assert_eq!(val, start + offset);
                acc.push(val);
            }
            Ok(())
        })
        .unwrap();
        let mut seen: Vec<usize> = parts.into_iter().flatten().collect();
        seen.sort_unstable();
        assert_eq!(seen, items);

        let err = run_chunked_parallel(
            &items,
            4,
            || (),
            |(), _, chunk, cancel| {
                for &val in chunk {
                    if cancel.is_cancelled() {
                        return Ok(());
                    }
                    if val == 42 {
                        return Err(Error::JjOutput {
                            command: "test",
                            output: "boom".to_string(),
                        });
                    }
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(matches!(err, Error::JjOutput { output, .. } if output == "boom"));
    }

    /// Every `--vcs` choice, with and without `GIT_DIR`, across a colocated workspace, a nested
    /// git directory, a nested `.git` file, and a plain `.jj` file. `GIT_DIR` steers only `auto`,
    /// and forced jj ignores nearer git repositories.
    #[test]
    fn backend_choice_follows_vcs_and_git_dir() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("ws");
        std::fs::create_dir_all(ws.join(".jj")).unwrap();
        std::fs::create_dir(ws.join(".git")).unwrap();
        let nested_dir = ws.join("nested_dir");
        std::fs::create_dir_all(nested_dir.join(".git")).unwrap();
        let nested_file = ws.join("nested_file");
        std::fs::create_dir_all(&nested_file).unwrap();
        std::fs::write(nested_file.join(".git"), "gitdir: elsewhere\n").unwrap();
        let fake_jj = ws.join("fake_jj");
        std::fs::create_dir_all(&fake_jj).unwrap();
        std::fs::write(fake_jj.join(".jj"), "not a directory\n").unwrap();
        let ws = ws.canonicalize().unwrap();

        let cases = [
            (&ws, Vcs::Auto, false, Revisions::Jj(ws.clone())),
            (&ws, Vcs::Auto, true, Revisions::Git),
            (&ws, Vcs::Git, false, Revisions::Git),
            (&ws, Vcs::Jj, true, Revisions::Jj(ws.clone())),
            (&nested_dir, Vcs::Auto, false, Revisions::Git),
            (&nested_dir, Vcs::Auto, true, Revisions::Git),
            (&nested_dir, Vcs::Jj, false, Revisions::Jj(ws.clone())),
            (&nested_file, Vcs::Auto, false, Revisions::Git),
            (&nested_file, Vcs::Jj, false, Revisions::Jj(ws.clone())),
            (&fake_jj, Vcs::Auto, false, Revisions::Jj(ws.clone())),
        ];
        for (path, vcs, git_dir_set, want) in cases {
            let got = discover(path, vcs, git_dir_set).unwrap();
            assert_eq!(got, want, "{path:?} {vcs:?} git_dir_set={git_dir_set}");
        }
    }

    /// VCS discovery respects `--vcs`, `GIT_DIR`, colocated workspaces, nested git repositories
    /// (directory or file), and forced jj across arbitrary nested directory layouts.
    // Each case creates up to 15 directories and files. 100 cases cover the 6 distinct marker sets
    // per level across all 3 `Vcs` modes and both `GIT_DIR` states while staying under a second.
    #[hegel::test(test_cases = 100)]
    fn vcs_discovery_follows_markers_vcs_and_git_dir(tc: hegel::TestCase) {
        const VCS: [Vcs; 3] = [Vcs::Auto, Vcs::Git, Vcs::Jj];
        // One marker set per nested directory, outermost first. Bit 0 adds a `.jj` directory, bit 1
        // adds a `.git` entry, and bit 2 makes that `.git` a file instead of a directory.
        let levels = tc.draw(
            generators::vecs(generators::integers::<u8>().max_value(7))
                .min_size(1)
                .max_size(5),
        );
        let vcs = tc.draw(generators::sampled_from(VCS.as_slice()));
        let git_dir_set = tc.draw(generators::booleans());

        let root = tempfile::tempdir().unwrap();
        let mut dir = root.path().to_path_buf();
        let mut dirs = Vec::new();
        for (i, &markers) in levels.iter().enumerate() {
            dir.push(format!("l{i}"));
            std::fs::create_dir(&dir).unwrap();
            if markers & 1 != 0 {
                std::fs::create_dir(dir.join(".jj")).unwrap();
            }
            if markers & 2 != 0 {
                if markers & 4 != 0 {
                    std::fs::write(dir.join(".git"), "gitdir: elsewhere\n").unwrap();
                } else {
                    std::fs::create_dir(dir.join(".git")).unwrap();
                }
            }
            dirs.push(dir.canonicalize().unwrap());
        }

        // `Some` when the temporary tree or flags decide the adapter; `None` when upward search
        // escapes above the temporary directory.
        let decided = match vcs {
            Vcs::Git => Some(Revisions::Git),
            Vcs::Auto if git_dir_set => Some(Revisions::Git),
            Vcs::Auto => levels.iter().zip(&dirs).rev().find_map(|(&markers, d)| {
                if markers & 1 != 0 {
                    Some(Revisions::Jj(d.clone()))
                } else if markers & 2 != 0 {
                    Some(Revisions::Git)
                } else {
                    None
                }
            }),
            Vcs::Jj => levels
                .iter()
                .zip(&dirs)
                .rev()
                .find_map(|(&markers, d)| (markers & 1 != 0).then(|| Revisions::Jj(d.clone()))),
        };

        let found = discover(&dir, vcs, git_dir_set);
        match decided {
            Some(expected) => assert_eq!(found.unwrap(), expected),
            // Host directories above the temporary directory may contain a `.jj` workspace.
            // Any discovered workspace must live outside our temporary tree.
            None => match (vcs, found) {
                (Vcs::Auto, Ok(Revisions::Git)) | (Vcs::Jj, Err(Error::NoJjWorkspace { .. })) => {}
                (Vcs::Auto | Vcs::Jj, Ok(Revisions::Jj(found_dir))) => {
                    assert!(!found_dir.starts_with(&dirs[0]), "found {found_dir:?}");
                }
                (_, other) => panic!("unexpected discovery result for {vcs:?}: {other:?}"),
            },
        }
    }
}

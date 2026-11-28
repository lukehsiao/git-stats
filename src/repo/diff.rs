//! Numstat computation: gix diffs each commit's tree against its base, in parallel.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gix::bstr::{BStr, ByteSlice as _};
use gix::diff::blob::platform::prepare_diff::Operation;
use gix::diff::blob::{Algorithm, ResourceKind};
use gix::diff::tree_with_rewrites::ChangeRef;
use gix::object::tree::EntryKind;
use gix::objs::FindExt as _;

use super::{Numstat, OBJECT_CACHE_BYTES};
use crate::error::{Error, Result, Source};
use crate::model::DiffStat;

/// Precompute rename-tracking options from `repo`'s git configuration once before diffing starts.
pub(super) fn options(repo: &gix::Repository) -> Result<gix::diff::tree_with_rewrites::Options> {
    let (rewrites, is_configured) =
        gix::diff::new_rewrites(repo.config_snapshot().plumbing(), true)
            .map_err(|e| Error::DiffSetup(e.into()))?;
    let rewrites = if is_configured {
        rewrites
    } else {
        Some(gix::diff::Rewrites::default())
    };
    Ok(gix::diff::tree_with_rewrites::Options {
        location: Some(gix::diff::tree::recorder::Location::Path),
        rewrites,
    })
}

/// Compute the numstat for every entry in `items`, preserving walk order.
///
/// Runs across the current rayon pool with at most one [`Worker`] per thread, created lazily only
/// when a thread claims a commit that needs diffing. Workers claim contiguous walk-order chunks so
/// adjacent commits reuse parent and child trees from each thread's object cache.
pub(super) fn compute_all(
    repo: &gix::ThreadSafeRepository,
    cache: &gix::diff::blob::Platform,
    options: &gix::diff::tree_with_rewrites::Options,
    items: &[Numstat],
) -> Result<Vec<DiffStat>> {
    // 64 commits per chunk keeps adjacent parent and child trees hot in each worker's cache.
    // Targeting 4 chunks per thread keeps smaller histories balanced across cores.
    const MAX_CHUNK: usize = 64;
    const CHUNKS_PER_THREAD: usize = 4;
    type Chunk = (usize, Vec<DiffStat>);

    if items.is_empty() {
        return Ok(Vec::new());
    }
    let threads = rayon::current_num_threads().max(1);
    let chunk_size = (items.len() / threads.saturating_mul(CHUNKS_PER_THREAD)).clamp(1, MAX_CHUNK);

    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let per_thread: Vec<Result<Vec<Chunk>>> = rayon::broadcast(|_| {
        let mut worker: Option<Worker> = None;
        let mut chunks = Vec::new();
        while !failed.load(Ordering::Relaxed) {
            if next.load(Ordering::Relaxed) >= items.len() {
                break;
            }
            let start = next.fetch_add(chunk_size, Ordering::Relaxed);
            if start >= items.len() {
                break;
            }
            let end = (start + chunk_size).min(items.len());
            let mut diffs = Vec::with_capacity(end - start);
            for &item in &items[start..end] {
                if failed.load(Ordering::Relaxed) {
                    return Ok(Vec::new());
                }
                let diff = match item {
                    Numstat::Known(diff) => diff,
                    Numstat::Diff {
                        id,
                        tree,
                        base_tree,
                    } => {
                        let worker = worker.get_or_insert_with(|| {
                            Worker::new(repo.to_thread_local(), cache, options)
                        });
                        match worker.diff(id, tree, base_tree) {
                            Ok(diff) => diff,
                            Err(err) => {
                                failed.store(true, Ordering::Relaxed);
                                return Err(err);
                            }
                        }
                    }
                };
                diffs.push(diff);
            }
            chunks.push((start, diffs));
        }
        Ok(chunks)
    });

    let mut all_chunks = Vec::new();
    for thread_chunks in per_thread {
        all_chunks.extend(thread_chunks?);
    }
    all_chunks.sort_unstable_by_key(|(start, _)| *start);
    let mut ordered = Vec::with_capacity(items.len());
    for (_, diffs) in all_chunks {
        ordered.extend(diffs);
    }
    Ok(ordered)
}

/// Per-rayon-thread state: a thread-local repository, diff resource caches, tree-diff state, root
/// tree byte buffers, precomputed rewrite options, and a blob-diff buffer reused across every
/// commit the thread handles.
struct Worker {
    repo: gix::Repository,
    // `tree_with_rewrites` holds one cache for rename detection while each change's line diff
    // needs another, so a worker keeps two.
    walk_cache: gix::diff::blob::Platform,
    count_cache: gix::diff::blob::Platform,
    tree_state: gix::diff::tree::State,
    old_tree_buf: Vec<u8>,
    new_tree_buf: Vec<u8>,
    diff_options: gix::diff::tree_with_rewrites::Options,
    diff_buf: gix::diff::blob::Diff,
}

impl Worker {
    fn new(
        mut repo: gix::Repository,
        cache: &gix::diff::blob::Platform,
        options: &gix::diff::tree_with_rewrites::Options,
    ) -> Self {
        repo.object_cache_size_if_unset(OBJECT_CACHE_BYTES);
        let mut count_cache = cache.clone();
        // numstat counts lines with the internal diff, whatever diff driver the attributes name.
        count_cache
            .options
            .skip_internal_diff_if_external_is_configured = false;
        Self {
            repo,
            walk_cache: cache.clone(),
            count_cache,
            tree_state: gix::diff::tree::State::default(),
            old_tree_buf: Vec::new(),
            new_tree_buf: Vec::new(),
            diff_options: options.clone(),
            diff_buf: gix::diff::blob::Diff::default(),
        }
    }

    fn diff(
        &mut self,
        id: gix::ObjectId,
        tree: gix::ObjectId,
        base_tree: Option<gix::ObjectId>,
    ) -> Result<DiffStat> {
        self.diff_commit(id, tree, base_tree)
            .map_err(|e| in_partial_clone(&self.repo, e))
    }

    /// Compute the numstat of commit `id` by diffing `tree` against `base_tree`, or against the
    /// empty tree when `base_tree` is `None`.
    fn diff_commit(
        &mut self,
        id: gix::ObjectId,
        tree: gix::ObjectId,
        base_tree: Option<gix::ObjectId>,
    ) -> Result<DiffStat> {
        let Self {
            repo,
            walk_cache,
            count_cache,
            tree_state,
            old_tree_buf,
            new_tree_buf,
            diff_options,
            diff_buf,
        } = self;
        let (mut files, mut insertions, mut deletions) = (0u64, 0u64, 0u64);
        let mut failure = None;
        let walked = (|| -> std::result::Result<(), Source> {
            let new_tree = tree_iter(repo, Some(tree), new_tree_buf)?;
            let old_tree = tree_iter(repo, base_tree, old_tree_buf)?;
            gix::diff::tree_with_rewrites(
                old_tree,
                new_tree,
                walk_cache,
                tree_state,
                &repo.objects,
                |change| {
                    let lines = change_lines(repo, count_cache, diff_buf, id, &change);
                    // The cache keys its contents by object ID alone, so clear it between changes.
                    // Else a file would reuse the binary decision of an earlier file with the same
                    // contents at a path with other attributes. Clearing also bounds memory.
                    count_cache.clear_resource_cache_keep_allocation();
                    match lines {
                        Ok(Some((ins, del))) => {
                            files += 1;
                            insertions += ins;
                            deletions += del;
                            Ok(ControlFlow::Continue(()))
                        }
                        Ok(None) => Ok(ControlFlow::Continue(())),
                        Err(e) => {
                            failure = Some(e);
                            Ok(ControlFlow::Break(()))
                        }
                    }
                },
                diff_options.clone(),
            )?;
            Ok(())
        })();
        walk_cache.clear_resource_cache_keep_allocation();
        // Stopping the walk early can make gix report a cancellation, so the cause comes first.
        if let Some(e) = failure {
            return Err(e);
        }
        walked.map_err(|source| Error::ReadCommit {
            id: id.to_string(),
            source,
        })?;
        Ok(DiffStat {
            insertions,
            deletions,
            files,
        })
    }
}

/// `e`, wrapped in [`Error::PartialClone`] when `repo` is a partial clone, where a missing object
/// is the likely cause of a failed read.
pub(super) fn in_partial_clone(repo: &gix::Repository, e: Error) -> Error {
    let config = repo.config_snapshot();
    // git marks the remote of a partial clone with `promisor`. Older git versions set
    // `extensions.partialClone` instead.
    let promisor = config
        .plumbing()
        .sections_by_name("remote")
        .into_iter()
        .flatten()
        .filter_map(|remote| remote.value_implicit("promisor"))
        // git reads a key without a value as true.
        .any(|value| {
            value.is_none_or(|v| gix::config::Boolean::try_from(BStr::new(&v)).is_ok_and(|b| b.0))
        });
    if promisor || config.string("extensions.partialClone").is_some() {
        Error::PartialClone(Box::new(e))
    } else {
        e
    }
}

/// Load `tree_id` into `buf` as a [`gix::diff::object::TreeRefIter`], returning an empty iterator
/// for `None` or the synthetic empty tree ID.
fn tree_iter<'a>(
    repo: &gix::Repository,
    tree_id: Option<gix::ObjectId>,
    buf: &'a mut Vec<u8>,
) -> std::result::Result<gix::diff::object::TreeRefIter<'a>, Source> {
    match tree_id {
        None => Ok(gix::diff::object::TreeRefIter::from_bytes(
            &[],
            repo.object_hash(),
        )),
        // `find_tree_iter` queries the object database directly and does not synthesize the empty
        // tree when its loose object is absent from disk.
        Some(id) if id.is_empty_tree() => {
            Ok(gix::diff::object::TreeRefIter::from_bytes(&[], id.kind()))
        }
        Some(id) => Ok(repo.objects.find_tree_iter(&id, buf)?),
    }
}

/// One side of a tree change: the entry's kind, object, and path, or `None` where no entry exists.
type Side<'a> = Option<(EntryKind, gix::ObjectId, &'a BStr)>;

/// The lines that one tree change inserts and deletes, as `git log --numstat` counts them, or
/// `None` when the change is not a file. A directory is not a file, because each file in it is a
/// change of its own. A binary file counts with no lines.
///
/// git shows a submodule (gitlink) as a one-line `Subproject commit <hash>` pseudo-file. So a
/// gitlink side adds or removes that one line, unless both sides point at the same commit, as in a
/// renamed submodule. A file swapped with a submodule counts as one file, with the file's lines on
/// its side and the pseudo-file's line on the other.
///
/// # Errors
///
/// Returns [`Error::ReadBlob`] if a file's contents cannot be read, for example because a partial
/// clone has not fetched them.
fn change_lines(
    repo: &gix::Repository,
    cache: &mut gix::diff::blob::Platform,
    diff_buf: &mut gix::diff::blob::Diff,
    commit: gix::ObjectId,
    change: &ChangeRef<'_>,
) -> Result<Option<(u64, u64)>> {
    let (old, new) = sides(change);
    if [old, new]
        .iter()
        .flatten()
        .any(|&(kind, ..)| kind == EntryKind::Tree)
    {
        return Ok(None);
    }
    let gitlink = |side: Side<'_>| match side {
        Some((EntryKind::Commit, id, _)) => Some(id),
        _ => None,
    };
    let (old_link, new_link) = (gitlink(old), gitlink(new));
    let same_pointer = old_link.is_some() && old_link == new_link;
    let mut insertions = u64::from(new_link.is_some() && !same_pointer);
    let mut deletions = u64::from(old_link.is_some() && !same_pointer);
    let old_file = old.filter(|&(kind, ..)| kind != EntryKind::Commit);
    let new_file = new.filter(|&(kind, ..)| kind != EntryKind::Commit);
    if old_file.is_some() || new_file.is_some() {
        match file_lines(repo, cache, diff_buf, commit, old_file, new_file)? {
            Some((ins, del)) => {
                insertions += ins;
                deletions += del;
            }
            // numstat shows a binary file as `-  -  path`, and `git diff --shortstat` still counts
            // it as a changed file.
            None => return Ok(Some((0, 0))),
        }
    }
    Ok(Some((insertions, deletions)))
}

/// The old and new sides of `change`.
fn sides<'a>(change: &ChangeRef<'a>) -> (Side<'a>, Side<'a>) {
    match *change {
        ChangeRef::Addition {
            location,
            entry_mode,
            id,
            ..
        } => (None, Some((entry_mode.kind(), id, location))),
        ChangeRef::Deletion {
            location,
            entry_mode,
            id,
            ..
        } => (Some((entry_mode.kind(), id, location)), None),
        ChangeRef::Modification {
            location,
            previous_entry_mode,
            previous_id,
            entry_mode,
            id,
        } => (
            Some((previous_entry_mode.kind(), previous_id, location)),
            Some((entry_mode.kind(), id, location)),
        ),
        ChangeRef::Rewrite {
            source_location,
            source_entry_mode,
            source_id,
            entry_mode,
            id,
            location,
            ..
        } => (
            Some((source_entry_mode.kind(), source_id, source_location)),
            Some((entry_mode.kind(), id, location)),
        ),
    }
}

/// The lines that turning the `old` file into the `new` one inserts and deletes, where a missing
/// side is empty, or `None` when either file is binary. At least one side must be a file.
fn file_lines(
    repo: &gix::Repository,
    cache: &mut gix::diff::blob::Platform,
    diff_buf: &mut gix::diff::blob::Diff,
    commit: gix::ObjectId,
    old: Side<'_>,
    new: Side<'_>,
) -> Result<Option<(u64, u64)>> {
    // Identical non-null blob IDs cannot add or remove lines (exact renames and mode-only
    // changes). Skip the blob read, matching `git log --numstat`, while letting null IDs fail
    // below.
    if let (Some((_, old_id, _)), Some((_, new_id, _))) = (old, new)
        && old_id == new_id
        && !old_id.is_null()
    {
        return Ok(Some((0, 0)));
    }
    let Some((fallback_kind, _, fallback_path)) = new.or(old) else {
        unreachable!("the caller passes at least one file");
    };
    for (side, resource) in [
        (old, ResourceKind::OldOrSource),
        (new, ResourceKind::NewOrDestination),
    ] {
        let (kind, id, path) = match side {
            Some((kind, id, path)) => (kind, Some(id), path),
            None => (fallback_kind, None, fallback_path),
        };
        let read_blob = |source| Error::ReadBlob {
            commit: commit.to_string(),
            path: path.to_string(),
            source,
        };
        // A tree entry with a null ID is corrupt. git fails to read it, but gix treats a null ID
        // as a missing resource.
        if id.is_some_and(|id| id.is_null()) {
            return Err(read_blob("the tree entry has a null object ID".into()));
        }
        cache
            .set_resource(id, kind, path, resource, &repo.objects)
            .map_err(|e| read_blob(e.into()))?;
    }
    let prep = cache.prepare_diff().expect("both sides are set above");
    match prep.operation {
        Operation::InternalDiff { algorithm, change } => {
            // `change.patch_input()` strips line endings, so `a` and `a\n` would compare equal.
            // git compares lines with their endings, so tokenize the raw slices directly.
            let (old, new) = change.patch_data();
            Ok(Some(diff_bytes(diff_buf, algorithm, old, new)))
        }
        Operation::SourceOrDestinationIsBinary => Ok(None),
        Operation::NeitherExists => {
            unreachable!("the caller passes at least one file")
        }
        Operation::ExternalCommand { .. } => {
            unreachable!("the count cache turns external diffs off")
        }
    }
}

/// Count insertions and deletions between two text blobs, reusing `diff_buf`.
fn diff_bytes(
    diff_buf: &mut gix::diff::blob::Diff,
    algorithm: Algorithm,
    old: &[u8],
    new: &[u8],
) -> (u64, u64) {
    if old == new {
        return (0, 0);
    }
    if old.is_empty() {
        return (count_lines(new), 0);
    }
    if new.is_empty() {
        return (0, count_lines(old));
    }
    let (trimmed_old, trimmed_new) = trim_common_lines(old, new);
    if trimmed_old.is_empty() {
        return (count_lines(trimmed_new), 0);
    }
    if trimmed_new.is_empty() {
        return (0, count_lines(trimmed_old));
    }
    // Histogram trims common ends before building its occurrence table, so pre-trimmed slices give
    // identical results while avoiding whole-file interning. Myers counts token frequencies across
    // the full input before trimming, so pass the untrimmed slices to match gix.
    let (diff_old, diff_new) = match algorithm {
        Algorithm::Histogram => (trimmed_old, trimmed_new),
        Algorithm::Myers | Algorithm::MyersMinimal => (old, new),
    };
    let input = gix::diff::blob::InternedInput::new(diff_old, diff_new);
    diff_buf.compute_with(
        algorithm,
        &input.before,
        &input.after,
        input.interner.num_tokens(),
    );
    (
        u64::from(diff_buf.count_additions()),
        u64::from(diff_buf.count_removals()),
    )
}

/// Count lines as `gix::diff::blob::sources::ByteLines` tokenizes them: every `\n`-terminated
/// slice is one line, plus a non-empty trailing slice without `\n`.
fn count_lines(bytes: &[u8]) -> u64 {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.find_iter(b"\n").count();
    let trailing = usize::from(*bytes.last().unwrap_or(&b'\n') != b'\n');
    u64::try_from(newlines + trailing).unwrap_or(u64::MAX)
}

/// Trim identical complete leading and trailing lines from `old` and `new`. Both returned slices
/// start and end on `ByteLines` token boundaries.
fn trim_common_lines<'a>(old: &'a [u8], new: &'a [u8]) -> (&'a [u8], &'a [u8]) {
    let prefix_bytes = common_prefix_bytes(old, new);
    let prefix_end = old[..prefix_bytes].rfind_byte(b'\n').map_or(0, |i| i + 1);
    let old = &old[prefix_end..];
    let new = &new[prefix_end..];
    if old.is_empty() || new.is_empty() {
        return (old, new);
    }

    let suffix_bytes = common_suffix_bytes(old, new);
    if suffix_bytes == 0 {
        return (old, new);
    }
    let old_start = old.len() - suffix_bytes;
    let new_start = new.len() - suffix_bytes;
    let aligned_old = old_start == 0 || old[old_start - 1] == b'\n';
    let aligned_new = new_start == 0 || new[new_start - 1] == b'\n';
    let suffix_trim = if aligned_old && aligned_new {
        suffix_bytes
    } else {
        // The common suffix starts inside a differing line, so only bytes after its first newline
        // are complete matching trailing lines.
        old[old_start..]
            .find_byte(b'\n')
            .map_or(0, |nl| suffix_bytes - (nl + 1))
    };
    (
        &old[..old.len() - suffix_trim],
        &new[..new.len() - suffix_trim],
    )
}

fn common_prefix_bytes(a: &[u8], b: &[u8]) -> usize {
    // 64 bytes matches a cache line and lets LLVM emit SIMD comparisons.
    const CHUNK: usize = 64;
    let max = a.len().min(b.len());
    let mut n = 0;
    while n + CHUNK <= max && a[n..n + CHUNK] == b[n..n + CHUNK] {
        n += CHUNK;
    }
    while n < max && a[n] == b[n] {
        n += 1;
    }
    n
}

fn common_suffix_bytes(a: &[u8], b: &[u8]) -> usize {
    // 64 bytes matches a cache line and lets LLVM emit SIMD comparisons.
    const CHUNK: usize = 64;
    let max = a.len().min(b.len());
    let mut n = 0;
    while n + CHUNK <= max
        && a[a.len() - n - CHUNK..a.len() - n] == b[b.len() - n - CHUNK..b.len() - n]
    {
        n += CHUNK;
    }
    while n < max && a[a.len() - 1 - n] == b[b.len() - 1 - n] {
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use gix::diff::blob::{Algorithm, Diff, InternedInput};
    use hegel::generators;

    use super::{count_lines, diff_bytes};

    /// Draw bytes from either the full 0..=255 domain or a small newline-rich alphabet where line
    /// endings (`\n`, `\r\n`, bare `\r`) and repeated lines collide frequently.
    #[hegel::composite]
    fn sample_bytes(tc: &hegel::TestCase) -> Vec<u8> {
        let mode = tc.draw(generators::integers::<u8>().min_value(0).max_value(2));
        match mode {
            0 => tc.draw(generators::binary().max_size(256)),
            1 => {
                const ALPHABET: &[u8] = b"ab\n\r";
                tc.draw(generators::vecs(generators::sampled_from(ALPHABET)).max_size(128))
            }
            _ => {
                // Multi-chunk lines exercise the 64-byte comparison stride and its remainder loop.
                let line_len = tc.draw(generators::integers::<usize>().min_value(0).max_value(96));
                let fill = tc.draw(generators::sampled_from(b"xy\r\n".as_slice()));
                let mut out = vec![fill; line_len];
                if tc.draw(generators::booleans()) {
                    out.push(b'\n');
                }
                out
            }
        }
    }

    /// Draw a pair of byte slices that covers independent blobs, identical blobs, one-sided blobs,
    /// and blobs with shared prefixes and suffixes across line and non-line boundaries.
    #[hegel::composite]
    fn byte_pair(tc: &hegel::TestCase) -> (Vec<u8>, Vec<u8>) {
        let shape = tc.draw(generators::integers::<u8>().min_value(0).max_value(3));
        match shape {
            0 => (tc.draw(sample_bytes()), tc.draw(sample_bytes())),
            1 => {
                let bytes = tc.draw(sample_bytes());
                (bytes.clone(), bytes)
            }
            2 => {
                let bytes = tc.draw(sample_bytes());
                if tc.draw(generators::booleans()) {
                    (Vec::new(), bytes)
                } else {
                    (bytes, Vec::new())
                }
            }
            _ => {
                let prefix = tc.draw(sample_bytes());
                let old_mid = tc.draw(sample_bytes());
                let new_mid = tc.draw(sample_bytes());
                let suffix = tc.draw(sample_bytes());
                let mut old = Vec::with_capacity(prefix.len() + old_mid.len() + suffix.len());
                old.extend_from_slice(&prefix);
                old.extend_from_slice(&old_mid);
                old.extend_from_slice(&suffix);
                let mut new = Vec::with_capacity(prefix.len() + new_mid.len() + suffix.len());
                new.extend_from_slice(&prefix);
                new.extend_from_slice(&new_mid);
                new.extend_from_slice(&suffix);
                (old, new)
            }
        }
    }

    fn oracle(algorithm: Algorithm, old: &[u8], new: &[u8]) -> (u64, u64) {
        let input = InternedInput::new(old, new);
        let diff = Diff::compute(algorithm, &input);
        (
            u64::from(diff.count_additions()),
            u64::from(diff.count_removals()),
        )
    }

    #[hegel::test]
    fn count_lines_matches_gix_one_sided_diff(tc: hegel::TestCase) {
        let bytes = tc.draw(sample_bytes());
        let (added, _) = oracle(Algorithm::Histogram, &[], &bytes);
        let (_, removed) = oracle(Algorithm::Histogram, &bytes, &[]);
        assert_eq!(count_lines(&bytes), added);
        assert_eq!(count_lines(&bytes), removed);
    }

    #[hegel::test]
    fn diff_bytes_matches_gix_histogram(tc: hegel::TestCase) {
        let (old, new) = tc.draw(byte_pair());
        let mut diff_buf = Diff::default();
        assert_eq!(
            diff_bytes(&mut diff_buf, Algorithm::Histogram, &old, &new),
            oracle(Algorithm::Histogram, &old, &new),
            "old={old:?} new={new:?}"
        );
    }

    #[hegel::test]
    fn diff_bytes_matches_gix_myers_and_minimal(tc: hegel::TestCase) {
        let (old, new) = tc.draw(byte_pair());
        let algorithm = tc.draw(generators::sampled_from(
            &[Algorithm::Myers, Algorithm::MyersMinimal][..],
        ));
        let mut diff_buf = Diff::default();
        assert_eq!(
            diff_bytes(&mut diff_buf, algorithm, &old, &new),
            oracle(algorithm, &old, &new),
            "algorithm={algorithm:?} old={old:?} new={new:?}"
        );
    }

    #[hegel::test]
    fn reusing_diff_buffer_matches_fresh_diff(tc: hegel::TestCase) {
        let pairs = tc.draw(generators::vecs(byte_pair()).min_size(2).max_size(8));
        let mut diff_buf = Diff::default();
        for (old, new) in pairs {
            assert_eq!(
                diff_bytes(&mut diff_buf, Algorithm::Histogram, &old, &new),
                oracle(Algorithm::Histogram, &old, &new),
                "old={old:?} new={new:?}"
            );
        }
    }
}

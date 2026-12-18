//! Finding QMD, installing it when it's missing, and keeping a vault's
//! collections in it.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};

use kbx_core::{Exclusions, Graph, MAX_MASK, Project, canonical_path, find_on_path};
use kbx_gen::qmd_failure;
use tracing::info;

use crate::embedding::{Backlog, Coverage};
use crate::plural;

const PACKAGE: &str = "@tobilu/qmd";
const INSTALL: &str = "npm i -g @tobilu/qmd";

/// `qmd embed` throughput on local hardware (chunks per second). Measured on
/// qmd 2.5.3 with `embeddinggemma-300M` token-aware chunking (~12–13 chunks/s on
/// M2 Pro / M5 Pro across multi-thousand-note vaults).
const CHUNKS_PER_SECOND: f64 = 12.5;

/// Fallback chunks per document when neither existing vectors nor indexed vault
/// notes are available to measure from.
const CHUNKS_PER_DOCUMENT: f64 = 3.2;

/// `qmd`'s token-aware chunking parameters (`@tobilu/qmd` `store.js`):
/// 900 tokens per chunk, 15% overlap (135 tokens), 200-token breakpoint window,
/// initially chunked in character space at 3 chars/token and re-split if tokens
/// exceed 900.
const QMD_CHUNK_TOKENS: usize = 900;
const QMD_OVERLAP_TOKENS: usize = 135;
const QMD_WINDOW_TOKENS: usize = 200;
const QMD_CHARS_PER_TOKEN: usize = 3;
const QMD_MAX_CHARS: usize = QMD_CHUNK_TOKENS * QMD_CHARS_PER_TOKEN; // 2700
const QMD_OVERLAP_CHARS: usize = QMD_OVERLAP_TOKENS * QMD_CHARS_PER_TOKEN; // 405
const QMD_WINDOW_CHARS: usize = QMD_WINDOW_TOKENS * QMD_CHARS_PER_TOKEN; // 600

/// Cap on how many unique notes we read from disk to estimate average chunks per
/// document on a cold vault. Strided sampling over 2,000 notes keeps the error
/// well under 2% while staying under ~30 ms even on 100k-note vaults.
const CHUNK_SAMPLE_CAP: usize = 2_000;

const DOCUMENTS: &str = "documents";

/// After a collection's name, the name its replacement is read under.
const REPLACEMENT: &str = "-kbx-new";

/// Finds `qmd` on `PATH`, installing it first if it isn't there. Says nothing
/// on success. The error is the whole report for the user.
pub fn ensure() -> Result<PathBuf, String> {
    if let Some(path) = find_on_path("qmd") {
        return Ok(path);
    }
    let (Some(_), Some(npm)) = (find_on_path("node"), find_on_path("npm")) else {
        return Err(format!(
            "qmd is not installed, and installing it needs Node >= 22 and npm, \
             which are not on PATH. Install Node >= 22, then run:\n  {INSTALL}"
        ));
    };

    info!("installing qmd with {}", npm.display());
    // By the path that was found: on Windows npm is a `.cmd`, which a bare
    // `npm` wouldn't run. Nothing reads stdin, so nothing can prompt.
    let output = Command::new(&npm)
        .args(["i", "-g", PACKAGE])
        .stdin(Stdio::null())
        .output();
    let failure = match output {
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(format!(
            "{}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )),
        Err(error) => Some(error.to_string()),
    };
    if let Some(failure) = failure {
        return Err(format!(
            "`{INSTALL}` failed: {}\nTo install qmd by hand, run:\n  {INSTALL}",
            failure.trim_end()
        ));
    }
    find_on_path("qmd").ok_or_else(|| {
        format!(
            "`{INSTALL}` finished, but qmd is not on PATH. \
             Add the bin folder under `npm prefix -g` to PATH."
        )
    })
}

/// The program `kbx.toml` names, by its full path if it's on `PATH`.
pub fn program(project: &Project) -> PathBuf {
    let bin = &project.config.qmd.bin;
    find_on_path(bin).unwrap_or_else(|| PathBuf::from(bin))
}

/// Runs qmd on the vault's index. The error is one line for the user.
fn run(project: &Project, args: &[&str]) -> Result<Output, String> {
    let bin = program(project);
    Command::new(&bin)
        .args(["--index", &project.qmd_index()])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not run {}: {error}", bin.display()))
}

/// Why a step that never reads a note failed, with what qmd said: names of
/// collections and folders, not note text.
fn failure(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    format!("{} {}", output.status, stderr.trim())
}

/// Why a step that reads notes failed, which leaves out what qmd said.
fn reading_failure(command: &str, output: &Output) -> String {
    qmd_failure(
        command,
        output.status,
        &String::from_utf8_lossy(&output.stderr),
    )
}

/// What it takes to bring qmd's collections in line with the plan.
#[derive(Default)]
pub struct Changes {
    /// Planned collections qmd doesn't have yet.
    pub missing: Vec<String>,
    /// Collections `kbx.toml` records for folders that are now excluded.
    pub barred: Vec<String>,
    /// Collections in the vault's own index that nothing plans: from a config
    /// that has since moved or been rewritten, or replacements an earlier run
    /// left behind. Every collection there is kbx's.
    pub leftover: Vec<String>,
    /// Collections whose mask isn't the one the folders on disk call for now.
    pub narrowing: Vec<String>,
    /// Collections whose mask stops short of what's excluded, with how many
    /// levels it reaches.
    pub stopped_short: Vec<(String, usize)>,
    /// Collections that couldn't be brought in line, with why. Those above are
    /// what went through.
    pub failed: Vec<(String, String)>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty()
            && self.barred.is_empty()
            && self.leftover.is_empty()
            && self.narrowing.is_empty()
    }

    /// What the masks that stop short mean for the user, if there are any.
    pub fn mask_warning(&self) -> Option<String> {
        if self.stopped_short.is_empty() {
            return None;
        }
        let reach = |(name, levels): &(String, usize)| match levels {
            0 => format!("{name} reads every note"),
            _ => format!("{name} stops {} down", plural(*levels, "level")),
        };
        let masks: Vec<String> = self.stopped_short.iter().map(reach).collect();
        Some(format!(
            "{}: a mask around every excluded folder would pass {MAX_MASK} characters, so what's \
             excluded below that reaches qmd's local index, though never a judge",
            masks.join(", ")
        ))
    }
}

/// Compares qmd's collections with the plan. A named index is left to whoever
/// named it, so nothing in it is taken away or changed.
pub fn collection_changes(project: &Project) -> Result<Changes, String> {
    let listed = listed_collections(project)?;
    let planned = project.planned_qmd().map_err(|e| e.to_string())?;
    let missing = planned.roots.keys().filter(|n| !listed.contains_key(*n));
    let mut changes = Changes {
        missing: missing.cloned().collect(),
        ..Changes::default()
    };
    let named = project.config.qmd.index.is_some();
    let exclusions = project.exclusions().map_err(|e| e.to_string())?;
    for (name, root) in &planned.roots {
        if named && listed.contains_key(name) {
            continue;
        }
        let wanted = exclusions.note_mask(root);
        if let Some(levels) = wanted.levels {
            changes.stopped_short.push((name.clone(), levels));
        }
        let mask = listed.get(name).and_then(Option::as_ref);
        if mask.is_some_and(|mask| *mask != wanted.glob) {
            changes.narrowing.push(name.clone());
        }
    }
    if named {
        return Ok(changes);
    }
    let barred = project.config.qmd.roots.keys();
    let barred = barred.filter(|name| !planned.roots.contains_key(*name));
    changes.barred = barred
        .filter(|n| listed.contains_key(*n))
        .cloned()
        .collect();
    let in_plan =
        |name: &String| planned.roots.contains_key(name) || planned.collections.contains(name);
    let left = listed.keys().filter(|name| !in_plan(name));
    let left = left.filter(|name| !changes.barred.contains(*name));
    changes.leftover = left.cloned().collect();
    Ok(changes)
}

/// Each collection in qmd, with its mask if `qmd collection list` shows it.
fn listed_collections(project: &Project) -> Result<BTreeMap<String, Option<String>>, String> {
    let output = run(project, &["collection", "list"])?;
    if !output.status.success() {
        return Err(failure(&output));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut listed = BTreeMap::new();
    let mut current = None;
    for line in stdout.lines() {
        if let Some(name) = listed_name(line) {
            listed.insert(name.to_string(), None);
            current = Some(name);
        } else if let (Some(name), Some(mask)) = (current, listed_mask(line)) {
            listed.insert(name.to_string(), Some(mask.to_string()));
        }
    }
    Ok(listed)
}

/// The name in a `name (qmd://name/)` line of `qmd collection list`.
fn listed_name(line: &str) -> Option<&str> {
    line.split_once(" (qmd://").map(|(name, _)| name)
}

/// The mask in a `  Pattern:  mask` line of `qmd collection list`.
fn listed_mask(line: &str) -> Option<&str> {
    line.trim_start().strip_prefix("Pattern:").map(str::trim)
}

/// Records every scope's collection in `kbx.toml` and brings qmd in line with
/// it, returning what that took. Safe to run again. One collection failing
/// doesn't stop the rest; see [`Changes::failed`]. A collection is removed
/// before `kbx.toml` forgets it, so a failure leaves it there to try again.
pub fn set_up_collections(project: &mut Project) -> Result<Changes, String> {
    let mut changes = collection_changes(project)?;
    let planned = project.planned_qmd().map_err(|e| e.to_string())?;
    let exclusions = project.exclusions().map_err(|e| e.to_string())?;
    let mut failed = Vec::new();
    attempt(&mut changes.barred, &mut failed, |name| {
        remove_collection(project, name)
    });
    attempt(&mut changes.leftover, &mut failed, |name| {
        remove_collection(project, name)
    });
    if failed.is_empty() {
        project.record_collections().map_err(|e| e.to_string())?;
    }
    let project = &*project;
    attempt(&mut changes.missing, &mut failed, |name| {
        add_collection(project, &exclusions, name, &planned.roots[name]).map(|_| ())
    });
    attempt(&mut changes.narrowing, &mut failed, |name| {
        let replacement = replacement_name(name, &planned.roots);
        replace_collection(
            project,
            &exclusions,
            name,
            &replacement,
            &planned.roots[name],
        )
    });
    changes.failed = failed;
    Ok(changes)
}

/// Runs `step` on each of `names`, moving those it fails on to `failed`.
fn attempt(
    names: &mut Vec<String>,
    failed: &mut Vec<(String, String)>,
    mut step: impl FnMut(&str) -> Result<(), String>,
) {
    names.retain(|name| match step(name) {
        Ok(()) => true,
        Err(error) => {
            failed.push((name.clone(), error));
            false
        }
    });
}

fn remove_collection(project: &Project, name: &str) -> Result<(), String> {
    let output = run(project, &["collection", "remove", name])?;
    if output.status.success() {
        return Ok(());
    }
    Err(failure(&output))
}

/// Returns whether this run added it. qmd records a collection before it reads
/// the folder, so one that fails is taken out again. Left there, it would pass
/// for a collection with its notes.
fn add_collection(
    project: &Project,
    exclusions: &Exclusions,
    name: &str,
    root: &str,
) -> Result<bool, String> {
    let mask = exclusions.note_glob(root);
    let folder = project.vault.join(root);
    let folder = canonical_path(&folder).unwrap_or(folder);
    let folder = folder.to_string_lossy();
    let args = [
        "collection",
        "add",
        &folder,
        "--name",
        name,
        "--mask",
        &mask,
    ];
    let output = run(project, &args)?;
    // Another run got there first, which is what was wanted.
    let exists = String::from_utf8_lossy(&output.stderr).contains("already exists.");
    if output.status.success() || exists {
        return Ok(!exists);
    }
    let _ = remove_collection(project, name);
    // qmd reads the folder's notes as it adds it.
    Err(reading_failure("collection add", &output))
}

/// The name to read a replacement of `name` under, which no planned collection
/// has. It keeps the ending, so that one left behind is known for what it is.
fn replacement_name(name: &str, planned: &BTreeMap<String, String>) -> String {
    let mut replacement = format!("{name}{REPLACEMENT}");
    while planned.contains_key(&replacement) {
        replacement.push_str(REPLACEMENT);
    }
    replacement
}

/// Makes a collection again with the mask it should have now. qmd has no way to
/// change a mask or to add over a name, so the new one is read under another
/// name, and until that has worked the old one isn't touched. One already
/// there isn't this run's, so nothing says it has the right notes.
fn replace_collection(
    project: &Project,
    exclusions: &Exclusions,
    name: &str,
    replacement: &str,
    root: &str,
) -> Result<(), String> {
    if !add_collection(project, exclusions, replacement, root)? {
        return Err(format!("{replacement} is already in qmd"));
    }
    if let Err(error) = remove_collection(project, name) {
        let _ = remove_collection(project, replacement);
        return Err(error);
    }
    let output = run(project, &["collection", "rename", replacement, name])?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!("left as {replacement}: {}", failure(&output)))
}

/// What `qmd status` says that kbx has a use for.
pub struct Status {
    /// The lines naming the models, the same in qmd 1 and 2.
    pub models: String,
    /// The lines counting the index's files and vectors.
    pub index: String,
    /// Those counts, if they could be read.
    counts: Option<Counts>,
}

/// What the `Total:`, `Vectors:` and `Pending:` lines say. No `Pending:` line
/// means that nothing is waiting.
#[derive(Clone, Copy)]
struct Counts {
    documents: usize,
    /// Chunks, of which a document can have several.
    vectors: usize,
    /// Documents with no vector.
    pending: usize,
}

impl Status {
    /// What's left to embed, if qmd says. It counts documents, not chunks, so
    /// those come from the documents embedded so far, or else from `measured`
    /// (average chunks per unique indexed note in the vault's searched folders,
    /// with the number of unique indexed notes it came from), falling back to
    /// [`CHUNKS_PER_DOCUMENT`].
    pub fn backlog(&self, measured: Option<(f64, usize)>) -> Option<Backlog> {
        let Counts {
            documents,
            vectors,
            pending,
        } = self.counts?;
        let embedded = documents.saturating_sub(pending);
        let per_document = match (vectors, embedded) {
            (v, e) if v > 0 && e > 0 => v as f64 / e as f64,
            _ => match measured {
                Some((avg, population))
                    if population > 0 && population.saturating_mul(10) >= documents =>
                {
                    avg
                }
                _ => CHUNKS_PER_DOCUMENT,
            },
        };
        let chunks = pending as f64 * per_document;
        Some(Backlog {
            count: pending,
            unit: DOCUMENTS,
            chunks: Some(chunks.round() as usize),
            seconds: chunks / CHUNKS_PER_SECOND,
        })
    }

    pub fn coverage(&self) -> Option<Coverage> {
        let counts = self.counts?;
        // qmd deduplicates content hashes, so Pending can be lower than Total
        // even when no vectors exist at all.
        let embedded = match counts.vectors {
            0 => 0,
            _ => counts.documents.saturating_sub(counts.pending),
        };
        Some(Coverage {
            embedded,
            total: counts.documents,
            unit: DOCUMENTS,
        })
    }

    /// Whether qmd holds any vector chunks at all. `None` when `qmd status`
    /// did not report index counts.
    pub fn has_vectors(&self) -> Option<bool> {
        self.counts.map(|counts| counts.vectors > 0)
    }
}

/// The number that follows `label` in `stdout`.
fn count_after(stdout: &str, label: &str) -> Option<usize> {
    let (_, rest) = stdout.split_once(label)?;
    let rest = rest.trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    rest[..end].parse().ok()
}

fn counts(stdout: &str) -> Option<Counts> {
    Some(Counts {
        documents: count_after(stdout, "Total:")?,
        vectors: count_after(stdout, "Vectors:")?,
        pending: count_after(stdout, "Pending:").unwrap_or(0),
    })
}

/// `None` if qmd doesn't say which models it uses, and with no way to tell
/// when they change, nothing it finds can be kept.
pub fn status(project: &Project) -> Option<Status> {
    let output = run(project, &["status"]).ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines = |labels: &[&str]| {
        let wanted = |line: &&str| labels.iter().any(|label| line.contains(label));
        let lines: Vec<&str> = stdout.lines().filter(wanted).map(str::trim).collect();
        lines.join("\n")
    };
    let models = lines(&["Embedding:", "Reranking:", "Generation:"]);
    let index = lines(&["Total:", "Vectors:", "Pending:"]);
    (!models.is_empty()).then_some(Status {
        models,
        index,
        counts: counts(&stdout),
    })
}

/// Brings the vault's own index up to the text of the notes on disk.
pub fn update(project: &Project) -> Result<(), String> {
    refresh(project, "update")
}

/// Embeds what `update` found: `qmd query` finds neighbours by their vectors,
/// so a note with none can only be found by its words.
pub fn embed(project: &Project) -> Result<(), String> {
    refresh(project, "embed")
}

/// How to do what [`embed`] does, on its own or from `kbx`.
pub fn embed_by_hand(project: &Project) -> String {
    let bin = &project.config.qmd.bin;
    let index = project.qmd_index();
    format!("`kbx suggest --embed wait`, or `{bin} --index {index} embed`")
}

/// Both steps work on a whole index, which is why a named index, perhaps
/// shared with much else, is left alone.
fn refresh(project: &Project, step: &str) -> Result<(), String> {
    if project.config.qmd.index.is_some() {
        return Ok(());
    }
    info!("running qmd {step}");
    let output = run(project, &[step])?;
    if !output.status.success() {
        return Err(reading_failure(step, &output));
    }
    Ok(())
}

/// Measures the average number of qmd chunks per unique indexed note inside the
/// vault's searched folders, returning `(chunks_per_document, unique_notes)`.
/// Used when qmd has `Vectors: 0` so `--embed auto` estimates chunks from the
/// vault's actual note sizes instead of a flat constant.
pub fn estimate_chunks_per_document(project: &Project, graph: &Graph) -> Option<(f64, usize)> {
    let exclusions = project.exclusions().ok()?;
    let roots = project.searched(&exclusions);
    let folders: Vec<PathBuf> = roots
        .values()
        .map(|root| {
            Path::new(root)
                .components()
                .filter(|part| matches!(part, Component::Normal(_)))
                .collect()
        })
        .collect();

    let mut statement = graph
        .connection()
        .prepare("SELECT content_hash, path FROM files ORDER BY path")
        .ok()?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .ok()?;

    let mut seen_hashes = HashSet::new();
    let mut paths = Vec::new();
    for row in rows.flatten() {
        let (hash, path) = row;
        if !folders.is_empty()
            && !folders
                .iter()
                .any(|root| Path::new(&path).starts_with(root))
        {
            continue;
        }
        if seen_hashes.insert(hash) {
            paths.push(path);
        }
    }
    let population = paths.len();
    if population == 0 {
        return None;
    }

    let mut total_chunks = 0usize;
    let mut non_empty = 0usize;
    let sample_count = population.min(CHUNK_SAMPLE_CAP);
    for idx in 0..sample_count {
        let pos = if sample_count == population {
            idx
        } else {
            idx * population / sample_count
        };
        let Ok(text) = fs::read_to_string(project.vault.join(&paths[pos])) else {
            continue;
        };
        let chunks = estimate_doc_chunks(&text);
        if chunks > 0 {
            total_chunks += chunks;
            non_empty += 1;
        }
    }
    if non_empty == 0 {
        return None;
    }
    Some((total_chunks as f64 / non_empty as f64, population))
}

/// Estimates how many vector chunks `qmd embed` will produce for one markdown
/// document, following `@tobilu/qmd`'s `chunkDocumentByTokens` algorithm
/// (900-token chunks, 15% overlap, 200-token markdown breakpoint window, initial
/// 3 chars/token char-space pass followed by token-limit re-splitting).
pub fn estimate_doc_chunks(content: &str) -> usize {
    if content.trim().is_empty() {
        return 0;
    }
    let char_offsets: Vec<usize> = content.char_indices().map(|(b, _)| b).collect();
    let total_chars = char_offsets.len();
    if total_chars <= QMD_MAX_CHARS {
        return sub_chunks_for_token_limit(content);
    }

    let (break_points, code_fences) = scan_break_points(content, &char_offsets);
    let mut total = 0usize;
    let mut char_pos = 0usize;
    while char_pos < total_chars {
        let target_end = (char_pos + QMD_MAX_CHARS).min(total_chars);
        let mut end_pos = target_end;
        if end_pos < total_chars {
            let best = find_best_cutoff(&break_points, target_end, QMD_WINDOW_CHARS, &code_fences);
            if best > char_pos && best <= target_end {
                end_pos = best;
            }
        }
        if end_pos <= char_pos {
            end_pos = target_end;
        }
        let start_byte = char_offsets[char_pos];
        let end_byte = if end_pos >= total_chars {
            content.len()
        } else {
            char_offsets[end_pos]
        };
        total += sub_chunks_for_token_limit(&content[start_byte..end_byte]);
        if end_pos >= total_chars {
            break;
        }
        let next_pos = end_pos.saturating_sub(QMD_OVERLAP_CHARS);
        char_pos = if next_pos <= char_pos {
            end_pos
        } else {
            next_pos
        };
    }
    total.max(1)
}

#[derive(Clone, Copy)]
struct BreakPoint {
    pos: usize,
    score: f64,
}

fn scan_break_points(
    content: &str,
    char_offsets: &[usize],
) -> (Vec<BreakPoint>, Vec<(usize, usize)>) {
    let mut points = Vec::new();
    let mut fences = Vec::new();
    let mut in_fence = false;
    let mut fence_start = 0usize;

    for (cpos, &bpos) in char_offsets.iter().enumerate() {
        if content.as_bytes()[bpos] != b'\n' {
            continue;
        }
        let rest = &content[bpos + 1..];
        if rest.starts_with("```") {
            if !in_fence {
                fence_start = cpos;
                in_fence = true;
            } else {
                fences.push((fence_start, cpos + 4));
                in_fence = false;
            }
        }
        let score = break_score(rest);
        points.push(BreakPoint { pos: cpos, score });
    }
    if in_fence {
        fences.push((fence_start, char_offsets.len()));
    }
    (points, fences)
}

fn break_score(after_newline: &str) -> f64 {
    let bytes = after_newline.as_bytes();
    if bytes.is_empty() {
        return 1.0;
    }
    if bytes[0] == b'#' {
        let hashes = bytes.iter().take_while(|&&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            return (110 - 10 * hashes) as f64;
        }
    }
    if after_newline.starts_with("```") {
        return 80.0;
    }
    if (after_newline.starts_with("---")
        || after_newline.starts_with("***")
        || after_newline.starts_with("___"))
        && let Some(tail) = after_newline.get(3..)
        && tail
            .bytes()
            .take_while(|&b| b != b'\n')
            .all(|b| b == b' ' || b == b'\t' || b == b'\r')
        && tail.contains('\n')
    {
        return 60.0;
    }
    if bytes[0] == b'\n' {
        return 20.0;
    }
    if (bytes[0] == b'-' || bytes[0] == b'*')
        && bytes.get(1).is_some_and(|b| b.is_ascii_whitespace())
    {
        return 5.0;
    }
    if bytes[0].is_ascii_digit() {
        let digits = bytes.iter().take_while(|&&b| b.is_ascii_digit()).count();
        if bytes.get(digits) == Some(&b'.')
            && bytes
                .get(digits + 1)
                .is_some_and(|b| b.is_ascii_whitespace())
        {
            return 5.0;
        }
    }
    1.0
}

fn find_best_cutoff(
    points: &[BreakPoint],
    target: usize,
    window: usize,
    fences: &[(usize, usize)],
) -> usize {
    let window_start = target.saturating_sub(window);
    let start_idx = points.partition_point(|bp| bp.pos < window_start);
    let mut best_score = -1.0_f64;
    let mut best_pos = target;
    let w = window.max(1) as f64;

    for bp in &points[start_idx..] {
        if bp.pos > target {
            break;
        }
        if fences
            .iter()
            .any(|&(start, end)| bp.pos > start && bp.pos < end)
        {
            continue;
        }
        let dist = (target - bp.pos) as f64;
        let normalized = dist / w;
        let final_score = bp.score * (1.0 - normalized * normalized * 0.7);
        if final_score > best_score {
            best_score = final_score;
            best_pos = bp.pos;
        }
    }
    best_pos
}

/// Estimates how many final chunks `qmd`'s `pushChunkWithinTokenLimit` produces
/// for a single character-space chunk. Gemma / SentencePiece splits individual
/// digits and heavy punctuation/YAML/UUID syntax into far more tokens than
/// English prose, causing chunks under 2,700 chars to exceed 900 tokens and
/// re-split.
fn sub_chunks_for_token_limit(chunk: &str) -> usize {
    let est_tokens = estimate_gemma_tokens(chunk);
    if est_tokens <= QMD_CHUNK_TOKENS {
        return 1;
    }
    // `pushChunkWithinTokenLimit` shrinks target size to `0.95 * maxTokens`
    // with ~15% overlap; effective stride per sub-chunk is ~0.81 * maxTokens.
    let effective_tokens = (QMD_CHUNK_TOKENS as f64) * 0.81;
    ((est_tokens as f64 - (QMD_CHUNK_TOKENS as f64 * 0.14)) / effective_tokens)
        .ceil()
        .max(2.0) as usize
}

/// Fast zero-dependency BPE token count approximation for Gemma / SentencePiece
/// (`embeddinggemma-300M`, where `split_digits = true` tokenizes every digit
/// individually).
fn estimate_gemma_tokens(text: &str) -> usize {
    let mut tokens = 0.0_f64;
    let mut word_len = 0usize;
    let flush_word = |word_len: &mut usize, tokens: &mut f64| {
        if *word_len > 0 {
            *tokens += ((*word_len as f64) / 4.8).ceil();
            *word_len = 0;
        }
    };
    for ch in text.chars() {
        if ch.is_ascii_alphabetic() {
            word_len += 1;
        } else {
            flush_word(&mut word_len, &mut tokens);
            if ch.is_ascii_digit() {
                // SentencePiece Gemma splits each digit into its own token.
                tokens += 1.0;
            } else if ch == '\n' {
                tokens += 1.0;
            } else if ch == ' ' || ch == '\t' || ch == '\r' {
                // Leading single space normally merges into the following word token.
            } else if ch.is_ascii() {
                tokens += 0.85;
            } else {
                tokens += 1.5;
            }
        }
    }
    flush_word(&mut word_len, &mut tokens);
    tokens.ceil() as usize
}

#[cfg(test)]
mod tests {
    use super::{Counts, Status, estimate_doc_chunks};

    fn status(documents: usize, vectors: usize, pending: usize) -> Status {
        Status {
            models: String::new(),
            index: String::new(),
            counts: Some(Counts {
                documents,
                vectors,
                pending,
            }),
        }
    }

    #[test]
    fn coverage_is_zero_when_vectors_is_zero_even_if_pending_is_below_total() {
        let status = status(4_864, 0, 4_624);
        let coverage = status.coverage().unwrap();
        assert_eq!(coverage.embedded, 0);
        assert_eq!(coverage.total, 4_864);
        assert_eq!(status.has_vectors(), Some(false));
    }

    #[test]
    fn coverage_counts_embedded_documents_when_vectors_exist() {
        let partial = status(80_000, 200_000, 40_000);
        let coverage = partial.coverage().unwrap();
        assert_eq!(coverage.embedded, 40_000);
        assert_eq!(coverage.total, 80_000);
        assert_eq!(partial.has_vectors(), Some(true));

        let full = status(1_061, 4_200, 0);
        let coverage = full.coverage().unwrap();
        assert_eq!(coverage.embedded, 1_061);
        assert_eq!(coverage.total, 1_061);
        assert_eq!(full.has_vectors(), Some(true));
    }

    #[test]
    fn estimate_doc_chunks_tracks_qmd_breakpoints_and_token_density() {
        assert_eq!(estimate_doc_chunks("   \n\t "), 0);
        assert_eq!(estimate_doc_chunks("# Short note\n\nJust a sentence.\n"), 1);

        // ~12 KB of prose with headings should split into ~5-7 chunks at 2,700 chars / 405 overlap.
        let mut prose = String::new();
        for i in 0..45 {
            prose.push_str(&format!("\n## Section {i}\n\n"));
            prose.push_str(
                "This paragraph describes an engineering design decision and its trade-offs in \
                 ordinary English prose so token density stays close to four characters per token. ",
            );
            prose.push_str(
                "Additional context keeps each section realistic without inflating digit counts.\n",
            );
        }
        let prose_chunks = estimate_doc_chunks(&prose);
        assert!(
            (4..=8).contains(&prose_chunks),
            "expected 4..=8 chunks for ~{} chars of prose, got {prose_chunks}",
            prose.len()
        );

        // Dense numeric/UUID text under 2,700 chars exceeds 900 Gemma tokens and re-splits.
        let dense_digits = "20260401-9876543210 ".repeat(110); // ~2,200 chars, ~1,980 digits
        assert!(dense_digits.len() < 2_700);
        assert!(
            estimate_doc_chunks(&dense_digits) >= 2,
            "digit-dense text under 2700 chars should re-split on token budget"
        );
    }

    #[test]
    fn backlog_uses_measured_vault_average_when_vectors_is_zero() {
        let cold = status(2_500, 0, 2_470);
        let measured = cold.backlog(Some((4.8, 2_450))).unwrap();
        assert_eq!(measured.chunks, Some((2_470.0_f64 * 4.8).round() as usize));

        // When the indexed vault is tiny relative to an external/mocked qmd index,
        // keep the fallback constant instead of extrapolating from 2 notes to 80,000.
        let external = status(80_000, 0, 80_000);
        let fallback = external.backlog(Some((1.0, 2))).unwrap();
        assert_eq!(fallback.chunks, Some((80_000.0_f64 * 3.2).round() as usize));
    }
}

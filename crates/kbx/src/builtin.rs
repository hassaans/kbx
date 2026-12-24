//! Running the built-in search engine for a vault. See `docs/search-engine.md`.

use std::env;
use std::error::Error;
use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};

use kbx_core::{Graph, Project};
use kbx_gen::{
    BertEmbedder, EmbedError, Embedder, Hit, MODEL, Query, Search, SearchError, SearchIndex,
};

use crate::embedding::{Backlog, Coverage, Embed, Engine};

/// Environment variable overriding `--embed-minutes`.
const EMBED_MINUTES_VAR: &str = "KBX_EMBED_MINUTES";

const SECTIONS: &str = "sections";

/// Stands in for an index a read-only run can't build.
struct Unbuilt;

impl Search for Unbuilt {
    fn search(&self, _: &Query<'_>, _: usize) -> Result<Vec<Hit>, SearchError> {
        let failure = "the search index isn't built yet; run `kbx suggest`";
        Err(SearchError::Failed(failure.to_string()))
    }
}

/// The engine, up to date with the graph unless `read_only`, and how much of
/// its index has vectors. The keywords always are; `embed` decides about the
/// vectors. A vault without the model still gets keyword results: this only
/// says so.
pub fn backend(
    project: &Project,
    graph: &Graph,
    searching: bool,
    read_only: bool,
    embed: Embed,
    embed_minutes: Option<f64>,
) -> Result<Engine, Box<dyn Error>> {
    let path = project.search_index();
    if read_only {
        return Ok(match SearchIndex::open_read_only(&path) {
            Some(index) => {
                let coverage = coverage(&index)?;
                (Box::new(index.searcher(graph, None)?), Some(coverage))
            }
            None => (Box::new(Unbuilt), None),
        });
    }
    if !searching {
        return Ok((Box::new(Unbuilt), None));
    }
    let index = SearchIndex::open(&path)?;
    index.sync(graph, &project.vault, None, &mut |_, _| {})?;
    let before = coverage(&index)?;
    let missing = before.total - before.embedded;
    let seconds = match missing {
        0 => 0.0,
        _ => index.unembedded_seconds(&MODEL.id())?,
    };
    let backlog = Backlog {
        count: missing,
        unit: SECTIONS,
        chunks: None,
        seconds,
    };
    let minutes_cap = embed_minutes.or_else(|| {
        env::var(EMBED_MINUTES_VAR)
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|m| m.is_finite() && *m > 0.0)
    });
    let capped_embed = minutes_cap.is_some() && !matches!(embed, Embed::Skip);
    let embedding = backlog.count > 0 && (capped_embed || embed.waits_for(Some(backlog.seconds)));
    if backlog.count > 0 {
        if let Some(mins) = minutes_cap
            && capped_embed
        {
            eprintln!(
                "note: embedding up to {mins:.1}m of {} {SECTIONS}; progress commits every 64 sections",
                backlog.count
            );
        } else {
            backlog.announce(embedding, "`kbx suggest --embed wait`");
        }
    }
    let embedder = match embedding {
        true => load_model().map_or_else(say_keywords_only, Some),
        false => None,
    };
    if let Some(model) = &embedder {
        let start = Instant::now();
        let deadline = minutes_cap
            .filter(|_| capped_embed)
            .map(|mins| start + Duration::from_secs_f64(mins * 60.0));
        let mut progress = Progress::new();
        let synced = index.sync_with_deadline(
            graph,
            &project.vault,
            Some(model.as_ref()),
            deadline,
            &mut |done, total| progress.report(done, total),
        )?;
        progress.finish();
        if deadline.is_some() && synced.unembedded > 0 {
            eprintln!(
                "note: embedded {} {SECTIONS} in {:.1}s ({} remaining; re-run with `--embed-minutes` to continue)",
                synced.embedded,
                start.elapsed().as_secs_f64(),
                synced.unembedded
            );
        }
    }
    let coverage = coverage(&index)?;
    Ok((Box::new(index.searcher(graph, embedder)?), Some(coverage)))
}

fn coverage(index: &SearchIndex) -> rusqlite::Result<Coverage> {
    let (embedded, total) = index.vectors(&MODEL.id())?;
    Ok(Coverage {
        embedded,
        total,
        unit: SECTIONS,
    })
}

/// Empties an index that the graph has no notes for any more, since what it
/// holds may be what was since excluded. Builds none. Refuses to wipe a large
/// vector cache when the vault root is unreadable or notes weren't explicitly
/// excluded, preventing transient `EPERM`/mount failures from destroying hours
/// of embeddings.
pub fn forget(
    project: &Project,
    graph: &Graph,
    excluded_dropped: bool,
) -> Result<(), Box<dyn Error>> {
    let path = project.search_index();
    if !path.is_file() {
        return Ok(());
    }
    if !excluded_dropped && std::fs::read_dir(&project.vault).is_err() {
        eprintln!("warning: vault root is unreadable; keeping existing search index intact");
        return Ok(());
    }
    let index = SearchIndex::open(&path)?;
    if !excluded_dropped {
        let (embedded, _) = index.vectors(&MODEL.id())?;
        if embedded >= 50 {
            eprintln!(
                "warning: graph is empty while search index holds {embedded} embedded sections; keeping vectors intact (re-index with `kbx index --full` to confirm)"
            );
            return Ok(());
        }
    }
    index.sync(graph, &project.vault, None, &mut |_, _| {})?;
    Ok(())
}

/// Brings the built-in FTS5 keyword index up to date with `graph` without ever
/// downloading or loading the embedding model.
pub fn sync_keywords(project: &Project, graph: &Graph) -> Result<kbx_gen::Synced, Box<dyn Error>> {
    project.ensure_state_dir()?;
    let path = project.search_index();
    let index = SearchIndex::open(&path)?;
    Ok(index.sync(graph, &project.vault, None, &mut |_, _| {})?)
}

/// Loads the local embedding model only if its weights are already present on
/// disk (never triggers a network download).
pub fn load_model_if_present() -> Result<Option<Box<dyn Embedder>>, EmbedError> {
    if !MODEL.is_present() {
        return Ok(None);
    }
    let dir = MODEL.fetch()?;
    Ok(Some(Box::new(BertEmbedder::load(&MODEL, &dir)?)))
}

/// Fetches (if needed) and loads the local embedding model quietly, without
/// stderr banners (intended for `kbx serve` and machine-readable commands).
pub fn load_model_quiet() -> Result<Box<dyn Embedder>, EmbedError> {
    let dir = MODEL.fetch()?;
    Ok(Box::new(BertEmbedder::load(&MODEL, &dir)?))
}

/// Returns `(embedded, total)` section vector counts for `project`'s built-in
/// search index without loading the embedding model.
pub fn vector_counts(project: &Project) -> Result<(usize, usize), Box<dyn Error>> {
    let path = project.search_index();
    let Some(index) = SearchIndex::open_read_only(&path) else {
        return Ok((0, 0));
    };
    Ok(index.vectors(&MODEL.id())?)
}

/// Embeds up to `max_seconds` of unembedded sections for `project`, committing
/// each 64-section batch atomically so incremental background runs resume cleanly.
pub fn embed_slice(
    project: &Project,
    graph: &Graph,
    embedder: &dyn Embedder,
    max_seconds: f64,
) -> Result<kbx_gen::Synced, Box<dyn Error>> {
    project.ensure_state_dir()?;
    let path = project.search_index();
    let index = SearchIndex::open(&path)?;
    let clamped = if max_seconds.is_finite() && max_seconds > 0.0 {
        max_seconds.min(300.0)
    } else {
        5.0
    };
    let deadline = Instant::now() + Duration::from_secs_f64(clamped);
    Ok(index.sync_with_deadline(
        graph,
        &project.vault,
        Some(embedder),
        Some(deadline),
        &mut |_, _| {},
    )?)
}

fn load_model() -> Result<Box<dyn Embedder>, EmbedError> {
    if !MODEL.is_present() {
        eprintln!(
            "downloading the embedding model ({}, {} MB), once",
            MODEL.repo, MODEL.megabytes
        );
    }
    let dir = MODEL.fetch()?;
    Ok(Box::new(BertEmbedder::load(&MODEL, &dir)?))
}

fn say_keywords_only(error: EmbedError) -> Option<Box<dyn Embedder>> {
    eprintln!("warning: searching by keyword alone, without vectors: {error}");
    eprintln!(
        "  `kbx suggest` tries again next time; see docs/search-engine.md to install the model by hand"
    );
    None
}

/// Says how far embedding has got, on a terminal, a line at a time.
struct Progress {
    shown: bool,
    terminal: bool,
}

impl Progress {
    fn new() -> Progress {
        Progress {
            shown: false,
            terminal: io::stderr().is_terminal(),
        }
    }

    fn report(&mut self, done: usize, total: usize) {
        if self.terminal {
            eprint!("\rembedding sections: {done} of {total}");
            let _ = io::stderr().flush();
            self.shown = true;
        }
    }

    fn finish(&self) {
        if self.shown {
            eprintln!();
        }
    }
}

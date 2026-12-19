use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};

use serde_yaml::Value;

use crate::index::slash_path;
use crate::link::Link;
use crate::note::{Note, extract_property_links};
use crate::ontology::{Ontology, RelationKey, ValueFormat};

/// A set of parsed notes that links resolve against.
#[derive(Debug, Clone)]
pub struct Vault {
    notes: Vec<Note>,
    resolver: Resolver,
    /// Skipped duplicate notes, kept solely so broken links targeting a skipped
    /// duplicate's path or name can be reported as pointing at a duplicate.
    skipped_resolver: Resolver,
    /// The notes claiming each id, winner first according to [`duplicate_rank`].
    holders: HashMap<String, Vec<usize>>,
}

/// Finds what a link target names, from ids, paths and aliases alone. The
/// index resolves stored links with this, without parsing the notes again.
#[derive(Debug, Clone, Default)]
pub struct Resolver {
    by_id: HashMap<String, BTreeSet<usize>>,
    by_filename: HashMap<String, BTreeSet<usize>>,
    by_alias: HashMap<String, BTreeSet<usize>>,
    /// Paths without `.md`, as written, under their last two components: any
    /// partial path ends with those, and storing every ending costs too much.
    by_tail: HashMap<String, Vec<(usize, String)>>,
}

/// Where a link landed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Resolved<'a> {
    /// The note the link points at.
    pub note: &'a Note,
    /// Which step matched.
    pub via: ResolvedVia,
}

/// Which step of the resolution order matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedVia {
    /// The target is the note's id, or the id followed by a slug
    /// (`{id}-tokens`), the shape §3 uses. The slug is ignored, so renaming
    /// the file doesn't break the link.
    Id,
    /// The target is the file's name, its vault path, or the end of that path
    /// from a folder boundary. Breaks on rename, so it's flagged
    /// [`FindingCode::LinkUnstable`].
    Filename,
    /// The target is one of the note's aliases.
    Alias,
}

/// A validation problem at a place in a note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// What kind of problem this is.
    pub code: FindingCode,
    /// The path of the note, as given to [`parse_note`](crate::parse_note).
    pub path: PathBuf,
    /// 1-based line.
    pub line: usize,
    /// A human-readable explanation.
    pub message: String,
}

/// The finding codes from §3 and §8, and three §3 has no rule for:
/// `rel.domain`, `note.invalid` and `id.duplicate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FindingCode {
    /// `type` isn't a class in the ontology.
    TypeUnknown,
    /// A key holds wikilinks but isn't a relation or inverse in the ontology,
    /// or a relation key holds something other than wikilinks.
    RelUnknown,
    /// A link's target has a class outside the relation's `range`.
    RelRange,
    /// The note's class is outside the `domain` of a relation it holds.
    RelDomain,
    /// A relation the note's class `requires` is missing or empty.
    SchemaGap,
    /// An `exclusive` relation has more than one target.
    RelCardinality,
    /// An `acyclic` relation forms a cycle or self-loop.
    RelCycle,
    /// Two relations declared `disjoint_with` hold between the same pair of notes.
    RelDisjoint,
    /// A link resolved by filename only, to a note with an id of its own. A
    /// note whose id comes from its path has nothing steadier to link by.
    LinkUnstable,
    /// A link resolved to no note, or to more than one.
    LinkUnresolved,
    /// A file can't be read as a note, so `kbx index` fails it and it has no
    /// rows.
    NoteInvalid,
    /// Several files claim one id. Live paths beat underscore folders and
    /// backup/archive/copy paths, with the lowest path breaking ties; the
    /// others answer to nothing.
    IdDuplicate,
}

/// How much a finding matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    /// Something is wrong, and `kbx lint` exits 1.
    Error,
    /// Worth fixing, but normal in a real vault, so it fails only under
    /// `kbx lint --strict`.
    Warning,
}

impl Severity {
    /// The severity as printed, such as `warning`.
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FindingCode {
    /// How much this code matters. Filename links are how most Obsidian vaults
    /// link, so `link.unstable` alone is a warning.
    pub fn severity(self) -> Severity {
        match self {
            FindingCode::LinkUnstable => Severity::Warning,
            _ => Severity::Error,
        }
    }

    /// The code as printed, such as `rel.range`.
    pub fn as_str(self) -> &'static str {
        match self {
            FindingCode::TypeUnknown => "type.unknown",
            FindingCode::RelUnknown => "rel.unknown",
            FindingCode::RelRange => "rel.range",
            FindingCode::RelDomain => "rel.domain",
            FindingCode::SchemaGap => "schema.gap",
            FindingCode::RelCardinality => "rel.cardinality",
            FindingCode::RelCycle => "rel.cycle",
            FindingCode::RelDisjoint => "rel.disjoint",
            FindingCode::LinkUnstable => "link.unstable",
            FindingCode::LinkUnresolved => "link.unresolved",
            FindingCode::NoteInvalid => "note.invalid",
            FindingCode::IdDuplicate => "id.duplicate",
        }
    }
}

impl fmt::Display for FindingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Resolver {
    /// Registers a note under `index`, the caller's handle for it.
    pub fn add<S: AsRef<str>>(
        &mut self,
        index: usize,
        id: &str,
        path: &Path,
        aliases: impl IntoIterator<Item = S>,
    ) {
        self.by_id.entry(id.to_string()).or_default().insert(index);
        for name in filename_keys(path) {
            self.by_filename.entry(name).or_default().insert(index);
        }
        for alias in aliases {
            self.by_alias
                .entry(alias.as_ref().to_lowercase())
                .or_default()
                .insert(index);
        }
        let stored = path_key(&path.to_string_lossy());
        if let Some(tail) = tail(&stored) {
            let notes = self.by_tail.entry(tail.to_string()).or_default();
            notes.push((index, stored));
        }
    }

    /// Resolves by id first, then by filename, then by alias, then by partial
    /// path; filename and alias ignore case, as Obsidian does, and a partial
    /// path keeps it. The first step that matches decides, so a target is
    /// `None` if that step matches several notes.
    pub fn resolve(&self, target: &str) -> Option<(usize, ResolvedVia)> {
        let (matches, via) = self.matches(target)?;
        match matches[..] {
            [index] => Some((index, via)),
            _ => None,
        }
    }

    /// How many notes the deciding step of [`Resolver::resolve`] matches.
    pub fn match_count(&self, target: &str) -> usize {
        self.matches(target).map_or(0, |(matches, _)| matches.len())
    }

    /// What the first step to match anything found.
    fn matches(&self, target: &str) -> Option<(Vec<usize>, ResolvedVia)> {
        let id_prefix = target.split_once('-').map_or(target, |(id, _)| id);
        let name = normalize_name(target);
        let steps = [
            (self.by_id.get(target), ResolvedVia::Id),
            (self.by_id.get(id_prefix), ResolvedVia::Id),
            (self.by_filename.get(&name), ResolvedVia::Filename),
            (
                self.by_alias.get(&target.to_lowercase()),
                ResolvedVia::Alias,
            ),
        ];
        let found = steps.into_iter().find_map(|(hit, via)| Some((hit?, via)));
        if let Some((matches, via)) = found {
            return Some((matches.iter().copied().collect(), via));
        }
        let matches = self.path_endings(target);
        (!matches.is_empty()).then_some((matches, ResolvedVia::Filename))
    }

    /// The notes whose path ends with `target` at a folder boundary, which is
    /// how Obsidian reads a link with a folder in it. A full path never gets
    /// here, so the `/` before the target is always there to match.
    fn path_endings(&self, target: &str) -> Vec<usize> {
        let target = path_key(target);
        let Some(notes) = tail(&target).and_then(|tail| self.by_tail.get(tail)) else {
            return Vec::new();
        };
        let ending = format!("/{target}");
        let found = notes.iter().filter(|(_, path)| path.ends_with(&ending));
        found.map(|(index, _)| *index).collect()
    }
}

impl Vault {
    /// Indexes `notes` by id, filename and alias. Links to a name several
    /// notes share don't resolve. Of notes that share an id, only the winner
    /// chosen by [`duplicate_rank`] (live paths before underscore folders and
    /// backup/archive/copy paths, then lowest path) is registered, by id or
    /// any other name: `kbx index` gives the others no rows, and the two must
    /// agree on where a link goes.
    pub fn new(notes: Vec<Note>) -> Vault {
        let mut holders: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, note) in notes.iter().enumerate() {
            holders.entry(note.id.clone()).or_default().push(index);
        }
        let mut resolver = Resolver::default();
        let mut skipped_resolver = Resolver::default();
        for indexes in holders.values_mut() {
            // As strings, like the index: `Path` order puts `a/x` before `a-b/x`.
            indexes.sort_by(|&a, &b| {
                let pa = slash_path(&notes[a].path);
                let pb = slash_path(&notes[b].path);
                duplicate_rank(&pa).cmp(&duplicate_rank(&pb))
            });
            let note = &notes[indexes[0]];
            resolver.add(indexes[0], &note.id, &note.path, &note.aliases);
            for &skipped_index in &indexes[1..] {
                let skipped = &notes[skipped_index];
                skipped_resolver.add(skipped_index, &skipped.id, &skipped.path, &skipped.aliases);
            }
        }
        Vault {
            notes,
            resolver,
            skipped_resolver,
            holders,
        }
    }

    /// The notes, in the order given to [`Vault::new`].
    pub fn notes(&self) -> &[Note] {
        &self.notes
    }

    /// Resolves a link as [`Resolver::resolve`] does.
    pub fn resolve(&self, link: &Link) -> Option<Resolved<'_>> {
        let (index, via) = self.resolver.resolve(&link.target)?;
        Some(Resolved {
            note: &self.notes[index],
            via,
        })
    }

    /// Validates every note, ordered by path and then line.
    pub fn validate(&self, ontology: &Ontology) -> Vec<Finding> {
        let constraints = self.constraint_graph(ontology);
        let mut findings: Vec<Finding> = self
            .notes
            .iter()
            .flat_map(|note| {
                self.validate_note_with_constraints(
                    note,
                    ontology,
                    &HashSet::new(),
                    constraints.as_ref(),
                )
            })
            .collect();
        findings.sort_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
        findings
    }

    /// Validates one note against the whole vault. §8 reports
    /// `link.unresolved` only on files the author changed, so `kbx lint` calls
    /// this on those alone.
    pub fn validate_note(&self, note: &Note, ontology: &Ontology) -> Vec<Finding> {
        let constraints = self.constraint_graph(ontology);
        self.validate_note_with_constraints(note, ontology, &HashSet::new(), constraints.as_ref())
    }

    /// Builds the vault-wide directed/pair edge index needed for `acyclic` and
    /// `disjoint_with` checks once across all notes. Returns `None` when the
    /// ontology defines neither constraint.
    pub(crate) fn constraint_graph(&self, ontology: &Ontology) -> Option<ConstraintGraph> {
        if !ontology.has_graph_constraints() {
            return None;
        }
        let mut acyclic_adj: HashMap<String, HashMap<String, BTreeSet<String>>> = HashMap::new();
        let mut pair_rels: HashMap<(String, String), BTreeSet<String>> = HashMap::new();

        for (index, note) in self.notes.iter().enumerate() {
            // Only winning holders participate in graph edges, matching `kbx index`.
            if self.holders.get(&note.id).and_then(|h| h.first()).copied() != Some(index) {
                continue;
            }
            for (rel_key, links) in note_relation_links(note, ontology) {
                let needs_acyclic = rel_key.relation.acyclic;
                let needs_disjoint = !rel_key.relation.disjoint_with.is_empty()
                    || ontology
                        .relations
                        .values()
                        .any(|r| r.disjoint_with.iter().any(|d| d == rel_key.name));
                if !needs_acyclic && !needs_disjoint {
                    continue;
                }
                for link in links {
                    let Some(resolved) = self.resolve(&link) else {
                        continue;
                    };
                    let (src, dst) = if rel_key.inverted {
                        (&resolved.note.id, &note.id)
                    } else {
                        (&note.id, &resolved.note.id)
                    };
                    if needs_acyclic {
                        acyclic_adj
                            .entry(rel_key.name.to_string())
                            .or_default()
                            .entry(src.clone())
                            .or_default()
                            .insert(dst.clone());
                    }
                    if needs_disjoint {
                        let pair = if src <= dst {
                            (src.clone(), dst.clone())
                        } else {
                            (dst.clone(), src.clone())
                        };
                        pair_rels
                            .entry(pair)
                            .or_default()
                            .insert(rel_key.name.to_string());
                    }
                }
            }
        }
        Some(ConstraintGraph {
            acyclic_adj,
            pair_rels,
        })
    }

    /// [`Vault::validate_note`], with `held` the `(id, key)` pairs kept in the
    /// database rather than in the note and precomputed `constraints`.
    pub(crate) fn validate_note_with_constraints(
        &self,
        note: &Note,
        ontology: &Ontology,
        held: &HashSet<(String, String)>,
        constraints: Option<&ConstraintGraph>,
    ) -> Vec<Finding> {
        let mut found = Vec::new();
        let mut report = |code, line, message| {
            found.push(Finding {
                code,
                path: note.path.clone(),
                line,
                message,
            });
        };

        if let Some(message) = self.duplicate_message(note) {
            report(FindingCode::IdDuplicate, note.id_line, message);
        }

        let resolved_class = ontology.resolve_class(&note.class);
        if resolved_class.is_none() {
            let origin = if note.inferred.class { "default " } else { "" };
            let class = &note.class;
            let message = format!("{origin}type `{class}` is not a class in the ontology");
            report(FindingCode::TypeUnknown, note.class_line, message);
        }

        // Track canonical relation keys satisfied by any frontmatter relation or
        // valid plain-ID/source_key property on this note, plus targets per
        // exclusive canonical relation.
        let mut satisfied: HashSet<&str> = HashSet::new();
        let mut exclusive_targets: HashMap<&str, (usize, String, BTreeSet<String>)> =
            HashMap::new();

        for entry in &note.relations {
            let relation = ontology.lookup(&entry.key);
            if relation.is_none() {
                let message = format!("`{}` is not a relation in the ontology", entry.key);
                report(FindingCode::RelUnknown, entry.line, message);
            }
            if let Some(relation) = relation
                && relation.relation.value_format == ValueFormat::Id
            {
                let message = format!(
                    "`{}` expects plain ids (`value_format: id`), not wikilinks",
                    entry.key
                );
                report(FindingCode::RelUnknown, entry.line, message);
                continue;
            }
            if let Some(relation) = relation {
                satisfied.insert(relation.name);
                if relation.inverted {
                    satisfied.insert(entry.key.as_str());
                }
            }
            // A note of unknown class already has its own type.unknown.
            if let Some(relation) = relation
                && let Some(class) = resolved_class
                && !ontology.admits(relation.domain(), class)
            {
                let message = format!("{} is outside the domain of `{}`", note.class, entry.key);
                report(FindingCode::RelDomain, entry.line, message);
            }
            let mut targets = BTreeSet::new();
            for link in &entry.links {
                targets.insert(self.check_link(link, relation, ontology, &mut report));
            }
            if let Some(relation) = relation.filter(|r| r.exclusive()) {
                let slot = exclusive_targets
                    .entry(relation.name)
                    .or_insert_with(|| (entry.line, entry.key.clone(), BTreeSet::new()));
                slot.2.extend(targets);
            }
        }

        for property in &note.properties {
            let empty = match &property.value {
                Value::Null => true,
                Value::Sequence(items) => items.is_empty(),
                Value::String(text) => text.trim().is_empty(),
                _ => false,
            };
            let Some(relation) = ontology.lookup(&property.key) else {
                continue;
            };
            if empty {
                continue;
            }
            match extract_property_links(
                &property.value,
                property.line,
                relation.relation.value_format,
            ) {
                Some(links) => {
                    satisfied.insert(relation.name);
                    if relation.inverted {
                        satisfied.insert(property.key.as_str());
                    }
                    if let Some(class) = resolved_class
                        && !ontology.admits(relation.domain(), class)
                    {
                        let message =
                            format!("{} is outside the domain of `{}`", note.class, property.key);
                        report(FindingCode::RelDomain, property.line, message);
                    }
                    let mut targets = BTreeSet::new();
                    for link in &links {
                        targets.insert(self.check_link(
                            link,
                            Some(relation),
                            ontology,
                            &mut report,
                        ));
                    }
                    if relation.exclusive() {
                        let slot = exclusive_targets.entry(relation.name).or_insert_with(|| {
                            (property.line, property.key.clone(), BTreeSet::new())
                        });
                        slot.2.extend(targets);
                    }
                }
                None => {
                    let expected = match relation.relation.value_format {
                        ValueFormat::Wikilink => "a list of quoted wikilinks",
                        ValueFormat::Id => "a plain id or list of ids",
                        ValueFormat::Any => "a wikilink, plain id, or list of them",
                    };
                    let message = format!("`{}` must be {expected}", property.key);
                    report(FindingCode::RelUnknown, property.line, message);
                }
            }
        }

        for (_, (line, key, targets)) in exclusive_targets {
            if targets.len() > 1 {
                let message = format!("`{key}` allows only one target");
                report(FindingCode::RelCardinality, line, message);
            }
        }

        if let Some(canonical_class) = resolved_class {
            for key in ontology.required_relations(canonical_class) {
                let canonical_req = ontology
                    .lookup(key)
                    .map_or(key, |r| if r.inverted { key } else { r.name });
                let in_database = held.contains(&(note.id.clone(), key.to_string()))
                    || held.contains(&(note.id.clone(), canonical_req.to_string()));
                if !satisfied.contains(canonical_req) && !satisfied.contains(key) && !in_database {
                    let message = format!("{} requires `{key}`", note.class);
                    report(FindingCode::SchemaGap, note.class_line, message);
                }
            }
        }

        for link in note.mentions() {
            self.check_link(link, None, ontology, &mut report);
        }

        if let Some(constraints) = constraints {
            self.check_graph_constraints(note, ontology, constraints, &mut report);
        }
        found
    }

    /// Checks `acyclic` and `disjoint_with` constraints for the resolved
    /// frontmatter relations stated on `note`.
    fn check_graph_constraints(
        &self,
        note: &Note,
        ontology: &Ontology,
        constraints: &ConstraintGraph,
        report: &mut impl FnMut(FindingCode, usize, String),
    ) {
        let mut reported_cycles: HashSet<(&str, String)> = HashSet::new();
        let mut reported_disjoint: HashSet<(&str, String, String)> = HashSet::new();
        for (rel_key, links) in note_relation_links(note, ontology) {
            for link in links {
                let Some(resolved) = self.resolve(&link) else {
                    continue;
                };
                let (src, dst) = if rel_key.inverted {
                    (&resolved.note.id, &note.id)
                } else {
                    (&note.id, &resolved.note.id)
                };
                if rel_key.relation.acyclic
                    && reported_cycles.insert((rel_key.name, format!("{src}->{dst}")))
                    && let Some(cycle) = constraints.cycle_through(rel_key.name, src, dst)
                {
                    let message =
                        format!("`{}` forms a cycle: {}", rel_key.name, cycle.join(" -> "));
                    report(FindingCode::RelCycle, link.line, message);
                }
                let pair = if src <= dst {
                    (src.clone(), dst.clone())
                } else {
                    (dst.clone(), src.clone())
                };
                if let Some(rels) = constraints.pair_rels.get(&pair) {
                    for other in rels {
                        if ontology.are_disjoint(rel_key.name, other)
                            && reported_disjoint.insert((
                                rel_key.name,
                                other.clone(),
                                resolved.note.id.clone(),
                            ))
                        {
                            let message = format!(
                                "`{}` is disjoint with `{other}` on {}",
                                rel_key.name, resolved.note.id
                            );
                            report(FindingCode::RelDisjoint, link.line, message);
                        }
                    }
                }
            }
        }
    }

    /// Says who else claims this note's id, if anyone does.
    fn duplicate_message(&self, note: &Note) -> Option<String> {
        let holders = self.holders.get(&note.id)?;
        if holders.len() < 2 {
            return None;
        }
        let kept = self.notes[holders[0]].path.display();
        let skipped: Vec<_> = holders[1..]
            .iter()
            .map(|&index| self.notes[index].path.display().to_string())
            .collect();
        let total = holders.len();
        Some(format!(
            "id `{}` is shared by {total} files (kept {kept}, skipped {})",
            note.id,
            skipped.join(", ")
        ))
    }

    /// Reports on one link and returns what it points at, so that spellings
    /// of the same note count as one target.
    fn check_link(
        &self,
        link: &Link,
        relation: Option<RelationKey<'_>>,
        ontology: &Ontology,
        report: &mut impl FnMut(FindingCode, usize, String),
    ) -> String {
        let Some(resolved) = self.resolve(link) else {
            let count = self.resolver.match_count(&link.target);
            let message = if count > 1 {
                format!(
                    "`{}` does not resolve to exactly one note: {count} notes match",
                    link.target
                )
            } else if let Some((matched, _)) = self.skipped_resolver.matches(&link.target) {
                self.skipped_link_message(&link.target, &matched)
            } else {
                format!("`{}` does not resolve to exactly one note", link.target)
            };
            report(FindingCode::LinkUnresolved, link.line, message);
            return link.target.clone();
        };
        if resolved.via == ResolvedVia::Filename && !resolved.note.inferred.id {
            let message = format!("`{}` links by filename, not id", link.target);
            report(FindingCode::LinkUnstable, link.line, message);
        }
        let class = &resolved.note.class;
        // A target of unknown class already has its own type.unknown.
        if let Some(relation) = relation
            && let Some(canonical) = ontology.resolve_class(class)
            && !ontology.admits(relation.range(), canonical)
        {
            let message = format!("{} is outside the range of `{}`", class, relation.name);
            report(FindingCode::RelRange, link.line, message);
        }
        resolved.note.id.clone()
    }

    /// Explains an unresolved link whose target matches one or more skipped
    /// duplicate files rather than missing files.
    fn skipped_link_message(&self, target: &str, matched: &[usize]) -> String {
        if let [index] = matched {
            let skipped = &self.notes[*index];
            let keeper = &self.notes[self.holders[&skipped.id][0]];
            return format!(
                "`{target}` points at {}, which was skipped as a duplicate of id `{}` (kept {})",
                skipped.path.display(),
                skipped.id,
                keeper.path.display()
            );
        }
        let first = &self.notes[matched[0]];
        if matched.iter().all(|&i| self.notes[i].id == first.id) {
            let keeper = &self.notes[self.holders[&first.id][0]];
            return format!(
                "`{target}` points at {} skipped duplicate files of id `{}` (kept {})",
                matched.len(),
                first.id,
                keeper.path.display()
            );
        }
        format!(
            "`{target}` points at {} files that were skipped as duplicate ids",
            matched.len()
        )
    }
}

/// Parent directory tokens that mark a backup, archive, or snapshot copy when
/// two notes claim the same `id`.
const BACKUP_DIR_TOKENS: &[&str] = &[
    "backup",
    "backups",
    "bak",
    "archive",
    "archives",
    "archived",
    "snapshot",
    "snapshots",
    "old",
    "trash",
    "quarantine",
    "rollback",
    "deprecated",
    "copies",
    "copy",
];

/// Ranks a vault-relative slash path when multiple files share the same `id`.
/// Lower ranks win:
/// - Tier 0: normal live note paths.
/// - Tier 1: paths inside an underscore- or dot-prefixed folder, or files
///   whose name starts with `_`.
/// - Tier 2: paths inside a backup/archive/snapshot/old/trash folder, or files
///   with a backup/copy suffix (such as `foo copy.md`, `foo 2.md`, `foo.bak.md`,
///   `foo_backup.md`, or conflicted-copy names).
///
/// Ties within a tier break by lexicographic slash-path order, matching SQLite.
pub(crate) fn duplicate_rank(path: &str) -> (u8, &str) {
    (duplicate_tier(path), path)
}

fn duplicate_tier(path: &str) -> u8 {
    let (dir, file) = match path.rsplit_once('/') {
        Some((dir, file)) => (Some(dir), file),
        None => (None, path),
    };
    let mut tier = 0u8;
    if let Some(dir) = dir {
        for segment in dir.split('/') {
            let lower = segment.to_ascii_lowercase();
            if lower
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|token| BACKUP_DIR_TOKENS.contains(&token))
            {
                return 2;
            }
            if segment.starts_with('_') || segment.starts_with('.') {
                tier = tier.max(1);
            }
        }
    }
    let stem = file
        .strip_suffix(".md")
        .or_else(|| file.strip_suffix(".MD"))
        .or_else(|| {
            let lower = file.to_ascii_lowercase();
            lower.ends_with(".md").then(|| &file[..file.len() - 3])
        })
        .unwrap_or(file);
    let lower_stem = stem.to_ascii_lowercase();
    if is_copy_stem(&lower_stem) {
        return 2;
    }
    if file.starts_with('_') {
        tier = tier.max(1);
    }
    tier
}

fn is_copy_stem(stem: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        ".bak",
        "_bak",
        "-bak",
        ".backup",
        "_backup",
        "-backup",
        ".copy",
        "_copy",
        "-copy",
        " copy",
        " (copy)",
        ".old",
        "_old",
        "-old",
        " conflicted copy",
        " (conflicted copy)",
    ];
    if SUFFIXES.iter().any(|suffix| stem.ends_with(suffix)) || stem.contains("conflicted copy") {
        return true;
    }
    if let Some((_, tail)) = stem.rsplit_once(" copy ")
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    if let Some(inner) = stem
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
        .map(|(_, digits)| digits)
        && !inner.is_empty()
        && inner.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    if let Some((_, tail)) = stem.rsplit_once(' ')
        && let Ok(n) = tail.parse::<u32>()
        && (2..=99).contains(&n)
    {
        return true;
    }
    false
}

/// Precomputed vault-wide adjacency/pair maps for `acyclic` and `disjoint_with`
/// validation.
pub(crate) struct ConstraintGraph {
    acyclic_adj: HashMap<String, HashMap<String, BTreeSet<String>>>,
    pair_rels: HashMap<(String, String), BTreeSet<String>>,
}

impl ConstraintGraph {
    /// If the directed edge `src -> dst` in `rel` closes a cycle (including a
    /// self-loop), returns the cycle's node ids from `src` back to `src`.
    fn cycle_through(&self, rel: &str, src: &str, dst: &str) -> Option<Vec<String>> {
        if src == dst {
            return Some(vec![src.to_string(), src.to_string()]);
        }
        let adj = self.acyclic_adj.get(rel)?;
        let mut queue = VecDeque::from([dst.to_string()]);
        let mut parent: HashMap<String, String> = HashMap::new();
        let mut seen = HashSet::from([dst.to_string()]);
        while let Some(node) = queue.pop_front() {
            let Some(nexts) = adj.get(&node) else {
                continue;
            };
            for next in nexts {
                if next == src {
                    let mut path = vec![src.to_string()];
                    let mut cursor = node.clone();
                    let mut rev = vec![cursor.clone()];
                    while let Some(prev) = parent.get(&cursor) {
                        rev.push(prev.clone());
                        cursor = prev.clone();
                    }
                    rev.reverse();
                    path.extend(rev);
                    path.push(src.to_string());
                    return Some(path);
                }
                if seen.insert(next.clone()) {
                    parent.insert(next.clone(), node.clone());
                    queue.push_back(next.clone());
                }
            }
        }
        None
    }
}

/// Yields `(RelationKey, Vec<Link>)` for every valid ontology relation stated
/// on `note`, whether via wikilinks (`note.relations`) or plain-ID adapters
/// (`note.properties`).
fn note_relation_links<'a>(
    note: &'a Note,
    ontology: &'a Ontology,
) -> Vec<(RelationKey<'a>, Vec<Link>)> {
    let mut out = Vec::new();
    for entry in &note.relations {
        if let Some(rel) = ontology.lookup(&entry.key)
            && rel.relation.value_format != ValueFormat::Id
        {
            out.push((rel, entry.links.clone()));
        }
    }
    for property in &note.properties {
        if let Some(rel) = ontology.lookup(&property.key)
            && rel.relation.value_format != ValueFormat::Wikilink
            && let Some(links) =
                extract_property_links(&property.value, property.line, rel.relation.value_format)
        {
            out.push((rel, links));
        }
    }
    out
}

/// The names a file answers to: its stem and its path without the extension.
fn filename_keys(path: &Path) -> BTreeSet<String> {
    let full = normalize_name(&path.to_string_lossy());
    let stem = full.rsplit('/').next().unwrap_or(&full).to_string();
    BTreeSet::from([stem, full])
}

fn normalize_name(name: &str) -> String {
    let name = name.replace('\\', "/").to_lowercase();
    name.strip_suffix(".md").map(str::to_string).unwrap_or(name)
}

/// A path as partial paths compare it: `/` separators, its case, and no `.md`
/// in any case, since the walk takes `.MD` for a note too.
fn path_key(path: &str) -> String {
    let mut path = path.replace('\\', "/");
    if path.to_lowercase().ends_with(".md") {
        path.truncate(path.len() - ".md".len());
    }
    path
}

/// The last two components of `path`, if it has that many.
fn tail(path: &str) -> Option<&str> {
    let (rest, _) = path.rsplit_once('/')?;
    let start = rest.rfind('/').map_or(0, |slash| slash + 1);
    Some(&path[start..])
}

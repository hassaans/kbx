use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::infer::DEFAULT_CLASS;

/// In a `domain` or `range`, matches every class.
pub const ANY: &str = "any";

/// In `judge.vocabulary`, the verdict that no relation applies.
pub const NONE: &str = "none";

/// Frontmatter keys that are never relations.
const RESERVED_KEYS: [&str; 7] = ["id", "type", "title", "aliases", "tags", "kbx", "qmd"];

const MIN_SUPPORTED_VERSION: u32 = 1;
const MAX_SUPPORTED_VERSION: u32 = 2;

/// A parsed and cross-checked `ontology.yaml`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Ontology {
    /// The schema version, 1 or 2.
    pub version: u32,
    /// Note types, by name.
    pub classes: BTreeMap<String, Class>,
    /// Relations, by name. Inverses are not listed: see [`Ontology::lookup`].
    pub relations: BTreeMap<String, Relation>,
    /// How the judge is constrained.
    pub judge: Judge,
}

/// A note type.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Class {
    /// What the class is for.
    pub description: String,
    /// Optional parent class (single inheritance). Subclasses are admitted
    /// everywhere their ancestors are admitted and inherit ancestor `requires`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    /// Alternative spellings or legacy `type:` values that map to this class.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Relation keys a note of this class must fill.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

/// How frontmatter values for a relation key may be formatted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueFormat {
    /// Quoted wikilink or list of quoted wikilinks (v1 default).
    #[default]
    Wikilink,
    /// Plain note id, filename, or alias scalar or list of scalars.
    Id,
    /// Either wikilinks or plain ids (including mixed lists).
    Any,
}

impl ValueFormat {
    fn is_default(&self) -> bool {
        matches!(self, ValueFormat::Wikilink)
    }

    /// The string representation for fingerprints and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            ValueFormat::Wikilink => "wikilink",
            ValueFormat::Id => "id",
            ValueFormat::Any => "any",
        }
    }
}

/// A typed link between notes.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Relation {
    /// The key written on the target note. Equal to the relation's own name
    /// when symmetric.
    pub inverse: String,
    /// Classes the source may have, or [`ANY`].
    pub domain: Vec<String>,
    /// Classes the target may have, or [`ANY`].
    pub range: Vec<String>,
    /// How strongly this relation counts in graph scoring.
    pub weight: f64,
    /// A chain of this relation implies it end to end.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transitive: bool,
    /// The relation reads the same in both directions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub symmetric: bool,
    /// At most one target per note.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclusive: bool,
    /// The inverse lives only in the index: accepting the relation writes
    /// nothing to the target note, and `kbx index` derives the mirror edge.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub derived_only: bool,
    /// The predicate `kbx export rdf` states this relation with, instead of one
    /// under [`DEFAULT_NAMESPACE`](crate::DEFAULT_NAMESPACE). May be spelled
    /// `uri`.
    #[serde(default, alias = "uri", skip_serializing_if = "Option::is_none")]
    pub iri: Option<String>,
    /// Additional frontmatter keys mapped into this relation (read-only edge
    /// adapters for existing vaults, e.g. `entity_refs`, `company_id`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_keys: Vec<String>,
    /// Expected frontmatter value format for this relation and its `source_keys`.
    #[serde(default, skip_serializing_if = "ValueFormat::is_default")]
    pub value_format: ValueFormat,
    /// Optional per-relation override of `judge.direction` (`from_schema` or
    /// `from_model`). Useful for asymmetric relations whose domain and range
    /// admit both ends (such as `part_of`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
    /// When true, chains of this relation must form a DAG (no cycles or
    /// self-loops), checked by `kbx lint` and guarded by `kbx accept`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub acyclic: bool,
    /// Relations that cannot hold between the same pair of notes alongside
    /// this relation, checked by `kbx lint` and guarded by `kbx accept`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disjoint_with: Vec<String>,
    /// Optional human/judge description of when this relation holds, rendered
    /// dynamically into the judge prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional positive/negative examples rendered into the judge prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub examples: Option<RelationExamples>,
}

/// How the judge is constrained.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Judge {
    /// Relation names the judge may answer with, plus [`NONE`].
    pub vocabulary: Vec<String>,
    /// The direction rule.
    pub direction: Direction,
}

/// Who decides which way a judged relation points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// `domain` and `range` decide, never the model.
    FromSchema,
    /// When `domain` and `range` fit both ways, the judge's `direction`
    /// (`src_to_dst` or `dst_to_src`) decides.
    FromModel,
}

/// Which way a judge says a relation runs between a candidate's `src` and `dst`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictDirection {
    /// `src -rel-> dst`.
    SrcToDst,
    /// `dst -rel-> src`.
    DstToSrc,
}

impl VerdictDirection {
    /// Stored value in `verdicts.direction`.
    pub fn as_str(self) -> &'static str {
        match self {
            VerdictDirection::SrcToDst => "src_to_dst",
            VerdictDirection::DstToSrc => "dst_to_src",
        }
    }

    /// Parses a stored `verdicts.direction` value.
    pub fn parse(text: &str) -> Option<VerdictDirection> {
        match text {
            "src_to_dst" => Some(VerdictDirection::SrcToDst),
            "dst_to_src" => Some(VerdictDirection::DstToSrc),
            _ => None,
        }
    }
}

/// Concrete positive and negative examples for a relation, rendered into the
/// judge system prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelationExamples {
    /// Positive examples where the relation holds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub yes: Vec<String>,
    /// Negative examples where the relation does not hold.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no: Vec<String>,
}

/// Which way a relation runs across a pair of notes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    /// From the first note to the second.
    Forward,
    /// From the second note to the first.
    Reverse,
}

/// What a frontmatter key means: a relation, read forwards or as its inverse.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RelationKey<'a> {
    /// The relation's name in `relations`, not its inverse's.
    pub name: &'a str,
    /// The relation itself.
    pub relation: &'a Relation,
    /// The key was the relation's `inverse`, so source and target swap.
    pub inverted: bool,
}

impl<'a> RelationKey<'a> {
    /// Classes the note holding this key may have.
    pub fn domain(&self) -> &'a [String] {
        if self.inverted {
            &self.relation.range
        } else {
            &self.relation.domain
        }
    }

    /// Classes the linked notes may have.
    pub fn range(&self) -> &'a [String] {
        if self.inverted {
            &self.relation.domain
        } else {
            &self.relation.range
        }
    }

    /// Whether this key may hold only one target. The inverse of an exclusive
    /// relation may hold many: one decision can be superseded by several.
    pub fn exclusive(&self) -> bool {
        self.relation.exclusive && !self.inverted
    }
}

/// Why an `ontology.yaml` was refused.
#[derive(Debug, thiserror::Error)]
pub enum OntologyError {
    /// The file is not valid YAML, has an unknown key, or lacks a required one.
    #[error("invalid ontology: {0}")]
    Yaml(#[from] serde_yaml::Error),
    /// `version` is not one this build reads.
    #[error(
        "unsupported ontology version {0}, expected {MIN_SUPPORTED_VERSION} or {MAX_SUPPORTED_VERSION}"
    )]
    UnsupportedVersion(u32),
    /// Something the file names does not exist or contradicts itself.
    #[error("invalid ontology: {0}")]
    Invalid(String),
}

impl Ontology {
    /// Parses `ontology.yaml` and checks that everything it names exists.
    /// [`DEFAULT_CLASS`] is a class whether or not the file declares it, so an
    /// ontology from before it was added still covers the notes it's given to.
    pub fn parse(yaml: &str) -> Result<Ontology, OntologyError> {
        let mut ontology: Ontology = serde_yaml::from_str(yaml)?;
        if !(MIN_SUPPORTED_VERSION..=MAX_SUPPORTED_VERSION).contains(&ontology.version) {
            return Err(OntologyError::UnsupportedVersion(ontology.version));
        }
        let default = Class {
            description: "A note that doesn't say what it is.".to_string(),
            extends: None,
            aliases: Vec::new(),
            requires: Vec::new(),
        };
        ontology
            .classes
            .entry(DEFAULT_CLASS.to_string())
            .or_insert(default);
        ontology.check().map_err(OntologyError::Invalid)?;
        Ok(ontology)
    }

    /// Serializes this ontology to YAML and re-validates it via [`Ontology::parse`].
    pub fn to_yaml(&self) -> Result<String, OntologyError> {
        let yaml = serde_yaml::to_string(self)?;
        let _ = Ontology::parse(&yaml)?;
        Ok(yaml)
    }

    /// Resolves a note's raw `type` string to its canonical class name in the
    /// ontology: exact match first, then exact alias, then case-insensitive
    /// class name, then case-insensitive alias.
    pub fn resolve_class<'a>(&'a self, raw: &str) -> Option<&'a str> {
        if let Some((canonical, _)) = self.classes.get_key_value(raw) {
            return Some(canonical.as_str());
        }
        for (canonical, class) in &self.classes {
            if class.aliases.iter().any(|alias| alias == raw) {
                return Some(canonical.as_str());
            }
        }
        for canonical in self.classes.keys() {
            if canonical.eq_ignore_ascii_case(raw) {
                return Some(canonical.as_str());
            }
        }
        for (canonical, class) in &self.classes {
            if class
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(raw))
            {
                return Some(canonical.as_str());
            }
        }
        None
    }

    /// Returns the canonical class and its `extends` ancestor chain, starting
    /// with the class itself and walking up to the root. Empty if `raw` does
    /// not resolve to a class in the ontology.
    pub fn ancestors<'a>(&'a self, raw: &str) -> Vec<&'a str> {
        let Some(mut current) = self.resolve_class(raw) else {
            return Vec::new();
        };
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        while seen.insert(current) {
            chain.push(current);
            let Some(parent) = self
                .classes
                .get(current)
                .and_then(|class| class.extends.as_deref())
            else {
                break;
            };
            current = parent;
        }
        chain
    }

    /// Whether a note of class `raw` is admitted by a `domain` or `range` list,
    /// accounting for case-folding, class `aliases`, and `extends` inheritance.
    pub fn admits(&self, allowed: &[String], raw: &str) -> bool {
        if allowed.iter().any(|c| c == ANY) {
            return true;
        }
        let chain = self.ancestors(raw);
        if chain.is_empty() {
            return allowed.iter().any(|c| c == raw);
        }
        allowed.iter().any(|listed| {
            let target = self.resolve_class(listed).unwrap_or(listed.as_str());
            chain.contains(&target)
        })
    }

    /// All relation keys required by `raw` and any of its `extends` ancestors,
    /// deduplicated in child-then-parent order.
    pub fn required_relations<'a>(&'a self, raw: &str) -> Vec<&'a str> {
        let mut keys = Vec::new();
        let mut seen = HashSet::new();
        for class_name in self.ancestors(raw) {
            if let Some(class) = self.classes.get(class_name) {
                for key in &class.requires {
                    if seen.insert(key.as_str()) {
                        keys.push(key.as_str());
                    }
                }
            }
        }
        keys
    }

    /// A stable string capturing the parts of the ontology that affect how
    /// `kbx index` extracts `files.type` and frontmatter `links` from notes on
    /// disk: class names and aliases (for canonicalization) and relations with
    /// non-default `value_format` or `source_keys`. Changing only inverses,
    /// weights, descriptions, or judge vocabulary leaves this unchanged so
    /// `kbx index` can re-derive edges without reparsing notes.
    pub fn extraction_fingerprint(&self) -> String {
        let mut lines = Vec::new();
        for (name, class) in &self.classes {
            let mut aliases = class.aliases.clone();
            aliases.sort();
            lines.push(format!("class:{name}:{}", aliases.join(",")));
        }
        for (name, relation) in &self.relations {
            if relation.value_format != ValueFormat::Wikilink || !relation.source_keys.is_empty() {
                let mut keys = relation.source_keys.clone();
                keys.sort();
                lines.push(format!(
                    "rel:{name}:{}:{}",
                    relation.value_format.as_str(),
                    keys.join(",")
                ));
            }
        }
        lines.join("\n")
    }

    /// Finds the relation behind a frontmatter key, which may be a relation
    /// name, its inverse, or one of its `source_keys`.
    pub fn lookup(&self, key: &str) -> Option<RelationKey<'_>> {
        if let Some((name, relation)) = self.relations.get_key_value(key) {
            return Some(RelationKey {
                name,
                relation,
                inverted: false,
            });
        }
        if let Some((name, relation)) = self.relations.iter().find(|(_, r)| r.inverse == key) {
            return Some(RelationKey {
                name,
                relation,
                inverted: true,
            });
        }
        let (name, relation) = self
            .relations
            .iter()
            .find(|(_, r)| r.source_keys.iter().any(|source| source == key))?;
        Some(RelationKey {
            name,
            relation,
            inverted: false,
        })
    }

    /// The effective direction rule for `rel`: its per-relation `direction`
    /// override if set, else `judge.direction`.
    pub fn effective_direction(&self, rel: &str) -> Direction {
        self.relations
            .get(rel)
            .and_then(|relation| relation.direction)
            .unwrap_or(self.judge.direction)
    }

    /// Whether two relations (by canonical name, inverse, or `source_key`) are
    /// declared mutually disjoint via `disjoint_with` on either side.
    pub fn are_disjoint(&self, a: &str, b: &str) -> bool {
        let (Some(ra), Some(rb)) = (self.lookup(a), self.lookup(b)) else {
            return false;
        };
        if ra.name == rb.name {
            return false;
        }
        ra.relation.disjoint_with.iter().any(|d| d == rb.name)
            || rb.relation.disjoint_with.iter().any(|d| d == ra.name)
    }

    /// Whether any relation in the ontology uses `acyclic` or `disjoint_with`.
    pub fn has_graph_constraints(&self) -> bool {
        self.relations
            .values()
            .any(|r| r.acyclic || !r.disjoint_with.is_empty())
    }

    /// Canonical signature of the ontology rules that govern judging a pair of
    /// notes with classes `(src_class, dst_class)`. Editing an unrelated class
    /// or a relation that does not admit `(src_class, dst_class)` leaves this
    /// signature unchanged so cached verdicts for unaffected pairs survive.
    pub fn pair_context_signature(&self, src_class: &str, dst_class: &str) -> String {
        let mut lines = Vec::new();
        let mut class_chain: Vec<&str> = Vec::new();
        for raw in [src_class, dst_class] {
            let ancestors = self.ancestors(raw);
            if ancestors.is_empty() {
                class_chain.push(raw);
            } else {
                class_chain.extend(ancestors);
            }
        }
        class_chain.sort_unstable();
        class_chain.dedup();
        for name in class_chain {
            if let Some(class) = self.classes.get(name) {
                let mut aliases = class.aliases.clone();
                aliases.sort();
                lines.push(format!(
                    "C:{name}|ext={}|aliases={}|desc={}",
                    class.extends.as_deref().unwrap_or(""),
                    aliases.join(","),
                    class.description
                ));
            } else {
                lines.push(format!("C:{name}|unknown"));
            }
        }
        let mut vocab: Vec<&str> = self.judge.vocabulary.iter().map(String::as_str).collect();
        vocab.sort_unstable();
        vocab.dedup();
        for word in vocab {
            if word == NONE {
                lines.push("R:none".to_string());
                continue;
            }
            if self.orient(word, src_class, dst_class).is_none() {
                continue;
            }
            let Some(rel) = self.relations.get(word) else {
                continue;
            };
            let dir = match self.effective_direction(word) {
                Direction::FromSchema => "from_schema",
                Direction::FromModel => "from_model",
            };
            let mut disjoint = rel.disjoint_with.clone();
            disjoint.sort();
            let examples = match &rel.examples {
                Some(ex) => format!("yes=[{}]|no=[{}]", ex.yes.join(";"), ex.no.join(";")),
                None => String::new(),
            };
            lines.push(format!(
                "R:{word}|inv={}|dom={}|rng={}|dir={dir}|acyclic={}|sym={}|disjoint={}|desc={}|ex={examples}",
                rel.inverse,
                rel.domain.join(","),
                rel.range.join(","),
                rel.acyclic,
                rel.symmetric,
                disjoint.join(","),
                rel.description.as_deref().unwrap_or(""),
            ));
        }
        lines.join("\n")
    }

    /// Which way `rel` runs between a note of class `a` and one of class `b`,
    /// from its `domain` and `range`. `None` if it fits neither way, or isn't a
    /// relation. When it fits both ways, the pair keeps its order.
    pub fn orient(&self, rel: &str, a: &str, b: &str) -> Option<Orientation> {
        let relation = self.relations.get(rel)?;
        let fits =
            |from, to| self.admits(&relation.domain, from) && self.admits(&relation.range, to);
        if fits(a, b) {
            Some(Orientation::Forward)
        } else if fits(b, a) {
            Some(Orientation::Reverse)
        } else {
            None
        }
    }

    fn check(&self) -> Result<(), String> {
        if self.classes.contains_key(ANY) {
            return Err(format!("class name `{ANY}` is reserved"));
        }
        // Check class names and aliases don't collide (case-insensitively).
        let mut class_names: HashMap<String, &str> = HashMap::new();
        for name in self.classes.keys() {
            let lower = name.to_ascii_lowercase();
            if let Some(other) = class_names.insert(lower, name.as_str()) {
                return Err(format!(
                    "classes `{other}` and `{name}` collide when case-folded"
                ));
            }
        }
        for (name, class) in &self.classes {
            for alias in &class.aliases {
                let trimmed = alias.trim();
                if trimmed.is_empty() || trimmed == ANY {
                    return Err(format!("class {name} has invalid alias `{alias}`"));
                }
                let lower = alias.to_ascii_lowercase();
                if let Some(other) = class_names.get(&lower)
                    && *other != name.as_str()
                {
                    return Err(format!(
                        "class {name} alias `{alias}` collides with class `{other}`"
                    ));
                }
                class_names.insert(lower, name.as_str());
            }
            if let Some(parent) = &class.extends
                && (parent == ANY || !self.classes.contains_key(parent))
            {
                return Err(format!("class {name} extends unknown class `{parent}`"));
            }
            if let Some(key) = class.requires.iter().find(|key| self.lookup(key).is_none()) {
                return Err(format!("class {name} requires unknown relation `{key}`"));
            }
        }
        // Check `extends` has no cycles.
        for name in self.classes.keys() {
            let mut visited = HashSet::from([name.as_str()]);
            let mut cursor = self.classes[name].extends.as_deref();
            while let Some(parent) = cursor {
                if !visited.insert(parent) {
                    return Err(format!("class `{name}` has a cycle in `extends`"));
                }
                cursor = self.classes.get(parent).and_then(|c| c.extends.as_deref());
            }
        }
        let mut claimed_source_keys: HashMap<&str, &str> = HashMap::new();
        for (name, relation) in &self.relations {
            self.check_relation(name, relation, &mut claimed_source_keys)?;
        }
        for word in &self.judge.vocabulary {
            if word != NONE && !self.relations.contains_key(word) {
                return Err(format!("judge vocabulary has unknown relation `{word}`"));
            }
        }
        Ok(())
    }

    fn check_relation<'a>(
        &'a self,
        name: &'a str,
        relation: &'a Relation,
        claimed_source_keys: &mut HashMap<&'a str, &'a str>,
    ) -> Result<(), String> {
        for key in [name, &relation.inverse] {
            if key == NONE || RESERVED_KEYS.contains(&key) {
                return Err(format!("relation {name} uses the reserved name `{key}`"));
            }
        }
        for class in relation.domain.iter().chain(&relation.range) {
            if class != ANY && !self.classes.contains_key(class) {
                return Err(format!("relation {name} names unknown class `{class}`"));
            }
        }
        if relation.symmetric && relation.inverse != name {
            return Err(format!("symmetric relation {name} must be its own inverse"));
        }
        if relation.symmetric && relation.acyclic {
            return Err(format!("symmetric relation {name} cannot be acyclic"));
        }
        if relation.symmetric && relation.direction == Some(Direction::FromModel) {
            return Err(format!(
                "symmetric relation {name} cannot use `direction: from_model`"
            ));
        }
        for other in &relation.disjoint_with {
            if other == name {
                return Err(format!("relation {name} cannot be disjoint with itself"));
            }
            if !self.relations.contains_key(other) {
                return Err(format!(
                    "relation {name} lists unknown disjoint relation `{other}`"
                ));
            }
        }
        if let Some(iri) = relation.iri.as_deref().filter(|iri| !is_iri(iri)) {
            return Err(format!("relation {name} has `{iri}`, not an absolute IRI"));
        }
        let inverse = &relation.inverse;
        if inverse != name && self.relations.contains_key(inverse) {
            return Err(format!(
                "relation {name} has inverse `{inverse}`, also a relation"
            ));
        }
        let claims = self
            .relations
            .values()
            .filter(|r| r.inverse == *inverse)
            .count();
        if claims > 1 {
            return Err(format!(
                "`{inverse}` is the inverse of more than one relation"
            ));
        }
        for source in &relation.source_keys {
            let key = source.as_str();
            if key.trim().is_empty() || key == NONE || RESERVED_KEYS.contains(&key) {
                return Err(format!(
                    "relation {name} has reserved or empty source_key `{source}`"
                ));
            }
            if self.relations.contains_key(key) || self.relations.values().any(|r| r.inverse == key)
            {
                return Err(format!(
                    "relation {name} source_key `{source}` collides with a relation or inverse"
                ));
            }
            if let Some(other) = claimed_source_keys.insert(key, name) {
                return Err(format!(
                    "source_key `{source}` is claimed by both `{other}` and `{name}`"
                ));
            }
        }
        Ok(())
    }
}

/// Whether `text` has a scheme and nothing that can't stand in a Turtle `<…>`.
fn is_iri(text: &str) -> bool {
    let banned = |c: char| c <= ' ' || "<>\"{}|\\^`".contains(c);
    let scheme = text.split_once(':').map(|(scheme, _)| scheme);
    let scheme_char = |c: char| c.is_ascii_alphanumeric() || "+-.".contains(c);
    scheme.is_some_and(|scheme| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic()) && scheme.chars().all(scheme_char)
    }) && !text.contains(banned)
}

/// Whether `class` is in a `domain` or `range` list (exact match; prefer
/// [`Ontology::admits`] when an ontology is available).
#[allow(dead_code)]
pub(crate) fn admits(classes: &[String], class: &str) -> bool {
    classes.iter().any(|c| c == ANY || c == class)
}

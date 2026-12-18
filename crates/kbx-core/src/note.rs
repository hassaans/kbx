use std::fmt;
use std::path::PathBuf;

use serde_yaml::{Mapping, Value};

use crate::index::slash_path;
use crate::infer::{Inferred, TypeDefaults, inferred_id, inferred_title};
use crate::link::Link;
use crate::ontology::ValueFormat;
use crate::section::{Lines, Section, extract_sections, link_heading_path};

/// A markdown file with its frontmatter and sections parsed.
#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    /// The path the note was parsed from, normally relative to the vault.
    pub path: PathBuf,
    /// The `id` key, normally a ULID, or else [`inferred_id`].
    pub id: String,
    /// 1-based line of the `id` key, or 1 if it isn't in the file.
    pub id_line: usize,
    /// The `type` key, which names a class in the ontology, or else the
    /// default for the note's scope.
    pub class: String,
    /// 1-based line of the `type` key, or 1 if it isn't in the file.
    pub class_line: usize,
    /// The `title` key, or else the first H1 or the filename.
    pub title: String,
    /// Which of `id`, `class` and `title` the file doesn't state.
    pub inferred: Inferred,
    /// The `aliases` key, which links can resolve through.
    pub aliases: Vec<String>,
    /// The `tags` key.
    pub tags: Vec<String>,
    /// Keys holding wikilinks, in file order. Whether a key is a known
    /// relation is for [`Vault::validate`](crate::Vault::validate) to say.
    pub relations: Vec<RelationEntry>,
    /// Every other key outside the tool namespaces, in file order, whatever
    /// its shape. Only [`Vault::validate`](crate::Vault::validate) looks at
    /// them, for a relation key holding something other than wikilinks.
    pub properties: Vec<Property>,
    /// The tool-owned `kbx:` namespace, as written. Left untyped so a bad
    /// hand edit of a staged proposal can't stop the note from compiling.
    pub kbx: Option<Value>,
    /// The tool-owned `qmd:` namespace, as written.
    pub qmd: Option<Value>,
    /// The sections of the body, in file order.
    pub sections: Vec<Section>,
}

impl Note {
    /// The entry for a relation key, if the note has one.
    pub fn relation(&self, key: &str) -> Option<&RelationEntry> {
        self.relations.iter().find(|entry| entry.key == key)
    }

    /// Every inline `[[link]]` in the body, in file order.
    pub fn mentions(&self) -> impl Iterator<Item = &Link> {
        self.sections.iter().flat_map(|section| &section.mentions)
    }

    /// What follows the `#` in a wikilink to the section with this key: its
    /// first `^block-id`, or else its heading path as Obsidian spells one.
    /// `None` if a link can't reach it, see `docs/sections.md`.
    pub fn section_fragment(&self, key: &str) -> Option<String> {
        let at = self
            .sections
            .iter()
            .position(|s| s.key.to_string() == key)?;
        let (earlier, rest) = self.sections.split_at(at);
        let section = &rest[0];
        // An anchor can only mean one block, so the first with an id keeps it.
        let taken = |id: &str| earlier.iter().flat_map(|s| &s.blocks).any(|b| b.id == id);
        let mut blocks: Vec<_> = section.blocks.iter().collect();
        blocks.sort_by_key(|block| block.byte_range.start);
        if let Some(block) = blocks.into_iter().find(|block| !taken(&block.id)) {
            return Some(format!("^{}", block.id));
        }
        // A heading link only reaches the first section it could mean.
        let link = link_heading_path(&section.heading_path)?;
        let reads_the_same =
            |s: &Section| link_heading_path(&s.heading_path).is_some_and(|earlier| earlier == link);
        (!earlier.iter().any(reads_the_same)).then_some(link)
    }
}

/// A frontmatter key whose value is a wikilink or a list of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationEntry {
    /// The frontmatter key.
    pub key: String,
    /// 1-based line of the key.
    pub line: usize,
    /// The links, in file order.
    pub links: Vec<Link>,
}

/// A frontmatter key that holds anything other than wikilinks.
#[derive(Debug, Clone, PartialEq)]
pub struct Property {
    /// The frontmatter key.
    pub key: String,
    /// 1-based line of the key.
    pub line: usize,
    /// The value, as written.
    pub value: Value,
}

/// The two halves of a file with frontmatter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frontmatter<'a> {
    /// The text between the `---` fences.
    pub yaml: &'a str,
    /// Byte offset of the first byte of `yaml`.
    pub yaml_start: usize,
    /// Byte offset of the first byte after the closing fence's line.
    pub body_start: usize,
}

/// Why a file could not be read as a note.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    /// The file doesn't open with `---`, and what was asked for needs a block
    /// to edit. A note doesn't need one to be read.
    #[error("no frontmatter")]
    NoFrontmatter,
    /// The file opens with `---` and never closes it.
    #[error("frontmatter has no closing `---`")]
    UnterminatedFrontmatter,
    /// The frontmatter is not valid YAML, or repeats a key.
    #[error("invalid frontmatter: {0}")]
    Yaml(#[from] serde_yaml::Error),
    /// The frontmatter is valid YAML but not a mapping.
    #[error("frontmatter is not a mapping")]
    NotAMapping,
    /// `id`, `type` or `title` is a list or a map.
    #[error("frontmatter key `{0}` must be a single value, not a list or map")]
    NotAScalar(&'static str),
    /// `id`, `type`, `title`, `aliases` or `tags` holds a map, at any depth.
    #[error("frontmatter key `{0}` holds a nested map, which kbx can't read here")]
    NestedMap(String),
}

impl ParseError {
    /// 1-based line in the file, where the YAML parser gave one. The rest are
    /// about the frontmatter as a whole, so they point at its opening fence.
    pub fn line(&self) -> usize {
        match self {
            ParseError::Yaml(error) => error.location().map_or(1, |at| at.line()),
            _ => 1,
        }
    }

    /// Why this leaves a file out of the index. Files with the same cause group
    /// together, so unlike the message this says nothing about one file.
    pub fn cause(&self) -> Cause {
        match self {
            ParseError::NestedMap(key) => Cause::NestedMap(key.clone()),
            ParseError::Yaml(_) => Cause::Invalid("frontmatter is not valid YAML".to_string()),
            other => Cause::Invalid(other.to_string()),
        }
    }
}

/// Why a file found by `kbx index` isn't in the index. To `kbx lint`,
/// [`NestedMap`](Cause::NestedMap) and [`Invalid`](Cause::Invalid) are both
/// `note.invalid`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Cause {
    /// A key kbx reads holds a map.
    NestedMap(String),
    /// Anything else that stops a file being read as a note, as a phrase that
    /// reads the same for every file it applies to.
    Invalid(String),
    /// The note claims an id that another note keeps.
    DuplicateId,
    /// `exclude` or a `.gitignore` keeps it out, as the rule says.
    Excluded(String),
}

impl Cause {
    /// The name in `kbx index`'s summary: the `kbx lint` code, where one is
    /// specific enough to act on.
    pub fn code(&self) -> &'static str {
        match self {
            Cause::NestedMap(_) => "nested map",
            Cause::Invalid(_) => "note.invalid",
            Cause::DuplicateId => "id.duplicate",
            Cause::Excluded(_) => "excluded",
        }
    }

    /// What to do about it, as the end of a sentence.
    pub fn fix(&self) -> String {
        match self {
            Cause::NestedMap(key) => format!("make `{key}` a single value or a plain list"),
            Cause::Invalid(_) => "run `kbx lint` to see where each file goes wrong".to_string(),
            Cause::DuplicateId => "give each note its own `id`".to_string(),
            Cause::Excluded(_) => {
                "change `exclude` in kbx.toml or the `.gitignore`, if they should be read"
                    .to_string()
            }
        }
    }
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Cause::NestedMap(key) => write!(f, "frontmatter key `{key}` holds a nested map"),
            Cause::Invalid(reason) => f.write_str(reason),
            Cause::DuplicateId => f.write_str("another note kept the same `id`"),
            Cause::Excluded(why) => f.write_str(why),
        }
    }
}

/// Finds the frontmatter block: a `---` first line, up to the next `---` line.
/// Returns `None` if the file doesn't open with one. Handles a BOM and CRLF.
pub fn split_frontmatter(src: &str) -> Result<Option<Frontmatter<'_>>, ParseError> {
    let start = bom_len(src);
    let mut lines = src[start..].split_inclusive('\n');
    let Some(first) = lines.next().filter(|line| is_fence(line)) else {
        return Ok(None);
    };
    let yaml_start = start + first.len();
    let mut offset = yaml_start;
    for line in lines {
        if is_fence(line) {
            let yaml = &src[yaml_start..offset];
            return Ok(Some(Frontmatter {
                yaml,
                yaml_start,
                body_start: offset + line.len(),
            }));
        }
        offset += line.len();
    }
    Err(ParseError::UnterminatedFrontmatter)
}

/// The bytes of the BOM `src` opens with, if it does.
pub(crate) fn bom_len(src: &str) -> usize {
    if src.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    }
}

fn is_fence(line: &str) -> bool {
    line.trim_end() == "---"
}

/// Parses one markdown file as [`parse_note_with`] does, with no scope having
/// a class of its own.
pub fn parse_note(path: impl Into<PathBuf>, src: &str) -> Result<Note, ParseError> {
    parse_note_with(path, src, &TypeDefaults::default())
}

/// Parses one markdown file. `path` is stored on the note, is what filename
/// links match and is what an inferred id comes from, so pass it relative to
/// the vault root. Frontmatter wins: only what it doesn't state is inferred,
/// and a file with none is a note with everything inferred.
pub fn parse_note_with(
    path: impl Into<PathBuf>,
    src: &str,
    defaults: &TypeDefaults,
) -> Result<Note, ParseError> {
    let path = path.into();
    let frontmatter = split_frontmatter(src)?;
    let (yaml, body_start) = frontmatter.map_or(("", bom_len(src)), |f| (f.yaml, f.body_start));
    // The YAML starts on line 2, so a blank line makes its errors count lines
    // of the file.
    let mapping = match serde_yaml::from_str(&format!("\n{yaml}"))? {
        Value::Mapping(mapping) => mapping,
        Value::Null => Mapping::new(),
        _ => return Err(ParseError::NotAMapping),
    };

    let (mut id, mut class, mut title, mut kbx, mut qmd) = (None, None, None, None, None);
    let (mut aliases, mut tags) = (Vec::new(), Vec::new());
    let (mut relations, mut properties) = (Vec::new(), Vec::new());
    for (key, value) in mapping {
        // No key kbx defines is a number or a list, and the rest aren't kbx's
        // to refuse.
        let Value::String(key) = key else {
            continue;
        };
        if matches!(key.as_str(), "id" | "type" | "title" | "aliases" | "tags") && holds_map(&value)
        {
            return Err(ParseError::NestedMap(key));
        }
        match key.as_str() {
            "id" => id = scalar(value, "id")?,
            "type" => class = scalar(value, "type")?,
            "title" => title = scalar(value, "title")?,
            "aliases" => aliases = string_list(value),
            "tags" => tags = string_list(value),
            "kbx" => kbx = Some(value),
            "qmd" => qmd = Some(value),
            _ => {
                let line = key_line(yaml, &key);
                match wikilinks(&value, line) {
                    Some(links) => relations.push(RelationEntry { key, line, links }),
                    None => properties.push(Property { key, line, value }),
                }
            }
        }
    }

    let relative = slash_path(&path);
    let inferred = Inferred {
        id: id.is_none(),
        class: class.is_none(),
        title: title.is_none(),
    };
    let line_of = |key, missing| if missing { 1 } else { key_line(yaml, key) };
    let (id_line, class_line) = (line_of("id", inferred.id), line_of("type", inferred.class));
    let id = id.unwrap_or_else(|| inferred_id(&relative));
    let sections = extract_sections(src, body_start, &id, &Lines::new(src));
    Ok(Note {
        class: class.unwrap_or_else(|| defaults.class_for(&relative).to_string()),
        id_line,
        class_line,
        title: title.unwrap_or_else(|| inferred_title(&sections, &relative)),
        inferred,
        path,
        id,
        aliases,
        tags,
        relations,
        properties,
        kbx,
        qmd,
        sections,
    })
}

/// 1-based line of a top-level key. serde_yaml drops positions, so this looks
/// for the key at the start of a line. The YAML always starts on line 2.
fn key_line(yaml: &str, key: &str) -> usize {
    let is_key = |line: &str| {
        let line = line.trim_start_matches(['"', '\'']);
        line.strip_prefix(key).is_some_and(|rest| {
            rest.trim_start_matches(['"', '\''])
                .trim_start()
                .starts_with(':')
        })
    };
    yaml.lines().position(is_key).unwrap_or(0) + 2
}

fn holds_map(value: &Value) -> bool {
    match value {
        Value::Mapping(_) => true,
        Value::Sequence(items) => items.iter().any(holds_map),
        Value::Tagged(tagged) => holds_map(&tagged.value),
        _ => false,
    }
}

/// Reads a single value. YAML types `title: 1984` as a number, but
/// it's text here. Null and an empty string count as missing.
fn scalar(value: Value, key: &'static str) -> Result<Option<String>, ParseError> {
    match value {
        Value::Null => Ok(None),
        Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => {
            Err(ParseError::NotAScalar(key))
        }
        other => Ok(scalar_text(&other).filter(|text| !text.trim().is_empty())),
    }
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Obsidian accepts `aliases: one` as well as a list.
fn string_list(value: Value) -> Vec<String> {
    match value {
        Value::Sequence(items) => items.iter().filter_map(scalar_text).collect(),
        other => scalar_text(&other).into_iter().collect(),
    }
}

/// The links in a value that is one quoted wikilink or a non-empty list of
/// them. Anything else, including a list mixing links and text, is `None`.
fn wikilinks(value: &Value, line: usize) -> Option<Vec<Link>> {
    let parse = |item: &Value| item.as_str().and_then(|text| Link::parse(text, line));
    match value {
        Value::Sequence(items) if !items.is_empty() => items.iter().map(parse).collect(),
        Value::String(_) => parse(value).map(|link| vec![link]),
        _ => None,
    }
}

/// Extracts links from a frontmatter property according to a relation's
/// [`ValueFormat`]. Returns `None` when the value does not match `format`
/// (e.g. a nested map, boolean, or plain string when `Wikilink` is required).
pub fn extract_property_links(
    value: &Value,
    line: usize,
    format: ValueFormat,
) -> Option<Vec<Link>> {
    match format {
        ValueFormat::Wikilink => wikilinks(value, line),
        ValueFormat::Id => {
            let parse_id = |item: &Value| -> Option<Link> {
                let raw = plain_id_scalar(item)?;
                // Strict `id` mode rejects wikilinks.
                if Link::parse(&raw, line).is_some() {
                    return None;
                }
                Some(Link {
                    target: raw,
                    fragment: None,
                    display: None,
                    line,
                })
            };
            match value {
                Value::Sequence(items) if !items.is_empty() => items.iter().map(parse_id).collect(),
                Value::String(_) | Value::Number(_) => parse_id(value).map(|link| vec![link]),
                _ => None,
            }
        }
        ValueFormat::Any => {
            let parse_any = |item: &Value| -> Option<Link> {
                if let Some(link) = item.as_str().and_then(|text| Link::parse(text, line)) {
                    return Some(link);
                }
                let raw = plain_id_scalar(item)?;
                Some(Link {
                    target: raw,
                    fragment: None,
                    display: None,
                    line,
                })
            };
            match value {
                Value::Sequence(items) if !items.is_empty() => {
                    items.iter().map(parse_any).collect()
                }
                Value::String(_) | Value::Number(_) => parse_any(value).map(|link| vec![link]),
                _ => None,
            }
        }
    }
}

fn plain_id_scalar(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

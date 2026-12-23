//! Vault parsing, ontology and graph storage for kbx.
//!
//! [`parse_note`] turns one markdown file into a [`Note`], inferring what it
//! doesn't state, [`Ontology::parse`] reads `ontology.yaml`, and a [`Vault`]
//! resolves links between notes and validates them, producing [`Finding`]s. [`index_vault`] compiles a folder
//! of notes into a [`Graph`], the SQLite file described by a [`Project`], and
//! [`lint_vault`] checks one against the ontology. [`accept`], [`reject`],
//! [`defer`] and [`unreject`] record review decisions, a [`Queue`] takes them
//! one candidate at a time, and [`add_relation`] writes accepted relations to
//! frontmatter. [`accept_unwritten`] keeps an acceptance in the database and
//! leaves the notes alone, with a [`Preview`] of what writing it would do, and
//! [`apply`] writes those to the notes later. [`stage`] puts candidates under `kbx.proposed` for editors, and
//! [`sync_stage`] takes back what was decided there. [`Graph::edges`],
//! [`Graph::reviews`] and [`turtle`] export what the database holds. This crate
//! never touches a model and never prints.

mod config;
mod exclude;
mod export;
mod graph;
mod index;
mod infer;
mod link;
mod lint;
mod note;
mod ontology;
mod ontology_ops;
mod path;
mod review;
mod section;
mod shared;
mod type_review;
mod vault;
mod writer;

pub use config::{
    CLUSTER_VAR, CONFIG_FILE, ClassifierConfig, ClusterEntry, ClusterInfo, ClustersConfig, Config,
    ConfigError, DEFAULT_MENTION_WEIGHT, DEFAULT_SHARED_DIR, EXAMPLE_ONTOLOGY, GeneratorsConfig,
    InitReport, JudgeBackend, JudgeConfig, Project, ProjectOverrides, Qmd, ROOT_VAR, Rates,
    SHARED_DIR_VAR, STATE_DIR_VAR, ScopeConfig, Search, WriteConfig, init,
};
pub use exclude::{
    DEFAULT_CLUSTER_EXCLUDE, DEFAULT_EXCLUDE, ExcludeError, Excluded, Exclusions, MAX_MASK,
    NoteMask,
};
pub use export::{
    DEFAULT_NAMESPACE, EdgeRow, ImportError, NOTE_NAMESPACE, Review, parse_reviews, turtle,
};
pub use graph::{
    Graph, GraphStats, Neighbor, Node, has_column, has_type_tables, has_verdict_pair_hash,
};
pub use index::{
    DuplicateId, EmptiedFolder, GitignoreCounts, IndexError, IndexOptions, IndexReport, IndexState,
    LeftOut, MENTIONS, count_note_files, emptied_folder, emptied_folders, excluded_notes,
    gitignore_counts, index_state, index_vault, is_note_path,
};
pub use infer::{DEFAULT_CLASS, Inferred, TypeDefaults, inferred_id};
pub use link::Link;
pub use lint::lint_vault;
pub use note::{
    Cause, Frontmatter, Note, ParseError, Property, RelationEntry, extract_property_links,
    parse_note, parse_note_with, split_frontmatter,
};
pub use ontology::{
    ANY, Class, Direction, Judge, NONE, Ontology, OntologyError, Orientation, Relation,
    RelationExamples, RelationKey, ValueFormat, VerdictDirection,
};
pub use ontology_ops::{
    CycleViolation, DisjointViolation, InferredOntology, KeyProfile, OntologyDiff, OntologyHealth,
    RelationReviewStat, RelationUsage, StaleDependency, TypeProfile, UntypedHub,
    VaultSchemaSummary, diff_ontologies, infer_ontology, ontology_health,
};
pub use path::{canonical_path, find_on_path};
pub use review::{
    Accepted, AcceptedRelation, Applied, Decision, Deferred, Item, JUDGE_ERROR, Preview, Queue,
    Rejected, ReviewError, STRIKES, StageReport, Synced, Unrejected, accept, accept_unwritten,
    accept_unwritten_with_reviewer, accept_with_reviewer, accepted_relations, apply, cid, defer,
    defer_with_reviewer, excerpt, excerpt_of, hold_reviewed, locked_notes, mark_reviewed, ordered,
    reject, reject_with_reviewer, section_anchor, section_cid, section_excerpt, stage,
    suppressed_pairs, sync_stage, unreject, unstage, written_paths,
};
pub use section::{Block, Section, section_key};
pub use shared::{
    SharedAcceptedRelation, SharedAcceptedType, SharedStateError, SharedSyncReport,
    SharedTypeReview, export_shared_state, import_shared_state,
};
pub use type_review::{
    AcceptedType, TypeAcceptOutcome, TypeEvidence, TypeProposal, TypeReviewError, accept_type,
    accept_type_with_reviewer, accepted_types, pending_type_proposals, reject_type,
    reject_type_with_reviewer, rejected_type_pairs, store_type_proposals,
};
pub use vault::{Finding, FindingCode, Resolved, ResolvedVia, Resolver, Severity, Vault};
pub use writer::{
    StagedEntry, WriteError, add_relation, proposed_ids, set_reviewed, set_type, stage_entries,
    unstage_entries, write_atomic,
};

use kbx_core::{Direction, Ontology, OntologyError, Orientation};

const EXAMPLE: &str = include_str!("../../../schema/ontology.example.yaml");

fn broken(from: &str, to: &str) -> String {
    assert!(EXAMPLE.contains(from), "{from}");
    match Ontology::parse(&EXAMPLE.replace(from, to)) {
        Err(OntologyError::Invalid(message)) => message,
        other => panic!("{from} -> {to}: {other:?}"),
    }
}

#[test]
fn parses_the_example() {
    let ontology = Ontology::parse(EXAMPLE).unwrap();
    assert_eq!(ontology.version, 1);
    assert_eq!(ontology.classes.len(), 6);
    assert_eq!(ontology.classes["Procedure"].requires, ["depends_on"]);
    assert_eq!(ontology.relations.len(), 7);

    let part_of = &ontology.relations["part_of"];
    assert_eq!(part_of.inverse, "has_part");
    assert_eq!(part_of.weight, 1.0);
    assert!(part_of.transitive && !part_of.symmetric && !part_of.exclusive);
    assert!(ontology.relations["supersedes"].exclusive);
    assert!(ontology.relations["see_also"].symmetric);

    assert_eq!(ontology.judge.vocabulary.len(), 8);
    assert_eq!(ontology.judge.direction, Direction::FromSchema);
}

#[test]
fn the_example_has_no_min_confidence() {
    assert!(!EXAMPLE.contains("min_confidence"));
}

#[test]
fn unknown_keys_are_rejected() {
    let typo = EXAMPLE.replace("requires:", "requries:");
    assert_ne!(typo, EXAMPLE);
    assert!(matches!(
        Ontology::parse(&typo),
        Err(OntologyError::Yaml(_))
    ));
    let confidence = EXAMPLE.replace("  vocabulary:", "  min_confidence: 0.6\n  vocabulary:");
    assert_ne!(confidence, EXAMPLE);
    assert!(matches!(
        Ontology::parse(&confidence),
        Err(OntologyError::Yaml(_))
    ));
}

#[test]
fn unsupported_versions_are_rejected() {
    let v2 = EXAMPLE.replace("version: 1", "version: 2");
    assert_eq!(Ontology::parse(&v2).unwrap().version, 2);

    let next = EXAMPLE.replace("version: 1", "version: 3");
    assert!(matches!(
        Ontology::parse(&next),
        Err(OntologyError::UnsupportedVersion(3))
    ));
}

#[test]
fn lookup_finds_relations_and_their_inverses() {
    let ontology = Ontology::parse(EXAMPLE).unwrap();

    let forward = ontology.lookup("depends_on").unwrap();
    assert_eq!(forward.name, "depends_on");
    assert!(!forward.inverted);
    assert_eq!(forward.range(), ["Concept", "Procedure", "Entity"]);

    let inverse = ontology.lookup("required_by").unwrap();
    assert_eq!(inverse.name, "depends_on");
    assert!(inverse.inverted);
    assert_eq!(inverse.range(), ["Procedure"]);
    assert_eq!(inverse.domain(), ["Concept", "Procedure", "Entity"]);

    assert!(!ontology.lookup("contradicts").unwrap().inverted);
    assert!(ontology.lookup("supersedes").unwrap().exclusive());
    assert!(!ontology.lookup("superseded_by").unwrap().exclusive());
    assert!(ontology.lookup("none").is_none());
    assert!(ontology.lookup("relates_to").is_none());
}

#[test]
fn dangling_references_are_rejected() {
    assert!(broken("requires: [depends_on]", "requires: [nope]").contains("nope"));
    assert!(broken("domain: [Decision]", "domain: [Nope]").contains("Nope"));
    assert!(broken("range: [Decision]", "range: [Nope]").contains("Nope"));
    assert!(broken("vocabulary: [part_of,", "vocabulary: [nope,").contains("nope"));
}

#[test]
fn inconsistent_relations_are_rejected() {
    assert!(broken("inverse: contradicts", "inverse: conflicts_with").contains("symmetric"));
    assert!(broken("inverse: required_by", "inverse: has_part").contains("has_part"));
    assert!(broken("inverse: required_by", "inverse: part_of").contains("part_of"));
}

#[test]
fn reserved_names_are_rejected() {
    assert!(
        broken(
            "  see_also:    {inverse: see_also,",
            "  tags:    {inverse: tags,"
        )
        .contains("tags")
    );
    assert!(broken("inverse: has_part", "inverse: aliases").contains("aliases"));
    assert!(broken("  Reference:", "  any:").contains("any"));
    assert!(
        broken(
            "  see_also:    {inverse: see_also,",
            "  none:    {inverse: none,"
        )
        .contains("none")
    );
}

#[test]
fn a_relation_runs_the_way_its_domain_and_range_allow() {
    let ontology = Ontology::parse(EXAMPLE).unwrap();
    let orient = |rel, a, b| ontology.orient(rel, a, b);
    assert_eq!(
        orient("depends_on", "Procedure", "Concept"),
        Some(Orientation::Forward)
    );
    assert_eq!(
        orient("depends_on", "Concept", "Procedure"),
        Some(Orientation::Reverse)
    );
    assert_eq!(orient("depends_on", "Concept", "Concept"), None);
    assert_eq!(orient("none", "Concept", "Concept"), None);
}

#[test]
fn a_relation_that_fits_both_ways_keeps_the_pairs_order() {
    let ontology = Ontology::parse(EXAMPLE).unwrap();
    assert_eq!(
        ontology.orient("see_also", "Concept", "Decision"),
        Some(Orientation::Forward)
    );
    assert_eq!(
        ontology.orient("depends_on", "Procedure", "Procedure"),
        Some(Orientation::Forward)
    );
}

#[test]
fn note_is_a_class_whether_or_not_the_file_declares_it() {
    let declared = Ontology::parse(EXAMPLE).unwrap();
    let note = "  Note:      {description: \"A note that doesn't say what it is.\"}\n";
    assert!(EXAMPLE.contains(note));
    let undeclared = Ontology::parse(&EXAMPLE.replace(note, "")).unwrap();
    assert_eq!(undeclared.classes.len(), declared.classes.len());
    assert!(undeclared.classes["Note"].requires.is_empty());

    let own = EXAMPLE.replace(note, "  Note:      {description: \"Mine.\"}\n");
    let own = Ontology::parse(&own).unwrap();
    assert_eq!(own.classes["Note"].description, "Mine.");
}

#[test]
fn class_extends_aliases_and_case_folding_work_in_admits_and_orient() {
    let yaml = r#"
version: 2
classes:
  Entity:    {description: "An entity."}
  Company:   {description: "A company.", extends: Entity, aliases: [org, organization]}
  Startup:   {description: "A startup company.", extends: Company}
  Procedure: {description: "A procedure.", requires: [depends_on]}
  Runbook:   {description: "An ops runbook.", extends: Procedure, aliases: [playbook]}
  Concept:   {description: "A concept."}
relations:
  depends_on: {inverse: required_by, domain: [Procedure], range: [Entity, Concept], weight: 0.9}
  references: {inverse: referenced_by, domain: [any], range: [Entity], weight: 0.5, source_keys: [entity_refs, company_id], value_format: any}
judge:
  vocabulary: [depends_on, references, none]
  direction: from_schema
"#;
    let ont = Ontology::parse(yaml).unwrap();

    // Case-folding & alias resolution
    assert_eq!(ont.resolve_class("company"), Some("Company"));
    assert_eq!(ont.resolve_class("COMPANY"), Some("Company"));
    assert_eq!(ont.resolve_class("org"), Some("Company"));
    assert_eq!(ont.resolve_class("Organization"), Some("Company"));
    assert_eq!(ont.resolve_class("playbook"), Some("Runbook"));
    assert_eq!(ont.resolve_class("unknown"), None);

    // Multi-level extends inheritance
    assert_eq!(ont.ancestors("Startup"), ["Startup", "Company", "Entity"]);
    assert_eq!(ont.ancestors("org"), ["Company", "Entity"]);
    assert!(ont.admits(&["Entity".into()], "Startup"));
    assert!(ont.admits(&["Entity".into()], "org"));
    assert!(ont.admits(&["Procedure".into()], "playbook"));
    assert!(!ont.admits(&["Company".into()], "Entity"));

    // Inherited requires
    assert_eq!(ont.required_relations("Runbook"), ["depends_on"]);
    assert_eq!(ont.required_relations("playbook"), ["depends_on"]);

    // Orientation honors inheritance + aliases + case-folding
    assert_eq!(
        ont.orient("depends_on", "playbook", "startup"),
        Some(Orientation::Forward)
    );
    assert_eq!(
        ont.orient("depends_on", "org", "runbook"),
        Some(Orientation::Reverse)
    );

    // source_keys lookup
    let via_source = ont.lookup("entity_refs").unwrap();
    assert_eq!(via_source.name, "references");
    assert!(!via_source.inverted);
    assert_eq!(via_source.relation.value_format, kbx_core::ValueFormat::Any);
}

#[test]
fn class_extends_cycles_missing_parents_and_collisions_are_rejected() {
    let cycle = r#"
version: 2
classes:
  A: {description: "A", extends: B}
  B: {description: "B", extends: A}
relations:
  see_also: {inverse: see_also, domain: [any], range: [any], weight: 0.3, symmetric: true}
judge:
  vocabulary: [see_also, none]
  direction: from_schema
"#;
    let err = Ontology::parse(cycle).unwrap_err().to_string();
    assert!(err.contains("cycle"), "{err}");

    let missing_parent = cycle.replace("extends: B", "extends: Ghost");
    let err = Ontology::parse(&missing_parent).unwrap_err().to_string();
    assert!(err.contains("Ghost"), "{err}");

    let alias_collision = r#"
version: 2
classes:
  Company: {description: "C", aliases: [entity]}
  Entity:  {description: "E"}
relations:
  see_also: {inverse: see_also, domain: [any], range: [any], weight: 0.3, symmetric: true}
judge:
  vocabulary: [see_also, none]
  direction: from_schema
"#;
    let err = Ontology::parse(alias_collision).unwrap_err().to_string();
    assert!(err.contains("collides"), "{err}");

    let dup_source_key = r#"
version: 2
classes:
  Entity: {description: "E"}
relations:
  rel_a: {inverse: inv_a, domain: [any], range: [any], weight: 0.5, source_keys: [shared_ref]}
  rel_b: {inverse: inv_b, domain: [any], range: [any], weight: 0.5, source_keys: [shared_ref]}
judge:
  vocabulary: [rel_a, rel_b, none]
  direction: from_schema
"#;
    let err = Ontology::parse(dup_source_key).unwrap_err().to_string();
    assert!(err.contains("shared_ref"), "{err}");
}

#[test]
fn relation_direction_acyclic_and_disjoint_validation() {
    let ont = Ontology::parse(EXAMPLE).unwrap();
    assert_eq!(ont.effective_direction("part_of"), Direction::FromModel);
    assert_eq!(ont.effective_direction("depends_on"), Direction::FromSchema);
    assert!(ont.relations["part_of"].acyclic);
    assert!(ont.relations["depends_on"].acyclic);
    assert!(ont.relations["supersedes"].acyclic);

    let sym_acyclic = r#"version: 2
classes: {Note: {description: "N"}}
relations:
  see_also: {inverse: see_also, domain: [any], range: [any], weight: 0.3, symmetric: true, acyclic: true}
judge: {vocabulary: [see_also, none], direction: from_schema}
"#;
    assert!(
        Ontology::parse(sym_acyclic)
            .unwrap_err()
            .to_string()
            .contains("acyclic")
    );

    let sym_model_dir = r#"version: 2
classes: {Note: {description: "N"}}
relations:
  see_also: {inverse: see_also, domain: [any], range: [any], weight: 0.3, symmetric: true, direction: from_model}
judge: {vocabulary: [see_also, none], direction: from_schema}
"#;
    assert!(
        Ontology::parse(sym_model_dir)
            .unwrap_err()
            .to_string()
            .contains("from_model")
    );

    let unknown_disjoint = r#"version: 2
classes: {Note: {description: "N"}}
relations:
  part_of: {inverse: has_part, domain: [any], range: [any], weight: 1.0, disjoint_with: [ghost]}
judge: {vocabulary: [part_of, none], direction: from_schema}
"#;
    assert!(
        Ontology::parse(unknown_disjoint)
            .unwrap_err()
            .to_string()
            .contains("ghost")
    );
}

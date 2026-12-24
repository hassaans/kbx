//! Wave 1 safety, concurrency, and Unicode regressions for `kbx-core`.

use std::fs;
use std::path::Path;

use kbx_core::{
    EXAMPLE_ONTOLOGY, Exclusions, Graph, IndexError, IndexOptions, TypeDefaults, index_vault,
    infer_ontology,
};
use tempfile::TempDir;

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
}

#[test]
fn mass_deletion_guard_protects_large_vaults_until_full_flag_is_passed() {
    let dir = TempDir::new().unwrap();
    for i in 0..60 {
        write(
            dir.path(),
            &format!("notes/n-{i:03}.md"),
            &format!("---\nid: n-{i:03}\ntype: Concept\ntitle: Note {i}\n---\nBody {i}.\n"),
        );
    }
    let mut graph = Graph::open(&dir.path().join("graph.sqlite")).unwrap();
    let ex = Exclusions::new(dir.path(), &[]).unwrap();
    let report = index_vault(
        &mut graph,
        dir.path(),
        EXAMPLE_ONTOLOGY,
        &ex,
        &TypeDefaults::default(),
        &IndexOptions::default(),
    )
    .unwrap();
    assert_eq!(report.notes, 60);

    // Delete 35 of 60 notes (>50%): incremental run must refuse to wipe them.
    for i in 0..35 {
        fs::remove_file(dir.path().join(format!("notes/n-{i:03}.md"))).unwrap();
    }
    let err = index_vault(
        &mut graph,
        dir.path(),
        EXAMPLE_ONTOLOGY,
        &ex,
        &TypeDefaults::default(),
        &IndexOptions::default(),
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            IndexError::MassDeletion {
                gone: 35,
                existing: 60
            }
        ),
        "{err}"
    );
    assert_eq!(graph.stats().unwrap().nodes, 60);

    // Explicit `--full` proceeds intentionally.
    let full = index_vault(
        &mut graph,
        dir.path(),
        EXAMPLE_ONTOLOGY,
        &ex,
        &TypeDefaults::default(),
        &IndexOptions {
            full: true,
            ..IndexOptions::default()
        },
    )
    .unwrap();
    assert_eq!(full.notes, 25);
}

#[cfg(unix)]
#[test]
fn unreadable_directory_and_file_preserve_existing_graph_rows() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    write(
        dir.path(),
        "keep/a.md",
        "---\nid: keep-a\ntype: Concept\ntitle: Keep A\n---\nBody A.\n",
    );
    write(
        dir.path(),
        "locked_dir/b.md",
        "---\nid: lock-b\ntype: Concept\ntitle: Lock B\n---\nBody B.\n",
    );
    write(
        dir.path(),
        "other/c.md",
        "---\nid: lock-c\ntype: Concept\ntitle: Lock C\n---\nBody C.\n",
    );

    let mut graph = Graph::open(&dir.path().join("graph.sqlite")).unwrap();
    let ex = Exclusions::new(dir.path(), &[]).unwrap();
    let first = index_vault(
        &mut graph,
        dir.path(),
        EXAMPLE_ONTOLOGY,
        &ex,
        &TypeDefaults::default(),
        &IndexOptions::default(),
    )
    .unwrap();
    assert_eq!(first.notes, 3);

    // Restrict permissions on `locked_dir` and `other/c.md`. Skip if running
    // as root where chmod 0o000 is still readable. Change `other/c.md`'s size
    // before `chmod 0o000` so the `(mtime_ns, size)` fast path never skips
    // attempting `fs::read()` if a 1-second boundary crossed during `first`.
    let locked_dir = dir.path().join("locked_dir");
    let locked_file = dir.path().join("other/c.md");
    write(
        dir.path(),
        "other/c.md",
        "---\nid: lock-c\ntype: Note\ntitle: Lock C\n---\nC updated before lock.\n",
    );
    fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(&locked_file, fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable_works = fs::read_dir(&locked_dir).is_err() && fs::read(&locked_file).is_err();
    if unreadable_works {
        let report = index_vault(
            &mut graph,
            dir.path(),
            EXAMPLE_ONTOLOGY,
            &ex,
            &TypeDefaults::default(),
            &IndexOptions::default(),
        )
        .unwrap();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&locked_file, fs::Permissions::from_mode(0o644)).unwrap();

        assert_eq!(
            report.notes, 3,
            "unreadable dir/file must keep existing rows"
        );
        assert_eq!(report.removed, 0);
        assert_eq!(report.failed, 1);
        assert!(graph.node("lock-b").unwrap().is_some());
        assert!(graph.node("lock-c").unwrap().is_some());
        let causes: Vec<String> = report
            .causes()
            .into_iter()
            .map(|(c, _)| c.to_string())
            .collect();
        assert!(
            causes.iter().any(|c| c.contains("the file can't be read:")),
            "must report OS read error rather than UTF-8 error: {causes:?}"
        );
    } else {
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&locked_file, fs::Permissions::from_mode(0o644)).unwrap();
    }
}

#[test]
fn unicode_class_names_are_preserved_by_ontology_inference() {
    let dir = TempDir::new().unwrap();
    write(
        dir.path(),
        "notes/a.md",
        "---\nid: a\ntype: équipe\ntitle: Team\n---\nBody.\n",
    );
    write(
        dir.path(),
        "notes/b.md",
        "---\nid: b\ntype: 概念\ntitle: Concept\n---\nBody.\n",
    );
    let ex = Exclusions::new(dir.path(), &[]).unwrap();
    let inferred = infer_ontology(dir.path(), &ex, &TypeDefaults::default(), Some(1)).unwrap();
    assert!(
        inferred.ontology.classes.contains_key("Équipe"),
        "{:?}",
        inferred.ontology.classes.keys().collect::<Vec<_>>()
    );
    assert!(
        inferred.ontology.classes.contains_key("概念"),
        "{:?}",
        inferred.ontology.classes.keys().collect::<Vec<_>>()
    );
}

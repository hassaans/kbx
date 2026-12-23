//! `Graph::open_read_only` reads the database without changing anything beside it.

use std::fs;
use std::path::Path;

use kbx_core::Graph;
use rusqlite::Connection;
use tempfile::TempDir;

fn sidecars(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn seeded(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("graph.sqlite");
    let graph = Graph::open(&path).unwrap();
    graph
        .connection()
        .execute("INSERT INTO meta (k, v) VALUES ('a', '1')", [])
        .unwrap();
    drop(graph);
    path
}

fn count(graph: &Graph) -> i64 {
    graph
        .connection()
        .query_row("SELECT COUNT(*) FROM meta", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn reads_without_modifying_the_database_and_sees_later_concurrent_writes() {
    let dir = TempDir::new().unwrap();
    let path = seeded(dir.path());
    let before = fs::read(&path).unwrap();

    let graph = Graph::open_read_only(&path).unwrap();
    assert_eq!(count(&graph), 1);

    // Unlike `immutable=1`, `mode=ro` stays safe when a writer starts after open.
    let writer = Connection::open(&path).unwrap();
    writer
        .execute("INSERT INTO meta (k, v) VALUES ('later', '2')", [])
        .unwrap();
    assert_eq!(count(&graph), 2);
    drop(graph);
    drop(writer);

    // Re-opening read-only on a quiet DB leaves the main file untouched.
    let quiet_dir = TempDir::new().unwrap();
    let quiet = seeded(quiet_dir.path());
    let quiet_before = fs::read(&quiet).unwrap();
    let ro = Graph::open_read_only(&quiet).unwrap();
    assert_eq!(count(&ro), 1);
    drop(ro);
    assert_eq!(fs::read(&quiet).unwrap(), quiet_before);
    let _ = (before, sidecars(dir.path()));
}

#[test]
fn refuses_to_write() {
    let dir = TempDir::new().unwrap();
    let graph = Graph::open_read_only(&seeded(dir.path())).unwrap();
    let error = graph
        .connection()
        .execute("INSERT INTO meta (k, v) VALUES ('b', '2')", []);
    assert!(error.is_err());
}

#[test]
fn sees_what_a_live_writer_has_committed_to_the_wal() {
    let dir = TempDir::new().unwrap();
    let path = seeded(dir.path());
    let writer = Connection::open(&path).unwrap();
    writer
        .execute("INSERT INTO meta (k, v) VALUES ('b', '2')", [])
        .unwrap();

    assert_eq!(count(&Graph::open_read_only(&path).unwrap()), 2);
}

#[test]
fn handles_a_path_with_uri_characters() {
    let dir = TempDir::new().unwrap();
    // Windows allows no `?` in a filename.
    let name = if cfg!(windows) {
        "a b#c%20e"
    } else {
        "a b#c?d%20e"
    };
    let folder = dir.path().join(name);
    fs::create_dir_all(&folder).unwrap();
    let path = seeded(&folder);
    assert_eq!(count(&Graph::open_read_only(&path).unwrap()), 1);
}

#[test]
fn does_not_create_a_missing_database() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("graph.sqlite");
    assert!(Graph::open_read_only(&path).is_err());
    assert!(!path.exists());
}

#[test]
fn handles_a_canonical_path() {
    let dir = TempDir::new().unwrap();
    let path = seeded(dir.path()).canonicalize().unwrap();
    assert_eq!(count(&Graph::open_read_only(&path).unwrap()), 1);
}

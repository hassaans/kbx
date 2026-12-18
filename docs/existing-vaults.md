# Existing vaults

kbx needs nothing from an existing vault. A note with no `id`, `type` or `title`
is still indexed: kbx infers what the file doesn't state and keeps that in the
index. By default nothing writes to your notes, and that includes accepting a
link.

## What is inferred

Each key is settled on its own, and a key in the frontmatter always wins. A key
that is present but empty counts as absent. A file with no frontmatter is a note
with all three inferred.

| Key | Inferred from |
|---|---|
| `id` | the path from the vault root, see below |
| `title` | the first H1 with text in it, or else the file name without `.md` |
| `type` | `default_type` in `kbx.toml`, for the note's scope or else for the vault |

`kbx index` counts the notes it inferred something for, apart from those that
failed: `…, 6 inferred`. A file that can't be read as a note, such as one with
invalid YAML, still fails.

Inference only covers files kbx reads. What's [excluded](excluding.md), such as
`node_modules` or a path in `.gitignore`, isn't a note, so now that a file needs
no frontmatter to be indexed, `exclude` is how to keep one out.

## The id rule

An inferred id is the path's slug, then `-`, then the first 8 hex digits of the
SHA-256 of the path:

```
Projects/Alpha Plan.md  →  projects-alpha-plan-a5262ca6
```

The path has `/` separators and keeps its case and its `.md`. The slug is the
path without `.md`, lowercased, with its runs of letters and digits joined by
`-` and cut to 64 characters. A path with no letters or digits has the slug
`note`.

- **It's stable.** It depends on the path alone, so no other note can change it,
  and every run gets the same one.
- **It's safe from collisions.** `a/b.md`, `a-b.md` and `A/B.md` share a slug and
  differ in the digest. If two files still claim one id, kbx keeps the live note
  rather than a backup copy (see [Duplicate ids](#duplicate-ids) below) and
  `kbx lint` reports `id.duplicate`, as for ids you write yourself.
- **It follows the file.** Moving or renaming a note gives it a new id. Its open
  candidates are gone, and its rejections and strikes stay with the old id. To
  keep an id through a rename, put `id:` in the note yourself.

## Duplicate ids

When more than one file claims the same `id`, `kbx index` and `kbx lint` pick
the same winner and skip the rest. Both commands list each duplicate `id` with
the path kept, the paths skipped, and the count.

Which file wins goes by tier, lowest first:

1. **Live paths** — normal vault paths with no backup, archive, or underscore
   markers.
2. **Underscore- or dot-prefixed paths** — files inside a folder starting with
   `_` or `.`, or filenames starting with `_` (such as `_staging/` or `_drafts/`).
3. **Backup, archive, and copy paths** — files inside any parent folder
   containing a backup/archive word (`backup`, `backups`, `bak`, `archive`,
   `archives`, `archived`, `snapshot`, `snapshots`, `old`, `trash`, `quarantine`,
   `rollback`, `deprecated`, `copy`, `copies`, such as
   `_read-model-rollout-backup/...`), or filenames with a copy/backup suffix
   (`foo copy.md`, `foo copy 2.md`, `foo 2.md`, `foo (1).md`, `foo.bak.md`,
   `foo_backup.md`, `foo (conflicted copy).md`).

Within the same tier, the lowest slash path wins (lexicographic string order,
the same order SQLite uses).

To steer the choice yourself or keep backup trees out of the index altogether,
add them to `exclude` in `kbx.toml` (see [Excluding files](excluding.md)). If a
link targets a skipped duplicate's path or name and resolves to no live note,
`kbx lint` reports `link.unresolved` with the skipped path, the shared `id`,
and the path that was kept.

## Types

`kbx init` writes the global class and one for each scope:

```toml
default_type = "Note"  # the class of a note with no `type` key

[scope]  # per-scope `default_type`
People = { default_type = "Entity" }
Projects = { default_type = "Note" }
```

A `kbx.toml` from before this has neither, and every note gets `Note`. Changing
either makes the next `kbx index` rebuild.

`Note` is always a class, whether or not your ontology declares it, so an ontology
written before `Note` was added, such as the example `kbx init` wrote up to 0.1.3,
needs no change and kbx never edits it. Declare `Note` yourself to give it your own
description or `requires`. `see_also`, `part_of` and `contradicts` accept any class,
so notes of the default class can take those from the start. The other relations
name their classes, so give a scope a more specific class, or widen a relation, to
use them.

`kbx doctor` has a `types` row. It warns if a `default_type` other than `Note` isn't
a class in your ontology, and says what to add. It also lists the values of your notes' own `type` keys that the ontology lacks,
most common first. Those notes are indexed with the class they state, `kbx lint`
reports them as `type.unknown`, and relations that accept any class still work.

## What gets written

Nothing, by default. What's inferred stays in the index, and an accepted relation
stays in `.kbx/`: see [Accepted relations](review.md#accepted-relations). Such a
relation hangs on the inferred id, so renaming the note leaves it waiting, and
`kbx reject <cid>` clears it. Put `id:` in a note to keep its relations through a
rename.

With [`[write] frontmatter = true`](frontmatter-writer.md), only `kbx accept` and
`kbx apply` write to a note with an inferred key, and they write the relation
alone: see [the frontmatter writer](frontmatter-writer.md#notes-with-inferred-keys).
A link to such a note uses its path. `kbx suggest --stage` leaves the note alone, and
its candidates stay in `kbx review`. There is no migration command.

## Links

Links resolve as usual, so `[[Alpha Plan]]` in a body becomes a `mentions` edge.
`kbx lint` doesn't call a link by filename `link.unstable` when the target's id
is inferred: the path is all that id stands on, so there's nothing steadier to
link by.

A link with a folder in it can be a partial path, as in Obsidian. `[[people/ann]]`
reaches `companies/acme/people/ann.md` if that's the one note whose path ends that
way at a folder boundary, with or without the `.md`. It comes after the id, filename
and alias steps, so a note at `people/ann.md` wins, and unlike them it keeps the
case as written. If several notes match, the link stays hidden, as other ambiguous
links do, and `link.unresolved` says how many match. Obsidian would pick one for you,
but kbx won't guess at an edge. `./` and `../` links aren't read relative to the note.

An index built by 0.1.4 or earlier left these links hidden. The first `kbx index`
after upgrading rebuilds the index once to pick them up, with no `--full`, and keeps
your reviews, accepted relations and candidates.

The structural generators read those edges, so a vault with nothing but inline
links gets `common_neighbors`, `adamic_adar` and `two_hop_bridge` candidates from
the start: see [the generators](generators.md).

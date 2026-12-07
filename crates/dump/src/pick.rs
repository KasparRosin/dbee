//! Picking tables from a PostgreSQL custom-format archive: the `--use-list` that makes
//! `pg_restore` write only the picked tables and what belongs to them, built from the archive's
//! table of contents ([`crate::inspect::toc`]).
//!
//! A picked table brings its rows, its key and other constraints, its indexes, triggers, rules,
//! policies, column defaults, comments and grants, the sequences its columns own (with their
//! values), its partitions (each with what it brings) and what all of these need that is not a
//! table or view: their schemas, types, functions, extensions. A foreign key comes only when the
//! table it references is restored too. What cannot be placed is refused by name: a table that is
//! not in the archive or is not a table, and a picked table that needs a table or view that is not
//! restored (a partition without its partitioned table, a child without the table it inherits
//! from, a column of another table's row type).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use crate::inspect::TocEntry;

/// The most tables one pick may name.
pub const PICKED_MAX: usize = 10_000;

/// What a table depends on that cannot be restored without it.
const RELATIONS: [&str; 4] = ["TABLE", "VIEW", "MATERIALIZED VIEW", "FOREIGN TABLE"];

/// What belongs to a table and comes with it when everything it depends on is restored.
const BELONGS: [&str; 19] = [
    "TABLE DATA",
    "CONSTRAINT",
    "FK CONSTRAINT",
    "CHECK CONSTRAINT",
    "INDEX",
    "INDEX ATTACH",
    "TABLE ATTACH",
    "TRIGGER",
    "RULE",
    "POLICY",
    "ROW SECURITY",
    "DEFAULT",
    "SEQUENCE",
    "SEQUENCE OWNED BY",
    "SEQUENCE SET",
    "STATISTICS",
    "COMMENT",
    "ACL",
    "SECURITY LABEL",
];

/// Entries that set how the restore reads what follows; listed always.
const SETTINGS: [&str; 3] = ["ENCODING", "STDSTRINGS", "SEARCHPATH"];

/// The most passes over the table of contents the pick makes (each adds what the last one let in).
const PASSES: usize = 64;

/// Something a pick cannot place, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unplaced {
    /// The archive's word for it (`TABLE`, `VIEW`, …).
    pub desc: String,
    pub schema: String,
    pub name: String,
    pub why: String,
}

/// What a pick restores.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picked {
    /// The `--use-list` file's text: one dump id per line, in the archive's order.
    pub list: String,
    /// The tables restored, `(schema, name)`, in the archive's order: those picked and the
    /// partitions they bring.
    pub tables: Vec<(String, String)>,
    /// What belongs to a restored table and is left out because it also needs a table or view
    /// that is not restored (a policy, a rule, a trigger, a foreign key …), in the archive's
    /// order, at most [`LEFT_OUT_LISTED`]; `why` names what it needs.
    pub left_out: Vec<Unplaced>,
    /// How many such entries there are, listed or not.
    pub left_out_count: usize,
}

/// The views a pick leaves out, named when they read a picked table.
const VIEWS: [&str; 2] = ["VIEW", "MATERIALIZED VIEW"];

/// The most entries [`Picked::left_out`] lists.
pub const LEFT_OUT_LISTED: usize = 100;

/// The `--use-list` for the tables `picked` (`(schema, name)`) of the archive whose table of
/// contents is `toc`, or what cannot be placed.
pub fn use_list(toc: &[TocEntry], picked: &[(String, String)]) -> Result<Picked, Vec<Unplaced>> {
    let by_id: HashMap<i64, &TocEntry> = toc.iter().map(|e| (e.id, e)).collect();
    let mut unplaced = Vec::new();
    let mut set: HashSet<i64> = HashSet::new();
    for (schema, name) in picked {
        match toc.iter().find(|e| e.namespace == *schema && e.tag == *name && RELATIONS.contains(&e.desc.as_str())) {
            Some(e) if e.desc == "TABLE" => {
                set.insert(e.id);
            }
            Some(e) => unplaced.push(Unplaced {
                desc: e.desc.clone(),
                schema: schema.clone(),
                name: name.clone(),
                why: format!("{schema}.{name} is a {}, not a table: only tables are picked", e.desc.to_lowercase()),
            }),
            None => unplaced.push(Unplaced {
                desc: "TABLE".into(),
                schema: schema.clone(),
                name: name.clone(),
                why: format!("the archive holds no table {schema}.{name}"),
            }),
        }
    }
    if !unplaced.is_empty() {
        return Err(unplaced);
    }
    // A partitioned table brings its partitions, at every level.
    for _ in 0..PASSES {
        let before = set.len();
        // The attachment is tagged with the partition's name; its other table is the parent.
        let partitions: Vec<i64> = toc
            .iter()
            .filter(|e| e.desc == "TABLE ATTACH")
            .filter_map(|e| {
                let ends: Vec<&TocEntry> = e.deps.iter().filter_map(|d| by_id.get(d).copied()).filter(|t| t.desc == "TABLE").collect();
                let child = ends.iter().find(|t| t.tag == e.tag && t.namespace == e.namespace)?;
                let parent = ends.iter().find(|t| !(t.tag == e.tag && t.namespace == e.namespace))?;
                set.contains(&parent.id).then_some(child.id)
            })
            .collect();
        set.extend(partitions);
        if set.len() == before {
            break;
        }
    }
    let tables: HashSet<i64> = set.clone();
    // A partition picked without its partitioned table: the attachment names both.
    for e in toc.iter().filter(|e| e.desc == "TABLE ATTACH") {
        // The attachment is tagged with the partition's name.
        let ends: Vec<&TocEntry> = e.deps.iter().filter_map(|d| by_id.get(d).copied()).filter(|t| t.desc == "TABLE").collect();
        let child = ends.iter().find(|t| t.tag == e.tag && t.namespace == e.namespace);
        let parent = ends.iter().find(|t| !(t.tag == e.tag && t.namespace == e.namespace));
        if let (Some(child), Some(parent)) = (child, parent)
            && tables.contains(&child.id)
            && !tables.contains(&parent.id)
        {
            unplaced.push(Unplaced {
                desc: child.desc.clone(),
                schema: child.namespace.clone(),
                name: child.tag.clone(),
                why: format!(
                    "{}.{} is a partition of {}.{}, which is not picked: pick it too",
                    child.namespace, child.tag, parent.namespace, parent.tag
                ),
            });
        }
    }
    // What a table needs that is not a table: brought, or the table cannot be placed.
    for e in toc.iter().filter(|e| tables.contains(&e.id)) {
        match needs(e, &set, &by_id) {
            Ok(more) => set.extend(more),
            Err(r) => unplaced.push(Unplaced {
                desc: e.desc.clone(),
                schema: e.namespace.clone(),
                name: e.tag.clone(),
                why: format!(
                    "{}.{} needs the {} {}.{}, which is not picked: pick it too",
                    e.namespace,
                    e.tag,
                    r.desc.to_lowercase(),
                    r.namespace,
                    r.tag
                ),
            }),
        }
    }
    if !unplaced.is_empty() {
        return Err(unplaced);
    }
    // What belongs to what is restored, as long as everything it needs is placed.
    let unplaceable = reaching_unpicked(toc, &set);
    for _ in 0..PASSES {
        let before = set.len();
        for e in toc.iter().filter(|e| BELONGS.contains(&e.desc.as_str())) {
            if set.contains(&e.id) {
                continue;
            }
            // Through something restored other than a schema: a sequence or a grant that only
            // lies in a picked table's schema does not belong to the table.
            let through = |d: &i64| set.contains(d) && by_id.get(d).is_some_and(|x| x.desc != "SCHEMA");
            if !e.deps.iter().any(through) {
                continue;
            }
            if unplaceable.contains(&e.id) {
                continue;
            }
            if let Ok(more) = needs(e, &set, &by_id) {
                set.insert(e.id);
                set.extend(more);
            }
        }
        if set.len() == before {
            break;
        }
    }
    // What belongs to a restored table itself and was not let in: it needs something unpicked.
    // An entry on a table is tagged `<table> <name>`: it is that table's own.
    let restored_names: HashSet<(&str, &str)> =
        tables.iter().filter_map(|id| by_id.get(id)).filter(|t| t.desc == "TABLE").map(|t| (t.namespace.as_str(), t.tag.as_str())).collect();
    let own =
        |e: &TocEntry| e.tag.match_indices(' ').any(|(at, _)| e.tag.get(..at).is_some_and(|t| restored_names.contains(&(e.namespace.as_str(), t))));
    let mut left_out = Vec::new();
    let mut left_out_count = 0usize;
    // A view on a restored table is not restored with it: only tables are picked.
    let view = |e: &TocEntry| VIEWS.contains(&e.desc.as_str());
    for e in toc
        .iter()
        .filter(|e| !set.contains(&e.id) && e.deps.iter().any(|d| tables.contains(d)) && ((BELONGS.contains(&e.desc.as_str()) && own(e)) || view(e)))
    {
        left_out_count += 1;
        if left_out.len() < LEFT_OUT_LISTED {
            let why = match needs(e, &set, &by_id) {
                _ if view(e) => "it is a view, and only the picked tables are imported".to_owned(),
                Err(r) => format!("it needs the {} {}.{}, which is not picked", r.desc.to_lowercase(), r.namespace, r.tag),
                Ok(_) => "it needs a table or view that is not picked".to_owned(),
            };
            left_out.push(Unplaced { desc: e.desc.clone(), schema: e.namespace.clone(), name: e.tag.clone(), why });
        }
    }
    let mut list = String::new();
    let mut restored = Vec::new();
    for e in toc {
        if set.contains(&e.id) || SETTINGS.contains(&e.desc.as_str()) {
            let _ = writeln!(list, "{};", e.id);
        }
        if tables.contains(&e.id) {
            restored.push((e.namespace.clone(), e.tag.clone()));
        }
    }
    Ok(Picked { list, tables: restored, left_out, left_out_count })
}

/// The entries not in `set` that depend, at any depth through entries not in `set`, on a table or
/// view not in `set`: what [`needs`] refuses, found for all entries in one walk back from those
/// relations over the dependencies, so that a long chain is walked once, not once for each entry
/// that reaches it.
fn reaching_unpicked(toc: &[TocEntry], set: &HashSet<i64>) -> HashSet<i64> {
    let mut dependents: HashMap<i64, Vec<i64>> = HashMap::new();
    for e in toc {
        for d in &e.deps {
            dependents.entry(*d).or_default().push(e.id);
        }
    }
    let mut out = HashSet::new();
    let mut stack = Vec::new();
    for e in toc.iter().filter(|e| RELATIONS.contains(&e.desc.as_str()) && !set.contains(&e.id)) {
        if out.insert(e.id) {
            stack.push(e.id);
        }
    }
    while let Some(b) = stack.pop() {
        for x in dependents.get(&b).into_iter().flatten() {
            if !set.contains(x) && out.insert(*x) {
                stack.push(*x);
            }
        }
    }
    out
}

/// Every entry `e` depends on, at any depth, that is not in `set` yet: `Err` with the first table
/// or view among them, which a pick never brings unasked.
fn needs<'a>(e: &TocEntry, set: &HashSet<i64>, by_id: &HashMap<i64, &'a TocEntry>) -> Result<Vec<i64>, &'a TocEntry> {
    let mut out = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    let mut stack: Vec<i64> = e.deps.clone();
    while let Some(d) = stack.pop() {
        if set.contains(&d) || !seen.insert(d) {
            continue;
        }
        // A dependency on an entry the archive does not hold is the server's own object.
        let Some(dep) = by_id.get(&d).copied() else { continue };
        if RELATIONS.contains(&dep.desc.as_str()) {
            return Err(dep);
        }
        out.push(d);
        stack.extend(dep.deps.iter().copied());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(id: i64, desc: &str, ns: &str, tag: &str, deps: &[i64]) -> TocEntry {
        TocEntry { id, desc: desc.into(), namespace: ns.into(), tag: tag.into(), deps: deps.to_vec() }
    }

    fn ids(list: &str) -> Vec<i64> {
        list.lines().map(|l| l.trim_end_matches(';').parse().unwrap()).collect()
    }

    fn pick(toc: &[TocEntry], tables: &[(&str, &str)]) -> Result<Picked, Vec<Unplaced>> {
        use_list(toc, &tables.iter().map(|(s, n)| ((*s).to_owned(), (*n).to_owned())).collect::<Vec<_>>())
    }

    /// A schema `sc` with `p` (a serial key, an index, a trigger on a function) and `c`
    /// referencing it, and `other` beside them.
    fn shop() -> Vec<TocEntry> {
        vec![
            e(1, "ENCODING", "", "ENCODING", &[]),
            e(2, "SCHEMA", "", "sc", &[]),
            e(3, "FUNCTION", "sc", "stamp()", &[2]),
            e(4, "TABLE", "sc", "p", &[2]),
            e(5, "SEQUENCE", "sc", "p_id_seq", &[2]),
            e(6, "SEQUENCE OWNED BY", "sc", "p_id_seq", &[5, 4]),
            e(7, "TABLE", "sc", "c", &[2]),
            e(8, "TABLE", "sc", "other", &[2]),
            e(9, "DEFAULT", "sc", "p id", &[4, 5]),
            e(10, "TABLE DATA", "sc", "p", &[4]),
            e(11, "TABLE DATA", "sc", "c", &[7]),
            e(12, "TABLE DATA", "sc", "other", &[8]),
            e(13, "SEQUENCE SET", "sc", "p_id_seq", &[5]),
            e(14, "CONSTRAINT", "sc", "p p_pkey", &[4]),
            e(15, "INDEX", "sc", "p_name", &[4]),
            e(16, "TRIGGER", "sc", "p stamp", &[4, 3]),
            e(17, "FK CONSTRAINT", "sc", "c c_p_fkey", &[7, 14]),
            e(18, "VIEW", "sc", "v", &[4]),
            e(19, "ACL", "", "SCHEMA sc", &[2]),
        ]
    }

    /// A picked table brings its key, index, trigger and its function, owned sequence with its
    /// value, default, rows and schema; nothing of another table, no view, not the schema's grant.
    #[test]
    fn a_picked_table_brings_what_belongs_to_it() {
        let p = pick(&shop(), &[("sc", "p")]).unwrap();
        assert_eq!(ids(&p.list), [1, 2, 3, 4, 5, 6, 9, 10, 13, 14, 15, 16]);
        assert_eq!(p.tables, [("sc".to_owned(), "p".to_owned())]);
    }

    /// What belongs to a picked table and also needs an unpicked one (a foreign key, a policy,
    /// a rule) is left out and named with what it needs; a view on a picked table is left out and
    /// named as a view; what belongs to an unpicked table is not named.
    #[test]
    fn a_pick_names_what_it_leaves_out_of_a_picked_table() {
        let mut toc = shop();
        toc.push(e(20, "POLICY", "sc", "c pol", &[7, 8]));
        toc.push(e(21, "RULE", "sc", "c audit", &[7, 8]));
        toc.push(e(22, "COMMENT", "sc", "POLICY pol ON c", &[20]));
        let p = pick(&toc, &[("sc", "c")]).unwrap();
        let named: Vec<(&str, &str, &str)> = p.left_out.iter().map(|u| (u.desc.as_str(), u.name.as_str(), u.why.as_str())).collect();
        assert_eq!(
            named,
            [
                ("FK CONSTRAINT", "c c_p_fkey", "it needs the table sc.p, which is not picked"),
                ("POLICY", "c pol", "it needs the table sc.other, which is not picked"),
                ("RULE", "c audit", "it needs the table sc.other, which is not picked"),
            ]
        );
        assert_eq!(p.left_out_count, 3);
        let view = [("VIEW", "v", "it is a view, and only the picked tables are imported")];
        let p = pick(&toc, &[("sc", "c"), ("sc", "p"), ("sc", "other")]).unwrap();
        let named: Vec<(&str, &str, &str)> = p.left_out.iter().map(|u| (u.desc.as_str(), u.name.as_str(), u.why.as_str())).collect();
        assert_eq!((named.as_slice(), p.left_out_count), (&view[..], 1));
        let p = pick(&toc, &[("sc", "p")]).unwrap();
        assert_eq!(p.left_out_count, 1, "{:?}", p.left_out);
        // A policy of the unpicked sc.c that reads the picked sc.p is sc.c's, not sc.p's.
        toc.push(e(23, "POLICY", "sc", "c reads_p", &[7, 4]));
        let p = pick(&toc, &[("sc", "p")]).unwrap();
        let named: Vec<(&str, &str, &str)> = p.left_out.iter().map(|u| (u.desc.as_str(), u.name.as_str(), u.why.as_str())).collect();
        assert_eq!((named.as_slice(), p.left_out_count), (&view[..], 1));
        // A view on an unpicked table only is not named.
        let p = pick(&toc, &[("sc", "c")]).unwrap();
        assert!(p.left_out.iter().all(|u| u.desc != "VIEW"), "{:?}", p.left_out);
    }

    /// A foreign key comes only when both of its tables do.
    #[test]
    fn a_foreign_key_only_with_both_ends() {
        let alone = pick(&shop(), &[("sc", "c")]).unwrap();
        assert_eq!(ids(&alone.list), [1, 2, 7, 11]);
        let both = pick(&shop(), &[("sc", "c"), ("sc", "p")]).unwrap();
        assert!(ids(&both.list).contains(&17), "{both:?}");
    }

    /// A partitioned table brings its partitions and their attachments, at every level; a
    /// partition picked without its partitioned table is refused by name.
    #[test]
    fn partitions_come_with_their_table() {
        let toc = vec![
            e(2, "SCHEMA", "", "sc", &[]),
            e(3, "TABLE", "sc", "pt", &[2]),
            e(4, "TABLE", "sc", "pt1", &[2, 3]),
            e(5, "TABLE", "sc", "pt1a", &[2, 4]),
            e(6, "TABLE ATTACH", "sc", "pt1", &[3, 4]),
            e(7, "TABLE ATTACH", "sc", "pt1a", &[4, 5]),
            e(8, "TABLE DATA", "sc", "pt1a", &[5]),
            e(9, "INDEX", "sc", "pt_k", &[3]),
            e(10, "INDEX", "sc", "pt1a_k", &[5]),
            e(11, "INDEX ATTACH", "sc", "pt1a_k", &[9, 10]),
        ];
        let p = pick(&toc, &[("sc", "pt")]).unwrap();
        assert_eq!(ids(&p.list), [2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(p.tables.len(), 3);
        let e = pick(&toc, &[("sc", "pt1a")]).unwrap_err();
        assert_eq!((e[0].schema.as_str(), e[0].name.as_str()), ("sc", "pt1a"));
        assert!(e[0].why.contains("sc.pt1"), "{e:?}");
    }

    /// A table the archive does not hold, and a view, are refused by name.
    #[test]
    fn what_is_not_a_table_of_the_archive_is_refused() {
        let e = pick(&shop(), &[("sc", "v"), ("sc", "nope"), ("sc", "p")]).unwrap_err();
        let named: Vec<_> = e.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(named, ["v", "nope"]);
    }

    /// Many entries belonging to a picked table that each reach, through a long chain of
    /// functions, a view that is not picked: each is left out, and the pick answers in time,
    /// the chain walked once rather than once for each entry.
    #[test]
    fn a_long_chain_to_an_unpicked_view_is_walked_once() {
        const N: i64 = 10_000;
        let mut toc = vec![e(1, "SCHEMA", "", "s", &[]), e(2, "TABLE", "s", "t", &[1]), e(3, "VIEW", "s", "v", &[1])];
        let chain = 10;
        for i in 0..N {
            let next = if i + 1 < N { chain + i + 1 } else { 3 };
            toc.push(e(chain + i, "FUNCTION", "s", &format!("f{i}"), &[next]));
        }
        let comments = chain + N;
        for i in 0..N {
            toc.push(e(comments + i, "COMMENT", "s", &format!("c{i}"), &[2, chain]));
        }
        let started = std::time::Instant::now();
        let p = pick(&toc, &[("s", "t")]).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(3), "{:?}", started.elapsed());
        assert_eq!(ids(&p.list), [1, 2], "the schema and the table, none of the comments or functions");
    }

    proptest::proptest! {
        /// Any table of contents (dependencies in circles, on entries it lacks, on themselves)
        /// and any pick: an answer, no panic; every listed id is one of the archive's.
        #[test]
        fn any_table_of_contents_any_pick(
            entries in proptest::collection::vec((0usize..8, 0i64..40, proptest::collection::vec(0i64..40, 0..5)), 0..40),
            picked in proptest::collection::vec(0i64..40, 0..4),
        ) {
            let descs = ["TABLE", "TABLE DATA", "INDEX", "FK CONSTRAINT", "TABLE ATTACH", "SCHEMA", "VIEW", "SEQUENCE"];
            let toc: Vec<TocEntry> = entries.iter().map(|(d, id, deps)| e(*id, descs[*d], "s", &format!("t{id}"), deps)).collect();
            let picked: Vec<(String, String)> = picked.iter().map(|i| ("s".to_owned(), format!("t{i}"))).collect();
            if let Ok(p) = use_list(&toc, &picked) {
                for id in ids(&p.list) {
                    proptest::prop_assert!(toc.iter().any(|t| t.id == id));
                }
            }
        }
    }
}

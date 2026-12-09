//! PROTOCOL.md's contract inventory (its section 2) and the store's layout table name the same
//! files and directories: an entry added to, dropped from or renamed in only one of the two fails
//! here.

use std::collections::BTreeSet;
use std::path::Path;

use coreslot_core::store::layout::LAYOUT;

/// The file and directory items of PROTOCOL.md section 2's table, as (name, is a directory), in
/// the order of the table, and apart the names of the items outside the format. An item's name is
/// its first backquoted word, without the trailing `/` of a directory; the rows of bodies, fields,
/// environment variables and transitions are skipped.
fn inventory(doc: &str) -> (Vec<(String, bool)>, Vec<String>) {
    let Some(section) = doc
        .split("\n## ")
        .find(|s| s.starts_with("2. Contract inventory\n"))
    else {
        panic!("PROTOCOL.md has no \"## 2. Contract inventory\" section");
    };
    let (mut items, mut outside) = (Vec::new(), Vec::new());
    for line in section.lines() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        // | Item | Kind | Defined in |
        let &["", item, kind, _, ""] = cells.as_slice() else {
            continue;
        };
        let dir = kind.starts_with("directory");
        if kind != "file" && !dir {
            continue;
        }
        let Some(name) = item.split('`').nth(1) else {
            panic!("section 2's row {item:?} names no item in backquotes");
        };
        let name = name.trim_end_matches('/').to_owned();
        match item.contains("outside the format") {
            true => outside.push(name),
            false => items.push((name, dir)),
        }
    }
    (items, outside)
}

#[test]
fn the_contract_inventory_and_the_layout_name_the_same_entries() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let doc = std::fs::read_to_string(root.join("PROTOCOL.md")).unwrap();
    let (rows, outside) = inventory(&doc);
    let listed: BTreeSet<(String, bool)> = rows.iter().cloned().collect();
    assert_eq!(
        listed.len(),
        rows.len(),
        "section 2 lists an item twice: {rows:?}"
    );
    let layout: BTreeSet<(String, bool)> =
        LAYOUT.iter().map(|r| (r.name.to_owned(), r.dir)).collect();
    let only_listed: Vec<_> = listed.difference(&layout).collect();
    let only_layout: Vec<_> = layout.difference(&listed).collect();
    assert!(
        only_listed.is_empty() && only_layout.is_empty(),
        "in PROTOCOL.md section 2 and not in the layout: {only_listed:?}; \
         in the layout and not in section 2: {only_layout:?}"
    );
    // A directory outside the format is one no client of the format reads or resets.
    let laid_out: Vec<&String> = (outside.iter())
        .filter(|n| LAYOUT.iter().any(|r| r.name == n.as_str()))
        .collect();
    assert!(
        !outside.is_empty() && laid_out.is_empty(),
        "outside the format, yet in the layout: {laid_out:?}"
    );
}

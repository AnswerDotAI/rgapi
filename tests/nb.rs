use rgapi::{NbOptions, RgOptions, SearchKind::*, WalkOptions, block_iter, compile_regex, nb_search, rg, search_text};
use std::fs;

#[test]
fn max_count_caps_matched_cells_and_lines() {
    let dir = std::env::temp_dir().join(format!("rgapi-maxcount-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a.txt"), "skip\nhit 1\nafter 1\n\nhit 2\nafter 2\n").unwrap();
    let cells = r#"{"cells":[{"id":"c0","source":"a"},{"id":"c1","source":"hit 1"},{"id":"c2","source":"b"},{"id":"c3","source":"hit 2"}]}"#;
    fs::write(dir.join("a.ipynb"), cells).unwrap();
    let walk = |f| WalkOptions { roots: vec![dir.join(f)], ignore: false, ..Default::default() };
    let rg_at = |a, n| rg(&RgOptions { walk: walk("a.txt"), pattern: "hit".into(), after_context: a, max_count: n, ..Default::default() }).unwrap();
    let blk_at = |n| {
        block_iter(&RgOptions { walk: walk("a.txt"), pattern: "hit".into(), max_count: n, ..Default::default() }).unwrap().collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let nb_at = |c, n| nb_search(&NbOptions { walk: walk("a.ipynb"), pattern: "hit".into(), cell_context: c, max_count: n, ..Default::default() }).unwrap();
    assert_eq!(rg_at(1, Some(1)).iter().map(|l| (l.line_number, l.kind)).collect::<Vec<_>>(), [(2, Match), (3, After)]);
    assert_eq!(blk_at(Some(1)).iter().map(|b| b.block_index).collect::<Vec<_>>(), [0]);
    assert_eq!(nb_at(0, Some(1)).iter().map(|c| c.cell_id.as_str()).collect::<Vec<_>>(), ["c1"]);
    assert_eq!(nb_at(1, Some(1)).iter().map(|c| (c.cell_id.as_str(), c.kind)).collect::<Vec<_>>(), [("c0", "context"), ("c1", "match"), ("c2", "context")]);
    assert!(rg_at(0, Some(0)).is_empty() && blk_at(Some(0)).is_empty() && nb_at(0, Some(0)).is_empty());
    // Default empty exts in nb_iter filters directory walks to .ipynb (skipping non-JSON a.txt).
    let dir_nb = nb_search(&NbOptions { walk: WalkOptions { roots: vec![dir.clone()], ignore: false, ..Default::default() }, pattern: "hit".into(),
        ..Default::default() }).unwrap();
    assert_eq!(dir_nb.iter().map(|c| c.cell_id.as_str()).collect::<Vec<_>>(), ["c1", "c3"]);
    // search_text derives multiline from matcher and computes SearchLine::lnhash on demand.
    let ml = compile_regex(r"a\nb", None, false, true).unwrap();
    let hits = search_text("t".into(), "a\nb\n", &ml, 0, 0).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].lnhash().starts_with("1|") && hits[0].matches.len() == 1);
    let _ = fs::remove_dir_all(&dir);
}

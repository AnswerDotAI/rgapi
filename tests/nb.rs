use rgapi::{NbOptions, RgOptions, SearchKind::*, WalkOptions, block_iter, nb_search, rg};
use std::fs;

#[test]
fn parse_prompt_source_without_reply() {
    let nb = rgapi::parse_notebook(
        br#"{
        "metadata": {"kernelspec": {"language": "python"}, "language_info": {"name":"ruby"}},
        "cells":[{"cell_type":"code", "metadata":{"solveit_ai":true, "nbdev":{"export":true}},
            "source":["%%prompt\n","Question"],
            "outputs":[{"output_type":"display_data","data":{"text/markdown":"Answer"}}]}]
    }"#,
    )
    .unwrap();
    assert_eq!(nb.language.as_deref(), Some("python"));
    let cell = &nb.cells[0];
    assert_eq!(cell.id, "0");
    assert_eq!(cell.source, "%%prompt\nQuestion");
    assert_eq!(cell.nbdev["export"], "true");
    let other = rgapi::parse_notebook(br#"{"metadata":{"language_info":{"name":"ruby"}}}"#).unwrap();
    assert_eq!(other.language.as_deref(), Some("ruby"));
}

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
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn heading_line_skips_blank_and_directives() {
    assert_eq!(rgapi::heading_line("\n#| hide\n## Intro\nbody"), Some((2, "## Intro")));
    assert_eq!(rgapi::heading_level("\n#| hide\n## Intro\nbody"), 2);
    assert_eq!(rgapi::heading_line("  #| not directive\n# Title"), None);
    assert_eq!(rgapi::heading_line("## !not word"), None);
}

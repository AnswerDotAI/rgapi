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

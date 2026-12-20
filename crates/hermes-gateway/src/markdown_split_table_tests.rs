use super::*;

#[test]
fn gfm_table_cell_count_splits_on_every_unescaped_pipe_as_on_main() {
    let divider = |cells: usize| format!("|{}", " --- |".repeat(cells));
    for (row, cells) in [
        ("|", 1),
        ("||", 1),
        ("| a |", 1),
        ("| a", 1),
        ("a |", 1),
        ("|||", 2),
        ("| a | b |", 2),
        ("| a ||", 2),
        ("|| a |", 2),
        ("| a | | c |", 3),
        ("a | b | c", 3),
        ("  | a | | c |  ", 3),
        ("| `a | b` | c |", 3),
        ("| `|` |", 2),
        ("| `a | b` | | c |", 4),
        ("| ``a `|` b`` | c |", 3),
        ("| don`t | b |", 2),
        ("| \\`a | b` |", 2),
        ("| `a \\| b` | c |", 2),
        ("| a \\| b |", 1),
        ("| a \\\\| b |", 2),
        ("| a | b \\|", 2),
        ("| a | b \\\\|", 2),
        ("\\| a | b |", 2),
        ("| a | b \\", 2),
    ] {
        assert!(
            gfm_table_header_matches_divider(row, &divider(cells)),
            "{row:?} should have {cells} cells"
        );
        for other in [cells - 1, cells + 1] {
            assert!(
                !gfm_table_header_matches_divider(row, &divider(other)),
                "{row:?} should not have {other} cells"
            );
        }
    }
}

#[test]
fn gfm_table_header_with_backticked_pipe_carries_across_chunks() {
    let rows = "| 1 | 2 | 3 |\n| 4 | 5 | 6 |\n| 7 | 8 | 9 |\n| 0 | 1 | 2 |";
    let header = "| `a | b` | c |\n| --- | --- | --- |\n";
    let chunks = split_markdown(&format!("{header}{rows}"), 64);
    assert!(chunks.len() >= 2, "chunks={chunks:?}");
    for chunk in &chunks {
        assert!(chunk.starts_with(header), "missing header in {chunk:?}");
    }

    let not_a_table = "| `a | b` | c |\n| --- | --- |\n";
    let chunks = split_markdown(&format!("{not_a_table}{rows}"), 64);
    assert!(chunks.len() >= 2, "chunks={chunks:?}");
    assert!(
        chunks[1..].iter().all(|chunk| !chunk.starts_with("| `a")),
        "header carried for a non-table: {chunks:?}"
    );
}

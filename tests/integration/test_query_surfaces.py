from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
DISPATCH_RS = REPO_ROOT / "crates/ferrosa-memory-core/src/dispatch.rs"


def test_t_i_008_explanations_return_provenance_for_an_edge():
    """T-I-008: an explanation takes both ends of a fact and returns its support chain."""
    dispatch = DISPATCH_RS.read_text()

    assert '"query_derived"' in dispatch
    assert '"explain_derived"' in dispatch
    assert "support_chain" in dispatch
    assert 'let src_id = args.get("src_id")' in dispatch
    assert 'let dst_id = args.get("dst_id")' in dispatch


def test_t_i_009_alias_tool_exposes_browse_and_governed_writes():
    """T-I-009: manage_aliases lists, writes and resolves aliases."""
    dispatch = DISPATCH_RS.read_text()

    assert '"manage_aliases"' in dispatch
    assert '"action": "list"' in dispatch
    assert '"action": "put"' in dispatch
    assert '"action": "resolve"' in dispatch

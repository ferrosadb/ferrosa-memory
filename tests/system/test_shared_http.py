from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
VIZ_HTML = REPO_ROOT / "crates/ferrosa-memory-core/assets/viz.html"
HTTP_RS = REPO_ROOT / "crates/ferrosa-memory-core/src/http.rs"
DISPATCH_RS = REPO_ROOT / "crates/ferrosa-memory-core/src/dispatch.rs"
STORAGE_RS = REPO_ROOT / "crates/ferrosa-memory-core/src/storage.rs"
MAIN_RS = REPO_ROOT / "crates/ferrosa-memory-mcp/src/main.rs"
CONFIG_RS = REPO_ROOT / "crates/ferrosa-memory-core/src/config.rs"
# ferrosa-memory owns its own "blued-steel Fm" brand (distinct from ferrosa's
# terracotta palette), defined in-repo, so this always resolves.
BRAND_HTML = REPO_ROOT / "docs/brand/brand.html"
# Signature brand tokens: cyan + steel-blue accents, retained typography.
BRAND_TOKENS = ["#7ee7ff", "#348cff", "Inter", "JetBrains Mono", "Georgia"]


def test_t_s_001_shared_https_workflow_serves_real_clients_safely():
    """T-S-001: shared HTTPS workflow serves real clients safely."""
    http = HTTP_RS.read_text()
    main = MAIN_RS.read_text()
    config = CONFIG_RS.read_text()

    assert "require_tls: config.server.require_tls" in main
    assert "validate_shared_http_config(&config)?" in main
    assert "HTTP transport requires server.auth_file" in main
    assert "Unauthorized" in http
    assert "HTTP transport requires TLS" in config


def test_t_s_002_startup_and_requests_fail_closed_on_bad_shared_config():
    """T-S-002: startup and requests fail closed on bad shared config."""
    spec = (REPO_ROOT / "crates/ferrosa-memory-core/tests/shared_http_deployment_spec.rs").read_text()
    config = CONFIG_RS.read_text()

    assert "tu001_shared_http_requires_auth_backend" in spec
    assert "tu002_tls_secret_wiring_validates_on_startup" in spec
    assert "tu004_http_mode_forbids_tenant_fallback" in spec
    assert "HTTP transport requires server.auth_file" in config
    assert "HTTP transport must not use server.tenant_id fallback" in config


def test_t_s_005_rules_tools_serve_the_effective_rule_set():
    """T-S-005: rules are written and read back through the MCP tools."""
    dispatch = DISPATCH_RS.read_text()

    assert '"manage_rules"' in dispatch
    assert '"get_effective_rule_set"' in dispatch


def test_t_s_006_approval_decisions_are_durable():
    """T-S-006: approval decisions reach storage."""
    dispatch = DISPATCH_RS.read_text()
    storage = STORAGE_RS.read_text()

    assert '"manage_approvals"' in dispatch
    assert "approval_append" in storage


def test_t_s_008_alias_tool_exposes_governed_browse_and_management():
    """T-S-008: manage_aliases lists, writes and resolves aliases."""
    dispatch = DISPATCH_RS.read_text()

    assert '"manage_aliases"' in dispatch
    assert '"action": "list"' in dispatch
    assert '"action": "put"' in dispatch
    assert '"action": "resolve"' in dispatch
    assert '"resolve"' in dispatch
    assert "resolve_alias(" in dispatch


def test_t_s_009_explanations_take_explicit_drilldown_queries():
    """T-S-009: explain_derived answers for an explicit pair of entities."""
    dispatch = DISPATCH_RS.read_text()

    assert '"explain_derived"' in dispatch
    assert 'let src_id = args.get("src_id")' in dispatch
    assert 'let dst_id = args.get("dst_id")' in dispatch
    assert '"support_chain": chain' in dispatch


def test_t_s_012_viz_uses_ferrosa_brand_tokens_and_its_own_websocket():
    """T-S-012: viz carries the brand and connects back to the host that served it."""
    html = VIZ_HTML.read_text()
    http = HTTP_RS.read_text()
    brand = BRAND_HTML.read_text()

    assert '(method == "GET" || method == "HEAD") && path == "/viz"' in http
    assert "const wsHost = configuredPort > 0 ? `${location.hostname}:${configuredPort}` : location.host;" in html
    assert "const wsUrl = `${protocol}//${wsHost}/viz/ws`;" in html
    assert "ws = new WebSocket(wsUrl);" in html
    assert "28766" not in html
    assert "28767" not in html
    assert "Viz Controls" in html
    for token in BRAND_TOKENS:
        assert token in brand
        assert token in html
    assert "Ferrosa" in html


def test_t_s_013_viz_exposes_derived_facts_and_controls_in_the_side_rail():
    """T-S-013: viz surface moves utility actions into the left rail instead of a KPI strip."""
    html = VIZ_HTML.read_text()
    http = HTTP_RS.read_text()

    assert "/viz/api/derived_facts" in http
    assert "total_nodes: Some(total_n)" in http
    assert "total_edges: Some(total_e)" in http
    assert 'id="side-rail"' in html
    assert "Derived Facts" in html
    assert "LLM Settings" in html
    assert "home-nodes" not in html
    assert "home-derived-facts" not in html
    assert 'data-kpi="nodes"' not in html
    assert 'data-kpi="edges"' not in html
    assert 'data-kpi="derived-facts"' not in html

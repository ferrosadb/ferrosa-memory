"""Contract checks for the shipped HTTP-auth example tenant boundary."""

from __future__ import annotations

import tomllib
import unittest
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_CONFIG = REPO_ROOT / "config" / "ferrosa-memory.example.toml"
SINGLE_USER_AUTH = REPO_ROOT / "examples" / "http-auth-single-tenant.toml"
MULTI_TENANT_AUTH = REPO_ROOT / "examples" / "http-auth-multi-tenant.toml"


def load_toml(path: Path) -> dict:
    with path.open("rb") as source:
        return tomllib.load(source)


class HttpAuthTenantContractTests(unittest.TestCase):
    def test_no_install_ships_with_a_shared_tenant(self):
        """The server creates each install's tenant on its first start. A fixed one
        in the template would give every install the same tenant."""
        self.assertNotIn("tenant_id", load_toml(DEFAULT_CONFIG)["server"])

    def test_single_user_auth_example_says_which_tenant_to_use(self):
        """Its tenant is a placeholder, so moving a stdio install to HTTP keeps the
        memories only if the reader is told to put the saved id there."""
        principals = load_toml(SINGLE_USER_AUTH)["principal"]
        self.assertEqual(len(principals), 1)
        self.assertEqual(principals[0]["username"], "ferrosa_user")
        self.assertEqual(
            principals[0]["tenant_id"], "00000000-0000-0000-0000-000000000001"
        )
        self.assertIn(".tenant-id", SINGLE_USER_AUTH.read_text())

    def test_multi_tenant_example_keeps_principal_tenants_distinct(self):
        auth_example = load_toml(MULTI_TENANT_AUTH)
        tenants = {principal["tenant_id"] for principal in auth_example["principal"]}

        self.assertGreater(len(tenants), 1)

"""Tests for the LoCoMo cleanroom's generated memory.toml."""

import importlib.util
import tomllib
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "cleanroom.py"
spec = importlib.util.spec_from_file_location("cleanroom", SCRIPT)
cleanroom = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cleanroom)

STATE = {
    "root": "/r",
    "keyspace": "fmem_bench_test",
    "ports": {"memory_http": 1, "cql": 2, "bolt": 3, "graph": 4},
    "embedding": {
        "provider": "llamacpp",
        "url": "http://127.0.0.1:8080",
        "model": "nomic",
        "dimensions": 768,
    },
}


class MemoryTomlTest(unittest.TestCase):
    def test_an_empty_ner_model_is_written_so_ner_is_off(self):
        config = tomllib.loads(cleanroom.memory_toml(STATE, ner_model=""))
        self.assertEqual(config["embeddings"]["ner_model"], "")

    def test_a_named_ner_model_is_written(self):
        config = tomllib.loads(cleanroom.memory_toml(STATE, ner_model="qwen3.5:27b"))
        self.assertEqual(config["embeddings"]["ner_model"], "qwen3.5:27b")

    def test_without_the_flag_the_server_default_stands(self):
        config = tomllib.loads(cleanroom.memory_toml(STATE))
        self.assertNotIn("ner_model", config["embeddings"])


class IsolationTest(unittest.TestCase):
    def test_homes_and_logs_stay_under_the_root(self):
        env = cleanroom.server_env(Path("/r"), {"HOME": "/home/me", "PATH": "/bin"})
        self.assertEqual(env["PATH"], "/bin")
        for name in ("HOME", "FERROSA_CONFIG", "FERROSA_DATA_DIR",
                     "FERROSA_MEMORY_CONFIG", "FERROSA_MEMORY_DEBUG_LOG_DIR"):
            self.assertEqual(Path(env[name]).parts[:2], ("/", "r"), name)

    def test_the_ports_of_a_server_in_daily_use_are_known(self):
        self.assertLessEqual({9042, 19042, 18765}, cleanroom.LIVE_PORTS)


if __name__ == "__main__":
    unittest.main()

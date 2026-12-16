"""Negative controls for the consumer receipt's source and population gates."""
import copy
import json
from pathlib import Path
import tempfile
import subprocess
import sys
import unittest

sys.dont_write_bytecode = True
import auctioneer_consumer as consumer


REVISION = "a" * 40
SDK_COMMIT = "b" * 40
AU_SOURCE = f"git+{consumer.AUCTIONEER}?rev={REVISION}#{REVISION}"
SDK_SOURCE = f"git+{consumer.SDK}?tag=v1.0.0#{SDK_COMMIT}"


def source_fixture():
    declaration = {"git": consumer.AUCTIONEER, "rev": REVISION}
    manifest = {"workspace": {"dependencies": {
        name: dict(declaration) for name in consumer.DEPENDENCIES}},
        "patch": {"crates-io": {name: dict(declaration) for name in consumer.PATCHES}}}
    manifest["workspace"]["dependencies"]["edgezero-core"] = {"git": consumer.SDK, "tag": "v1.0.0"}
    lock = {"package": [{"name": "auctioneer-openrtb", "source": AU_SOURCE},
                        {"name": "edgezero-core", "source": SDK_SOURCE}]}
    return manifest, lock


def package(name, source):
    return {"id": name, "name": name, "version": "0.1.0", "source": source}


class ConsumerControls(unittest.TestCase):
    def test_accepts_consistent_canonical_sources(self):
        manifest, lock = source_fixture()
        facts = consumer.source_identity(manifest, lock)
        self.assertEqual(facts["auctioneer_revision"], REVISION, "should preserve exact supplied source")
        self.assertEqual(facts["sdk_commit"], SDK_COMMIT, "should preserve official SDK commit")

    def test_rejects_a_stale_root_patch(self):
        manifest, lock = source_fixture()
        manifest["patch"]["crates-io"]["regex-automata"]["rev"] = "c" * 40
        with self.assertRaisesRegex(ValueError, "one immutable"):
            consumer.source_identity(manifest, lock)

    def test_rejects_noncanonical_dependency(self):
        manifest, lock = source_fixture()
        manifest["workspace"]["dependencies"]["auctioneer-config"]["git"] = "https://example.com/source"
        with self.assertRaisesRegex(ValueError, "canonical"):
            consumer.source_identity(manifest, lock)

    def test_rejects_mixed_locked_auctioneer_sources(self):
        manifest, lock = source_fixture()
        lock["package"].append({"name": "auctioneer-config", "source": AU_SOURCE.replace(REVISION, "c" * 40)})
        with self.assertRaisesRegex(ValueError, "Every locked Auctioneer"):
            consumer.source_identity(manifest, lock)

    def test_rejects_mixed_sdk_sources(self):
        manifest, lock = source_fixture()
        lock["package"].append({"name": "edgezero-macros", "source": SDK_SOURCE.replace(SDK_COMMIT, "c" * 40)})
        with self.assertRaisesRegex(ValueError, "one source"):
            consumer.source_identity(manifest, lock)

    def test_rejects_sdk_tag_lock_disagreement(self):
        manifest, lock = source_fixture()
        manifest["workspace"]["dependencies"]["edgezero-core"]["tag"] = "v2.0.0"
        with self.assertRaisesRegex(ValueError, "official tag"):
            consumer.source_identity(manifest, lock)

    def test_does_not_credit_empty_or_ignored_only_selection(self):
        for output in ["", "test result: ok. 0 passed; 0 failed; 4 ignored; 0 measured; 0 filtered out; finished in 0.01s"]:
            with self.subTest(output=output), self.assertRaisesRegex(ValueError, "nonempty"):
                consumer.test_results(output)
        report = "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 2 filtered out; finished in 0.01s"
        result = consumer.test_results(report)
        self.assertEqual(result["passed_invocations"], 3, "should count only executed passing cases")
        self.assertEqual(result["verbatim_results"], [report], "should retain actual result line")
        self.assertEqual(consumer.test_results("\x1b[32m" + report + "\x1b[0m")["passed_invocations"], 3, "should handle CI color without dropping the population")
        with self.assertRaisesRegex(ValueError, "nonempty"):
            consumer.test_results(report + " private=fictional-secret")

    def test_does_not_credit_filtered_control_as_full_owner(self):
        command = consumer.CONTROL_COMMANDS["core-default"]
        consumer.check_command("core-default", command)
        with self.assertRaisesRegex(ValueError, "complete required"):
            consumer.check_command("core-default", command + ["one_case"])

    def test_root_projection_excludes_workspace_peers_and_uses_tree_features(self):
        manifest, lock = source_fixture()
        identities = consumer.source_identity(manifest, lock)
        metadata = {"packages": [package("trusted-server-core", None),
            package("auctioneer-openrtb", AU_SOURCE), package("edgezero-core", SDK_SOURCE),
            package("auctioneer-core", "unselected-workspace-peer")]}
        tree = "\n".join(f"{name} v0.1.0 features=[]" for name in
            ["trusted-server-core", "auctioneer-openrtb", "edgezero-core"])
        selected = consumer.root_projection(metadata, "\x1b[32m" + tree + "\x1b[0m", identities)
        self.assertEqual(len(selected), 3, "should retain nonempty actual root population")
        self.assertNotIn("auctioneer-core", {p["name"] for p in selected}, "should exclude unselected workspace peer")
        self.assertTrue(all(p["feature_contexts"] == [[]] for p in selected), "should preserve selected context features")
        broken = copy.deepcopy(metadata)
        broken["packages"][2]["source"] = SDK_SOURCE.replace(SDK_COMMIT, "c" * 40)
        with self.assertRaisesRegex(ValueError, "Actual selected SDK"):
            consumer.root_projection(broken, tree, identities)

    def test_guest_projection_retains_native_build_dependency(self):
        manifest, lock = source_fixture()
        identities = consumer.source_identity(manifest, lock)
        target = {"packages": [package("auctioneer-openrtb", AU_SOURCE)]}
        host = {"packages": [package("cpufeatures", "registry+https://example.com/index")]}
        tree = "auctioneer-openrtb v0.1.0 features=[]\ncpufeatures v0.1.0 features=[]"
        with self.assertRaisesRegex(ValueError, "unambiguous"):
            consumer.root_projection(target, tree, identities)
        selected = consumer.root_projection(target, tree, identities, host)
        self.assertEqual({p["name"] for p in selected}, {"auctioneer-openrtb", "cpufeatures"}, "should retain actual native build dependency in guest root")

    def test_rejects_ambiguous_selected_package(self):
        manifest, lock = source_fixture()
        first = package("auctioneer-openrtb", AU_SOURCE)
        second = {**first, "id": "different-source"}
        metadata = {"packages": [first, second]}
        with self.assertRaisesRegex(ValueError, "unambiguous"):
            consumer.root_projection(metadata, "auctioneer-openrtb v0.1.0 features=[]", consumer.source_identity(manifest, lock))

    def test_checkout_refuses_both_unstaged_and_staged_source(self):
        with tempfile.TemporaryDirectory() as directory:
            def git(*args):
                return subprocess.check_output(["git", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false", "-c", "user.name=Example", "-c", "user.email=agent@example.com", *args], cwd=directory, text=True).strip()
            git("init", "--quiet")
            source = Path(directory) / "source.rs"
            source.write_text("original")
            git("add", "source.rs")
            git("commit", "--quiet", "-m", "Add fixture")
            head = git("rev-parse", "HEAD")
            self.assertEqual(consumer.verify_checkout(head, directory), head, "should accept clean committed fixture")
            source.write_text("changed")
            with self.assertRaisesRegex(ValueError, "index and worktree"):
                consumer.verify_checkout(head, directory)
            git("add", "source.rs")
            with self.assertRaisesRegex(ValueError, "index and worktree"):
                consumer.verify_checkout(head, directory)
            git("reset", "--hard", "--quiet", "HEAD")
            with self.assertRaisesRegex(ValueError, "exact requested"):
                consumer.verify_checkout("f" * 40, directory)

    def test_failure_summary_keeps_structure_without_private_values(self):
        output = "\n".join([
            "test example::rejects_value ... FAILED",
            "error[E0308]: private credential=fictional-secret",
            "  --> crates/trusted-server-core/src/openrtb.rs:12:3",
            "clippy::needless_pass_by_value",
            "request https://operator.example.com/private?token=fictional-secret",
            "could not compile a package",
        ])
        summary = consumer.failure_summary(output, 101)
        self.assertEqual(summary["failed_tests"], ["example::rejects_value"], "should retain actionable test name")
        self.assertEqual(summary["compiler_codes"], ["E0308"], "should retain compiler code")
        self.assertEqual(summary["source_locations"], ["crates/trusted-server-core/src/openrtb.rs:12:3"], "should retain relative code location")
        encoded = json.dumps(summary)
        self.assertNotIn("fictional-secret", encoded, "should omit arbitrary diagnostic values")
        self.assertNotIn("operator.example.com", encoded, "should omit diagnostic URLs")
        bounded = consumer.failure_summary("\n".join(f"test example::case_{n} ... FAILED" for n in range(100)), 101)
        self.assertEqual(len(bounded["failed_tests"]), 20, "should bound diagnostic populations")
        self.assertEqual(consumer.failure_summary("", 124)["category"], "timeout", "should retain timeout category")

    def test_rejects_declared_but_unapplied_selected_patch(self):
        manifest, lock = source_fixture()
        metadata = {"packages": [package("auctioneer-openrtb", AU_SOURCE),
            package("regex-automata", "registry+https://example.com/index")]}
        tree = "auctioneer-openrtb v0.1.0 features=[]\nregex-automata v0.1.0 features=[]"
        with self.assertRaisesRegex(ValueError, "Actual selected Auctioneer"):
            consumer.root_projection(metadata, tree, consumer.source_identity(manifest, lock))

    def test_release_receipt_binds_actual_default_artifact(self):
        with tempfile.TemporaryDirectory() as directory:
            wasm = Path(directory) / "host.wasm"
            wasm.write_bytes(bytes.fromhex("0061736d01000000"))
            artifact = {"reason": "compiler-artifact", "target": {"name": "trusted-server-adapter-fastly"},
                "profile": {"opt_level": "3", "debuginfo": 1, "debug_assertions": False,
                            "overflow_checks": False, "test": False},
                "manifest_path": str(Path(directory) / "Cargo.toml"),
                "features": [], "filenames": [str(wasm)], "fresh": False}
            facts = consumer.release_facts(json.dumps(artifact), Path(directory) / "Cargo.toml")
            self.assertEqual(facts["artifact_sha256"], consumer.digest(wasm.read_bytes()), "should bind digest to actual bytes")
            with self.assertRaisesRegex(ValueError, "actual host manifest"):
                consumer.release_facts(json.dumps(artifact), Path(directory) / "other.toml")
            artifact["features"] = ["auctioneer"]
            with self.assertRaisesRegex(ValueError, "default-feature"):
                consumer.release_facts(json.dumps(artifact), Path(directory) / "Cargo.toml")
            artifact["features"] = []
            artifact["profile"]["debug_assertions"] = True
            with self.assertRaisesRegex(ValueError, "release profile"):
                consumer.release_facts(json.dumps(artifact), Path(directory) / "Cargo.toml")


if __name__ == "__main__":
    unittest.main()

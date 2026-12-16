#!/usr/bin/env python3
"""Produce a bounded consumer CI receipt; requires Python 3.11 or newer.

Full command output and workspace metadata stay in the runner's temporary
private directory. Only receipt.json is selected for artifact publication.
"""

import argparse
import datetime
import getpass
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import sys
import time
import tomllib

AUCTIONEER = "https://github.com/IABTechLab/auctioneer"
SDK = "https://github.com/IABTechLab/edgezero"
DEPENDENCIES = ("auctioneer-openrtb", "auctioneer-config", "auctioneer-bidder")
PATCHES = ("jsonschema-macros-core", "regex-automata")
CONTROL_COMMANDS = {
    "core-default": ["cargo", "test", "--locked", "-p", "trusted-server-core", "--lib"],
    "core-policy": ["cargo", "test", "--locked", "-p", "trusted-server-core", "--lib", "--features", "auctioneer"],
    "cli-default": ["cargo", "test", "--locked", "-p", "trusted-server-cli", "--all-targets"],
    "cli-policy": ["cargo", "test", "--locked", "-p", "trusted-server-cli", "--all-targets", "--features", "auctioneer"],
    "documentation": ["cargo", "test", "--locked", "--manifest-path", "crates/trusted-server-integration-tests/Cargo.toml", "--test", "documentation_snippets"],
    "fastly-check": ["cargo", "check", "--locked", "-p", "trusted-server-adapter-fastly", "--features", "auctioneer", "--target", "wasm32-wasip1"],
    "shared-types": ["cargo", "test", "--locked", "-p", "trusted-server-core", "--lib", "openrtb_shared_types_"],
    "host-release": ["cargo", "build", "--locked", "-p", "trusted-server-adapter-fastly", "--release", "--target", "wasm32-wasip1", "--message-format=json"],
}
MINIMUM_CASES = set(CONTROL_COMMANDS)


def check_command(name, command):
    """Do not credit a narrowed filter as the complete required owner command."""
    if name in CONTROL_COMMANDS and command != CONTROL_COMMANDS[name]:
        raise ValueError("Consumer control must execute its complete required command")


def verify_checkout(expected, directory=None):
    """Refuse staged or unstaged tracked changes and a different commit."""
    actual = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=directory, text=True).strip()
    if not re.fullmatch(r"[a-f0-9]{40}", expected) or actual != expected:
        raise ValueError("Checkout must be the exact requested consumer commit")
    status = subprocess.run(["git", "diff", "--quiet", "HEAD", "--"], cwd=directory)
    if status.returncode:
        raise ValueError("Tracked index and worktree must match the committed consumer")
    return actual


def failure_summary(output, code):
    """Publish only allowlisted diagnostic structure, never arbitrary values."""
    output = re.sub(r"\x1b\[[0-9;]*m", "", output)
    failed = re.findall(r"^test ([A-Za-z0-9_:]{1,200}) \.\.\. FAILED$", output, re.M)
    codes = re.findall(r"^error\[(E[0-9]{4})\]:", output, re.M)
    lints = re.findall(r"\bclippy::([a-z_]{1,100})\b", output)
    locations = re.findall(r"--> ((?:crates|scripts)/[A-Za-z0-9_/.-]{1,220}:[0-9]{1,8}:[0-9]{1,8})", output)
    category = "command-failure"
    if code == 124:
        category = "timeout"
    elif failed or "test result: FAILED" in output:
        category = "test-failure"
    elif "failed to run custom build command" in output:
        category = "build-script-failure"
    elif codes or "could not compile" in output:
        category = "compiler-failure"
    elif re.search(r"failed to (?:download|select|load|fetch)|Unable to update", output):
        category = "dependency-resolution-failure"
    return {"category": category, "failed_tests": sorted(set(failed))[:20],
            "compiler_codes": sorted(set(codes))[:20], "clippy_lints": sorted(set(lints))[:20],
            "source_locations": sorted(set(locations))[:20]}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def source_identity(manifest, lock):
    """Require one canonical Auctioneer revision and official SDK source."""
    declarations = [manifest["workspace"]["dependencies"][name] for name in DEPENDENCIES]
    declarations += [manifest["patch"]["crates-io"][name] for name in PATCHES]
    revisions = {item.get("rev", "") for item in declarations}
    if len(revisions) != 1 or not re.fullmatch(r"[a-f0-9]{40}", next(iter(revisions))):
        raise ValueError("Auctioneer declarations must share one immutable revision")
    revision = next(iter(revisions))
    if any(item.get("git") != AUCTIONEER for item in declarations):
        raise ValueError("Auctioneer dependencies and patches must use the canonical repository")
    auctioneer_source = f"git+{AUCTIONEER}?rev={revision}#{revision}"
    sdk_declaration = manifest["workspace"]["dependencies"]["edgezero-core"]
    tag = sdk_declaration.get("tag", "")
    if sdk_declaration.get("git") != SDK or not re.fullmatch(r"[A-Za-z0-9_.-]+", tag):
        raise ValueError("SDK must use its canonical repository and an explicit release tag")
    sdk_sources = {p.get("source") for p in lock["package"] if p["name"].startswith("edgezero-")}
    if len(sdk_sources) != 1:
        raise ValueError("Shared SDK packages must have one source")
    sdk_source = next(iter(sdk_sources))
    match = re.fullmatch(re.escape(f"git+{SDK}?tag={tag}#") + r"([a-f0-9]{40})", sdk_source or "")
    if not match:
        raise ValueError("SDK lock source must match the declared official tag")
    selected = [p for p in lock["package"] if AUCTIONEER in (p.get("source") or "")]
    if not selected or any(p.get("source") != auctioneer_source for p in selected):
        raise ValueError("Every locked Auctioneer package must use the supplied revision")
    return {"auctioneer_revision": revision, "auctioneer_source": auctioneer_source,
            "sdk_tag": tag, "sdk_commit": match[1], "sdk_source": sdk_source,
            "patches": {name: dict(manifest["patch"]["crates-io"][name]) for name in PATCHES}}


def test_results(output):
    """Reject an empty or ignored-only successful test selection."""
    output = re.sub(r"\x1b\[[0-9;]*m", "", output)
    pattern = re.compile(
        r"^test result: ok\. ([0-9]{1,12}) passed; 0 failed; [0-9]{1,12} ignored; "
        r"[0-9]{1,12} measured; [0-9]{1,12} filtered out; finished in [0-9.]{1,20}s$"
    )
    lines = [line for line in output.splitlines() if pattern.fullmatch(line)]
    passed = sum(int(pattern.fullmatch(line)[1]) for line in lines)
    if passed == 0:
        raise ValueError("Test command must execute a nonempty passing population")
    return {"passed_invocations": passed, "verbatim_results": lines}


def root_projection(metadata, tree, identities, build_metadata=None):
    """Project actual root membership and feature contexts from Cargo tree."""
    tree = re.sub(r"\x1b\[[0-9;]*m", "", tree)
    catalogue = {package["id"]: package for package in metadata["packages"]}
    if build_metadata is not None:
        catalogue.update({package["id"]: package for package in build_metadata["packages"]})
    packages = {}
    for package in catalogue.values():
        packages.setdefault((package["name"], package["version"]), []).append(package)
    selected = {}
    for line in tree.splitlines():
        match = re.match(r"([^ ]+) v([^ ]+) .*features=\[(.*?)\]", line)
        if not match:
            continue
        candidates = packages.get((match[1], match[2]), [])
        if len(candidates) != 1:
            raise ValueError("Selected package provenance must be unambiguous")
        package = candidates[0]
        source = package.get("source")
        if package["name"].startswith("auctioneer-") or package["name"] in PATCHES or AUCTIONEER in (source or ""):
            if source != identities["auctioneer_source"]:
                raise ValueError("Actual selected Auctioneer source differs from the declarations")
        if package["name"].startswith("edgezero-") and source != identities["sdk_source"]:
            raise ValueError("Actual selected SDK package differs from the official source")
        entry = selected.setdefault(package["id"], {"name": package["name"],
            "version": package["version"], "source": source, "feature_contexts": []})
        features = sorted(filter(None, match[3].split(",")))
        if features not in entry["feature_contexts"]:
            entry["feature_contexts"].append(features)
    if not selected or "auctioneer-openrtb" not in {p["name"] for p in selected.values()}:
        raise ValueError("Actual root must contain the shared OpenRTB model")
    return list(selected.values())


def release_facts(messages, expected_manifest):
    """Select the actual default-feature Fastly compiler artifact."""
    artifacts = []
    for line in messages.splitlines():
        try:
            item = json.loads(line)
        except ValueError:
            continue
        if item.get("reason") == "compiler-artifact" and item.get("target", {}).get("name") == "trusted-server-adapter-fastly":
            artifacts.append(item)
    if len(artifacts) != 1 or artifacts[0]["features"]:
        raise ValueError("Require exactly one default-feature Fastly artifact")
    artifact = artifacts[0]
    if Path(artifact.get("manifest_path", "")).resolve() != Path(expected_manifest).resolve():
        raise ValueError("Release artifact must belong to the actual host manifest")
    profile = artifact["profile"]
    if profile["opt_level"] != "3" or profile["debuginfo"] != 1 or profile["debug_assertions"] or profile["overflow_checks"] or profile["test"]:
        raise ValueError("Host release profile differs from the reviewed default")
    files = [Path(name) for name in artifact["filenames"] if name.endswith(".wasm")]
    if len(files) != 1:
        raise ValueError("Require one actual Wasm output")
    body = files[0].read_bytes()
    if body[:8] != bytes.fromhex("0061736d01000000"):
        raise ValueError("Host artifact must be a Wasm module")
    return {"profile": profile, "features": artifact["features"], "cargo_fresh": artifact["fresh"],
            "artifact_bytes": len(body), "artifact_sha256": digest(body)}


class Receipt:
    """Record actual commands without publishing raw output or configuration."""

    def __init__(self, output, expected, initialize=False):
        self.root = Path.cwd()
        self.output = Path(output)
        self.path = self.output / "receipt.json"
        self.head = verify_checkout(expected)
        if initialize:
            self.output.mkdir(parents=True, exist_ok=False)
            (self.output / "private").mkdir()
            manifest = tomllib.loads(Path("Cargo.toml").read_text())
            lock = tomllib.loads(Path("Cargo.lock").read_text())
            self.data = {"schema_version": 1, "status": "running", "consumer_commit": self.head,
                "consumer_tree": subprocess.check_output(["git", "rev-parse", "HEAD^{tree}"], text=True).strip(),
                "identities": source_identity(manifest, lock), "commands": [], "roots": [],
                "manifest_sha256": digest(Path("Cargo.toml").read_bytes()),
                "lock_sha256": digest(Path("Cargo.lock").read_bytes()),
                "execution_actor": getpass.getuser(), "workflow_actor": os.environ.get("GITHUB_ACTOR"),
                "run_id": os.environ.get("GITHUB_RUN_ID"), "run_attempt": os.environ.get("GITHUB_RUN_ATTEMPT"),
                "event_sha": os.environ.get("GITHUB_SHA"), "host": subprocess.check_output(["rustc", "-vV"], text=True).split("host: ")[1].splitlines()[0],
                "tools": {name: subprocess.check_output(command, text=True).strip() for name, command in
                    [("rust", ["rustc", "-Vv"]), ("cargo", ["cargo", "-V"]), ("node", ["node", "-v"])]},
                "release_profile": manifest["profile"]["release"],
                "limits": ["Actual selected-root source/feature and local Cargo release-profile evidence only",
                    "Workspace metadata alone is not a root graph or a compiler unit graph",
                    "No engine execution, runtime source-header observation, physical fit, signing or deployment acceptance",
                    "Paired shipping producer/SBOM/package qualification remains separate",
                    "LTO/codegen-unit/panic flags and runtime source-header/startup observations are not inspected by this profile receipt",
                    "Full output and workspace metadata remain on the runner; this artifact contains bounded facts and digests"]}
            self.save()
        else:
            self.data = json.loads(self.path.read_text())
            if self.data["consumer_commit"] != self.head or self.data["status"] != "running":
                raise ValueError("Receipt must belong to the active committed consumer")

    def save(self):
        self.path.write_text(json.dumps(self.data, indent=2) + "\n")

    def run(self, name, command, tests=False, clean=False):
        verify_checkout(self.head)
        if not re.fullmatch(r"[a-z0-9-]+", name) or any(p["name"] == name for p in self.data["commands"]):
            raise ValueError("Require a fresh command receipt name")
        output = self.output / "private" / (name + ".stdout")
        errors = output.with_suffix(".stderr")
        started = time.time()
        environment = os.environ.copy()
        if clean:
            environment = {key: os.environ[key] for key in ["PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME", "TMPDIR"] if key in os.environ}
            environment.update({"TRUSTED_SERVER__RELEASE_BUILD": "1", "TRUSTED_SERVER__GIT_VERSION": self.head})
        check_command(name, command)
        print("RUN " + shlex.join(command), flush=True)
        with output.open("w") as stdout, errors.open("w") as stderr:
            process = subprocess.Popen(command, stdout=stdout, stderr=stderr, env=environment, start_new_session=True)
            try:
                code = process.wait(timeout=2700)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGTERM)
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait()
                code = 124
        record = {"name": name, "command": command, "exit": code,
            "started_utc": datetime.datetime.fromtimestamp(started, datetime.timezone.utc).isoformat(),
            "seconds": round(time.time() - started, 2), "stdout_sha256": digest(output.read_bytes()),
            "stderr_sha256": digest(errors.read_bytes())}
        self.data["commands"].append(record)
        if code:
            record["diagnostic"] = failure_summary(output.read_text(errors="replace") + errors.read_text(errors="replace"), code)
            print(json.dumps(record["diagnostic"], sort_keys=True), flush=True)
            self.data["status"] = "failed"
            self.save()
            raise ValueError(f"Command {name} failed with exit {code}; raw output stays on the runner")
        verify_checkout(self.head)
        if tests:
            record["tests"] = test_results(output.read_text(errors="replace") + errors.read_text(errors="replace"))
            for line in record["tests"]["verbatim_results"]:
                print(line, flush=True)
        self.save()
        return output

    def graphs(self):
        identities = self.data["identities"]
        for package, target in [("trusted-server-core", self.data["host"]), ("trusted-server-cli", self.data["host"]), ("trusted-server-adapter-fastly", "wasm32-wasip1")]:
            for enabled in [False, True]:
                name = package.removeprefix("trusted-server-") + ("-on" if enabled else "-off")
                features = ["--features", package + "/auctioneer"] if enabled else []
                self.run(name + "-fetch", ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target, *features])
                metadata = self.run(name + "-metadata", ["cargo", "metadata", "--locked", "--offline", "--format-version", "1", "--filter-platform", target, *features])
                tree = self.run(name + "-tree", ["cargo", "tree", "--locked", "--offline", "-p", package, "--target", target, "--edges", "normal,build", "--prefix", "none", "--format", "{p} features=[{f}]", *features])
                build_metadata = None
                if target != self.data["host"]:
                    # --filter-platform omits native-only build dependencies,
                    # even though the guest's proc macros compile on the host.
                    self.run(name + "-host-fetch", ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", self.data["host"], *features])
                    host_metadata = self.run(name + "-host-metadata", ["cargo", "metadata", "--locked", "--offline", "--format-version", "1", "--filter-platform", self.data["host"], *features])
                    build_metadata = json.loads(host_metadata.read_text())
                selected = root_projection(json.loads(metadata.read_text()), tree.read_text(), identities, build_metadata)
                names = {p["name"] for p in selected}
                if package not in names or not any(name.startswith("edgezero-") for name in names):
                    raise ValueError("Selected root and its SDK population must be present")
                if ("auctioneer-config" in names) != enabled or ("auctioneer-bidder" in names) != enabled:
                    raise ValueError("Actual selected policy feature boundary differs from the request")
                projection = {"root": package, "target": target, "auctioneer_feature": enabled,
                    "membership_authority": "Selected-root normal/build Cargo tree; target and build-host workspace catalogues kept separately",
                    "packages": selected}
                raw = json.dumps(projection, indent=2).encode()
                (self.output / "private" / (name + "-root-metadata.json")).write_bytes(raw)
                self.data["roots"].append({"root": package, "target": target, "auctioneer_feature": enabled,
                    "package_count": len(selected), "root_metadata_sha256": digest(raw),
                    "auctioneer_source": identities["auctioneer_source"],
                    "consumer_package": next(p for p in selected if p["name"] == package),
                    "auctioneer_packages": [p for p in selected if p["name"].startswith("auctioneer-") or p["name"] in PATCHES],
                    "sdk_packages": [p for p in selected if p["name"].startswith("edgezero-")],
                    "engine_present": bool(names & {"auctioneer-core", "auctioneer-exchange"})})
                self.save()
        tag = identities["sdk_tag"]
        command = ["git", "ls-remote", "--exit-code", "--tags", SDK, "refs/tags/" + tag, "refs/tags/" + tag + "^{}"]
        path = self.run("sdk-remote-tag", command)
        refs = dict(line.split()[::-1] for line in path.read_text().splitlines())
        if refs.get("refs/tags/" + tag + "^{}", refs.get("refs/tags/" + tag)) != identities["sdk_commit"]:
            raise ValueError("Fresh official SDK tag does not match the locked commit")
        self.data["sdk_tag_verified_utc"] = datetime.datetime.now(datetime.timezone.utc).isoformat()
        self.save()

    def finish(self):
        completed = {p["name"] for p in self.data["commands"] if p["exit"] == 0}
        if not MINIMUM_CASES <= completed or len(self.data["roots"]) != 6 or "host_release" not in self.data or "sdk_tag_verified_utc" not in self.data:
            raise ValueError("Consumer receipt is incomplete")
        if digest(Path("Cargo.lock").read_bytes()) != self.data["lock_sha256"]:
            raise ValueError("Consumer verification must preserve the lockfile")
        verify_checkout(self.head)
        self.data["status"] = "passed"
        self.data["completed_utc"] = datetime.datetime.now(datetime.timezone.utc).isoformat()
        self.save()
        print(json.dumps({key: self.data[key] for key in ["status", "consumer_commit", "lock_sha256", "identities"]}, indent=2), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["init", "run", "release", "graphs", "finish"])
    parser.add_argument("--expected-head", required=True)
    parser.add_argument("--output", required=True)
    parser.add_argument("--name")
    parser.add_argument("--command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    receipt = None
    try:
        receipt = Receipt(args.output, args.expected_head, args.action == "init")
        if args.action == "run":
            receipt.run(args.name, args.command, tests=args.name != "fastly-check")
        elif args.action == "release":
            path = receipt.run("host-release", args.command, clean=True)
            receipt.data["host_release"] = release_facts(path.read_text(), receipt.root / "crates/trusted-server-adapter-fastly/Cargo.toml")
            receipt.data["host_release"]["source_override"] = receipt.head
            receipt.data["host_release"]["release_build"] = True
            receipt.save()
        elif args.action == "graphs":
            receipt.graphs()
        elif args.action == "finish":
            receipt.finish()
    except (ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        if receipt:
            receipt.data["status"] = "failed"
            receipt.data["failure"] = str(error)
            receipt.save()
        print(f"Consumer verification failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

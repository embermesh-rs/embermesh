#!/usr/bin/env python3
"""Tests for the scripts of the Test build workflow: plan-test-build.py, test-build-commit.sh,
collect-test-build.sh and test-build-images.sh (standard library; the shell scripts need git and jq).

    python3 -I .github/scripts/test_test_build.py
"""

import hashlib
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
PLAN = os.path.join(HERE, "plan-test-build.py")

spec = importlib.util.spec_from_file_location("plan_test_build", PLAN)
ptb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ptb)  # importing must not run main()


def doc():
    """A small `cargo xtask list --json` document."""
    board = lambda name, alias, chip, status: {"name": name, "alias": alias, "title": name.upper(),
                                               "chip": chip, "status": status}
    img = lambda b, role, name, release=True: {"board": b, "role": role, "bin": name, "shipped": release,
                                               "release": release}
    return {"format": 1, "boards": [
        board("heltec-t1", "t1", "nrf52840", "released"),
        board("xiao-nrf54l15", "xiao54", "nrf54l15", "released"),
        board("ablabs-xiao-nrf54l15-lr2021", "xiao54lr", "nrf54l15", "unreleased"),
        board("rak3112", "rak3112", "esp32s3", "untested"),
    ], "images": [
        img("heltec-t1", "repeater", "heltec_t1_repeater"),
        img("heltec-t1", "companion", "heltec_t1_companion"),
        img("heltec-t1", "maint", "heltec_t1_maint", False),
        img("xiao-nrf54l15", "companion", "xiao_nrf54l15_companion"),
        img("ablabs-xiao-nrf54l15-lr2021", "companion", "ablabs_xiao_nrf54l15_lr2021_companion", False),
        img("rak3112", "repeater", "rak3112_repeater"),
        img("rak3112", "repeater-uplink", "rak3112_repeater_uplink"),
    ]}


class Plan(unittest.TestCase):
    def bins(self, boards, roles=""):
        matrix, _ = ptb.plan(doc(), boards, roles)
        return {m["board"]: m["bins"] for m in matrix}

    def refused(self, boards, roles, needle):
        with self.assertRaises(ptb.Refused) as cm:
            ptb.plan(doc(), boards, roles)
        self.assertIn(needle, str(cm.exception))

    def test_names_aliases_and_separators(self):
        matrix, notes = ptb.plan(doc(), "rak3112, t1 heltec-t1", "")
        self.assertEqual(matrix, [
            {"board": "heltec-t1", "chip": "nrf52840", "family": "nrf",
             "bins": "heltec_t1_repeater heltec_t1_companion"},
            {"board": "rak3112", "chip": "esp32s3", "family": "esp",
             "bins": "rak3112_repeater rak3112_repeater_uplink"},
        ])
        self.assertEqual(notes, [])

    def test_all_leaves_out_the_unreleased_board(self):
        matrix, notes = ptb.plan(doc(), "all", "")
        self.assertEqual([m["board"] for m in matrix], ["heltec-t1", "xiao-nrf54l15", "rak3112"])
        self.assertTrue(any("ablabs" in n for n in notes), notes)

    def test_the_unreleased_board_is_refused(self):
        for boards in ("xiao54lr", "ablabs-xiao-nrf54l15-lr2021", "all xiao54lr", "t1,xiao54lr"):
            self.refused(boards, "", "not released")

    def test_unknown_and_empty_boards_list_what_is_valid(self):
        self.refused("nope", "", "heltec-t1 (t1)")
        self.refused(" , ", "", "valid boards")

    def test_roles(self):
        self.assertEqual(self.bins("t1 rak3112", "repeater"),
                         {"heltec-t1": "heltec_t1_repeater", "rak3112": "rak3112_repeater"})
        self.assertEqual(self.bins("rak3112", "repeater_uplink"), {"rak3112": "rak3112_repeater_uplink"})

    def test_a_board_without_one_role_says_so(self):
        matrix, notes = ptb.plan(doc(), "t1 rak3112", "repeater,companion")
        self.assertEqual([m["bins"] for m in matrix], ["heltec_t1_repeater heltec_t1_companion", "rak3112_repeater"])
        self.assertEqual(notes, ["rak3112 has no companion image: skipped for this board"])

    def test_a_named_board_left_with_nothing_is_an_error(self):
        self.refused("t1 rak3112", "companion", "rak3112 has no companion image")
        matrix, notes = ptb.plan(doc(), "all", "companion")
        self.assertEqual([m["board"] for m in matrix], ["heltec-t1", "xiao-nrf54l15"])
        self.assertTrue(any(n.startswith("rak3112 has no companion") for n in notes), notes)

    def test_tool_debug_and_unknown_roles_are_refused(self):
        for role in ("maint", "wipe", "bringup", "nope"):
            self.refused("t1", role, "valid roles for these boards: repeater, companion")

    def test_bad_documents(self):
        for mutate in (lambda d: d.update(format=2),
                       lambda d: d["images"][0].update(bin="a b"),
                       lambda d: d["boards"][0].update(chip="rp2040")):
            d = doc()
            mutate(d)
            with self.assertRaises(ptb.Refused):
                ptb.plan(d, "t1", "")

    def test_script(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "boards.json")
            with open(path, "w", encoding="utf-8") as f:
                json.dump(doc(), f)
            run = lambda *a: subprocess.run([sys.executable, "-I", PLAN, *a], capture_output=True, text=True,
                                            check=False)
            r = run(path, "t1", "")
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(len(json.loads(r.stdout)), 1)
            r = run(path, "nope", "")
            self.assertEqual((r.returncode, r.stdout), (1, ""))
            self.assertIn("::error::unknown board nope", r.stderr)
            self.assertEqual(run(path + ".missing", "t1", "").returncode, 1)
            self.assertEqual(run().returncode, 2)


class Commit(unittest.TestCase):
    """test-build-commit.sh in a repository shaped like a checkout with every branch and tag."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        # No configuration of the user's or the system's: it could ask to sign.
        self.env = {"PATH": os.environ.get("PATH", ""), "GIT_CONFIG_GLOBAL": os.devnull,
                    "GIT_CONFIG_NOSYSTEM": "1"}
        for who in ("AUTHOR", "COMMITTER"):
            self.env[f"GIT_{who}_NAME"], self.env[f"GIT_{who}_EMAIL"] = "test", "test@example.invalid"
        self.git("init", "-q", "-b", "work")
        self.first = self.commit("first")
        self.git("tag", "-a", "-m", "t", "v1")
        self.second = self.commit("second")
        self.git("update-ref", "refs/remotes/origin/dev", self.second)
        # On no branch or tag of the repository: as a fork's commit.
        self.loose = self.commit("loose")
        self.git("reset", "-q", "--hard", self.second)

    def git(self, *args):
        return subprocess.run(["git", "-C", self.tmp.name, *args], env=self.env, check=True,
                              capture_output=True, text=True).stdout.strip()

    def commit(self, message):
        self.git("commit", "-q", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD")

    def run_script(self, want):
        return subprocess.run(["bash", "--noprofile", "--norc", os.path.join(HERE, "test-build-commit.sh"), want],
                              cwd=self.tmp.name, env=self.env, capture_output=True, text=True, check=False)

    def test_names_and_hashes(self):
        for want, sha in (("", self.second), ("dev", self.second), ("refs/heads/dev", self.second),
                          ("v1", self.first), ("refs/tags/v1", self.first), (self.first, self.first),
                          (self.first[:8], self.first), (self.first[:8].upper(), self.first)):
            r = self.run_script(want)
            self.assertEqual(r.returncode, 0, f"{want}: {r.stderr}")
            got = dict(line.split("=", 1) for line in r.stdout.split())
            self.assertEqual(got["sha"], sha, want)
            self.assertTrue(sha.startswith(got["short"]) and len(got["short"]) >= 7)
            self.assertTrue(got["epoch"].isdigit())

    def test_a_branch_wins_over_a_tag_of_the_same_name(self):
        self.git("update-ref", "refs/remotes/origin/v1", self.second)
        r = self.run_script("v1")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn(f"sha={self.second}\n", r.stdout)
        self.assertIn(f"sha={self.first}\n", self.run_script("refs/tags/v1").stdout)

    def test_refusals(self):
        for want, needle in ((self.loose, "no branch or tag"), (self.loose[:10], "no branch or tag"),
                             ("0" * 40, "no branch or tag"), ("nope", "no branch or tag nope"),
                             ("refs/pull/1/head", "not a branch or a tag"), ("dev~1", "isn't a branch"),
                             ("-x", "isn't a branch")):
            r = self.run_script(want)
            self.assertNotEqual(r.returncode, 0, want)
            self.assertIn(needle, r.stderr, want)
            self.assertEqual(r.stdout, "", want)


class Images(unittest.TestCase):
    """test-build-images.sh with a stub cargo, which records its call."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.repo = os.path.join(self.tmp.name, "repo")
        self.called = os.path.join(self.tmp.name, "called")
        self.env = {"PATH": f"{self.tmp.name}:{os.environ.get('PATH', '')}", "GIT_CONFIG_GLOBAL": os.devnull,
                    "GIT_CONFIG_NOSYSTEM": "1", "GIT_AUTHOR_NAME": "test", "GIT_COMMITTER_NAME": "test",
                    "GIT_AUTHOR_EMAIL": "test@example.invalid", "GIT_COMMITTER_EMAIL": "test@example.invalid"}
        for args in (["init", "-q", self.repo], ["-C", self.repo, "commit", "-q", "--allow-empty", "-m", "x"]):
            subprocess.run(["git", *args], env=self.env, check=True)
        stub = os.path.join(self.tmp.name, "cargo")
        with open(stub, "w", encoding="utf-8") as f:
            f.write(f'''#!/usr/bin/env bash
echo "args=$* only=$ONLY tag=${{EM_RELEASE_TAG-unset}} epoch=$SOURCE_DATE_EPOCH" > '{self.called}'
echo "${{STUB_SAYS-built}}" >&2
exit "${{STUB_EXIT-0}}"
''')
        os.chmod(stub, 0o755)

    def build(self, **env):
        return subprocess.run(["bash", "--noprofile", "--norc", os.path.join(HERE, "test-build-images.sh"),
                               self.repo], env={**self.env, "ONLY": "a_bin", **env}, capture_output=True,
                              text=True, check=False)

    def test_an_empty_only_is_refused(self):
        for only in ("", "  "):
            r = self.build(ONLY=only)
            self.assertNotEqual(r.returncode, 0)
            self.assertIn("ONLY names no image", r.stdout)
            self.assertFalse(os.path.exists(self.called), "cargo must not run")

    def test_the_release_tag_is_not_passed_on(self):
        r = self.build(EM_RELEASE_TAG="v1.19.0.1")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        with open(self.called, encoding="utf-8") as f:
            said = f.read()
        self.assertRegex(said, r"^args=--locked xtask build all only=a_bin tag=unset epoch=[0-9]+\n$")
        self.assertNotIn("::warning::", r.stdout)

    def test_a_size_warning_is_not_fatal(self):
        r = self.build(STUB_SAYS="WARN: a_bin is over its target")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("::warning::", r.stdout)

    def test_a_failed_build_is_fatal(self):
        for says in ("error", "WARN and then an error"):
            self.assertEqual(self.build(STUB_SAYS=says, STUB_EXIT="3").returncode, 3, says)


class Collect(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.repo = os.path.join(self.tmp.name, "repo")
        self.dist = os.path.join(self.tmp.name, "dist")
        self.boards = os.path.join(self.tmp.name, "boards.json")
        with open(self.boards, "w", encoding="utf-8") as f:
            json.dump(doc(), f)
        for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt", "vendor/lua/LICENSE"):
            self.put(name)

    def put(self, name):
        path = os.path.join(self.repo, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            f.write(name)

    def collect(self, board, *bins):
        env = {"PATH": os.environ.get("PATH", ""), "COMMIT": "a" * 40, "LIBRARY": "b" * 40,
               "VERSION": "1.19.0.1", "SOURCE_DATE_EPOCH": "0"}
        return subprocess.run(["bash", "--noprofile", "--norc", os.path.join(HERE, "collect-test-build.sh"),
                               self.repo, self.dist, self.boards, board, "abc1234", *bins],
                              env=env, capture_output=True, text=True, check=False)

    def read(self, name):
        with open(os.path.join(self.dist, name), "rb") as f:
            return f.read()

    def check(self, board, bins, built, published):
        for name in built:
            self.put(name)
        r = self.collect(board, *bins)
        self.assertEqual(r.returncode, 0, r.stderr)
        common = ["BUILD.txt", "LICENSE", "LICENSE-lua.txt", "THIRD_PARTY_NOTICES.txt"]
        self.assertEqual(sorted(os.listdir(self.dist)), sorted(published + common + ["SHA256SUMS"]))
        sums = dict(line.split()[::-1] for line in self.read("SHA256SUMS").decode().splitlines())
        self.assertEqual(sorted(sums), sorted(published + common))
        for name, digest in sums.items():
            self.assertEqual(hashlib.sha256(self.read(name)).hexdigest(), digest, name)
        return self.read("BUILD.txt").decode()

    def test_a_commit_without_notices_gets_the_ones_of_the_workflow(self):
        os.remove(os.path.join(self.repo, "THIRD_PARTY_NOTICES.txt"))
        self.check("heltec-t1", ["heltec_t1_companion"],
                   [f"fw-nrf/out/heltec_t1_companion{s}" for s in (".uf2", "-ota.zip")],
                   ["heltec_t1_companion-abc1234.uf2", "heltec_t1_companion-abc1234-ota.zip"])
        with open(os.path.join(HERE, "..", "..", "THIRD_PARTY_NOTICES.txt"), "rb") as f:
            self.assertEqual(self.read("THIRD_PARTY_NOTICES.txt"), f.read())

    def test_nrf52840(self):
        text = self.check("heltec-t1", ["heltec_t1_companion"],
                          [f"fw-nrf/out/heltec_t1_companion{s}" for s in (".uf2", "-ota.zip", ".elf", ".bin")],
                          ["heltec_t1_companion-abc1234.uf2", "heltec_t1_companion-abc1234-ota.zip"])
        for needle in ("flasher.embermesh.dev", "Test build, not a release", "v1.19.0.1", "a" * 40, "b" * 40, "1970-01-01", ".uf2"):
            self.assertIn(needle, text)
        self.assertNotIn("untested", text)

    def test_nrf54l15(self):
        self.check("xiao-nrf54l15", ["xiao_nrf54l15_companion"],
                   [f"fw-nrf/out/xiao_nrf54l15_companion{s}" for s in (".hex", ".elf", "-dev.hex")],
                   ["xiao_nrf54l15_companion-abc1234.hex", "xiao_nrf54l15_companion-abc1234.elf"])

    def test_esp32s3_without_the_unsigned_ota(self):
        text = self.check("rak3112", ["rak3112_repeater"],
                          [f"fw-esp/out/rak3112_repeater{s}" for s in ("-merged.bin", ".ota", ".bin", ".elf")],
                          ["rak3112_repeater-abc1234-merged.bin"])
        self.assertIn("untested", text)
        self.assertIn("-merged.bin of your role", text)
        self.assertNotIn("xtask", text)

    def test_a_missing_image_fails(self):
        self.put("fw-nrf/out/heltec_t1_companion.uf2")
        self.assertNotEqual(self.collect("heltec-t1", "heltec_t1_companion").returncode, 0)

    def test_unknown_board_and_no_image_fail(self):
        self.assertNotEqual(self.collect("nope", "x").returncode, 0)
        self.assertNotEqual(self.collect("heltec-t1").returncode, 0)


if __name__ == "__main__":
    unittest.main()

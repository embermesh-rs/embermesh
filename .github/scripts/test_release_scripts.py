#!/usr/bin/env python3
"""Tests for the scripts that make a release tag and its notes, and for the steps of the workflows
that decide what is published (standard library, bash, git and jq only; no network).

    python3 -I .github/scripts/test_release_scripts.py

The scripts run in throwaway repositories, with a stand-in for `gh` that records its arguments.
"""

import hashlib
import importlib.util
import glob
import json
import os
import py_compile
import re
import shutil
import subprocess
import tempfile
import textwrap
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
GITHUB = os.path.join(HERE, "..")
LIBRARY = "c" * 40
FINAL = "v1.19.0.1"

spec = importlib.util.spec_from_file_location("release_changes", os.path.join(HERE, "release_changes.py"))
rc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rc)

# A stand-in for GitHub. It prints the JSON named after the workflow and commit it is asked for,
# through --jq. The releases are in releases.json, with their assets; without that file they cannot be
# read. It records the arguments of the calls that change something, one line per call. `lose` names
# files that `release create` loses, `twice` makes it leave a second release.
FAKE_GH = """#!/usr/bin/env bash
set -euo pipefail
releases="$GH_DIR/releases.json"
change() { jq "$@" "$releases" > "$releases.new"; mv "$releases.new" "$releases"; }
record() { printf '%q ' "$@" >> "$GH_DIR/calls"; echo >> "$GH_DIR/calls"; }
if [ "$1" = api ]; then
  all=("$@")
  method=GET want="" page=1 per_page=30
  while [ "$#" -gt 0 ]; do
    case "$1" in
      repos/*) path="${1%%\\?*}" ;;
      head_sha=*) want="${1#head_sha=}" ;;
      per_page=*) per_page="${1#per_page=}" ;;
      page=*) page="${1#page=}" ;;
      --method) method="$2" ;;
      --jq) filter="$2" ;;
    esac
    shift
  done
  case "$method $path" in
    "GET "*/runs)
      workflow="${path%/runs}"
      workflow="${workflow##*/}"
      echo "$workflow" >> "$GH_DIR/listed"
      shopt -s nullglob
      for runs in "$GH_DIR/$workflow"-*.json; do
        sha="${runs##*-}"
        [[ "${want:-${sha%.json}}" == "${sha%.json}" ]] || continue
        jq --arg sha "${sha%.json}" '.workflow_runs[] + {head_sha: $sha}' "$runs"
      done | jq -s "{workflow_runs: (sort_by(-.run_number) | .[($page - 1) * $per_page:$page * $per_page])}" |
        jq -r "$filter" ;;
    "GET "*/releases) jq -r "$filter" "$releases" ;;
    "GET "*/assets)
      id="${path%/assets}"
      jq --argjson id "${id##*/}" '.[] | select(.id == $id) | .assets' "$releases" | jq -r "$filter" ;;
    "DELETE "*/releases/*)
      record "${all[@]}"
      change --argjson id "${path##*/}" 'map(select(.id != $id))' ;;
    *) echo "unexpected: $method $path" >&2; exit 1 ;;
  esac
else
  record "$@"
  if [ "$1 $2" = "release create" ]; then
    assets='[]'
    for file in "${@:4}"; do
      [[ "$file" != --* ]] || break
      ! grep -qxF "${file##*/}" "$GH_DIR/lose" 2> /dev/null || continue
      assets="$(jq -c --arg n "${file##*/}" --argjson s "$(stat -c %s "$file")" '. + [{name: $n, size: $s, state: "uploaded"}]' <<< "$assets")"
    done
    for _ in 1 $(cat "$GH_DIR/twice" 2> /dev/null || true); do
      change --arg tag "$3" --argjson assets "$assets" '. + [{id: (1000 + length), tag_name: $tag, draft: true,
        author: {login: "github-actions[bot]"}, html_url: "https://new", assets: $assets}]'
    done
  fi
fi
"""


def step(path, name):
    """The shell of the step `name` in a workflow or action."""
    with open(os.path.join(GITHUB, path), encoding="utf-8") as f:
        lines = f.read().split("\n")
    at = next(i for i, line in enumerate(lines) if line.strip() == f"- name: {name}")
    indent = len(lines[at]) - len(lines[at].lstrip())
    run = next(i for i in range(at, len(lines)) if lines[i].strip().startswith("run:"))
    if not lines[run].strip().endswith("|"):
        return lines[run].split("run:", 1)[1].strip()
    end = next((i for i in range(run + 1, len(lines))
                if lines[i].strip() and len(lines[i]) - len(lines[i].lstrip()) <= indent + 2), len(lines))
    return textwrap.dedent("\n".join(lines[run + 1:end]))


def sha256(text):
    return hashlib.sha256(text.encode()).hexdigest()


class Case(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = tmp.name
        self.repo = os.path.join(self.root, "repo")
        self.gh_dir = os.path.join(self.root, "gh")
        os.makedirs(self.gh_dir)
        with open(os.path.join(self.gh_dir, "gh"), "w", encoding="utf-8") as f:
            f.write(FAKE_GH)
        os.chmod(os.path.join(self.gh_dir, "gh"), 0o755)
        # A step that waits for GitHub does not wait here.
        os.symlink(shutil.which("true"), os.path.join(self.gh_dir, "sleep"))
        # No configuration of the user's or the system's: it could ask to sign.
        self.env = {"PATH": self.gh_dir + os.pathsep + os.environ.get("PATH", ""), "GH_DIR": self.gh_dir,
                    "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1",
                    "GITHUB_REPOSITORY": "embermesh-rs/embermesh"}
        for name in ("AUTHOR", "COMMITTER"):
            self.env[f"GIT_{name}_NAME"], self.env[f"GIT_{name}_EMAIL"] = "test", "test@example.invalid"
        self.clock = 1_700_000_000

    def bash(self, *args, cwd=None, **env):
        return subprocess.run(["bash", "--noprofile", "--norc", *args], cwd=cwd or self.repo,
                              env={**self.env, **env}, capture_output=True, text=True, check=False)

    def script(self, name, *args, **kw):
        return self.bash(os.path.join(HERE, name), *args, **kw)

    def releases(self, *releases):
        """What GitHub has: (tag, is it a draft, who made it)."""
        with open(os.path.join(self.gh_dir, "releases.json"), "w", encoding="utf-8") as f:
            json.dump([{"id": n, "tag_name": tag, "draft": draft, "author": {"login": author},
                        "html_url": f"https://release/{n}", "assets": []}
                       for n, (tag, draft, author) in enumerate(releases)], f)

    def calls(self):
        """The calls of `gh` that change something."""
        try:
            with open(os.path.join(self.gh_dir, "calls"), encoding="utf-8") as f:
                return f.read().splitlines()
        except FileNotFoundError:
            return []

    def ok(self, r):
        self.assertEqual(r.returncode, 0, r.stderr)
        return r.stdout

    def refused(self, r, why):
        self.assertNotEqual(r.returncode, 0, r.stdout)
        self.assertIn(why, r.stderr + r.stdout)

    def git(self, *args, repo=None):
        # Every commit and tag a minute after the one before: the notes sort tags by date.
        self.clock += 60
        date = f"{self.clock} +0000"
        return subprocess.run(["git", "-C", repo or self.repo, *args], check=True, capture_output=True, text=True,
                              env={**self.env, "GIT_AUTHOR_DATE": date, "GIT_COMMITTER_DATE": date}).stdout.strip()

    def init(self, repo=None):
        os.makedirs(repo or self.repo)
        self.git("init", "-q", "-b", "dev", repo=repo)

    def write(self, path, text, repo=None):
        path = os.path.join(repo or self.repo, path)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)

    def commit(self, message, repo=None, **files):
        """Commit; `files` are {path with __ for / : text}."""
        for path, text in files.items():
            self.write(path.replace("__", "/"), text, repo)
        self.git("add", "-A", repo=repo)
        self.git("commit", "-q", "--allow-empty", "-m", message, repo=repo)
        return self.git("rev-parse", "HEAD", repo=repo)


class Tag(Case):
    def parse(self, ref):
        return self.script("release-tag.sh", ref, cwd=self.root)

    def test_a_candidate_is_a_prerelease_and_a_final_is_not(self):
        self.assertEqual(self.ok(self.parse("v1.19.0.1-rc.8")),
                         "tag=v1.19.0.1-rc.8\nversion=1.19.0.1\nprerelease=true\n")
        self.assertEqual(self.ok(self.parse("refs/tags/v1.19.0.1")),
                         "tag=v1.19.0.1\nversion=1.19.0.1\nprerelease=false\n")

    def test_anything_else_is_refused(self):
        for bad in ("v1.19.0", "1.19.0.1", "v1.19.0.1-rc", "v1.19.0.1-rc.", "v1.19.0.1-rc.1a", "v1.19.0.1-beta.1",
                    "v1.19.0.1-rc.1-rc.2", "v1.19.0.1.2", "v1.19.0.1\nprerelease=true", "dev",
                    "refs/heads/v1.19.0.1", "refs/heads/dev", "v1.19.0.1-rc.0", "v1.19.0.1-rc.08"):
            self.refused(self.parse(bad), "not a release tag")

    def test_a_tag_that_the_images_cannot_report_is_refused(self):
        self.ok(self.parse("v1.19.0.1-rc.99"))
        self.ok(self.parse("v1.19.10.1-rc.9"))
        for long in ("v1.19.0.1-rc.100", "refs/tags/v1.19.0.1-rc.100", "v1.19.10.1-rc.10"):
            self.refused(self.parse(long), "is too long: a release tag has at most 15 characters")


class Library(Case):
    """ember-meshcore-sha.sh and prepare-prerelease.sh, with a local ember-meshcore."""

    def setUp(self):
        super().setUp()
        self.library = os.path.join(self.root, "ember-meshcore")
        self.init(self.library)
        self.first = self.commit("one", self.library)
        self.git("tag", "-a", "v0.1.0", "-m", "x", repo=self.library)
        self.git("tag", "light", repo=self.library)
        self.dev = self.commit("two", self.library)
        self.git("branch", "x/dev", self.first, repo=self.library)
        self.env["EMBER_MESHCORE_URL"] = f"file://{self.library}"
        # The repository to release, with the scripts under test.
        self.init()
        for name in ("prepare-prerelease.sh", "version.sh", "ember-meshcore-ref.sh", "ember-meshcore-sha.sh",
                     "release-summary.sh", "release-tag.sh"):
            os.makedirs(os.path.join(self.repo, ".github", "scripts"), exist_ok=True)
            shutil.copy(os.path.join(HERE, name), os.path.join(self.repo, ".github", "scripts", name))
        self.write(".github/ember-meshcore-ref", "# The ref.\ndev\n")
        self.write("embermesh/src/version.rs", 'pub const MESHCORE_BASE: &str = "1.19.0";\n'
                                               "pub const EMBERMESH_REVISION: u32 = 1;\n")
        self.commit("feat: x")

    def sha(self, ref):
        return self.script("ember-meshcore-sha.sh", ref)

    def test_a_ref_becomes_a_full_commit(self):
        for ref, want in (("dev", self.dev), ("refs/heads/dev", self.dev), ("x/dev", self.first),
                          ("v0.1.0", self.first), ("light", self.first), (self.first, self.first)):
            self.assertEqual(self.ok(self.sha(ref)).strip(), want, ref)

    def test_a_ref_that_is_not_there_is_refused(self):
        for bad in ("nope", self.dev[:12], "0" * 40, "-x", "a b", "*", "HEAD", "refs/heads/v0.1.0", "refs/tags/dev",
                    self.git("rev-parse", "HEAD^{tree}", repo=self.library)):
            self.assertNotEqual(self.sha(bad).returncode, 0, bad)

    def test_a_commit_of_no_branch_or_tag_is_refused(self):
        # As GitHub does for a fork's commits: under refs/pull/ or under no ref, but served by hash.
        self.git("config", "uploadpack.allowAnySHA1InWant", "true", repo=self.library)
        self.git("checkout", "-q", "--detach", repo=self.library)
        fork = self.commit("from a fork", self.library)
        pull = self.commit("from a pull request", self.library)
        self.git("update-ref", "refs/pull/7/head", pull, repo=self.library)
        self.git("checkout", "-q", "dev", repo=self.library)
        self.init(os.path.join(self.root, "other"))
        self.git("fetch", "-q", self.env["EMBER_MESHCORE_URL"], fork, repo=os.path.join(self.root, "other"))
        for bad in (fork, pull):
            self.refused(self.sha(bad), "no branch or tag of ember-meshcore has the commit")
            self.refused(self.prepare("", bad), "no branch or tag of ember-meshcore has the commit")
        self.refused(self.sha("refs/pull/7/head"), "not a branch or a tag")
        self.refused(self.sha("pull/7/head"), "has no branch or tag")
        self.assertEqual(self.pinned(), "dev", "a refusal changes nothing")
        # Once it is merged or tagged, it is one of the library's own.
        self.git("tag", "merged", pull, repo=self.library)
        self.assertEqual(self.ok(self.sha(fork)).strip(), fork)

    def prepare(self, *args):
        return self.bash(os.path.join(self.repo, ".github/scripts/prepare-prerelease.sh"), *args)

    def pinned(self):
        return self.ok(self.script("ember-meshcore-ref.sh", os.path.join(self.repo, ".github/ember-meshcore-ref"))).strip()

    def test_the_default_is_the_next_candidate_with_the_library_commit(self):
        self.assertEqual(self.ok(self.prepare("", "")), "v1.19.0.1-rc.1\n")
        self.assertEqual(self.pinned(), self.dev)
        self.git("tag", "v1.19.0.1-rc.1")
        self.assertEqual(self.ok(self.prepare("1.19.0.1", "v0.1.0", "pre-release", "")), "v1.19.0.1-rc.2\n")
        self.assertEqual(self.pinned(), self.first)

    def test_a_candidate_number_that_the_images_cannot_report_is_not_tagged(self):
        for n in range(1, 99):
            self.git("tag", f"v1.19.0.1-rc.{n}")
        self.assertEqual(self.ok(self.prepare()), "v1.19.0.1-rc.99\n")
        self.git("tag", "v1.19.0.1-rc.99")
        self.git("checkout", "-q", ".github/ember-meshcore-ref")
        self.refused(self.prepare(), "v1.19.0.1-rc.100 is too long")
        self.assertEqual(self.pinned(), "dev", "a refusal changes nothing")

    def test_a_final_needs_its_kind_the_typed_version_and_a_summary(self):
        self.refused(self.prepare("", "", "final", FINAL), "docs/releases/v1.19.0.1.md is missing")
        self.commit("docs: summary", **{"docs__releases__v1.19.0.1.md": "# EmberMesh\n\nText.\n"})
        for wrong in ("", "yes", "1.19.0.2", "1.19.0.1-rc.1", " 1.19.0.1"):
            self.refused(self.prepare("1.19.0.1", "", "final", wrong), "To confirm the final release")
        # A typed version without the kind: one of the two is a mistake.
        self.refused(self.prepare("", "", "pre-release", "1.19.0.1"), "choose one")
        self.refused(self.prepare("", "", "Final", "1.19.0.1"), "isn't a kind of release")
        self.assertEqual(self.pinned(), "dev", "a refusal changes nothing")
        self.write(".github/ember-meshcore-ref", f"# The ref.\n{self.dev}\n")
        self.assertEqual(self.ok(self.prepare("", "", "final", "1.19.0.1")), "v1.19.0.1\n")
        self.assertEqual(self.pinned(), self.dev)

    def test_a_final_takes_only_the_library_commit_that_ci_tested(self):
        self.commit("docs: summary", **{"docs__releases__v1.19.0.1.md": "Text.\n"})
        final = ("final", "1.19.0.1")
        self.refused(self.prepare("", "", *final), 'names "dev"')
        for pin in ("dev", self.first):
            self.write(".github/ember-meshcore-ref", f"{pin}\n")
            for ref in ("dev", self.dev, self.first):
                self.refused(self.prepare("", ref, *final), "leave ember_meshcore_ref empty")
        # A full commit is not enough: it must be the library's own.
        self.write(".github/ember-meshcore-ref", "0" * 40 + "\n")
        self.refused(self.prepare("", "", *final), "no branch or tag of ember-meshcore has the commit")
        self.write(".github/ember-meshcore-ref", f"{self.first}\n")
        self.assertEqual(self.ok(self.prepare("", "", *final)), "v1.19.0.1\n")
        self.assertEqual(self.pinned(), self.first)

    def test_a_final_refuses_the_hash_of_an_annotated_tag(self):
        self.commit("docs: summary", **{"docs__releases__v1.19.0.1.md": "Text.\n"})
        tag = self.git("rev-parse", "refs/tags/v0.1.0", repo=self.library)
        self.assertNotEqual(tag, self.first)
        self.write(".github/ember-meshcore-ref", f"{tag}\n")
        r = self.prepare("", "", "final", "1.19.0.1")
        self.refused(r, "a tag's own hash, not a commit")
        self.assertIn(self.first, r.stderr)
        self.assertEqual(r.stdout, "")
        self.assertEqual(self.pinned(), tag, "a refusal changes nothing")
        # A candidate still takes it, and records the commit.
        self.assertEqual(self.ok(self.prepare("", "")), "v1.19.0.1-rc.1\n")
        self.assertEqual(self.pinned(), self.first)

    def test_a_released_or_another_version_is_refused(self):
        self.refused(self.prepare("1.19.0.2", "", "final", "1.19.0.2"), "says 1.19.0.1")
        self.git("tag", FINAL)
        # It may be a tag whose release never started: the message says how to go on.
        for args in (("", "", "final", "1.19.0.1"), ("", "")):
            r = self.prepare(*args)
            self.refused(r, "The tag v1.19.0.1 exists already")
            self.assertIn("run the Release workflow on that tag", r.stderr)
            self.assertIn("bump EMBERMESH_REVISION", r.stderr)


class Runs(Case):
    """A repository, and the workflow runs that GitHub has for its commits."""

    def setUp(self):
        super().setUp()
        self.init()

    def run_of(self, workflow, sha, *runs):
        with open(os.path.join(self.gh_dir, f"{workflow}-{sha}.json"), "w", encoding="utf-8") as f:
            json.dump({"workflow_runs": [
                {"run_number": n, "event": event, "status": status, "conclusion": conclusion, "html_url": "https://run"}
                for n, (event, status, conclusion) in enumerate(runs)]}, f)

    def both(self, sha, *runs):
        for workflow in ("ci.yml", "firmware.yml"):
            self.run_of(workflow, sha, *runs)


class CiGreen(Runs):
    def setUp(self):
        super().setUp()
        self.code = self.commit("feat: code", src__a="1")

    def check(self):
        return self.script("check-ci-green.sh", "dev")

    def test_both_must_pass_on_the_commit(self):
        self.refused(self.check(), "ci.yml has no run")
        good = ("push", "completed", "success")
        self.run_of("ci.yml", self.code, good)
        self.refused(self.check(), "firmware.yml has no run")
        self.run_of("firmware.yml", self.code, good)
        self.ok(self.check())
        self.run_of("firmware.yml", self.code, ("push", "completed", "failure"))
        self.refused(self.check(), "firmware.yml did not pass")
        self.run_of("firmware.yml", self.code, ("push", "in_progress", None))
        self.refused(self.check(), "in_progress")

    def test_the_newest_run_counts_and_a_pull_request_does_not(self):
        good, bad = ("push", "completed", "success"), ("workflow_dispatch", "completed", "failure")
        self.both(self.code, good, bad)
        self.refused(self.check(), "did not pass")
        self.both(self.code, bad, good)
        self.ok(self.check())
        self.both(self.code, ("pull_request", "completed", "success"))
        self.refused(self.check(), "has no run")

    def test_only_documentation_may_come_after_the_run(self):
        self.both(self.code, ("push", "completed", "success"))
        self.commit("docs: page", docs__page="x")
        self.commit("docs: readme", **{"README.md": "x"})
        self.assertIn(self.code, self.ok(self.check()))
        # Code moved into docs/ is a change to the code.
        self.git("mv", "src/a", "docs/a")
        self.commit("docs: move")
        self.refused(self.check(), "has no run")

    def listed(self):
        """The calls that listed runs."""
        with open(os.path.join(self.gh_dir, "listed"), encoding="utf-8") as f:
            return f.read().split()

    def test_any_number_of_documentation_commits_may_come_after_the_run(self):
        self.both(self.code, ("push", "completed", "success"))
        for n in range(60):
            self.commit("docs: page", docs__page=str(n))
        self.assertIn(self.code, self.ok(self.check()))
        self.assertEqual(self.listed(), ["ci.yml", "firmware.yml"])

    def test_a_run_beyond_the_first_page_is_found(self):
        self.both(self.code, ("push", "completed", "success"))
        self.both("0" * 40, *[("push", "completed", "success")] * 101)
        self.assertIn(self.code, self.ok(self.check()))
        self.assertEqual(self.listed(), ["ci.yml"] * 2 + ["firmware.yml"] * 2)

    def test_it_can_check_another_commit_than_head(self):
        self.both(self.code, ("push", "completed", "success"))
        head = self.commit("feat: more", src__b="1")
        self.ok(self.script("check-ci-green.sh", "dev", self.code))
        self.refused(self.script("check-ci-green.sh", "dev", head), "has no run")
        self.assertNotEqual(self.script("check-ci-green.sh", "dev", "nope").returncode, 0)

    def test_a_failing_git_command_is_not_a_pass(self):
        self.both(self.code, ("push", "completed", "success"))
        self.commit("feat: not tested", src__b="1")
        git = shutil.which("git")
        for command in ("diff", "rev-list", "rev-parse"):
            fake = os.path.join(self.gh_dir, "git")
            with open(fake, "w", encoding="utf-8") as f:
                f.write(f'#!/bin/sh\n[ "$1" != {command} ] || exit 128\nexec {git} "$@"\n')
            os.chmod(fake, 0o755)
            r = self.check()
            self.assertNotEqual(r.returncode, 0, command)
            self.assertNotIn("passed on", r.stdout, command)


class FinalTag(Runs):
    """check-final-tag.sh, on tags as the Prerelease workflow makes them and on others."""

    REF = ".github/ember-meshcore-ref"

    def setUp(self):
        super().setUp()
        self.write(self.REF, "# The ref.\ndev\n")
        self.first = self.commit("feat: code", src__a="1")
        self.both(self.first, ("push", "completed", "success"))
        self.write(self.REF, f"# The ref.\n{LIBRARY}\n")
        self.dev = self.commit("ci: set the library commit")
        self.git("update-ref", "refs/remotes/origin/dev", self.dev)
        self.both(self.dev, ("push", "completed", "success"))

    def release(self, ref=LIBRARY, **files):
        """The commit of the Prerelease workflow, or one like it."""
        self.write(self.REF, f"# The ref.\n# For {FINAL}.\n{ref}\n")
        return self.commit(f"chore(release): {FINAL}", **files)

    def final(self):
        return self.script("check-final-tag.sh", "dev")

    def test_the_tag_of_the_prerelease_workflow_passes(self):
        self.release()
        self.assertIn(f"firmware.yml passed on {self.dev}", self.ok(self.final()))
        # Also when dev has moved on since.
        self.git("checkout", "-q", "-b", "later", self.dev)
        self.git("update-ref", "refs/remotes/origin/dev", self.commit("feat: later", src__c="1"))
        self.git("checkout", "-q", "dev")
        self.ok(self.final())

    def test_a_tag_made_by_hand_is_refused(self):
        # On the commit of dev that sets the library: CI tested the one below it with a branch.
        self.refused(self.final(), 'names "dev" on dev')
        # On a commit of dev that changes code.
        head = self.commit("feat: more", src__b="1")
        self.git("update-ref", "refs/remotes/origin/dev", head)
        self.both(head, ("push", "completed", "success"))
        self.refused(self.final(), f"changes more than {self.REF}")
        # On the merge of a pull request, and on the first commit.
        self.git("checkout", "-q", "-b", "side", self.first)
        self.commit("feat: side", src__side="1")
        self.git("merge", "-q", "--no-ff", "-m", "merge", "dev")
        self.refused(self.final(), "a merge or has no parent")
        self.git("checkout", "-q", "--detach", self.first)
        self.refused(self.final(), "a merge or has no parent")

    def test_a_tag_with_other_changes_is_refused(self):
        self.release(src__a="2")
        self.refused(self.final(), f"changes more than {self.REF}")

    def test_a_tag_on_a_commit_that_is_not_on_dev_is_refused(self):
        local = self.commit("feat: never pushed", src__b="1")
        self.both(local, ("push", "completed", "success"))
        self.release()
        self.refused(self.final(), "is not on dev")

    def test_a_tag_on_a_commit_that_did_not_pass_is_refused(self):
        self.release()
        self.both(self.dev, ("push", "completed", "failure"))
        self.refused(self.final(), "did not pass")
        self.both(self.dev)
        self.refused(self.final(), "has no run")

    def test_a_tag_with_another_library_than_ci_tested_is_refused(self):
        self.release("d" * 40)
        self.refused(self.final(), "The tag names ember-meshcore dddd")


class Changes(unittest.TestCase):
    def test_breaking_commits_come_first_with_their_text(self):
        out = rc.render([
            ("aaa1111", "fix: small", ""),
            ("bbb2222", "feat(cli)!: drop x", "Why.\n\nBREAKING CHANGE: `x` is gone;\nuse y.\n\nMore: about it.\n\n"
                                              "Co-Authored-By: A <a@example.invalid>\nBREAKING CHANGE: not a footer's end\n"),
            ("ccc3333", "perf: fast", "BREAKING-CHANGE: slow is gone.\nRefs #1\n"),
            ("ddd4444", "refactor(x)!: move", "It says BREAKING CHANGE: in the middle.\n"),
            ("eee5555", "chore(release): v1.0.0.0-rc.1", ""),
            ("eee6666", "chore(release): v1.0.0.0", ""),
        ], 10_000)
        self.assertEqual(out, textwrap.dedent("""\
            #### Breaking changes

            - feat(cli)!: drop x (bbb2222)

              `x` is gone; use y.

              More: about it.

              not a footer's end

            - perf: fast (ccc3333)

              slow is gone.

            - refactor(x)!: move (ddd4444)

            #### Other changes

            - fix: small (aaa1111)
            """))

    def test_only_the_commit_of_a_tag_is_left_out(self):
        self.assertIsNone(rc.render([("aaa1111", "chore(release): v1.19.0.1-rc.12", "")], 10_000))
        for subject in ("chore(release): v2 of the notes", "chore(release): sign the manifest", "chore(release)!: drop x",
                        "chore(release): v1.19.0.1 is next"):
            self.assertIn(f"- {subject} (aaa1111)", rc.render([("aaa1111", subject, "")], 10_000))

    def test_only_a_trailer_ends_the_text_of_a_footer(self):
        for line in ("T-Deck: the store moves.", "Read-only: the card.", "Heltec-V3: flash it over USB.", "Note: more."):
            self.assertEqual(rc.breaking_texts(f"BREAKING CHANGE: one\n{line}\ntwo"), [[f"one {line} two"]])
        for line in ("Co-Authored-By: A <a@example.invalid>", "Co-authored-by: A <a@example.invalid>",
                     "Signed-off-by: A <a@example.invalid>", "Reviewed-by: A", "Claude-Session: https://example.invalid/x",
                     "Refs: 1", "Closes #1"):
            self.assertEqual(rc.breaking_texts(f"BREAKING CHANGE: one\n{line}\ntwo"), [["one"]], line)

    def test_what_github_would_read_as_markup_is_escaped(self):
        for text, want in (
                ("fix: take <dir> and [x](https://e.invalid)", r"fix: take \<dir> and \[x\](https://e.invalid)"),
                ("fix: ask @someone", "fix: ask @&#8203;someone"),
                # Code stays as it is, with one backtick or more; outside it, all is text again.
                ("fix: `get <x>[0]` for <y>", r"fix: `get <x>[0]` for \<y>"),
                ("fix: ``a ` <b> @c`` @d", "fix: ``a ` <b> @c`` @&#8203;d"),
                # A backtick without a partner opens nothing.
                ("fix: a ` and <b>", r"fix: a ` and \<b>"),
                ("fix: `` <a> ` <b>", r"fix: `` \<a> ` \<b>"),
                # A backslash in the text must not undo the escape after it.
                (r"fix: C:\[x] \<y>", r"fix: C:\\\[x\] \\\<y>")):
            self.assertEqual(rc.escape(text), want)
        out = rc.render([("aaa1111", "feat!: drop <a>", "BREAKING CHANGE: use [b],\n`c <d>` or @e."),
                         ("bbb2222", "fix: <f>", "")], 10_000)
        self.assertIn("- feat!: drop \\<a> (aaa1111)\n\n  use \\[b\\], `c <d>` or @&#8203;e.\n", out)
        self.assertIn("- fix: \\<f> (bbb2222)\n", out)

    def test_what_does_not_fit_is_counted(self):
        log = [("%07x" % i, "fix: é number", "") for i in range(500)]
        log.append(("fffffff", "feat!: old", "BREAKING CHANGE: text."))
        out = rc.render(log, 4000, "https://compare")
        self.assertLessEqual(len(out.encode()), 4000)
        self.assertGreater(len(out.encode()), 3900)
        self.assertIn("feat!: old (fffffff)\n\n  text.", out)
        kept = out.count("fix: ")
        self.assertTrue(out.endswith(
            f"- ... and {500 - kept} older commits that do not fit here: see [all of them](https://compare).\n"))
        self.assertNotIn("do not fit", rc.render(log, 100_000))
        with self.assertRaises(SystemExit):
            rc.render(log, 50)


class Notes(Case):
    def setUp(self):
        super().setUp()
        self.init()
        self.boards = os.path.join(self.root, "boards.json")
        with open(self.boards, "w", encoding="utf-8") as f:
            json.dump({"boards": [{"name": "b", "title": "Board B", "status": "untested"},
                                  {"name": "c", "title": "Board C", "status": "released"}],
                       "images": [{"board": "b", "release": True}, {"board": "c", "release": True}]}, f)
        self.commit("feat: first")

    def notes(self, tag, library=LIBRARY):
        return self.script("release-notes.sh", tag, self.boards, library)

    def many(self, n):
        for i in range(n):
            self.git("commit", "-q", "--allow-empty", "-m", f"fix: number {i}")

    def test_a_candidate_lists_every_commit_since_the_tag_before(self):
        self.git("tag", "v1.19.0.1-rc.7")
        self.commit("feat(lbt)!: slots\n\nBREAKING CHANGE: `backoff.multiplier`\nis gone.")
        self.many(130)
        head = self.git("rev-parse", "HEAD")
        self.git("tag", "v1.19.0.1-rc.8")
        out = self.ok(self.notes("v1.19.0.1-rc.8"))
        self.assertTrue(out.startswith("**This is a pre-release.**"))
        self.assertIn("Since v1.19.0.1-rc.7 (", out)
        self.assertEqual(out.count("- fix: number "), 130)
        self.assertIn("  `backoff.multiplier` is gone.\n", out)
        self.assertLess(out.index("feat(lbt)!: slots"), out.index("fix: number 129"))
        self.assertNotIn("feat: first", out)
        self.assertNotIn("### Upgrade", out)
        self.assertIn(head, out)
        self.assertIn(f"ember-meshcore/commit/{LIBRARY}", out)
        self.assertIn("- Board B\n", out)
        self.assertNotIn("Board C", out)

    def test_a_candidate_counts_from_the_last_published_release(self):
        self.git("tag", "v1.19.0.1-rc.7")
        for n in (8, 9, 10, 11):
            self.commit(f"fix: in rc.{n}")
            self.git("tag", f"v1.19.0.1-rc.{n}")
        rc = "v1.19.0.1-rc."
        bot = "github-actions[bot]"
        # rc.8 left nothing, rc.9 a draft: nobody saw their notes. rc.11 came later.
        self.releases((f"{rc}11", False, bot), (f"{rc}9", True, bot), (f"{rc}7", False, bot))
        r = self.notes(f"{rc}10")
        out = self.ok(r)
        self.assertIn(f"Since {rc}7 ([compare](https://github.com/embermesh-rs/embermesh/compare/{rc}7...{rc}10)):", out)
        for n in (8, 9, 10):
            self.assertIn(f"- fix: in rc.{n} (", out)
        self.assertNotIn("in rc.11", out)
        self.assertEqual(r.stderr, "")
        # Nothing published before it: every commit.
        self.releases()
        out = self.ok(self.notes(f"{rc}10"))
        self.assertIn("No release was published before this one. Its commits:", out)
        self.assertIn("- feat: first (", out)

    def test_without_github_the_tag_before_counts_and_the_script_says_so(self):
        self.git("tag", "v1.19.0.1-rc.7")
        self.commit("fix: y")
        self.git("tag", "v1.19.0.1-rc.8")
        r = self.notes("v1.19.0.1-rc.8")
        self.assertIn("Since v1.19.0.1-rc.7 (", self.ok(r))
        self.assertIn("count from the tag before it (v1.19.0.1-rc.7), published or not", r.stderr)
        # In the Release workflow, notes that may lack commits are worse than a job to run again.
        r = self.script("release-notes.sh", "v1.19.0.1-rc.8", self.boards, LIBRARY, GITHUB_ACTIONS="true", GH_TOKEN="x")
        self.refused(r, "run this job again")
        self.assertEqual(r.stdout, "")

    def test_the_first_final_has_its_summary_instead_of_a_list(self):
        self.git("tag", "v1.19.0.1-rc.7")
        self.commit("docs: summary", **{f"docs__releases__{FINAL}.md": textwrap.dedent("""\
            # EmberMesh v1.19.0.1

            Short [text](../flashing.md#x)
            in two lines.

            ## Breaking

            - One, which goes
              on here.
            - Two.

            | a | b |
            |---|---|

            ```sh
            # a comment
            ```
            """)})
        self.git("tag", FINAL)
        out = self.ok(self.notes(FINAL))
        self.assertNotIn("pre-release", out)
        self.assertNotIn("# EmberMesh v1.19.0.1\n", out)
        self.assertIn("Short [text](https://github.com/embermesh-rs/embermesh/blob/v1.19.0.1/docs/flashing.md#x)"
                      " in two lines.\n", out)
        self.assertIn("\n### Breaking\n\n- One, which goes on here.\n- Two.\n\n| a | b |\n|---|---|\n\n"
                      "```sh\n# a comment\n```\n", out)
        self.assertIn("### Upgrade\n", out)
        self.assertIn("rc.1 to rc.7", out)
        self.assertIn("A KISS modem gets a new key", out)
        self.assertIn(LIBRARY, out)
        self.assertNotIn("### Changes", out)
        self.assertNotIn("feat: first", out)

    def test_a_later_final_counts_from_the_last_final_below_it(self):
        self.git("tag", FINAL)
        self.commit("fix: in between")
        self.git("tag", "v1.19.0.2-rc.1")
        self.commit("docs: summary", **{"docs__releases__v1.19.0.2.md": "Text.\n"})
        self.git("tag", "v1.19.0.2")
        self.git("tag", "v1.20.0.1")
        out = self.ok(self.notes("v1.19.0.2"))
        self.assertIn("Since v1.19.0.1 (", out)
        self.assertIn("- fix: in between (", out)
        self.assertNotIn("feat: first", out)
        self.assertNotIn("rc.1 to rc.7", out)

    def test_a_final_counts_from_the_last_published_final(self):
        self.git("tag", FINAL)
        for n in (2, 3):
            self.commit(f"fix: in 1.19.0.{n}", **{f"docs__releases__v1.19.0.{n}.md": "Text.\n"})
            self.git("tag", f"v1.19.0.{n}-rc.1")
            self.git("tag", f"v1.19.0.{n}")
        bot = "github-actions[bot]"
        # The release of v1.19.0.2 stopped at a draft; a published candidate is not a final.
        self.releases(("v1.19.0.3-rc.1", False, bot), ("v1.19.0.2", True, bot), (FINAL, False, bot))
        r = self.notes("v1.19.0.3")
        out = self.ok(r)
        self.assertIn(f"Since {FINAL} (", out)
        self.assertIn("- fix: in 1.19.0.2 (", out)
        self.assertEqual(r.stderr, "")
        # No final was published: the summary stands alone.
        self.releases(("v1.19.0.3-rc.1", False, bot))
        self.assertNotIn("### Changes", self.ok(self.notes("v1.19.0.3")))
        # GitHub cannot be asked: on a developer's machine the tag below, with a warning.
        os.remove(os.path.join(self.gh_dir, "releases.json"))
        r = self.notes("v1.19.0.3")
        self.assertIn("Since v1.19.0.2 (", self.ok(r))
        self.assertIn("::warning::cannot read the releases", r.stderr)
        self.assertIn("count from the tag before it (v1.19.0.2), published or not", r.stderr)
        # In GitHub Actions a final stops, with a token or without.
        for env in ({"GH_TOKEN": "x"}, {}):
            r = self.script("release-notes.sh", "v1.19.0.3", self.boards, LIBRARY, GITHUB_ACTIONS="true", **env)
            self.refused(r, "run this job again")
            self.assertEqual(r.stdout, "")

    def test_a_final_without_a_summary_is_refused(self):
        self.git("tag", FINAL)
        r = self.notes(FINAL)
        self.refused(r, f"docs/releases/{FINAL}.md is missing")
        self.assertEqual(r.stdout, "")
        for i, empty in enumerate(("", "# Title\n\n", "# Title\n\n<!-- to do -->\n## Part\n",
                                   "# Title\n\n<!--\nto do\n-->\n## Part\n<!-- a\nb --> <!-- c -->\n",
                                   "# Title\n<!--\nnever closed\n")):
            self.commit("docs: x", **{f"docs__releases__v1.19.0.{i + 2}.md": empty})
            self.git("tag", f"v1.19.0.{i + 2}")
            self.refused(self.notes(f"v1.19.0.{i + 2}"), "has no text")

    def test_the_notes_stay_below_githubs_limit(self):
        self.git("tag", "v1.19.0.1-rc.7")
        for _ in range(3):
            self.git("commit", "-q", "--allow-empty", "-m", "fix: " + "x" * 50_000)
        self.git("tag", "v1.19.0.1-rc.8")
        out = self.ok(self.notes("v1.19.0.1-rc.8"))
        self.assertLessEqual(len(out), 125_000)
        self.assertIn("- ... and 1 older commits that do not fit here", out)

    def test_bad_arguments_are_refused(self):
        self.git("tag", "v1.19.0.1-rc.8")
        self.refused(self.notes("v1.19.0.1-rc.8", "dev"), "not a full ember-meshcore commit")
        self.refused(self.notes("v1.19.0.1-rc.9"), "no tag")
        self.refused(self.notes("v1.19.0"), "not a release tag")


class Workflows(Case):
    """The steps that decide what is published, taken from the workflow files."""

    def publish(self, tag, prerelease, manifest_prerelease, *before, lose="", twice=""):
        """Run the steps of the publish job. `before`: the releases GitHub has already."""
        cwd = os.path.join(self.root, tag)
        shutil.rmtree(cwd, ignore_errors=True)
        self.releases(*before)
        for name, text in (("lose", lose), ("twice", twice)):
            with open(os.path.join(self.gh_dir, name), "w", encoding="utf-8") as f:
                f.write(text)
        if os.path.exists(os.path.join(self.gh_dir, "calls")):
            os.remove(os.path.join(self.gh_dir, "calls"))
        for d in ("dist", "manifest", "notes"):
            os.makedirs(os.path.join(cwd, d))
        for path, text in (("dist/SHA256SUMS", "x\n"), ("manifest/manifest.json.sig", "x\n"), ("notes/notes.md", "x\n"),
                           ("manifest/manifest.json", json.dumps({"tag": tag, "prerelease": manifest_prerelease}))):
            with open(os.path.join(cwd, path), "w", encoding="utf-8") as f:
                f.write(text)
        summary = os.path.join(cwd, "summary")
        for name in ("The tag and the manifest name the same kind of release",
                     "No other release of this tag, and no draft of an earlier run", "Create the draft release",
                     "The draft holds every file", "Publish the release"):
            r = self.bash("-e", "-c", step("workflows/release.yml", name), cwd=cwd, TAG=tag, PRERELEASE=prerelease,
                          GITHUB_STEP_SUMMARY=summary)
            if r.returncode != 0:
                return r, self.calls(), None
        with open(summary, encoding="utf-8") as f:
            return r, self.calls(), f.read()

    def test_a_candidate_is_published_as_a_prerelease(self):
        r, calls, summary = self.publish("v1.19.0.1-rc.8", "true", True)
        self.ok(r)
        create, edit = calls
        self.assertIn(" --draft --prerelease=true ", create)
        self.assertEqual(edit.split(), ["release", "edit", "v1.19.0.1-rc.8", "--repo", "embermesh-rs/embermesh",
                                        "--draft=false", "--prerelease"])
        self.assertIn("Published as a pre-release", summary)

    def test_a_final_is_published_as_the_latest_release(self):
        r, calls, summary = self.publish(FINAL, "false", False)
        self.ok(r)
        create, edit = calls
        self.assertIn(" --draft --prerelease=false ", create)
        self.assertNotIn("--latest", create)
        self.assertEqual(edit.split(), ["release", "edit", FINAL, "--repo", "embermesh-rs/embermesh",
                                        "--draft=false", "--prerelease=false", "--latest"])
        self.assertIn("Published as the latest release", summary)

    def test_nothing_is_published_when_the_manifest_disagrees(self):
        for tag, flag, manifest in ((FINAL, "true", False), ("v1.19.0.1-rc.8", "false", True), ("v1.19.0.2", "", False)):
            r, calls, _ = self.publish(tag, flag, manifest)
            self.refused(r, "the manifest is for")
            self.assertEqual(calls, [])

    def test_the_draft_of_a_failed_run_is_replaced(self):
        bot = "github-actions[bot]"
        others = [("v1.19.0.1-rc.7", False, bot), ("v1.19.0.1-rc.1", True, bot)]
        r, calls, _ = self.publish("v1.19.0.1-rc.8", "true", True, *others, ("v1.19.0.1-rc.8", True, bot),
                                   ("v1.19.0.1-rc.8", True, bot))
        self.ok(r)
        self.assertEqual([c.split()[:4] for c in calls[:2]], [
            ["api", "--method", "DELETE", f"repos/embermesh-rs/embermesh/releases/{n}"] for n in (2, 3)])
        self.assertEqual([c.split()[1] for c in calls[2:]], ["create", "edit"])

    def test_a_published_release_or_somebodys_draft_is_left_alone(self):
        bot, tag = "github-actions[bot]", "v1.19.0.1-rc.8"
        for release, why in (((tag, False, bot), "is published already"), ((tag, True, "someone"), "someone made a draft")):
            # Not even the workflow's own draft beside it goes.
            r, calls, _ = self.publish(tag, "true", True, (tag, True, bot), release)
            self.refused(r, why)
            self.assertEqual(calls, [])

    def test_an_incomplete_or_a_second_draft_is_not_published(self):
        for lose in ("SHA256SUMS", "manifest.json.sig"):
            r, calls, _ = self.publish("v1.19.0.1-rc.8", "true", True, lose=lose)
            self.refused(r, "does not hold exactly the files of this run")
            self.assertIn(f"> {lose} 2 uploaded", r.stdout)
            self.assertEqual([c.split()[1] for c in calls], ["create"])
        r, calls, _ = self.publish("v1.19.0.1-rc.8", "true", True, twice="2")
        self.refused(r, "there must be one release")
        self.assertEqual([c.split()[1] for c in calls], ["create"])

    def outputs(self, name, cwd):
        """What a step of release.yml writes to $GITHUB_OUTPUT."""
        output = os.path.join(self.root, "output")
        open(output, "w", encoding="utf-8").close()
        self.ok(self.bash("-e", "-c", step("workflows/release.yml", name), cwd=cwd, GITHUB_OUTPUT=output))
        with open(output, encoding="utf-8") as f:
            text = f.read()
        values = {m[1]: m[2] for m in re.finditer(r"^(\w+)<<END\n(.*?)\nEND$", text, re.M | re.S)}
        return values or dict(line.split("=", 1) for line in text.splitlines())

    SCRIPTS = ("release-manifest.py", "otafix_lock.py", "gdfu_lock.py", "verify-esp-key.py", "artifact-hashes.sh")
    # The steps that check what the signing jobs run, with the directories they make.
    CHECKS = {"The signer and the scripts are the ones their jobs made": ("signer", "scripts"),
              "The signer, the scripts and the locks are the ones their jobs made": ("signer", "scripts", "locks")}

    def tool_hashes(self):
        """The outputs of the jobs `signer` and `scripts`, as the signing jobs get them."""
        built = os.path.join(self.root, "built")
        self.write("target/release/xtask", "the signer", built)
        got = self.outputs("SHA-256 of the scripts and the locks", os.path.join(GITHUB, ".."))
        return {"SIGNER_SHA256": self.outputs("SHA-256 of the xtask", built)["sha256"],
                "SCRIPTS_SHA256": got["scripts"], "LOCKS_SHA256": got["locks"]}

    def tool_downloads(self):
        """The directory of a signing job after its download step."""
        cwd = os.path.join(self.root, "signing")
        shutil.rmtree(cwd, ignore_errors=True)
        self.write("signer-download/xtask", "the signer", cwd)
        os.makedirs(os.path.join(cwd, "scripts-download"))
        for script in self.SCRIPTS:
            shutil.copy(os.path.join(HERE, script), os.path.join(cwd, "scripts-download"))
        for lock in ("otafix", "gdfu"):
            os.makedirs(os.path.join(cwd, f"{lock}-lock"))
            shutil.copy(os.path.join(GITHUB, f"{lock}.lock"), os.path.join(cwd, f"{lock}-lock"))
        return cwd

    def test_the_signing_jobs_refuse_a_changed_signer_script_or_lock(self):
        sha = self.tool_hashes()

        def check(name, spoil="", **env):
            cwd = self.tool_downloads()
            if spoil:
                with open(os.path.join(cwd, spoil), "a", encoding="utf-8") as f:
                    f.write("x")
            return self.bash("-e", "-c", step("workflows/release.yml", name), cwd=cwd, **{**sha, **env})

        files = ["signer-download/xtask", *(f"scripts-download/{s}" for s in self.SCRIPTS)]
        for (name, made), checked in zip(self.CHECKS.items(), (
                files, [*files, "otafix-lock/otafix.lock", "gdfu-lock/gdfu.lock"])):
            self.ok(check(name))
            for path in checked:
                self.refused(check(name, spoil=path), "FAILED")
            for missing in list(sha)[:len(made)]:
                self.assertNotEqual(check(name, **{missing: ""}).returncode, 0, missing)

    def test_an_extra_file_in_a_download_is_never_run(self):
        sha = self.tool_hashes()
        ran = os.path.join(self.root, "ran")
        planted = os.path.join(self.root, "planted.py")
        with open(planted, "w", encoding="utf-8") as f:
            f.write(f"open({ran!r}, 'w').close()\nraise SystemExit('planted')\n")
        want = {"signer": {"xtask"}, "scripts": set(self.SCRIPTS), "locks": {"otafix.lock", "gdfu.lock"}}
        manifest = step("workflows/release.yml", "Make manifest.json")
        env = {**sha, "TAG": FINAL}
        for name, made in self.CHECKS.items():
            cwd = self.tool_downloads()
            for script in ("otafix_lock", "gdfu_lock"):
                # Python takes this kind without a look at the script beside it.
                py_compile.compile(planted, importlib.util.cache_from_source(
                    os.path.join(cwd, "scripts-download", f"{script}.py")), doraise=True,
                    invalidation_mode=py_compile.PycInvalidationMode.UNCHECKED_HASH)
            self.write("signer-download/extra", "x", cwd)
            self.ok(self.bash("-e", "-c", step("workflows/release.yml", name), cwd=cwd, **env))
            for d in made:
                self.assertEqual(set(os.listdir(os.path.join(cwd, d))), want[d])
        # The manifest's step loads both locks, then stops: there is no dist/ here.
        self.refused(self.bash("-e", "-c", manifest, cwd=cwd, **env), "GITHUB_SHA is not 40")
        self.assertFalse(os.path.exists(ran))
        # The planted file does run where it was downloaded.
        shutil.rmtree(os.path.join(cwd, "manifest"))
        r = self.bash("-e", "-c", manifest.replace("scripts/", "scripts-download/"), cwd=cwd, **env)
        self.refused(r, "planted")
        self.assertTrue(os.path.exists(ran))

    def test_the_signing_jobs_take_exactly_the_files_their_jobs_listed(self):
        with open(os.path.join(GITHUB, "workflows/release.yml"), encoding="utf-8") as f:
            release = f.read()
        build = os.path.join(self.root, "build")
        # What esp-build uploads, from files as xtask names them, and others that it must not upload.
        for board in ("xiao_esp32s3", "rak3112", "lilygo_tbeam_1w", "station_g2", "lilygo_tbeam_supreme", "heltec_v3",
                      "heltec_v4", "heltec_v4r8", "lilygo_tdeck"):
            for end in (".ota", "-merged.bin", ".bin", ".elf"):
                self.write(f"embermesh/fw-esp/out/{board}_companion{end}", f"{board}{end}", build)
        esp = self.outputs("SHA-256 of the images to sign", os.path.join(build, "embermesh"))["sha256"]
        upload = re.search(r"name: firmware-images-esp-unsigned\n +path: \|\n((?: +embermesh/.*\n)+)", release)[1]
        uploaded = sorted(p for pattern in upload.split() for p in glob.glob(os.path.join(build, pattern)))
        self.assertEqual(len(uploaded), 9 * 2 + 1)
        # dist/, with the list that collect-assets.sh writes.
        self.write("dist/a.uf2", "a", build)
        self.write("dist/b.zip", "b", build)
        dist_dir = os.path.join(build, "dist")
        self.ok(self.bash("-c", "sha256sum a.uf2 b.zip > SHA256SUMS", cwd=dist_dir))
        dist = self.outputs("SHA-256 of the list of the published files", build)["sha256"]

        for name, directory, paths, sha, some in (
                ("The images are the ones esp-build made", "images", uploaded, esp, "rak3112_companion.ota"),
                ("The published files are the ones assemble made", "dist", glob.glob(f"{dist_dir}/*"), dist, "a.uf2")):
            def check(change="", list_sha256=sha):
                cwd = os.path.join(self.root, "download")
                shutil.rmtree(cwd, ignore_errors=True)
                files = os.path.join(cwd, directory)
                os.makedirs(files)
                for path in paths:
                    shutil.copy(path, files)
                # As the step before leaves it.
                os.makedirs(os.path.join(cwd, "scripts"))
                shutil.copy(os.path.join(HERE, "artifact-hashes.sh"), os.path.join(cwd, "scripts"))
                self.ok(self.bash("-e", "-c", change, cwd=files))
                return self.bash("-e", "-c", step("workflows/release.yml", name), cwd=cwd, LIST_SHA256=list_sha256)

            self.ok(check())
            self.refused(check(f"echo x >> {some}"), f"{some}: FAILED")
            for extra in (f"rm {some}", "touch extra.ota", "touch .hidden", "mkdir extra", f"ln -s {some} extra",
                          f"mv {some} ../moved; ln -s ../moved {some}"):
                self.refused(check(extra), "does not hold exactly the listed files")
            # A changed file with a list to match.
            self.refused(check(f"echo x >> {some}; sha256sum $(cut -c67- SHA256SUMS) > new; mv new SHA256SUMS"),
                         "SHA256SUMS: FAILED")
            self.refused(check("rm SHA256SUMS"), "SHA256SUMS")
            # No output of the job.
            self.assertNotEqual(check(list_sha256="").returncode, 0)

    def test_the_downloads_are_checked_before_a_step_can_see_a_signing_key(self):
        with open(os.path.join(GITHUB, "workflows/release.yml"), encoding="utf-8") as f:
            release = f.read()

        def job(name):
            return re.search(rf"^  {name}:\n(.*?)(?=^  [\w-]+:\n|\Z)", release, re.M | re.S)[1]

        self.assertIn("      images-sha256: ${{ steps.images.outputs.sha256 }}\n", job("esp-build"))
        self.assertIn("      dist-sha256: ${{ steps.dist.outputs.sha256 }}\n", job("assemble"))
        for name, download, made, output in (
                ("esp-sign", "Download the unsigned images, the signer and the scripts",
                 "The images are the ones esp-build made", "esp-build.outputs.images-sha256"),
                ("manifest-sign", "Download the published files, the signer and the scripts",
                 "The published files are the ones assemble made", "assemble.outputs.dist-sha256")):
            steps = re.split(r"^      - ", job(name), flags=re.M)[1:]
            at = next(i for i, s in enumerate(steps) if s.startswith(f"name: {download}\n"))
            self.assertRegex(steps[at + 1], r"^name: The signer.* are the ones their jobs made\n")
            self.assertTrue(steps[at + 2].startswith(f"name: {made}\n"))
            for s in steps[:at + 3]:
                self.assertNotIn("secrets.", s)
            self.assertIn("SIGNER_SHA256: ${{ needs.signer.outputs.sha256 }}", steps[at + 1])
            self.assertIn("SCRIPTS_SHA256: ${{ needs.scripts.outputs.scripts-sha256 }}", steps[at + 1])
            self.assertIn(f"LIST_SHA256: ${{{{ needs.{output} }}}}", steps[at + 2])
            # Nothing later uses the downloads that were copied from.
            for s in steps[at + 2:]:
                self.assertNotRegex(s, r"-download/|-lock/")
        # assemble runs the signer's xtask too, and a later step of it has a token.
        assemble = job("assemble")
        check = assemble.index('sha256sum --check --strict <<< "$SIGNER_SHA256  signer/xtask"')
        self.assertLess(check, assemble.index("run: signer/xtask list"))
        self.assertIn("SIGNER_SHA256: ${{ needs.signer.outputs.sha256 }}", assemble[:check])

    def test_a_final_tag_is_checked_with_a_token_that_can_only_read(self):
        with open(os.path.join(GITHUB, "workflows/release.yml"), encoding="utf-8") as f:
            check = f.read().split("\n  check:\n", 1)[1].split("\n  build:\n", 1)[0]
        self.assertIn("    permissions:\n      contents: read\n", check)
        self.assertNotIn("write", check)
        self.assertIn("fetch-depth: 0\n", check)
        self.assertEqual(step("workflows/release.yml", "A final release is a commit of dev that passed CI and Firmware"),
                         ".github/scripts/check-final-tag.sh dev")

    def test_a_tag_takes_the_library_only_by_commit(self):
        run = step("actions/ember-meshcore/action.yml", "Read the ember-meshcore ref")
        ref_file = "embermesh/.github/ember-meshcore-ref"
        self.init()
        os.makedirs(os.path.join(self.repo, "embermesh/.github/scripts"))
        shutil.copy(os.path.join(HERE, "ember-meshcore-ref.sh"), os.path.join(self.repo, "embermesh/.github/scripts"))
        self.write(ref_file, "dev\n")
        output = os.path.join(self.root, "output")

        def read(ref, github_ref):
            open(output, "w", encoding="utf-8").close()
            r = self.bash("-e", "-c", run, REF=ref, GITHUB_REF=github_ref, GITHUB_OUTPUT=output)
            with open(output, encoding="utf-8") as f:
                return r, f.read()

        self.assertEqual(read("", "refs/heads/dev")[1], "ref=dev\n")
        self.assertEqual(read(LIBRARY, "refs/tags/v1.19.0.1")[1], f"ref={LIBRARY}\n")
        for ref in ("", "dev"):
            r, out = read(ref, "refs/tags/v1.19.0.1")
            self.refused(r, "full ember-meshcore commit")
            self.assertEqual(out, "")
        # A tag of the Prerelease workflow names the commit itself.
        self.write(ref_file, f"# x\n{LIBRARY}\n")
        self.assertEqual(read("", "refs/tags/v1.19.0.1")[1], f"ref={LIBRARY}\n")

    def test_every_release_job_gets_the_library_commit_and_no_cache(self):
        def text(path):
            with open(os.path.join(GITHUB, path), encoding="utf-8") as f:
                return f.read()

        release = text("workflows/release.yml")
        self.assertNotIn("actions/cache@", release)
        sha = "${{ needs.check.outputs.ember-meshcore-sha }}"
        use = "- uses: ./embermesh/.github/actions/ember-meshcore\n"
        self.assertEqual(release.count(use), 3)
        self.assertEqual(release.count(f"{use}        with:\n          ref: {sha}\n"), 3)
        self.assertIn(f"      ember-meshcore-ref: {sha}\n", release)
        build = text("workflows/build.yml")
        self.assertEqual(build.count(use), 1)
        self.assertIn(f"{use}        with:\n          ref: ${{{{ inputs.ember-meshcore-ref }}}}\n", build)
        for path in ("workflows/build.yml", "actions/esp-toolchain/action.yml"):
            caches = re.findall(r"uses: actions/cache@.*\n\s*(.*)\n|(if: .*)\n\s*uses: actions/cache@", text(path))
            self.assertEqual(["".join(c) for c in caches], ["if: ${{ github.ref_type != 'tag' }}"], path)

    def test_every_image_is_built_and_checked_with_the_tag(self):
        """The images report the tag (EM_RELEASE_TAG); a release with another number in one fails."""
        def text(path):
            with open(os.path.join(GITHUB, path), encoding="utf-8") as f:
                return f.read()

        def job(name, path="workflows/release.yml"):
            return re.split(r"\n  [\w-]+:\n", text(path).split(f"\n  {name}:\n", 1)[1], maxsplit=1)[0]

        tag = "${{ needs.check.outputs.tag }}"
        self.assertIn("      tag: ${{ steps.tag.outputs.tag }}\n", job("check"))
        self.assertIn(f"      release-tag: {tag}\n", job("build"))
        # For the whole job: the xtask is built with the tag too.
        self.assertIn("      EM_RELEASE_TAG: ${{ inputs.release-tag }}\n", job("shard", "workflows/build.yml").split("    steps:\n")[0])
        esp = job("esp-build")
        self.assertIn(f"      EM_RELEASE_TAG: {tag}\n", esp.split("    steps:\n")[0])
        # The other callers of build.yml build no release: their images keep the plain version.
        self.assertNotIn("release-tag", text("workflows/firmware.yml"))
        # Before the packages are signed, and then every file that is published.
        check = "python3 -I .github/scripts/check-image-versions.py"
        name = "Every ESP32-S3 image reports the version of the tag"
        self.assertEqual(step("workflows/release.yml", name),
                         f'{check} "$EM_RELEASE_TAG" fw-esp/out/*.ota fw-esp/out/*-merged.bin')
        self.assertLess(esp.index(f"- name: {name}\n"), esp.index("actions/upload-artifact@"))
        name = "Every image reports the version of the tag"
        self.assertEqual(step("workflows/release.yml", name), f'{check} "$TAG" dist')
        assemble = job("assemble")
        self.assertLess(assemble.index("- name: Collect the files to publish\n"), assemble.index(f"- name: {name}\n"))
        self.assertLess(assemble.index(f"- name: {name}\n"), assemble.index("actions/upload-artifact@"))


class ArtifactHashes(Case):
    """artifact-hashes.sh by itself."""

    def setUp(self):
        super().setUp()
        self.dir = os.path.join(self.root, "files")
        self.write("a.uf2", "a", self.dir)
        self.write("b-ota.zip", "b", self.dir)

    def list(self, *paths):
        return self.script("artifact-hashes.sh", "list", "out", *paths, cwd=self.root)

    def check(self, text, directory="files"):
        return self.bash("-c", f'{HERE}/artifact-hashes.sh check "$DIR" <<< "$LIST"', cwd=self.root, DIR=directory,
                         LIST=text)

    def test_a_list_names_each_file_with_its_hash(self):
        out = self.ok(self.list("files/a.uf2", "files/b-ota.zip"))
        self.assertEqual(out, f"out<<END\n{sha256('a')}  a.uf2\n{sha256('b')}  b-ota.zip\nEND\n")
        self.ok(self.check(out.split("\n", 1)[1].rsplit("\nEND", 1)[0]))

    def test_no_list_is_made_of_nothing_a_link_or_an_odd_name(self):
        os.symlink("a.uf2", os.path.join(self.dir, "link.uf2"))
        os.makedirs(os.path.join(self.dir, "sub"))
        self.write("sub/a.uf2", "x", self.dir)
        for paths, why in (((), "no list"), (("files/none.uf2",), "missing"), (("files/*.uf2",), "missing"),
                           (("files/link.uf2",), "not a regular file"), (("files/sub",), "not a regular file"),
                           (("files/a.uf2", "files/sub/a.uf2"), "listed twice")):
            r = self.list(*paths)
            self.refused(r, why)
            self.assertEqual(r.stdout, "", "a refusal gives no output")
        for odd in (".hidden", "-x", "a b", "a\nEND", "a\\b", "$(x)", "a;b", "\u00e9"):
            self.write(odd, "x", self.dir)
            r = self.list("files/a.uf2", f"files/{odd}")
            self.refused(r, "not a hash and a plain file name")
            self.assertEqual(r.stdout, "")

    def test_a_directory_must_hold_exactly_the_listed_files(self):
        good = f"{sha256('a')}  a.uf2\n{sha256('b')}  b-ota.zip"
        path = os.path.join(self.dir, "a.uf2")

        def spoiled(change):
            shutil.rmtree(self.dir)
            self.write("a.uf2", "a", self.dir)
            self.write("b-ota.zip", "b", self.dir)
            self.assertIn("2 files, all as listed", self.ok(self.check(good)))
            change()
            return self.check(good)

        def link():
            # To a file with the right content.
            os.rename(path, os.path.join(self.root, "moved"))
            os.symlink("../moved", path)

        exactly = "does not hold exactly the listed files"
        self.refused(spoiled(lambda: self.write("a.uf2", "x", self.dir)), "a.uf2: FAILED")
        for change in (link, lambda: os.remove(path), lambda: self.write("extra", "", self.dir),
                       lambda: self.write(".hidden", "", self.dir), lambda: self.write("sub/a.uf2", "a", self.dir),
                       lambda: os.symlink("a.uf2", os.path.join(self.dir, "extra")),
                       lambda: self.write("a.uf2\nf c", "", self.dir), lambda: os.mkfifo(os.path.join(self.dir, "p"))):
            self.refused(spoiled(change), exactly)
        self.refused(self.check(good, "none"), "not a directory")
        os.symlink("files", os.path.join(self.root, "linked"))
        self.refused(self.check(good, "linked"), "not a directory")

    def test_a_list_that_is_empty_or_odd_is_refused(self):
        a = f"{sha256('a')}  a.uf2"
        good = f"{a}\n{sha256('b')}  b-ota.zip"
        self.ok(self.check(good))
        for bad in ("", "\n", f"{good}\n", f"\n{good}"):
            self.refused(self.check(bad), "a list of files is empty")
        self.refused(self.bash("-c", f"{HERE}/artifact-hashes.sh check files < /dev/null", cwd=self.root), "no list")
        self.refused(self.check(f"{good}\n{a}"), "listed twice")
        self.refused(self.check(f"{good}\n{sha256('x')}  a.uf2"), "listed twice")
        for name in ("../a.uf2", "files/a.uf2", "/etc/passwd", ".hidden", "-x", "a b", "a.uf2 ", "\\a", ""):
            self.refused(self.check(f"{good}\n{sha256('a')}  {name}"), "not a hash and a plain file name")
        for line in ("a.uf2", f"{sha256('a')[1:]}  a.uf2", f"{sha256('a').upper()}  a.uf2", f"{sha256('a')} *a.uf2",
                     "  a.uf2"):
            self.refused(self.check(line), "not a hash and a plain file name")


class Handover(Case):
    """The files that the jobs of a release hand to each other, through the steps of the workflows:
    what a job lists is what it uploads, and the next job takes nothing else."""

    NRF = ("heltec_t1", "xiao_nrf52840")

    def setUp(self):
        super().setUp()
        self.work = os.path.join(self.root, "work")
        self.texts = {}
        for name in ("build", "release"):
            with open(os.path.join(GITHUB, f"workflows/{name}.yml"), encoding="utf-8") as f:
                self.texts[name] = f.read()

    def job(self, workflow, name):
        return re.search(rf"^  {name}:\n(.*?)(?=^  [\w-]+:\n|\Z)", self.texts[workflow], re.M | re.S)[1]

    def run_step(self, workflow, name, cwd, **env):
        """A step's result and its outputs. The runner's variables are the ones of a job."""
        output = os.path.join(self.root, "output")
        open(output, "w", encoding="utf-8").close()
        r = self.bash("-e", "-c", step(f"workflows/{workflow}.yml", name), cwd=cwd, GITHUB_OUTPUT=output,
                      RUNNER_TEMP=os.path.join(self.work, "temp"), **env)
        with open(output, encoding="utf-8") as f:
            return r, dict(re.findall(r"^([\w-]+)<<END\n(.*?)\nEND$", f.read(), re.M | re.S))

    def upload(self, workflow, artifact, cwd):
        """The files that upload-artifact takes for `artifact`: later patterns with a ! leave some out."""
        block = re.search(rf"^ +name: {re.escape(artifact)}\n +path: (?:\|\n((?: {{12}}\S.*\n)+)|(.*)\n)",
                          self.texts[workflow], re.M)
        found = set()
        for pattern in (block[1] or block[2]).split("\n"):
            pattern = pattern.strip().replace("${{ runner.temp }}", "temp")
            if pattern:
                files = {p for p in glob.glob(os.path.join(cwd, pattern.lstrip("!"))) if os.path.isfile(p)}
                found = found - files if pattern.startswith("!") else found | files
        return found

    def copy(self, files, to):
        os.makedirs(to, exist_ok=True)
        for path in files:
            shutil.copy(path, to)

    def scripts(self, *to):
        """The checkout of a job, as far as these steps need it."""
        self.copy([os.path.join(HERE, "artifact-hashes.sh")], os.path.join(*to))

    def shard(self, index, *boards, nrf54=False):
        """An nRF shard of build.yml: its output, and its files in the workspace of the `images` job."""
        cwd = os.path.join(self.work, f"shard{index}")
        self.scripts(cwd, "embermesh/.github/scripts")
        out = os.path.join(cwd, "embermesh/fw-nrf/out")
        # What xtask leaves there, with files that no artifact has.
        for board in boards:
            for end in ("companion.uf2", "companion-ota.zip", "maint.uf2", "maint-ota.zip", "wipe.uf2", "wipe-ota.zip",
                        "WIPE-identity-and-contacts.uf2", "companion.elf", "companion.bin"):
                self.write(f"{board}_{end}", f"{board} {end}", out)
        if nrf54:
            for stem in ("xiao_nrf54l15_companion", "xiao_nrf54l15_companion-dev", "ablabs_xiao_nrf54l15_lr2021_companion"):
                for ext in ("elf", "hex"):
                    self.write(f"{stem}.{ext}", stem, out)
        r, got = self.run_step("build", "SHA-256 of the nRF files", os.path.join(cwd, "embermesh"))
        self.ok(r)
        files = self.upload("build", "image-shard-${{ matrix.family }}-${{ matrix.index }}", cwd)
        self.assertEqual({line[66:] for line in got["files"].split("\n")}, {os.path.basename(p) for p in files})
        self.copy(files, os.path.join(self.work, "images/embermesh/fw-nrf/out"))
        return got["files"]

    def shards(self):
        """Both shards, and the environment of the step that checks them."""
        shutil.rmtree(self.work, ignore_errors=True)
        self.scripts(self.work, "images/checkout/.github/scripts")
        return {"TOTAL": "2", "NRF_0": self.shard(0, self.NRF[0]), "NRF_1": self.shard(1, self.NRF[1], nrf54=True)}

    CHECK = "The nRF files are the ones their shards made"

    def check_shards(self, change="", **env):
        env = {**self.shards(), **env}
        cwd = os.path.join(self.work, "images/embermesh")
        self.ok(self.bash("-e", "-c", change, cwd=os.path.join(cwd, "fw-nrf/out")))
        return self.run_step("build", self.CHECK, cwd, **env)[0]

    def test_the_images_job_takes_only_what_the_shards_made(self):
        some = f"{self.NRF[0]}_companion.uf2"
        self.assertIn("all as listed", self.ok(self.check_shards()))
        self.refused(self.check_shards(f"echo x >> {some}"), f"{some}: FAILED")
        for change in (f"rm {some}", "touch extra.uf2", f"mv {some} ../moved; ln -s ../moved {some}"):
            self.refused(self.check_shards(change), "does not hold exactly the listed files")
        for name in ("NRF_0", "NRF_1"):
            self.refused(self.check_shards(**{name: ""}), "a list of files is empty")
        # A shard cannot vouch for a file of the other one.
        env = self.shards()
        self.refused(self.check_shards(NRF_1=f"{env['NRF_1']}\n{sha256('x')}  {some}"), "listed twice")

    def test_a_shard_count_that_disagrees_with_the_names_is_refused(self):
        for total in ("1", "3", ""):
            self.refused(self.check_shards(TOTAL=total), "nRF shards, but this step checks the hashes of 2")

    def test_the_shards_of_the_matrix_are_the_ones_with_an_output(self):
        shard, images = self.job("build", "shard"), self.job("build", "images")
        lists = [json.loads(m) for m in re.findall(r"'(\[\{.*?\}\])'", shard)]
        self.assertEqual(len(lists), 2, "one for Firmware, one for Release")
        names = dict(re.findall(r"^      (nrf-\d+): (.*)$", shard, re.M))
        for entries in lists:
            nrf = [e for e in entries if e["family"] == "nrf"]
            self.assertEqual([e["index"] for e in nrf], list(range(len(names))))
            self.assertEqual({e["total"] for e in nrf}, {len(names)})
        for index in range(len(names)):
            # Only its own shard sets a name: for all others the value is empty.
            self.assertEqual(names[f"nrf-{index}"], "${{ matrix.family == 'nrf' && matrix.index == "
                             f"{index} && steps.sha256.outputs.files || '' }}}}")
            self.assertIn(f"          NRF_{index}: ${{{{ needs.shard.outputs.nrf-{index} }}}}\n", images)
        self.assertIn("      nrf-total: ${{ matrix.family == 'nrf' && matrix.total || '' }}\n", shard)
        self.assertIn("          TOTAL: ${{ needs.shard.outputs.nrf-total }}\n", images)
        self.assertIn("lists=(" + " ".join(f'"$NRF_{i}"' for i in range(len(names))) + ")\n", images)

    # The checks of assemble: the directory of each download, its artifact and the variable with its list.
    INPUTS = {"images": ("firmware-images", "IMAGES_SHA256", "build.outputs.images-sha256"),
              "images-tools": ("firmware-tools", "TOOLS_SHA256", "build.outputs.tools-sha256"),
              "images-esp": ("firmware-images-esp-release", "ESP_SHA256", "esp-sign.outputs.sha256"),
              "images-em-web": ("em-web-tools", "EM_WEB_SHA256", "em-web.outputs.sha256"),
              "images-otafix": ("otafix-tools", "OTAFIX_SHA256", "otafix.outputs.sha256"),
              "images-gdfu": ("gdfu-tools", "GDFU_SHA256", "gdfu.outputs.sha256")}

    def assemble_inputs(self):
        """The downloads of assemble, each made and listed by the steps of its own job."""
        self.ok(self.check_shards())
        cwd, env, made = os.path.join(self.work, "assemble"), {}, {}
        r, got = self.run_step("build", "SHA-256 of the images and of the tool images",
                               os.path.join(self.work, "images/embermesh"))
        self.ok(r)
        env["IMAGES_SHA256"], env["TOOLS_SHA256"] = got["images"], got["tools"]
        for d in ("images", "images-tools"):
            made[d] = self.upload("build", self.INPUTS[d][0], os.path.join(self.work, "images"))
        sign = os.path.join(self.work, "sign")
        self.scripts(sign, "scripts")
        self.write("images/SHA256SUMS", "the list of the unsigned files", sign)
        for board in ("xiao_esp32s3", "rak3112", "lilygo_tbeam_1w", "station_g2", "lilygo_tbeam_supreme", "heltec_v3",
                      "heltec_v4", "heltec_v4r8", "lilygo_tdeck"):
            for end in (".ota", "-merged.bin"):
                self.write(f"images/{board}_companion{end}", f"{board}{end}", sign)
        self.scripts(self.work, ".github/scripts")
        self.write("temp/em-web/em-web.tar.gz", "wasm", self.work)
        for d in ("otafix", "gdfu"):
            for board in self.NRF:
                self.write(f"temp/{d}/{board}_update.zip", f"{board} {d}", self.work)
        for d, at, name in (("images-esp", sign, "SHA-256 of the signed images"),
                            ("images-em-web", self.work, "SHA-256 of em-web.tar.gz"),
                            ("images-otafix", self.work, "SHA-256 of the OTAFIX packages"),
                            ("images-gdfu", self.work, "SHA-256 of the GDFU packages")):
            r, got = self.run_step("release", name, at)
            self.ok(r)
            env[self.INPUTS[d][1]] = got["sha256"]
            made[d] = self.upload("release", self.INPUTS[d][0], at)
        for d, files in made.items():
            self.assertEqual({line[66:] for line in env[self.INPUTS[d][1]].split("\n")},
                             {os.path.basename(p) for p in files}, d)
            self.copy(files, os.path.join(cwd, d))
        self.scripts(cwd, ".github/scripts")
        return cwd, env

    def test_assemble_takes_only_what_each_job_made(self):
        cwd, env = self.assemble_inputs()
        kept = os.path.join(self.root, "kept")
        os.rename(cwd, kept)

        def check(change="", **other):
            shutil.rmtree(cwd, ignore_errors=True)
            shutil.copytree(kept, cwd)
            self.ok(self.bash("-e", "-c", change, cwd=cwd))
            return self.run_step("release", "The files are the ones their jobs made", cwd, **{**env, **other})[0]

        self.assertEqual(self.ok(check()).count("all as listed"), len(self.INPUTS))
        tools = {line[66:] for line in env["TOOLS_SHA256"].split("\n")}
        self.assertEqual(len(tools), 3 * len(self.NRF))
        self.assertFalse([n for n in os.listdir(os.path.join(kept, "images")) if re.search("maint|wipe|WIPE", n)])
        for d, (_, variable, _) in self.INPUTS.items():
            some = sorted(os.listdir(os.path.join(kept, d)))[0]
            self.refused(check(f"echo x >> {d}/{some}"), f"{some}: FAILED")
            for change in (f"rm {d}/{some}", f"touch {d}/extra", f"mv {d}/{some} moved; ln -s ../moved {d}/{some}"):
                self.refused(check(change), f"{d} does not hold exactly the listed files")
            self.refused(check(**{variable: ""}), "a list of files is empty")

    def test_assemble_checks_every_download_before_it_uses_one(self):
        steps = re.split(r"^      - ", self.job("release", "assemble"), flags=re.M)[1:]
        at = next(i for i, s in enumerate(steps) if s.startswith("name: Download the build artifacts\n"))
        downloads = dict(re.findall(r"--name (\S+) --dir (\S+)", steps[at]))
        self.assertEqual(downloads.pop("xtask-signer"), "signer")
        self.assertEqual(downloads, {artifact: d for d, (artifact, _, _) in self.INPUTS.items()})
        self.assertTrue(steps[at + 1].startswith("name: The xtask is the one the signer job built\n"))
        self.assertTrue(steps[at + 2].startswith("name: The files are the ones their jobs made\n"))
        for d, (_, variable, output) in self.INPUTS.items():
            self.assertIn(f"          {variable}: ${{{{ needs.{output} }}}}\n", steps[at + 2])
            self.assertIn(f'artifact-hashes.sh check {d} <<< "${variable}"\n', steps[at + 2])
        for name in ("esp-sign", "em-web", "otafix", "gdfu"):
            self.assertIn("      sha256: ${{ steps.sha256.outputs.sha256 }}\n", self.job("release", name))

    def test_no_job_runs_an_xtask_that_was_not_checked(self):
        check = 'sha256sum --check --strict <<< "$SIGNER_SHA256  signer/xtask"'
        for name, use in (("otafix", "otafix.sh .github/otafix.lock"), ("gdfu", "gdfu.sh .github/gdfu.lock"),
                          ("assemble", "run: signer/xtask list")):
            job = self.job("release", name)
            self.assertIn("SIGNER_SHA256: ${{ needs.signer.outputs.sha256 }}", job[:job.index(check)])
            self.assertLess(job.index(check), job.index(use))
        # The step is the same in all three.
        cwd = os.path.join(self.root, "job")
        self.write("signer/xtask", "the signer", cwd)
        for sha, good in ((sha256("the signer"), True), (sha256("another"), False), ("", False)):
            r, _ = self.run_step("release", "The xtask is the one the signer job built", cwd, SIGNER_SHA256=sha)
            self.assertEqual(r.returncode == 0, good, sha)

    PUBLISH = "The files, the notes and the manifest are the ones their jobs made"

    def test_publish_takes_only_what_assemble_and_manifest_sign_made(self):
        kept = os.path.join(self.root, "kept")
        self.write("dist/a.uf2", "a", kept)
        self.write("dist/b.zip", "b", kept)
        self.ok(self.bash("-c", "sha256sum a.uf2 b.zip > SHA256SUMS", cwd=os.path.join(kept, "dist")))
        self.write("temp/notes.md", "the notes", self.work)
        self.scripts(self.work, ".github/scripts")
        self.scripts(self.work, "scripts")
        for name in ("manifest.json", "manifest.json.sig"):
            self.write(f"manifest/{name}", name, self.work)
        r, notes = self.run_step("release", "SHA-256 of the notes", self.work)
        self.ok(r)
        r, manifest = self.run_step("release", "SHA-256 of the manifest and its signature", self.work)
        self.ok(r)
        r, scripts = self.run_step("release", "SHA-256 of the scripts and the locks", os.path.join(GITHUB, ".."))
        self.ok(r)
        self.copy([os.path.join(self.work, "temp/notes.md")], os.path.join(kept, "notes"))
        self.copy(self.upload("release", "release-manifest", self.work), os.path.join(kept, "manifest"))
        self.scripts(kept, "scripts-download")
        with open(os.path.join(kept, "dist/SHA256SUMS"), encoding="utf-8") as f:
            env = {"DIST_SHA256": sha256(f.read()), "NOTES_SHA256": notes["sha256"],
                   "MANIFEST_SHA256": manifest["sha256"], "SCRIPTS_SHA256": scripts["scripts"]}
        cwd = os.path.join(self.root, "publish")

        def check(change="", **other):
            shutil.rmtree(cwd, ignore_errors=True)
            shutil.copytree(kept, cwd)
            self.ok(self.bash("-e", "-c", change, cwd=cwd))
            return self.run_step("release", self.PUBLISH, cwd, **{**env, **other})[0]

        self.assertEqual(self.ok(check()).count("all as listed"), 3)
        for path in ("dist/a.uf2", "dist/SHA256SUMS", "notes/notes.md", "manifest/manifest.json",
                     "manifest/manifest.json.sig"):
            d, some = path.split("/")
            self.assertNotEqual(check(f"echo x >> {path}").returncode, 0, path)
            self.refused(check(f"sed -i s/^/x/ {path}"), "::error::")
            self.assertNotEqual(check(f"rm {path}").returncode, 0, path)
            self.refused(check(f"touch {d}/extra"), f"{d} does not hold exactly the listed files")
            self.refused(check(f"mv {path} moved; ln -s ../moved {path}"), f"{d} does not hold exactly the listed files")
        # A changed file with a list to match, and a list that names itself.
        self.refused(check("cd dist; echo x >> a.uf2; sha256sum a.uf2 b.zip > SHA256SUMS"), "SHA256SUMS: FAILED")
        self.refused(check(f"echo '{env['DIST_SHA256']}  SHA256SUMS' >> dist/SHA256SUMS"), "listed twice")
        for missing in env:
            self.assertNotEqual(check(**{missing: ""}).returncode, 0, missing)
        # The script itself: one that lets everything pass is not run.
        r = check("echo 'echo ran; exit 0' > scripts-download/artifact-hashes.sh")
        self.refused(r, "artifact-hashes.sh: FAILED")
        self.assertNotIn("ran", r.stdout)

    def test_publish_checks_its_downloads_before_anything_else(self):
        job = self.job("release", "publish")
        steps = re.split(r"^      - ", job, flags=re.M)[1:]
        self.assertTrue(steps[0].startswith("name: Download the files, "))
        self.assertTrue(steps[1].startswith(f"name: {self.PUBLISH}\n"))
        for line in ("SCRIPTS_SHA256: ${{ needs.scripts.outputs.scripts-sha256 }}",
                     "DIST_SHA256: ${{ needs.assemble.outputs.dist-sha256 }}",
                     "NOTES_SHA256: ${{ needs.assemble.outputs.notes-sha256 }}",
                     "MANIFEST_SHA256: ${{ needs.manifest-sign.outputs.sha256 }}"):
            self.assertIn(f"          {line}\n", steps[1])
        self.assertIn("    needs: [check, assemble, manifest-sign, scripts]\n", job)
        self.assertIn("      notes-sha256: ${{ steps.notes.outputs.sha256 }}\n", self.job("release", "assemble"))
        self.assertIn("      sha256: ${{ steps.sha256.outputs.sha256 }}\n", self.job("release", "manifest-sign"))


if __name__ == "__main__":
    unittest.main()

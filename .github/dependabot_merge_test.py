#!/usr/bin/env python3
"""Tests of the hold in .github/workflows/dependabot-merge.yml (its held.py, which
prints the updates that wait for a person): python3 .github/dependabot_merge_test.py
(CI's test job runs it)."""
import json
import pathlib
import re
import subprocess
import sys
import tempfile
import textwrap
import unittest

WORKFLOW = pathlib.Path(__file__).resolve().parent / "workflows" / "dependabot-merge.yml"
text = WORKFLOW.read_text()
HELD = textwrap.dedent(text[text.index("held.py\" <<'EOF'\n") + len("held.py\" <<'EOF'\n"):text.index("\n          EOF\n")])
OWN = "bmseeker" if 'OWN = {"bmseeker"}' in HELD else None


CARGO = "dependabot/cargo/cargo-0123456789"


def held(message, branch=CARGO, files=("Cargo.toml", "Cargo.lock")):
    """The names held, in the order printed, for a commit of Dependabot's on
    branch that changes files (None: GitHub gave no list)."""
    head = {"commit": {"message": message}}
    if files is not None:
        head["files"] = [f if isinstance(f, dict) else {"filename": f, "status": "modified"} for f in files]
    with tempfile.TemporaryDirectory() as d:
        path = pathlib.Path(d, "commit.json")
        path.write_text(json.dumps(head))
        out = subprocess.run([sys.executable, "-I", "-c", HELD, branch, path], input=message, capture_output=True,
                             text=True, check=True)
    return [line.split()[0] for line in out.stdout.splitlines()]


def bumps(name, old, new):
    return f"Bump {name} from {old} to {new}\n\nBumps [{name}](https://github.com/o/{name}) from {old} to {new}.\n"


def updates(*rows):
    body = "".join(f"\nUpdates `{name}` from {old} to {new}\n- [Commits](https://github.com/o/r)\n" for name, old, new in rows)
    return f"Bump the cargo group with {len(rows)} updates\n{body}"


class Held(unittest.TestCase):
    def test_versions(self):
        for old, new, waits in (
            ("1.2.3", "1.2.4", False), ("1.2.3", "1.3.0", False), ("1.2.3", "2.0.0", True),
            ("0.6.1", "0.6.2", False), ("0.6.1", "0.8.0", True), ("0.0.3", "0.0.4", True),
            ("v4", "v5", True), ("4.1.0", "4.2.0", False), ("1.99.0", "1.100.0", False), ("1.3.0", "1.2.9", True),
        ):
            self.assertEqual(held(bumps("serde", old, new)), ["serde"] if waits else [], f"{old} -> {new}")
            self.assertEqual(held(updates(("serde", old, new))), ["serde"] if waits else [], f"{old} -> {new}")

    def test_a_commit_is_no_version(self):
        # (the hashes whose digits read as a minor update, a major update, and no version at all)
        for old, new in (("09fbb4f", "9a5b111"), ("09fbb4f", "1c7cff8"), ("abcdefa", "fedcbaf"), ("1234567", "1234568"),
                         ("e18579b391950589b9ed16ee630c54ce4319bb29", "0123456789abcdef0123456789abcdef01234567")):
            for q in ("`", ""):
                o, n = f"{q}{old}{q}", f"{q}{new}{q}"
                self.assertEqual(held(bumps("some-crate", o, n)), ["some-crate"], f"{old} -> {new}")
                self.assertEqual(held(bumps("dtolnay/rust-toolchain", o, n)), ["dtolnay/rust-toolchain"])
                self.assertEqual(held(updates(("serde", "1.0.1", "1.0.2"), ("some-crate", o, n))), ["some-crate"])
                if OWN:
                    self.assertEqual(held(bumps(OWN, o, n)), [], f"{old} -> {new}")
                    self.assertEqual(held(updates((OWN, o, n), ("serde", "1.0.1", "1.0.2"))), [])
                    self.assertEqual(held(updates((OWN, o, n), ("some-crate", o, n))), ["some-crate"])
        # a version that becomes a commit, or the other way round, of anything
        for name in filter(None, ("some-crate", OWN)):
            self.assertEqual(held(bumps(name, "1.2.3", "`9a5b111`")), [name])
            self.assertEqual(held(bumps(name, "`9a5b111`", "1.2.3")), [name])

    def test_no_update_found(self):
        self.assertEqual(held("Something else\n"), ["no"])

    def test_github_actions_updates_wait(self):
        # whatever their versions: actions run in the jobs that build, sign
        # and publish the releases
        minor = updates(("actions/checkout", "7.0.1", "7.1.0"), ("actions/cache", "5.0.0", "5.0.1"))
        branch = "dependabot/github_actions/actions-0123456789"
        self.assertEqual(held(minor, branch, [".github/workflows/ci.yml"]), ["github-actions", ".github/workflows/ci.yml"])
        # (by its branch alone, as by its files alone)
        self.assertEqual(held(minor, branch, ["action.yml"]), ["github-actions"])
        self.assertEqual(held(minor, branch, []), ["github-actions"])

    def test_a_change_under_github_waits(self):
        cargo = updates(("serde", "1.0.1", "1.0.2"))
        for path in (".github/workflows/ci.yml", ".github/actions/android-setup/action.yml", ".github/dependabot.yml",
                     ".github/dependabot_merge_test.py"):
            self.assertEqual(held(cargo, files=["Cargo.lock", path]), [path])
        # a file moved out of .github/, or into it
        self.assertEqual(held(cargo, files=[{"filename": "x.yml", "previous_filename": ".github/workflows/ci.yml"}]),
                         [".github/workflows/ci.yml"])
        self.assertEqual(held(cargo, files=[{"filename": ".github/workflows/x.yml", "previous_filename": "x.yml"}]),
                         [".github/workflows/x.yml"])
        # (only the top folder .github/ is held)
        self.assertEqual(held(cargo, files=["Cargo.lock", "docs/.github/x.yml", ".githubx/y", "src/.github.rs"]), [])

    def test_a_list_of_files_that_may_be_cut_short_waits(self):
        # GitHub lists a commit's files 300 a page, and no further than 3000
        cargo = updates(("serde", "1.0.1", "1.0.2"))
        self.assertEqual(held(cargo, files=[f"vendor/f{i}.rs" for i in range(299)]), [])
        for n in (300, 3000):
            self.assertEqual(held(cargo, files=[f"vendor/f{i}.rs" for i in range(n)]), ["files"], n)
        self.assertEqual(held(cargo, files=None), ["files"])

    def test_the_script_is_given_the_branch_and_the_commit(self):
        self.assertIn('held.py" "$BRANCH" "$RUNNER_TEMP/commit.json" < "$RUNNER_TEMP/msg")', text)
        self.assertIn('gh api "repos/$REPO/commits/$SHA" > "$RUNNER_TEMP/commit.json"', text)


class Merged(unittest.TestCase):
    def test_minor_and_patch_updates_of_crates_and_go_modules_are_merged(self):
        self.assertEqual(held(updates(("serde", "1.0.1", "1.0.2"), ("tokio", "1.40.0", "1.41.0"), ("rand", "0.8.4", "0.8.5")),
                              CARGO, ["Cargo.toml", "Cargo.lock", "crates/a/Cargo.toml"]), [])
        self.assertEqual(held(updates(("github.com/o/m", "1.2.0", "1.3.0")), "dependabot/go_modules/gui/go-0123456789",
                              ["gui/go.mod", "gui/go.sum"]), [])
        self.assertEqual(held(bumps("rust-toolchain", "1.92.0", "1.93.0"), "dependabot/rust_toolchain/rust-toolchain-1.93.0",
                              ["rust-toolchain.toml"]), [])

    def test_a_merge_starts_ci_on_the_default_branch(self):
        # A merge made with a workflow's own token starts no workflow run, so
        # main would go untested and unpublished (nightly, site, update list)
        # until a person pushes: each merge is followed by CI started on the
        # default branch, which the job's token is allowed to do
        merging = [p for p in sorted(WORKFLOW.parent.glob("*.yml")) if "gh pr merge" in p.read_text()]
        self.assertIn(WORKFLOW, merging)
        for path in merging:
            text = path.read_text()
            self.assertTrue("actions: write" in text, f"{path.name}: no actions: write")
            self.assertTrue("BASE: ${{ github.event.repository.default_branch }}" in text, f"{path.name}: no BASE: ${{ github.event.repository.default_branch }}")
            for merge in re.finditer(r"^ *[^#\n]*gh pr merge [^\n]*$", text, re.M):
                after = text[merge.end():].lstrip("\n").split("\n")
                # the next command, past comments, starts CI
                command = next(line for line in after if not line.strip().startswith("#"))
                self.assertIn('gh workflow run ci.yml -R "$REPO" --ref "$BASE"', command, f"{path.name}: {merge[0].strip()}")


if __name__ == "__main__":
    unittest.main()

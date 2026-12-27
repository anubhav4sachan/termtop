"""Tests for the quality scripts: `python3 -m unittest discover -s scripts`."""

import os
import unittest

import gates
import mutate
import rustsrc
import tem

SRC = """\
pub fn older(a: u32) -> bool {
    a > 3 && a > 3
}

#[cfg(test)]
pub fn only_for_tests() -> u32 {
    1 + 1
}

pub fn after() -> bool {
    true
}

#[cfg(test)]
mod tests {
    fn helper() -> bool {
        1 == 1
    }
}
"""


class TestCodeIsNotProductionCode(unittest.TestCase):
    def test_a_cfg_test_item_and_the_test_module_are_marked(self):
        marked = rustsrc.test_lines(SRC)
        self.assertEqual(marked, {5, 6, 7, 8, 14, 15, 16, 17, 18, 19})

    def test_a_cfg_test_declaration_ends_at_its_semicolon(self):
        self.assertEqual(rustsrc.test_lines("#[cfg(test)]\nmod mock;\nfn f() {}\n"), {1, 2})

    def test_braces_in_strings_and_chars_do_not_count(self):
        src = "#[cfg(test)]\nfn f() {\n    g('{', \"}}}\"); // }\n}\nfn live() {}\n"
        self.assertEqual(rustsrc.test_lines(src), {1, 2, 3, 4})


class RealTree(unittest.TestCase):
    def test_no_test_function_is_taken_for_production_code(self):
        for path, text in rustsrc.production_sources(mutate.ROOT).items():
            marked = rustsrc.test_lines(text)
            stray = [n for n, line in enumerate(text.split("\n"), 1)
                     if line.strip() == "#[test]" and n not in marked]
            self.assertEqual(stray, [], path)


class Mutants(unittest.TestCase):
    def test_sites_are_in_production_code_only_and_keys_are_unique(self):
        found = mutate.sites("src/x.rs", SRC)
        self.assertEqual(sorted({m["line"] for m in found}), [2, 11])
        self.assertEqual(len({m["key"] for m in found}), len(found))
        self.assertEqual(len(found), 4)  # two `>`, one `&&`, one `true`

    def test_a_key_survives_lines_moving(self):
        keys = [m["key"] for m in mutate.sites("src/x.rs", SRC)]
        moved = [m["key"] for m in mutate.sites("src/x.rs", "\n\n" + SRC)]
        self.assertEqual(keys, moved)

    def test_apply_changes_exactly_that_operator(self):
        second = [m for m in mutate.sites("src/x.rs", SRC) if m["old"] == " > "][1]
        self.assertIn("a > 3 && a >= 3", mutate.apply(SRC, second))

    def test_strings_comments_and_generics_are_left_alone(self):
        src = 'fn f(v: Vec<u8>) {\n    g("a < b"); // x == y\n}\n'
        self.assertEqual(mutate.sites("src/x.rs", src), [])

    def test_a_bare_output_file_name_has_a_directory_to_create(self):
        # CI passes `--out shard-1.jsonl`: an empty dirname made every shard die
        out = mutate.options(["--shard", "1/8", "--out", "shard-1.jsonl"]).out
        self.assertEqual(out, os.path.join(os.getcwd(), "shard-1.jsonl"))

    def test_signal_guards_are_never_mutated(self):
        src = "pub fn kill_group(pgid: u32) {\n    if pgid > 1 && true {}\n}\n"
        self.assertEqual(mutate.sites("src/sys.rs", src), [])


LCOV = """\
SF:/repo/src/x.rs
DA:1,4
DA:2,0
DA:7,9
DA:17,0
end_of_record
"""


class LineCoverage(unittest.TestCase):
    def test_only_production_lines_count(self):
        lcov = tem.parse_lcov(LCOV, "/repo")
        covered, total = tem.line_coverage(lcov, {"src/x.rs": SRC})
        self.assertEqual((covered, total), (1, 2))  # lines 7 and 17 are test code


class FunctionalCoverage(unittest.TestCase):
    OUTPUT = (
        "test a::tests::one ... ok\n"
        "test a::tests::two ... FAILED\n"
        "test three ... ok\n"
        "test bench ... ignored\n"
    )
    FEATURES = [
        {"id": "good", "tests": ["a::tests::one", "three"]},
        {"id": "broken", "safety": True, "tests": ["a::tests::one", "a::tests::two"]},
        {"id": "renamed", "tests": ["a::tests::gone"]},
        {"id": "untested", "tests": []},
    ]

    def test_output_is_split_into_passed_and_failed(self):
        passed, failed = tem.parse_tests(self.OUTPUT)
        self.assertEqual(passed, {"a::tests::one", "three"})
        self.assertEqual(failed, {"a::tests::two"})

    def test_a_feature_needs_every_named_test_and_at_least_one(self):
        passed, _ = tem.parse_tests(self.OUTPUT)
        pct, safety, missing = tem.functional(self.FEATURES, passed)
        self.assertEqual(pct, 25.0)
        self.assertEqual(safety, 0.0)
        self.assertEqual([m[0] for m in missing], ["broken", "renamed", "untested"])


class MutationScore(unittest.TestCase):
    ROWS = [
        {"key": "k1", "result": "killed"},
        {"key": "k2", "result": "survived"},
        {"key": "k3", "result": "survived"},
        {"key": "k4", "result": "unviable"},
    ]

    def test_equivalent_and_unviable_mutants_are_left_out(self):
        pct, caught, observable, survivors = tem.mutation_score(self.ROWS, {"k2"})
        self.assertEqual((pct, caught, observable), (50.0, 1, 2))
        self.assertEqual(survivors, ["k3"])

    def test_a_listed_mutant_that_a_test_now_catches_still_counts(self):
        _, caught, observable, _ = tem.mutation_score(self.ROWS, {"k1"})
        self.assertEqual((caught, observable), (1, 3))


class Verdict(unittest.TestCase):
    def test_the_weights_are_half_mutation_then_functional_then_line(self):
        score, ok, why = tem.verdict(80.0, 100.0, 100.0, 90.0, set())
        self.assertAlmostEqual(score, 0.5 * 80 + 0.3 * 100 + 0.2 * 90)
        self.assertTrue(ok, why)

    def test_a_high_score_does_not_hide_a_missed_floor(self):
        for args in [
            (69.0, 100.0, 100.0, 100.0),
            (100.0, 89.0, 100.0, 100.0),
            (100.0, 100.0, 99.0, 100.0),
            (100.0, 100.0, 100.0, 79.0),
        ]:
            _, ok, why = tem.verdict(*args, set())
            self.assertFalse(ok, args)
            self.assertEqual(len(why), 1, why)

    def test_floors_met_but_total_below_80_fails(self):
        _, ok, why = tem.verdict(70.0, 90.0, 100.0, 80.0, set())
        self.assertFalse(ok)  # 78.0
        self.assertIn("TEM", why[0])

    def test_any_failing_test_fails(self):
        self.assertFalse(tem.verdict(100.0, 100.0, 100.0, 100.0, {"x"})[1])

    def test_without_a_mutation_run_there_is_no_score(self):
        score, ok, _ = tem.verdict(None, 100.0, 100.0, 100.0, set())
        self.assertIsNone(score)
        self.assertTrue(ok)


BLOCK = "".join(f"    let v{i} = {i} + seed;\n" for i in range(gates.WINDOW))


class Gates(unittest.TestCase):
    def test_a_repeated_block_is_duplicated_in_both_places(self):
        files = {"src/a.rs": "fn a() {\n" + BLOCK + "}\n", "src/b.rs": "fn b() {\n" + BLOCK + "}\n"}
        dup = gates.duplicated_lines(files)
        self.assertEqual(dup["src/a.rs"], set(range(2, 2 + gates.WINDOW)))
        self.assertEqual(dup["src/b.rs"], dup["src/a.rs"])

    def test_comments_blanks_and_test_code_are_not_duplication(self):
        src = "#[cfg(test)]\nmod tests {\n" + BLOCK + BLOCK + "}\n"
        self.assertEqual(gates.duplicated_lines({"src/a.rs": src}), {})

    def test_changed_lines_come_from_the_new_side_of_a_diff(self):
        diff = "+++ b/src/a.rs\n@@ -1,0 +2,3 @@\n@@ -9 +12 @@\n+++ /dev/null\n@@ -1,4 +0,0 @@\n"
        self.assertEqual(gates.changed_lines(diff), {"src/a.rs": {2, 3, 4, 12}})

    def test_unsafe_code_is_allowed_in_three_files_only(self):
        sources = {"src/sys.rs": "#![allow(unsafe_code)]\n", "src/x.rs": "#![allow(unsafe_code)]\n",
                   "src/y.rs": "fn f() {}\n"}
        self.assertEqual(gates.unsafe_outside(sources), ["src/x.rs"])

    def test_a_ratchet_allows_fewer_and_refuses_more(self):
        base = {"unwrap_used": 3, "too_many_lines": 1}
        self.assertEqual(gates.ratchet_violations({"unwrap_used": 2}, base), [])
        worse = gates.ratchet_violations({"unwrap_used": 4, "expect_used": 1}, base)
        self.assertEqual(len(worse), 2, worse)


if __name__ == "__main__":
    unittest.main()

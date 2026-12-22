# TEM score and quality gates

```
python3 scripts/mutate.py                      # hours; resumes if stopped
python3 scripts/tem.py                         # the score (--no-mutation: coverage only)
python3 scripts/gates.py ratchet               # --update after an improvement
python3 scripts/gates.py changed --base master # after tem.py, for its coverage data
python3 scripts/device-check.py PHONE          # before a release
python3 -m unittest discover -s scripts        # the scripts' own tests
```

## TEM (Test Effectiveness Metric)

One score from 0 to 100. There is no standard formula; the weights and floors below are our choice.

```
TEM = 0.5 * M + 0.3 * F + 0.2 * L
```

| Term | Meaning | How it is measured | Floor |
|---|---|---|---|
| M, mutation score | share of deliberate code changes a test catches, leaving out changes that alter nothing observable | `scripts/mutate.py`: one comparison, boolean or arithmetic operator at a time, all production code | 70 |
| F, functional coverage | share of promised features with a passing test | `quality/features.toml`: features taken from README.md and SECURITY.md, each naming its tests | 90, and 100 for safety features (kill guard, terminal restore, output cleaning) |
| L, line coverage | share of production lines the tests execute | `cargo llvm-cov` | 80 |

The gate passes only if TEM >= 80, every floor holds and no test fails. The floors stop a high term
from hiding a low one. Mutation score has the most weight because coverage only shows that code ran,
not that anything checked the result.

Every change the tool reports as "alters nothing observable" is listed in a file with its reason,
so the exclusion can be reviewed (`quality/equivalent.tsv`). The guards in `sys::kill` and
`sys::kill_group` are never mutated: a broken one would let a test signal real processes.

Limit: F is only as good as the feature list, and a named test does not prove the test checks the
feature. M is the check on that.

## Quality gates

In `.github/workflows/quality.yml` and `ci.yml`; a release runs them all before publishing.

| Gate | Threshold | When |
|---|---|---|
| format, clippy (warnings are errors), tests, musl build, binary under 1 MB, `cargo audit`, `cargo deny` | pass | every PR |
| Line and functional coverage floors | as above | every PR |
| Coverage of changed lines | 80% | every PR |
| Duplicated changed lines (runs of 8 code lines) | 3% | every PR |
| Ratchet: long functions, cognitive complexity, `unwrap`, `expect`, duplicated lines | never rises above `quality/ratchet.json` | every PR |
| `unsafe` only in the three files SECURITY.md lists, each block explained | 0 violations | every PR |
| Parsers survive random and damaged input (`src/fuzz.rs`) | no panic | every PR, long run weekly |
| TEM with mutation score | 80 and floors | weekly, on demand, and on a release tag |
| On the phone: all tests, binary under 1 MB, RSS under 1 MB, CPU under 1% of one core | pass | before a release, by hand |

The fuzzing is seeded random testing on stable Rust, not coverage-guided `cargo fuzz`: no nightly
toolchain and no new dependency, at the price of finding less.

## Not covered

- The README also says temperatures other than the battery's show as `n/a`, and that releases carry
  an attestation. No test checks either.
- "SAM CQM" was not found as a published score; nothing here claims to match it.
